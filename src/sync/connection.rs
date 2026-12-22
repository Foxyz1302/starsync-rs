//! The connection state machine: a transport-agnostic port of Dart
//! `session/connection.dart` (+ the parts of `sync/sync_client.dart` that
//! own the welcome: token/member/instance/feed tracking) and the
//! `/health` version gate from `screens/home/health_probe.dart` /
//! `session/navigation.dart:165-178`.
//!
//! All clocks are injected (`now_ms` parameters, local epoch ms). The app
//! layer applies the returned [`ConnIntent`]s to its `Link` (dial with
//! the hello inside, or drop the socket); reconnect scheduling lives
//! here, driven by `tick`.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use starsync_core::constants::{CloseCodes, PROTO_MAX, PROTO_MIN};
use starsync_core::protocol::{pick_proto, valid_client_id};
use starsync_core::{
    Caps, ClientMsg, ErrCode, ErrorFrame, Health, HelloMessage, ServerMsg, User, WelcomeMessage,
};

use super::link::{Link, LinkEvent, PersistAck};
use super::{XorShift64, now_ms};

/// What hello says about this build (`hello.app`).
pub const APP_VERSION: &str = match option_env!("STARSYNC_RELEASE_VERSION") {
    Some(version) => version,
    None => "0.1.0-rune",
};

/// Silence thresholds (Dart `Connection` defaults, connection.dart:318-319).
pub const UNSTABLE_AFTER_MS: i64 = 3_000;
pub const SILENCE_LIMIT_MS: i64 = 9_000;
/// Welcome wait (Dart `sync_client.dart:148-150`).
pub const WELCOME_TIMEOUT_MS: i64 = 10_000;

/// Where the connection is (Dart `ConnState`, connection.dart:79-170).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnState {
    Closed,
    Connecting,
    Online,
    Unstable,
    Lost,
    Reconnecting { attempt: i64 },
    Refused { code: String, message: String },
    Replaced,
}

impl ConnState {
    /// A welcomed socket is up (Dart `online`).
    pub fn online(&self) -> bool {
        matches!(self, ConnState::Online | ConnState::Unstable)
    }

    /// The reconnect loop runs (Dart `retrying`).
    pub fn retrying(&self) -> bool {
        matches!(self, ConnState::Lost | ConnState::Reconnecting { .. })
    }

    pub fn label(&self) -> String {
        match self {
            ConnState::Closed => "closed".to_owned(),
            ConnState::Connecting => "connecting".to_owned(),
            ConnState::Online => "online".to_owned(),
            ConnState::Unstable => "unstable".to_owned(),
            ConnState::Lost => "lost".to_owned(),
            ConnState::Reconnecting { attempt } => format!("reconnecting ({attempt})"),
            ConnState::Refused { code, message } => {
                if code.is_empty() {
                    format!("refused: {message}")
                } else {
                    format!("refused ({code}): {message}")
                }
            }
            ConnState::Replaced => "replaced: Starsync was opened in another window".to_owned(),
        }
    }
}

/// What the app layer must do to the link after a state-machine step.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnIntent {
    /// Dial (again) and send this hello.
    Dial(ClientMsg),
    /// Close the socket now (terminal state, or silence drop).
    Drop,
}

/// Who to dial and as whom (a trimmed Dart `ConnectParams`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    pub secret: String,
    pub name: String,
}

/// The reconnect wait before `attempt` (1 = first after a drop):
/// 1 s doubling to a 15 s cap, ±20 % jitter (Dart `delayFor`,
/// connection.dart:610-614). Pure: `jitter01` is the random in [0, 1).
pub fn backoff_ms(attempt: i64, jitter01: f64) -> i64 {
    let shift = (attempt - 1).max(0).min(20) as u32;
    let base = 1_000i64 * (1i64 << shift);
    let capped = base.min(15_000);
    (capped as f64 * (0.8 + 0.4 * jitter01.clamp(0.0, 1.0))).round() as i64
}

/// `ConnReplaced` in plain words (connection.dart:173).
pub const REPLACED_TEXT: &str = "Starsync was opened in another window";
/// `ConnRefused('closed')` in plain words (connection.dart:177).
pub const STOPPED_SHARING_TEXT: &str = "the host stopped sharing their server";

/// A version refusal in plain words (Dart `versionText`,
/// connection.dart:182-189).
pub fn version_text(err: Option<&ErrorFrame>) -> String {
    let code = err.and_then(|e| e.code.as_deref());
    let max = err.and_then(|e| e.max);
    let min = err.and_then(|e| e.min);
    if code.is_none() || max.is_some_and(|m| m < PROTO_MIN) {
        "the host runs an older Starsync — they need to update".to_owned()
    } else if min.is_some_and(|m| m > PROTO_MAX) {
        "the host runs a newer Starsync — update the app".to_owned()
    } else {
        "the host runs a different Starsync version — update both apps".to_owned()
    }
}

fn connect_error_text(detail: &str) -> String {
    if detail.contains("Connection refused")
        || detail.contains("connection refused")
        || detail.contains("failed to lookup")
        || detail.contains("Name or service not known")
    {
        "host offline — check address and port".to_owned()
    } else if let Some(rest) = detail.strip_prefix("connect failed: ") {
        format!("connect failed: {rest}")
    } else {
        detail.to_owned()
    }
}

// ---------------------------------------------------------------------
// Identity store (Dart `ClientIdentity`, session/identity.dart:25-80)
// ---------------------------------------------------------------------

/// `hello.client` / `hello.seq`: a random id per install and a number
/// that rises with every connection this install makes (every dial,
/// reconnects included — `nextSeq()` is called per `_connect`,
/// connection.dart:487). Persisted as plain `key=value` lines, unix
/// 0600, written atomically (temp file + rename).
#[derive(Debug, Clone)]
pub struct IdentityStore {
    client_id: String,
    seq: i64,
    path: Option<PathBuf>,
}

impl IdentityStore {
    pub fn ephemeral() -> Self {
        Self {
            client_id: new_client_id(&mut XorShift64::from_time_and_pid()),
            seq: 0,
            path: None,
        }
    }

    pub fn load(path: PathBuf) -> Self {
        Self::load_profile(path, false)
    }

    fn load_profile(path: PathBuf, background: bool) -> Self {
        let mut id: Option<String> = None;
        let mut seq: i64 = 0;
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                if let Some((key, value)) = line.split_once('=') {
                    match key.trim() {
                        "clientId" => id = Some(value.trim().to_owned()),
                        "seq" => {
                            if let Ok(n) = value.trim().parse::<i64>() {
                                if n > 0 {
                                    seq = n;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        let valid = id.as_deref().is_some_and(valid_client_id);
        let client_id = if valid {
            id.unwrap()
        } else {
            new_client_id(&mut XorShift64::from_time_and_pid())
        };
        let store = Self {
            client_id,
            seq,
            path: Some(path),
        };
        if !valid {
            if background {
                drop(crate::state::settings::persist_identity(store.clone()));
            } else {
                let _ = store.persist();
            }
        }
        store
    }

    pub fn load_default() -> Self {
        Self::load_profile(Self::default_path(), true)
    }

    /// `<data dir>/identity.txt` via the one platform resolver
    /// (`platform::paths`): Linux `$XDG_DATA_HOME/starsync/…` else
    /// `~/.local/share/starsync/…`; Windows
    /// `%APPDATA%\Starsync\identity.txt`. No Android paths —
    /// Android comes only after desktop 1:1 parity.
    pub fn default_path() -> PathBuf {
        crate::platform::paths::identity_path_current()
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn seq(&self) -> i64 {
        self.seq
    }

    /// The `seq` for the next hello: one higher than any before, stored
    /// at once.
    pub fn next_seq(&mut self) -> i64 {
        self.seq += 1;
        let _ = self.persist();
        self.seq
    }

    pub(crate) fn persist(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(
            "identity.txt.tmp-{}",
            std::process::id()
        ));
        let body = format!("clientId={}\nseq={}\n", self.client_id, self.seq);
        let written = (|| -> std::io::Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }
}

/// 16 random bytes as 22 characters of base64url (Dart `newClientId`,
/// identity.dart:76-79; the byte source is xorshift here, no rand dep).
fn new_client_id(rng: &mut XorShift64) -> String {
    let bytes: Vec<u8> = (0..16).map(|_| rng.next_byte()).collect();
    base64url_encode(&bytes)
}

fn base64url_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

// ---------------------------------------------------------------------
// /health gate (Dart health_probe.dart + navigation.dart:165-178)
// ---------------------------------------------------------------------

/// A failed health probe: `code` is `"version"` (mismatch, terminal) or
/// `""` (offline/unreachable), `message` in plain words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthFail {
    pub code: String,
    pub message: String,
}

/// The gate message when `health` has no version in common with this
/// build, `None` when the ranges meet (or the server says no version —
/// Dart `fit` is null then and the join proceeds). Port of Dart
/// `versionFit` + `versionGateText` (health_probe.dart:26-31, 93-97).
pub fn version_fit_message(health: &Health) -> Option<String> {
    let told = health.proto_min.is_some() || health.proto_max.is_some();
    if !told && health.proto == 0 {
        return None;
    }
    let min = health.proto_min.unwrap_or(health.proto);
    let max = health.proto_max.unwrap_or(health.proto);
    let overlap = pick_proto(PROTO_MIN, PROTO_MAX, min, max);
    if overlap.is_some() {
        return None;
    }
    let you_update = min > PROTO_MAX;
    let label = health_label(health);
    let who = if label.is_empty() { "The server" } else { label };
    let version = health.version.trim();
    let runs = if !version.is_empty() {
        format!("{who} runs Starsync {version}")
    } else if you_update {
        format!("{who} runs a newer Starsync")
    } else {
        format!("{who} runs an older Starsync")
    };
    Some(format!(
        "{runs} — {}",
        if you_update {
            "you need to update"
        } else {
            "they need to update"
        }
    ))
}

/// The server's own name for people ('' for the default `server`;
/// Dart `ServerHealth.label`, health_probe.dart:67).
fn health_label(health: &Health) -> &str {
    let name = health.name.trim();
    if name.is_empty() || name == "server" {
        ""
    } else {
        name
    }
}

/// Raw `GET /health` over a plain TCP socket (3 s budget, Dart
/// `defaultHealthGet`), without the version gate: `Ok` carries the
/// health body even when our protocol ranges do not intersect the
/// server's (the join popover's recents show that as a needs-update
/// chip, Dart `ServerHealth.needsUpdate` — connect_cards.dart:366).
/// [`probe_health`] is this plus the gate, for dialling.
pub fn probe_health_full(host: &str, port: u16) -> Result<Health, HealthFail> {
    let offline = || HealthFail {
        code: String::new(),
        message: "host offline — check address and port".to_owned(),
    };
    let authority_host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let mut stream = super::connect_resolved((host, port), Duration::from_secs(3)).map_err(|_| offline())?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).map_err(|_| offline())?;
    stream.set_write_timeout(Some(Duration::from_secs(3))).map_err(|_| offline())?;
    let request = format!(
        "GET /health HTTP/1.1\r\nHost: {authority_host}:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).map_err(|_| offline())?;
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > 64 * 1024 {
                    break;
                }
                if raw.windows(4).any(|w| w == b"\r\n\r\n") && raw.len() > 4 {
                    // Body may still be arriving; keep reading to EOF or
                    // timeout — `Connection: close` ends it.
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let Some(split) = text.find("\r\n\r\n") else {
        return Err(offline());
    };
    let (head, body) = text.split_at(split);
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(offline());
    }
    let health: Health = serde_json::from_str(body.trim()).map_err(|_| offline())?;
    if !health.ok {
        return Err(offline());
    }
    Ok(health)
}

/// [`probe_health_full`] plus the version gate (dialling): a
/// mismatched server is `Err(HealthFail { code: "version", .. })`.
pub fn probe_health(host: &str, port: u16) -> Result<Health, HealthFail> {
    let health = probe_health_full(host, port)?;
    if let Some(message) = version_fit_message(&health) {
        return Err(HealthFail {
            code: "version".to_owned(),
            message,
        });
    }
    Ok(health)
}

// ---------------------------------------------------------------------
// The state machine
// ---------------------------------------------------------------------

pub struct Connection {
    params: Option<ConnectParams>,
    state: ConnState,
    identity: IdentityStore,
    pending_persist: Option<PersistAck>,
    caps: Caps,
    rng: XorShift64,
    closed: bool,
    ever_online: bool,
    awaiting_welcome: bool,
    dial_started_at: Option<i64>,
    attempt: i64,
    next_attempt_at: Option<i64>,
    last_frame_at: Option<i64>,
    last_error: Option<String>,
    // SyncClient's session memory (outlives a dropped socket).
    token: String,
    member_id: String,
    instance: String,
    last_feed_seq: i64,
    /// The profile hello carries besides the name (`hello.user`):
    /// the app's stored picture (base64, '' none) and colour wire
    /// (None = omit). Set by the app before `begin` (like
    /// `set_jellyfin_capability`); every (re)dial reads them.
    hello_avatar: Arc<str>,
    hello_color: Option<String>,
    /// The host key sent in hello (own server): empty/none for friends.
    hello_host_key: Option<String>,
}

impl Connection {
    pub fn new(params: ConnectParams, identity: IdentityStore) -> Self {
        Self::with_seed(params, identity, {
            let seed = now_ms() as u64 ^ ((std::process::id() as u64) << 32);
            seed
        })
    }

    pub fn with_seed(params: ConnectParams, identity: IdentityStore, seed: u64) -> Self {
        Self {
            params: Some(params),
            state: ConnState::Closed,
            identity,
            pending_persist: None,
            caps: Caps {
                source: true,
                resolve: true,
                jellyfin: false,
            },
            rng: XorShift64::seeded(seed),
            closed: false,
            ever_online: false,
            awaiting_welcome: false,
            dial_started_at: None,
            attempt: 0,
            next_attempt_at: None,
            last_frame_at: None,
            last_error: None,
            token: String::new(),
            member_id: String::new(),
            instance: String::new(),
            last_feed_seq: 0,
            hello_avatar: Arc::from(""),
            hello_color: None,
            hello_host_key: None,
        }
    }

    pub fn state(&self) -> &ConnState {
        &self.state
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn member_id(&self) -> &str {
        &self.member_id
    }

    pub fn instance(&self) -> &str {
        &self.instance
    }

    pub fn last_feed_seq(&self) -> i64 {
        self.last_feed_seq
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn params(&self) -> Option<&ConnectParams> {
        self.params.as_ref()
    }

    /// Test seam: rewrite the dialled secret (open-server cases).
    #[cfg(test)]
    pub fn set_secret_for_test(&mut self, secret: &str) {
        if let Some(params) = &mut self.params {
            params.secret = secret.to_owned();
        }
    }

    /// Whether this install currently plays Jellyfin with its own
    /// account (the app refreshes it from its account store; Dart
    /// recomputes `caps.jellyfin` at every hello,
    /// session_coordinator.dart:491). Read at the next dial.
    pub fn set_jellyfin_capability(&mut self, on: bool) {
        self.caps.jellyfin = on;
    }

    /// Whether this install resolves page links (its yt-dlp is
    /// there; Dart recomputes `caps.resolve` at every connect,
    /// session_coordinator.dart:486-502). Read at the next dial.
    pub fn set_resolve_capability(&mut self, on: bool) {
        self.caps.resolve = on;
    }

    /// The picture/colour `hello.user` carries from the next dial
    /// on (the app's stored profile; Dart sends both in every hello).
    pub fn set_hello_profile(&mut self, avatar_b64: impl Into<Arc<str>>, color_wire: Option<String>) {
        self.hello_avatar = avatar_b64.into();
        self.hello_color = color_wire;
    }

    /// The host key the next hello carries: our own server marks the
    /// member `host` (its crown). Not set for a friend's server.
    pub fn set_host_key(&mut self, key: &str) {
        self.hello_host_key = (!key.is_empty()).then(|| key.to_owned());
    }

    pub fn identity(&self) -> &IdentityStore {
        &self.identity
    }

    /// The first dial of a session (Dart `begin` + `dial`).
    pub fn begin(&mut self, now_ms: i64) -> Vec<ConnIntent> {
        self.closed = false;
        self.ever_online = false;
        self.attempt = 0;
        self.next_attempt_at = None;
        self.awaiting_welcome = true;
        self.dial_started_at = Some(now_ms);
        self.state = ConnState::Connecting;
        vec![ConnIntent::Dial(self.hello(false))]
    }

    /// "Retry" (Dart `retry`, connection.dart:684-692): a reconnect after
    /// the first backoff, whatever the state.
    pub fn retry(&mut self, now_ms: i64) -> Vec<ConnIntent> {
        if self.params.is_none() {
            return Vec::new();
        }
        self.closed = false;
        self.attempt = 0;
        self.next_attempt_at = Some(now_ms + self.delay_for(1));
        self.state = ConnState::Lost;
        Vec::new()
    }

    /// "Stop reconnecting" / leave (Dart `stop`/`cancelReconnect`).
    pub fn cancel(&mut self) -> Vec<ConnIntent> {
        self.closed = true;
        self.next_attempt_at = None;
        self.awaiting_welcome = false;
        self.state = ConnState::Closed;
        vec![ConnIntent::Drop]
    }

    /// Hand the exact reservation to this dial. Never let a stale intent
    /// consume a newer dial's acknowledgement or send a hello twice.
    pub fn dispatch_dial(&mut self, link: &mut dyn Link, msg: &ClientMsg) {
        let Some(params) = &self.params else { return };
        let ClientMsg::Hello(hello) = msg else { return };
        if hello.seq != self.identity.seq || self.closed {
            return;
        }
        let ack = self.pending_persist.take();
        if self.identity.path.is_some() && ack.is_none() {
            return;
        }
        link.connect_after(&params.host, params.port, msg, ack);
    }

    fn hello(&mut self, reconnect: bool) -> ClientMsg {
        let params = self.params.clone().unwrap_or_default_params();
        self.identity.seq += 1;
        let seq = self.identity.seq;
        self.pending_persist = self.identity.path.as_ref()
            .map(|_| crate::state::settings::persist_identity(self.identity.clone()));
        let feed_after = if reconnect && !self.instance.is_empty() && self.last_feed_seq > 0 {
            Some(self.last_feed_seq)
        } else {
            None
        };
        ClientMsg::Hello(HelloMessage {
            proto_min: PROTO_MIN,
            proto: PROTO_MAX,
            secret: params.secret,
            user: User {
                name: params.name,
                avatar: self.hello_avatar.to_string(),
                color: self.hello_color.clone(),
            },
            media: serde_json::json!({}),
            host_key: self.hello_host_key.clone(),
            client: Some(self.identity.client_id().to_owned()),
            seq,
            app: APP_VERSION.to_owned(),
            platform: platform_name().to_owned(),
            caps: self.caps,
            feed_after,
            extra: [("liveCaptions".into(), true.into())].into(),
        })
    }

    /// The jittered wait before `attempt` (1-based), Dart `delayFor`.
    pub fn delay_for(&mut self, attempt: i64) -> i64 {
        let jitter = self.rng.next_f64();
        backoff_ms(attempt, jitter)
    }

    pub fn on_event(&mut self, event: &LinkEvent, now_ms: i64) -> Vec<ConnIntent> {
        match event {
            LinkEvent::Open => Vec::new(),
            LinkEvent::Frame(msg) => self.on_frame(msg, now_ms),
            LinkEvent::Refused { code, message } => {
                if code == "version" {
                    self.end(ConnState::Refused {
                        code: code.clone(),
                        message: message.clone(),
                    })
                } else if !self.ever_online {
                    self.end(ConnState::Refused {
                        code: code.clone(),
                        message: message.clone(),
                    })
                } else {
                    self.dropped_after_failure(now_ms)
                }
            }
            LinkEvent::Closed { detail, code } => self.on_closed(*code, detail, now_ms),
        }
    }

    fn on_frame(&mut self, msg: &ServerMsg, now_ms: i64) -> Vec<ConnIntent> {
        self.last_frame_at = Some(now_ms);
        if matches!(self.state, ConnState::Unstable) {
            self.state = ConnState::Online;
        }
        match msg {
            ServerMsg::Welcome(welcome) => {
                self.on_welcome(welcome, now_ms);
                Vec::new()
            }
            ServerMsg::Feed(feed) => {
                if feed.seq > self.last_feed_seq {
                    self.last_feed_seq = feed.seq;
                }
                Vec::new()
            }
            ServerMsg::Err(frame) => self.on_err_frame(frame, now_ms),
            _ => Vec::new(),
        }
    }

    fn on_welcome(&mut self, welcome: &WelcomeMessage, now_ms: i64) {
        let same_server = !self.instance.is_empty() && self.instance == welcome.instance;
        self.token = welcome.token.clone();
        self.member_id = welcome.member_id.clone();
        // Another server's lines count from 1 again (sync_client.dart:159).
        if !same_server {
            self.last_feed_seq = 0;
        } else {
            for feed in &welcome.feed {
                if feed.seq > self.last_feed_seq {
                    self.last_feed_seq = feed.seq;
                }
            }
        }
        self.instance = welcome.instance.clone();
        self.awaiting_welcome = false;
        self.dial_started_at = None;
        self.ever_online = true;
        self.attempt = 0;
        self.next_attempt_at = None;
        self.last_frame_at = Some(now_ms);
        if !self.closed {
            self.state = ConnState::Online;
        }
    }

    fn on_err_frame(&mut self, frame: &ErrorFrame, now_ms: i64) -> Vec<ConnIntent> {
        if self.awaiting_welcome {
            return self.terminal_for_err(frame, now_ms);
        }
        if frame.code_parsed() == Some(ErrCode::Replaced) {
            return self.end(ConnState::Replaced);
        }
        self.last_error = Some(frame.message.clone());
        Vec::new()
    }

    /// Terminal state for a refused hello (Dart `_terminalFor`,
    /// connection.dart:212-231), or a scheduled reconnect when a later
    /// attempt was refused non-terminally.
    fn terminal_for_err(&mut self, frame: &ErrorFrame, now_ms: i64) -> Vec<ConnIntent> {
        self.awaiting_welcome = false;
        // A proto 15 server's codeless proto mismatch.
        if frame.code.is_none() && frame.message.contains("proto mismatch") {
            return self.end(ConnState::Refused {
                code: "version".to_owned(),
                message: version_text(Some(frame)),
            });
        }
        match frame.code_parsed() {
            Some(ErrCode::Replaced) | Some(ErrCode::Stale) => self.end(ConnState::Replaced),
            Some(ErrCode::Version) => self.end(ConnState::Refused {
                code: "version".to_owned(),
                message: version_text(Some(frame)),
            }),
            Some(ErrCode::Secret) => self.end(ConnState::Refused {
                code: "secret".to_owned(),
                message: "wrong server password (401)".to_owned(),
            }),
            _ => {
                if !self.ever_online {
                    self.end(ConnState::Refused {
                        code: String::new(),
                        message: if frame.message.is_empty() {
                            "refused".to_owned()
                        } else {
                            frame.message.clone()
                        },
                    })
                } else {
                    self.dropped_after_failure(now_ms)
                }
            }
        }
    }

    fn on_closed(&mut self, code: Option<i64>, detail: &str, now_ms: i64) -> Vec<ConnIntent> {
        if self.closed {
            self.state = ConnState::Closed;
            return Vec::new();
        }
        if self.awaiting_welcome {
            self.awaiting_welcome = false;
            self.dial_started_at = None;
            return match code {
                Some(c) if c == CloseCodes::REPLACED || c == CloseCodes::STALE => {
                    self.end(ConnState::Replaced)
                }
                Some(c) if c == CloseCodes::VERSION => self.end(ConnState::Refused {
                    code: "version".to_owned(),
                    message: version_text(None),
                }),
                Some(c) if c == CloseCodes::SECRET => self.end(ConnState::Refused {
                    code: "secret".to_owned(),
                    message: "wrong server password (401)".to_owned(),
                }),
                Some(c) if c == CloseCodes::CLOSED => self.end(ConnState::Refused {
                    code: "closed".to_owned(),
                    message: STOPPED_SHARING_TEXT.to_owned(),
                }),
                _ => {
                    if !self.ever_online {
                        self.end(ConnState::Refused {
                            code: String::new(),
                            message: connect_error_text(detail),
                        })
                    } else {
                        self.dropped_after_failure(now_ms)
                    }
                }
            };
        }
        if self.state.online() {
            // Mid-session close codes end the connection the same way
            // (Dart `_onStatus`, connection.dart:529-541).
            return match code {
                Some(c) if c == CloseCodes::REPLACED || c == CloseCodes::STALE => {
                    self.end(ConnState::Replaced)
                }
                Some(c) if c == CloseCodes::VERSION => self.end(ConnState::Refused {
                    code: "version".to_owned(),
                    message: version_text(None),
                }),
                Some(c) if c == CloseCodes::SECRET => self.end(ConnState::Refused {
                    code: "secret".to_owned(),
                    message: "wrong server password (401)".to_owned(),
                }),
                Some(c) if c == CloseCodes::CLOSED => self.end(ConnState::Refused {
                    code: "closed".to_owned(),
                    message: STOPPED_SHARING_TEXT.to_owned(),
                }),
                _ => self.dropped(now_ms),
            };
        }
        Vec::new()
    }

    /// A terminal state: no more attempts, the socket goes (Dart `_end`).
    fn end(&mut self, state: ConnState) -> Vec<ConnIntent> {
        self.closed = true;
        self.next_attempt_at = None;
        self.awaiting_welcome = false;
        self.state = state;
        vec![ConnIntent::Drop]
    }

    /// Lost: the socket goes (already closed), a reconnect is scheduled
    /// (Dart `_dropped`/`scheduleReconnect`).
    fn dropped(&mut self, now_ms: i64) -> Vec<ConnIntent> {
        if self.closed || self.state.retrying() {
            return Vec::new();
        }
        self.attempt = 0;
        self.state = ConnState::Lost;
        let delay = self.delay_for(self.attempt + 1);
        self.next_attempt_at = Some(now_ms + delay);
        vec![ConnIntent::Drop]
    }

    /// A reconnect attempt failed non-terminally: stay retrying, arm the
    /// next attempt (Dart `_retryAfterFailure`).
    fn dropped_after_failure(&mut self, now_ms: i64) -> Vec<ConnIntent> {
        self.awaiting_welcome = false;
        self.dial_started_at = None;
        if self.closed {
            self.state = ConnState::Closed;
            return Vec::new();
        }
        if !self.ever_online {
            return self.end(ConnState::Refused {
                code: String::new(),
                message: "connect failed".to_owned(),
            });
        }
        if !self.state.retrying() {
            self.state = ConnState::Lost;
        }
        let delay = self.delay_for(self.attempt + 1);
        self.next_attempt_at = Some(now_ms + delay);
        vec![ConnIntent::Drop]
    }

    /// Silence policy + reconnect clock (Dart `_beat`'s silence check and
    /// the reconnect timer). `link_open` is the transport's word: while
    /// a dial is in flight no new attempt starts.
    pub fn tick(&mut self, now_ms: i64, link_open: bool) -> Vec<ConnIntent> {
        if self.closed {
            return Vec::new();
        }
        // Welcome timeout (sync_client.dart: the 10 s dial wait).
        if self.awaiting_welcome
            && self
                .dial_started_at
                .is_some_and(|started| now_ms - started >= WELCOME_TIMEOUT_MS)
        {
            self.awaiting_welcome = false;
            self.dial_started_at = None;
            if !self.ever_online {
                return self.end(ConnState::Refused {
                    code: String::new(),
                    message: "connect failed: timed out waiting for welcome".to_owned(),
                });
            }
            return self.dropped_after_failure(now_ms);
        }
        if self.state.online() {
            if let Some(last) = self.last_frame_at {
                let quiet = now_ms - last;
                if quiet >= SILENCE_LIMIT_MS {
                    return self.dropped(now_ms);
                }
                if quiet >= UNSTABLE_AFTER_MS && matches!(self.state, ConnState::Online) {
                    self.state = ConnState::Unstable;
                } else if quiet < UNSTABLE_AFTER_MS && matches!(self.state, ConnState::Unstable) {
                    self.state = ConnState::Online;
                }
            }
        }
        if self.state.retrying()
            && self.params.is_some()
            && !link_open
            && self
                .next_attempt_at
                .is_some_and(|at| now_ms >= at)
        {
            self.attempt += 1;
            self.state = ConnState::Reconnecting {
                attempt: self.attempt,
            };
            self.next_attempt_at = None;
            self.awaiting_welcome = true;
            self.dial_started_at = Some(now_ms);
            return vec![ConnIntent::Dial(self.hello(true))];
        }
        Vec::new()
    }
}

fn platform_name() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "unknown"
    }
}

trait UnwrapParams {
    fn unwrap_or_default_params(self) -> ConnectParams;
}

impl UnwrapParams for Option<ConnectParams> {
    fn unwrap_or_default_params(self) -> ConnectParams {
        self.unwrap_or(ConnectParams {
            host: String::new(),
            port: 0,
            secret: String::new(),
            name: String::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::{FeedMessage, WelcomeMessage};

    fn params() -> ConnectParams {
        ConnectParams {
            host: "127.0.0.1".to_owned(),
            port: 18082,
            secret: "probe-pw".to_owned(),
            name: "Rune".to_owned(),
        }
    }

    fn conn() -> Connection {
        Connection::with_seed(params(), IdentityStore::ephemeral(), 7)
    }

    fn welcome(instance: &str, resumed: bool) -> ServerMsg {
        ServerMsg::Welcome(WelcomeMessage {
            proto: 17,
            token: "tok1".to_owned(),
            member_id: "m1".to_owned(),
            resumed,
            instance: instance.to_owned(),
            grace: 600,
            ..WelcomeMessage::default()
        })
    }

    fn hello_of(intents: &[ConnIntent]) -> HelloMessage {
        match &intents[0] {
            ConnIntent::Dial(ClientMsg::Hello(hello)) => hello.clone(),
            other => panic!("expected dial hello, got {other:?}"),
        }
    }

    #[test]
    fn hello_shape_media_empty_caps_and_identity() {
        let mut c = conn();
        let intents = c.begin(1_000);
        let hello = hello_of(&intents);
        assert_eq!(hello.proto_min, 17);
        assert_eq!(hello.proto, 17);
        assert_eq!(hello.secret, "probe-pw");
        assert_eq!(hello.user.name, "Rune");
        assert_eq!(hello.user.avatar, "");
        assert_eq!(hello.media, serde_json::json!({}));
        assert_eq!(
            hello.caps,
            Caps {
                source: true,
                resolve: true,
                jellyfin: false
            }
        );
        // Caps refresh from the app's stores before a dial: linked
        // Jellyfin account on, no yt-dlp here off (Dart caps build).
        let mut c2 = conn();
        c2.set_jellyfin_capability(true);
        c2.set_resolve_capability(false);
        let hello = hello_of(&c2.begin(2_000));
        assert_eq!(
            hello.caps,
            Caps {
                source: true,
                resolve: false,
                jellyfin: true
            },
            "caps reflect capability setters at dial time"
        );
        assert_eq!(hello.app, APP_VERSION);
        assert_eq!(hello.platform, "linux");
        assert_eq!(hello.seq, 1);
        let id = hello.client.as_deref().expect("client id");
        assert!(valid_client_id(id), "client id valid: {id}");
        assert_eq!(id.len(), 22);
        assert_eq!(hello.feed_after, None);
    }

    #[test]
    fn welcome_goes_online_and_stores_member() {
        let mut c = conn();
        c.begin(0);
        let intents = c.on_event(&LinkEvent::Frame(welcome("boot1", false)), 100);
        assert!(intents.is_empty());
        assert_eq!(c.state(), &ConnState::Online);
        assert!(c.state().online());
        assert_eq!(c.token(), "tok1");
        assert_eq!(c.member_id(), "m1");
        assert_eq!(c.instance(), "boot1");
    }

    #[test]
    fn hello_carries_the_stored_profile_from_the_next_dial() {
        let mut c = conn();
        c.set_hello_profile("aGVsbG8=", Some("#673ab7".to_owned()));
        let hello = hello_of(&c.begin(0));
        assert_eq!(hello.user.avatar, "aGVsbG8=");
        assert_eq!(hello.user.color.as_deref(), Some("#673ab7"));
        assert_eq!(hello.user.name, "Rune");
        // A reconnect hello carries the same profile.
        c.on_event(&LinkEvent::Frame(welcome("boot1", false)), 10);
        c.on_event(&LinkEvent::Closed { detail: "closed".to_owned(), code: None }, 20);
        let dial = |intents: &[ConnIntent]| {
            intents
                .iter()
                .find_map(|i| match i {
                    ConnIntent::Dial(ClientMsg::Hello(hello)) => Some(hello.clone()),
                    _ => None,
                })
                .expect("a dial intent")
        };
        let redial = dial(&c.tick(30_000, false));
        assert_eq!(redial.user.avatar, "aGVsbG8=");
        assert_eq!(redial.user.color.as_deref(), Some("#673ab7"));
        // Clearing restores the omit/empty defaults on the next dial.
        c.set_hello_profile("", None);
        c.on_event(&LinkEvent::Closed { detail: "closed".to_owned(), code: None }, 40_000);
        let again = dial(&c.tick(120_000, false));
        assert_eq!(again.user.avatar, "");
        assert_eq!(again.user.color, None);
    }

    #[test]
    fn wrong_secret_err_refuses_with_message() {
        let mut c = conn();
        c.begin(0);
        let err = ServerMsg::Err(ErrorFrame {
            code: Some("secret".to_owned()),
            message: "wrong secret".to_owned(),
            ..ErrorFrame::default()
        });
        let intents = c.on_event(&LinkEvent::Frame(err), 50);
        assert_eq!(intents, vec![ConnIntent::Drop]);
        assert_eq!(
            c.state(),
            &ConnState::Refused {
                code: "secret".to_owned(),
                message: "wrong server password (401)".to_owned()
            }
        );
        // Terminal: no reconnect is ever scheduled.
        assert!(c.tick(60_000, false).is_empty());
    }

    #[test]
    fn replaced_err_and_close_code_end_as_replaced() {
        let mut c = conn();
        c.begin(0);
        c.on_event(&LinkEvent::Frame(welcome("boot1", false)), 10);
        let err = ServerMsg::Err(ErrorFrame {
            code: Some("replaced".to_owned()),
            message: "replaced".to_owned(),
            ..ErrorFrame::default()
        });
        c.on_event(&LinkEvent::Frame(err), 20);
        assert_eq!(c.state(), &ConnState::Replaced);
        assert_eq!(ConnState::Replaced.label(), format!("replaced: {REPLACED_TEXT}"));
    }

    #[test]
    fn silence_goes_unstable_then_lost_with_drop() {
        let mut c = conn();
        c.begin(0);
        c.on_event(&LinkEvent::Frame(welcome("boot1", false)), 1_000);
        assert!(c.tick(3_999, true).is_empty());
        assert_eq!(c.state(), &ConnState::Online);
        c.tick(4_000, true);
        assert_eq!(c.state(), &ConnState::Unstable);
        // A fresh frame brings it back online.
        c.on_event(
            &LinkEvent::Frame(ServerMsg::Pong(starsync_core::PongMessage {
                client_ms: 1,
                server_ms: 2,
            })),
            4_500,
        );
        assert_eq!(c.state(), &ConnState::Online);
        // 9 s of silence from the last frame: lost, socket dropped.
        let intents = c.tick(13_500, true);
        assert_eq!(c.state(), &ConnState::Lost);
        assert_eq!(intents, vec![ConnIntent::Drop]);
        assert!(c.tick(14_299, false).is_empty());
        assert!(matches!(c.tick(14_700, false).as_slice(), [ConnIntent::Dial(_)]));
    }

    #[test]
    fn refused_reconnect_rearms_backoff_without_waiting_for_welcome() {
        let mut c = conn();
        c.begin(0);
        c.on_event(&LinkEvent::Frame(welcome("boot1", false)), 100);
        c.tick(9_100, true);
        assert!(matches!(c.tick(10_400, false).as_slice(), [ConnIntent::Dial(_)]));
        let refused = LinkEvent::Refused { code: String::new(), message: "offline".into() };
        assert_eq!(c.on_event(&refused, 10_500), vec![ConnIntent::Drop]);
        assert!(!c.awaiting_welcome);
        assert_eq!(c.dial_started_at, None);
        assert!(c.tick(12_099, false).is_empty());
        assert!(matches!(c.tick(12_900, false).as_slice(), [ConnIntent::Dial(_)]));
    }

    #[test]
    fn backoff_schedule_doubles_caps_and_jitters() {
        // Jitter at the mean (0.5): exact Dart values.
        assert_eq!(backoff_ms(1, 0.5), 1_000);
        assert_eq!(backoff_ms(2, 0.5), 2_000);
        assert_eq!(backoff_ms(3, 0.5), 4_000);
        assert_eq!(backoff_ms(4, 0.5), 8_000);
        assert_eq!(backoff_ms(5, 0.5), 15_000, "capped at 15 s");
        assert_eq!(backoff_ms(9, 0.5), 15_000);
        // Jitter bounds: ±20 %.
        assert_eq!(backoff_ms(1, 0.0), 800);
        assert_eq!(backoff_ms(1, 1.0), 1_200);
        assert_eq!(backoff_ms(0, 0.5), 1_000, "attempt 0 reads as attempt 1");
    }

    #[test]
    fn feed_after_tracked_and_reset_when_instance_changes() {
        let mut c = conn();
        c.begin(0);
        c.on_event(&LinkEvent::Frame(welcome("bootA", false)), 10);
        c.on_event(
            &LinkEvent::Frame(ServerMsg::Feed(FeedMessage {
                seq: 41,
                ..FeedMessage::default()
            })),
            20,
        );
        assert_eq!(c.last_feed_seq(), 41);
        // Drop, then the reconnect dial carries feedAfter.
        c.on_event(
            &LinkEvent::Closed {
                detail: "read failed".to_owned(),
                code: None,
            },
            30,
        );
        assert_eq!(c.state(), &ConnState::Lost);
        let mut dialed: Option<HelloMessage> = None;
        for now in (30..30_000).step_by(250) {
            for intent in c.tick(now, false) {
                if let ConnIntent::Dial(ClientMsg::Hello(h)) = intent {
                    dialed = Some(h);
                }
            }
            if dialed.is_some() {
                break;
            }
        }
        let hello = dialed.expect("reconnect dial");
        assert_eq!(hello.feed_after, Some(41));
        assert!(matches!(c.state(), ConnState::Reconnecting { attempt: 1 }));
        // A restarted server (new instance): feed counting restarts.
        c.on_event(&LinkEvent::Frame(welcome("bootB", false)), 40_000);
        assert_eq!(c.state(), &ConnState::Online);
        assert_eq!(c.last_feed_seq(), 0);
        assert_eq!(c.instance(), "bootB");
    }

    #[test]
    fn close_4016_and_version_refusals_map_to_refused() {
        let mut c = conn();
        c.begin(0);
        c.on_event(
            &LinkEvent::Closed {
                detail: "closed".to_owned(),
                code: Some(CloseCodes::CLOSED),
            },
            10,
        );
        assert_eq!(
            c.state(),
            &ConnState::Refused {
                code: "closed".to_owned(),
                message: STOPPED_SHARING_TEXT.to_owned()
            }
        );

        let mut c = conn();
        c.begin(0);
        c.on_event(
            &LinkEvent::Refused {
                code: "version".to_owned(),
                message: "The server runs an older Starsync — they need to update".to_owned(),
            },
            10,
        );
        assert!(matches!(c.state(), ConnState::Refused { code, .. } if code == "version"));
        assert!(c.tick(60_000, false).is_empty(), "health refusal is terminal");
    }

    #[test]
    fn identity_reservations_survive_cancelled_dials_and_reconnect_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.txt");
        let identity = IdentityStore::load_profile(path.clone(), true);
        let mut c = Connection::new(params(), identity);
        let first = hello_of(&c.begin(0));
        c.cancel();
        drop(c.pending_persist.take());
        crate::state::settings::flush_persist_worker();
        assert_eq!(IdentityStore::load(path.clone()).seq(), first.seq);

        // A new connection inherits the last reservation even when the
        // previous socket never sent its hello.
        let mut replacement = Connection::new(params(), c.identity().clone());
        for _ in 0..8 {
            replacement.begin(1);
        }
        assert!(replacement.pending_persist.take().unwrap().blocking_recv().unwrap());
        let loaded = IdentityStore::load(path);
        assert_eq!(loaded.client_id(), c.identity().client_id());
        assert_eq!(loaded.seq(), first.seq + 8);
    }

    #[test]
    fn identity_failed_write_refuses_reservation_and_ephemeral_needs_no_disk() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, b"fixture").unwrap();
        let mut c = Connection::new(params(), IdentityStore::load(blocker.join("identity.txt")));
        c.begin(0);
        assert!(!c.pending_persist.take().unwrap().blocking_recv().unwrap());

        let mut c = conn();
        let first = hello_of(&c.begin(0));
        assert!(c.pending_persist.is_none());
        let mut link = crate::sync::link::FakeLink::new();
        c.dispatch_dial(&mut link, &ClientMsg::Hello(first));
        assert_eq!(link.connects.len(), 1);
    }

    #[test]
    fn identity_store_persists_id_and_seq_atomically_0600() {
        let nanos = now_ms() as u128;
        let dir = std::env::temp_dir().join(format!("starsync-identity-test-{nanos}"));
        let path = dir.join("identity.txt");
        let mut store = IdentityStore::load(path.clone());
        let id = store.client_id().to_owned();
        assert!(valid_client_id(&id));
        assert_eq!(store.next_seq(), 1);
        assert_eq!(store.next_seq(), 2);

        let reloaded = IdentityStore::load(path.clone());
        assert_eq!(reloaded.client_id(), id);
        assert_eq!(reloaded.seq(), 2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "identity file is 0600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_fit_message_ports_the_gate_words() {
        let mut health = Health {
            ok: true,
            proto: 15,
            proto_min: Some(15),
            proto_max: Some(15),
            version: "1.2.1".to_owned(),
            name: "Bob's server".to_owned(),
            ..Health::default()
        };
        assert_eq!(
            version_fit_message(&health).as_deref(),
            Some("Bob's server runs Starsync 1.2.1 — they need to update")
        );
        health.proto_min = Some(17);
        health.proto_max = Some(17);
        assert_eq!(version_fit_message(&health), None);
        health.proto_min = Some(18);
        health.proto_max = Some(19);
        health.name = "server".to_owned();
        health.version = String::new();
        assert_eq!(
            version_fit_message(&health).as_deref(),
            Some("The server runs a newer Starsync — you need to update")
        );
        // No version told: no gate (Dart `fit` null).
        let bare = Health {
            ok: true,
            ..Health::default()
        };
        assert_eq!(version_fit_message(&bare), None);
    }
}
