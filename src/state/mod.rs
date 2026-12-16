//! The app model: the mpv session slot, the local player counters and
//! the live sync side. `view/` builds trees from this; handlers call
//! the methods here (and the coordinator's) instead of growing logic
//! in builders.

use std::sync::Arc;

use mpv_session::Session;
use rune::{TextEdit, Waker};
use starsync_core::{ClientMsg, InviteLink};

use starsync_core::{Presence, SpaceAction, SpaceGesture};

use crate::media::relay_source::{RelaySourceHandle, ServeSpec, ServeTrack, SourceEvent};
use crate::media::source::{HttpRangeSource, LocalFileSource};
use crate::media::MediaOpener;
use crate::sync::coordinator::{Coordinator, SourceAction};
use crate::sync::link::Link;
use crate::sync::session_sink::{RealBackend, SessionSink};
use crate::sync::{ConnIntent, Connection, ConnectParams, IdentityStore};

pub(crate) mod settings;
pub(crate) use settings::ConnectSettings;

/// The live connection side: transport + state machine + coordinator.
/// Created in `setup` when auto-join env/argv say so (see `sync_target`
/// in `main.rs`), or by the home screen's Connect action. The link is
/// a trait object so tests can inject a fake (`FakeLink`,
/// `RecordingLink`): `Link` is object-safe (all methods take
/// `&mut self`/`&self`), and neither the runtime nor the poll loop
/// asks for `Send` on the state, so no extra bound is needed.
pub(crate) struct SyncSide {
    pub(crate) link: Box<dyn Link>,
    pub(crate) conn: Connection,
    pub(crate) coord: Coordinator,
    pub(crate) waker: Waker,
    pub(crate) audio: bool,
    /// Page-link resolution (yt-dlp subprocess; tests inject a fake).
    pub(crate) opener: Box<dyn MediaOpener>,
}

pub(crate) struct State {
    pub(crate) session: Option<Session>,
    pub(crate) paused: bool,
    pub(crate) volume: f64,
    pub(crate) muted: bool,
    pub(crate) rate: f64,
    pub(crate) position: f64,
    pub(crate) duration: f64,
    pub(crate) buffered: f64,
    pub(crate) hwdec: String,
    pub(crate) hwdec_seen: String,
    pub(crate) ao: String,
    pub(crate) modifier: Option<u64>,
    pub(crate) error: Option<String>,
    pub(crate) status: String,
    pub(crate) video_size: (f32, f32),
    pub(crate) last_sample: f64,
    pub(crate) sync: Option<SyncSide>,
    /// Chat lines accumulated for the next slice's panel (the buffer
    /// itself lives in the coordinator).
    pub(crate) chat_count: usize,
    // -- home / connect screen --------------------------------------
    /// Waker from `setup`, kept for dialling a `WsLink` from a handler.
    pub(crate) waker: Option<Waker>,
    /// Whether sessions opened from here may open audio (headless
    /// tooling forces silent; set in `setup`).
    pub(crate) audio_flag: bool,
    /// The identity handed to the next `Connection` (taken on connect,
    /// returned on leave so `seq` keeps rising across connects).
    pub(crate) identity: Option<IdentityStore>,
    /// Test seam: the link the next connect uses instead of a `WsLink`.
    pub(crate) inject_link: Option<Box<dyn Link>>,
    /// Test seam: the opener the next connect uses instead of the
    /// yt-dlp subprocess resolver.
    pub(crate) inject_opener: Option<Box<dyn MediaOpener>>,
    pub(crate) settings: ConnectSettings,
    pub(crate) home_address: TextEdit,
    pub(crate) home_password: TextEdit,
    pub(crate) home_name: TextEdit,
    /// A cold-start invite link awaiting the user's Join/Not now.
    pub(crate) offer: Option<InviteLink>,
    /// Outbound frames queued by handlers, flushed by `poll`.
    pub(crate) pending_out: Vec<ClientMsg>,
    /// A clip opened with no sync side (the spike's local-file mode)
    /// shows the session screen instead of home.
    pub(crate) local_clip_mode: bool,
    // -- session screen ---------------------------------------------
    pub(crate) space: SpaceGesture,
    /// `Tx::clock` stamp of the current Space press (hold timing).
    pub(crate) space_down_clock: Option<f64>,
    pub(crate) chat_open: bool,
    pub(crate) chat_seen: usize,
    pub(crate) chat_draft: TextEdit,
    pub(crate) swap_open: bool,
    pub(crate) swap_url_text: TextEdit,
    /// The relay source channel handle (created on first serve;
    /// stopped on leave/cancel/new session).
    pub(crate) relay_source: Option<RelaySourceHandle>,
    /// Source-channel note for the status line (`passing it on…`,
    /// cannot-pass-on, stopped warnings), in plain words.
    pub(crate) source_note: Option<String>,
    /// `STARSYNC_PUT_UP_FILE` (spike wiring): a file to put up
    /// relayed as soon as the session is online, then cleared.
    pub(crate) put_up_pending: Option<String>,
    /// Through-me link probe in flight (its generation + URL);
    /// the coordinator decision routes link swaps here when not
    /// alone, and `poll_link_probes` lands the relayed swap.
    pub(crate) probe_seq: u64,
    pub(crate) probe_url: Option<String>,
    /// Member id whose person panel is open, if any.
    pub(crate) selected_member: Option<String>,
    /// Local scrub preview position while the seek bar is dragged.
    pub(crate) scrub_pos: Option<f64>,
    /// Last laid-out seek-bar width (positions the thumb knob).
    pub(crate) seek_width: f32,
    /// `Tx::clock` of the last pointer move over the session screen.
    pub(crate) last_pointer_at: Option<f64>,
    pub(crate) transport_visible: bool,
    pub(crate) fullscreen: bool,
    /// Last fullscreen value actually applied via `Tx` (polled).
    pub(crate) fullscreen_applied: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            session: None,
            paused: false,
            volume: 100.0,
            muted: false,
            rate: 1.0,
            position: 0.0,
            duration: 0.0,
            buffered: 0.0,
            hwdec: String::new(),
            hwdec_seen: String::new(),
            ao: String::new(),
            modifier: None,
            error: None,
            status: "0.0 / 0.0s · buffered 0.0s · hwdec: -".to_owned(),
            video_size: (880.0, 480.0),
            last_sample: 0.0,
            sync: None,
            chat_count: 0,
            waker: None,
            audio_flag: true,
            identity: None,
            inject_link: None,
            inject_opener: None,
            settings: ConnectSettings::ephemeral(),
            home_address: TextEdit::new(""),
            home_password: TextEdit::new(""),
            home_name: TextEdit::new(""),
            offer: None,
            pending_out: Vec::new(),
            local_clip_mode: false,
            space: SpaceGesture::new(),
            space_down_clock: None,
            chat_open: false,
            chat_seen: 0,
            chat_draft: TextEdit::new(""),
            swap_open: false,
            swap_url_text: TextEdit::new(""),
            relay_source: None,
            source_note: None,
            put_up_pending: None,
            probe_seq: 0,
            probe_url: None,
            selected_member: None,
            scrub_pos: None,
            seek_width: 0.0,
            last_pointer_at: None,
            transport_visible: true,
            fullscreen: false,
            fullscreen_applied: false,
        }
    }
}

/// `host:port` as typed (IPv6 in brackets); a bare host means the
/// invite-link default port. `None` for an empty/unusable address.
pub(crate) fn parse_address(text: &str) -> Option<(String, u16)> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = text.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        if host.is_empty() {
            return None;
        }
        let after = &rest[close + 1..];
        if after.is_empty() {
            return Some((host.to_owned(), starsync_core::invite::DEFAULT_INVITE_PORT));
        }
        let port: u16 = after.strip_prefix(':')?.trim().parse().ok()?;
        if port == 0 {
            return None;
        }
        return Some((host.to_owned(), port));
    }
    match text.rsplit_once(':') {
        Some((host, port)) if !host.trim().is_empty() => {
            if let Ok(port) = port.trim().parse::<u16>() {
                if port == 0 {
                    return None;
                }
                return Some((host.trim().to_owned(), port));
            }
            Some((text.to_owned(), starsync_core::invite::DEFAULT_INVITE_PORT))
        }
        _ => Some((text.to_owned(), starsync_core::invite::DEFAULT_INVITE_PORT)),
    }
}

/// The file name of [path] (Dart `file.uri.pathSegments.last`):
/// after the last slash, else the whole text.
pub(crate) fn file_name_of(path: &str) -> String {
    let tail = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if tail.is_empty() {
        path.to_owned()
    } else {
        tail.to_owned()
    }
}

/// A direct link's display name when no title came back (the
/// coordinator's swap_url tail rule).
fn link_swap_name(url: &str) -> String {
    let tail = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .rsplit('/')
        .next()
        .unwrap_or("");
    if tail.is_empty() {
        url.to_owned()
    } else {
        tail.to_owned()
    }
}

/// The serve spec for a claimed origin (the app side of a
/// coordinator Start): a file reads locally; a link's tracks read
/// over HTTP ranges (their headers never leave this machine).
fn serve_spec(
    origin: &starsync_core::MediaOrigin,
    name: &str,
    duration: f64,
    host: &str,
    port: u16,
    token: &str,
) -> ServeSpec {
    use starsync_core::MediaOrigin;
    let tracks = match origin {
        MediaOrigin::File { path } => vec![ServeTrack {
            kind: String::new(),
            source: std::sync::Arc::new(LocalFileSource::new(path)),
        }],
        MediaOrigin::Link { tracks, .. } => tracks
            .iter()
            .map(|t| ServeTrack {
                kind: t.kind.clone(),
                // known_size is swap metadata only; the source
                // re-probes the authoritative length for its info
                // (Dart HttpRelayBytes.size), exactly as at swap.
                source: std::sync::Arc::new(HttpRangeSource::with_chunk(
                    t.url.clone(),
                    t.headers.clone(),
                    t.chunk_size,
                )),
            })
            .collect(),
        // A pasted-link Jellyfin swap serves its link's bytes
        // (Dart origin.link, session_media openJellyfin); a pick
        // serves the resolved own stream, which this slice does
        // not wire into a Start yet (see slice report).
        MediaOrigin::Jellyfin { link, .. } => match link {
            Some(url) => vec![ServeTrack {
                kind: String::new(),
                source: std::sync::Arc::new(HttpRangeSource::new(url.clone(), Vec::new())),
            }],
            None => Vec::new(),
        },
    };
    ServeSpec {
        host: host.to_owned(),
        port,
        token: token.to_owned(),
        name: name.to_owned(),
        duration,
        tracks,
    }
}

impl State {
    /// The session screen shows while online (or reconnecting after
    /// having been online) and in local-clip mode; home shows while
    /// closed/connecting/refused so retry/cancel stay reachable.
    pub(crate) fn in_session(&self) -> bool {
        if self.local_clip_mode && self.sync.is_none() {
            return true;
        }
        match &self.sync {
            Some(side) => side.conn.state().online() || side.conn.state().retrying(),
            None => false,
        }
    }

    /// Queue outbound frames from a handler; `poll` flushes them.
    pub(crate) fn send_msgs(&mut self, msgs: Vec<ClientMsg>) {
        self.pending_out.extend(msgs);
    }

    /// Prefill the home fields from the persisted last-used values.
    pub(crate) fn prefill_from_settings(&mut self) {
        self.home_name = TextEdit::new(&self.settings.name.clone());
        self.home_address = TextEdit::new(&self.settings.address.clone());
        self.home_password = TextEdit::new(&self.settings.password.clone());
    }

    /// Start connecting with an explicit link (production handlers
    /// build a `WsLink` and route here via `connect_from_home`).
    pub(crate) fn begin_connect_with(
        &mut self,
        params: ConnectParams,
        link: Box<dyn Link>,
        waker: Waker,
    ) {
        let identity = self
            .identity
            .take()
            .unwrap_or_else(IdentityStore::ephemeral);
        let audio = self.audio_flag;
        let opener: Box<dyn MediaOpener> = match self.inject_opener.take() {
            Some(opener) => opener,
            None => Box::new(crate::media::YtDlpResolver::new(waker.clone())),
        };
        let mut side = SyncSide {
            link,
            conn: Connection::new(params, identity),
            coord: Coordinator::new(),
            waker,
            audio,
            opener,
        };
        let now = crate::sync::now_ms();
        for intent in side.conn.begin(now) {
            apply_conn_intent(&mut side, intent);
        }
        self.sync = Some(side);
        self.offer = None;
        refresh_status(self);
    }

    /// The home Connect button: parse the fields, persist them as
    /// last-used + newest recent, and dial. No usable address: the
    /// status line stays as it is (nothing dials).
    pub(crate) fn connect_from_home(&mut self) {
        let Some((host, port)) = parse_address(&self.home_address.text) else {
            return;
        };
        let name = self.home_name.text.trim();
        let name = if name.is_empty() {
            "Rune".to_owned()
        } else {
            name.to_owned()
        };
        let address = self.home_address.text.trim().to_owned();
        let password = self.home_password.text.clone();
        self.settings.record(&name, &address, &password);
        let params = ConnectParams {
            host,
            port,
            secret: password,
            name,
        };
        let waker = self
            .waker
            .clone()
            .unwrap_or_else(|| Arc::new(|| {}) as Waker);
        let link: Box<dyn Link> = match self.inject_link.take() {
            Some(link) => link,
            None => Box::new(crate::sync::link::WsLink::new(waker.clone())),
        };
        self.begin_connect_with(params, link, waker);
    }

    /// "Retry" after a refusal: the connection schedules its next
    /// attempt (Dart `retry`); `poll`/`tick` dials when it comes due.
    pub(crate) fn retry_connect(&mut self) {
        if let Some(side) = &mut self.sync {
            let now = crate::sync::now_ms();
            for intent in side.conn.retry(now) {
                apply_conn_intent(side, intent);
            }
        }
        refresh_status(self);
    }

    /// Cancel while connecting: drop the socket and the sync side,
    /// back to a clean home form (fields keep what was typed).
    pub(crate) fn cancel_connect(&mut self) {
        self.stop_source();
        if let Some(mut side) = self.sync.take() {
            for intent in side.conn.cancel() {
                apply_conn_intent(&mut side, intent);
            }
            self.identity = Some(side.conn.identity().clone());
        }
        refresh_status(self);
    }

    /// Leave the session: `bye` goes out now, the socket drops, the
    /// home fields come back prefilled with where we were.
    pub(crate) fn leave_session(&mut self) {
        self.stop_source();
        let Some(mut side) = self.sync.take() else {
            self.local_clip_mode = false;
            return;
        };
        for msg in side.coord.leave() {
            side.link.send(&msg);
        }
        for intent in side.conn.cancel() {
            apply_conn_intent(&mut side, intent);
        }
        self.identity = Some(side.conn.identity().clone());
        if let Some(params) = side.conn.params() {
            let address = if params.host.contains(':') {
                format!("[{}]:{}", params.host, params.port)
            } else {
                format!("{}:{}", params.host, params.port)
            };
            self.home_address = TextEdit::new(&address);
            self.home_password = TextEdit::new(&params.secret);
            self.home_name = TextEdit::new(&params.name);
        }
        self.pending_out.clear();
        self.chat_count = 0;
        self.chat_open = false;
        self.chat_seen = 0;
        self.selected_member = None;
        self.swap_open = false;
        self.scrub_pos = None;
        self.space_cancel();
        self.local_clip_mode = false;
        refresh_status(self);
    }

    /// A cold-start invite link arrived: show the offer card (the
    /// fields are only prefilled on Join).
    pub(crate) fn offer_invite(&mut self, link: InviteLink) {
        self.offer = Some(link);
    }

    /// Join from the offer card: prefill address/password from the
    /// link (the typed name stays), then connect.
    pub(crate) fn join_offer(&mut self) {
        let Some(link) = self.offer.take() else {
            return;
        };
        self.home_address = TextEdit::new(&link.address());
        self.home_password = TextEdit::new(link.password.as_deref().unwrap_or(""));
        self.connect_from_home();
    }

    pub(crate) fn dismiss_offer(&mut self) {
        self.offer = None;
    }

    /// A recent row was picked: fill the form from it.
    pub(crate) fn apply_recent(&mut self, index: usize) {
        let Some(recent) = self.settings.recents.get(index).cloned() else {
            return;
        };
        self.home_name = TextEdit::new(&recent.name);
        self.home_address = TextEdit::new(&recent.address);
        self.home_password = TextEdit::new(&recent.password);
    }

    /// Plain-words status for the home screen: connection state (plus
    /// the last non-terminal error), never the password.
    pub(crate) fn connect_status_text(&self) -> String {
        match &self.sync {
            None => "not connected".to_owned(),
            Some(side) => match side.conn.last_error() {
                Some(error) if !error.is_empty() => {
                    format!("{} · {error}", side.conn.state().label())
                }
                _ => side.conn.state().label(),
            },
        }
    }
}

/// Apply one `Connection` intent to a side's link.
pub(crate) fn apply_conn_intent(side: &mut SyncSide, intent: ConnIntent) {
    match intent {
        ConnIntent::Dial(msg) => {
            if let Some(params) = side.conn.params() {
                side.link.connect(&params.host.clone(), params.port, &msg);
            }
        }
        ConnIntent::Drop => side.link.disconnect(),
    }
}

/// The connection segment appended to the status line: state, member
/// count, media name, who the group waits for, the pending-media note.
pub(crate) fn sync_status_text(s: &State) -> Option<String> {
    let side = s.sync.as_ref()?;
    let mut parts = vec![side.conn.state().label()];
    if side.conn.state().online() {
        if let Some(transport) = side.coord.transport() {
            parts.push(transport.to_owned());
        }
        let count = side.coord.member_count();
        parts.push(format!("{count} member{}", if count == 1 { "" } else { "s" }));
        if let Some(name) = side.coord.media_name() {
            parts.push(name.to_owned());
        }
        let waiting = side.coord.waiting_names();
        if !waiting.is_empty() {
            parts.push(format!("waiting for {}", waiting.join(", ")));
        }
    }
    if let Some(note) = side.coord.pending_media_note() {
        parts.push(note.to_owned());
    }
    if let Some(note) = &s.source_note {
        parts.push(note.clone());
    }
    Some(parts.join(" · "))
}

pub(crate) fn status_text(s: &State) -> String {
    if let Some(error) = &s.error {
        return format!("error: {error}");
    }
    let hwdec = if s.hwdec.is_empty() {
        "-"
    } else {
        s.hwdec.as_str()
    };
    let ao = if s.ao.is_empty() { "-" } else { s.ao.as_str() };
    let modifier = match s.modifier {
        Some(modifier) => format!(" · mod {modifier:#x}"),
        None => String::new(),
    };
    let base = format!(
        "{:.1} / {:.1}s · buffered {:.1}s · hwdec: {} · ao: {} · {}{}",
        s.position,
        s.duration,
        s.buffered,
        hwdec,
        ao,
        if s.paused { "paused" } else { "playing" },
        modifier
    );
    match sync_status_text(s) {
        Some(segment) => format!("{base} · {segment}"),
        None => base,
    }
}

pub(crate) fn refresh_status(s: &mut State) -> bool {
    let text = status_text(s);
    if text != s.status {
        s.status = text;
        true
    } else {
        false
    }
}

pub(crate) fn toggle_play(s: &mut State) {
    s.paused = !s.paused;
    if let Some(session) = &mut s.session {
        if s.paused {
            session.pause();
        } else {
            session.play();
        }
    }
}

pub(crate) fn adjust_volume(s: &mut State, delta: f64) {
    s.volume = (s.volume + delta).clamp(0.0, 150.0);
    if let Some(session) = &mut s.session {
        session.set_volume(s.volume);
    }
}

pub(crate) fn toggle_mute(s: &mut State) {
    s.muted = !s.muted;
    if let Some(session) = &mut s.session {
        session.set_muted(s.muted);
    }
}

impl State {
    /// Duration for the seek bar: the sampled player duration, else
    /// the broadcast media's.
    pub(crate) fn effective_duration(&self) -> f64 {
        if self.duration > 0.0 {
            return self.duration;
        }
        self.sync
            .as_ref()
            .map_or(0.0, |side| side.coord.media_duration())
    }

    /// What the seek bar shows: the scrub preview while dragging,
    /// else the sampled position.
    pub(crate) fn display_position(&self) -> f64 {
        self.scrub_pos.unwrap_or(self.position)
    }

    /// The play/pause button: group intent through the coordinator
    /// when syncing, the local toggle in local-clip mode.
    pub(crate) fn toggle_play_group(&mut self) {
        if let Some(side) = &mut self.sync {
            let now = crate::sync::now_ms();
            let msgs = side.coord.user_play_pause(now);
            self.send_msgs(msgs);
        } else {
            toggle_play(self);
        }
    }

    /// A committed user seek (arrow keys, seek-bar release): the
    /// coordinator's gate path when syncing (local preview now, one
    /// debounced group seek from its tick), a plain local seek else.
    pub(crate) fn user_seek_to(&mut self, position: f64, scale: f32) {
        let position = position.max(0.0);
        let duration = self.effective_duration();
        let position = if duration > 0.0 {
            position.min(duration)
        } else {
            position
        };
        if self.sync.is_some() {
            let mut slot = self.session.take();
            let msgs = {
                let side = self.sync.as_mut().expect("checked above");
                let target = (
                    (self.video_size.0 * scale).round().max(0.0) as u32,
                    (self.video_size.1 * scale).round().max(0.0) as u32,
                );
                let backend = RealBackend {
                    session: &mut slot,
                    target,
                    waker: side.waker.clone(),
                    audio: side.audio,
                };
                let mut sink = SessionSink::new(backend, &mut *side.opener);
                let now = crate::sync::now_ms();
                side.coord.user_seek(position, now, &mut sink)
            };
            self.session = slot;
            self.send_msgs(msgs);
        } else if let Some(session) = &self.session {
            session.seek(position);
        }
        self.position = position;
        refresh_status(self);
    }

    /// Arrow-key seek from what the bar shows now (Dart `nudge(±10)`,
    /// `session_player.dart:449-458`).
    pub(crate) fn keyboard_seek(&mut self, delta: f64, scale: f32) {
        let target = self.display_position() + delta;
        self.user_seek_to(target, scale);
    }

    /// Shift+→ "Skip 1:30" (Dart `skipForward`, `session_coordinator.dart`
    /// — a +90 s nudge through the user-seek path, relative to any seek
    /// in flight, so it starts from the displayed position). Off when
    /// the duration is unknown or the media is live: there is no fixed
    /// end to clamp to.
    pub(crate) fn skip_forward_90(&mut self, scale: f32) {
        let duration = self.effective_duration();
        let live = self
            .sync
            .as_ref()
            .and_then(|side| side.coord.last_state())
            .and_then(|state| state.media.as_ref())
            .is_some_and(|media| media.live);
        if duration <= 0.0 || live {
            return;
        }
        let target = (self.display_position() + 90.0).min(duration);
        self.user_seek_to(target, scale);
    }

    pub(crate) fn set_volume_to(&mut self, volume: f64) {
        adjust_volume(self, volume - self.volume);
    }

    // -- Space gesture (core SpaceGesture -> coordinator) ----------
    fn space_context(&self) -> (Presence, bool, bool) {
        match &self.sync {
            Some(side) => {
                let own = side.coord.own_member_id();
                let others_brb = side
                    .coord
                    .members()
                    .iter()
                    .any(|m| m.presence_parsed() == Presence::Brb && m.id != own);
                let playing = side
                    .coord
                    .last_state()
                    .is_some_and(|state| state.wants_play());
                (side.coord.own_presence(), others_brb, playing)
            }
            None => (Presence::In, false, !self.paused),
        }
    }

    fn apply_space_actions(&mut self, actions: Vec<SpaceAction>) {
        if actions.is_empty() {
            return;
        }
        if self.sync.is_some() {
            let side = self.sync.as_mut().expect("checked above");
            let mut out = Vec::new();
            for action in actions {
                out.extend(side.coord.apply_space_action(action));
            }
            self.send_msgs(out);
        } else {
            for action in actions {
                match action {
                    SpaceAction::Play if self.paused => toggle_play(self),
                    SpaceAction::Pause if !self.paused => toggle_play(self),
                    _ => {}
                }
            }
        }
    }

    /// Space went down at `clock` (never while typing; the caller
    /// guards with `tx.text_focused()`).
    pub(crate) fn space_down(&mut self, clock: f64) {
        if self.space.down() {
            return;
        }
        let (presence, others_brb, playing) = self.space_context();
        self.space_down_clock = Some(clock);
        let actions = self.space.key_down(presence, others_brb, playing);
        self.apply_space_actions(actions);
    }

    /// Polled while held: a hold past its threshold fires from here
    /// (BRB at 600 ms plain, continue-without at 2 s while others BRB).
    pub(crate) fn space_tick(&mut self, clock: f64) {
        let Some(down) = self.space_down_clock else {
            return;
        };
        if !self.space.down() {
            return;
        }
        let held_ms = ((clock - down) * 1000.0) as i64;
        let actions = self.space.tick(held_ms);
        self.apply_space_actions(actions);
        // Recovery: a key-up eaten by a focused control (Rune routes
        // it there before the root handler) would leave the press
        // down forever. Once the gesture is Done its key-up is a
        // no-op, so dropping an orphaned Done press is safe.
        if held_ms > 3_000 && self.space.down() && self.space.hold().is_none() {
            self.space_cancel();
        }
    }

    /// Space went up at `clock`: a tap lands here (play when paused,
    /// BRB-too/back while others BRB).
    pub(crate) fn space_up(&mut self, clock: f64) {
        let Some(down) = self.space_down_clock.take() else {
            self.space.cancel();
            return;
        };
        if !self.space.down() {
            return;
        }
        let held_ms = ((clock - down) * 1000.0).max(0.0) as i64;
        let actions = self.space.key_up(held_ms);
        self.apply_space_actions(actions);
    }

    pub(crate) fn space_cancel(&mut self) {
        self.space.cancel();
        self.space_down_clock = None;
    }

    // -- chat --------------------------------------------------------
    pub(crate) fn unread_chat(&self) -> usize {
        if self.chat_open {
            return 0;
        }
        let total = self
            .sync
            .as_ref()
            .map_or(self.chat_count, |side| side.coord.chat_lines().len());
        total.saturating_sub(self.chat_seen)
    }

    /// Bookkeeping after each sync drain: while the panel is open
    /// everything is seen.
    pub(crate) fn sync_chat_seen(&mut self) {
        if self.chat_open {
            self.chat_seen = self.chat_count;
        }
    }

    pub(crate) fn toggle_chat(&mut self) {
        self.chat_open = !self.chat_open;
        if self.chat_open {
            self.chat_seen = self.chat_count;
        }
    }

    pub(crate) fn close_chat(&mut self) {
        self.chat_open = false;
    }

    /// Send the draft (Enter in the field or the Send button); the
    /// coordinator drops blanks and cuts at 500 chars. The draft
    /// clears either way, so a double fire ships at most one line.
    pub(crate) fn send_chat_draft(&mut self) {
        let text = self.chat_draft.text.clone();
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.send_chat(&text);
            self.send_msgs(msgs);
        }
        self.chat_draft = TextEdit::new("");
    }

    // -- person panel ------------------------------------------------
    pub(crate) fn select_member(&mut self, id: &str) {
        self.selected_member = Some(id.to_owned());
    }

    pub(crate) fn close_person(&mut self) {
        self.selected_member = None;
    }

    pub(crate) fn person_wait_for(&mut self, id: &str) {
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.wait_for(id);
            self.send_msgs(msgs);
        }
    }

    pub(crate) fn person_dont_wait(&mut self, id: &str) {
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.dont_wait_for(id);
            self.send_msgs(msgs);
        }
    }

    /// Back (self only: `in` on others is forbidden by the protocol).
    pub(crate) fn person_back_self(&mut self) {
        if let Some(side) = &mut self.sync {
            // BRB -> in via set_brb(false); out/afk -> in via join_self.
            let msgs = if side.coord.own_presence().is_out() {
                side.coord.join_self()
            } else {
                side.coord.set_brb(false, false)
            };
            self.send_msgs(msgs);
        }
    }

    pub(crate) fn person_set_out(&mut self, id: &str) {
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.set_out(Some(id));
            self.send_msgs(msgs);
        }
    }

    pub(crate) fn person_nudge(&mut self, id: &str) {
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.nudge_member(id);
            self.send_msgs(msgs);
        }
    }

    // -- change video --------------------------------------------------
    pub(crate) fn toggle_swap(&mut self) {
        self.swap_open = !self.swap_open;
    }

    pub(crate) fn submit_swap(&mut self) {
        let url = self.swap_url_text.text.trim().to_owned();
        if !url.is_empty() {
            // Dart's picker default is through-me, alone forcing
            // direct (library_link.dart:518): with others present
            // the link is probed first and goes up relayed from
            // there (poll_link_probes); alone it goes up direct.
            // Live-ness is only known after the probe, which routes
            // live links back to direct there.
            let through_me = self
                .sync
                .as_ref()
                .is_some_and(|side| !side.coord.link_goes_direct(false));
            if through_me {
                self.probe_seq += 1;
                self.probe_url = Some(url.clone());
                if let Some(side) = &mut self.sync {
                    side.opener.start_probe(&url, self.probe_seq);
                }
            } else if let Some(side) = &mut self.sync {
                let msgs = side.coord.swap_url(&url);
                self.send_msgs(msgs);
            }
        }
        self.swap_open = false;
        self.swap_url_text = TextEdit::new("");
    }

    /// Land finished through-me probes (called from `poll`): a
    /// probed link goes up relayed (or direct when live, refused
    /// when nothing relayable or only pieces came back — pieces
    /// serving is deferred). Failures ride the status note and no
    /// swap goes up (Dart returns the error text instead,
    /// session_coordinator.dart:1709-1711).
    pub(crate) fn poll_link_probes(&mut self) {
        enum Landed {
            Send(Vec<ClientMsg>),
            Note(String),
        }
        let mut landed: Vec<Landed> = Vec::new();
        if let Some(side) = &mut self.sync {
            let outcomes = side.opener.poll_probes();
            for (generation, outcome) in outcomes {
                if generation != self.probe_seq {
                    continue;
                }
                let Some(url) = self.probe_url.take() else {
                    continue;
                };
                use crate::media::ProbeOutcome;
                match outcome {
                    ProbeOutcome::Failed(text) => {
                        landed.push(Landed::Note(format!("cannot pass this on: {text}")));
                    }
                    ProbeOutcome::Probed(link) => {
                        if link.is_live {
                            // A live stream is never passed on
                            // (session_coordinator.dart:1666-1672).
                            landed.push(Landed::Send(side.coord.swap_url(&url)));
                        } else if link.tracks.is_empty() {
                            landed.push(Landed::Note(
                                "cannot pass this link on: This page has no video a relay can \
                                 read. Choose 'Everyone fetches it' instead."
                                    .to_owned(),
                            ));
                        } else if link.tracks.iter().any(|t| t.is_pieces) {
                            landed.push(Landed::Note(
                                "cannot pass this on: segmented streams cannot be relayed yet"
                                    .to_owned(),
                            ));
                        } else {
                            let name = if !link.title.is_empty() {
                                link.title.clone()
                            } else {
                                link_swap_name(&url)
                            };
                            let size: i64 = link
                                .tracks
                                .iter()
                                .map(|t| t.size.unwrap_or(0) as i64)
                                .sum();
                            let tracks: Vec<starsync_core::LinkTrackSource> = link
                                .tracks
                                .iter()
                                .map(|t| starsync_core::LinkTrackSource {
                                    kind: t.kind.clone(),
                                    url: t.url.clone(),
                                    headers: t.headers.clone(),
                                    chunk_size: t.chunk_size,
                                    known_size: t.size,
                                })
                                .collect();
                            landed.push(Landed::Send(
                                side.coord.swap_link_relayed(&url, &name, size, &tracks),
                            ));
                        }
                    }
                }
            }
        }
        for item in landed {
            match item {
                Landed::Send(msgs) => self.send_msgs(msgs),
                Landed::Note(note) => self.source_note = Some(note),
            }
        }
    }

    /// Stop the relay source (leave/cancel/session end) and forget
    /// its note.
    pub(crate) fn stop_source(&mut self) {
        if let Some(handle) = &mut self.relay_source {
            handle.stop();
        }
        self.source_note = None;
    }

    /// Drain the coordinator's serve actions into the source
    /// channel (called from `poll` after each sync drain). A Start
    /// with no dialled server/token yet is dropped with a note —
    /// claims only arrive from states, which follow welcome, so
    /// this is a guard, not an expected path.
    pub(crate) fn drain_source_actions(&mut self) {
        let Some(side) = &mut self.sync else { return };
        let actions = side.coord.take_source_actions();
        if actions.is_empty() {
            return;
        }
        let host_port = side
            .conn
            .params()
            .map(|p| (p.host.clone(), p.port));
        let token = side.coord.own_token().to_owned();
        let waker = side.waker.clone();
        for action in actions {
            match action {
                SourceAction::Start {
                    origin,
                    name,
                    duration,
                } => {
                    let Some((host, port)) = host_port.clone() else {
                        continue;
                    };
                    if token.is_empty() {
                        self.source_note =
                            Some("cannot pass this on: not connected yet".to_owned());
                        continue;
                    }
                    let spec = serve_spec(&origin, &name, duration, &host, port, &token);
                    let handle = self
                        .relay_source
                        .get_or_insert_with(|| RelaySourceHandle::new(waker.clone()));
                    handle.start(spec);
                }
                SourceAction::Stop => {
                    if let Some(handle) = &mut self.relay_source {
                        handle.stop();
                    }
                }
            }
        }
    }

    /// Fold source-channel events into the status note (the only
    /// surface this slice adds: Dart's RelayStarted/RelayFailed
    /// toasts ride the status line until the toast slice).
    pub(crate) fn poll_source_events(&mut self) {
        let Some(handle) = &mut self.relay_source else {
            return;
        };
        for event in handle.poll_events() {
            self.source_note = Some(match event {
                SourceEvent::Serving => "passing it on through the server".to_owned(),
                SourceEvent::Failed(e) => format!("cannot pass this on: {e}"),
                SourceEvent::Stopped { detail, .. } => detail,
            });
        }
    }

    /// Put a local file up, relayed (the Open-file button and the
    /// env hook share this): Dart `swapFile`'s plain error when the
    /// file is not there.
    pub(crate) fn swap_file_path(&mut self, path: &std::path::Path) {
        let path_text = path.to_string_lossy().into_owned();
        let name = file_name_of(&path_text);
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() => {
                if let Some(side) = &mut self.sync {
                    let msgs = side.coord.swap_file(&path_text, &name, meta.len() as i64);
                    self.send_msgs(msgs);
                }
            }
            _ => {
                self.source_note = Some("file not found — check the path".to_owned());
            }
        }
        self.swap_open = false;
    }

    /// `STARSYNC_PUT_UP_FILE`: once online (welcome seen), put that
    /// file up relayed and start serving it (spike wiring for the
    /// two-process live check; fired at most once per process).
    pub(crate) fn put_up_file_if_ready(&mut self) {
        let Some(path) = self.put_up_pending.clone() else {
            return;
        };
        // "Online" here is welcome-seen (the token only arrives
        // with a welcome): the connection state machine may sit in
        // retrying through a drop while the swap rightly waits in
        // the outbound queue for the next welcome.
        let ready = self
            .sync
            .as_ref()
            .is_some_and(|side| !side.coord.own_token().is_empty());
        if !ready {
            return;
        }
        self.put_up_pending = None;
        self.swap_file_path(std::path::Path::new(&path));
    }

    // -- chrome --------------------------------------------------------
    /// Flip the desired fullscreen state; `poll` applies it through
    /// `Tx::set_full_screen` (the pinned Rune has no press-with-Tx
    /// handler, so the button and the F key share this path).
    pub(crate) fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
    }

    pub(crate) fn exit_fullscreen(&mut self) {
        self.fullscreen = false;
    }

    /// Pointer moved over the session screen: chrome shows now and
    /// the 3 s auto-hide clock restarts (polled in `poll`).
    pub(crate) fn note_pointer(&mut self, clock: f64) {
        self.last_pointer_at = Some(clock);
        self.transport_visible = true;
    }

    /// Auto-hide: while playing with no move for 3 s (and no scrub
    /// running) the transport row hides; paused or scrubbing always
    /// shows. Simple version — see the slice report.
    pub(crate) fn update_transport_visibility(&mut self, now: f64) -> bool {
        let show = self.paused
            || self.scrub_pos.is_some()
            || self
                .last_pointer_at
                .is_none_or(|at| now - at < 3.0);
        if show != self.transport_visible {
            self.transport_visible = show;
            true
        } else {
            false
        }
    }
}
