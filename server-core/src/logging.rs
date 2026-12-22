// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/logging.rs
//! Port of `packages/core/lib/src/logging.dart`.
//!
//! One log for the app (its hosted server's records included) and one for
//! the dedicated server: every record goes through [`redact_log`] once, then
//! to the console and, once [`start_log_files`] ran, to a rotating file
//! (ARCHITECTURE "Logging").
//!
//! Dart's `package:logging` model is implemented here directly (the `log`
//! crate is not a dependency): [`Level`] mirrors Dart's `Level` (including
//! `Level::LEVELS`, without `ALL`/`OFF` in it), [`Logger`] mirrors `Logger`
//! with a thread-safe global root (level + record listeners), and
//! [`LogRecord`] carries the record fields (`time`, `level`, `loggerName`,
//! `message`, `error`, `stackTrace`) with `error`/`stack` as strings.
//!
//! API mapping (Dart -> Rust): `createLogger` -> [`create_logger`],
//! `sessionLogPrefix` -> [`SESSION_LOG_PREFIX`], `initLogging` ->
//! [`init_logging`], `startLogFiles` -> [`start_log_files`], `logFiles` ->
//! [`log_files`], `writeLogLine` -> [`write_log_line`], `formatLogLine` ->
//! [`format_log_line`], `logTimestamp` -> [`log_timestamp`], `logLineTime` ->
//! [`log_line_time`], `relogLine` -> [`relog_line`], `redactLog` ->
//! [`redact_log`], `logUrl` -> [`log_url`], `LogThrottle` -> [`LogThrottle`],
//! `LogFiles` -> [`LogFiles`].

use std::fs::{File, OpenOptions};
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDateTime, TimeDelta};
use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use regex::{Captures, Regex};

// ----------------------------------------------------------------- levels

/// Dart `Level`: named levels with their `package:logging` values. The
/// declaration order is the value order; [`Level::All`] and [`Level::Off`]
/// exist (values 0 / 2000) but are not in [`Level::LEVELS`], as in Dart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    All,
    Finest,
    Finer,
    Fine,
    Config,
    Info,
    Warning,
    Severe,
    Shout,
    Off,
}

impl Level {
    /// Dart `Level.LEVELS` (no `ALL`, no `OFF`).
    pub const LEVELS: [Level; 8] = [
        Level::Finest,
        Level::Finer,
        Level::Fine,
        Level::Config,
        Level::Info,
        Level::Warning,
        Level::Severe,
        Level::Shout,
    ];

    /// Dart `Level.value`.
    pub const fn value(self) -> i32 {
        match self {
            Level::All => 0,
            Level::Finest => 300,
            Level::Finer => 400,
            Level::Fine => 500,
            Level::Config => 700,
            Level::Info => 800,
            Level::Warning => 900,
            Level::Severe => 1000,
            Level::Shout => 1200,
            Level::Off => 2000,
        }
    }

    /// Dart `Level.name` (uppercase).
    pub const fn name(self) -> &'static str {
        match self {
            Level::All => "ALL",
            Level::Finest => "FINEST",
            Level::Finer => "FINER",
            Level::Fine => "FINE",
            Level::Config => "CONFIG",
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Severe => "SEVERE",
            Level::Shout => "SHOUT",
            Level::Off => "OFF",
        }
    }

    /// The level whose name matches exactly, among [`Level::LEVELS`] (as
    /// Dart's `Level.LEVELS.where((l) => l.name == name)`).
    pub fn from_name(name: &str) -> Option<Level> {
        Level::LEVELS.iter().copied().find(|l| l.name() == name)
    }
}

impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

// ----------------------------------------------------------------- records

/// One log record (`LogRecord` in Dart): `error` and `stack` carry the
/// stringified `error` / `stackTrace` of the Dart record.
#[derive(Debug, Clone)]
pub struct LogRecord {
    pub time: DateTime<Local>,
    pub level: Level,
    pub logger: String,
    pub message: String,
    pub error: Option<String>,
    pub stack: Option<String>,
}

type Listener = Arc<dyn Fn(&LogRecord) + Send + Sync>;

/// A live record subscription (`StreamSubscription` in Dart); dropped
/// subscriptions stay registered until [`LogSubscription::cancel`].
#[derive(Debug, Clone)]
pub struct LogSubscription {
    id: u64,
}

impl LogSubscription {
    /// Dart `subscription.cancel()`.
    pub fn cancel(&self) {
        global().listeners.write().retain(|(id, _)| *id != self.id);
    }
}

// -------------------------------------------------------------- the logger

/// A named logger (`Logger` in Dart). Cheap to create; the hierarchy has a
/// single global root whose level filters every record.
#[derive(Debug, Clone)]
pub struct Logger {
    name: String,
}

impl Logger {
    /// Dart `Logger(name)`.
    pub fn new(name: impl Into<String>) -> Logger {
        Logger { name: name.into() }
    }

    /// Dart `Logger.root` (empty name).
    pub fn root() -> Logger {
        Logger {
            name: String::new(),
        }
    }

    /// The logger's name (`loggerName` on its records).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Dart `Logger.root.level`.
    pub fn root_level() -> Level {
        *global().level.read()
    }

    /// Dart `Logger.root.level = level`.
    pub fn set_root_level(level: Level) {
        *global().level.write() = level;
    }

    /// Dart `Logger.root.onRecord.listen(...)`: every loggable record of
    /// every logger reaches the listener.
    pub fn on_record(f: Listener) -> LogSubscription {
        let g = global();
        let id = g.next_listener_id.fetch_add(1, Ordering::Relaxed);
        g.listeners.write().push((id, f));
        LogSubscription { id }
    }

    /// Dart `Logger.isLoggable`: the record's level passes the root level.
    pub fn is_loggable(level: Level) -> bool {
        level.value() >= Logger::root_level().value()
    }

    /// Dart `Logger.log(level, message)`.
    pub fn log(&self, level: Level, message: impl Into<String>) {
        self.log_with(level, message, None, None);
    }

    /// `Logger.log` with the record's `error` and `stackTrace`.
    pub fn log_with(
        &self,
        level: Level,
        message: impl Into<String>,
        error: Option<String>,
        stack: Option<String>,
    ) {
        let record = LogRecord {
            time: Local::now(),
            level,
            logger: self.name.clone(),
            message: message.into(),
            error,
            stack,
        };
        if record.level.value() < Logger::root_level().value() {
            return;
        }
        // Clone the listener list out of the lock: a listener may itself log
        // or take other locks (the routing listener writes the log files).
        let listeners = global().listeners.read().clone();
        for (_, f) in listeners {
            f(&record);
        }
    }

    pub fn finest(&self, message: impl Into<String>) {
        self.log(Level::Finest, message);
    }

    pub fn finer(&self, message: impl Into<String>) {
        self.log(Level::Finer, message);
    }

    pub fn fine(&self, message: impl Into<String>) {
        self.log(Level::Fine, message);
    }

    pub fn config(&self, message: impl Into<String>) {
        self.log(Level::Config, message);
    }

    pub fn info(&self, message: impl Into<String>) {
        self.log(Level::Info, message);
    }

    pub fn warning(&self, message: impl Into<String>) {
        self.log(Level::Warning, message);
    }

    pub fn severe(&self, message: impl Into<String>) {
        self.log(Level::Severe, message);
    }

    pub fn shout(&self, message: impl Into<String>) {
        self.log(Level::Shout, message);
    }
}

/// Dart `createLogger(name)`.
pub fn create_logger(name: impl Into<String>) -> Logger {
    Logger::new(name)
}

// ---------------------------------------------------------- global routing

const EARLY_MAX: usize = 2000;

struct GlobalLogging {
    level: RwLock<Level>,
    console: RwLock<bool>,
    files: RwLock<Option<Arc<LogFiles>>>,
    /// Guards `start_log_files`'s check-and-set.
    file_start: Mutex<()>,
    early: Mutex<Vec<String>>,
    listeners: RwLock<Vec<(u64, Listener)>>,
    next_listener_id: AtomicU64,
    routing_installed: AtomicBool,
    writer: RwLock<Option<std::sync::mpsc::SyncSender<LogRecord>>>,
}

fn global() -> &'static GlobalLogging {
    static GLOBAL: OnceLock<GlobalLogging> = OnceLock::new();
    GLOBAL.get_or_init(|| GlobalLogging {
        level: RwLock::new(Level::Info),
        console: RwLock::new(true),
        files: RwLock::new(None),
        file_start: Mutex::new(()),
        early: Mutex::new(Vec::new()),
        listeners: RwLock::new(Vec::new()),
        next_listener_id: AtomicU64::new(0),
        routing_installed: AtomicBool::new(false),
        writer: RwLock::new(None),
    })
}

/// The server's combined log of every member and itself
/// (`session-YYYY-MM-DD.log`, ARCHITECTURE "Logging").
pub const SESSION_LOG_PREFIX: &str = "session";

/// Dart `logFiles`: the open log files, once [`start_log_files`] ran.
pub fn log_files() -> Option<Arc<LogFiles>> {
    global().files.read().clone()
}

/// Dart `initLogging({level, console})`: routes every log record to the
/// console (`console`) and, after [`start_log_files`], to the files. Safe to
/// call again (only `level` and `console` change).
pub fn init_logging(level: Level, console: bool) {
    let g = global();
    *g.level.write() = level;
    *g.console.write() = console;
    if g.routing_installed.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = Logger::on_record(Arc::new(|r: &LogRecord| {
        if let Some(tx) = global().writer.read().as_ref() {
            if tx.send(r.clone()).is_ok() {
                return;
            }
        }
        write_record(r);
    }));
}

fn write_record(r: &LogRecord) {
    write_log_line(&format_log_line(
        r.time,
        r.level.name(),
        &r.logger,
        &r.message,
        r.error.as_deref(),
        r.stack.as_deref(),
    ));
}

/// Keeps the dedicated server's log worker alive. Dropping the guard
/// drains its FIFO before later records resume synchronous routing.
#[must_use]
pub struct LogWriter(Option<std::thread::JoinHandle<()>>);

impl Drop for LogWriter {
    fn drop(&mut self) {
        let mut writer = global().writer.write();
        drop(writer.take());
        if let Some(handle) = self.0.take() {
            let _ = handle.join();
        }
    }
}

/// Move formatting, redaction, console output and rotating file writes
/// off the room lock. Other subscribers still receive records inline.
/// A full queue backpressures producers rather than dropping diagnostics.
/// If startup fails or another writer is active, leave routing unchanged.
pub fn start_log_writer() -> Option<LogWriter> {
    let mut writer = global().writer.write();
    if writer.is_some() {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<LogRecord>(128);
    let handle = std::thread::Builder::new()
        .name("server-log".to_owned())
        .spawn(move || {
            for record in rx {
                write_record(&record);
            }
        })
        .ok()?;
    *writer = Some(tx);
    Some(LogWriter(Some(handle)))
}

/// Dart `startLogFiles(dir, {prefix})`: writes the files in `dir` from now
/// on: `<prefix>-YYYY-MM-DD.log`, rotated by day and [`LogFiles`]'s
/// `max_file_bytes`, pruned by age and total size (shared with the session
/// log, [`SESSION_LOG_PREFIX`], in the same folder). Lines logged before go
/// in first. A folder that cannot be written leaves logging on the console
/// only (and says so there). Returns `None` where Dart returned `null`.
pub fn start_log_files(dir: &str) -> Option<Arc<LogFiles>> {
    start_log_files_with(dir, "app")
}

/// `startLogFiles` with an explicit `prefix`.
pub fn start_log_files_with(dir: &str, prefix: &str) -> Option<Arc<LogFiles>> {
    let g = global();
    let _guard = g.file_start.lock();
    if let Some(f) = g.files.read().clone() {
        return Some(f);
    }
    let f = Arc::new(
        LogFiles::new(dir)
            .with_prefix(prefix)
            .with_share_with(vec![SESSION_LOG_PREFIX.to_owned()]),
    );
    match f.open() {
        Ok(()) => {
            *g.files.write() = Some(f.clone());
            {
                let mut early = g.early.lock();
                for l in early.drain(..) {
                    f.write(&l);
                }
            }
            Some(f)
        }
        Err(e) => {
            println!("log files off: cannot write {dir} ({e})");
            g.early.lock().clear();
            None
        }
    }
}

/// Dart `writeLogLine(line)`: one finished, redacted line to the console
/// and the file. Before the files are open, lines wait in the early buffer
/// (at most [`EARLY_MAX`], the rest dropped).
pub fn write_log_line(line: &str) {
    let g = global();
    if *g.console.read() {
        println!("{line}");
    }
    let files = g.files.read().clone();
    if let Some(f) = files {
        f.write(line);
    } else {
        let mut early = g.early.lock();
        if early.len() < EARLY_MAX {
            early.push(line.to_owned());
        }
    }
}

/// Dart `formatLogLine(time, level, logger, message, {error, stack})`:
/// `2026-10-12 18:44:27.202 WARNING relay: message`, then the error and
/// stack trace on their own lines; all of it through [`redact_log`].
pub fn format_log_line(
    time: DateTime<Local>,
    level: &str,
    logger: &str,
    message: &str,
    error: Option<&str>,
    stack: Option<&str>,
) -> String {
    let mut b = format!("{} {} {}: {}", log_timestamp(time), level, logger, message);
    if let Some(error) = error {
        b.push_str(&format!("\n  error: {error}"));
    }
    let s = stack.unwrap_or("").trim_end();
    if !s.is_empty() {
        b.push('\n');
        b.push_str(s);
    }
    redact_log(&b)
}

/// Dart `logTimestamp(t)`: local time as the log writes it
/// (`2026-10-12 18:44:27.202`).
pub fn log_timestamp(t: DateTime<Local>) -> String {
    t.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

/// Dart `logLineTime(line)`: the time a log line starts with, or `None` for
/// a continuation line.
pub fn log_line_time(line: &str) -> Option<DateTime<Local>> {
    static LINE_TIME: OnceLock<Regex> = OnceLock::new();
    let re = LINE_TIME
        .get_or_init(|| Regex::new(r"^(\d{4}-\d{2}-\d{2}) (\d{2}:\d{2}:\d{2}\.\d{3}) ").unwrap());
    let m = re.captures(line)?;
    let naive =
        NaiveDateTime::parse_from_str(&format!("{}T{}", &m[1], &m[2]), "%Y-%m-%dT%H:%M:%S%.3f")
            .ok()?;
    naive.and_local_timezone(Local).single()
}

/// Dart `relogLine(tag, line)`: a record from another isolate (the hosted
/// server's, `LEVEL logger: message`) logged here under `tag`:
/// `server.relay` at its own level.
pub fn relog_line(tag: &str, line: &str) {
    static RELOG: OnceLock<Regex> = OnceLock::new();
    let re = RELOG.get_or_init(|| Regex::new(r"^([A-Z]+) ([^:\s]+): ").unwrap());
    let Some(c) = re.captures(line) else {
        Logger::new(tag).info(line);
        return;
    };
    let Some(level) = Level::from_name(&c[1]) else {
        Logger::new(tag).info(line);
        return;
    };
    let end = c.get(0).map(|m| m.end()).unwrap_or(0);
    Logger::new(format!("{tag}.{}", &c[2])).log(level, &line[end..]);
}

// --------------------------------------------------------------- redaction

// Names whose value is a secret wherever they appear as `name=value`,
// `"name":"value"` or `Name="value"` (Jellyfin's MediaBrowser header).
const SECRET_NAMES: &str = concat!(
    r"(?:x-emby-token|x-mediabrowser-token|x-emby-authorization|authorization|set-cookie|cookie|",
    r"api_?key|access_?token|refresh_?token|id_?token|auth_?token|token|password|passwd|secret|host_?key|",
    r"sessdata|bili_jct|client_?secret|client_?id|client|pw)"
);

fn redaction_regexes() -> &'static RedactionRegexes {
    static REDACTION: OnceLock<RedactionRegexes> = OnceLock::new();
    REDACTION.get_or_init(|| RedactionRegexes {
        json_secret: Regex::new(&format!(r#"(?i)"({SECRET_NAMES})"\s*:\s*"(?:[^"\\]|\\.)*""#)).unwrap(),
        quoted_secret: Regex::new(&format!(r#"(?i)\b({SECRET_NAMES})\s*=\s*"[^"]*""#)).unwrap(),
        header_secret: Regex::new(
            r"(?i)\b(authorization|cookie|set-cookie|x-emby-authorization|x-emby-token|x-mediabrowser-token)\s*:\s*[^\n]*",
        )
        .unwrap(),
        pair_secret: Regex::new(&format!(r#"(?i)\b({SECRET_NAMES})\s*=\s*[^&\s"',;}}\]]+"#)).unwrap(),
        bearer: Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}").unwrap(),
        url: Regex::new(r#"(?i)\b(?:https?|wss?|starsync)://[^\s"'<>]+"#).unwrap(),
        path_token: Regex::new(r"(/[rmjail]/[^/\s?#]+/)[0-9a-fA-F]{32}\b").unwrap(),
        user_info: Regex::new(r"(?i)^([a-z]+://)[^/@\s]+@").unwrap(),
    })
}

struct RedactionRegexes {
    json_secret: Regex,
    quoted_secret: Regex,
    header_secret: Regex,
    pair_secret: Regex,
    bearer: Regex,
    url: Regex,
    path_token: Regex,
    user_info: Regex,
}

/// Dart `redactLog(s)`: `s` with nothing secret left: every URL's query
/// string down to its parameter names (signed CDN links, `api_key`),
/// user:password@ in URLs, member tokens in `/r/ /m/ /j/ /a/ /i/ /l/`
/// paths, and the values of passwords, tokens, API keys, cookies, auth
/// headers and the per-install client id (`hello.client`). Applied to every
/// log line ([`format_log_line`]).
pub fn redact_log(s: &str) -> String {
    if s.is_empty() {
        return s.to_owned();
    }
    let r = redaction_regexes();
    // Keep the original or last replacement when a pass finds no match.
    let mut out = std::borrow::Cow::Borrowed(s);
    let mut replace = |pattern: &Regex, render: fn(&Captures) -> String| {
        if let std::borrow::Cow::Owned(next) = pattern.replace_all(&out, render) {
            out = std::borrow::Cow::Owned(next);
        }
    };
    replace(&r.url, |c: &Captures| redact_url(&c[0]));
    replace(&r.path_token, |c: &Captures| format!("{}***", &c[1]));
    replace(&r.json_secret, |c: &Captures| format!(r#""{}":"***""#, &c[1]));
    replace(&r.header_secret, |c: &Captures| format!("{}: ***", &c[1]));
    replace(&r.quoted_secret, |c: &Captures| format!(r#"{}="***""#, &c[1]));
    replace(&r.pair_secret, |c: &Captures| format!("{}=***", &c[1]));
    replace(&r.bearer, |c: &Captures| format!("{} ***", &c[1]));
    out.into_owned()
}

/// Dart `_redactUrl(url)`.
fn redact_url(url: &str) -> String {
    let r = redaction_regexes();
    let mut u = r
        .user_info
        .replace(url, |c: &Captures| format!("{}***@", &c[1]))
        .into_owned();
    if let Some(hash) = u.find('#') {
        u.truncate(hash);
    }
    let Some(q) = u.find('?') else {
        return u;
    };
    let names: Vec<String> = u[q + 1..]
        .split('&')
        .map(|p| p.split('=').next().unwrap_or(""))
        .filter(|n| !n.is_empty())
        .map(|n| {
            let chars: Vec<char> = n.chars().collect();
            if chars.len() > 40 {
                format!("{}\u{2026}", chars[..40].iter().collect::<String>())
            } else {
                n.to_owned()
            }
        })
        .collect();
    if names.is_empty() {
        format!("{}?", &u[..q])
    } else {
        format!("{}?{}=\u{2026}", &u[..q], names.join("&"))
    }
}

/// Dart `logUrl(url)`: `url` for a log line: scheme, host and path, the
/// query cut to its parameter names (see [`redact_log`]).
pub fn log_url(url: impl std::fmt::Display) -> String {
    redact_log(&url.to_string())
}

// ---------------------------------------------------------- flood control

type NowFn = Arc<dyn Fn() -> DateTime<Local> + Send + Sync>;

struct ThrottleKey {
    start: DateTime<Local>,
    count: usize,
    dropped: usize,
}

/// Dart `LogThrottle`: at most [`LogThrottle::burst`] lines per key in each
/// [`LogThrottle::window`]; the next line let through says how many were
/// dropped. For floods (ffmpeg retrying a refused request, a viewer's range
/// reads).
pub struct LogThrottle {
    pub burst: usize,
    pub window: Duration,
    now: NowFn,
    keys: IndexMap<String, ThrottleKey>,
}

impl LogThrottle {
    /// Dart `LogThrottle({burst, window, now})`.
    pub fn new(burst: usize, window: Duration) -> LogThrottle {
        LogThrottle {
            burst,
            window,
            now: Arc::new(Local::now),
            keys: IndexMap::new(),
        }
    }

    /// `LogThrottle(..., now: () => ...)` for tests and clocks other than
    /// the local one.
    pub fn with_now(mut self, now: NowFn) -> LogThrottle {
        self.now = now;
        self
    }

    /// Dart `allow(key)`: `None` to drop the line; else what to put before
    /// it: `""` or `(12 more like this dropped) `.
    pub fn allow(&mut self, key: &str) -> Option<String> {
        let now = (self.now)();
        let expired = self
            .keys
            .get(key)
            .map(|k| now - k.start >= TimeDelta::from_std(self.window).unwrap_or(TimeDelta::MAX))
            .unwrap_or(true);
        if expired {
            let dropped = self.keys.get(key).map(|k| k.dropped).unwrap_or(0);
            self.keys.shift_remove(key);
            self.keys.insert(
                key.to_owned(),
                ThrottleKey {
                    start: now,
                    count: 1,
                    dropped: 0,
                },
            );
            if self.keys.len() > 500 {
                if let Some(first) = self.keys.keys().next().cloned() {
                    self.keys.shift_remove(&first);
                }
            }
            return Some(if dropped > 0 {
                format!("({dropped} more like this dropped) ")
            } else {
                String::new()
            });
        }
        let k = self.keys.get_mut(key).unwrap();
        if k.count < self.burst {
            k.count += 1;
            return Some(String::new());
        }
        k.dropped += 1;
        None
    }
}

// ------------------------------------------------------------------- files

struct LogFilesState {
    out: Option<File>,
    day: String,
    size: usize,
    path: Option<PathBuf>,
}

/// Dart `LogFiles`: rotating log files in `dir`:
/// `<prefix>-YYYY-MM-DD.log` (then `.1.log`, `.2.log` ... once one passes
/// `max_file_bytes`); files older than `keep_days` and the oldest beyond
/// `max_total_bytes` are deleted whenever a file is opened. `share_with`:
/// other prefixes in `dir` that count toward the same `max_total_bytes`
/// (the app's or server's log and the session log); the oldest of all of
/// them go first, never another prefix's file of today (its writer may have
/// it open).
///
/// All methods take `&self` and are thread-safe: the mutable state sits in
/// a lock, so the globally routed [`log_files`] handle can write from any
/// thread.
pub struct LogFiles {
    pub dir: String,
    pub prefix: String,
    pub share_with: Vec<String>,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
    pub keep_days: u32,
    now: NowFn,
    state: Mutex<LogFilesState>,
}

impl LogFiles {
    /// Dart `LogFiles(dir, {prefix, shareWith, maxFileBytes, maxTotalBytes,
    /// keepDays, now})` with all defaults.
    pub fn new(dir: impl Into<String>) -> LogFiles {
        LogFiles {
            dir: dir.into(),
            prefix: "app".to_owned(),
            share_with: Vec::new(),
            max_file_bytes: 10 * 1024 * 1024,
            max_total_bytes: 100 * 1024 * 1024,
            keep_days: 7,
            now: Arc::new(Local::now),
            state: Mutex::new(LogFilesState {
                out: None,
                day: String::new(),
                size: 0,
                path: None,
            }),
        }
    }

    pub fn with_prefix(mut self, prefix: impl Into<String>) -> LogFiles {
        self.prefix = prefix.into();
        self
    }

    pub fn with_share_with(mut self, share_with: Vec<String>) -> LogFiles {
        self.share_with = share_with;
        self
    }

    pub fn with_max_file_bytes(mut self, max_file_bytes: usize) -> LogFiles {
        self.max_file_bytes = max_file_bytes;
        self
    }

    pub fn with_max_total_bytes(mut self, max_total_bytes: usize) -> LogFiles {
        self.max_total_bytes = max_total_bytes;
        self
    }

    pub fn with_keep_days(mut self, keep_days: u32) -> LogFiles {
        self.keep_days = keep_days;
        self
    }

    /// `LogFiles(..., now: () => ...)` for tests.
    pub fn with_now(mut self, now: NowFn) -> LogFiles {
        self.now = now;
        self
    }

    /// Dart `currentPath`: the file being written.
    pub fn current_path(&self) -> Option<String> {
        self.state
            .lock()
            .path
            .as_ref()
            .map(|p| p.display().to_string())
    }

    fn day_of(t: DateTime<Local>) -> String {
        t.format("%Y-%m-%d").to_string()
    }

    fn file_path(&self, day: &str, i: usize) -> PathBuf {
        let name = if i == 0 {
            format!("{}-{}.log", self.prefix, day)
        } else {
            format!("{}-{}.{}.log", self.prefix, day, i)
        };
        Path::new(&self.dir).join(name)
    }

    /// Dart `_fileDay`: the `YYYY-MM-DD` in a file name of `prefix`.
    fn file_day(prefix: &str, path: &Path) -> String {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let start = prefix.len() + 1;
        name.get(start..start + 10).unwrap_or("").to_owned()
    }

    /// Dart `open()`: opens today's file (creating `dir`); errors when it
    /// cannot (Dart throws).
    pub fn open(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let mut st = self.state.lock();
        let day = Self::day_of((self.now)());
        let _ = self.roll(&mut st, &day);
        Ok(())
    }

    /// Dart `_roll(day)`.
    fn roll(&self, st: &mut LogFilesState, day: &str) -> io::Result<()> {
        st.out = None;
        st.day = day.to_owned();
        let mut i = 0usize;
        loop {
            let path = self.file_path(day, i);
            let size = std::fs::metadata(&path)
                .map(|m| m.len() as usize)
                .unwrap_or(0);
            if size < self.max_file_bytes {
                let f = OpenOptions::new().create(true).append(true).open(&path)?;
                st.out = Some(f);
                st.size = size;
                st.path = Some(path);
                break;
            }
            i += 1;
        }
        self.prune_locked(st);
        Ok(())
    }

    /// Dart `write(line, {at})`: appends `line`; a new day or a full file
    /// moves on to the next file. `at`: the line's own time picks the day's
    /// file (else now). A full disk or a removed folder must not take the
    /// app down: errors are swallowed.
    pub fn write(&self, line: &str) {
        self.write_at(line, None);
    }

    /// Dart `write(line, at: ...)`.
    pub fn write_at(&self, line: &str, at: Option<DateTime<Local>>) {
        let result: io::Result<()> = (|| {
            let mut st = self.state.lock();
            let day = Self::day_of(at.unwrap_or_else(|| (self.now)()));
            if st.out.is_none() || st.day != day || st.size >= self.max_file_bytes {
                self.roll(&mut st, &day)?;
            }
            let mut bytes = line.as_bytes().to_vec();
            bytes.push(b'\n');
            if let Some(f) = st.out.as_mut() {
                f.write_all(&bytes)?;
            }
            st.size += bytes.len();
            Ok(())
        })();
        let _ = result;
    }

    /// Dart `files()`: this prefix's files, oldest first.
    pub fn files(&self) -> Vec<PathBuf> {
        self.files_of(&self.prefix)
    }

    /// Dart `filesOf(prefix)`: the files of `prefix` in `dir`, oldest first.
    pub fn files_of(&self, prefix: &str) -> Vec<PathBuf> {
        let re = Regex::new(&format!(
            r"^{}-(\d{{4}}-\d{{2}}-\d{{2}})(?:\.(\d+))?\.log$",
            regex::escape(prefix)
        ))
        .unwrap();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut found: Vec<(String, u64, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(c) = re.captures(name) {
                let index = c.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
                found.push((c[1].to_owned(), index, path));
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        found.into_iter().map(|(_, _, p)| p).collect()
    }

    /// Dart `prune()`: deletes files older than `keep_days`, then the oldest
    /// while all of them pass `max_total_bytes`; never the one being written.
    pub fn prune(&self) {
        let st = self.state.lock();
        self.prune_locked(&st);
    }

    fn prune_locked(&self, st: &LogFilesState) {
        let now = (self.now)();
        let cutoff = Self::day_of(
            now - TimeDelta::try_days(self.keep_days as i64).unwrap_or(TimeDelta::MAX),
        );
        let mut kept: Vec<PathBuf> = Vec::new();
        for f in self.files() {
            if Self::file_day(&self.prefix, &f) < cutoff && st.path.as_ref() != Some(&f) {
                let _ = std::fs::remove_file(&f);
            } else {
                kept.push(f);
            }
        }
        let today = Self::day_of(now);
        // Every file under the budget, oldest day first: (day, own, file).
        let mut all: Vec<(String, bool, PathBuf)> = kept
            .iter()
            .map(|f| (Self::file_day(&self.prefix, f), true, f.clone()))
            .collect();
        for p in &self.share_with {
            if p == &self.prefix {
                continue;
            }
            for f in self.files_of(p) {
                let day = Self::file_day(p, &f);
                all.push((day, false, f));
            }
        }
        all.sort_by(|a, b| a.0.cmp(&b.0));
        let mut total: i64 = all.iter().map(|(_, _, f)| Self::len(f)).sum();
        for (day, own, f) in all {
            if total <= self.max_total_bytes as i64 {
                break;
            }
            if st.path.as_ref() == Some(&f) || (!own && day == today) {
                continue;
            }
            total -= Self::len(&f);
            let _ = std::fs::remove_file(&f);
        }
    }

    fn len(f: &Path) -> i64 {
        std::fs::metadata(f).map(|m| m.len() as i64).unwrap_or(0)
    }

    /// Dart `recent(since)`: the lines of the last `since` (a record's
    /// continuation lines with it), oldest first; at most about 4 MiB, the
    /// newest kept.
    pub fn recent(&self, since: Duration) -> String {
        self.recent_with_max(since, 4 * 1024 * 1024)
    }

    /// Dart `recent(since, maxBytes: ...)`.
    pub fn recent_with_max(&self, since: Duration, max_bytes: usize) -> String {
        let from = (self.now)() - TimeDelta::from_std(since).unwrap_or(TimeDelta::MAX);
        let from_day = Self::day_of(from);
        let mut out: Vec<String> = Vec::new();
        let mut size = 0usize;
        let mut done = false;
        for f in self.files().into_iter().rev() {
            if done || Self::file_day(&self.prefix, &f) < from_day {
                break;
            }
            let Ok(bytes) = std::fs::read(&f) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            // Newest first; a record's continuation lines come before its head.
            let mut block: Vec<&str> = Vec::new();
            for l in text.lines().rev() {
                block.push(l);
                let Some(t) = log_line_time(l) else {
                    continue;
                };
                if t < from {
                    done = true;
                    break;
                }
                for b in &block {
                    size += b.chars().count() + 1;
                    out.push((*b).to_owned());
                }
                block.clear();
                if size >= max_bytes {
                    done = true;
                    break;
                }
            }
        }
        out.reverse();
        out.join("\n")
    }

    /// Dart `close()`.
    pub fn close(&self) {
        let mut st = self.state.lock();
        if let Some(f) = st.out.take() {
            let _ = f.sync_all();
        }
    }
}

/// Test-only shared lock for the process-wide logging state (the routing
/// listener, the early buffer and the root level are global). Compiled only
/// for the crate's unit tests; `diag_share`'s tests share it. Not part of
/// the public API.
#[cfg(test)]
pub(crate) mod test_support {
    use super::{Mutex, OnceLock};

    pub(crate) fn test_lock() -> &'static Mutex<()> {
        static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        TEST_LOCK.get_or_init(Mutex::default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const TOK: &str = "50989dda73c45a4710751f8aff4a1982";

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32, ms: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, s).single().unwrap()
            + TimeDelta::try_milliseconds(ms as i64).unwrap()
    }

    fn capture_records(
        f: impl Fn(&LogRecord) + Send + Sync + 'static,
    ) -> (Arc<Mutex<Vec<LogRecord>>>, LogSubscription) {
        let got = Arc::new(Mutex::new(Vec::new()));
        let got2 = got.clone();
        let sub = Logger::on_record(Arc::new(move |r: &LogRecord| {
            got2.lock().push(r.clone());
            f(r);
        }));
        (got, sub)
    }

    // -------------------------------------------------------------- levels

    #[test]
    fn levels_match_dart_names_values_and_order() {
        let names: Vec<&str> = Level::LEVELS.iter().map(|l| l.name()).collect();
        assert_eq!(
            names,
            vec![
                "FINEST", "FINER", "FINE", "CONFIG", "INFO", "WARNING", "SEVERE", "SHOUT"
            ]
        );
        assert_eq!(Level::Finest.value(), 300);
        assert_eq!(Level::Fine.value(), 500);
        assert_eq!(Level::Info.value(), 800);
        assert_eq!(Level::Warning.value(), 900);
        assert_eq!(Level::Severe.value(), 1000);
        assert_eq!(Level::Shout.value(), 1200);
        assert!(Level::Fine < Level::Info);
        assert!(Level::Severe < Level::Shout);
        assert_eq!(Level::All.value(), 0);
        assert_eq!(Level::Off.value(), 2000);
        assert!(!Level::LEVELS.contains(&Level::All));
        assert!(!Level::LEVELS.contains(&Level::Off));
    }

    #[test]
    fn level_names_parse_back() {
        for l in Level::LEVELS {
            assert_eq!(Level::from_name(l.name()), Some(l));
        }
        assert_eq!(Level::from_name("INFO"), Some(Level::Info));
        assert_eq!(Level::from_name("info"), None);
        assert_eq!(Level::from_name("ALL"), None);
        assert_eq!(Level::from_name("OFF"), None);
        assert_eq!(Level::from_name("LOUD"), None);
    }

    // ------------------------------------------------------------ redaction

    #[test]
    fn the_per_install_client_id_never_shows() {
        let id = "AbCdEfGhIjKlMnOpQrStUv";
        let hello = format!(r#"{{"proto":16,"secret":"","user":{{"name":"a"}},"client":"{id}"}}"#);
        let out = redact_log(&format!("bad hello: {hello}"));
        assert!(!out.contains(id));
        assert_eq!(
            redact_log(&format!("client={id} seq=3")),
            "client=*** seq=3"
        );
        assert!(!redact_log(&format!(r#"{{"clientId":"{id}"}}"#)).contains(id));
    }

    #[test]
    fn signed_urls_keep_scheme_host_path_and_parameter_names_only() {
        let out = redact_log(
            "GET https://upos-hz-mirrorakam.akamaized.net/a/b-30080.m4s?deadline=1791826934&upsig=0f61b79b&hdnts=exp~acl -> 403",
        );
        assert_eq!(
            out,
            "GET https://upos-hz-mirrorakam.akamaized.net/a/b-30080.m4s?deadline&upsig&hdnts=\u{2026} -> 403"
        );
        assert_eq!(
            redact_log("https://jf.example/Videos/1/stream?static=true&api_key=abc123"),
            "https://jf.example/Videos/1/stream?static&api_key=***"
        );
        assert_eq!(
            redact_log("http://user:pw@host/x#frag"),
            "http://***@host/x"
        );
    }

    #[test]
    fn an_invite_link_keeps_its_address_never_its_password() {
        assert_eq!(
            redact_log("link starsync://203.0.113.7:8080/?name=Bob&pw=hunter2"),
            "link starsync://203.0.113.7:8080/?name&pw=***"
        );
        assert_eq!(redact_log("pw=hunter2 port=1"), "pw=*** port=1");
    }

    #[test]
    fn member_tokens_in_server_paths() {
        assert_eq!(
            redact_log(&format!(
                "open http://1.2.3.4:8080/r/default/{TOK}/2/0/name"
            )),
            "open http://1.2.3.4:8080/r/default/***/2/0/name"
        );
        assert_eq!(
            redact_log(&format!("ws://h:1/r/default/{TOK}/source?q=7")),
            "ws://h:1/r/default/***/source?q=\u{2026}"
        );
        assert_eq!(
            redact_log(&format!("/m/default/{TOK}/file.mkv range=bytes=0-")),
            "/m/default/***/file.mkv range=bytes=0-"
        );
        assert_eq!(
            redact_log(&format!("POST /l/default/{TOK}")),
            "POST /l/default/***"
        );
        let edl = format!(
            "edl://!no_clip;%160%http://h/r/default/{TOK}/2/0/n;!new_stream;!no_clip;%160%http://h/r/default/{TOK}/2/1/n"
        );
        assert!(!redact_log(&edl).contains(TOK));
    }

    #[test]
    fn secret_values_by_name_pairs_json_quoted_headers_bearer() {
        assert_eq!(redact_log("api_key=abc123&x=1"), "api_key=***&x=1");
        assert_eq!(
            redact_log(&format!(
                r#"{{"token":"{TOK}","name":"bob","secret":"hunter2"}}"#
            )),
            r#"{"token":"***","name":"bob","secret":"***"}"#
        );
        let out = redact_log(r#"MediaBrowser Client="WT", Device="pc", Token="deadbeef""#);
        assert!(out.contains(r#"Token="***""#));
        assert_eq!(
            redact_log("headers: {Cookie: SESSDATA=abc; bili_jct=x}"),
            "headers: {Cookie: ***"
        );
        assert_eq!(
            redact_log("Authorization: Bearer abcdefgh12345678"),
            "Authorization: ***"
        );
        assert_eq!(
            redact_log("sent Bearer abcdefgh12345678 to it"),
            "sent Bearer *** to it"
        );
        assert_eq!(
            redact_log("password=pw1 hostKey=k1 X-Emby-Token=t1"),
            "password=*** hostKey=*** X-Emby-Token=***"
        );
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        let plain = "yt-dlp cookies: 5 for youtube.com; relay pull 3 failed: upstream HTTP 403; tokens: 2 members";
        assert_eq!(redact_log(plain), plain);
    }

    #[test]
    fn redaction_edge_cases() {
        assert_eq!(redact_log(""), "");
        // Non-hex path segments keep their spelling (the path-token rule
        // only cuts 32 hex characters).
        assert_eq!(
            redact_log("/r/default/not-hex/2/0/n"),
            "/r/default/not-hex/2/0/n"
        );
        // Basic credentials cut like Bearer ones.
        assert_eq!(
            redact_log("Basic dXNlcjpwYXNzd29yZA== here"),
            "Basic *** here"
        );
        // A word ending in "token" without a boundary stays.
        assert_eq!(redact_log("xToken=abcdefghij"), "xToken=abcdefghij");
        // passwd / refresh token / api key spellings and case-insensitivity.
        assert_eq!(redact_log("passwd=hunter2"), "passwd=***");
        assert_eq!(
            redact_log("refresh_token=abc123 access_token=def456"),
            "refresh_token=*** access_token=***"
        );
        assert_eq!(redact_log("API_KEY=xyz"), "API_KEY=***");
        assert_eq!(redact_log("Host_Key=v"), "Host_Key=***");
        // JSON with an escaped quote in the value.
        assert_eq!(
            redact_log(r#"{"password":"a\"b"} tail"#),
            r#"{"password":"***"} tail"#
        );
        // A URL with no query and no fragment stays whole.
        assert_eq!(redact_log("GET https://h/p"), "GET https://h/p");
        // An empty query collapses to "?".
        assert_eq!(redact_log("see http://h/p?& x"), "see http://h/p? x");
        // Parameter names longer than 40 characters are cut with an ellipsis.
        let long_name = "a".repeat(45);
        assert_eq!(
            redact_log(&format!("http://h/p?{long_name}=v")),
            format!("http://h/p?{}\u{2026}=\u{2026}", "a".repeat(40))
        );
        // wss URLs count too.
        assert_eq!(
            redact_log("wss://h/sync?secret=zzz"),
            "wss://h/sync?secret=***"
        );
    }

    #[test]
    fn log_url_cuts_the_query() {
        assert_eq!(
            log_url("https://cdn/v.m4s?token=abc&x=1"),
            "https://cdn/v.m4s?token&x=\u{2026}"
        );
    }

    // ----------------------------------------------------------- formatting

    #[test]
    fn format_log_line_redacts_the_error_and_stack_too() {
        let t = at(2026, 1, 2, 3, 4, 5, 6);
        let line = format_log_line(
            t,
            "WARNING",
            "relay",
            "read failed",
            Some("HttpException: upstream HTTP 403, uri = https://cdn/x.m4s?sig=abc"),
            None,
        );
        assert_eq!(
            line,
            "2026-01-02 03:04:05.006 WARNING relay: read failed\n  error: HttpException: upstream HTTP 403, uri = https://cdn/x.m4s?sig=\u{2026}"
        );
        assert_eq!(log_line_time(&line), Some(t));
    }

    #[test]
    fn format_log_line_appends_error_then_stack() {
        let line = format_log_line(
            at(2026, 10, 12, 18, 44, 27, 202),
            "SEVERE",
            "mpv",
            "died",
            Some("StateException: nope"),
            Some("#0      main (x.dart:1)\n#1     run (y.dart:2)   "),
        );
        assert_eq!(
            line,
            "2026-10-12 18:44:27.202 SEVERE mpv: died\n  error: StateException: nope\n#0      main (x.dart:1)\n#1     run (y.dart:2)"
        );
    }

    #[test]
    fn format_log_line_without_error_or_stack_is_one_line() {
        let line = format_log_line(
            at(2026, 1, 1, 0, 0, 0, 0),
            "INFO",
            "app",
            "up pw=hunter2",
            None,
            None,
        );
        assert_eq!(line, "2026-01-01 00:00:00.000 INFO app: up pw=***");
    }

    #[test]
    fn log_line_time_reads_heads_and_skips_continuations() {
        let head = "2026-10-12 18:44:27.202 INFO relay: started";
        assert_eq!(log_line_time(head), Some(at(2026, 10, 12, 18, 44, 27, 202)));
        assert_eq!(log_line_time("  continuation of it"), None);
        assert_eq!(log_line_time("garbage"), None);
        assert_eq!(log_line_time(""), None);
        // The trailing space is part of the pattern: a bare timestamp is not one.
        assert_eq!(log_line_time("2026-10-12 18:44:27.202"), None);
    }

    // ------------------------------------------------------------- throttle

    /// A clock the test can advance, as Dart's `now: () => now` closure
    /// over a mutable variable.
    fn mutable_clock(start: DateTime<Local>) -> (Arc<Mutex<DateTime<Local>>>, NowFn) {
        let cell = Arc::new(Mutex::new(start));
        let now_fn = {
            let cell = cell.clone();
            Arc::new(move || *cell.lock())
        };
        (cell, now_fn)
    }

    #[test]
    fn throttle_lets_a_burst_through_then_counts_what_it_dropped() {
        let (now, now_fn) = mutable_clock(at(2026, 1, 1, 0, 0, 0, 0));
        let mut t = LogThrottle::new(2, Duration::from_secs(10)).with_now(now_fn);
        assert_eq!(t.allow("a"), Some(String::new()));
        assert_eq!(t.allow("a"), Some(String::new()));
        assert_eq!(t.allow("a"), None);
        assert_eq!(t.allow("b"), Some(String::new()));
        let advanced = *now.lock() + TimeDelta::try_seconds(11).unwrap();
        *now.lock() = advanced;
        assert_eq!(t.allow("a"), Some("(1 more like this dropped) ".to_owned()));
        // A fresh window after the drop note: the counter starts over.
        assert_eq!(t.allow("a"), Some(String::new()));
    }

    #[test]
    fn throttle_evicts_oldest_key_past_500() {
        let (_now, now_fn) = mutable_clock(at(2026, 1, 1, 0, 0, 0, 0));
        let mut t = LogThrottle::new(1, Duration::from_secs(10)).with_now(now_fn);
        assert_eq!(t.allow("k0"), Some(String::new()));
        assert_eq!(t.allow("k0"), None, "burst spent");
        for i in 1..=500 {
            assert_eq!(t.allow(&format!("k{i}")), Some(String::new()));
        }
        // k0 was the oldest key and fell out of the map: its burst is back.
        assert_eq!(t.allow("k0"), Some(String::new()));
    }

    #[test]
    fn throttle_reports_several_dropped_lines() {
        let (now, now_fn) = mutable_clock(at(2026, 1, 1, 0, 0, 0, 0));
        let mut t = LogThrottle::new(1, Duration::from_secs(5)).with_now(now_fn);
        assert_eq!(t.allow("f"), Some(String::new()));
        assert_eq!(t.allow("f"), None);
        assert_eq!(t.allow("f"), None);
        assert_eq!(t.allow("f"), None);
        let advanced = *now.lock() + TimeDelta::try_seconds(6).unwrap();
        *now.lock() = advanced;
        assert_eq!(t.allow("f"), Some("(3 more like this dropped) ".to_owned()));
    }

    // ------------------------------------------------------------ log files

    fn logfiles_test_dir() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_owned();
        (dir, path)
    }

    fn spawn_file_at(dir: &str, name: &str, content: &str) {
        std::fs::write(Path::new(dir).join(name), content).unwrap();
    }

    #[test]
    fn logfiles_roll_by_size_and_day_prune_and_read_recent_lines() {
        let (_tmp, dir) = logfiles_test_dir();
        let (now, now_fn) = mutable_clock(at(2026, 10, 12, 10, 0, 0, 0));
        spawn_file_at(&dir, "app-2026-10-01.log", "old\n");
        spawn_file_at(&dir, "server-2026-10-01.log", "not ours\n");
        let f = Arc::new(
            LogFiles::new(&dir)
                .with_max_file_bytes(100)
                .with_max_total_bytes(1000)
                .with_now(now_fn.clone()),
        );
        f.open().unwrap();
        assert!(!Path::new(&dir).join("app-2026-10-01.log").exists());
        assert!(Path::new(&dir).join("server-2026-10-01.log").exists());
        let line = |m: &str, t: DateTime<Local>| format_log_line(t, "INFO", "t", m, None, None);
        let clock = *now.lock();
        f.write(&line(&"a".repeat(60), clock));
        f.write(&line("b", clock));
        assert!(f.current_path().unwrap().ends_with("app-2026-10-12.log"));
        f.write(&line("b2", clock));
        assert!(f.current_path().unwrap().ends_with("app-2026-10-12.1.log"));
        *now.lock() = at(2026, 10, 13, 9, 0, 0, 0);
        let clock2 = *now.lock();
        f.write(&line("c", clock2));
        f.write("  continuation of c");
        assert!(f.current_path().unwrap().ends_with("app-2026-10-13.log"));
        let recent = f.recent(Duration::from_secs(2 * 3600));
        assert_eq!(
            recent,
            format!("{}\n  continuation of c", line("c", *now.lock()))
        );
        assert!(
            f.recent(Duration::from_secs(2 * 86400))
                .split('\n')
                .next()
                .unwrap()
                .contains(&"a".repeat(60))
        );
        f.close();
        // Total cap: the oldest go first (the clock still reads the 13th).
        let small = LogFiles::new(&dir)
            .with_max_file_bytes(100)
            .with_max_total_bytes(150)
            .with_now(now_fn);
        small.open().unwrap();
        let names: Vec<String> = small
            .files()
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, vec!["app-2026-10-12.1.log", "app-2026-10-13.log"]);
        small.close();
    }

    #[test]
    fn logfiles_session_log_shares_the_budget_never_touching_another_todays_file() {
        let (_tmp, dir) = logfiles_test_dir();
        let now = at(2026, 10, 12, 10, 0, 0, 0);
        spawn_file_at(&dir, "session-2026-10-10.log", &"s".repeat(100));
        spawn_file_at(&dir, "session-2026-10-12.log", &"s".repeat(100));
        spawn_file_at(&dir, "app-2026-10-11.log", &"a".repeat(100));
        let f = LogFiles::new(&dir)
            .with_max_total_bytes(150)
            .with_share_with(vec!["session".to_owned()])
            .with_now(Arc::new(move || now));
        f.open().unwrap();
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_str().unwrap().to_owned())
            .collect();
        left.sort();
        assert_eq!(left, vec!["app-2026-10-12.log", "session-2026-10-12.log"]);
        f.close();
    }

    #[test]
    fn logfiles_prune_by_age_uses_keep_days() {
        let (_tmp, dir) = logfiles_test_dir();
        let now = at(2026, 10, 12, 10, 0, 0, 0);
        spawn_file_at(&dir, "app-2026-10-04.log", &"a".repeat(10));
        spawn_file_at(&dir, "app-2026-10-05.log", &"a".repeat(10));
        spawn_file_at(&dir, "app-2026-10-06.log", &"a".repeat(10));
        let f = LogFiles::new(&dir).with_now(Arc::new(move || now));
        f.open().unwrap();
        // cutoff = today - 7 days = 2026-10-05: files strictly older go; the cutoff day stays.
        assert!(!Path::new(&dir).join("app-2026-10-04.log").exists());
        assert!(Path::new(&dir).join("app-2026-10-05.log").exists());
        assert!(Path::new(&dir).join("app-2026-10-06.log").exists());
        f.close();
    }

    #[test]
    fn logfiles_write_swallows_errors_and_opens_on_demand() {
        let (_tmp, dir) = logfiles_test_dir();
        let now = at(2026, 10, 12, 10, 0, 0, 0);
        let f = LogFiles::new(&dir).with_now(Arc::new(move || now));
        // Writing before open() must not panic; the write itself rolls.
        f.write("first");
        assert!(f.current_path().unwrap().ends_with("app-2026-10-12.log"));
        f.write("second");
        f.close();
        let text = std::fs::read_to_string(Path::new(&dir).join("app-2026-10-12.log")).unwrap();
        assert_eq!(text, "first\nsecond\n");
    }

    #[test]
    fn logfiles_files_of_matches_only_this_prefix() {
        let (_tmp, dir) = logfiles_test_dir();
        let now = at(2026, 10, 12, 10, 0, 0, 0);
        spawn_file_at(&dir, "app-2026-10-11.log", "x\n");
        spawn_file_at(&dir, "app-2026-10-11.1.log", "x\n");
        spawn_file_at(&dir, "app-2026-10-12.log", "x\n");
        spawn_file_at(&dir, "session-2026-10-12.log", "x\n");
        spawn_file_at(&dir, "app-extra-2026-10-12.log", "x\n");
        spawn_file_at(&dir, "app-2026-13-99.log", "x\n");
        let f = LogFiles::new(&dir).with_now(Arc::new(move || now));
        let names: Vec<String> = f
            .files()
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "app-2026-10-11.log",
                "app-2026-10-11.1.log",
                "app-2026-10-12.log",
                "app-2026-13-99.log"
            ]
        );
        let session: Vec<String> = f
            .files_of("session")
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_owned())
            .collect();
        assert_eq!(session, vec!["session-2026-10-12.log"]);
        let missing_dir =
            LogFiles::new("/nonexistent/path/for/files_of").with_now(Arc::new(move || now));
        assert!(missing_dir.files().is_empty());
    }

    #[test]
    fn logfiles_recent_stops_at_old_records_and_keeps_continuations() {
        let (_tmp, dir) = logfiles_test_dir();
        let (now, now_fn) = mutable_clock(at(2026, 10, 12, 10, 0, 0, 0));
        let f = LogFiles::new(&dir)
            .with_max_file_bytes(1 << 20)
            .with_now(now_fn);
        f.open().unwrap();
        let clock = *now.lock();
        f.write(&format_log_line(clock, "INFO", "a", "early", None, None));
        f.write(&format_log_line(
            clock + TimeDelta::try_minutes(5).unwrap(),
            "INFO",
            "a",
            "later",
            None,
            None,
        ));
        f.write("  continuation of later");
        // Half an hour back: everything, oldest first.
        let recent = f.recent(Duration::from_secs(1800));
        assert_eq!(recent.lines().count(), 3);
        assert!(recent.lines().next().unwrap().contains("early"));
        assert!(recent.lines().last().unwrap().contains("continuation"));
        // The clock moves on; a 15-minute window keeps the "later" record
        // and its continuation, and drops the older head with its own lines.
        let advanced = *now.lock() + TimeDelta::try_minutes(20).unwrap();
        *now.lock() = advanced;
        let from_later = f.recent(Duration::from_secs(900));
        assert_eq!(from_later.lines().count(), 2);
        assert!(from_later.contains("later"));
        assert!(!from_later.contains("early"));
        // Older than everything: nothing.
        let later = at(2026, 10, 12, 12, 0, 0, 0);
        let f2 = LogFiles::new(&dir).with_now(Arc::new(move || later));
        assert_eq!(f2.recent(Duration::from_secs(60)), "");
        f.close();
    }

    // --------------------------------------------- logger + global routing

    #[test]
    fn root_level_filters_records_and_listeners_receive_names() {
        let _serial = test_support::test_lock().lock();
        let g = global();
        *g.level.write() = Level::Info;
        let (got, sub) = capture_records(|_| {});
        Logger::new("relay").fine("not now");
        Logger::new("relay").warning("careful");
        Logger::new("relay").log_with(Level::Severe, "boom", Some("the error".to_owned()), None);
        {
            let got = got.lock();
            let ours: Vec<_> = got.iter().filter(|r| r.logger == "relay").collect();
            assert_eq!(ours.len(), 2);
            assert_eq!(ours[0].level, Level::Warning);
            assert_eq!(ours[0].logger, "relay");
            assert_eq!(ours[0].message, "careful");
            assert_eq!(ours[1].level, Level::Severe);
            assert_eq!(ours[1].error.as_deref(), Some("the error"));
        }
        sub.cancel();
        Logger::new("relay").info("after cancel");
        assert_eq!(got.lock().iter().filter(|r| r.logger == "relay").count(), 2);
        *g.level.write() = Level::Info;
        assert!(Logger::is_loggable(Level::Warning));
        assert!(!Logger::is_loggable(Level::Fine));
        assert_eq!(Logger::root_level(), Level::Info);
    }

    #[test]
    fn relog_line_replays_at_the_lines_level_and_logger() {
        let _serial = test_support::test_lock().lock();
        *global().level.write() = Level::Info;
        let (got, sub) = capture_records(|_| {});
        relog_line("server", "WARNING relay: pull failed api_key=k");
        relog_line("server", "SEVERE mpv: died");
        relog_line("server", "not a record line");
        relog_line("server", "LOUD relay: no such level");
        {
            let got_ref = got.lock();
            let got: Vec<_> = got_ref
                .iter()
                .filter(|r| r.logger.starts_with("server"))
                .cloned()
                .collect();
            assert_eq!(got.len(), 4);
            assert_eq!(got[0].logger, "server.relay");
            assert_eq!(got[0].level, Level::Warning);
            // The record carries the raw remainder; the routing formatter
            // redacts it when the line is written.
            assert_eq!(got[0].message, "pull failed api_key=k");
            assert!(
                format_log_line(
                    got[0].time,
                    "WARNING",
                    &got[0].logger,
                    &got[0].message,
                    None,
                    None
                )
                .ends_with("WARNING server.relay: pull failed api_key=***")
            );
            assert_eq!(got[1].logger, "server.mpv");
            assert_eq!(got[1].level, Level::Severe);
            assert_eq!(got[1].message, "died");
            assert_eq!(got[2].logger, "server");
            assert_eq!(got[2].level, Level::Info);
            assert_eq!(got[2].message, "not a record line");
            assert_eq!(got[3].logger, "server");
            assert_eq!(got[3].level, Level::Info);
            assert_eq!(got[3].message, "LOUD relay: no such level");
        }
        sub.cancel();
    }

    #[test]
    fn init_logging_routes_records_through_format_and_redaction() {
        let _serial = test_support::test_lock().lock();
        let g = global();
        *g.level.write() = Level::Info;
        *g.console.write() = false;
        *g.files.write() = None;
        g.early.lock().clear();
        init_logging(Level::Info, false);
        let (_tmp, dir) = logfiles_test_dir();
        Logger::new("relay").info("hello api_key=abc");
        // No files yet: the line waits in the early buffer.
        assert!(log_files().is_none());
        assert!(
            g.early
                .lock()
                .iter()
                .any(|l| l.contains("INFO relay: hello api_key=***")),
            "our line is queued in the early buffer"
        );
        let f = start_log_files(&dir).expect("log files open");
        assert!(log_files().is_some());
        // The early line went in first, redacted.
        let recent = f.recent(Duration::from_secs(60));
        assert!(
            recent.contains("INFO relay: hello api_key=***"),
            "got: {recent}"
        );
        // Later records go straight to the file.
        Logger::new("relay").warning("second pw=hunter2");
        let recent = f.recent(Duration::from_secs(60));
        assert!(
            recent.contains("WARNING relay: second pw=***"),
            "got: {recent}"
        );
        // Safe to call again: only level/console change, files stay.
        init_logging(Level::Warning, false);
        assert!(log_files().is_some());
        assert_eq!(Logger::root_level(), Level::Warning);
        // Reset for any later test.
        *g.level.write() = Level::Info;
        *g.files.write() = None;
        f.close();
    }

    #[test]
    fn log_writer_drains_redacted_records_in_order_without_waiting_for_disk() {
        let _serial = test_support::test_lock().lock();
        let g = global();
        *g.files.write() = None;
        g.early.lock().clear();
        init_logging(Level::Info, false);
        let (_tmp, dir) = logfiles_test_dir();
        let files = start_log_files(&dir).unwrap();
        let writer = start_log_writer().unwrap();
        assert!(start_log_writer().is_none());

        // Simulate a stalled file write. A normal producer should still
        // finish enqueueing both lines while the file lock is held.
        let stalled = files.state.lock();
        let (tx, rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            let logger = Logger::new("async-test");
            logger.info("first api_key=fixture-secret");
            logger.warning("second pw=fixture-secret");
            let _ = tx.send(());
        });
        let result = rx.recv_timeout(Duration::from_secs(3));
        drop(stalled);
        producer.join().unwrap();
        drop(writer);
        Logger::new("async-test").info("third");
        let recent = files.recent(Duration::from_secs(60));
        *g.files.write() = None;
        files.close();
        assert!(result.is_ok());
        let first = recent.find("async-test: first api_key=***").unwrap();
        let second = recent.find("async-test: second pw=***").unwrap();
        let third = recent.find("async-test: third").unwrap();
        assert!(first < second && second < third);
        assert!(!recent.contains("fixture-secret"));
    }

    #[test]
    fn start_log_files_survives_an_unwritable_folder() {
        let _serial = test_support::test_lock().lock();
        let g = global();
        *g.console.write() = false;
        *g.files.write() = None;
        g.early.lock().clear();
        // A path whose parent is a regular file: create_dir_all fails.
        let file_parent = tempfile::tempdir().unwrap();
        let blocker = file_parent.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let bad = blocker.join("logs");
        assert!(start_log_files_with(bad.to_str().unwrap(), "app").is_none());
        assert!(log_files().is_none());
        // The early buffer was dropped with the folder.
        assert!(g.early.lock().is_empty());
        *g.files.write() = None;
    }

    #[test]
    fn write_log_line_queues_early_lines_up_to_the_cap() {
        let _serial = test_support::test_lock().lock();
        let g = global();
        *g.console.write() = false;
        *g.files.write() = None;
        g.early.lock().clear();
        for i in 0..EARLY_MAX + 10 {
            write_log_line(&format!("early-test-line-{i}"));
        }
        let early_guard = g.early.lock();
        // Other tests may log concurrently, so assert the global cap and
        // that our lines made it in as a prefix in order.
        assert_eq!(early_guard.len(), EARLY_MAX);
        let early: Vec<_> = early_guard
            .iter()
            .filter(|l| l.starts_with("early-test-line-"))
            .cloned()
            .collect();
        assert!(
            early.len() >= EARLY_MAX - 20,
            "our lines kept: {}",
            early.len()
        );
        assert_eq!(early[0], "early-test-line-0");
        let last: usize = early
            .last()
            .unwrap()
            .trim_start_matches("early-test-line-")
            .parse()
            .unwrap();
        assert_eq!(last, early.len() - 1);
        drop(early_guard);
        g.early.lock().clear();
    }

    #[test]
    fn session_log_prefix_matches_dart() {
        assert_eq!(SESSION_LOG_PREFIX, "session");
    }

    #[test]
    fn create_logger_and_names() {
        let l = create_logger("relay");
        assert_eq!(l.name(), "relay");
        assert_eq!(Logger::root().name(), "");
        let child = Logger::new(format!("{}.{}", "server", "relay"));
        assert_eq!(child.name(), "server.relay");
    }
}
