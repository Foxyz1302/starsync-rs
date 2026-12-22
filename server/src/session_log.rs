// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/session_log.rs
//! The merged session log (ARCHITECTURE "Logging"): every member's
//! diagnostics (`POST /l/...`, [`crate::diagnostics`]) and the server's own
//! records, merged in server-clock order into one file per day,
//! `session-YYYY-MM-DD.log`, in the server's log folder.
//!
//! Port of `packages/server/lib/src/session_log.dart`; the HTTP routes in
//! its `mountSessionLogRoutes` live in [`crate::diagnostics`]. Dart's
//! `package:logging` root stream maps to [`Logger::on_record`], and the
//! class is a cheap clonable handle whose state sits behind a lock, so the
//! server's heartbeat can call [`SessionLog::flush`] from any thread.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDate, TimeDelta};
use parking_lot::Mutex;
use regex::Regex;
use starsync_core::constants::MAX_PROBLEM_NOTE_LENGTH;
use starsync_core::diag_share::{DiagBatch, NowFn};
use starsync_core::logging::{
    Level, LogFiles, LogRecord, LogSubscription, Logger, SESSION_LOG_PREFIX, redact_log,
};

/// Dart `window` default: lines wait this long so they can be written in
/// server-time order (members send every 10 s).
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(15);

/// Dart `shareWith` default: the session log prunes together with the
/// server's own log files (`server-`) and the app's (`app-`).
pub const DEFAULT_SHARE_WITH: [&str; 2] = ["app", "server"];

/// Dart `maxFileBytes` default.
pub const DEFAULT_MAX_FILE_BYTES: usize = 10 * 1024 * 1024;

/// Dart `maxTotalBytes` default.
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 100 * 1024 * 1024;

/// Dart `recent`'s default `maxBytes`: at most about this much, the newest
/// kept.
pub const RECENT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Dart: a flood must not grow the wait without bound: write early.
const FLOOD_PENDING: usize = 20_000;

/// Dart `_clean(message, 8192)` in `add`.
const MAX_MESSAGE_CHARS: usize = 8_192;

/// Dart `_clean(who, 80)` in `add` and `mark`.
const MAX_WHO_CHARS: usize = 80;

/// Dart `_clean(batch.version, 100)` in `takeBatch`.
const MAX_VERSION_CHARS: usize = 100;

/// One waiting line: epoch ms (server clock), arrival order.
#[derive(Clone)]
struct Entry {
    t: i64,
    seq: u64,
    text: String,
}

/// Per member token: the version and share state already noted.
#[derive(Clone)]
struct Noted {
    version: String,
    share: bool,
}

#[derive(Default)]
struct LogState {
    pending: Vec<Entry>,
    // One full queue may be waiting for disk or being written. Keep it
    // visible to recent(), flush_all() and close() until a writer takes it.
    flood: Vec<Entry>,
    flood_scheduled: bool,
    seq: u64,
    noted: HashMap<String, Noted>,
}

struct LogInner {
    files: LogFiles,
    window: Duration,
    now: NowFn,
    // Serialize disk snapshots and drains. Always acquire before state.
    disk: Mutex<()>,
    state: Mutex<LogState>,
    own: Mutex<Option<LogSubscription>>,
}

/// The merged log. Lines wait [`DEFAULT_WINDOW`] (members send every 10 s)
/// and are written in time order; a line later than that (a reconnect's
/// backlog) still goes in with its own time, a little out of order.
///
/// Dart `SessionLog(dir, {window, shareWith, now, maxFileBytes,
/// maxTotalBytes})`: [`SessionLog::builder`] (or [`SessionLog::open`] with
/// all defaults) opens the files; `Err` where Dart's constructor threw.
#[derive(Clone)]
pub struct SessionLog {
    inner: Arc<LogInner>,
}

impl SessionLog {
    /// Dart `SessionLog(dir)` with every default; opens the files. `Err`
    /// when the folder cannot be written (Dart threw from the constructor;
    /// the server then logs `no session log: cannot write ...` and runs
    /// without one).
    pub fn open(dir: impl Into<String>) -> io::Result<SessionLog> {
        SessionLogBuilder::new(dir).open()
    }

    /// Dart `SessionLog(dir, ...)`: set [`DEFAULT_WINDOW`] and friends
    /// before [`SessionLogBuilder::open`].
    pub fn builder(dir: impl Into<String>) -> SessionLogBuilder {
        SessionLogBuilder::new(dir)
    }

    /// Takes this isolate's own log records as the server's lines (Dart
    /// `captureOwn`): every record routed through [`Logger::on_record`]
    /// lands as `add(record.time, "server", record.level, record.logger,
    /// message + error + stack)`. Idempotent, as Dart's `_own ??=`.
    pub fn capture_own(&self) {
        let mut own = self.inner.own.lock();
        if own.is_some() {
            return;
        }
        let inner = Arc::clone(&self.inner);
        *own = Some(Logger::on_record(Arc::new(move |r: &LogRecord| {
            let mut b = r.message.clone();
            if let Some(e) = &r.error {
                b.push_str(&format!("\n  error: {e}"));
            }
            let s = r.stack.as_deref().unwrap_or("").trim_end();
            if !s.is_empty() {
                b.push('\n');
                b.push_str(s);
            }
            inner.add(
                r.time.timestamp_millis(),
                "server",
                r.level.name(),
                &r.logger,
                &b,
            );
        })));
    }

    /// One record at `t` (epoch ms, server clock) from `who` (`name (id)`
    /// or `server`): `HH:MM:SS.mmm [who] logger: message`, the level before
    /// the logger from WARNING up, continuation lines indented. Redacted
    /// again here.
    pub fn add(&self, t: i64, who: &str, level: &str, logger: &str, message: &str) {
        self.inner.add(t, who, level, logger, message);
    }

    /// A problem mark by `name` (`who`) at `t`:
    /// `=== PROBLEM marked by <name>: <note> ===`.
    pub fn mark(&self, t: i64, who: &str, name: &str, note: &str) {
        self.inner.mark(t, who, name, note);
    }

    /// A line of the server's about a member, now.
    pub fn note(&self, message: &str) {
        self.inner.note(message);
    }

    /// Writes the lines older than the window, in order. Called every
    /// second (the server's heartbeat).
    pub fn flush(&self) {
        self.inner.flush(false);
    }

    /// Writes every waiting line (Dart `flush(all: true)`).
    pub fn flush_all(&self) {
        self.inner.flush(true);
    }

    /// A batch from the member `token` (`who` for the log, `name` for a
    /// mark): its lines, a note the first time (or when its version or
    /// sharing changes), how many it dropped, its marks.
    pub fn take_batch(&self, token: &str, who: &str, name: &str, batch: &DiagBatch) {
        self.inner.take_batch(token, who, name, batch);
    }

    /// The lines of the last `since`, written and waiting, oldest first; at
    /// most about [`RECENT_MAX_BYTES`], the newest kept.
    pub fn recent(&self, since: Duration) -> String {
        self.recent_with_max(since, RECENT_MAX_BYTES)
    }

    /// `recent` with an explicit byte cap.
    pub fn recent_with_max(&self, since: Duration, max_bytes: usize) -> String {
        self.inner.recent_with_max(since, max_bytes)
    }

    /// Cancels the own-record capture, writes every waiting line and closes
    /// the files (Dart `close`).
    pub fn close(&self) {
        if let Some(sub) = self.inner.own.lock().take() {
            sub.cancel();
        }
        self.flush_all();
        self.inner.files.close();
    }
}

impl LogInner {
    fn add(self: &Arc<Self>, t: i64, who: &str, level: &str, logger: &str, message: &str) {
        let text = format_record(who, level, logger, message);
        let mut st = self.state.lock();
        self.push(&mut st, t, text);
        self.flush_if_full(st);
    }

    fn mark(self: &Arc<Self>, t: i64, who: &str, name: &str, note: &str) {
        let text = format_mark(who, name, note);
        let mut st = self.state.lock();
        self.push(&mut st, t, text);
        self.flush_if_full(st);
    }

    fn note(self: &Arc<Self>, message: &str) {
        self.add(
            (self.now)().timestamp_millis(),
            "server",
            "INFO",
            "diag",
            message,
        );
    }

    fn take_batch(self: &Arc<Self>, token: &str, who: &str, name: &str, batch: &DiagBatch) {
        let version = clean(&batch.version, MAX_VERSION_CHARS).replace('\n', " ");
        // Redact the batch before locking the pending queue shared with room logs.
        let mut records = Vec::new();
        if batch.share {
            for l in &batch.lines {
                records.push((l.t, format_record(who, &l.level, &l.logger, &l.message)));
            }
            if batch.dropped > 0 {
                let t = batch
                    .lines
                    .first()
                    .map(|l| l.t)
                    .unwrap_or_else(|| (self.now)().timestamp_millis());
                records.push((
                    t,
                    format_record(
                        who,
                        "WARNING",
                        "diag",
                        &format!(
                            "{} lines dropped (the app could not send them in time)",
                            batch.dropped
                        ),
                    ),
                ));
            }
        }
        for m in &batch.marks {
            records.push((m.t, format_mark(who, name, &m.note)));
        }
        let mut st = self.state.lock();
        let before = st.noted.get(token).cloned();
        if before
            .as_ref()
            .is_none_or(|n| n.version != version || n.share != batch.share)
        {
            st.noted.insert(
                token.to_owned(),
                Noted {
                    version: version.clone(),
                    share: batch.share,
                },
            );
            let what = if version.is_empty() {
                String::new()
            } else {
                format!(" ({version})")
            };
            if !batch.share {
                self.note_locked(&mut st, &format!("{who} doesn't share diagnostics{what}"));
            } else if !before.is_some_and(|n| n.share) {
                self.note_locked(&mut st, &format!("{who} shares diagnostics{what}"));
            } else {
                self.note_locked(&mut st, &format!("{who} now runs {version}"));
            }
        }
        for (t, text) in records {
            self.push(&mut st, t, text);
        }
        self.flush_if_full(st);
    }

    fn note_locked(&self, st: &mut LogState, message: &str) {
        let t = (self.now)().timestamp_millis();
        let text = format_record("server", "INFO", "diag", message);
        self.push(st, t, text);
    }

    fn push(&self, st: &mut LogState, mut t: i64, text: String) {
        let now = (self.now)().timestamp_millis();
        // A clock far ahead lands now; older than the files keep is dropped.
        if t > now + 60_000 {
            t = now;
        }
        if t < now - self.files.keep_days as i64 * 86_400_000 {
            return;
        }
        let seq = st.seq;
        st.seq += 1;
        st.pending.push(Entry { t, seq, text });
    }

    fn flush_if_full(self: &Arc<Self>, mut st: parking_lot::MutexGuard<'_, LogState>) {
        if st.pending.len() <= FLOOD_PENDING {
            return;
        }
        if st.flood_scheduled {
            // A sustained flood has filled a second queue before the first
            // finished. Apply backpressure rather than dropping records or
            // accumulating more batches and workers.
            drop(st);
            self.flush(true);
            return;
        }
        st.flood_scheduled = true;
        st.flood = std::mem::take(&mut st.pending);
        drop(st);
        let log = self.clone();
        if std::thread::Builder::new()
            .name("starsync-log-flood".into())
            .spawn(move || log.drain_flood())
            .is_err()
        {
            self.drain_flood();
        }
    }

    fn drain_flood(&self) {
        let _disk = self.disk.lock();
        let flood = std::mem::take(&mut self.state.lock().flood);
        self.write_flood(flood);
        self.state.lock().flood_scheduled = false;
    }

    // Called only with the disk lock held. Another flush (including close)
    // can reach the queue before the flood worker and must write it first.
    fn write_flood(&self, mut ready: Vec<Entry>) {
        ready.sort_unstable_by_key(|e| (e.t, e.seq));
        self.write_entries(ready);
    }

    fn flush(&self, all: bool) {
        let _disk = self.disk.lock();
        let mut st = self.state.lock();
        let flood = std::mem::take(&mut st.flood);
        let until = if all {
            None
        } else {
            Some((self.now)().timestamp_millis() - self.window.as_millis() as i64)
        };
        st.pending
            .sort_by(|a, b| a.t.cmp(&b.t).then(a.seq.cmp(&b.seq)));
        let n = st
            .pending
            .partition_point(|e| until.is_none_or(|u| e.t <= u));
        let ready: Vec<_> = st.pending.drain(..n).collect();
        drop(st);
        self.write_flood(flood);
        self.write_entries(ready);
    }

    fn write_entries(&self, ready: Vec<Entry>) {
        for e in ready {
            let at = local_from_ms(e.t);
            self.files
                .write_at(&format!("{} {}", clock_of(at), e.text), Some(at));
        }
    }

    /// The lines of the last `since`, written and waiting, oldest first; at
    /// most about `max_bytes`, the newest kept.
    fn recent_with_max(&self, since: Duration, max_bytes: usize) -> String {
        // A drain cannot move entries from memory to disk midway through a scan.
        let _disk = self.disk.lock();
        static HEAD: OnceLock<Regex> = OnceLock::new();
        let head = HEAD.get_or_init(|| Regex::new(r"^(\d{2}):(\d{2}):(\d{2})\.(\d{3}) ").unwrap());
        let now = (self.now)();
        let from = now - TimeDelta::from_std(since).unwrap_or(TimeDelta::MAX);
        let from_day = day_of(from);
        // Dart compares local wall-clock times (`DateTime(y, m, d, ...)` is
        // a local time without offset); the naive comparison is the same.
        let from_naive = from.naive_local();
        let mut out: Vec<String> = Vec::new();
        for f in self.files.files() {
            let Some(name) = f.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(day) = name.get(SESSION_LOG_PREFIX.len() + 1..SESSION_LOG_PREFIX.len() + 11)
            else {
                continue;
            };
            if day < from_day.as_str() {
                continue;
            }
            let Ok(date) = NaiveDate::parse_from_str(day, "%Y-%m-%d") else {
                continue;
            };
            let Ok(bytes) = std::fs::read(&f) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let mut keep = false;
            for l in text.lines() {
                if let Some(c) = head.captures(l) {
                    let h: u32 = c[1].parse().unwrap_or(0);
                    let mi: u32 = c[2].parse().unwrap_or(0);
                    let s: u32 = c[3].parse().unwrap_or(0);
                    let ms: u32 = c[4].parse().unwrap_or(0);
                    if let Some(at) = date.and_hms_opt(h, mi, s) {
                        let t = at
                            + TimeDelta::try_milliseconds(ms as i64)
                                .unwrap_or(TimeDelta::milliseconds(0));
                        keep = t >= from_naive;
                    }
                }
                if keep {
                    out.push(l.to_owned());
                }
            }
        }
        let from_ms = now.timestamp_millis() - since.as_millis() as i64;
        let (mut flood, mut waiting) = {
            let st = self.state.lock();
            (st.flood.clone(), st.pending.clone())
        };
        flood.sort_unstable_by_key(|e| (e.t, e.seq));
        waiting.sort_unstable_by_key(|e| (e.t, e.seq));
        for e in flood.into_iter().chain(waiting) {
            if e.t >= from_ms {
                out.push(format!("{} {}", clock_of(local_from_ms(e.t)), e.text));
            }
        }
        // At most about max_bytes, the newest kept.
        let mut size = 0usize;
        let mut start = out.len();
        while start > 0 {
            let len = out[start - 1].chars().count() + 1;
            if size + len > max_bytes {
                break;
            }
            size += len;
            start -= 1;
        }
        out[start..].join("\n")
    }
}

/// Dart `SessionLog(dir, {window, shareWith, now, maxFileBytes,
/// maxTotalBytes})`.
pub struct SessionLogBuilder {
    dir: String,
    window: Duration,
    share_with: Vec<String>,
    max_file_bytes: usize,
    max_total_bytes: usize,
    now: NowFn,
}

impl SessionLogBuilder {
    fn new(dir: impl Into<String>) -> SessionLogBuilder {
        SessionLogBuilder {
            dir: dir.into(),
            window: DEFAULT_WINDOW,
            share_with: DEFAULT_SHARE_WITH.iter().map(|s| (*s).to_owned()).collect(),
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            now: Arc::new(Local::now),
        }
    }

    /// `window`: how long lines wait so they can be written in time order.
    pub fn window(mut self, window: Duration) -> SessionLogBuilder {
        self.window = window;
        self
    }

    /// `shareWith`: other prefixes in the folder that count toward the same
    /// total-size budget.
    pub fn share_with(mut self, share_with: Vec<String>) -> SessionLogBuilder {
        self.share_with = share_with;
        self
    }

    /// `now` for tests and clocks other than the local one.
    pub fn now(mut self, now: NowFn) -> SessionLogBuilder {
        self.now = now;
        self
    }

    pub fn max_file_bytes(mut self, max_file_bytes: usize) -> SessionLogBuilder {
        self.max_file_bytes = max_file_bytes;
        self
    }

    pub fn max_total_bytes(mut self, max_total_bytes: usize) -> SessionLogBuilder {
        self.max_total_bytes = max_total_bytes;
        self
    }

    /// Dart `SessionLog(...)`'s `files.open()`: creates the folder and
    /// today's file; `Err` where Dart threw.
    pub fn open(self) -> io::Result<SessionLog> {
        let files = LogFiles::new(self.dir)
            .with_prefix(SESSION_LOG_PREFIX)
            .with_share_with(self.share_with)
            .with_max_file_bytes(self.max_file_bytes)
            .with_max_total_bytes(self.max_total_bytes)
            .with_now(Arc::clone(&self.now));
        files.open()?;
        Ok(SessionLog {
            inner: Arc::new(LogInner {
                files,
                window: self.window,
                now: self.now,
                disk: Mutex::new(()),
                state: Mutex::new(LogState::default()),
                own: Mutex::new(None),
            }),
        })
    }
}

// ------------------------------------------------------------------ format

/// Dart `_levels`: `add` normalizes anything else to `INFO`
/// ([`Level::from_name`] matches the same exact names).
fn quiet_level(level: &str) -> bool {
    matches!(level, "FINEST" | "FINER" | "FINE" | "CONFIG" | "INFO")
}

/// Dart `_clean(s, max)`: `\r` gone, every control character but tab and
/// newline becomes a space, then at most `max` characters and an ellipsis.
fn clean(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '\r' {
            continue;
        }
        if is_control_char(c) {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    if out.chars().count() > max {
        let mut cut: String = out.chars().take(max).collect();
        cut.push('\u{2026}');
        return cut;
    }
    out
}

/// Dart `_control`: `[\x00-\x08\x0b-\x1f\x7f]` (tab and newline stay).
fn is_control_char(c: char) -> bool {
    let v = c as u32;
    v <= 0x08 || (0x0b..=0x1f).contains(&v) || v == 0x7f
}

/// Dart `add`'s line without its time: `[who] LEVEL logger: message` with
/// continuation lines indented, redacted again here.
fn format_record(who: &str, level: &str, logger: &str, message: &str) -> String {
    static LOGGER_NAME: OnceLock<Regex> = OnceLock::new();
    let re = LOGGER_NAME.get_or_init(|| Regex::new(r"^[A-Za-z0-9_.\-]{1,40}$").unwrap());
    let lvl = Level::from_name(level).map(|l| l.name()).unwrap_or("INFO");
    let name = if re.is_match(logger) { logger } else { "app" };
    let body = redact_log(&clean(message, MAX_MESSAGE_CHARS));
    let mut out = format!("[{}] ", clean(who, MAX_WHO_CHARS).replace('\n', " "));
    if !quiet_level(lvl) {
        out.push_str(lvl);
        out.push(' ');
    }
    out.push_str(name);
    out.push_str(": ");
    for (i, l) in body.split('\n').enumerate() {
        if i > 0 {
            out.push_str("\n  ");
        }
        out.push_str(l);
    }
    out
}

/// Dart `mark`'s line without its time:
/// `[who] === PROBLEM marked by <name>: <note> ===`.
fn format_mark(who: &str, name: &str, note: &str) -> String {
    let n = redact_log(&clean(note, MAX_PROBLEM_NOTE_LENGTH).replace('\n', " "))
        .trim()
        .to_owned();
    let n = if n.is_empty() {
        String::new()
    } else {
        format!(": {n}")
    };
    format!(
        "[{}] === PROBLEM marked by {name}{n} ===",
        clean(who, MAX_WHO_CHARS).replace('\n', " ")
    )
}

/// Dart `_clock`: local `HH:MM:SS.mmm`.
fn clock_of(t: DateTime<Local>) -> String {
    t.format("%H:%M:%S%.3f").to_string()
}

/// Dart `_day`: local `YYYY-MM-DD`.
fn day_of(t: DateTime<Local>) -> String {
    t.format("%Y-%m-%d").to_string()
}

/// Dart `DateTime.fromMillisecondsSinceEpoch` (a local time).
fn local_from_ms(ms: i64) -> DateTime<Local> {
    DateTime::from_timestamp_millis(ms)
        .map(|u| u.with_timezone(&Local))
        .unwrap_or_else(Local::now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flood_does_not_wait_for_disk_and_close_drains_both_queues() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::open(dir.path().to_string_lossy()).unwrap();
        let disk = log.inner.disk.lock();
        let now = Local::now().timestamp_millis();
        {
            let mut st = log.inner.state.lock();
            for _ in 0..FLOOD_PENDING {
                log.inner.push(&mut st, now, "queued".into());
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let producer = log.clone();
        let handle = std::thread::spawn(move || {
            producer.add(now - 1, "server", "INFO", "test", "earlier");
            producer.add(now, "server", "INFO", "test", "later");
            tx.send(()).unwrap();
        });
        let done = rx.recv_timeout(Duration::from_secs(3));
        drop(disk);
        handle.join().unwrap();
        done.expect("a flood must not wait for disk");
        let read = || log.recent(Duration::from_secs(60));
        let before = read();
        log.close();
        assert_eq!(read(), before);
        assert_eq!(before.lines().count(), FLOOD_PENDING + 2);
        assert!(before.lines().next().unwrap().ends_with("earlier"));
        assert!(before.lines().last().unwrap().ends_with("later"));
    }
}
