// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/state.rs
//! The server's wire shapes as they go out: `state` and `welcome` ride in
//! frames the hub builds (`server_hub.dart`), the names in them are
//! cleaned here, and the members' read rates are sampled here.
//!
//! Port of the wire-shape half of `packages/server/lib/src/
//! server_hub.dart` (`sanitizeMediaName`, `sanitizeJellyfinRef`, `wsErr`,
//! `sampleRates`' member rates) plus `sync_server.dart`'s URL builders
//! (`/m` `/j` `/r`, see PROTOCOL.md "Server to client"). The frame types
//! themselves — `StateBroadcast`, `FeedMessage`, `MemberView`,
//! `MediaView`, `WelcomeMessage` — are core's
//! (`starsync_core::protocol`); they are re-exported here so the hub and
//! the routes take them from one place.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use starsync_core::protocol::{
    ChatMessage, ErrCode, ErrorFrame, JellyfinRef, NudgeNotice, RelayTrackSpec, clean_chat_text,
};
use starsync_core::relay::relay_viewer_url;
use starsync_core::sync_engine::{BroadcastOptions, SyncEngine};

use crate::relay_stats::ReadRates;
use crate::session::Session;

// The wire frame types are core protocol types (already ported there);
// see the module docs.
pub use starsync_core::protocol::{FeedMessage, MediaView, MemberView, StateBroadcast};

/// Characters Dart's `Uri.encodeComponent` does not percent-encode: the
/// unreserved marks next to alphanumerics.
const COMPONENT_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// Percent-encodes a URL path segment exactly like Dart's
/// `Uri.encodeComponent`: alphanumerics and `-_.!~*'()` stay, everything
/// else becomes `%XX` (upper-case hex, UTF-8 bytes).
pub fn encode_component(s: &str) -> String {
    utf8_percent_encode(s, COMPONENT_SET).to_string()
}

/// Whether `s` starts like a URL (`^[a-zA-Z][a-zA-Z0-9+.-]*://`), the one
/// thing [`sanitize_media_name`] looks for.
fn scheme_prefix(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    let rest = chars.as_str();
    let Some(colon) = rest.find("://") else {
        return false;
    };
    // The scheme body between the first letter and `://` (may be empty:
    // `a://` matches the Dart regex too).
    rest[..colon]
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '.' || c == '-')
}

/// Media names are shown to everyone and must never carry a URL (api_key
/// etc.). A URL-looking name is reduced to its last path segment, no
/// query/fragment; anything else passes unchanged (`sanitizeMediaName`).
pub fn sanitize_media_name(name: &str) -> String {
    let trimmed = name.trim();
    if !scheme_prefix(trimmed) {
        return name.to_string();
    }
    // Dart's `Uri.pathSegments` is percent-decoded; the `url` crate's is
    // not, so decode each segment here.
    let segments: Vec<String> = url::Url::parse(trimmed)
        .ok()
        .map(|u| {
            u.path_segments()
                .map(|s| {
                    s.map(|seg| {
                        percent_encoding::percent_decode_str(seg)
                            .decode_utf8_lossy()
                            .into_owned()
                    })
                    .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    match segments.last() {
        Some(last) => last.clone(),
        None => "media".to_string(),
    }
}

/// The swap's Jellyfin ref cleaned for broadcast (names like
/// [`sanitize_media_name`]), or [`None`] when its ids are unusable as
/// upstream path segments (`sanitizeJellyfinRef`; the id rule is core's
/// [`starsync_core::protocol::valid_jellyfin_id`], `^[A-Za-z0-9-]{1,64}$`).
pub fn sanitize_jellyfin_ref(r: &JellyfinRef) -> Option<JellyfinRef> {
    if !starsync_core::protocol::valid_jellyfin_id(&r.server_id)
        || !starsync_core::protocol::valid_jellyfin_id(&r.item_id)
    {
        return None;
    }
    if let Some(source) = &r.media_source_id {
        if !starsync_core::protocol::valid_jellyfin_id(source) {
            return None;
        }
    }
    Some(JellyfinRef {
        server_id: r.server_id.clone(),
        item_id: r.item_id.clone(),
        media_source_id: r.media_source_id.clone(),
        title: sanitize_media_name(&r.title),
        subtitle: r.subtitle.as_deref().map(sanitize_media_name),
        runtime_secs: match r.runtime_secs {
            Some(secs) if secs < 0.0 => None,
            other => other,
        },
    })
}

/// `GET /m/<sid>/<token>/<name>`: the hosted file's URL for
/// `welcome.mediaUrl` (`name` percent-encoded like
/// [`encode_component`]; the caller passes `'file'` when there is no
/// media). `origin` is `http://<host[:port]>` as the client dialled it,
/// or the configured advertise host.
pub fn media_url(origin: &str, sid: &str, token: &str, name: &str) -> String {
    format!(
        "{}/m/{}/{}/{}",
        origin.trim_end_matches('/'),
        sid,
        token,
        encode_component(name)
    )
}

/// `GET /j/<sid>/<token>/<itemId>`: a member's private URL for the current
/// Jellyfin media's relay (`welcome.relayUrl`).
pub fn jellyfin_relay_url(origin: &str, sid: &str, token: &str, item_id: &str) -> String {
    format!(
        "{}/j/{}/{}/{}",
        origin.trim_end_matches('/'),
        sid,
        token,
        encode_component(item_id)
    )
}

/// `GET /r/<sid>/<token>/<key>/...`: the viewer URL(s) of a relayed media
/// (`key`: the media id, or the queue id of a relay started in Up next),
/// with the name and per-track layout core's `relay_viewer_url` builds.
pub fn relay_media_url(
    origin: &str,
    sid: &str,
    token: &str,
    key: &str,
    name: &str,
    tracks: &[RelayTrackSpec],
) -> String {
    let base = format!(
        "{}/r/{}/{}/{}",
        origin.trim_end_matches('/'),
        sid,
        token,
        key
    );
    relay_viewer_url(&base, name, tracks)
}

/// The `err` frame the sender gets when a frame failed or was refused
/// (`wsErr`): plain-text `message` for people, `for` the frame's type when
/// there is one. The socket stays open.
pub fn err_frame(code: ErrCode, message: impl Into<String>, for_type: Option<&str>) -> ErrorFrame {
    ErrorFrame {
        code: Some(code),
        message: message.into(),
        for_type: for_type.map(str::to_owned),
        ..ErrorFrame::default()
    }
}

/// [`err_frame`] as the text a socket sends.
pub fn ws_err_json(code: ErrCode, message: &str, for_type: Option<&str>) -> String {
    frame_text(&err_frame(code, message, for_type).to_json())
}

/// Any frame as text (Dart's `jsonEncode` on `toJson()` output).
pub fn frame_text(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string())
}

/// The hub's broadcast options: the engine's state plus what only the
/// server knows (its relays) (`stateBroadcast()`).
pub fn broadcast_options(
    relay_available: bool,
    relay_next: bool,
    warm: Option<starsync_core::sync_engine::WarmRelay>,
    source_gone: bool,
) -> BroadcastOptions {
    BroadcastOptions {
        relay: relay_available,
        relay_next,
        warm,
        source_gone,
    }
}

/// [`SyncEngine::broadcast_with`] as the `state` frame's JSON.
pub fn state_json(engine: &SyncEngine, options: &BroadcastOptions) -> Value {
    engine.broadcast_with(options).to_json()
}

/// [`state_json`] as the text a socket sends.
pub fn state_text(engine: &SyncEngine, options: &BroadcastOptions) -> String {
    frame_text(&state_json(engine, options))
}

/// One feed line as the text a socket sends (the hub broadcasts each
/// drained line on its own).
pub fn feed_line_text(line: &FeedMessage) -> String {
    frame_text(&line.to_json())
}

/// The `welcome.feed` array value (`FeedMessage.toJson()` entries, oldest
/// first; `replayed` flags are set by the engine's `after`).
pub fn feed_array_value(lines: &[FeedMessage]) -> Value {
    Value::Array(lines.iter().map(FeedMessage::to_json).collect())
}

/// The chat broadcast: the text cut to
/// [`starsync_core::constants::MAX_CHAT_LENGTH`] (no trimming), with the
/// sender's name and member id (`fromId` only when non-empty). The `chat`
/// frame and a textless `feed` line ride together (PROTOCOL.md "Chat");
/// the feed line is the hub's (`broadcastChat`).
pub fn chat_frame(text: &str, from: &str, from_id: &str) -> ChatMessage {
    ChatMessage::broadcast(clean_chat_text(text), from, from_id)
}

/// The `nudge` notice to the nudged member: who poked it (`NudgeNotice`).
pub fn nudge_notice_json(from: &str, name: &str) -> Value {
    NudgeNotice::new(from, name).to_json()
}

/// Once a second: each member's read rate (`members[].rate`) from the
/// change of its [`Session`] token's served bytes over the window, on the
/// engine's clock. Members the session forgot (left for good) read 0 and
/// leave the window. The relay's own rates (`media.relay.rate`/`need`)
/// are the hub's: they come from its active relay.
pub fn sample_member_rates(engine: &mut SyncEngine, rates: &mut ReadRates, session: &Session) {
    let served: std::collections::HashMap<String, i64> = engine
        .members
        .keys()
        .map(|token| {
            let bytes = session
                .tokens
                .get(token)
                .map(|viewer| viewer.bytes_served())
                .unwrap_or(0);
            (token.clone(), bytes)
        })
        .collect();
    let sampled = rates.sample(engine.now(), &served);
    for member in engine.members.values_mut() {
        member.rate = sampled.get(&member.token).copied().unwrap_or(0);
    }
}

/// The `welcome.mediaUrl` selection for media the server does not relay
/// (PROTOCOL.md: "a built `/m/...` URL for a host file … otherwise the
/// shared link"; a Jellyfin ref resolves per member and has none). A
/// relayed media starts from its `/r/...` URL, which only the hub (which
/// holds the relay) can name.
pub fn plain_media_url(
    session_media: Option<&crate::session::SessionMedia>,
    origin: &str,
    sid: &str,
    token: &str,
) -> Option<String> {
    let media = session_media?;
    if media.jellyfin.is_some() {
        return None;
    }
    if media.file.is_some() {
        let name = if media.name.is_empty() {
            "file"
        } else {
            media.name.as_str()
        };
        return Some(media_url(origin, sid, token, name));
    }
    media.url.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{SessionMap, SessionMedia};
    use starsync_core::sync_engine::SyncEngine;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    struct Clock {
        now: Mutex<chrono::DateTime<chrono::Utc>>,
    }

    impl Clock {
        fn new() -> Arc<Clock> {
            Arc::new(Clock {
                now: Mutex::new(base_time()),
            })
        }

        fn advance(&self, secs: i64) {
            *self.now.lock().expect("clock lock") += chrono::TimeDelta::seconds(secs);
        }
    }

    fn clocked_engine() -> (SyncEngine, Arc<Clock>) {
        let clock = Clock::new();
        let handle = Arc::clone(&clock);
        let engine = SyncEngine::with_clock(Arc::new(move || *handle.now.lock().expect("clock")));
        (engine, clock)
    }

    fn base_time() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("parse")
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn media_names_lose_their_url_but_keep_plain_names() {
        // The queue test's URL: query dropped, last segment kept.
        assert_eq!(
            sanitize_media_name("https://example.com/v?token=secret"),
            "v"
        );
        assert_eq!(sanitize_media_name("https://example.com/a/b.mkv"), "b.mkv");
        // Percent escapes decode like Dart's `Uri.pathSegments` (each
        // segment decodes whole: an escaped `/` stays inside it).
        assert_eq!(
            sanitize_media_name("https://example.com/a%20b%2Fc.mkv"),
            "a b/c.mkv"
        );
        // No scheme: exactly as sent (no trimming either).
        assert_eq!(sanitize_media_name("plain file.mkv"), "plain file.mkv");
        assert_eq!(sanitize_media_name("  plain.mkv  "), "  plain.mkv  ");
        // A URL with no path segments becomes `media`.
        assert_eq!(sanitize_media_name("https://example.com/"), "media");
        assert_eq!(sanitize_media_name("https://example.com"), "media");
        // Any scheme the regex accepts is treated like a URL.
        assert_eq!(sanitize_media_name("ftp://h/x/f.mp4"), "f.mp4");
        assert_eq!(sanitize_media_name("a://h/f.mp4"), "f.mp4");
        // `://` later in the name does not make it scheme-like.
        assert_eq!(sanitize_media_name("1https://h/f.mp4"), "1https://h/f.mp4");
        assert_eq!(sanitize_media_name("see :// this"), "see :// this");
    }

    #[test]
    fn jellyfin_refs_are_cleaned_or_dropped() {
        let mut r = JellyfinRef::new("server1", "item-2");
        r.title = "https://example.com/t?x=1".to_string();
        let clean = sanitize_jellyfin_ref(&r).expect("clean");
        assert_eq!(clean.server_id, "server1");
        assert_eq!(clean.item_id, "item-2");
        assert_eq!(clean.title, "t");
        assert_eq!(clean.subtitle, None);
        assert_eq!(clean.runtime_secs, None);

        let mut sub = JellyfinRef::new("s", "i");
        sub.subtitle = Some("Sub Title".to_string());
        sub.runtime_secs = Some(42.0);
        let clean = sanitize_jellyfin_ref(&sub).expect("clean");
        assert_eq!(clean.subtitle.as_deref(), Some("Sub Title"));
        assert_eq!(clean.runtime_secs, Some(42.0));

        // A negative runtime is dropped, like Dart's.
        let mut neg = JellyfinRef::new("s", "i");
        neg.runtime_secs = Some(-1.0);
        assert_eq!(
            sanitize_jellyfin_ref(&neg).expect("clean").runtime_secs,
            None
        );

        // Unusable ids are refused outright.
        let bad = JellyfinRef::new("bad_id!", "i");
        assert!(sanitize_jellyfin_ref(&bad).is_none());
        let bad = JellyfinRef::new("s", "");
        assert!(sanitize_jellyfin_ref(&bad).is_none());
        let mut bad_source = JellyfinRef::new("s", "i");
        bad_source.media_source_id = Some("no/slashes".to_string());
        assert!(sanitize_jellyfin_ref(&bad_source).is_none());
    }

    #[test]
    fn encode_component_matches_dart() {
        assert_eq!(encode_component("a b.mkv"), "a%20b.mkv");
        assert_eq!(encode_component("a/b"), "a%2Fb");
        assert_eq!(encode_component("a_b-c.d"), "a_b-c.d");
        assert_eq!(encode_component("x!~*'()"), "x!~*'()");
        assert_eq!(encode_component("50%"), "50%25");
        assert_eq!(encode_component(""), "");
        // Non-ASCII encodes as UTF-8 bytes.
        assert_eq!(encode_component("é"), "%C3%A9");
    }

    #[test]
    fn url_builders_match_sync_server_shapes() {
        assert_eq!(
            media_url("http://h:1", "default", "tok", "a b.mkv"),
            "http://h:1/m/default/tok/a%20b.mkv"
        );
        assert_eq!(
            jellyfin_relay_url("http://h:1", "default", "tok", "item 1"),
            "http://h:1/j/default/tok/item%201"
        );
        assert_eq!(
            relay_media_url("http://h:1", "default", "tok", "3", "a/b c", &[]),
            "http://h:1/r/default/tok/3/a_b%20c"
        );
        // A trailing slash on the origin does not double.
        assert_eq!(
            media_url("http://h:1/", "default", "tok", "f"),
            "http://h:1/m/default/tok/f"
        );
    }

    #[test]
    fn err_frame_has_code_message_and_for() {
        let frame = err_frame(
            ErrCode::Rejected,
            "rejected: avatar too large",
            Some("profile"),
        );
        let json = frame.to_json();
        assert_eq!(json["t"], "err");
        assert_eq!(json["code"], "rejected");
        assert_eq!(json["message"], "rejected: avatar too large");
        assert_eq!(json["for"], "profile");
        let round = ErrorFrame::from_json(&json).expect("parse");
        assert_eq!(round, frame);
        // Without a frame type there is no `for`.
        let json = err_frame(ErrCode::Bad, "bad swap media", None).to_json();
        assert!(json.get("for").is_none());
        // `wsErr` as the text a socket sends (keys parsed back: JSON
        // objects are unordered on the wire).
        let sent: Value = serde_json::from_str(&ws_err_json(ErrCode::Bad, "x", Some("queue")))
            .expect("err text parses");
        assert_eq!(sent["t"], "err");
        assert_eq!(sent["code"], "bad");
        assert_eq!(sent["message"], "x");
        assert_eq!(sent["for"], "queue");
    }

    #[test]
    fn chat_text_is_cut_not_trimmed() {
        let long = "a".repeat(600);
        let chat = chat_frame(&long, "alice", "m1");
        assert_eq!(chat.text.chars().count(), 500);
        assert_eq!(chat.from.as_deref(), Some("alice"));
        let json = chat.to_json();
        assert_eq!(json["t"], "chat");
        assert_eq!(json["fromId"], "m1");
        // An empty from-id is left out (Dart: `if (fromId.isNotEmpty)`).
        let json = chat_frame("hi", "alice", "").to_json();
        assert!(json.get("fromId").is_none());
    }

    #[test]
    fn nudge_notice_shape() {
        let json = nudge_notice_json("m2", "Alice");
        assert_eq!(json["t"], "nudge");
        assert_eq!(json["from"], "m2");
        assert_eq!(json["name"], "Alice");
    }

    #[test]
    fn feed_array_carries_seq_and_actor() {
        let mut engine = SyncEngine::new();
        engine.apply_join("t1", "alice", "");
        let feed = engine.feed.drain();
        assert_eq!(feed.len(), 1);
        let line = &feed[0];
        let json = feed_array_value(std::slice::from_ref(line));
        assert_eq!(json[0]["t"], "feed");
        assert_eq!(json[0]["action"], "join");
        assert_eq!(json[0]["actor"], "alice");
        assert_eq!(json[0]["actorId"], "m1");
        assert!(json[0]["seq"].is_i64());
        assert!(json[0].get("replayed").is_none());
        assert!(!feed_line_text(line).is_empty());
    }

    #[test]
    fn state_json_shape_matches_protocol() {
        let mut engine = SyncEngine::new();
        engine.apply_join("t1", "alice", "");
        let options = broadcast_options(true, false, None, false);
        let json = state_json(&engine, &options);
        assert_eq!(json["t"], "state");
        assert_eq!(json["transport"], "held");
        assert_eq!(json["mediaId"], 1);
        assert!(json["members"].is_array());
        assert_eq!(json["relay"], true); // present when true
        assert!(json.get("relayNext").is_none()); // omitted when false
        assert!(json.get("media").is_none()); // no swap yet
        assert!(json.get("queue").is_none()); // omitted when empty
        let text = state_text(&engine, &options);
        assert!(text.contains("\"t\":\"state\""));
    }

    #[test]
    fn member_rates_come_from_session_bytes() {
        let (mut engine, clock) = clocked_engine();
        let mut sessions = SessionMap::new();
        let session = sessions.get_or_create(crate::session::DEFAULT_SESSION_ID, "shh");
        let token = session.issue_token("alice", "").expect("issue");
        engine.apply_join(&token, "alice", "");
        session.add_bytes(Some(&token), 100_000);
        let mut rates = ReadRates::new();
        sample_member_rates(&mut engine, &mut rates, session);
        // First sample: no window yet, rate 0 (omitted from the member view).
        let member = engine.members.values().next().expect("member");
        assert_eq!(member.rate, 0);
        assert!(member.view(true).to_json().get("rate").is_none());
        clock.advance(5);
        session.add_bytes(Some(&token), 500_000);
        sample_member_rates(&mut engine, &mut rates, session);
        let member = engine.members.values().next().expect("member");
        assert!(member.rate > 0, "5 s window should produce a rate");
        assert_eq!(member.view(true).to_json()["rate"], member.rate);
    }

    #[test]
    fn plain_media_url_selection() {
        let origin = "http://h:1";
        // Jellyfin: no URL at all.
        let mut jelly = SessionMedia::new("item", 0, 0.0);
        jelly.jellyfin = Some(JellyfinRef::new("s", "i"));
        assert_eq!(plain_media_url(Some(&jelly), origin, "default", "t"), None);
        // A hosted file: its /m URL ('file' when unnamed).
        let mut file = SessionMedia::new("", 10, 0.0);
        file.file = Some(PathBuf::from("/tmp/f.mkv"));
        assert_eq!(
            plain_media_url(Some(&file), origin, "default", "t"),
            Some("http://h:1/m/default/t/file".to_string())
        );
        // A link passes through.
        let mut link = SessionMedia::new("v", 0, 0.0);
        link.url = Some("https://example.com/v.mp4".to_string());
        assert_eq!(
            plain_media_url(Some(&link), origin, "default", "t"),
            Some("https://example.com/v.mp4".to_string())
        );
        assert_eq!(plain_media_url(None, origin, "default", "t"), None);
    }
}
