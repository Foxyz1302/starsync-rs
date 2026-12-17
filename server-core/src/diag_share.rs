// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/diag_share.rs
//! Port of `packages/core/lib/src/diag_share.dart`.
//!
//! Diagnostics sharing (ARCHITECTURE "Logging", PROTOCOL "Diagnostics"):
//! each app sends its log lines to the server, which merges them with its
//! own into one session log. The batch format both sides use, and the
//! app's sender.
//!
//! Dart's async HTTP maps to `reqwest` on tokio: [`DiagUploader::flush`],
//! [`DiagUploader::mark_problem`], [`DiagUploader::fetch_session_log`] and
//! [`DiagUploader::stop`] are `async`; `tick` spawns the flush on the
//! current tokio runtime. The uploader itself is cheaply clonable and
//! thread-safe (its state sits behind a lock), and it subscribes to the
//! [`crate::logging`] global record stream where Dart listened on
//! `Logger.root.onRecord`.
//!
//! API mapping (Dart -> Rust): `DiagLine`/`DiagMark`/`DiagBatch` keep their
//! names (JSON keys `t`/`l`/`n`/`m`, `v`/`share`/`lines`/`dropped`/`marks`
//! unchanged), `gunzipCapped` -> [`gunzip_capped`], `DiagTarget` ->
//! [`DiagTarget`], `DiagUploader` -> [`DiagUploader`], `markLogger` ->
//! [`MARK_LOGGER`], `FormatException` -> [`FormatException`].

use std::collections::VecDeque;
use std::io::Read;
use std::io::Write;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, Local, TimeDelta};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use parking_lot::Mutex;
use regex::Regex;
use serde::Serialize;
use url::Url;

use crate::constants::{DIAG_DECODED_BYTES, RelayConstants};
use crate::logging::{LogRecord, LogSubscription, Logger, redact_log};

/// A clock function for tests and off-local clocks.
pub type NowFn = Arc<dyn Fn() -> DateTime<Local> + Send + Sync>;

/// Dart `FormatException` (`dart:core`): raised for a body that is not gzip
/// of a batch or unpacks to more than the cap.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("FormatException: {message}")]
pub struct FormatException {
    /// The exception message (`message` in Dart).
    pub message: String,
}

impl FormatException {
    pub fn new(message: impl Into<String>) -> FormatException {
        FormatException {
            message: message.into(),
        }
    }
}

// ------------------------------------------------------------- batch types

/// One log record of a member (`DiagLine` in Dart): `t` in epoch ms (the
/// app's clock while it waits, the server's on the wire), the level name,
/// the logger and the redacted message (an error and stack trace on the
/// lines below).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagLine {
    pub t: i64,
    #[serde(rename = "l")]
    pub level: String,
    #[serde(rename = "n")]
    pub logger: String,
    #[serde(rename = "m")]
    pub message: String,
}

impl DiagLine {
    /// Dart `size`: roughly its bytes in a batch. (Dart measures UTF-16
    /// code units; here characters, which agrees on everything the
    /// uploader logs in practice.)
    pub fn size(&self) -> usize {
        self.message.chars().count() + self.logger.chars().count() + self.level.chars().count() + 32
    }

    /// Dart `toJson`: `{"t": ..., "l": ..., "n": ..., "m": ...}`.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("DiagLine serializes")
    }

    /// Dart `DiagLine.fromJson`: `t` must be a finite number and `m` a
    /// string, else `None` (Dart returns null); a missing level is `INFO`
    /// and a missing logger `app`.
    pub fn from_json(j: &serde_json::Value) -> Option<DiagLine> {
        let t = j.get("t")?;
        let message = j.get("m")?.as_str()?;
        let Some(t) = t.as_f64().filter(|v| v.is_finite()) else {
            return None;
        };
        Some(DiagLine {
            t: t as i64,
            level: j
                .get("l")
                .and_then(|l| l.as_str())
                .unwrap_or("INFO")
                .to_owned(),
            logger: j
                .get("n")
                .and_then(|n| n.as_str())
                .unwrap_or("app")
                .to_owned(),
            message: message.to_owned(),
        })
    }
}

/// A "Mark a problem" from a member (`DiagMark` in Dart): when (epoch ms,
/// server clock) and its optional note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagMark {
    pub t: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl DiagMark {
    /// Dart `toJson`: `{"t": ...}` plus `note` when it is not empty.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("DiagMark serializes")
    }

    /// Dart `DiagMark.fromJson`: `t` must be a finite number, else `None`;
    /// a missing note is empty.
    pub fn from_json(j: &serde_json::Value) -> Option<DiagMark> {
        let Some(t) = j.get("t")?.as_f64().filter(|v| v.is_finite()) else {
            return None;
        };
        Some(DiagMark {
            t: t as i64,
            note: j
                .get("note")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_owned(),
        })
    }
}

fn is_true(v: &bool) -> bool {
    *v
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// The body of `POST /l/<sid>/<token>` (`DiagBatch` in Dart): gzip of its
/// JSON. `version`: the app's version, whether it `share`s its lines
/// (false: none, the server notes it once), the `lines`, how many it
/// `dropped` since the last batch (its buffer was full) and any problem
/// `marks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagBatch {
    #[serde(rename = "v", skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(skip_serializing_if = "is_true")]
    pub share: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<DiagLine>,
    #[serde(skip_serializing_if = "is_zero")]
    pub dropped: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<DiagMark>,
}

impl Default for DiagBatch {
    fn default() -> DiagBatch {
        DiagBatch {
            version: String::new(),
            share: true,
            lines: Vec::new(),
            dropped: 0,
            marks: Vec::new(),
        }
    }
}

impl DiagBatch {
    /// Dart `toJson`: every empty field is omitted.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("DiagBatch serializes")
    }

    /// Dart `DiagBatch.fromJson`.
    pub fn from_json(j: &serde_json::Value) -> DiagBatch {
        DiagBatch {
            version: j.get("v").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
            share: j
                .get("share")
                .map(|s| s != &serde_json::Value::Bool(false))
                .unwrap_or(true),
            lines: j
                .get("lines")
                .and_then(|l| l.as_array())
                .map(|a| a.iter().filter_map(DiagLine::from_json).collect())
                .unwrap_or_default(),
            dropped: j
                .get("dropped")
                .and_then(|d| d.as_f64())
                .filter(|d| d.is_finite() && *d > 0.0)
                .map(|d| d as u64)
                .unwrap_or(0),
            marks: j
                .get("marks")
                .and_then(|m| m.as_array())
                .map(|a| a.iter().filter_map(DiagMark::from_json).collect())
                .unwrap_or_default(),
        }
    }

    /// Dart `encode`: gzip of its JSON.
    pub fn encode(&self) -> Vec<u8> {
        let json = serde_json::to_vec(&self).expect("DiagBatch serializes");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&json)
            .expect("writing to a Vec buffer does not fail");
        encoder
            .finish()
            .expect("finishing a Vec buffer does not fail")
    }

    /// Dart `DiagBatch.decode(body)`: unpacks a body; `Err` when it is not
    /// gzip of a batch or unpacks to more than [`DIAG_DECODED_BYTES`].
    pub fn decode(body: &[u8]) -> Result<DiagBatch, FormatException> {
        DiagBatch::decode_with_max(body, DIAG_DECODED_BYTES)
    }

    /// Dart `DiagBatch.decode(body, maxBytes: ...)`.
    pub fn decode_with_max(body: &[u8], max_bytes: usize) -> Result<DiagBatch, FormatException> {
        let raw = gunzip_capped(body, max_bytes)?;
        let text = String::from_utf8_lossy(&raw);
        let j: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| FormatException::new(format!("invalid JSON: {e}")))?;
        if !j.is_object() {
            return Err(FormatException::new("not a batch"));
        }
        Ok(DiagBatch::from_json(&j))
    }
}

/// Dart `gunzipCapped(body, maxBytes)`: `body` gunzipped, or
/// [`FormatException`] once it passes `max_bytes` (a small body must not
/// unpack to gigabytes).
pub fn gunzip_capped(body: &[u8], max_bytes: usize) -> Result<Vec<u8>, FormatException> {
    let mut decoder = GzDecoder::new(body);
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(FormatException::new("too large"));
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(e) => return Err(FormatException::new(format!("not gzip: {e}"))),
        }
    }
}

/// Dart `DiagTarget`: where the app's lines go: the server's base URL
/// (`http://host:port`), this member's token and the server's clock minus
/// the local one (ms).
#[derive(Debug, Clone, PartialEq)]
pub struct DiagTarget {
    pub base: Url,
    pub token: String,
    pub offset_ms: f64,
}

// ---------------------------------------------------------------- uploader

/// The local log's copy of a problem mark (`markLogger` in Dart).
pub const MARK_LOGGER: &str = "problem";

struct UploaderState {
    lines: VecDeque<DiagLine>,
    size: usize,
    dropped: u64,
    marks: Vec<DiagMark>,
    busy: bool,
    again: bool,
    last: Option<DateTime<Local>>,
    /// The token the server was told "doesn't share" for.
    told_off: Option<String>,
    share: bool,
}

impl Default for UploaderState {
    fn default() -> UploaderState {
        UploaderState {
            lines: VecDeque::new(),
            size: 0,
            dropped: 0,
            marks: Vec::new(),
            busy: false,
            again: false,
            last: None,
            told_off: None,
            share: true,
        }
    }
}

struct UploaderInner {
    target: Box<dyn Fn() -> Option<DiagTarget> + Send + Sync>,
    version: String,
    buffer_bytes: usize,
    batch_bytes: usize,
    interval: TimeDelta,
    now: NowFn,
    state: Mutex<UploaderState>,
    client: Mutex<Option<reqwest::Client>>,
    sub: Mutex<Option<LogSubscription>>,
}

/// The app's side (`DiagUploader` in Dart): keeps its log records (not the
/// hosted server's, which the server logs itself) while in a session, and
/// sends them to the server every [`RelayConstants::DIAG_INTERVAL_SECS`]
/// ([`DiagUploader::tick`]) and on [`DiagUploader::stop`]. The target is
/// `None` while there is nowhere to send (reconnecting, no clock sample
/// yet): lines wait, up to `buffer_bytes`, the oldest dropped and counted.
/// With `share` off nothing is kept or sent but one batch saying so per
/// connection; problem marks ([`DiagUploader::mark_problem`]) go either
/// way.
///
/// Cloneable and thread-safe; the HTTP calls are async (tokio + reqwest).
#[derive(Clone)]
pub struct DiagUploader {
    inner: Arc<UploaderInner>,
}

impl DiagUploader {
    /// Dart `DiagUploader({target, version, bufferBytes, batchBytes,
    /// interval, now})` with the buffer/batch/interval defaults; use the
    /// `with_*` builders for the rest.
    pub fn new(
        target: impl Fn() -> Option<DiagTarget> + Send + Sync + 'static,
        version: impl Into<String>,
    ) -> DiagUploader {
        DiagUploader {
            inner: Arc::new(UploaderInner {
                target: Box::new(target),
                version: version.into(),
                buffer_bytes: RelayConstants::DIAG_BUFFER_BYTES,
                batch_bytes: RelayConstants::DIAG_BATCH_BYTES,
                interval: TimeDelta::try_seconds(RelayConstants::DIAG_INTERVAL_SECS as i64)
                    .unwrap_or(TimeDelta::MAX),
                now: Arc::new(Local::now),
                state: Mutex::new(UploaderState::default()),
                client: Mutex::new(None),
                sub: Mutex::new(None),
            }),
        }
    }

    /// Dart `bufferBytes: ...`.
    pub fn with_buffer_bytes(mut self, buffer_bytes: usize) -> DiagUploader {
        Arc::get_mut(&mut self.inner)
            .expect("builder has a unique DiagUploader")
            .buffer_bytes = buffer_bytes;
        self
    }

    /// Dart `batchBytes: ...`.
    pub fn with_batch_bytes(mut self, batch_bytes: usize) -> DiagUploader {
        Arc::get_mut(&mut self.inner)
            .expect("builder has a unique DiagUploader")
            .batch_bytes = batch_bytes;
        self
    }

    /// Dart `interval: ...`.
    pub fn with_interval(mut self, interval: Duration) -> DiagUploader {
        Arc::get_mut(&mut self.inner)
            .expect("builder has a unique DiagUploader")
            .interval = TimeDelta::from_std(interval).unwrap_or(TimeDelta::MAX);
        self
    }

    /// Dart `now: () => ...` for tests.
    pub fn with_now(mut self, now: NowFn) -> DiagUploader {
        Arc::get_mut(&mut self.inner)
            .expect("builder has a unique DiagUploader")
            .now = now;
        self
    }

    /// Dart `version` (the app and its version, e.g. `Starsync 1.4.0 on
    /// linux`).
    pub fn version(&self) -> &str {
        &self.inner.version
    }

    /// Dart `bufferBytes`.
    pub fn buffer_bytes(&self) -> usize {
        self.inner.buffer_bytes
    }

    /// Dart `batchBytes`.
    pub fn batch_bytes(&self) -> usize {
        self.inner.batch_bytes
    }

    /// Dart `interval`.
    pub fn interval(&self) -> Duration {
        self.inner
            .interval
            .to_std()
            .unwrap_or(Duration::from_secs(RelayConstants::DIAG_INTERVAL_SECS))
    }

    /// Dart `sends(logger)`: loggers never sent: the hosted server's
    /// records (`server.*`, the server logs them itself) and the local copy
    /// of a mark ([`MARK_LOGGER`]).
    pub fn sends(logger: &str) -> bool {
        logger != "server" && !logger.starts_with("server.") && logger != MARK_LOGGER
    }

    /// Dart `running`.
    pub fn running(&self) -> bool {
        self.inner.sub.lock().is_some()
    }

    /// Dart `pending`: lines waiting to go.
    pub fn pending(&self) -> usize {
        self.inner.state.lock().lines.len()
    }

    /// Dart `share`: share the log lines (Settings); off drops what waits.
    pub fn share(&self) -> bool {
        self.inner.state.lock().share
    }

    /// Dart `share = on`.
    pub fn set_share(&self, on: bool) {
        let mut st = self.inner.state.lock();
        if on == st.share {
            return;
        }
        st.share = on;
        if !on {
            st.lines.clear();
            st.size = 0;
            st.dropped = 0;
        }
        st.told_off = None;
    }

    /// Dart `start()`: starts keeping the log's records (a session starts).
    pub fn start(&self) {
        {
            let mut sub = self.inner.sub.lock();
            if sub.is_none() {
                let this = self.clone();
                *sub = Some(Logger::on_record(Arc::new(move |r: &LogRecord| {
                    this.on_record(r);
                })));
            }
        }
        self.inner.state.lock().last = Some((self.inner.now)());
    }

    /// Dart `_onRecord(r)`.
    fn on_record(&self, r: &LogRecord) {
        if !self.share() || !Self::sends(&r.logger) {
            return;
        }
        let mut b = r.message.clone();
        if let Some(error) = &r.error {
            b.push_str(&format!("\n  error: {error}"));
        }
        let s = r.stack.as_deref().unwrap_or("").trim_end();
        if !s.is_empty() {
            b.push('\n');
            b.push_str(s);
        }
        self.add(DiagLine {
            t: r.time.timestamp_millis(),
            level: r.level.name().to_owned(),
            logger: r.logger.clone(),
            message: redact_log(&b),
        });
    }

    /// Dart `add(line)`: keeps `line` (local clock) for the next batch.
    pub fn add(&self, line: DiagLine) {
        let mut st = self.inner.state.lock();
        st.size += line.size();
        st.lines.push_back(line);
        Self::trim(&mut st, self.inner.buffer_bytes);
    }

    /// Dart `_trim()`.
    fn trim(st: &mut UploaderState, buffer_bytes: usize) {
        while st.size > buffer_bytes {
            let Some(front) = st.lines.pop_front() else {
                break;
            };
            st.size -= front.size();
            st.dropped += 1;
        }
    }

    /// Dart `_clear()`.
    fn clear_state(st: &mut UploaderState) {
        st.lines.clear();
        st.size = 0;
        st.dropped = 0;
    }

    /// Dart `_takeMarks(offset)`: drains the marks to the server clock.
    fn take_marks(st: &mut UploaderState, offset: i64) -> Vec<DiagMark> {
        st.marks
            .drain(..)
            .map(|x| DiagMark {
                t: x.t + offset,
                note: x.note,
            })
            .collect()
    }

    /// Dart `markProblem(note)`: "Mark a problem": a marker line in the
    /// server's session log with `note` (cut to
    /// [`RelayConstants::MAX_PROBLEM_NOTE_LENGTH`], one line), sent now
    /// with the lines waiting. Also written to the local log. True once
    /// the server has it; false when it waits (not connected).
    pub async fn mark_problem(&self, note: &str) -> bool {
        static CONTROL: OnceLock<Regex> = OnceLock::new();
        let re = CONTROL.get_or_init(|| Regex::new("[\x00-\x1f\x7f]+").unwrap());
        let mut clean = re.replace_all(note, " ").into_owned();
        clean = clean.trim().to_owned();
        if clean.chars().count() > RelayConstants::MAX_PROBLEM_NOTE_LENGTH {
            clean = clean
                .chars()
                .take(RelayConstants::MAX_PROBLEM_NOTE_LENGTH)
                .collect();
        }
        let suffix = if clean.is_empty() {
            String::new()
        } else {
            format!(": {clean}")
        };
        Logger::new(MARK_LOGGER).warning(&format!("=== PROBLEM marked{suffix} ==="));
        self.inner.state.lock().marks.push(DiagMark {
            t: (self.inner.now)().timestamp_millis(),
            note: redact_log(&clean),
        });
        self.flush().await
    }

    /// Dart `tick()`: once a second (the app's ticker): sends when
    /// `interval` has passed. Spawns the flush on the current tokio
    /// runtime.
    pub fn tick(&self) {
        let last = self.inner.state.lock().last;
        if let Some(last) = last {
            if (self.inner.now)() - last < self.inner.interval {
                return;
            }
        }
        let this = self.clone();
        tokio::spawn(async move {
            let _ = this.flush().await;
        });
    }

    /// Dart `flush()`: sends what waits: true when the server took all of
    /// it (or there was nothing to send).
    pub async fn flush(&self) -> bool {
        loop {
            if self.inner.state.lock().busy {
                // Once the one under way is done (a mark goes now, not next
                // tick).
                self.inner.state.lock().again = true;
                return false;
            }
            let Some(tg) = (self.inner.target)() else {
                return false;
            };
            {
                let mut st = self.inner.state.lock();
                st.busy = true;
                st.last = Some((self.inner.now)());
            }
            let offset = tg.offset_ms.round() as i64;
            let ok = self.flush_locked(&tg, offset).await;
            let again = {
                let mut st = self.inner.state.lock();
                st.busy = false;
                std::mem::take(&mut st.again)
            };
            if again && self.running() {
                // Another flush was requested while this one ran; do that
                // pass now instead of spawning a task that would await this
                // same future.
                continue;
            }
            return ok;
        }
    }

    /// The body of Dart's `flush()` `try` block, with the locks never held
    /// across a `post`.
    async fn flush_locked(&self, tg: &DiagTarget, offset: i64) -> bool {
        let share = self.inner.state.lock().share;
        if !share {
            let told = {
                let st = self.inner.state.lock();
                st.told_off.as_deref() == Some(tg.token.as_str()) && st.marks.is_empty()
            };
            if told {
                return true;
            }
            let marks = {
                let mut st = self.inner.state.lock();
                Self::take_marks(&mut st, offset)
            };
            let batch = DiagBatch {
                version: self.inner.version.clone(),
                share: false,
                lines: Vec::new(),
                dropped: 0,
                marks: marks.clone(),
            };
            let ok = self.post(tg, &batch).await;
            let mut st = self.inner.state.lock();
            if ok {
                st.told_off = Some(tg.token.clone());
            } else {
                for m in marks.into_iter().rev() {
                    st.marks.insert(
                        0,
                        DiagMark {
                            t: m.t - offset,
                            note: m.note,
                        },
                    );
                }
            }
            return ok;
        }
        // A few batches at most per flush; the rest goes next time.
        for _ in 0..8 {
            let work = {
                let st = self.inner.state.lock();
                !st.lines.is_empty() || !st.marks.is_empty() || st.dropped > 0
            };
            if !work {
                break;
            }
            let (taken, dropped, marks) = {
                let mut st = self.inner.state.lock();
                let mut taken: Vec<DiagLine> = Vec::new();
                let mut bytes = 0usize;
                while let Some(front) = st.lines.front() {
                    if !(taken.is_empty() || bytes + front.size() <= self.inner.batch_bytes) {
                        break;
                    }
                    let l = st.lines.pop_front().expect("front existed");
                    st.size -= l.size();
                    bytes += l.size();
                    taken.push(l);
                }
                let dropped = std::mem::take(&mut st.dropped);
                let marks = Self::take_marks(&mut st, offset);
                (taken, dropped, marks)
            };
            let batch = DiagBatch {
                version: self.inner.version.clone(),
                share: true,
                lines: taken
                    .iter()
                    .map(|l| DiagLine {
                        t: l.t + offset,
                        level: l.level.clone(),
                        logger: l.logger.clone(),
                        message: l.message.clone(),
                    })
                    .collect(),
                dropped,
                marks,
            };
            if !self.post(tg, &batch).await {
                // Back in front, in order; the cap applies again.
                let mut st = self.inner.state.lock();
                for l in taken.into_iter().rev() {
                    st.size += l.size();
                    st.lines.push_front(l);
                }
                st.dropped += batch.dropped;
                for m in batch.marks.into_iter().rev() {
                    st.marks.insert(
                        0,
                        DiagMark {
                            t: m.t - offset,
                            note: m.note,
                        },
                    );
                }
                Self::trim(&mut st, self.inner.buffer_bytes);
                return false;
            }
        }
        self.inner.state.lock().lines.is_empty()
    }

    /// Dart `_httpUri(base, path, [query])`.
    fn http_uri(base: &Url, path: &str, query: Option<&str>) -> Url {
        let mut u = base.clone();
        let https = matches!(u.scheme(), "wss" | "https");
        let _ = if https {
            u.set_scheme("https")
        } else {
            u.set_scheme("http")
        };
        u.set_path(path);
        u.set_query(query);
        u.set_fragment(None);
        u
    }

    /// Dart `baseOf(wsUri)`: the server's `http://host:port` for a `/sync`
    /// socket URL.
    pub fn base_of(ws_uri: &Url) -> Url {
        DiagUploader::http_uri(ws_uri, "/", None)
    }

    fn client(&self) -> Option<reqwest::Client> {
        let mut c = self.inner.client.lock();
        if c.is_none() {
            // Dart: connectionTimeout 5 s.
            *c = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .build()
                .ok();
        }
        c.clone()
    }

    /// Dart `_post(tg, batch)`: `POST /l/default/<token>` of the gzip; true
    /// on 200, 204 (also a server without a session log) or 413 (this
    /// batch can never go; drop it), else false.
    async fn post(&self, tg: &DiagTarget, batch: &DiagBatch) -> bool {
        let Some(client) = self.client() else {
            return false;
        };
        let path = format!("/l/default/{}", tg.token);
        let url = DiagUploader::http_uri(&tg.base, &path, None);
        let body = batch.encode();
        let result = client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/gzip")
            .timeout(Duration::from_secs(10))
            .body(body)
            .send()
            .await;
        match result {
            Ok(res) => matches!(res.status().as_u16(), 200 | 204 | 413),
            Err(_) => false,
        }
    }

    /// Dart `fetchSessionLog({hours})`: the server's session log of the
    /// last 6 hours (every member and the server, merged), or `None` when
    /// it cannot be had (not connected, a server without one, an older
    /// server).
    pub async fn fetch_session_log(&self) -> Option<String> {
        self.fetch_session_log_hours(6).await
    }

    /// Dart `fetchSessionLog(hours: ...)`.
    pub async fn fetch_session_log_hours(&self, hours: u32) -> Option<String> {
        let tg = (self.inner.target)()?;
        let client = self.client()?;
        let path = format!("/l/default/{}", tg.token);
        let url = DiagUploader::http_uri(&tg.base, &path, Some(&format!("hours={hours}")));
        let res = client
            .get(url)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .ok()?;
        let status = res.status().as_u16();
        let bytes = res.bytes().await.ok()?;
        if status != 200 {
            return None;
        }
        let raw = gunzip_capped(&bytes, 64 << 20).ok()?;
        Some(String::from_utf8_lossy(&raw).into_owned())
    }

    /// Dart `stop()`: the session ends: what waits goes now (best effort,
    /// 1.5 s), then nothing is kept until the next [`DiagUploader::start`].
    pub async fn stop(&self) {
        self.stop_with_timeout(Duration::from_millis(1500)).await;
    }

    /// Dart `stop(timeout: ...)`.
    pub async fn stop_with_timeout(&self, timeout: Duration) {
        let sub = self.inner.sub.lock().take();
        if let Some(s) = sub {
            s.cancel();
        }
        let pending = {
            let st = self.inner.state.lock();
            !st.lines.is_empty() || !st.marks.is_empty() || st.dropped > 0
        };
        if pending && (self.inner.target)().is_some() {
            let this = self.clone();
            let _ = tokio::time::timeout(timeout, async move {
                let _ = this.flush().await;
            })
            .await;
        }
        {
            let mut st = self.inner.state.lock();
            Self::clear_state(&mut st);
            st.marks.clear();
            st.told_off = None;
            st.last = None;
        }
        *self.inner.client.lock() = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::{Level, test_support};
    use chrono::TimeZone;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut e = GzEncoder::new(Vec::new(), Compression::default());
        e.write_all(data).expect("gzip write");
        e.finish().expect("gzip finish")
    }

    // ---------------------------------------------------- batch encode/decode

    #[test]
    fn a_batch_survives_gzip_both_ways() {
        let b = DiagBatch {
            version: "WT 1.0".to_owned(),
            lines: vec![DiagLine {
                t: 5,
                level: "WARNING".to_owned(),
                logger: "mpv".to_owned(),
                message: "x\n  error: y".to_owned(),
            }],
            dropped: 2,
            marks: vec![DiagMark {
                t: 7,
                note: "lag".to_owned(),
            }],
            share: true,
        };
        let back = DiagBatch::decode(&b.encode()).unwrap();
        assert_eq!(back, b);
        assert_eq!(back.to_json(), b.to_json());
        let off = DiagBatch {
            share: false,
            ..DiagBatch::default()
        };
        assert!(!DiagBatch::decode(&off.encode()).unwrap().share);
        // The default batch round-trips to the empty JSON object.
        assert_eq!(
            DiagBatch::decode(&DiagBatch::default().encode()).unwrap(),
            DiagBatch::default()
        );
    }

    #[test]
    fn a_bomb_or_junk_is_refused() {
        // gzip of 4 MiB of spaces must not unpack past the cap.
        let bomb = gzip(&vec![32u8; 2 << 20]);
        let err = DiagBatch::decode_with_max(&bomb, 1 << 20).unwrap_err();
        assert_eq!(err.message, "too large");
        assert_eq!(err.to_string(), "FormatException: too large");
        // Plain text is not gzip (Dart: utf8.encode('plain')).
        let err = DiagBatch::decode("plain".as_bytes()).unwrap_err();
        assert!(
            err.message.starts_with("not gzip: "),
            "got: {}",
            err.message
        );
        // gzip of non-JSON text is refused.
        let err = DiagBatch::decode(&gzip(b"not json")).unwrap_err();
        assert!(err.message.contains("invalid JSON"), "got: {}", err.message);
        // gzip of a JSON non-object is not a batch.
        let err = DiagBatch::decode(&gzip(b"[1,2]")).unwrap_err();
        assert_eq!(err.message, "not a batch");
        // The cap is the diagnostics decoded-bytes constant by default.
        let bomb = gzip(&vec![32u8; DIAG_DECODED_BYTES + 1]);
        assert!(DiagBatch::decode(&bomb).is_err());
    }

    #[test]
    fn line_and_mark_json_defaults_and_rejections() {
        let line = DiagLine::from_json(&serde_json::json!({"t": 5, "m": "hi"})).unwrap();
        assert_eq!(line.level, "INFO");
        assert_eq!(line.logger, "app");
        assert_eq!(line.t, 5);
        let line = DiagLine::from_json(
            &serde_json::json!({"t": 5.9, "l": "WARNING", "n": "mpv", "m": "x"}),
        )
        .unwrap();
        assert_eq!(line.t, 5);
        assert_eq!(line.level, "WARNING");
        assert!(
            DiagLine::from_json(&serde_json::json!({"m": "x"})).is_none(),
            "t missing"
        );
        assert!(
            DiagLine::from_json(&serde_json::json!({"t": 5})).is_none(),
            "m missing"
        );
        assert!(
            DiagLine::from_json(&serde_json::json!({"t": "5", "m": "x"})).is_none(),
            "t not a number"
        );
        assert!(
            DiagLine::from_json(&serde_json::json!({"t": 5, "m": 7})).is_none(),
            "m not a string"
        );

        let mark = DiagMark::from_json(&serde_json::json!({"t": 1})).unwrap();
        assert_eq!(mark.note, "");
        assert_eq!(
            DiagMark::from_json(&serde_json::json!({"t": 1, "note": "n"}))
                .unwrap()
                .note,
            "n"
        );
        assert!(DiagMark::from_json(&serde_json::json!({"note": "n"})).is_none());
        assert!(DiagMark::from_json(&serde_json::json!({"t": null})).is_none());
    }

    #[test]
    fn batch_json_defaults_and_omissions() {
        let batch = DiagBatch::from_json(&serde_json::json!({}));
        assert_eq!(batch.version, "");
        assert!(batch.share);
        assert!(batch.lines.is_empty());
        assert_eq!(batch.dropped, 0);
        assert!(batch.marks.is_empty());
        // Only the literal false is false.
        assert!(DiagBatch::from_json(&serde_json::json!({"share": "no"})).share);
        assert!(!DiagBatch::from_json(&serde_json::json!({"share": false})).share);
        // Only a positive finite number counts as dropped.
        assert_eq!(
            DiagBatch::from_json(&serde_json::json!({"dropped": -1})).dropped,
            0
        );
        assert_eq!(
            DiagBatch::from_json(&serde_json::json!({"dropped": 0})).dropped,
            0
        );
        assert_eq!(
            DiagBatch::from_json(&serde_json::json!({"dropped": 3.7})).dropped,
            3
        );
        // Broken lines/marks entries are skipped, as Dart's whereType.
        let batch = DiagBatch::from_json(&serde_json::json!({
            "v": "WT 1.0",
            "lines": [{"t": 1, "m": "ok"}, {"m": "no t"}, "junk"],
            "marks": [{"t": 2, "note": "ok"}, {"t": "x"}],
        }));
        assert_eq!(batch.lines.len(), 1);
        assert_eq!(batch.lines[0].message, "ok");
        assert_eq!(batch.marks.len(), 1);
        assert_eq!(batch.marks[0].note, "ok");

        // toJson omits empty fields, keeps the wire keys.
        assert_eq!(
            serde_json::to_value(&DiagBatch::default()).unwrap(),
            serde_json::json!({})
        );
        let b = DiagBatch {
            version: "WT 1.0".to_owned(),
            share: false,
            lines: vec![DiagLine {
                t: 1,
                level: "INFO".to_owned(),
                logger: "a".to_owned(),
                message: "m".to_owned(),
            }],
            dropped: 2,
            marks: vec![DiagMark {
                t: 3,
                note: "n".to_owned(),
            }],
        };
        assert_eq!(
            serde_json::to_value(&b).unwrap(),
            serde_json::json!({
                "v": "WT 1.0",
                "share": false,
                "lines": [{"t": 1, "l": "INFO", "n": "a", "m": "m"}],
                "dropped": 2,
                "marks": [{"t": 3, "note": "n"}],
            })
        );
        // A share:false batch with no note keeps the mark's note out.
        let mark = DiagMark {
            t: 3,
            note: String::new(),
        };
        assert_eq!(
            serde_json::to_value(&mark).unwrap(),
            serde_json::json!({"t": 3})
        );
    }

    #[test]
    fn line_size_is_roughly_its_bytes() {
        let l = DiagLine {
            t: 0,
            level: "INFO".to_owned(),
            logger: "relay".to_owned(),
            message: "hello".to_owned(),
        };
        assert_eq!(l.size(), "hello".len() + "relay".len() + "INFO".len() + 32);
    }

    #[test]
    fn gunzip_capped_caps_and_decodes() {
        let data = b"hello session log".to_vec();
        assert_eq!(gunzip_capped(&gzip(&data), 1024).unwrap(), data);
        assert!(gunzip_capped(&gzip(&data), 4).is_err());
        assert!(gunzip_capped(b"not gzip", 1024).is_err());
        assert!(gunzip_capped(&[], 1024).is_err());
    }

    // ------------------------------------------------------------- filtering

    #[test]
    fn sends_filters_server_and_mark_loggers() {
        assert!(!DiagUploader::sends("server"));
        assert!(!DiagUploader::sends("server.relay"));
        assert!(!DiagUploader::sends("server.mpv"));
        assert!(!DiagUploader::sends("problem"));
        assert!(DiagUploader::sends("relay"));
        assert!(DiagUploader::sends("app"));
        assert!(DiagUploader::sends("serverless"));
        assert_eq!(MARK_LOGGER, "problem");
    }

    // ------------------------------------------------------------ the server

    struct CapturedRequest {
        path: String,
        body: Vec<u8>,
    }

    type TestResponder = Box<dyn Fn(&str, &[u8], bool) -> (u16, Vec<u8>) + Send + Sync>;

    struct TestServer {
        addr: std::net::SocketAddr,
        requests: Arc<Mutex<Vec<CapturedRequest>>>,
        responder: Arc<Mutex<TestResponder>>,
    }

    fn spawn_test_server(
        default: impl Fn(&str, &[u8], bool) -> (u16, Vec<u8>) + Send + Sync + 'static,
    ) -> TestServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let responder: Arc<Mutex<TestResponder>> = Arc::new(Mutex::new(Box::new(default)));
        let (requests2, responder2) = (requests.clone(), responder.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (requests, responder) = (requests2.clone(), responder2.clone());
                std::thread::spawn(move || {
                    handle_connection(stream, requests, responder);
                });
            }
        });
        TestServer {
            addr,
            requests,
            responder,
        }
    }

    fn find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    fn handle_connection(
        mut stream: std::net::TcpStream,
        requests: Arc<Mutex<Vec<CapturedRequest>>>,
        responder: Arc<Mutex<TestResponder>>,
    ) {
        use std::io::Read as _;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            match stream.read(&mut tmp) {
                Ok(0) => return,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = find_header_end(&buf) {
                        break pos + 4;
                    }
                    if buf.len() > 1 << 20 {
                        return;
                    }
                }
                Err(_) => return,
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        let mut content_length = 0usize;
        for l in lines {
            let Some((name, value)) = l.split_once(':') else {
                continue;
            };
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_length {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        requests.lock().push(CapturedRequest {
            path: path.to_owned(),
            body: body.clone(),
        });
        let guard = responder.lock();
        let respond = &**guard;
        let (status, resp_body) = respond(path, &body, method == "GET");
        let reason = match status {
            200 => "OK",
            204 => "No Content",
            413 => "Payload Too Large",
            503 => "Service Unavailable",
            _ => "Error",
        };
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            resp_body.len()
        );
        let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
        let _ = std::io::Write::write_all(&mut stream, &resp_body);
        let _ = std::io::Write::flush(&mut stream);
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }

    fn target_for(
        addr: std::net::SocketAddr,
        connected: bool,
    ) -> impl Fn() -> Option<DiagTarget> + Send + Sync {
        move || {
            if connected {
                Some(DiagTarget {
                    base: Url::parse(&format!("http://{addr}")).unwrap(),
                    token: "t".to_owned(),
                    offset_ms: 1000.0,
                })
            } else {
                None
            }
        }
    }

    fn record(level: Level, logger: &str, message: &str) -> LogRecord {
        LogRecord {
            time: Local::now(),
            level,
            logger: logger.to_owned(),
            message: message.to_owned(),
            error: None,
            stack: None,
        }
    }

    // ------------------------------------------------------- the uploader

    #[tokio::test]
    async fn uploader_keeps_redacted_lines_and_sends_on_the_server_clock() {
        let server = spawn_test_server(|_, _, _| (204, Vec::new()));
        let u = DiagUploader::new(target_for(server.addr, true), "WT 1.0");
        u.on_record(&record(Level::Info, "relay", "hello api_key=abc"));
        u.on_record(&record(
            Level::Info,
            "server.relay",
            "the server logs this itself",
        ));
        assert_eq!(u.pending(), 1);
        // While the server refuses, the line waits.
        *server.responder.lock() = Box::new(|_, _, _| (503, Vec::new()));
        assert!(!u.flush().await);
        assert_eq!(u.pending(), 1);
        // Back up: the batch carries the redacted line on the server clock.
        *server.responder.lock() = Box::new(|_, _, _| (204, Vec::new()));
        assert!(u.flush().await);
        assert_eq!(u.pending(), 0);
        let reqs = server.requests.lock();
        // Two posts: the refused one (503) and the accepted one.
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].path, "/l/default/t");
        let batch = DiagBatch::decode(&reqs[1].body).unwrap();
        assert_eq!(batch.version, "WT 1.0");
        assert!(batch.share);
        assert_eq!(batch.lines.len(), 1);
        assert_eq!(batch.lines[0].message, "hello api_key=***");
        assert_eq!(batch.lines[0].logger, "relay");
        assert_eq!(batch.lines[0].level, "INFO");
        assert!(batch.lines[0].t >= 1000, "offset to the server clock");
        assert_eq!(batch.dropped, 0);
        assert!(batch.marks.is_empty());
    }

    #[tokio::test]
    async fn a_full_buffer_drops_the_oldest_and_says_how_many() {
        let server = spawn_test_server(|_, _, _| (204, Vec::new()));
        let u = DiagUploader::new(target_for(server.addr, true), "WT 1.0").with_buffer_bytes(400);
        for i in 0..10 {
            u.add(DiagLine {
                t: i,
                level: "INFO".to_owned(),
                logger: "a".to_owned(),
                message: format!("line {i} {}", "x".repeat(40)),
            });
        }
        assert!(u.flush().await);
        let reqs = server.requests.lock();
        assert_eq!(reqs.len(), 1);
        let batch = DiagBatch::decode(&reqs[0].body).unwrap();
        assert!(batch.dropped > 0);
        assert!(
            batch.lines.last().unwrap().message.starts_with("line 9"),
            "the newest survive: {:?}",
            batch.lines.last().unwrap().message
        );
        assert!(
            batch.lines.first().unwrap().t >= 1000,
            "offset to the server clock"
        );
    }

    #[tokio::test]
    async fn opted_out_no_lines_one_does_not_share_per_connection_marks_still_go() {
        let _serial = test_support::test_lock().lock();
        let server = spawn_test_server(|_, _, _| (204, Vec::new()));
        let u = DiagUploader::new(target_for(server.addr, true), "WT 1.0");
        u.set_share(false);
        u.start();
        assert!(u.running());
        Logger::new("relay").info("private");
        assert!(u.flush().await);
        assert!(u.flush().await);
        {
            let reqs = server.requests.lock();
            assert_eq!(reqs.len(), 1, "one batch per connection");
            let batch = DiagBatch::decode(&reqs[0].body).unwrap();
            assert!(!batch.share);
            assert!(batch.lines.is_empty());
        }
        assert!(u.mark_problem("it\nfroze").await);
        {
            let reqs = server.requests.lock();
            let batch = DiagBatch::decode(&reqs.last().unwrap().body).unwrap();
            assert!(!batch.share);
            assert_eq!(batch.marks.len(), 1);
            assert_eq!(batch.marks[0].note, "it froze");
        }
        u.stop().await;
        assert!(!u.running());
    }

    #[tokio::test]
    async fn mark_problem_cleans_cuts_and_redacts_the_note() {
        let _serial = test_support::test_lock().lock();
        let server = spawn_test_server(|_, _, _| (204, Vec::new()));
        let u = DiagUploader::new(target_for(server.addr, true), "WT 1.0");
        let long = "x".repeat(300);
        assert!(
            u.mark_problem(&format!("bad\r\nnote\u{7f} pw=hunter2 {long}"))
                .await
        );
        let reqs = server.requests.lock();
        assert_eq!(reqs.len(), 1);
        let batch = DiagBatch::decode(&reqs[0].body).unwrap();
        assert_eq!(batch.marks.len(), 1);
        let note = &batch.marks[0].note;
        assert_eq!(note.chars().count(), 196);
        assert!(note.starts_with("bad note  pw=*** "));
        assert!(!note.contains('\r') && !note.contains('\n') && !note.contains('\u{7f}'));
        // Empty note: the local line has no colon part.
        drop(reqs);
        assert!(u.mark_problem("   ").await);
        let batch = DiagBatch::decode(&server.requests.lock().last().unwrap().body).unwrap();
        assert_eq!(batch.marks.last().unwrap().note, "");
    }

    #[tokio::test]
    async fn a_failed_post_requeues_lines_in_order_and_keeps_the_drop_count() {
        let server = spawn_test_server(|_, _, _| (204, Vec::new()));
        let u =
            DiagUploader::new(target_for(server.addr, true), "WT 1.0").with_buffer_bytes(1 << 20);
        u.add(DiagLine {
            t: 1,
            level: "INFO".to_owned(),
            logger: "a".to_owned(),
            message: "first".to_owned(),
        });
        u.add(DiagLine {
            t: 2,
            level: "INFO".to_owned(),
            logger: "a".to_owned(),
            message: "second".to_owned(),
        });
        *server.responder.lock() = Box::new(|_, _, _| (503, Vec::new()));
        assert!(!u.flush().await);
        assert_eq!(u.pending(), 2);
        *server.responder.lock() = Box::new(|_, _, _| (204, Vec::new()));
        assert!(u.flush().await);
        let reqs = server.requests.lock();
        let batch = DiagBatch::decode(&reqs.last().unwrap().body).unwrap();
        assert_eq!(batch.lines.len(), 2);
        assert_eq!(batch.lines[0].message, "first");
        assert_eq!(batch.lines[1].message, "second");
        assert_eq!(batch.lines[0].t, 1001);
        assert_eq!(batch.lines[1].t, 1002);
    }

    #[tokio::test]
    async fn four_thirteen_counts_as_delivered() {
        let server = spawn_test_server(|_, _, _| (413, Vec::new()));
        let u = DiagUploader::new(target_for(server.addr, true), "WT 1.0");
        u.add(DiagLine {
            t: 1,
            level: "INFO".to_owned(),
            logger: "a".to_owned(),
            message: "doomed".to_owned(),
        });
        assert!(u.flush().await);
        assert_eq!(u.pending(), 0);
    }

    #[tokio::test]
    async fn no_target_flushes_and_marks_wait() {
        let _serial = test_support::test_lock().lock();
        let u = DiagUploader::new(
            target_for(std::net::SocketAddr::from(([127, 0, 0, 1], 1)), false),
            "WT 1.0",
        );
        u.add(DiagLine {
            t: 1,
            level: "INFO".to_owned(),
            logger: "a".to_owned(),
            message: "held".to_owned(),
        });
        assert!(!u.flush().await);
        assert_eq!(u.pending(), 1);
        // Not connected: the mark is not had by the server.
        assert!(!u.mark_problem("offline").await);
        assert_eq!(u.pending(), 1);
    }

    #[tokio::test]
    async fn flush_with_nothing_to_send_is_true() {
        let server = spawn_test_server(|_, _, _| (204, Vec::new()));
        let u = DiagUploader::new(target_for(server.addr, true), "WT 1.0");
        assert!(u.flush().await);
        assert!(server.requests.lock().is_empty());
    }

    #[tokio::test]
    async fn opted_out_marks_wait_for_a_reused_connection_token() {
        // With share off, a second flush on the same token sends nothing
        // more; a new token says it again.
        let server = spawn_test_server(|_, _, _| (204, Vec::new()));
        let addr = server.addr;
        let token = Arc::new(Mutex::new("t".to_owned()));
        let token_for_new = Arc::clone(&token);
        let u = DiagUploader::new(
            move || {
                Some(DiagTarget {
                    base: Url::parse(&format!("http://{addr}")).unwrap(),
                    token: token_for_new.lock().clone(),
                    offset_ms: 0.0,
                })
            },
            "WT 1.0",
        );
        u.set_share(false);
        assert!(u.flush().await);
        assert!(u.flush().await);
        assert_eq!(server.requests.lock().len(), 1);
        *token.lock() = "t2".to_owned();
        assert!(u.flush().await);
        assert_eq!(server.requests.lock().len(), 2);
    }

    #[tokio::test]
    async fn fetch_session_log_decodes_the_gzip_text() {
        let payload = gzip(b"session log text\nmore\n");
        let server = spawn_test_server(move |path, _, is_get| {
            if is_get && path.starts_with("/l/default/t") {
                (200, payload.clone())
            } else {
                (404, Vec::new())
            }
        });
        let u = DiagUploader::new(target_for(server.addr, true), "WT 1.0");
        assert_eq!(
            u.fetch_session_log().await.unwrap(),
            "session log text\nmore\n"
        );
        {
            let reqs = server.requests.lock();
            assert_eq!(reqs[0].path, "/l/default/t?hours=6");
        }
        assert_eq!(
            u.fetch_session_log_hours(24).await.unwrap(),
            "session log text\nmore\n"
        );
        assert_eq!(server.requests.lock()[1].path, "/l/default/t?hours=24");
        // A server without one: 404 -> None.
        let server404 = spawn_test_server(|_, _, _| (404, Vec::new()));
        let u = DiagUploader::new(target_for(server404.addr, true), "WT 1.0");
        assert!(u.fetch_session_log().await.is_none());
        // Not connected -> None.
        let u = DiagUploader::new(target_for(server404.addr, false), "WT 1.0");
        assert!(u.fetch_session_log().await.is_none());
    }

    #[tokio::test]
    async fn stop_flushes_what_waits_then_keeps_nothing() {
        let _serial = test_support::test_lock().lock();
        let server = spawn_test_server(|_, _, _| (204, Vec::new()));
        let u = DiagUploader::new(target_for(server.addr, true), "WT 1.0");
        u.start();
        u.add(DiagLine {
            t: 1,
            level: "INFO".to_owned(),
            logger: "a".to_owned(),
            message: "bye".to_owned(),
        });
        u.stop().await;
        assert_eq!(u.pending(), 0);
        assert!(!u.running());
        assert!(server.requests.lock().len() >= 1);
        // After stop, nothing is kept: the next flush has nothing to send.
        assert!(u.flush().await);
        assert_eq!(server.requests.lock().len(), 1);
    }

    #[test]
    fn base_of_turns_a_socket_url_into_an_http_base() {
        let ws = Url::parse("ws://203.0.113.7:8080/sync").unwrap();
        assert_eq!(
            DiagUploader::base_of(&ws),
            Url::parse("http://203.0.113.7:8080/").unwrap()
        );
        let wss = Url::parse("wss://example.com/sync").unwrap();
        assert_eq!(
            DiagUploader::base_of(&wss),
            Url::parse("https://example.com/").unwrap()
        );
        let https = Url::parse("https://example.com:8443/sync").unwrap();
        assert_eq!(
            DiagUploader::base_of(&https),
            Url::parse("https://example.com:8443/").unwrap()
        );
        let with_query = Url::parse("ws://h:1/sync?x=1#frag").unwrap();
        assert_eq!(
            DiagUploader::base_of(&with_query),
            Url::parse("http://h:1/").unwrap()
        );
    }

    #[test]
    fn uploader_config_defaults_match_dart() {
        let u = DiagUploader::new(|| None, "WT 1.0");
        assert_eq!(u.version(), "WT 1.0");
        assert_eq!(u.buffer_bytes(), RelayConstants::DIAG_BUFFER_BYTES);
        assert_eq!(u.batch_bytes(), RelayConstants::DIAG_BATCH_BYTES);
        assert_eq!(
            u.interval().as_secs(),
            u64::from(RelayConstants::DIAG_INTERVAL_SECS)
        );
        assert!(u.share());
        assert!(!u.running());
        assert_eq!(u.pending(), 0);
    }

    #[test]
    fn set_share_toggles_and_drops_what_waits() {
        let u = DiagUploader::new(|| None, "WT 1.0");
        u.add(DiagLine {
            t: 1,
            level: "INFO".to_owned(),
            logger: "a".to_owned(),
            message: "held".to_owned(),
        });
        u.set_share(false);
        assert!(!u.share());
        assert_eq!(u.pending(), 0, "off drops what waits");
        // Same value again: a no-op that does not reset the told-off token.
        u.set_share(false);
        u.set_share(true);
        assert!(u.share());
    }

    #[tokio::test]
    async fn records_become_redacted_lines_with_error_and_stack() {
        let _serial = test_support::test_lock().lock();
        let server = spawn_test_server(|_, _, _| (204, Vec::new()));
        let u = DiagUploader::new(target_for(server.addr, true), "WT 1.0");
        let t = Local
            .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
            .single()
            .unwrap();
        u.on_record(&LogRecord {
            time: t,
            level: Level::Warning,
            logger: "relay".to_owned(),
            message: "read failed".to_owned(),
            error: Some("HttpException: 403 https://cdn/x?sig=abc".to_owned()),
            stack: Some("#0 main\n".to_owned()),
        });
        assert_eq!(u.pending(), 1);
        // A server logger keeps nothing.
        u.on_record(&record(Level::Info, "server.relay", "nope"));
        assert_eq!(u.pending(), 1);
        // Turning sharing off drops what waits; records while off are ignored.
        u.set_share(false);
        assert_eq!(u.pending(), 0);
        u.on_record(&record(Level::Info, "relay", "nope either"));
        assert_eq!(u.pending(), 0);
        u.set_share(true);
        u.on_record(&LogRecord {
            time: t,
            level: Level::Warning,
            logger: "relay".to_owned(),
            message: "read failed".to_owned(),
            error: Some("HttpException: 403 https://cdn/x?sig=abc".to_owned()),
            stack: Some("#0 main\n".to_owned()),
        });
        assert_eq!(u.pending(), 1);
        assert!(u.flush().await);
        let reqs = server.requests.lock();
        assert_eq!(reqs.len(), 1);
        let batch = DiagBatch::decode(&reqs[0].body).unwrap();
        assert_eq!(batch.lines.len(), 1);
        // The message matches formatLogLine's body, redacted.
        let want =
            redact_log("read failed\n  error: HttpException: 403 https://cdn/x?sig=abc\n#0 main");
        assert_eq!(batch.lines[0].message, want);
    }

    // ------------------------------------------------------------- the ticker

    #[tokio::test]
    async fn tick_waits_for_the_interval_then_sends() {
        let _serial = test_support::test_lock().lock();
        let server = spawn_test_server(|_, _, _| (204, Vec::new()));
        let now = Arc::new(Mutex::new(Local::now()));
        let now_fn = {
            let now = now.clone();
            Arc::new(move || *now.lock())
        };
        let u = DiagUploader::new(target_for(server.addr, true), "WT 1.0")
            .with_interval(Duration::from_secs(10))
            .with_now(now_fn);
        u.start();
        u.add(DiagLine {
            t: 1,
            level: "INFO".to_owned(),
            logger: "a".to_owned(),
            message: "t".to_owned(),
        });
        u.tick();
        // The interval has not passed since start(): nothing is sent.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(server.requests.lock().is_empty(), "interval not passed");
        let advanced = *now.lock() + TimeDelta::try_seconds(11).unwrap();
        *now.lock() = advanced;
        u.tick();
        // The flush runs as a spawned task on this runtime: yield to it.
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if !server.requests.lock().is_empty() {
                break;
            }
        }
        assert_eq!(server.requests.lock().len(), 1);
        u.stop().await;
    }
}
