// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/tests/hub_unit.rs
#![allow(clippy::all)]
//! Unit tests for `ServerHub` and the `/sync` handshake/frame handlers. No
//! network or real WebSocket: a `MemorySocket` records frames and closes.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde_json::{Value, json};

use starsync_core::constants::{APP_VERSION, RelayConstants};
use starsync_core::presence::Presence;
use starsync_core::protocol::{CloseCodes, ErrCode, HelloMedia, JellyfinRef};
use starsync_core::queue::{QueueHow, QueueItem};
use starsync_core::sync_engine::{SyncClock, SyncEngine};

use starsync_server::handlers::{
    HandshakeOutcome, WelcomeResult, clean_queue_add, handle_hello, handle_sync_text,
};
use starsync_server::hub::{
    HubSocket, ServerHub, ServerHubOptions, SessionMap, SocketHandle, SyncRouteOptions,
    ViewerToken, sanitize_jellyfin_ref, sanitize_media_name,
};
use starsync_server::session::Session;

#[derive(Default)]
struct MemoryState {
    sent: Vec<String>,
    closed: bool,
    close_code: Option<u16>,
    close_reason: Option<String>,
    try_closed: bool,
}

/// A recording `/sync` socket.
#[derive(Default)]
struct MemorySocket {
    state: Mutex<MemoryState>,
}

impl MemorySocket {
    fn new_handle() -> (Arc<MemorySocket>, SocketHandle) {
        let socket = Arc::new(MemorySocket::default());
        let handle: SocketHandle = socket.clone();
        (socket, handle)
    }

    fn frames(&self) -> Vec<Value> {
        self.state
            .lock()
            .sent
            .iter()
            .map(|text| serde_json::from_str::<Value>(text).expect("valid JSON frame"))
            .collect()
    }

    fn clear(&self) {
        self.state.lock().sent.clear();
    }

    fn close_info(&self) -> (bool, Option<u16>, Option<String>, bool) {
        let state = self.state.lock();
        (
            state.closed,
            state.close_code,
            state.close_reason.clone(),
            state.try_closed,
        )
    }
}

impl HubSocket for MemorySocket {
    fn try_send_text(&self, text: &str) {
        let mut state = self.state.lock();
        if !state.closed {
            state.sent.push(text.to_string());
        }
    }

    fn send_text(&self, text: &str) -> bool {
        let mut state = self.state.lock();
        if state.closed {
            return false;
        }
        state.sent.push(text.to_string());
        true
    }

    fn close(&self, code: u16, reason: &str) {
        let mut state = self.state.lock();
        if !state.closed {
            state.closed = true;
            state.close_code = Some(code);
            state.close_reason = Some(reason.to_string());
        }
    }

    fn try_close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        state.try_closed = true;
    }

    fn is_closed(&self) -> bool {
        self.state.lock().closed
    }
}

fn base_time() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .expect("timestamp")
        .with_timezone(&Utc)
}

fn clock_engine(now: DateTime<Utc>) -> SyncEngine {
    let clock = Arc::new(Mutex::new(now));
    let clock_fn: SyncClock = Arc::new(move || *clock.lock());
    SyncEngine::with_clock(clock_fn)
}

fn hub_at(secret: &str, now: DateTime<Utc>) -> ServerHub {
    ServerHub::with_options(
        SessionMap::new(),
        secret,
        ServerHubOptions::new().with_engine(clock_engine(now)),
    )
}

#[allow(clippy::too_many_arguments)]
fn hello_raw(
    secret: &str,
    name: &str,
    avatar: &str,
    client: &str,
    seq: i64,
    host_key: &str,
    proto: i64,
    proto_min: Option<i64>,
    feed_after: Option<i64>,
) -> String {
    let mut hello = json!({
        "t": "hello",
        "proto": proto,
        "secret": secret,
        "user": {"name": name, "avatar": avatar},
        "client": client,
        "seq": seq,
    });
    if let Some(proto_min) = proto_min {
        hello["protoMin"] = Value::from(proto_min);
    }
    if !host_key.is_empty() {
        hello["hostKey"] = Value::from(host_key);
    }
    if let Some(feed_after) = feed_after {
        hello["feedAfter"] = Value::from(feed_after);
    }
    hello.to_string()
}

fn join(
    hub: &mut ServerHub,
    secret: &str,
    name: &str,
    client: &str,
    seq: i64,
) -> (Arc<MemorySocket>, SocketHandle, WelcomeResult) {
    let (sock, handle) = MemorySocket::new_handle();
    let raw = hello_raw(secret, name, "", client, seq, "", 17, None, None);
    let outcome = handle_hello(hub, &handle, &raw, &SyncRouteOptions::new("127.0.0.1:8080"));
    match outcome {
        HandshakeOutcome::Welcomed(result) => (sock, handle, result),
        other => panic!("expected welcome, got {other:?}"),
    }
}

fn frames_of_type(frames: &[Value], kind: &str) -> Vec<Value> {
    frames
        .iter()
        .filter(|frame| frame.get("t").and_then(Value::as_str) == Some(kind))
        .cloned()
        .collect()
}

fn last_of_type(frames: &[Value], kind: &str) -> Option<Value> {
    frames
        .iter()
        .rev()
        .find(|frame| frame.get("t").and_then(Value::as_str) == Some(kind))
        .cloned()
}

#[test]
fn session_model_tokens_gate_and_nudge_limits() {
    let mut session = Session::new("default", "shh");
    let a = session.issue_token("  alice  ", "").expect("token");
    let b = session.issue_token("bob", "").expect("token");
    assert_eq!(a.len(), 32);
    assert_eq!(b.len(), 32);
    assert_ne!(a, b);
    assert!(
        a.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(session.tokens[&a].name, "alice");
    assert_eq!(
        session.gate(Some(a.as_str())),
        starsync_server::session::MediaGate::Ok
    );
    assert_eq!(
        session.gate(None),
        starsync_server::session::MediaGate::Unauthorized
    );
    assert_eq!(
        session.gate(Some("nope")),
        starsync_server::session::MediaGate::Unauthorized
    );

    let big = "x".repeat(RelayConstants::MAX_AVATAR_BYTES + 1);
    assert_eq!(
        session.issue_token("big", &big).unwrap_err().message,
        "avatar too large"
    );

    session.add_bytes(Some(a.as_str()), 100);
    session.add_bytes(Some(a.as_str()), 50);
    assert_eq!(session.tokens[&a].bytes_served(), 150);
    assert_eq!(session.total_bytes_served(), 150);

    let t0 = base_time();
    let mut viewer = ViewerToken::new("t", "n");
    let mut passed = 0;
    for step in 0..30 {
        let at = t0 + chrono::Duration::milliseconds(500 * step);
        if viewer.take_nudge(at) {
            passed += 1;
        }
    }
    assert_eq!(passed, 20, "at most 20 per minute");
    assert!(viewer.take_nudge(t0 + chrono::Duration::seconds(61)));
}

#[test]
fn sanitize_media_name_and_jellyfin_ref() {
    assert_eq!(
        sanitize_media_name("http://j:8096/Videos/1/stream.mkv?api_key=SECRET#x"),
        "stream.mkv"
    );
    assert_eq!(sanitize_media_name("movie.mkv"), "movie.mkv");
    assert_eq!(
        sanitize_media_name("https://example.com/a%20b.mkv"),
        "a b.mkv"
    );
    assert_eq!(sanitize_media_name("https://example.com/"), "media");
    assert_eq!(sanitize_media_name("  plain  "), "  plain  ");

    let mut reference = JellyfinRef::new("srv-1", "item-1");
    reference.title = "http://host/Videos/1/stream.mkv?api_key=SECRET".to_string();
    reference.subtitle = Some("Show - S01E01".to_string());
    reference.runtime_secs = Some(-5.0);
    let clean = sanitize_jellyfin_ref(&reference).expect("valid ref");
    assert_eq!(clean.title, "stream.mkv");
    assert_eq!(clean.subtitle.as_deref(), Some("Show - S01E01"));
    assert!(clean.runtime_secs.is_none());

    let bad = JellyfinRef::new("bad_id", "item-1");
    assert!(sanitize_jellyfin_ref(&bad).is_none());
    let mut bad_source = JellyfinRef::new("srv-1", "item-1");
    bad_source.media_source_id = Some("has space".to_string());
    assert!(sanitize_jellyfin_ref(&bad_source).is_none());
}

#[test]
fn clean_queue_add_validates_and_hides_server_url() {
    let url = "https://example.com/v?token=secret";
    let mut raw = QueueItem::new(
        HelloMedia {
            name: url.to_string(),
            url: Some(url.to_string()),
            ..HelloMedia::default()
        },
        QueueHow::Server,
        "A video",
    );
    raw.sub = "Example".to_string();
    let (item, private_url) = clean_queue_add(raw, true).expect("clean");
    assert_eq!(private_url.as_deref(), Some(url));
    assert!(item.media.url.is_none());
    assert_eq!(item.media.name, "v");
    assert!(item.media.relay.as_ref().expect("relay").fetch);
    assert_eq!(item.title, "A video");
    assert_eq!(item.sub, "Example");

    let raw = QueueItem::new(
        HelloMedia {
            name: "v".to_string(),
            url: Some(url.to_string()),
            ..HelloMedia::default()
        },
        QueueHow::Server,
        "A video",
    );
    assert_eq!(
        clean_queue_add(raw, false).unwrap_err().message,
        "server fetch needs a server password"
    );

    let raw = QueueItem::new(
        HelloMedia {
            name: "v".to_string(),
            url: Some("file:///etc/passwd".to_string()),
            ..HelloMedia::default()
        },
        QueueHow::Direct,
        "bad",
    );
    assert_eq!(
        clean_queue_add(raw, true).unwrap_err().message,
        "a queued link needs an http(s) url"
    );

    let raw = QueueItem::new(HelloMedia::new("f.mkv", 10, 0.0), QueueHow::File, "f");
    assert_eq!(
        clean_queue_add(raw, false).unwrap_err().message,
        "a queued item of yours needs a key"
    );
    let mut raw = QueueItem::new(HelloMedia::new("f.mkv", 10, 0.0), QueueHow::File, "f");
    raw.key = "k1234567890".to_string();
    let (item, private_url) = clean_queue_add(raw, false).expect("clean file");
    assert!(private_url.is_none());
    assert!(item.media.url.is_none());
    assert_eq!(item.media.size, 10);
    assert_eq!(item.key, "k1234567890");

    let raw = QueueItem::new(
        HelloMedia {
            name: "Pilot".to_string(),
            jellyfin: Some(JellyfinRef::new("bad_id", "item")),
            ..HelloMedia::default()
        },
        QueueHow::Jellyfin,
        "Pilot",
    );
    assert_eq!(
        clean_queue_add(raw, true).unwrap_err().message,
        "bad queue item"
    );
}

#[test]
fn hello_refusals_secret_version_avatar_and_bad_json() {
    let t = base_time();
    let options = SyncRouteOptions::new("127.0.0.1:8080");
    let mut hub = hub_at("shh", t);

    let (sock, handle) = MemorySocket::new_handle();
    let raw = hello_raw("wrong", "alice", "", "", 0, "", 17, None, None);
    match handle_hello(&mut hub, &handle, &raw, &options) {
        HandshakeOutcome::Refused { error, close_code } => {
            assert_eq!(error.code, Some(ErrCode::Secret));
            assert_eq!(error.message, "wrong secret");
            assert_eq!(error.for_type.as_deref(), Some("hello"));
            assert_eq!(close_code, CloseCodes::SECRET);
        }
        other => panic!("expected refusal, got {other:?}"),
    }
    let frames = sock.frames();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["t"], "err");
    assert_eq!(frames[0]["code"], "secret");
    assert_eq!(frames[0]["message"], "wrong secret");
    assert_eq!(frames[0]["for"], "hello");
    let (closed, code, reason, _) = sock.close_info();
    assert!(closed);
    assert_eq!(code, Some(CloseCodes::SECRET));
    assert_eq!(reason.as_deref(), Some("secret"));
    assert!(hub.engine.members.is_empty());
    assert!(hub.session().tokens.is_empty());

    let (sock, handle) = MemorySocket::new_handle();
    let raw = hello_raw("shh", "old", "", "", 0, "", 15, None, None);
    match handle_hello(&mut hub, &handle, &raw, &options) {
        HandshakeOutcome::Refused { error, close_code } => {
            assert_eq!(error.code, Some(ErrCode::Version));
            assert_eq!(error.message, "proto mismatch: got 15, want 17..17");
            assert_eq!(error.min, Some(17));
            assert_eq!(error.max, Some(17));
            assert_eq!(error.server.as_deref(), Some(APP_VERSION));
            assert_eq!(error.for_type.as_deref(), Some("hello"));
            assert_eq!(close_code, CloseCodes::VERSION);
        }
        other => panic!("expected version refusal, got {other:?}"),
    }
    let frames = sock.frames();
    assert_eq!(frames[0]["code"], "version");
    assert_eq!(frames[0]["min"], 17);
    assert_eq!(frames[0]["max"], 17);
    assert_eq!(frames[0]["server"], APP_VERSION);
    let (closed, code, reason, _) = sock.close_info();
    assert!(closed);
    assert_eq!(code, Some(CloseCodes::VERSION));
    assert_eq!(reason.as_deref(), Some("version"));

    let (sock, handle) = MemorySocket::new_handle();
    let raw = hello_raw(
        "shh",
        "x",
        &"a".repeat(RelayConstants::MAX_AVATAR_BYTES + 1),
        "",
        0,
        "",
        17,
        None,
        None,
    );
    // A bad secret still wins over an oversized picture.
    let (_, wrong_handle) = MemorySocket::new_handle();
    assert!(matches!(
        handle_hello(&mut hub, &wrong_handle, &raw.replace("shh", "wrong"), &options),
        HandshakeOutcome::Refused { close_code: CloseCodes::SECRET, .. }
    ));
    match handle_hello(&mut hub, &handle, &raw, &options) {
        HandshakeOutcome::Refused { error, close_code } => {
            assert_eq!(error.code, Some(ErrCode::Rejected));
            assert_eq!(error.message, "rejected: avatar too large");
            assert_eq!(close_code, CloseCodes::REFUSED);
        }
        other => panic!("expected avatar refusal, got {other:?}"),
    }
    assert_eq!(sock.frames()[0]["message"], "rejected: avatar too large");

    let (sock, handle) = MemorySocket::new_handle();
    let outcome = handle_hello(&mut hub, &handle, "not json", &options);
    assert!(matches!(
        outcome,
        HandshakeOutcome::Refused { error, close_code }
            if error.code == Some(ErrCode::Bad) && close_code == CloseCodes::REFUSED
    ));
    assert_eq!(sock.frames()[0]["for"], "hello");
    assert!(hub.engine.members.is_empty());
}

#[test]
fn welcome_picks_version_and_carries_state_and_join_feed() {
    let t = base_time();
    let mut hub = hub_at("shh", t);
    let (sock, handle) = MemorySocket::new_handle();
    // Client range 17..18 meets the server's 17..17 at 17.
    let raw = hello_raw("shh", "  alice  ", "", "", 0, "", 18, Some(17), None);
    let outcome = handle_hello(
        &mut hub,
        &handle,
        &raw,
        &SyncRouteOptions::new("127.0.0.1:8080"),
    );
    let result = match outcome {
        HandshakeOutcome::Welcomed(result) => result,
        other => panic!("expected welcome, got {other:?}"),
    };
    assert_eq!(result.proto, 17);
    assert!(!result.resumed);
    assert_eq!(result.token.len(), 32);
    assert_eq!(result.member_id, "m1");
    assert_eq!(result.welcome.token, result.token);
    assert_eq!(result.welcome.member_id, "m1");
    assert_eq!(result.welcome.proto, 17);
    assert_eq!(result.welcome.instance, hub.instance);
    assert_eq!(result.welcome.grace, RelayConstants::GRACE_SECS as i64);
    assert!(result.welcome.media_url.is_none());

    let frames = sock.frames();
    assert_eq!(frames[0]["t"], "welcome");
    assert_eq!(frames[0]["token"], result.token);
    assert_eq!(frames[0]["memberId"], "m1");
    assert_eq!(frames[0]["proto"], 17);
    assert_eq!(frames[0]["resumed"], false);
    assert_eq!(frames[0]["instance"], hub.instance);
    assert_eq!(frames[0]["grace"], 600);
    assert!(frames[0].get("feed").is_none(), "empty replay is omitted");
    let state = &frames[0]["state"];
    assert_eq!(state["t"], "state");
    let members = state["members"].as_array().expect("members");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["id"], "m1");
    assert_eq!(members[0]["name"], "alice");
    assert_eq!(members[0]["presence"], "in");
    assert!(members[0].get("host").is_none());

    let state_frames = frames_of_type(&frames, "state");
    assert!(
        !state_frames.is_empty(),
        "changed broadcasts state after welcome"
    );
    let feed = last_of_type(&frames, "feed").expect("join feed line");
    assert_eq!(feed["action"], "join");
    assert_eq!(feed["actor"], "alice");
    assert_eq!(feed["actorId"], "m1");
    assert!(feed["seq"].as_i64().unwrap_or(0) >= 1);
    assert_eq!(hub.session().tokens.len(), 1);
    assert!(hub.sockets.contains_key(&result.token));
}

#[test]
fn host_key_takeover_and_stale_hello() {
    let t = base_time();
    let mut hub = ServerHub::with_options(
        SessionMap::new(),
        "pw",
        ServerHubOptions::new()
            .with_engine(clock_engine(t))
            .with_host_key("HK"),
    );
    let options = SyncRouteOptions::new("127.0.0.1:8080");

    // The host key stands in for the password.
    let (_host_sock, handle) = MemorySocket::new_handle();
    let raw = hello_raw("", "me", "", "", 0, "HK", 17, None, None);
    let host = match handle_hello(&mut hub, &handle, &raw, &options) {
        HandshakeOutcome::Welcomed(result) => result,
        other => panic!("host welcome failed: {other:?}"),
    };
    assert!(hub.session().tokens[&host.token].is_host);
    assert!(hub.engine.members[&host.token].host);
    let state = hub.state_broadcast().to_json();
    let members = state["members"].as_array().expect("members");
    let host_view = members
        .iter()
        .find(|m| m.get("id").and_then(Value::as_str) == Some(host.member_id.as_str()))
        .expect("host member view");
    assert_eq!(host_view["host"], true);

    let (friend_sock, _friend_handle, friend) = join(&mut hub, "pw", "friend", "", 0);
    assert!(!hub.session().tokens[&friend.token].is_host);
    let friend_state = last_of_type(&friend_sock.frames(), "state").expect("state");
    let friend_match = friend_state["members"]
        .as_array()
        .expect("members")
        .iter()
        .find(|m| m.get("id").and_then(Value::as_str) == Some(friend.member_id.as_str()))
        .expect("friend view");
    assert!(friend_match.get("host").is_none());

    // A wrong secret with a wrong host key is refused.
    let (bad_sock, bad_handle) = MemorySocket::new_handle();
    let raw = hello_raw("nope", "x", "", "", 0, "bad", 17, None, None);
    assert!(matches!(
        handle_hello(&mut hub, &bad_handle, &raw, &options),
        HandshakeOutcome::Refused { error, close_code }
            if error.code == Some(ErrCode::Secret) && close_code == CloseCodes::SECRET
    ));
    assert_eq!(bad_sock.frames()[0]["code"], "secret");

    // Same client id: equal/newer seq takes over, an older hello is stale.
    let client = "takeoverInstall0001";
    let (first_sock, first_handle, first) = join(&mut hub, "pw", "alice", client, 5);
    let (_second_sock, second_handle, second) = join(&mut hub, "pw", "alice", client, 5);
    assert!(second.resumed);
    assert_eq!(second.token, first.token);
    assert_eq!(second.member_id, first.member_id);
    let first_frames = first_sock.frames();
    let replaced = last_of_type(&first_frames, "err").expect("old socket told replaced");
    assert_eq!(replaced["code"], "replaced");
    let (closed, code, reason, _) = first_sock.close_info();
    assert!(closed);
    assert_eq!(code, Some(CloseCodes::REPLACED));
    assert_eq!(reason.as_deref(), Some("replaced"));
    assert!(hub.is_current_socket(&second.token, &second_handle));
    assert!(!hub.is_current_socket(&first.token, &first_handle));

    let (stale_sock, stale_handle) = MemorySocket::new_handle();
    let raw = hello_raw("pw", "alice", "", client, 4, "", 17, None, None);
    match handle_hello(&mut hub, &stale_handle, &raw, &options) {
        HandshakeOutcome::Refused { error, close_code } => {
            assert_eq!(error.code, Some(ErrCode::Stale));
            assert_eq!(close_code, CloseCodes::STALE);
        }
        other => panic!("expected stale refusal, got {other:?}"),
    }
    assert_eq!(stale_sock.frames().len(), 1);
    assert_eq!(stale_sock.frames()[0]["code"], "stale");
    assert_eq!(stale_sock.close_info().1, Some(CloseCodes::STALE));
    assert_eq!(
        hub.engine
            .members
            .values()
            .filter(|member| member.name == "alice")
            .count(),
        1,
        "the takeover did not create a ghost"
    );
}

#[test]
fn hello_avatar_survives_stale_socket_and_updates_on_takeover() {
    let mut hub = hub_at("pw", base_time());
    let options = SyncRouteOptions::new("127.0.0.1:8080");
    let hash = starsync_core::sync_engine::avatar_hash_of(b"\x89PNG");
    let hello = |seq, avatar: &str| {
        hello_raw("pw", "alice", avatar, "takeoverInstall0001", seq, "", 17, None, None)
    };
    let (_, first) = MemorySocket::new_handle();
    let HandshakeOutcome::Welcomed(joined) =
        handle_hello(&mut hub, &first, &hello(5, "iVBORw=="), &options)
    else { panic!("expected welcome") };
    assert_eq!(hub.engine.avatar_for(&hash), Some(b"\x89PNG".as_slice()));

    let (_, stale) = MemorySocket::new_handle();
    assert!(matches!(
        handle_hello(&mut hub, &stale, &hello(4, "bad!"), &options),
        HandshakeOutcome::Refused { close_code: CloseCodes::STALE, .. }
    ));
    assert_eq!(hub.engine.avatar_for(&hash), Some(b"\x89PNG".as_slice()));

    let (_, next) = MemorySocket::new_handle();
    let HandshakeOutcome::Welcomed(rejoined) =
        handle_hello(&mut hub, &next, &hello(6, "bad!"), &options)
    else { panic!("expected takeover") };
    assert!(rejoined.resumed);
    assert_eq!(joined.token, rejoined.token);
    assert!(hub.engine.avatar_for(&hash).is_none());
}

#[test]
fn profile_picture_survives_rename_and_clears_on_explicit_removal() {
    let mut hub = hub_at("", base_time());
    let (_sock, handle, mut result) = join(&mut hub, "", "alice", "", 0);
    let hash = starsync_core::sync_engine::avatar_hash_of(b"\x89PNG");
    for text in [
        r#"{"t":"profile","avatar":"iVBORw=="}"#,
        r#"{"t":"profile","name":"alice2"}"#,
    ] {
        handle_sync_text(&mut hub, &mut result.state, &handle, text);
        assert_eq!(hub.engine.avatar_for(&hash), Some(b"\x89PNG".as_slice()));
    }
    handle_sync_text(&mut hub, &mut result.state, &handle, r#"{"t":"profile","avatar":""}"#);
    assert!(hub.engine.avatar_for(&hash).is_none());
}

#[test]
fn validation_errors_keep_the_socket_open_and_state_unchanged() {
    let t = base_time();
    let mut hub = hub_at("", t);
    let (sock, handle, mut result) = join(&mut hub, "", "alice", "", 0);
    let media_id_before = hub.engine.media_id;
    sock.clear();

    // Non-finite JSON number: refused as a bad seek frame.
    handle_sync_text(
        &mut hub,
        &mut result.state,
        &handle,
        r#"{"t":"seek","position":1e400}"#,
    );
    let frames = sock.frames();
    let err = last_of_type(&frames, "err").expect("seek err");
    assert_eq!(err["code"], "bad");
    assert_eq!(err["for"], "seek");
    assert_eq!(err["message"], "bad message: position must be finite");
    assert_eq!(hub.engine.position, 0.0);
    assert!(!sock.close_info().0, "err leaves the socket open");

    // Oversized profile avatar: rejected, nothing changes.
    sock.clear();
    let profile = json!({
        "t": "profile",
        "avatar": "x".repeat(RelayConstants::MAX_AVATAR_BYTES + 1),
    })
    .to_string();
    handle_sync_text(&mut hub, &mut result.state, &handle, &profile);
    let err = last_of_type(&sock.frames(), "err").expect("profile err");
    assert_eq!(err["code"], "rejected");
    assert_eq!(err["for"], "profile");
    assert_eq!(err["message"], "rejected: avatar too large");
    assert!(!sock.close_info().0);

    // Empty swap: needs a url or the hosted file.
    sock.clear();
    handle_sync_text(
        &mut hub,
        &mut result.state,
        &handle,
        r#"{"t":"swap","media":{"name":"x","size":0,"duration":0,"url":""}}"#,
    );
    let err = last_of_type(&sock.frames(), "err").expect("swap err");
    assert_eq!(err["code"], "bad");
    assert_eq!(err["for"], "swap");
    assert_eq!(err["message"], "swap needs a url or the hosted file");
    assert_eq!(hub.engine.media_id, media_id_before);

    // Negative size fails applySwap -> bad swap media.
    sock.clear();
    handle_sync_text(
        &mut hub,
        &mut result.state,
        &handle,
        r#"{"t":"swap","media":{"name":"x","size":-1,"duration":0,"url":"http://example.com/x"}}"#,
    );
    let err = last_of_type(&sock.frames(), "err").expect("bad swap media");
    assert_eq!(err["message"], "bad swap media");
    assert_eq!(hub.engine.media_id, media_id_before);

    // Open server refuses a server-fetch relay.
    sock.clear();
    handle_sync_text(
        &mut hub,
        &mut result.state,
        &handle,
        r#"{"t":"swap","media":{"name":"x","size":0,"duration":0,"url":"http://example.com/x.mkv","relay":{"fetch":true}}}"#,
    );
    let err = last_of_type(&sock.frames(), "err").expect("fetch err");
    assert_eq!(err["code"], "rejected");
    assert_eq!(err["message"], "server fetch needs a server password");

    // Non-http fetch URL is refused before the password check.
    sock.clear();
    handle_sync_text(
        &mut hub,
        &mut result.state,
        &handle,
        r#"{"t":"swap","media":{"name":"x","size":0,"duration":0,"url":"file:///etc/passwd","relay":{"fetch":true}}}"#,
    );
    let err = last_of_type(&sock.frames(), "err").expect("scheme err");
    assert_eq!(err["code"], "bad");
    assert_eq!(err["message"], "relay fetch needs an http(s) url");
    assert!(hub.relay.is_none());
}

#[test]
fn direct_swap_rejects_unsafe_room_urls() {
    let mut hub = hub_at("", base_time());
    let (sock, handle, mut result) = join(&mut hub, "", "alice", "", 0);
    let media_id = hub.engine.media_id;
    for url in [
        "av://lavfi:color=size=16x16",
        "file:///tmp/video.mkv",
        "edl://!no_clip;anything",
        "http:relative",
        "https://example.test/video.mkv\n",
    ] {
        sock.clear();
        let frame = json!({
            "t": "swap",
            "media": {"name": "video", "size": 0, "duration": 0, "url": url},
        })
        .to_string();
        handle_sync_text(&mut hub, &mut result.state, &handle, &frame);
        let err = last_of_type(&sock.frames(), "err").expect("unsafe URL rejected");
        assert_eq!(err["message"], "swap needs an http(s) url", "{url:?}");
        assert_eq!(hub.engine.media_id, media_id, "{url:?}");
        assert!(!sock.close_info().0);
    }
}

#[test]
fn seek_ping_chat_and_swap_name_sanitizing() {
    let t = base_time();
    let mut hub = hub_at("", t);
    let (alice_sock, alice_handle, mut alice) = join(&mut hub, "", "alice", "", 0);
    let (bob_sock, bob_handle, mut bob) = join(&mut hub, "", "bob", "", 0);
    alice_sock.clear();
    bob_sock.clear();

    handle_sync_text(
        &mut hub,
        &mut alice.state,
        &alice_handle,
        r#"{"t":"seek","position":12,"seq":3}"#,
    );
    assert_eq!(hub.engine.position, 12.0);
    let alice_frames = alice_sock.frames();
    let state = last_of_type(&alice_frames, "state").expect("seek state");
    assert_eq!(state["position"], 12.0);
    assert_eq!(state["seekBy"], alice.member_id.as_str());
    assert_eq!(state["seekSeq"], 3);
    let seek_feed = last_of_type(&alice_frames, "feed").expect("seek feed");
    assert_eq!(seek_feed["action"], "seek");
    assert_eq!(seek_feed["actorId"], alice.member_id.as_str());
    let bob_state = last_of_type(&bob_sock.frames(), "state").expect("bob seek state");
    assert_eq!(bob_state["seekSeq"], 3);

    bob_sock.clear();
    handle_sync_text(
        &mut hub,
        &mut bob.state,
        &bob_handle,
        r#"{"t":"ping","c":1234}"#,
    );
    let pong = last_of_type(&bob_sock.frames(), "pong").expect("pong");
    assert_eq!(pong["c"], 1234);
    assert_eq!(pong["s"], t.timestamp_millis());

    alice_sock.clear();
    bob_sock.clear();
    handle_sync_text(
        &mut hub,
        &mut alice.state,
        &alice_handle,
        r#"{"t":"chat","text":"  hi  "}"#,
    );
    let chat = last_of_type(&bob_sock.frames(), "chat").expect("chat frame");
    assert_eq!(chat["text"], "  hi  ");
    assert_eq!(chat["from"], "alice");
    assert_eq!(chat["fromId"], alice.member_id.as_str());
    let chat_feed = last_of_type(&alice_sock.frames(), "feed").expect("chat feed");
    assert_eq!(chat_feed["action"], "chat");
    assert_eq!(chat_feed["actor"], "alice");
    assert!(chat_feed.get("target").is_none(), "chat feed has no text");

    // A swap name that is a URL is reduced to its last path segment.
    alice_sock.clear();
    handle_sync_text(
        &mut hub,
        &mut alice.state,
        &alice_handle,
        r#"{"t":"swap","media":{"name":"http://j/Videos/1/stream.mkv?api_key=SECRET","size":0,"duration":1,"url":"http://example.com/stream.mkv"}}"#,
    );
    let media = hub.engine.media.as_ref().expect("media up");
    assert_eq!(media.name, "stream.mkv");
    assert_eq!(
        hub.session().media.as_ref().expect("session media").name,
        "stream.mkv"
    );
    let state = last_of_type(&alice_sock.frames(), "state").expect("swap state");
    assert_eq!(state["media"]["name"], "stream.mkv");
    assert_eq!(state["media"]["url"], "http://example.com/stream.mkv");
}

#[test]
fn feed_replay_and_nudge_rate_limit() {
    let t = base_time();
    let mut hub = hub_at("", t);
    let (alice_sock, alice_handle, mut alice) = join(&mut hub, "", "alice", "", 0);
    let (bob_sock, bob_handle, mut bob) = join(&mut hub, "", "bob", "", 0);
    let (carol_sock, _carol_handle, _carol) = join(&mut hub, "", "carol", "", 0);
    alice_sock.clear();
    bob_sock.clear();
    carol_sock.clear();

    handle_sync_text(&mut hub, &mut alice.state, &alice_handle, r#"{"t":"play"}"#);
    let ready_feed = last_of_type(&alice_sock.frames(), "feed").expect("ready line");
    assert_eq!(ready_feed["action"], "play");
    assert_eq!(ready_feed["actor"], "alice");
    assert_eq!(ready_feed["actorId"], alice.member_id.as_str());
    let seq_ready = ready_feed["seq"].as_i64().expect("seq");

    handle_sync_text(
        &mut hub,
        &mut bob.state,
        &bob_handle,
        r#"{"t":"chat","text":"while you were out"}"#,
    );
    let chat_feed = last_of_type(&alice_sock.frames(), "feed").expect("chat line");
    assert_eq!(chat_feed["action"], "chat");
    let seq_chat = chat_feed["seq"].as_i64().expect("seq");
    assert!(seq_chat > seq_ready);

    // A new member asking for feedAfter gets only later lines, marked replayed.
    let (dave_sock, dave_handle) = MemorySocket::new_handle();
    let raw = hello_raw("", "dave", "", "", 0, "", 17, None, Some(seq_ready));
    let result = match handle_hello(
        &mut hub,
        &dave_handle,
        &raw,
        &SyncRouteOptions::new("127.0.0.1:8080"),
    ) {
        HandshakeOutcome::Welcomed(result) => result,
        other => panic!("dave welcome failed: {other:?}"),
    };
    assert!(
        result
            .welcome
            .feed
            .iter()
            .any(|line| line.action == "chat" && line.seq == seq_chat && line.replayed),
        "replayed chat after feedAfter"
    );
    assert!(
        result
            .welcome
            .feed
            .iter()
            .all(|line| line.seq > seq_ready && line.replayed),
        "only lines after feedAfter, all marked replayed"
    );
    let welcome_frame = dave_sock.frames().into_iter().next().expect("welcome");
    let feed = welcome_frame["feed"].as_array().expect("welcome feed");
    assert!(feed.iter().any(
        |line| line.get("action").and_then(Value::as_str) == Some("chat")
            && line.get("replayed").and_then(Value::as_bool) == Some(true)
    ));
    assert!(
        dave_sock
            .frames()
            .iter()
            .filter(|frame| frame.get("t").and_then(Value::as_str) == Some("feed"))
            .all(|frame| frame.get("action").and_then(Value::as_str) != Some("chat")),
        "replayed lines are only inside welcome"
    );

    // Nudges reach only the target, at most three per second.
    alice_sock.clear();
    bob_sock.clear();
    carol_sock.clear();
    for _ in 0..5 {
        let raw = json!({"t": "nudge", "target": alice.member_id}).to_string();
        handle_sync_text(&mut hub, &mut bob.state, &bob_handle, &raw);
    }
    let nudges = frames_of_type(&alice_sock.frames(), "nudge");
    assert_eq!(nudges.len(), 3);
    assert_eq!(nudges[0]["from"], bob.member_id.as_str());
    assert_eq!(nudges[0]["name"], "bob");
    assert!(frames_of_type(&carol_sock.frames(), "nudge").is_empty());
    assert!(frames_of_type(&bob_sock.frames(), "nudge").is_empty());

    // Nudging oneself is dropped silently.
    let raw = json!({"t": "nudge", "target": alice.member_id}).to_string();
    handle_sync_text(&mut hub, &mut alice.state, &alice_handle, &raw);
    assert_eq!(frames_of_type(&alice_sock.frames(), "nudge").len(), 3);
}

#[test]
fn warm_relay_promoted_by_queue_swap() {
    let t = base_time();
    let mut hub = hub_at("s", t);
    let (alice_sock, alice_handle, mut alice) = join(&mut hub, "s", "alice", "", 0);
    let (bob_sock, _bob_handle, bob) = join(&mut hub, "s", "bob", "", 0);
    alice_sock.clear();

    let add = json!({
        "t": "queue",
        "op": "add",
        "at": "end",
        "item": {
            "media": {"name": "ep.mkv", "size": 10, "duration": 0},
            "how": "through",
            "title": "Ep 1",
            "key": "k-abcdefgh"
        }
    })
    .to_string();
    handle_sync_text(&mut hub, &mut alice.state, &alice_handle, &add);
    let item = hub
        .engine
        .queue
        .items()
        .into_iter()
        .next()
        .expect("queued item");
    let queue_id = item.id.clone();
    assert_eq!(item.by, alice.member_id);

    // Someone else is here: the warm relay is for the adder's source.
    let warm = hub.warm.as_ref().expect("warm relay");
    assert_eq!(warm.queue_id().as_deref(), Some(queue_id.as_str()));
    assert_eq!(warm.source_token().as_deref(), Some(alice.token.as_str()));
    assert_eq!(warm.source_id(), alice.member_id);
    let state = last_of_type(&bob_sock.frames(), "state").expect("state");
    let queue = state["queue"].as_array().expect("queue");
    assert_eq!(queue[0]["id"], queue_id.as_str());
    assert_eq!(
        queue[0]["media"]["relay"]["source"],
        alice.member_id.as_str()
    );

    assert!(hub.source_of(&bob.token, Some(&queue_id)).is_none());
    assert!(hub.source_of(&alice.token, Some(&queue_id)).is_some());

    let swap = json!({
        "t": "swap",
        "queueId": queue_id,
        "media": {"name": "ep.mkv", "size": 10, "duration": 0, "relay": {}}
    })
    .to_string();
    handle_sync_text(&mut hub, &mut alice.state, &alice_handle, &swap);
    assert!(hub.warm.is_none(), "warm relay was taken");
    assert!(hub.relay.is_some(), "promoted relay became the media's");
    assert!(hub.engine.queue.items().is_empty());
    let relay = hub
        .engine
        .media
        .as_ref()
        .expect("media")
        .relay
        .clone()
        .expect("relay");
    assert_eq!(relay.queue_id, queue_id);
    assert_eq!(relay.source, alice.member_id);
    assert!(!relay.fetch);
}

#[test]
fn bye_socket_gone_and_close_guests_lifecycle() {
    let t = base_time();
    let mut hub = hub_at("", t);
    let (alice_sock, alice_handle, mut alice) = join(&mut hub, "", "alice", "", 0);
    let (bob_sock, bob_handle, bob) = join(&mut hub, "", "bob", "", 0);
    alice_sock.clear();
    bob_sock.clear();

    // `bye` leaves at once: close 1000, token and socket gone, feed `bye`.
    handle_sync_text(&mut hub, &mut alice.state, &alice_handle, r#"{"t":"bye"}"#);
    let (closed, code, reason, _) = alice_sock.close_info();
    assert!(closed);
    assert_eq!(code, Some(CloseCodes::LEFT));
    assert_eq!(reason.as_deref(), Some("left"));
    assert!(hub.engine.members.values().all(|m| m.name != "alice"));
    assert!(!hub.session().tokens.contains_key(&alice.token));
    assert!(!hub.sockets.contains_key(&alice.token));
    assert!(hub.sockets.contains_key(&bob.token));
    let bob_frames = bob_sock.frames();
    let leave = bob_frames
        .iter()
        .rev()
        .find(|f| {
            f.get("t").and_then(Value::as_str) == Some("feed")
                && f.get("action").and_then(Value::as_str) == Some("leave")
        })
        .expect("leave line for bye");
    assert_eq!(leave["reason"], "bye");
    assert_eq!(leave["actorId"], alice.member_id.as_str());
    let state = last_of_type(&bob_frames, "state").expect("state after bye");
    assert_eq!(state["members"].as_array().expect("members").len(), 1);

    // A closed socket is `gone`, not a leave: the token lives through grace.
    hub.socket_closed(&bob.token, &bob_handle);
    assert_eq!(hub.engine.members[&bob.token].presence, Presence::Gone);
    assert!(hub.session().tokens.contains_key(&bob.token));
    assert!(hub.sockets.is_empty());

    // Unsharing: every guest leaves (4016) while the host stays connected.
    let mut shared = ServerHub::with_options(
        SessionMap::new(),
        "",
        ServerHubOptions::new()
            .with_engine(clock_engine(t))
            .with_host_key("HK"),
    );
    let options = SyncRouteOptions::new("127.0.0.1:8080");
    let (host_sock, host_handle) = MemorySocket::new_handle();
    let host_raw = hello_raw("", "me", "", "", 0, "HK", 17, None, None);
    assert!(matches!(
        handle_hello(&mut shared, &host_handle, &host_raw, &options),
        HandshakeOutcome::Welcomed(_)
    ));
    let (guest_sock, _guest_handle, guest) = join(&mut shared, "", "guest", "", 0);
    host_sock.clear();
    let left = shared.close_guests();
    assert_eq!(left, 1);
    let (closed, code, reason, _) = guest_sock.close_info();
    assert!(closed);
    assert_eq!(code, Some(CloseCodes::CLOSED));
    assert_eq!(reason.as_deref(), Some("the server stopped sharing"));
    assert_eq!(shared.engine.members.len(), 1);
    assert!(shared.engine.members.values().all(|m| m.host));
    assert!(!shared.session().tokens.contains_key(&guest.token));
    let host_frames = host_sock.frames();
    let leave = host_frames
        .iter()
        .rev()
        .find(|f| {
            f.get("t").and_then(Value::as_str) == Some("feed")
                && f.get("action").and_then(Value::as_str) == Some("leave")
        })
        .expect("leave line for closed guest");
    assert_eq!(leave["reason"], "closed");
    assert_eq!(leave["actorId"], guest.member_id.as_str());
}

#[test]
fn streaming_counters_do_not_retain_the_hub() {
    use starsync_server::hub::jellyfin_session_lookup;
    use starsync_server::media_endpoint::MediaSessions;
    use starsync_server::relay_routes::RelaySessions;
    use starsync_server::session::DEFAULT_SESSION_ID;

    let mut hub = hub_at("", base_time());
    let token = hub.session_mut().issue_token("alice", "").unwrap();
    let hub = Arc::new(Mutex::new(hub));
    let sid = DEFAULT_SESSION_ID;
    let file = MediaSessions::byte_sink(hub.clone(), sid.into(), token.clone());
    let relay = RelaySessions::byte_sink(hub.clone(), sid.into(), token.clone());
    let jellyfin = jellyfin_session_lookup(&hub)(sid).unwrap().byte_sink(token);
    assert_eq!(Arc::strong_count(&hub), 1);
    file(10);
    relay(20);
    jellyfin(30);
    assert_eq!(hub.lock().session().total_bytes_served(), 60);
}

#[test]
fn heartbeat_coalesces_playing_reports_but_buffer_holds_are_immediate() {
    use starsync_core::protocol::ReportMessage;
    use starsync_core::sync_engine::Transport;

    let mut hub = hub_at("", base_time());
    let (a, ah, mut alice) = join(&mut hub, "", "alice", "", 0);
    let (b, bh, mut bob) = join(&mut hub, "", "bob", "", 0);
    assert!(hub.engine.apply_swap(&alice.token, HelloMedia::new("movie", 123, 600.)));
    hub.engine.group.as_mut().unwrap().wants_play = true;
    let report = |hub: &mut ServerHub, who: &mut WelcomeResult, ws: &SocketHandle, buffered| {
        let mut sample = ReportMessage::new(0., buffered, hub.engine.event_id);
        sample.media_id = hub.engine.media_id;
        handle_sync_text(hub, &mut who.state, ws, &sample.to_json().to_string());
    };
    report(&mut hub, &mut alice, &ah, 30.);
    report(&mut hub, &mut bob, &bh, 30.);
    assert_eq!(hub.engine.transport, Transport::Playing);
    a.clear();
    b.clear();
    for buffered in [28., 29., 32.] {
        report(&mut hub, &mut alice, &ah, buffered);
        report(&mut hub, &mut bob, &bh, buffered);
    }
    assert_eq!(hub.engine.members[&alice.token].buffered, 32.);
    assert!(a.frames().is_empty() && b.frames().is_empty());
    hub.heartbeat();
    for socket in [&a, &b] {
        let states = frames_of_type(&socket.frames(), "state");
        assert_eq!(states.len(), 1);
        assert_eq!(states[0]["members"][0]["buffered"], 32.);
        socket.clear();
    }
    report(&mut hub, &mut bob, &bh, 0.);
    assert_eq!(hub.engine.transport, Transport::Held);
    assert_eq!(last_of_type(&a.frames(), "state").unwrap()["transport"], "held");

    // A repeated stationary sample still refreshes liveness but does
    // not fan out another identical room state to every viewer.
    a.clear();
    b.clear();
    report(&mut hub, &mut bob, &bh, 0.);
    report(&mut hub, &mut bob, &bh, 0.);
    assert!(a.frames().is_empty() && b.frames().is_empty());
    report(&mut hub, &mut bob, &bh, 30.);
    assert_eq!(hub.engine.transport, Transport::Playing);
    assert_eq!(last_of_type(&a.frames(), "state").unwrap()["transport"], "playing");
}

#[test]
fn heartbeat_batches_only_established_live_samples_and_preserves_gate_updates() {
    use starsync_core::protocol::ReportMessage;
    use starsync_core::sync_engine::Transport;

    let mut hub = hub_at("", base_time());
    let (socket, handle, mut alice) = join(&mut hub, "", "alice", "", 0);
    assert!(hub.engine.apply_swap(&alice.token, HelloMedia::new("live", 0, 0.)));
    let id = hub.engine.members[&alice.token].id.clone();
    let mut report = |hub: &mut ServerHub, edge: f64, from, buffered, error: &str| {
        let mut sample = ReportMessage::new(edge - 10., buffered, hub.engine.event_id);
        sample.media_id = hub.engine.media_id;
        sample.from = from;
        sample.edge = edge;
        sample.error = error.to_owned();
        if edge == 0. {
            sample.position = 505.;
            sample.duration = 505.;
        }
        handle_sync_text(hub, &mut alice.state, &handle, &sample.to_json().to_string());
    };
    let immediate = || {
        assert!(!frames_of_type(&socket.frames(), "state").is_empty());
        socket.clear();
    };
    socket.clear();
    report(&mut hub, 200., 50., 10., "");
    immediate();
    report(&mut hub, 201., 51., 10., "");
    assert_eq!(hub.engine.transport, Transport::Playing);
    socket.clear();
    for i in 2..=4 {
        report(&mut hub, 200. + i as f64, 50. + i as f64, 10. + i as f64, "");
    }
    assert_eq!(hub.engine.live_from(), 54.);
    assert_eq!(hub.engine.group.as_ref().unwrap().viewers[&id].edge, 204.);
    assert!(socket.frames().is_empty());
    hub.heartbeat();
    let states = frames_of_type(&socket.frames(), "state");
    assert_eq!(states.len(), 1);
    assert_eq!(states[0]["liveFrom"], 54.);
    socket.clear();

    hub.engine.group.as_mut().unwrap().viewers[&id].skipped = true;
    report(&mut hub, 205., 55., 10., "");
    assert!(!hub.engine.group.as_ref().unwrap().viewers[&id].skipped);
    immediate();
    report(&mut hub, 206., 56., 0., "");
    assert_eq!(hub.engine.transport, Transport::Held);
    immediate();
    report(&mut hub, 207., 57., 10., "");
    assert_eq!(hub.engine.transport, Transport::Playing);
    immediate();
    report(&mut hub, 208., 58., 10., "player failed");
    immediate();
    report(&mut hub, 209., 59., 10., "");
    immediate();
    report(&mut hub, 210., 0., 10., "");
    immediate();
    report(&mut hub, 211., 132., 10., "");
    assert!(hub.engine.live_from() > 0.);
    immediate();
    report(&mut hub, 212., 133., 10., "");
    assert_eq!(hub.engine.live_from(), 0.);
    immediate();
    let event = hub.engine.event_id;
    report(&mut hub, 500., 250., 10., "");
    assert!(hub.engine.event_id > event);
    immediate();
    report(&mut hub, 0., 250., 10., "");
    assert_eq!(hub.engine.transport, Transport::Finished);
    immediate();
}
