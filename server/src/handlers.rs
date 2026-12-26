// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/handlers.rs
//! `/sync` session and frame handling (port of the WebSocket route and
//! `handleIntent` in `packages/server/lib/src/server_hub.dart`, plus
//! `packages/server/lib/src/queue_ops.dart`).
//!
//! The hub is synchronous ([`ServerHub`]); this module keeps the wire
//! handshake and client-frame dispatch independent of axum/RawWebSocket.
//! The socket task calls [`handle_hello`], [`handle_sync_text`] and
//! [`connection_closed`] directly so reads naturally follow hub throughput.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use url::Url;

use starsync_core::constants::{APP_VERSION, RelayConstants};
use starsync_core::errors::ProtocolException;
use starsync_core::logging::create_logger;
use starsync_core::protocol::{
    ClientFrame, CloseCodes, ErrCode, ErrorFrame, HelloMedia, HelloMessage, MediaRelay,
    ParseResult, PongMessage, RelayTrackSpec, ReportMessage, SwapIntent, WelcomeMessage, avatar_too_large,
    captions_json, clean_member_name, decode_picture, parse_client_frame_str, pick_proto,
};
use starsync_core::queue::{QueueHow, QueueIntent, QueueItem, clean_queue_text};
use starsync_core::sync_engine::{JoinOptions, PreparedArt, PreparedAvatar, SyncEngine, Transport};
use starsync_core::transport_v17::Standing;

use crate::hub::{
    ActiveRelay, FailFn, HubEvent, RelayFetchRequest, RelayLiveNotifier, RelayMemberRequest,
    ServerHub, SessionMedia, SocketHandle, SyncRouteOptions, WelcomeParams, json_string,
    sanitize_jellyfin_ref, sanitize_media_name, swap_kind, ws_err,
};

/// How long a `/sync` socket has to send its `hello` (PROTOCOL.md
/// "Transport").
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// A welcomed `/sync` connection's local state (`token` and `welcomed` in the
/// Dart route closure).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncConnectionState {
    pub token: Option<String>,
    pub welcomed: bool,
}

impl SyncConnectionState {
    #[must_use]
    pub fn new() -> SyncConnectionState {
        SyncConnectionState::default()
    }

    #[must_use]
    pub fn welcomed(token: impl Into<String>) -> SyncConnectionState {
        SyncConnectionState {
            token: Some(token.into()),
            welcomed: true,
        }
    }
}

/// A successful hello/welcome handshake.
#[derive(Debug, Clone)]
pub struct WelcomeResult {
    pub state: SyncConnectionState,
    pub token: String,
    pub member_id: String,
    pub proto: i64,
    pub resumed: bool,
    pub welcome: WelcomeMessage,
}

/// Outcome of [`handle_hello`].
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum HandshakeOutcome {
    Welcomed(WelcomeResult),
    Refused { error: ErrorFrame, close_code: u16 },
    Closed,
}

fn hello_error(code: ErrCode, message: impl Into<String>) -> ErrorFrame {
    let mut frame = ErrorFrame::new(Some(code), message);
    frame.for_type = Some("hello".to_string());
    frame
}

fn refuse(ws: &SocketHandle, error: ErrorFrame, close_code: u16, log: String) -> HandshakeOutcome {
    create_logger("server_hub").warning(format!("reject: {log}"));
    ws.try_send_text(&json_string(&error.to_json()));
    let reason = error.code.map(|code| code.as_str()).unwrap_or("refused");
    ws.close(close_code, reason);
    HandshakeOutcome::Refused { error, close_code }
}

/// Handles the first frame of a `/sync` socket: lenient version range check,
/// hello validation, secret/host-key/avatar/client-id checks, member takeover
/// or join, welcome construction + send, and the initial broadcast (`changed`).
///
/// On refusal the `err` frame is sent and the socket is closed with the
/// documented close code before this returns; the caller only has to drop the
/// socket/task. On `Welcomed` the returned [`SyncConnectionState`] is used for
/// [`handle_sync_text`] / [`connection_closed`].
pub fn handle_hello(
    hub: &mut ServerHub,
    ws: &SocketHandle,
    raw: &str,
    options: &SyncRouteOptions,
) -> HandshakeOutcome {
    match parse_hello(ws, raw, |hello| valid_secret(hub, hello)) {
        Ok(parsed) => accept_parsed_hello(hub, ws, parsed, options),
        Err(outcome) => outcome,
    }
}

pub(crate) struct ParsedHello {
    hello: HelloMessage,
    avatar: PreparedAvatar,
    proto: i64,
    captions: bool,
}

pub(crate) fn valid_secret(hub: &ServerHub, hello: &HelloMessage) -> bool {
    let secret = &hub.session().secret;
    secret.is_empty() || hello.secret == *secret || hub.is_host_key(&hello.host_key)
}

fn wrong_secret(ws: &SocketHandle, hello: &HelloMessage) -> HandshakeOutcome {
    let name = clean_member_name(&hello.user.name);
    refuse(
        ws,
        hello_error(ErrCode::Secret, "wrong secret"),
        CloseCodes::SECRET,
        format!("{name}: wrong secret"),
    )
}

pub(crate) fn parse_hello(
    ws: &SocketHandle,
    raw: &str,
    check_secret: impl FnOnce(&HelloMessage) -> bool,
) -> Result<ParsedHello, HandshakeOutcome> {
    let value: Value = match serde_json::from_str::<Value>(raw) {
        Ok(value @ Value::Object(_)) => value,
        Ok(_) => {
            let message = "bad hello: hello must be an object".to_string();
            return Err(refuse(
                ws,
                ErrorFrame::bad(Some("hello"), message.as_str()),
                CloseCodes::REFUSED,
                message,
            ));
        }
        Err(error) => {
            let message = format!("bad hello: {error}");
            return Err(refuse(
                ws,
                ErrorFrame::bad(Some("hello"), message.as_str()),
                CloseCodes::REFUSED,
                message,
            ));
        }
    };

    // The version first, read leniently: another version's hello may not
    // parse as ours.
    let range = HelloMessage::proto_range_of(&value);
    let proto = range.and_then(|range| pick_proto(range.min, range.max));
    let Some(proto) = proto else {
        let got = range.map(|range| range.max).unwrap_or(0);
        let log = match range {
            Some(range) => format!(
                "proto mismatch: got {}..{}, want {}..{}",
                range.min,
                range.max,
                RelayConstants::PROTO_MIN,
                RelayConstants::PROTO_MAX
            ),
            None => format!(
                "proto mismatch: got none, want {}..{}",
                RelayConstants::PROTO_MIN,
                RelayConstants::PROTO_MAX
            ),
        };
        return Err(refuse(
            ws,
            ErrorFrame::version(got, APP_VERSION),
            CloseCodes::VERSION,
            log,
        ));
    };

    let mut hello = match HelloMessage::from_json(&value) {
        Ok(hello) => hello,
        Err(error) => {
            let message = format!("bad hello: {}", error.message);
            return Err(refuse(
                ws,
                ErrorFrame::bad(Some("hello"), message.as_str()),
                CloseCodes::REFUSED,
                message,
            ));
        }
    };

    let captions = value["liveCaptions"] == true;
    drop(value);
    // Check credentials before spending work on a supplied picture. The
    // callback releases the room lock before the size scan, decode and hash.
    if !hello.user.avatar.is_empty() && !check_secret(&hello) {
        return Err(wrong_secret(ws, &hello));
    }
    let encoded = std::mem::take(&mut hello.user.avatar);
    if avatar_too_large(&encoded) {
        let name = clean_member_name(&hello.user.name);
        return Err(refuse(
            ws,
            hello_error(ErrCode::Rejected, "rejected: avatar too large"),
            CloseCodes::REFUSED,
            format!("{name}: avatar too large"),
        ));
    }
    let avatar = PreparedAvatar::decode(&encoded);
    Ok(ParsedHello { hello, avatar, proto, captions })
}

pub(crate) fn accept_parsed_hello(
    hub: &mut ServerHub,
    ws: &SocketHandle,
    ParsedHello { hello, avatar, proto, captions }: ParsedHello,
    options: &SyncRouteOptions,
) -> HandshakeOutcome {
    // Credentials and the current socket may have changed during decoding.
    if !valid_secret(hub, &hello) {
        return wrong_secret(ws, &hello);
    }
    let known = hub.engine.by_client(&hello.client).map(|member| {
        (
            member.token.clone(),
            member.id.clone(),
            member.seq,
            member.name.clone(),
        )
    });
    if let Some((_, member_id, seq, name)) = &known
        && hello.seq < *seq
    {
        return refuse(
            ws,
            hello_error(
                ErrCode::Stale,
                "an older connection of this app (a newer one holds it)",
            ),
            CloseCodes::STALE,
            format!("{name} ({member_id}): an older hello than the member's"),
        );
    }

    let about = format!(
        "{}{}",
        if hello.app.is_empty() {
            "no version".to_string()
        } else {
            hello.app.clone()
        },
        if hello.platform.is_empty() {
            String::new()
        } else {
            format!(" on {}", hello.platform)
        }
    );

    let (token, member_id, resumed) = if let Some((known_token, known_id, _seq, _name)) = known {
        // This app again (a reconnect, or opened anew): it takes its member
        // over, same token and id; an older socket still open is told and
        // closed.
        let token = known_token;
        if let Some(old) = hub.sockets.insert(token.clone(), Arc::clone(ws))
            && !Arc::ptr_eq(&old, ws)
        {
            let error = ErrorFrame::new(
                Some(ErrCode::Replaced),
                "this member was opened from another connection of the same app",
            );
            old.try_send_text(&json_string(&error.to_json()));
            old.close(CloseCodes::REPLACED, "replaced");
        }
        let back = hub.engine.apply_takeover_with(
            &token,
            hello.seq,
            &hello.app,
            &hello.platform,
            hello.caps,
        );
        let name = clean_member_name(&hello.user.name);
        if let Some(viewer) = hub.session_mut().tokens.get_mut(&token) {
            viewer.name = name.clone();
        }
        hub.engine.apply_prepared_profile(&token, Some(name.as_str()), Some(avatar));
        let display_name = hub
            .engine
            .members
            .get(&token)
            .map(|member| member.name.clone())
            .unwrap_or(name);
        create_logger("server_hub").info(format!(
            "{} {} ({}), {}",
            if back { "return" } else { "takeover" },
            display_name,
            known_id,
            about
        ));
        (token, known_id, true)
    } else {
        let token = hub.session_mut().issue_checked_token(&hello.user.name);
        let cleaned_name = hub
            .session()
            .tokens
            .get(&token)
            .map(|viewer| viewer.name.clone())
            .unwrap_or_default();
        let member_id = hub.engine.apply_prepared_join(
            &token,
            &cleaned_name,
            avatar,
            JoinOptions {
                client: hello.client.clone(),
                seq: hello.seq,
                app: hello.app.clone(),
                platform: hello.platform.clone(),
                caps: hello.caps,
            },
        );
        hub.sockets.insert(token.clone(), Arc::clone(ws));
        create_logger("server_hub")
            .info(format!("join {} ({}), {}", cleaned_name, member_id, about));
        (token, member_id, false)
    };

    if let Some(v) = hub
        .engine
        .group
        .as_mut()
        .and_then(|g| g.viewers.get_mut(&member_id))
    {
        v.color = hello.user.color;
    }
    let active_token = token;
    let is_host = hub.is_host_key(&hello.host_key);
    if let Some(viewer) = hub.session_mut().tokens.get_mut(&active_token) {
        viewer.is_host = is_host;
        viewer.captions = captions;
    }
    if let Some(member) = hub.engine.members.get_mut(&active_token) {
        member.host = is_host;
    }
    hub.refresh_relay_source();
    hub.refresh_member_state();
    let welcome = hub.build_welcome(
        &WelcomeParams {
            token: &active_token,
            member_id: &member_id,
            proto,
            resumed,
            feed_after: hello.feed_after,
        },
        options,
    );
    let mut wire = welcome.to_json();
    if captions {
        wire["liveCaptions"] = true.into();
    }
    let raw_welcome = json_string(&wire);
    if !ws.send_text(&raw_welcome) {
        ws.try_close();
        return HandshakeOutcome::Closed;
    }
    if captions && let Some(c) = hub.captions.as_ref().filter(|c| c.media_id == hub.engine.media_id) {
        ws.try_send_text(&captions_json(c));
    }
    hub.changed();
    HandshakeOutcome::Welcomed(WelcomeResult {
        state: SyncConnectionState::welcomed(active_token.clone()),
        token: active_token,
        member_id,
        proto,
        resumed,
        welcome,
    })
}

/// Handles one text frame on a welcomed `/sync` socket. A socket whose token
/// was taken over by another hello is ignored; any frame touches the viewer
/// and member liveness before dispatch; malformed known frames get an `err`
/// frame and leave the socket open.
pub fn handle_sync_text(
    hub: &mut ServerHub,
    state: &mut SyncConnectionState,
    ws: &SocketHandle,
    text: &str,
) {
    handle_sync_frame(hub, state, ws, prepare_sync_frame(text));
}

#[derive(Default)]
struct Pictures {
    avatar: Option<PreparedAvatar>,
    art: PreparedArt,
}

pub(crate) struct PreparedFrame {
    parsed: ParseResult<ClientFrame>,
    pictures: Pictures,
}

/// Decode and hash before acquiring the room lock. Release the encoded
/// strings here so dispatch only moves the validated bytes into place.
pub(crate) fn prepare_sync_frame(text: &str) -> PreparedFrame {
    let mut parsed = parse_client_frame_str(text);
    let mut pictures = Pictures::default();
    match &mut parsed {
        ParseResult::Frame(ClientFrame::Profile(intent)) => {
            pictures.avatar = intent.avatar.take().as_deref().map(PreparedAvatar::decode);
        }
        ParseResult::Frame(ClientFrame::Art(intent)) => {
            pictures.art = PreparedArt::decode(
                intent.poster.take().as_deref(),
                intent.banner.take().as_deref(),
            );
        }
        _ => {}
    }
    PreparedFrame { parsed, pictures }
}

/// Parsing needs no room state. Check ownership after parsing so a socket
/// replaced during a large frame cannot touch the new connection.
pub(crate) fn handle_sync_frame(
    hub: &mut ServerHub,
    state: &mut SyncConnectionState,
    ws: &SocketHandle,
    PreparedFrame { parsed, pictures }: PreparedFrame,
) {
    if !state.welcomed {
        return;
    }
    let token = state.token.clone();
    if let Some(token) = &token
        && !hub.is_current_socket(token, ws)
    {
        return;
    }
    let now = hub.engine.now();
    if let Some(token) = &token {
        if let Some(viewer) = hub.session_mut().tokens.get_mut(token) {
            viewer.touch_at(now);
        }
        hub.engine.touch(token);
    }
    let viewer_present = token
        .as_ref()
        .is_some_and(|token| hub.session().tokens.contains_key(token));
    let viewer_name = token.as_ref().and_then(|token| {
        hub.session()
            .tokens
            .get(token)
            .map(|viewer| viewer.name.clone())
    });

    let frame = match parsed {
        ParseResult::Ignored => return,
        ParseResult::Refused(error) => {
            // Frames before hello aside, an established socket has no hello
            // case: a hello frame is ignored silently.
            if error.for_type.as_deref() == Some("hello") {
                return;
            }
            if error.code == ErrCode::Bad {
                let detail = error
                    .message
                    .strip_prefix("bad message: ")
                    .unwrap_or(error.message.as_str());
                let who = match &token {
                    Some(token) => hub.who(token),
                    None => "a socket".to_string(),
                };
                create_logger("server_hub").info(format!(
                    "{who}: bad {} message: {detail}",
                    error.for_type.as_deref().unwrap_or("")
                ));
            }
            ws_err(ws, error.code, &error.message, error.for_type.as_deref());
            return;
        }
        ParseResult::Frame(frame) => frame,
    };
    dispatch_frame(
        hub,
        token.as_deref(),
        viewer_present,
        viewer_name.as_deref(),
        ws,
        frame,
        pictures,
    );
    hub.poll_events();
}

/// A sample can wait for the heartbeat only after this viewer has
/// established the current media and its gate. The engine still applies
/// every sample immediately and may veto batching by changing transport.
fn routine_report(engine: &SyncEngine, token: &str, report: &ReportMessage) -> bool {
    let Some(member) = engine.members.get(token) else { return false };
    let Some(group) = engine.group.as_ref() else { return false };
    let Some(view) = group.viewers.get(&member.id) else { return false };
    if report.event_id != engine.event_id || report.media_id != engine.media_id
        || report.error != member.error || view.loading
        || report.jf.as_ref().is_some_and(|jf| jf != &member.jf)
    {
        return false;
    }
    if !engine.live() {
        // Even paused viewers can send identical samples for hours.
        return report.edge <= 0.
            && (report.duration <= 0. || engine.duration().is_some())
            && (engine.transport == Transport::Playing
                || (view.buffered == report.buffered && view.spot == Some(report.position)));
    }

    // Keep first edges, live-window acquisition/loss, discontinuities,
    // error/skip recovery and end-of-stream on the immediate path.
    let steady = |old: f64, new: f64| {
        (0.0..=RelayConstants::DRIFT_SEEK_THRESHOLD_SECS).contains(&(new - old))
    };
    engine.transport == Transport::Playing && group.playing && group.wants_play
        && group.live_anchor.is_some()
        && view.standing == Standing::Watching && !view.gone && !view.skipped && !view.error
        && view.ended.is_none() && report.duration == 0.
        && view.edge > 0. && steady(view.edge, report.edge)
        && (view.from > 0.) == (report.from > 0.) && steady(view.from, report.from)
        && view.spot.is_some_and(|old| steady(old, report.position))
}

fn dispatch_frame(
    hub: &mut ServerHub,
    token: Option<&str>,
    viewer_present: bool,
    viewer_name: Option<&str>,
    ws: &SocketHandle,
    frame: ClientFrame,
    pictures: Pictures,
) {
    match frame {
        ClientFrame::Hello(_) => {}
        ClientFrame::Transport(intent) => {
            let Some(token) = token else { return };
            if hub.engine.apply_transport(token, intent).is_err() {
                ws_err(
                    ws,
                    ErrCode::Forbidden,
                    "only a member itself comes back in or goes AFK",
                    Some("presence"),
                );
                return;
            }
            hub.changed();
        }
        ClientFrame::Ready(_) | ClientFrame::Force(_) => {}
        ClientFrame::Seek(intent) => {
            let Some(token) = token else {
                return;
            };
            hub.engine
                .apply_seek_with(token, intent.position, intent.seq);
            hub.changed();
        }
        ClientFrame::Swap(intent) => {
            let Some(token) = token else {
                return;
            };
            // Decide under the hub lock. Only accepted manual picks open a
            // window. A queued collision never extends it or changes playback.
            let manual = intent.queue_id.is_none() && intent.restore.is_none();
            let before = hub.engine.media_id;
            if manual && hub.queue_simultaneous
                && hub.engine.media.is_some()
                && hub.engine.swap_by.as_deref().is_some_and(|by| by != token)
                && hub.last_manual_swap.is_some_and(|(id, at)| {
                    id == before && at.elapsed() < std::time::Duration::from_secs(3)
                })
            {
                if let Err(error) = queue_simultaneous_pick(hub, token, ws, intent) {
                    ws_err(ws, ErrCode::Bad, &error.message, Some("queue"));
                }
                return;
            }
            apply_swap_intent(hub, token, ws, intent);
            if hub.engine.media_id != before {
                hub.last_manual_swap = (manual && hub.queue_simultaneous)
                    .then(|| (hub.engine.media_id, std::time::Instant::now()));
            }
        }
        ClientFrame::Profile(intent) => {
            let (Some(token), true) = (token, viewer_present) else {
                return;
            };
            if let Some(c) = &intent.color
                && let Some(m) = hub.engine.members.get(token)
                && let Some(v) = hub
                    .engine
                    .group
                    .as_mut()
                    .and_then(|g| g.viewers.get_mut(&m.id))
            {
                v.color = starsync_core::transport_v17::color(c);
            }
            if let Some(name) = &intent.name
                && let Some(viewer) = hub.session_mut().tokens.get_mut(token)
            {
                viewer.name = name.clone();
            }
            hub.engine
                .apply_prepared_profile(token, intent.name.as_deref(), pictures.avatar);
            hub.changed();
        }
        ClientFrame::Art(intent) => {
            let Some(token) = token else {
                return;
            };
            if hub.engine.apply_prepared_art(token, intent.media_id, pictures.art) {
                hub.broadcast_state();
            }
        }
        ClientFrame::Report(intent) => {
            let Some(token) = token else {
                return;
            };
            let before = hub
                .engine
                .members
                .get(token)
                .map(|member| member.error.as_str())
                .unwrap_or_default();
            if intent.error != before && intent.media_id == hub.engine.media_id {
                let line = if intent.error.is_empty() {
                    format!("{}: player error cleared", hub.who(token))
                } else {
                    format!(
                        "{}: cannot play media {}: {}",
                        hub.who(token),
                        intent.media_id,
                        intent.error
                    )
                };
                create_logger("server_hub").warning(line);
            }
            let engine = &mut hub.engine;
            let transport = engine.transport;
            let routine = routine_report(engine, token, &intent);
            // A small shift in the oldest retained timestamp can cross
            // the minimum rewind window without a transport event.
            let rewind = (routine && engine.live() && intent.from > 0.)
                .then(|| engine.live_from() > 0.);
            engine.receive_report(token, &intent);
            if !routine || engine.event_id != intent.event_id || engine.transport != transport
                || rewind.is_some_and(|before| before != (engine.live_from() > 0.))
            {
                hub.changed();
            }
        }
        ClientFrame::Ping(intent) => {
            let pong = PongMessage::new(intent.client_ms, hub.engine.now().timestamp_millis());
            ws.try_send_text(&json_string(&pong.to_json()));
        }
        ClientFrame::Captions(mut c) => {
            let Some(token) = token else { return };
            let now = hub.engine.now();
            if c.media_id != hub.engine.media_id || hub.session().media.is_none()
                || !hub.session_mut().tokens.get_mut(token)
                    .is_some_and(|v| v.accept_captions(now, c.cues.is_empty())) {
                return;
            }
            let Some(member) = hub.engine.members.get(token) else { return };
            c.from_id.clone_from(&member.id);
            // One publisher per item. Only the owner can withdraw. Keep a
            // snapshot across disconnects, but allow another publisher to take over.
            let owner = hub.captions.as_ref().filter(|s| s.media_id == c.media_id);
            if c.cues.is_empty() && !owner.is_some_and(|s| s.from_id == c.from_id) {
                return;
            }
            if let Some(current) = owner {
                if current.from_id != c.from_id && hub.sockets.keys().any(|k|
                    hub.engine.members.get(k).is_some_and(|m|m.id == current.from_id)) {
                    ws.try_send_text(&captions_json(current));
                    return;
                }
                if current == &c { return; }
            }
            let snapshot = (!c.cues.is_empty()).then_some(c.media_id);
            let raw = captions_json(&c).into();
            hub.captions = (!c.cues.is_empty()).then_some(c);
            for (key, socket) in &hub.sockets {
                if hub.session().tokens.get(key).is_some_and(|v| v.captions) {
                    socket.broadcast(&raw, snapshot);
                }
            }
        }
        ClientFrame::Chat(intent) => {
            let from = viewer_name.unwrap_or("?");
            let from_id = token
                .and_then(|token| hub.engine.members.get(token))
                .map(|member| member.id.clone())
                .unwrap_or_default();
            hub.broadcast_chat(from, &intent.text, &from_id);
        }
        ClientFrame::Presence(intent) => {
            let Some(token) = token else {
                return;
            };
            let refused =
                hub.engine
                    .apply_presence_with(token, &intent.target, intent.state, intent.reason);
            if let Some(code) = refused {
                ws_err(
                    ws,
                    code,
                    "only a member itself comes back in",
                    Some("presence"),
                );
            }
            hub.changed();
        }
        ClientFrame::Bye(_) => {
            let Some(token) = token else {
                return;
            };
            create_logger("server_hub").info(format!("bye from {}", hub.who(token)));
            hub.bye(token);
        }
        ClientFrame::Nudge(intent) => {
            let Some(token) = token else {
                return;
            };
            hub.nudge(token, &intent.target);
        }
        ClientFrame::Queue(intent) => {
            let Some(token) = token else {
                return;
            };
            if let Err(error) = handle_queue_intent(hub, token, ws, &intent) {
                let who = hub.who(token);
                create_logger("server_hub")
                    .info(format!("{who}: bad queue message: {}", error.message));
                ws_err(
                    ws,
                    ErrCode::Bad,
                    &format!("bad message: {}", error.message),
                    Some("queue"),
                );
            }
        }
    }
}

fn queue_simultaneous_pick(
    hub: &mut ServerHub,
    token: &str,
    ws: &SocketHandle,
    swap: SwapIntent,
) -> Result<(), ProtocolException> {
    let media = swap.media;
    let key = swap.queue_key.unwrap_or_default();
    let how = if media.jellyfin.is_some() {
        QueueHow::Jellyfin
    } else if media.relay.as_ref().is_some_and(|r| r.fetch) {
        QueueHow::Server
    } else if media.relay.is_none() && media.url.is_some() {
        QueueHow::Direct
    } else if key.starts_with("f_") {
        QueueHow::File
    } else if key.starts_with("l_") {
        QueueHow::Through
    } else {
        // Older relay senders cannot recover the source by key.
        return Err(ProtocolException::new(
            "Someone just started a video. Add yours to Up next.",
        ));
    };
    let mut item = QueueItem::new(media, how, "");
    item.key = key;
    item.duration = item.media.duration;
    if let Some(reference) = &item.media.jellyfin {
        item.title = reference.title.clone();
        item.sub = reference.subtitle.clone().unwrap_or_default();
        item.duration = reference.runtime_secs.unwrap_or(item.duration);
    }
    handle_queue_intent(hub, token, ws, &QueueIntent::add(item))
}

fn apply_swap_intent(hub: &mut ServerHub, token: &str, ws: &SocketHandle, swap: SwapIntent) {
    let SwapIntent {
        media: mut parsed,
        queue_id,
        restore,
        ..
    } = swap;
    if restore.is_some() && hub.engine.media.is_some() {
        create_logger("server_hub").info(format!(
            "restore by {} ignored: media is up already",
            hub.who(token)
        ));
        return;
    }
    let mut log_line = format!(
        "swap by {}: \"{}\" {}",
        hub.who(token),
        parsed.name,
        swap_kind(&parsed)
    );
    if let Some(queue_id) = &queue_id {
        log_line.push_str(&format!(" (Up next {queue_id})"));
    }
    if let Some(restore) = &restore {
        log_line.push_str(&format!(
            " (restored at {:.1} s, {})",
            restore.position, restore.transport
        ));
    }
    create_logger("server_hub").info(log_line);

    if let Some(queue_id) = &queue_id {
        // Already put up by someone else: nothing to do.
        if !hub.engine.queue.has(queue_id) {
            return;
        }
        // A server-fetched item's link never left the server.
        let hidden = hub.engine.queue.private_url_of(queue_id).map(str::to_owned);
        if let Some(hidden) = hidden
            && parsed.url.as_deref().unwrap_or("").is_empty()
        {
            let old = parsed;
            parsed = HelloMedia {
                live: Default::default(),
                name: old.name,
                size: old.size,
                duration: old.duration,
                url: Some(hidden),
                jellyfin: None,
                relay: old.relay,
                r#ref: old.r#ref,
            };
        }
    }

    if let Some(raw_ref) = parsed.jellyfin.clone() {
        // By reference only: no URL (it could carry a token) is stored or
        // broadcast for Jellyfin media.
        let reference = sanitize_jellyfin_ref(&raw_ref);
        // Relayed for viewers without access: from the swapper's machine
        // (its own sign-in never leaves it).
        let relay_req = match parsed.relay.as_ref() {
            None => None,
            Some(relay) if relay.fetch => None,
            Some(relay) => Some(relay.clone()),
        };
        // Up next's warm relay of this item carries on as its relay.
        let promoted = if relay_req.is_some() && reference.is_some() {
            hub.take_warm(queue_id.as_deref(), token, false, &[])
        } else {
            None
        };
        let media_opt = match &reference {
            None => None,
            Some(reference) => {
                let raw_name = if parsed.name.is_empty() {
                    reference.title.clone()
                } else {
                    parsed.name.clone()
                };
                let name = promoted
                    .as_ref()
                    .map(|relay| relay.name())
                    .unwrap_or_else(|| sanitize_media_name(&raw_name));
                let relay_model = match &relay_req {
                    None => None,
                    Some(_) => Some(match &promoted {
                        Some(relay) => hub.promoted_relay(relay, queue_id.as_deref().unwrap_or("")),
                        None => hub.relay_for(token, &MediaRelay::default()),
                    }),
                };
                Some(HelloMedia {
                    live: Default::default(),
                    name,
                    size: parsed.size,
                    duration: parsed.duration,
                    url: None,
                    jellyfin: Some(reference.clone()),
                    relay: relay_model,
                    r#ref: parsed.r#ref.clone(),
                })
            }
        };
        let Some(media) = media_opt else {
            if let Some(relay) = promoted {
                relay.dispose();
            }
            ws_err(ws, ErrCode::Bad, "bad swap media", Some("swap"));
            return;
        };
        if !hub
            .engine
            .apply_swap_with(token, media.clone(), queue_id.as_deref(), restore.as_ref())
        {
            if let Some(relay) = promoted {
                relay.dispose();
            }
            ws_err(ws, ErrCode::Bad, "bad swap media", Some("swap"));
            return;
        }
        let media_id = hub.engine.media_id;
        hub.session_mut().media = Some(SessionMedia {
            name: media.name.clone(),
            size: media.size,
            duration: media.duration,
            url: None,
            file: None,
            jellyfin: reference,
            media_id,
        });
        let next_relay = match (relay_req, promoted) {
            (None, _) => None,
            (Some(_), Some(relay)) => {
                relay.promote(media_id);
                Some(relay)
            }
            (Some(_), None) => Some(member_relay(hub, token, &media.name, &[])),
        };
        hub.set_relay(next_relay);
        hub.refresh_member_state();
        hub.changed();
        return;
    }

    if let Some(relay_req) = parsed.relay.clone() {
        // Relayed file or link: no URL is stored or broadcast (a link may be
        // private to the swapper; the server keeps a fetched one to itself).
        let name = sanitize_media_name(if parsed.name.is_empty() {
            "media"
        } else {
            &parsed.name
        });
        let link = parsed.url.as_deref().and_then(|raw| Url::parse(raw).ok());
        let fetch_url = if relay_req.fetch {
            let Some(url) = link.as_ref() else {
                ws_err(
                    ws,
                    ErrCode::Bad,
                    "relay fetch needs an http(s) url",
                    Some("swap"),
                );
                return;
            };
            let valid = (url.scheme() == "http" || url.scheme() == "https")
                && url.host_str().is_some_and(|host| !host.is_empty());
            if !valid {
                ws_err(
                    ws,
                    ErrCode::Bad,
                    "relay fetch needs an http(s) url",
                    Some("swap"),
                );
                return;
            }
            Some(url.clone())
        } else {
            None
        };
        // The server would fetch any address it can reach (its own network,
        // a VPN) for whoever asks: only for members who know the password.
        if relay_req.fetch && hub.session().secret.is_empty() {
            ws_err(
                ws,
                ErrCode::Rejected,
                "server fetch needs a server password",
                Some("swap"),
            );
            return;
        }
        // Up next's warm relay of this item carries on as its relay (its
        // buffer, its feed, its `/r/.../<queueId>/` URLs).
        let promoted = hub.take_warm(
            queue_id.as_deref(),
            token,
            relay_req.fetch,
            &relay_req.tracks,
        );
        let shown = promoted
            .as_ref()
            .map(|relay| relay.name())
            .unwrap_or_else(|| name.clone());
        let relay_model = match &promoted {
            Some(relay) => hub.promoted_relay(relay, queue_id.as_deref().unwrap_or("")),
            None => hub.relay_for(token, &relay_req),
        };
        let media = HelloMedia {
            live: Default::default(),
            name: shown.clone(),
            size: parsed.size,
            duration: parsed.duration,
            url: None,
            jellyfin: None,
            relay: Some(relay_model),
            r#ref: parsed.r#ref.clone(),
        };
        if !hub
            .engine
            .apply_swap_with(token, media, queue_id.as_deref(), restore.as_ref())
        {
            if let Some(relay) = promoted {
                relay.dispose();
            }
            ws_err(ws, ErrCode::Bad, "bad swap media", Some("swap"));
            return;
        }
        let media_id = hub.engine.media_id;
        hub.session_mut().media = Some(SessionMedia {
            name: shown.clone(),
            size: parsed.size,
            duration: parsed.duration,
            url: None,
            file: None,
            jellyfin: None,
            media_id,
        });
        let events = hub.events_handle();
        let fail_ws = Arc::clone(ws);
        let fail_name = shown.clone();
        let on_fail: FailFn = Arc::new(move |why: String| {
            events.push(HubEvent::FetchFailed {
                name: fail_name.clone(),
                reason: why,
                ws: Arc::clone(&fail_ws),
            });
        });
        let active: Arc<dyn ActiveRelay> = if let Some(relay) = promoted {
            relay.promote(media_id);
            if relay.fetch() {
                relay.set_on_fail(Some(on_fail));
            }
            relay
        } else if let Some(url) = fetch_url {
            let notifier = RelayLiveNotifier::new(hub.events_handle());
            let relay = hub.relay_factory.fetch_link(RelayFetchRequest {
                media_id,
                name: name.clone(),
                url,
                yt_dlp: hub.yt_dlp.clone(),
                queue_id: None,
                on_live_changed: notifier.callback(),
                on_fail: Some(on_fail),
            });
            notifier.attach(&relay);
            relay
        } else {
            member_relay(hub, token, &name, &relay_req.tracks)
        };
        hub.set_relay(Some(active));
        hub.refresh_member_state();
        hub.changed();
        return;
    }

    let intent_media = HelloMedia {
        live: parsed.live && parsed.url.is_some(),
        name: sanitize_media_name(&parsed.name),
        size: parsed.size,
        duration: parsed.duration,
        url: parsed.url.clone(),
        jellyfin: None,
        relay: None,
        r#ref: parsed.r#ref.clone(),
    };
    // This URL is broadcast to other members and opened directly in mpv.
    // Local files and member relays take the branches above instead.
    if let Some(raw) = intent_media.url.as_deref().filter(|url| !url.is_empty()) {
        let safe = raw.trim() == raw
            && !raw.chars().any(char::is_control)
            && (raw.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
                || raw.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://")))
            && Url::parse(raw).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some_and(|host| !host.is_empty())
            });
        if !safe {
            ws_err(ws, ErrCode::Bad, "swap needs an http(s) url", Some("swap"));
            return;
        }
    }
    let current = hub.session().media.clone();
    let matches_file = current.as_ref().is_some_and(|current| {
        current.file.is_some()
            && current.name == intent_media.name
            && current.size == intent_media.size
    });
    if !matches_file && intent_media.url.as_deref().unwrap_or("").is_empty() {
        ws_err(
            ws,
            ErrCode::Bad,
            "swap needs a url or the hosted file",
            Some("swap"),
        );
        return;
    }
    if !hub.engine.apply_swap_with(
        token,
        intent_media.clone(),
        queue_id.as_deref(),
        restore.as_ref(),
    ) {
        ws_err(ws, ErrCode::Bad, "bad swap media", Some("swap"));
        return;
    }
    hub.set_relay(None);
    let media_id = hub.engine.media_id;
    if matches_file {
        if let Some(current) = current {
            hub.session_mut().media = Some(SessionMedia {
                name: current.name,
                size: current.size,
                duration: intent_media.duration,
                url: intent_media.url.clone(),
                file: current.file,
                jellyfin: None,
                media_id,
            });
        }
    } else {
        hub.session_mut().media = Some(SessionMedia {
            name: intent_media.name,
            size: intent_media.size,
            duration: intent_media.duration,
            url: intent_media.url.clone(),
            file: None,
            jellyfin: None,
            media_id,
        });
    }
    hub.refresh_member_state();
    hub.changed();
}

fn member_relay(
    hub: &ServerHub,
    token: &str,
    name: &str,
    tracks: &[RelayTrackSpec],
) -> Arc<dyn ActiveRelay> {
    let media_id = hub.engine.media_id;
    let source_id = hub
        .engine
        .members
        .get(token)
        .map(|member| member.id.clone())
        .unwrap_or_default();
    let notifier = RelayLiveNotifier::new(hub.events_handle());
    let relay = hub.relay_factory.member_relay(RelayMemberRequest {
        media_id,
        name: name.to_string(),
        source_token: Some(token.to_string()),
        source_id,
        tracks: tracks.to_vec(),
        queue_id: None,
        warm: false,
        on_live_changed: notifier.callback(),
    });
    notifier.attach(&relay);
    relay
}

fn is_http_url(url: Option<&str>) -> bool {
    let Some(url) = url else {
        return false;
    };
    match Url::parse(url) {
        Ok(url) => {
            (url.scheme() == "http" || url.scheme() == "https")
                && url.host_str().is_some_and(|host| !host.is_empty())
        }
        Err(_) => false,
    }
}

fn valid_queue_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    (8..=64).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
}

/// An added queue item as the server keeps it: names cleaned like a swap's,
/// how it plays checked against what it carries, a server-fetched link's URL
/// taken out (`private_url`: never broadcast). `Err` carries the reason for
/// the sender (`ProtocolException`, wrapped into `bad message: ...`).
pub fn clean_queue_add(
    raw: QueueItem,
    server_has_password: bool,
) -> Result<(QueueItem, Option<String>), ProtocolException> {
    let media = raw.media.clone();
    let mut name = sanitize_media_name(&media.name);
    let reference = media.jellyfin.clone();
    let item: QueueItem;
    let mut private_url: Option<String> = None;
    if reference.is_some() || raw.how == QueueHow::Jellyfin {
        let Some(clean) = reference.as_ref().and_then(sanitize_jellyfin_ref) else {
            return Err(ProtocolException::new("bad queue item"));
        };
        if name.is_empty() {
            name = clean.title.clone();
        }
        let item_media = HelloMedia {
            live: Default::default(),
            name: name.clone(),
            size: 0,
            duration: 0.0,
            url: None,
            jellyfin: Some(clean),
            relay: None,
            r#ref: media.r#ref.clone(),
        };
        item = QueueItem::new(item_media, QueueHow::Jellyfin, "");
    } else {
        match raw.how {
            QueueHow::Direct => {
                if !is_http_url(media.url.as_deref()) {
                    return Err(ProtocolException::new("a queued link needs an http(s) url"));
                }
                let item_media = HelloMedia {
                    live: Default::default(),
                    name: name.clone(),
                    size: 0,
                    duration: 0.0,
                    url: media.url.clone(),
                    jellyfin: None,
                    relay: None,
                    r#ref: media.r#ref.clone(),
                };
                item = QueueItem::new(item_media, raw.how, "");
            }
            QueueHow::Server => {
                if !is_http_url(media.url.as_deref()) {
                    return Err(ProtocolException::new("relay fetch needs an http(s) url"));
                }
                if !server_has_password {
                    return Err(ProtocolException::new(
                        "server fetch needs a server password",
                    ));
                }
                private_url = media.url.clone();
                let item_media = HelloMedia {
                    live: Default::default(),
                    name: name.clone(),
                    size: 0,
                    duration: 0.0,
                    url: None,
                    jellyfin: None,
                    relay: Some(MediaRelay {
                        fetch: true,
                        ..MediaRelay::default()
                    }),
                    r#ref: media.r#ref.clone(),
                };
                item = QueueItem::new(item_media, raw.how, "");
            }
            QueueHow::Through | QueueHow::File => {
                if !valid_queue_key(&raw.key) {
                    return Err(ProtocolException::new("a queued item of yours needs a key"));
                }
                let size = if media.size < 0 { 0 } else { media.size };
                let item_media = HelloMedia {
                    live: Default::default(),
                    name: name.clone(),
                    size,
                    duration: 0.0,
                    url: None,
                    jellyfin: None,
                    relay: None,
                    r#ref: media.r#ref.clone(),
                };
                let mut created = QueueItem::new(item_media, raw.how, "");
                created.key = raw.key.clone();
                item = created;
            }
            QueueHow::Jellyfin => {
                return Err(ProtocolException::new("bad queue item"));
            }
        }
    }
    let mut title = clean_queue_text(&sanitize_media_name(&raw.title));
    if title.is_empty() {
        title = clean_queue_text(if item.media.name.is_empty() {
            "media"
        } else {
            &item.media.name
        });
    }
    let sub = clean_queue_text(&sanitize_media_name(&raw.sub));
    let auto = raw.auto;
    let for_media = if auto { raw.for_media } else { 0 };
    let cleaned = item.copy_with(
        None,
        None,
        Some(title),
        Some(sub),
        Some(raw.duration),
        None,
        None,
        None,
        None,
        Some(auto),
        Some(for_media),
    );
    Ok((cleaned, private_url))
}

/// Applies one `queue` message from `token`; a refused add answers the
/// sender with `err` (the socket stays open). Clean-up failures come back as
/// a `ProtocolException` for the caller to turn into `bad message: ...`.
pub fn handle_queue_intent(
    hub: &mut ServerHub,
    token: &str,
    ws: &SocketHandle,
    intent: &QueueIntent,
) -> Result<(), ProtocolException> {
    let logger = create_logger("queue");
    let mut changed = false;
    match intent.op.as_str() {
        "add" => {
            let Some(raw_item) = intent.item.as_ref() else {
                return Err(ProtocolException::new("queue add needs an item"));
            };
            let server_has_password = !hub.session().secret.is_empty();
            let (item, private_url) = clean_queue_add(raw_item.clone(), server_has_password)?;
            let thumb = if intent.thumb.is_empty() {
                None
            } else {
                decode_picture(&intent.thumb, RelayConstants::MAX_POSTER_BYTES)
            };
            let refused =
                hub.engine
                    .apply_queue_add_at(token, item.clone(), intent.next, private_url, thumb);
            if let Some(refused) = refused {
                logger.info(format!(
                    "{}: add \"{}\" ({}) refused: {}",
                    hub.who(token),
                    item.title,
                    item.how.name(),
                    refused.message
                ));
                ws_err(ws, refused.code, &refused.message, Some("queue"));
                return Ok(());
            }
            let extra = if item.auto {
                format!(", continues media {}", item.for_media)
            } else if intent.next {
                ", next".to_string()
            } else {
                String::new()
            };
            logger.info(format!(
                "{}: add \"{}\" ({}{})",
                hub.who(token),
                item.title,
                item.how.name(),
                extra
            ));
            changed = true;
        }
        "move" => {
            changed = hub.engine.apply_queue_move(token, &intent.id, intent.to);
        }
        "remove" => {
            changed = hub
                .engine
                .apply_queue_remove_with_reason(token, &intent.id, &intent.why);
        }
        "play" => {
            changed = hub.engine.apply_queue_play(token, &intent.id);
        }
        "skip" => {
            changed = hub.engine.apply_queue_play(token, "");
        }
        "cancel" => {
            changed = hub.engine.apply_queue_cancel(token);
        }
        _ => {}
    }
    if intent.op != "add" {
        let id_part = if intent.id.is_empty() {
            String::new()
        } else {
            format!(" {}", intent.id)
        };
        let to_part = if intent.op == "move" {
            format!(" to {}", intent.to)
        } else {
            String::new()
        };
        let change_part = if changed {
            String::new()
        } else {
            " (no change)".to_string()
        };
        logger.info(format!(
            "{}: {}{}{}{}",
            hub.who(token),
            intent.op,
            id_part,
            to_part,
            change_part
        ));
    }
    if changed {
        hub.changed();
    }
    Ok(())
}

/// The socket's read side ended (peer close/error/task finish): calls
/// [`ServerHub::socket_closed`] for a welcomed connection.
pub fn connection_closed(hub: &mut ServerHub, state: &SyncConnectionState, ws: &SocketHandle) {
    if let Some(token) = &state.token {
        hub.socket_closed(token, ws);
    }
}

impl ServerHub {
    /// [`handle_hello`] bound to this hub.
    pub fn accept_hello(
        &mut self,
        ws: &SocketHandle,
        raw: &str,
        options: &SyncRouteOptions,
    ) -> HandshakeOutcome {
        handle_hello(self, ws, raw, options)
    }

    /// [`handle_sync_text`] bound to this hub.
    pub fn accept_text(&mut self, state: &mut SyncConnectionState, ws: &SocketHandle, text: &str) {
        handle_sync_text(self, state, ws, text);
    }

    /// [`connection_closed`] bound to this hub.
    pub fn accept_closed(&mut self, state: &SyncConnectionState, ws: &SocketHandle) {
        connection_closed(self, state, ws);
    }

    /// [`handle_queue_intent`] bound to this hub.
    pub fn accept_queue_intent(
        &mut self,
        token: &str,
        ws: &SocketHandle,
        intent: &QueueIntent,
    ) -> Result<(), ProtocolException> {
        handle_queue_intent(self, token, ws, intent)
    }
}
