// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/session.rs
//! The session: its password, its members' `/m` `/r` `/j` access tokens and
//! the hosted media ([`SessionMedia`]).
//!
//! Port of `packages/server/lib/src/session.dart`. A token only ever gates
//! (see [`Session::gate`]); the member itself lives in the engine
//! (`starsync_core::sync_engine`), which also keeps the avatar and art
//! bytes (`SyncEngine::avatar_for` / `SyncEngine::art_for`); this module
//! checks and names, never stores pictures.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rand::RngCore;
use starsync_core::constants::RelayConstants;
use starsync_core::errors::AuthException;
use starsync_core::protocol::{JellyfinRef, avatar_too_large, clean_member_name};

/// The session every server keeps (`'default'`, see `ServerHub.session`).
pub const DEFAULT_SESSION_ID: &str = "default";

/// How a request for this session's bytes may go on (`MediaGate` in Dart).
///
/// `ok`: a known token. `unauthorized`: no or unknown token (HTTP 401).
/// `gone`: the member is in its grace; `offline`: nobody is here (the
/// routes map them to their status codes, as the Dart routes do).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaGate {
    Ok,
    Gone,
    Unauthorized,
    Offline,
}

/// Bound once per response so chunks only update their original viewer.
/// A removed token leaves its in-flight counters detached from the room.
pub type ByteSink = Box<dyn Fn(u64) + Send + Sync>;

fn credit(counter: &AtomicI64, n: i64) {
    // The tally publishes no other state; retry under contention so
    // concurrent chunks never lose their credit.
    let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
        Some(v.saturating_add(n))
    });
}

/// One member's access token (`ViewerToken` in Dart): what `/m` `/r` `/j`
/// URLs carry, with its served-bytes tally for `members[].rate`.
#[derive(Debug, Clone)]
pub struct ViewerToken {
    pub token: String,
    /// Cleaned ([`clean_member_name`]); follows `profile` renames.
    pub name: String,
    /// Sent the server's host key in hello: the hosting app's own client.
    pub is_host: bool,
    pub captions: bool,
    caption_updates: Vec<DateTime<Utc>>,
    /// Bytes the server served this token (`/m` `/r` `/j` together).
    bytes_served: Arc<AtomicI64>,
    pub last_seen: DateTime<Utc>,
    /// When this member's recent nudges went out, for the rate cap.
    nudges: Vec<DateTime<Utc>>,
}

impl ViewerToken {
    pub fn bytes_served(&self) -> i64 {
        self.bytes_served.load(Ordering::Relaxed)
    }

    pub(crate) fn byte_sink(&self) -> ByteSink {
        let counter = Arc::clone(&self.bytes_served);
        Box::new(move |n| credit(&counter, i64::try_from(n).unwrap_or(i64::MAX)))
    }

    /// A fresh token, seen right now (`last_seen` = the current clock).
    pub fn new(token: impl Into<String>, name: impl Into<String>) -> ViewerToken {
        ViewerToken {
            token: token.into(),
            name: name.into(),
            is_host: false,
            captions: false,
            caption_updates: Vec::new(),
            bytes_served: Arc::default(),
            last_seen: Utc::now(),
            nudges: Vec::new(),
        }
    }

    /// A snapshot fans out to the whole room. Allow bursts but cap the
    /// number of replacements from one viewer. Withdrawal is always allowed.
    pub(crate) fn accept_captions(&mut self, now: DateTime<Utc>, withdrawal: bool) -> bool {
        if !self.captions || withdrawal {
            return self.captions;
        }
        self.caption_updates.retain(|at| now.signed_duration_since(*at).num_milliseconds() < 1000);
        if self.caption_updates.len() >= 8 {
            return false;
        }
        self.caption_updates.push(now);
        true
    }

    /// Takes one nudge at `now` if under the caps
    /// ([`RelayConstants::NUDGES_PER_SEC`] /
    /// [`RelayConstants::NUDGES_PER_MIN`]); dropped otherwise.
    pub fn take_nudge(&mut self, now: DateTime<Utc>) -> bool {
        let minute = chrono::Duration::minutes(1);
        let second = chrono::Duration::seconds(1);
        self.nudges
            .retain(|t| now.signed_duration_since(*t) < minute);
        let last_sec = self
            .nudges
            .iter()
            .filter(|t| now.signed_duration_since(**t) < second)
            .count();
        if (self.nudges.len() as u64) >= u64::from(RelayConstants::NUDGES_PER_MIN)
            || (last_sec as u64) >= u64::from(RelayConstants::NUDGES_PER_SEC)
        {
            return false;
        }
        self.nudges.push(now);
        true
    }

    /// Silent for longer than `timeout`: stale (the current clock).
    pub fn is_stale(&self, timeout: std::time::Duration) -> bool {
        self.is_stale_at(timeout, Utc::now())
    }

    /// [`ViewerToken::is_stale`] at `now` (a test's fake clock).
    pub fn is_stale_at(&self, timeout: std::time::Duration, now: DateTime<Utc>) -> bool {
        let timeout = chrono::TimeDelta::from_std(timeout).unwrap_or(chrono::TimeDelta::MAX);
        now.signed_duration_since(self.last_seen) > timeout
    }

    /// Seen right now.
    pub fn touch(&mut self) {
        self.last_seen = Utc::now();
    }

    /// Seen at `now` (an intent's engine clock, a test's fake clock).
    pub fn touch_at(&mut self, now: DateTime<Utc>) {
        self.last_seen = now;
    }
}

/// The hosted media a `/m/...` URL serves (`SessionMedia` in Dart): what
/// `hello`/`swap` said, plus the file when the server itself hosts it.
/// `media_id` names it in `report`s (1 until the first swap).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionMedia {
    pub name: String,
    pub size: i64,
    pub duration: f64,
    /// A link everyone fetches themselves (`mediaUrl` passes it on).
    pub url: Option<String>,
    /// A file on the server's disk, served at `/m/...`.
    pub file: Option<PathBuf>,
    /// Jellyfin media by reference; never together with [`url`](Self::url)
    /// or [`file`](Self::file).
    pub jellyfin: Option<JellyfinRef>,
    pub media_id: i64,
}

impl Default for SessionMedia {
    fn default() -> Self {
        SessionMedia {
            name: String::new(),
            size: 0,
            duration: 0.0,
            url: None,
            file: None,
            jellyfin: None,
            media_id: 1,
        }
    }
}

impl SessionMedia {
    /// Like the Dart constructor's required parameters; every other field
    /// starts empty, `media_id` at 1.
    pub fn new(name: impl Into<String>, size: i64, duration: f64) -> SessionMedia {
        SessionMedia {
            name: name.into(),
            size,
            duration,
            ..SessionMedia::default()
        }
    }
}

/// One session (`Session` in Dart): the password, the members' tokens and
/// the hosted media. The server has one, `'default'`; the id is a path
/// segment of `/m` `/a` `/i` `/r` `/j` `/l`.
pub struct Session {
    pub id: String,
    /// The server password; `''` is an open server. The hosting app changes
    /// it when it starts sharing (`SyncServer.share`).
    pub secret: String,
    /// Access tokens by token string, in issue order.
    pub tokens: IndexMap<String, ViewerToken>,
    pub media: Option<SessionMedia>,
}

impl Session {
    pub fn new(id: impl Into<String>, secret: impl Into<String>) -> Session {
        Session {
            id: id.into(),
            secret: secret.into(),
            tokens: IndexMap::new(),
            media: None,
        }
    }

    /// A new access token for `name`, 32 lower-case hex digits (16 bytes).
    /// The avatar is only checked here (oversize:
    /// [`AuthException`] `'avatar too large'`, as in hello/profile); the
    /// engine keeps the picture. The name is cleaned
    /// ([`clean_member_name`]) once, here.
    pub fn issue_token(&mut self, name: &str, avatar: &str) -> Result<String, AuthException> {
        if avatar_too_large(avatar) {
            return Err(AuthException::new("avatar too large"));
        }
        Ok(self.issue_checked_token(name))
    }

    /// The hello reader already checked the avatar size before decoding it.
    pub(crate) fn issue_checked_token(&mut self, name: &str) -> String {
        let mut bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut bytes);
        let token = hex::encode(bytes);
        self.tokens.insert(
            token.clone(),
            ViewerToken::new(&token, clean_member_name(name)),
        );
        token
    }

    /// Whether `token` may read this session's bytes: [`MediaGate::Ok`]
    /// for a known one, [`MediaGate::Unauthorized`] for none or unknown.
    pub fn gate(&self, token: Option<&str>) -> MediaGate {
        match token {
            Some(token) if self.tokens.contains_key(token) => MediaGate::Ok,
            _ => MediaGate::Unauthorized,
        }
    }

    /// `n` more bytes served to `token` (unknown tokens are ignored).
    pub fn add_bytes(&mut self, token: Option<&str>, n: i64) {
        if let Some(viewer) = token.and_then(|token| self.tokens.get_mut(token)) {
            credit(&viewer.bytes_served, n);
        }
    }

    /// Every token's tally together (`/health`'s `bytesServed`).
    pub fn total_bytes_served(&self) -> i64 {
        self.tokens.values().map(ViewerToken::bytes_served).fold(0, i64::saturating_add)
    }

    /// A `profile` rename: the token's name follows (chat names the sender
    /// by its token's name, even once its member left).
    pub fn rename(&mut self, token: &str, name: &str) {
        if let Some(viewer) = self.tokens.get_mut(token) {
            viewer.name = clean_member_name(name);
        }
    }

    /// The hello carried the host key: this token is the hosting app's own.
    pub fn set_host(&mut self, token: &str, is_host: bool) {
        if let Some(viewer) = self.tokens.get_mut(token) {
            viewer.is_host = is_host;
        }
    }

    /// The member left for good (`bye`, grace over): its token stops
    /// working (`ServerHub._memberLeft`).
    pub fn forget(&mut self, token: &str) {
        self.tokens.shift_remove(token);
    }
}

/// The sessions by id (`SessionMap` in Dart); every server keeps
/// [`DEFAULT_SESSION_ID`] (see [`Session`]).
#[derive(Default)]
pub struct SessionMap {
    sessions: IndexMap<String, Session>,
}

impl SessionMap {
    pub fn new() -> SessionMap {
        SessionMap::default()
    }

    /// The session with `id`, created with `secret` when missing (an
    /// existing one keeps its secret; the hosting app changes it via
    /// [`Session::secret`]).
    pub fn get_or_create(&mut self, id: &str, secret: &str) -> &mut Session {
        self.sessions
            .entry(id.to_string())
            .or_insert_with(|| Session::new(id, secret))
    }

    /// The session with `id`, if any.
    pub fn get(&self, id: &str) -> Option<&Session> {
        self.sessions.get(id)
    }

    /// [`SessionMap::get`] for editing.
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Session> {
        self.sessions.get_mut(id)
    }

    /// The server stopped: its session (and every token) goes.
    pub fn drop(&mut self, id: &str) {
        self.sessions.shift_remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::constants::{MAX_AVATAR_BYTES, MAX_NAME_LENGTH};

    fn session() -> Session {
        Session::new("default", "shh")
    }

    fn base() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("parse")
            .with_timezone(&Utc)
    }

    fn is_32_hex(value: &str) -> bool {
        value.len() == 32
            && value
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    }

    #[test]
    fn tokens_are_unique_128_bit_hex() {
        let mut s = session();
        let a = s.issue_token("alice", "").expect("issue");
        let b = s.issue_token("bob", "").expect("issue");
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert!(is_32_hex(&a));
        assert!(is_32_hex(&b));
    }

    #[test]
    fn gate_unknown_is_unauthorized_known_is_ok() {
        let mut s = session();
        assert_eq!(s.gate(None), MediaGate::Unauthorized);
        assert_eq!(s.gate(Some("nope")), MediaGate::Unauthorized);
        let t = s.issue_token("alice", "").expect("issue");
        assert_eq!(s.gate(Some(&t)), MediaGate::Ok);
    }

    #[test]
    fn oversize_avatar_rejected() {
        let mut s = session();
        let big = "x".repeat(MAX_AVATAR_BYTES + 1);
        let err = s.issue_token("alice", &big).expect_err("too large");
        assert_eq!(err.message, "avatar too large");
        assert!(s.tokens.is_empty());
    }

    #[test]
    fn sixty_four_kib_avatar_accepted_under_raised_cap() {
        let mut s = session();
        let png = "x".repeat(64 * 1024);
        let token = s.issue_token("alice", &png).expect("issue");
        assert_eq!(s.tokens.len(), 1);
        assert!(s.tokens.contains_key(&token));
    }

    #[test]
    fn names_truncated_to_cap_blank_becomes_question_mark() {
        let mut s = session();
        let long = s.issue_token(&"a".repeat(100), "").expect("issue");
        assert_eq!(s.tokens[&long].name.chars().count(), MAX_NAME_LENGTH);
        let blank = s.issue_token("   ", "").expect("issue");
        assert_eq!(s.tokens[&blank].name, "?");
    }

    #[test]
    fn byte_counters_accumulate() {
        let mut s = session();
        let a = s.issue_token("alice", "").expect("issue");
        let b = s.issue_token("bob", "").expect("issue");
        s.add_bytes(Some(&a), 100);
        s.add_bytes(Some(&b), 50);
        s.add_bytes(Some("ghost"), 999);
        assert_eq!(s.tokens[&a].bytes_served(), 100);
        assert_eq!(s.total_bytes_served(), 150);
    }

    #[test]
    fn concurrent_streams_credit_only_the_original_viewer() {
        let mut s = session();
        let token = s.issue_token("alice", "").unwrap();
        let viewer = &s.tokens[&token];
        let late = viewer.byte_sink();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let sent = viewer.byte_sink();
                scope.spawn(move || {
                    for _ in 0..1000 {
                        sent(64);
                    }
                });
            }
        });
        assert_eq!(s.total_bytes_served(), 256_000);
        s.tokens.insert(token.clone(), ViewerToken::new(token, "bob"));
        late(u64::MAX);
        assert_eq!(s.total_bytes_served(), 0);
    }

    #[test]
    fn byte_counters_saturate_never_panic() {
        let mut s = session();
        let a = s.issue_token("alice", "").expect("issue");
        s.add_bytes(Some(&a), i64::MAX);
        s.add_bytes(Some(&a), 1);
        assert_eq!(s.tokens[&a].bytes_served(), i64::MAX);
    }

    #[test]
    fn session_map_create_get_drop() {
        let mut m = SessionMap::new();
        assert!(m.get("default").is_none());
        let s = m.get_or_create("default", "shh");
        assert_eq!(s.secret, "shh");
        // The same session again: the existing one stays (with its secret).
        let again = m.get_or_create("default", "other");
        assert_eq!(again.secret, "shh");
        m.drop("default");
        assert!(m.get("default").is_none());
    }

    #[test]
    fn last_seen_touch_and_stale_helper() {
        let mut s = session();
        let t = s.issue_token("alice", "").expect("issue");
        let now = base();
        s.tokens[&t].touch_at(now);
        let viewer = &s.tokens[&t];
        assert!(!viewer.is_stale_at(std::time::Duration::from_secs(30), now));
        // touch with an old stamp makes it stale; a later `now` again not.
        let viewer = {
            let v = s.tokens.get_mut(&t).expect("token");
            v.touch_at(
                DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
                    .expect("parse")
                    .with_timezone(&Utc),
            );
            &*v
        };
        assert!(viewer.is_stale_at(std::time::Duration::from_secs(30), now));
        let later = DateTime::parse_from_rfc3339("2020-01-01T00:00:10Z")
            .expect("parse")
            .with_timezone(&Utc);
        assert!(!viewer.is_stale_at(std::time::Duration::from_secs(30), later));
    }

    #[test]
    fn nudge_rate_cap_per_second_and_per_minute() {
        let mut viewer = ViewerToken::new("t", "a");
        let start = base();
        // Three in the same second go through, the fourth is dropped.
        for _ in 0..3 {
            assert!(viewer.take_nudge(start));
        }
        assert!(!viewer.take_nudge(start));
        // One second later: three more are fine, then the minute is full.
        let later = start + chrono::Duration::seconds(1);
        for i in 0..3 {
            assert!(viewer.take_nudge(later), "nudge {i} of the next second");
        }
        assert!(!viewer.take_nudge(later));
        // Nothing older than a minute still counts, so the cap opens again.
        let much_later = start + chrono::Duration::seconds(61);
        assert!(viewer.take_nudge(much_later));
    }

    #[test]
    fn nudge_cap_is_per_token() {
        let mut a = ViewerToken::new("a", "a");
        let mut b = ViewerToken::new("b", "b");
        let start = base();
        for _ in 0..3 {
            assert!(a.take_nudge(start));
        }
        assert!(!a.take_nudge(start));
        // b's cap is its own.
        assert!(b.take_nudge(start));
    }

    #[test]
    fn rename_and_host_flags_follow_the_token() {
        let mut s = session();
        let t = s.issue_token("alice", "").expect("issue");
        s.rename(&t, "  bob  ");
        assert_eq!(s.tokens[&t].name, "bob");
        s.rename(&t, "");
        assert_eq!(s.tokens[&t].name, "?");
        s.set_host(&t, true);
        assert!(s.tokens[&t].is_host);
        s.forget(&t);
        assert!(s.tokens.get(&t).is_none());
        assert_eq!(s.gate(Some(&t)), MediaGate::Unauthorized);
    }

    #[test]
    fn session_media_defaults_match_dart() {
        let m = SessionMedia::new("f.mkv", 10, 0.0);
        assert_eq!(m.media_id, 1);
        assert_eq!(m.url, None);
        assert_eq!(m.file, None);
        assert_eq!(m.jellyfin, None);
    }
}
