//! Diagnostics: the in-memory recent-log ring behind Settings →
//! Help & about → Copy diagnostics, and the redaction every line
//! goes through — a port of core `logging.dart`'s `redactLog`
//! (logging.dart:142-172): URLs cut to their query parameter names
//! (user:password@ and fragments gone), member tokens in
//! `/r/ /m/ /j/ /a/ /i/ /l/` paths starred, and the values of
//! passwords/tokens/API keys/cookies/auth headers/client ids
//! replaced wherever they appear as `name=value`, `"name":"value"`,
//! `Name="value"`, `Name: value` (headers, to end of line) or
//! Bearer/Basic credentials. Implemented as byte scanners (no regex
//! dependency), ASCII case-insensitive like the Dart patterns.

use std::collections::VecDeque;
use std::sync::Arc;

/// Secret parameter names (logging.dart `_secretNames`), longest
/// first so e.g. `client_secret` wins over `client`.
const SECRET_NAMES: [&[u8]; 30] = [
    b"x-mediabrowser-token",
    b"x-emby-authorization",
    b"x-emby-token",
    b"authorization",
    b"access_token",
    b"accesstoken",
    b"refresh_token",
    b"refreshtoken",
    b"client_secret",
    b"clientsecret",
    b"set-cookie",
    b"auth_token",
    b"authtoken",
    b"password",
    b"passwd",
    b"secret",
    b"host_key",
    b"hostkey",
    b"sessdata",
    b"bili_jct",
    b"client_id",
    b"clientid",
    b"api_key",
    b"apikey",
    b"id_token",
    b"idtoken",
    b"cookie",
    b"token",
    b"client",
    b"pw",
];

const HEADER_NAMES: [&[u8]; 6] = [
    b"authorization",
    b"cookie",
    b"set-cookie",
    b"x-emby-authorization",
    b"x-emby-token",
    b"x-mediabrowser-token",
];

/// All patterns start with a lowercase ASCII letter. Check the
/// boundary once before trying the ordered, case-insensitive matches.
fn name_at<'a>(bytes: &[u8], at: usize, names: &[&'a [u8]]) -> Option<&'a [u8]> {
    let first = bytes.get(at)?.to_ascii_lowercase();
    if !first.is_ascii_lowercase() || !boundary(bytes, at) {
        return None;
    }
    names.iter().copied().find(|name| {
        first == name[0] && bytes.get(at..at + name.len()).is_some_and(|part| part.eq_ignore_ascii_case(name))
    })
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn boundary(bytes: &[u8], at: usize) -> bool {
    at == 0 || !is_word(bytes[at - 1])
}

/// The secret name starting at [at] on a word boundary, if any
/// (longest match, like the regex alternation's intent).
fn secret_name_at(bytes: &[u8], at: usize) -> Option<&'static [u8]> {
    name_at(bytes, at, &SECRET_NAMES)
}

fn header_name_at(bytes: &[u8], at: usize) -> Option<&'static [u8]> {
    name_at(bytes, at, &HEADER_NAMES)
}

fn skip_ws(bytes: &[u8], mut at: usize) -> usize {
    while at < bytes.len() && (bytes[at] == b' ' || bytes[at] == b'\t') {
        at += 1;
    }
    at
}

/// Dart `_redactUrl`: userinfo starred, fragment cut, query cut to
/// parameter names (each capped at 40 chars + '…'), values gone.
fn redact_url(url: &str) -> String {
    let bytes = url.as_bytes();
    let scheme_end = url.find("://").map(|i| i + 3).unwrap_or(0);
    // Userinfo: scheme://<stuff>@ with no '/' before the '@'.
    let mut head_end = scheme_end;
    let mut i = scheme_end;
    while i < bytes.len() && bytes[i] != b'/' && bytes[i] != b'@' && bytes[i] != b'?' && bytes[i] != b'#' {
        i += 1;
    }
    let mut out = String::new();
    if i < bytes.len() && bytes[i] == b'@' {
        out.push_str(&url[..scheme_end]);
        out.push_str("***@");
        head_end = i + 1;
    } else {
        out.push_str(&url[..scheme_end]);
    }
    let rest = &url[head_end..];
    let rest = match rest.find('#') {
        Some(hash) => &rest[..hash],
        None => rest,
    };
    match rest.find('?') {
        None => out.push_str(rest),
        Some(q) => {
            out.push_str(&rest[..q]);
            out.push('?');
            let names: Vec<String> = rest[q + 1..]
                .split('&')
                .map(|pair| pair.split('=').next().unwrap_or(""))
                .filter(|name| !name.is_empty())
                .map(|name| {
                    if name.chars().count() > 40 {
                        format!("{}…", name.chars().take(40).collect::<String>())
                    } else {
                        name.to_owned()
                    }
                })
                .collect();
            if !names.is_empty() {
                out.push_str(&names.join("&"));
                out.push_str("=…");
            }
        }
    }
    out
}

/// Dart `redactLog` (logging.dart:142-152), step for step.
pub fn redact_log(s: &str) -> String {
    // Skip passes only when a required delimiter is absent. Check
    // the result of the previous pass to preserve the original order.
    let mut out = if s.contains("://") { redact_urls(s) } else { s.to_owned() };
    if out.contains('/') {
        out = redact_path_tokens(&out);
    }
    if out.contains(':') {
        if out.contains('"') {
            out = redact_json_secrets(&out);
        }
        out = redact_header_secrets(&out);
    }
    if out.contains('=') {
        if out.contains('"') {
            out = redact_pair_secrets(&out, true);
        }
        out = redact_pair_secrets(&out, false);
    }
    if out.contains(['b', 'B']) {
        out = redact_bearer(&out);
    }
    out
}

/// Replace every literal secret (len >= 4) with `***` — the app's
/// own belt-and-braces on top of the name rules (a password that
/// happens to ride a bare value still goes).
pub fn scrub_secrets(text: &str, secrets: &[String]) -> String {
    scrub_owned(text.to_owned(), secrets)
}

fn scrub_owned(mut out: String, secrets: &[String]) -> String {
    for secret in secrets {
        if secret.len() >= 4 && out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "***");
        }
    }
    out
}

// The scanners advance by byte but only split at ASCII delimiters or
// string ends. Copy unchanged UTF-8 spans once per match rather than
// appending every individual character on every pass.
fn redact_urls(s: &str) -> String {
    let bytes = s.as_bytes();
    let schemes: [&[u8]; 5] = [b"https://", b"http://", b"wss://", b"ws://", b"starsync://"];
    let mut out = String::with_capacity(s.len());
    let mut unchanged = 0;
    let mut i = 0;
    while i < bytes.len() {
        if let Some(scheme) = name_at(bytes, i, &schemes) {
            let mut end = i + scheme.len();
            while end < bytes.len() && !matches!(bytes[end], b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'<' | b'>') {
                end += 1;
            }
            out.push_str(&s[unchanged..i]);
            out.push_str(&redact_url(&s[i..end]));
            unchanged = end;
            i = end;
        } else {
            i += 1;
        }
    }
    out.push_str(&s[unchanged..]);
    out
}

/// `/[rmjail]/<seg>/<32 hex>` -> seg prefix kept, token starred.
fn redact_path_tokens(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut unchanged = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/'
            && i + 2 < bytes.len()
            && matches!(bytes[i + 1], b'r' | b'm' | b'j' | b'a' | b'i' | b'l')
            && bytes[i + 2] == b'/'
        {
            // Segment up to the next '/'.
            let seg_start = i + 3;
            let mut seg_end = seg_start;
            while seg_end < bytes.len() && bytes[seg_end] != b'/' {
                seg_end += 1;
            }
            let tok_start = seg_end + 1;
            let tok_end = (tok_start + 32).min(bytes.len());
            let is_token = seg_end < bytes.len()
                && tok_end == tok_start + 32
                && bytes[tok_start..tok_end].iter().all(|b| b.is_ascii_hexdigit())
                && (tok_end == bytes.len() || !bytes[tok_end].is_ascii_alphanumeric());
            if is_token {
                out.push_str(&s[unchanged..tok_start]);
                out.push_str("***");
                i = tok_end;
                unchanged = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&s[unchanged..]);
    out
}

/// `"name" : "value"` -> `"name":"***"` (name case preserved).
fn redact_json_secrets(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut unchanged = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if let Some(name) = secret_name_at(bytes, i + 1) {
                let name_end = i + 1 + name.len();
                if name_end < bytes.len() && bytes[name_end] == b'"' {
                    let mut j = skip_ws(bytes, name_end + 1);
                    if j < bytes.len() && bytes[j] == b':' {
                        j = skip_ws(bytes, j + 1);
                        if j < bytes.len() && bytes[j] == b'"' {
                            // Value: quoted with backslash escapes.
                            let mut k = j + 1;
                            while k < bytes.len() {
                                if bytes[k] == b'\\' {
                                    k += 2;
                                    continue;
                                }
                                if bytes[k] == b'"' {
                                    break;
                                }
                                k += 1;
                            }
                            if k < bytes.len() {
                                out.push_str(&s[unchanged..name_end + 1]);
                                out.push_str(":\"***\"");
                                i = k + 1;
                                unchanged = i;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out.push_str(&s[unchanged..]);
    out
}

/// `Authorization: <rest of line>` -> `Authorization: ***`.
fn redact_header_secrets(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut unchanged = 0;
    let mut i = 0;
    while i < bytes.len() {
        if let Some(name) = header_name_at(bytes, i) {
            let name_end = i + name.len();
            let j = skip_ws(bytes, name_end);
            if j < bytes.len() && bytes[j] == b':' {
                out.push_str(&s[unchanged..name_end]);
                out.push_str(": ***");
                // Runs to the end of the line.
                let mut k = j + 1;
                while k < bytes.len() && bytes[k] != b'\n' {
                    k += 1;
                }
                i = k;
                unchanged = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&s[unchanged..]);
    out
}

/// `name="value"` (quoted) or `name=value` (pair) -> starred value.
fn redact_pair_secrets(s: &str, quoted: bool) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut unchanged = 0;
    let mut i = 0;
    while i < bytes.len() {
        if let Some(name) = secret_name_at(bytes, i) {
            let name_end = i + name.len();
            let j = skip_ws(bytes, name_end);
            if j < bytes.len() && bytes[j] == b'=' {
                let v = skip_ws(bytes, j + 1);
                if quoted {
                    if v < bytes.len() && bytes[v] == b'"' {
                        if let Some(close) = bytes[v + 1..].iter().position(|b| *b == b'"') {
                            out.push_str(&s[unchanged..name_end]);
                            out.push_str("=\"***\"");
                            i = v + 1 + close + 1;
                            unchanged = i;
                            continue;
                        }
                    }
                } else if v < bytes.len() && bytes[v] == b'"' {
                    // Quoted values are the previous step's; copy through.
                } else {
                    let mut k = v;
                    while k < bytes.len()
                        && !matches!(bytes[k], b'&' | b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b',' | b';' | b')' | b'}' | b']')
                    {
                        k += 1;
                    }
                    if k > v {
                        out.push_str(&s[unchanged..name_end]);
                        out.push_str("=***");
                        i = k;
                        unchanged = i;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out.push_str(&s[unchanged..]);
    out
}

/// `Bearer <token>` / `Basic <token>` -> `Bearer ***`.
fn redact_bearer(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut unchanged = 0;
    let mut i = 0;
    while i < bytes.len() {
        if let Some(scheme) = name_at(bytes, i, &[b"bearer", b"basic"]) {
            let name_end = i + scheme.len();
            let j = skip_ws(bytes, name_end);
            if j > name_end {
                let mut k = j;
                while k < bytes.len()
                    && (bytes[k].is_ascii_alphanumeric() || matches!(bytes[k], b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-'))
                {
                    k += 1;
                }
                if k - j >= 8 {
                    out.push_str(&s[unchanged..name_end]);
                    out.push_str(" ***");
                    i = k;
                    unchanged = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&s[unchanged..]);
    out
}

/// The recent-log ring: at most [`DiagRing::MAX_LINES`] lines and
/// [`DiagRing::MAX_BYTES`] bytes, oldest evicted first. Lines are
/// redacted on the way in (`redact_log` + the caller's secrets).
#[derive(Debug, Default)]
pub struct DiagRing {
    lines: VecDeque<String>,
    bytes: usize,
}

impl DiagRing {
    pub const MAX_LINES: usize = 200;
    pub const MAX_BYTES: usize = 64 * 1024;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, line: &str, secrets: &[String]) -> String {
        let clean = scrub_owned(redact_log(line), secrets);
        let clean = clean.trim_end_matches(['\n', '\r']).to_owned();
        self.bytes += clean.len() + 1;
        self.lines.push_back(clean.clone());
        while self.lines.len() > Self::MAX_LINES || self.bytes > Self::MAX_BYTES {
            match self.lines.pop_front() {
                Some(old) => self.bytes = self.bytes.saturating_sub(old.len() + 1),
                None => break,
            }
        }
        clean
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        for line in &self.lines {
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

// -- on-disk log file ----------------------------------------------------

/// The app's own log file (`<data dir>/logs/starsync.log`): every
/// ring line is appended (already redacted). Simple rotation vs
/// Dart's day+size rotating files (`LogFiles`, logging.dart): past
/// 1 MiB the file rotates to `starsync.log.1` and starts fresh —
/// bounded, no date handling (flagged deviation; Dart keeps 7 days
/// / 100 MiB across day files).
#[derive(Debug)]
pub struct DiagFile {
    path: Option<std::path::PathBuf>,
    output: Option<std::fs::File>,
    size: u64,
}

/// Rotate past this size.
pub const DIAG_FILE_MAX_BYTES: u64 = 1024 * 1024;

impl DiagFile {
    pub fn none() -> Self {
        Self { path: None, output: None, size: 0 }
    }

    /// Open (creating the parent dir); failures leave logging to
    /// the ring/console only, like Dart's `startLogFiles` fallback.
    pub fn open(path: std::path::PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Self { path: Some(path), output: None, size }
    }

    pub fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    /// Append one clean line; rotates first past the cap. Errors
    /// are swallowed (a full disk must not take the app down).
    pub fn write_line(&mut self, line: &str) {
        let Some(path) = self.path.as_deref() else { return };
        if self.size > DIAG_FILE_MAX_BYTES {
            self.output = None;
            let rotated = rotated_path(path);
            let _ = std::fs::remove_file(&rotated);
            if std::fs::rename(path, &rotated).is_ok() {
                self.size = 0;
            }
        }
        use std::io::Write as _;
        let mut text = String::with_capacity(line.len() + 1);
        text.push_str(line);
        text.push('\n');
        if self.output.is_none() {
            self.output = std::fs::OpenOptions::new().create(true).append(true).open(path).ok();
        }
        if let Some(file) = &mut self.output {
            if file.write_all(text.as_bytes()).is_ok() {
                self.size += text.len() as u64;
            } else {
                self.output = None;
            }
        }
    }

    /// The last `max_bytes` of the file (bounded read from the
    /// tail; lossy UTF-8). Empty when there is no file.
    pub fn tail(&self, max_bytes: usize) -> String {
        let Some(path) = &self.path else { return String::new() };
        let Ok(mut file) = std::fs::File::open(path) else { return String::new() };
        use std::io::{Read as _, Seek as _, SeekFrom};
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len > max_bytes as u64 {
            let _ = file.seek(SeekFrom::End(-(max_bytes as i64)));
        }
        let mut bytes = Vec::new();
        let _ = file.take(max_bytes as u64).read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn rotated_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    std::path::PathBuf::from(name)
}

// -- session-log upload (DiagUploader) -----------------------------------

/// One log record of this member (Dart `DiagLine`,
/// diag_share.dart:19-41): `t` epoch ms (local clock while it
/// waits, the server's on the wire), level name, logger, redacted
/// message.
#[derive(Debug, Clone, PartialEq)]
pub struct DiagLine {
    pub t_ms: i64,
    pub level: String,
    pub logger: String,
    pub message: String,
}

impl DiagLine {
    /// Roughly its bytes in a batch.
    pub fn size(&self) -> usize {
        self.message.len() + self.logger.len() + self.level.len() + 32
    }

    fn to_json(&self, offset_ms: i64) -> serde_json::Value {
        serde_json::json!({
            "t": self.t_ms + offset_ms,
            "l": self.level,
            "n": self.logger,
            "m": self.message,
        })
    }
}

/// A "Mark a problem" (Dart `DiagMark`).
#[derive(Debug, Clone, PartialEq)]
pub struct DiagMark {
    pub t_ms: i64,
    pub note: String,
}

impl DiagMark {
    fn to_json(&self, offset_ms: i64) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("t".to_owned(), serde_json::json!(self.t_ms + offset_ms));
        if !self.note.is_empty() {
            map.insert("note".to_owned(), serde_json::json!(self.note));
        }
        serde_json::Value::Object(map)
    }
}

/// Where batches go: the server's base URL (`http://host:port`),
/// this member's token, and the server's clock minus the local one.
#[derive(Debug, Clone, PartialEq)]
pub struct DiagTarget {
    pub base: String,
    pub token: String,
    pub offset_ms: i64,
}

impl DiagTarget {
    pub fn post_url(&self) -> String {
        format!("{}/l/default/{}", self.base.trim_end_matches('/'), self.token)
    }
}

/// Gzip of the batch JSON (PROTOCOL "Diagnostics").
pub fn gzip_batch(value: &serde_json::Value) -> Vec<u8> {
    use std::io::Write as _;
    let text = value.to_string();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = encoder.write_all(text.as_bytes());
    encoder.finish().unwrap_or_default()
}

/// Gunzip a captured batch (tests).
pub fn gunzip_batch(bytes: &[u8]) -> String {
    use std::io::Read as _;
    let mut decoder = flate2::read::GzDecoder::new(bytes);
    let mut out = String::new();
    let _ = decoder.take(4 * 1024 * 1024).read_to_string(&mut out);
    out
}

/// The app's side of diagnostics sharing (Dart `DiagUploader`,
/// diag_share.dart:171-420): lines wait (buffer-capped, oldest
/// dropped+counted) while in a session and go out every 10 s and
/// on leave; with sharing off nothing is kept but one batch saying
/// so per connection; problem marks go either way.
#[derive(Debug)]
pub struct DiagUploader {
    version: String,
    lines: std::collections::VecDeque<DiagLine>,
    size: usize,
    dropped: i64,
    marks: Vec<DiagMark>,
    share: bool,
    told_off: Option<String>,
    last_attempt_ms: Option<i64>,
}

impl DiagUploader {
    pub fn new(version: String) -> Self {
        Self {
            version,
            lines: std::collections::VecDeque::new(),
            size: 0,
            dropped: 0,
            marks: Vec::new(),
            share: true,
            told_off: None,
            last_attempt_ms: None,
        }
    }

    pub fn pending(&self) -> usize {
        self.lines.len()
    }

    pub fn share(&self) -> bool {
        self.share
    }

    /// Share the log lines (Settings); off drops what waits
    /// (Dart's `share` setter).
    pub fn set_share(&mut self, on: bool) {
        if on == self.share {
            return;
        }
        self.share = on;
        if !on {
            self.lines.clear();
            self.size = 0;
            self.dropped = 0;
        }
        self.told_off = None;
    }

    /// Keep [line] (local clock) for the next batch. With sharing
    /// off nothing is kept (Dart `_onRecord`'s gate).
    pub fn add_line(&mut self, line: DiagLine) {
        if !self.share {
            return;
        }
        self.size += line.size();
        self.lines.push_back(line);
        self.trim();
    }

    fn trim(&mut self) {
        while self.size > starsync_core::constants::DIAG_BUFFER_BYTES as usize && !self.lines.is_empty() {
            let old = self.lines.pop_front().expect("non-empty");
            self.size = self.size.saturating_sub(old.size());
            self.dropped += 1;
        }
    }

    /// A final batch can still reach the old room, but a failed upload
    /// must never retry the user's notes in a different room.
    pub fn end_session_marks(&mut self, inflight: Option<&mut PendingBatch>) {
        self.marks.clear();
        if let Some(batch) = inflight {
            batch.marks = Arc::default();
        }
    }

    /// "Mark a problem": clean the note (one line, cut to 200 chars,
    /// control runs to spaces — Dart `markProblem`) and queue it.
    /// Returns the cleaned note.
    pub fn mark_problem(&mut self, note: &str, now_ms: i64) -> String {
        let mut clean = String::with_capacity(note.len());
        let mut last_was_space = false;
        for ch in note.chars() {
            let ch = if (ch as u32) < 0x20 || (ch as u32) == 0x7f { ' ' } else { ch };
            if ch == ' ' && last_was_space {
                continue;
            }
            last_was_space = ch == ' ';
            clean.push(ch);
        }
        let clean = clean.trim().to_owned();
        let clean: String = clean.chars().take(starsync_core::constants::MAX_PROBLEM_NOTE_LENGTH as usize).collect();
        self.marks.push(DiagMark { t_ms: now_ms, note: redact_log(&clean) });
        clean
    }

    /// Whether a flush is due: the interval has passed, or `force`
    /// (a fresh mark or the leave flush makes it due at once).
    pub fn flush_due(&self, now_ms: i64, force: bool) -> bool {
        if force {
            return true;
        }
        match self.last_attempt_ms {
            Some(last) => now_ms - last >= starsync_core::constants::DIAG_INTERVAL_SECS * 1000,
            None => true,
        }
    }

    /// The ticker: sends when the interval has passed (or `force`).
    /// Synchronous seam (tests + the stub-server test); production
    /// polling uses `take_batch`/`settle_batch` on the worker thread
    /// path instead (see `DiagWorker`).
    pub fn tick(
        &mut self,
        now_ms: i64,
        force: bool,
        target: Option<&DiagTarget>,
        poster: &mut dyn FnMut(&str, &[u8]) -> bool,
    ) -> bool {
        if !self.flush_due(now_ms, force) {
            return false;
        }
        self.flush(now_ms, target, poster)
    }

    /// Take the next batch to send (Dart `flush`'s first step):
    /// lines/marks/dropped leave the queue into the returned
    /// [`PendingBatch`]; `settle_batch` puts them back on refusal.
    /// `None` when nothing waits (with sharing off: already told
    /// this token off and no marks). Stamps the attempt time.
    pub fn take_batch(&mut self, now_ms: i64, target: &DiagTarget) -> Option<PendingBatch> {
        self.last_attempt_ms = Some(now_ms);
        if !self.share {
            if self.told_off.as_deref() == Some(target.token.as_str()) && self.marks.is_empty() {
                return None;
            }
            let marks: Vec<DiagMark> = std::mem::take(&mut self.marks);
            return Some(PendingBatch {
                url: target.post_url(),
                offset_ms: target.offset_ms,
                version: self.version.clone(),
                lines: Arc::default(),
                dropped: 0,
                marks: Arc::new(marks),
                share_off: true,
                token: target.token.clone(),
            });
        }
        if self.lines.is_empty() && self.marks.is_empty() && self.dropped == 0 {
            return None;
        }
        let mut taken: Vec<DiagLine> = Vec::new();
        let mut bytes = 0usize;
        while let Some(first) = self.lines.front() {
            if !taken.is_empty() && bytes + first.size() > starsync_core::constants::DIAG_BATCH_BYTES as usize {
                break;
            }
            let line = self.lines.pop_front().expect("front checked");
            bytes += line.size();
            taken.push(line);
        }
        self.size = self.size.saturating_sub(bytes);
        let dropped = self.dropped;
        self.dropped = 0;
        let marks: Vec<DiagMark> = std::mem::take(&mut self.marks);
        Some(PendingBatch {
            url: target.post_url(),
            offset_ms: target.offset_ms,
            version: self.version.clone(),
            lines: Arc::new(taken),
            dropped,
            marks: Arc::new(marks),
            share_off: false,
            token: target.token.clone(),
        })
    }

    /// Land a taken batch's outcome: accepted (204/200/413 poster
    /// contract) drops it — with sharing off, records the tell-off;
    /// refused puts lines/marks/dropped back at the front in order
    /// (the buffer cap applies again), like Dart's kept batch.
    /// Returns whether the batch was accepted.
    pub fn settle_batch(&mut self, pending: PendingBatch, ok: bool) -> bool {
        if pending.share_off {
            if ok {
                self.told_off = Some(pending.token.clone());
            } else {
                let mut restored = Arc::unwrap_or_clone(pending.marks);
                restored.extend(self.marks.drain(..));
                self.marks = restored;
            }
            return ok;
        }
        if ok {
            return true;
        }
        for line in Arc::unwrap_or_clone(pending.lines).into_iter().rev() {
            self.size += line.size();
            self.lines.push_front(line);
        }
        self.dropped += pending.dropped;
        let mut restored = Arc::unwrap_or_clone(pending.marks);
        restored.extend(self.marks.drain(..));
        self.marks = restored;
        self.trim();
        false
    }

    /// Send what waits (Dart `flush`), synchronously through
    /// `poster`: a few batches at most; the rest goes next time.
    /// True when the server took all of it (or there was nothing
    /// to send).
    pub fn flush(
        &mut self,
        now_ms: i64,
        target: Option<&DiagTarget>,
        poster: &mut dyn FnMut(&str, &[u8]) -> bool,
    ) -> bool {
        let Some(target) = target else { return false };
        // A few batches at most per flush; the rest goes next time.
        for _ in 0..8 {
            let Some(pending) = self.take_batch(now_ms, target) else {
                break;
            };
            let ok = poster(&pending.url, &pending.body());
            if !self.settle_batch(pending, ok) {
                return false;
            }
        }
        self.lines.is_empty()
    }
}

/// Immutable lines and marks are shared with the worker until the
/// POST settles. A room change can discard retry marks independently.
#[derive(Debug, Clone)]
pub struct PendingBatch {
    url: String,
    version: String,
    offset_ms: i64,
    lines: Arc<Vec<DiagLine>>,
    dropped: i64,
    marks: Arc<Vec<DiagMark>>,
    share_off: bool,
    token: String,
}

impl PendingBatch {
    fn body(&self) -> Vec<u8> {
        let mut map = serde_json::Map::new();
        if !self.version.is_empty() {
            map.insert("v".to_owned(), serde_json::json!(self.version));
        }
        if self.share_off {
            map.insert("share".to_owned(), serde_json::json!(false));
        }
        if !self.lines.is_empty() {
            map.insert(
                "lines".to_owned(),
                serde_json::Value::Array(self.lines.iter().map(|l| l.to_json(self.offset_ms)).collect()),
            );
        }
        if self.dropped > 0 {
            map.insert("dropped".to_owned(), serde_json::json!(self.dropped));
        }
        if !self.marks.is_empty() {
            map.insert(
                "marks".to_owned(),
                serde_json::Value::Array(self.marks.iter().map(|m| m.to_json(self.offset_ms)).collect()),
            );
        }
        gzip_batch(&serde_json::Value::Object(map))
    }
}

// -- diag worker thread ---------------------------------------------------

/// Jobs for the diag worker thread: batch POSTs (blocking ureq,
/// bounded timeouts) and log-file appends. One FIFO thread keeps
/// both off the UI thread (they were the measured `poll` blocks:
/// the 304 ms POST and per-line file opens in `diag_line`).
pub enum DiagJob {
    Post(PendingBatch),
    LogLine(String),
}

struct DiagInner {
    tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<DiagJob>>>,
    rx: std::sync::Mutex<std::sync::mpsc::Receiver<bool>>,
    /// Test fake: jobs recorded instead of sent; results are fed
    /// back by the test through `fake_result`.
    fake_jobs: Option<std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>>,
    fake_tx: Option<std::sync::mpsc::Sender<bool>>,
}

/// The diagnostics worker: cloneable handle, one thread. `start`
/// spawns it (production, from `setup`); `fake` records jobs for
/// tests and never touches the network or disk.
#[derive(Clone)]
pub struct DiagWorker {
    inner: std::sync::Arc<DiagInner>,
}

impl DiagWorker {
    pub fn start(waker: rune::Waker, log_path: Option<std::path::PathBuf>) -> Self {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<DiagJob>();
        let (res_tx, res_rx) = std::sync::mpsc::channel::<bool>();
        let spawned = std::thread::Builder::new()
            .name("starsync-diag".to_owned())
            .spawn(move || {
                let mut file = match &log_path {
                    Some(path) => DiagFile::open(path.clone()),
                    None => DiagFile::none(),
                };
                while let Ok(job) = job_rx.recv() {
                    match job {
                        DiagJob::Post(batch) => {
                            let ok = post_diag(&batch.url, &batch.body());
                            drop(batch);
                            if res_tx.send(ok).is_err() {
                                return;
                            }
                            waker();
                        }
                        DiagJob::LogLine(line) => file.write_line(&line),
                    }
                }
            })
            .is_ok();
        Self {
            inner: std::sync::Arc::new(DiagInner {
                tx: std::sync::Mutex::new(spawned.then_some(job_tx)),
                rx: std::sync::Mutex::new(res_rx),
                fake_jobs: None,
                fake_tx: None,
            }),
        }
    }

    /// Test double: `enqueue` records (url, body) and performs no
    /// IO; the test feeds outcomes with `fake_result`.
    pub fn fake() -> Self {
        let (res_tx, res_rx) = std::sync::mpsc::channel::<bool>();
        Self {
            inner: std::sync::Arc::new(DiagInner {
                tx: std::sync::Mutex::new(None),
                rx: std::sync::Mutex::new(res_rx),
                fake_jobs: Some(std::sync::Arc::new(std::sync::Mutex::new(Vec::new()))),
                fake_tx: Some(res_tx),
            }),
        }
    }

    /// Queue one batch POST (channel send only — never blocks on
    /// the network).
    pub fn enqueue(&self, batch: &PendingBatch) {
        if let Some(fake) = &self.inner.fake_jobs {
            fake.lock().unwrap_or_else(|e| e.into_inner()).push((batch.url.clone(), batch.body()));
            return;
        }
        let guard = self.inner.tx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = &*guard {
            let _ = tx.send(DiagJob::Post(batch.clone()));
        }
    }

    /// Queue one redacted log line for the file writer.
    pub fn log_line(&self, line: String) {
        if self.inner.fake_jobs.is_some() {
            return;
        }
        let guard = self.inner.tx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = &*guard {
            let _ = tx.send(DiagJob::LogLine(line));
        }
    }

    /// Results landed since the last drain (one per POST, in order).
    pub fn drain_results(&self) -> Vec<bool> {
        let guard = self.inner.rx.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while let Ok(ok) = guard.try_recv() {
            out.push(ok);
        }
        out
    }

    /// Test seam: the recorded jobs `(url, body)` in order.
    pub fn fake_jobs(&self) -> Vec<(String, Vec<u8>)> {
        match &self.inner.fake_jobs {
            Some(fake) => fake.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            None => Vec::new(),
        }
    }

    /// Test seam: feed one POST outcome back.
    pub fn fake_result(&self, ok: bool) {
        if let Some(tx) = &self.inner.fake_tx {
            let _ = tx.send(ok);
        }
    }
}

/// POST one gzipped batch (blocking ureq, bounded timeouts):
/// true on 204/200/413 (Dart `_post`; 413 drops the batch, 429
/// keeps it for the next attempt — the caller's poster contract).
pub fn post_diag(url: &str, body: &[u8]) -> bool {
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder()
            .timeout_connect(Some(std::time::Duration::from_secs(2)))
            .timeout_send_request(Some(std::time::Duration::from_secs(2)))
            .timeout_recv_response(Some(std::time::Duration::from_secs(2)))
            .timeout_recv_body(Some(std::time::Duration::from_secs(2)))
            .http_status_as_error(false)
            .user_agent("Starsync/0.1")
            .build()
            .new_agent()
    });
    match AGENT.post(url).header("content-type", "application/gzip").send(body) {
        Ok(resp) => matches!(resp.status().as_u16(), 204 | 200 | 413),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_preserves_utf8_around_multiple_adjacent_credentials() {
        for name in SECRET_NAMES {
            let key = std::str::from_utf8(name).unwrap().to_ascii_uppercase();
            let line = format!("🦊{key}=秘密,é{key}=second;🐾");
            assert_eq!(redact_log(&line), format!("🦊{key}=***,é{key}=***;🐾"));
        }
        let line = "Ω Basic abcdefghi中 Bearer 0123456789🪐";
        assert_eq!(redact_log(line), "Ω Basic ***中 Bearer ***🪐");
        assert_eq!(redact_log("🎞️https://example.invalid/🍿?apikey=private Ω"), "🎞️https://example.invalid/🍿?apikey=*** Ω");
    }

    #[test]
    fn redact_urls_queries_userinfo_fragments() {
        assert_eq!(
            redact_log("GET https://cdn.example/v.mkv?token=abc123&x=1#frag done"),
            "GET https://cdn.example/v.mkv?token&x=… done"
        );
        assert_eq!(
            redact_log("open https://user:hunter2@example.com/a?b=c"),
            "open https://***@example.com/a?b=…"
        );
        // Invite links: pw is a server password (query names only).
        assert_eq!(
            redact_log("join starsync://host:9000/?pw=hunter2&name=Bob"),
            "join starsync://host:9000/?pw&name=…"
        );
        assert_eq!(redact_log("https://example.com/plain"), "https://example.com/plain");
    }

    #[test]
    fn redact_path_tokens() {
        let tok = "a".repeat(32);
        assert_eq!(
            redact_log(&format!("GET /a/default/{tok}/avatar.png ok")),
            "GET /a/default/***/avatar.png ok"
        );
        // Non-token paths untouched; 31 hex chars is not a token.
        assert_eq!(redact_log("GET /a/default/short/hash ok"), "GET /a/default/short/hash ok");
    }

    #[test]
    fn redact_secret_pairs_headers_json_bearer() {
        assert_eq!(redact_log("password=hunter2&x=1"), "password=***&x=1");
        assert_eq!(redact_log("pw: nope"), "pw: nope", "headers need a header name, not pw");
        assert_eq!(redact_log(r#""password":"hunter2""#), r#""password":"***""#);
        assert_eq!(redact_log(r#"token="abc""#), r#"token="***""#);
        assert_eq!(redact_log("Authorization: MediaBrowser Token=abc, Client=X"), "Authorization: ***");
        assert_eq!(redact_log("Cookie: sessdata=xyz; other=1"), "Cookie: ***");
        assert_eq!(redact_log("Authorization: Bearer abcdefgh1234"), "Authorization: ***");
        assert_eq!(redact_log("Bearer abcdefgh1234 rest"), "Bearer *** rest");
        assert_eq!(redact_log("api_key=sekret"), "api_key=***");
        assert_eq!(redact_log("client=AbC123client"), "client=***");
    }

    #[test]
    fn redact_delimiter_guards_match_full_pipeline() {
        for sample in [
            "plain Ω message",
            "bAsIc\tdXNlcjpwYXNz",
            "BEARER token",
            "cookie : sensitive",
            r#"{"token":"hidden"}"#,
            r#"password = "hidden value" token=other"#,
            "wss://user:pw@example.org/r/default/secret?token=abc",
            "/r/default/secret",
        ] {
            let mut full = redact_urls(sample);
            full = super::redact_path_tokens(&full);
            full = redact_json_secrets(&full);
            full = redact_header_secrets(&full);
            full = redact_pair_secrets(&full, true);
            full = redact_pair_secrets(&full, false);
            assert_eq!(redact_log(sample), redact_bearer(&full));
        }
    }

    #[test]
    fn scrub_secrets_literals() {
        let out = scrub_secrets("the pw is hunter2secret ok", &["hunter2secret".to_owned(), "x".to_owned()]);
        assert_eq!(out, "the pw is *** ok");
    }

    fn line(t: i64, msg: &str) -> DiagLine {
        DiagLine { t_ms: t, level: "INFO".to_owned(), logger: "app".to_owned(), message: msg.to_owned() }
    }

    fn target() -> DiagTarget {
        DiagTarget { base: "http://127.0.0.1:9".to_owned(), token: "tok123".to_owned(), offset_ms: 500 }
    }

    #[test]
    fn uploader_flushes_gzip_batch_with_offset_and_marks() {
        let mut up = DiagUploader::new("Starsync 0.1.0-rune on linux".to_owned());
        up.add_line(line(1000, "first"));
        up.add_line(line(2000, "second"));
        let cleaned = up.mark_problem("the  glitch\tnow", 3000);
        assert_eq!(cleaned, "the glitch now");
        let mut captured: Vec<(String, Vec<u8>)> = Vec::new();
        let ok = up.flush(10_000, Some(&target()), &mut |url, body| {
            captured.push((url.to_owned(), body.to_vec()));
            true
        });
        assert!(ok && up.pending() == 0);
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, "http://127.0.0.1:9/l/default/tok123");
        let json: serde_json::Value = serde_json::from_str(&gunzip_batch(&captured[0].1)).unwrap();
        assert_eq!(json["v"], "Starsync 0.1.0-rune on linux");
        assert!(json.get("share").is_none(), "share omitted when true: {json}");
        assert_eq!(json["lines"][0]["t"], 1500, "server clock via offset");
        assert_eq!(json["lines"][1]["m"], "second");
        assert_eq!(json["marks"][0]["t"], 3500);
        assert_eq!(json["marks"][0]["note"], "the glitch now");
        assert!(json.get("dropped").is_none());
    }

    #[test]
    fn uploader_keeps_batch_on_refusal_and_retries() {
        let mut up = DiagUploader::new("v".to_owned());
        up.add_line(line(1, "kept"));
        let mut calls = 0;
        let ok = up.flush(1000, Some(&target()), &mut |_, _| {
            calls += 1;
            false
        });
        assert!(!ok && up.pending() == 1, "429 keeps the batch");
        let ok = up.flush(2000, Some(&target()), &mut |_, _| true);
        assert!(ok && up.pending() == 0, "retry drains");
        assert_eq!(calls, 1);
    }

    #[test]
    fn problem_notes_do_not_follow_a_failed_upload_to_another_room() {
        let mut up = DiagUploader::new("v".to_owned());
        up.set_share(true);
        up.mark_problem("in flight", 10);
        let mut old = up.take_batch(20, &target()).unwrap();
        up.mark_problem("queued", 30);
        up.end_session_marks(Some(&mut old));
        up.mark_problem("new session", 40);
        up.settle_batch(old, false);
        let batch = up.take_batch(50, &target()).unwrap();
        assert_eq!(batch.marks.len(), 1);
        assert_eq!(batch.marks[0].note, "new session");
    }

    #[test]
    fn uploader_share_off_sends_one_notice_then_marks_only() {
        let mut up = DiagUploader::new("v".to_owned());
        up.set_share(false);
        up.add_line(line(1, "never sent"));
        let mut bodies: Vec<String> = Vec::new();
        assert!(up.flush(1000, Some(&target()), &mut |_: &str, body: &[u8]| {
            bodies.push(gunzip_batch(body));
            true
        }));
        assert_eq!(bodies.len(), 1);
        let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(first["share"], false);
        assert!(first.get("lines").is_none());
        // Told once per token: a quiet flush posts nothing.
        assert!(up.flush(2000, Some(&target()), &mut |_: &str, body: &[u8]| {
            bodies.push(gunzip_batch(body));
            true
        }));
        assert_eq!(bodies.len(), 1, "told-off is not repeated");
        // A mark still goes out (share:false, marks only).
        up.mark_problem("bad", 3000);
        assert!(up.flush(4000, Some(&target()), &mut |_: &str, body: &[u8]| {
            bodies.push(gunzip_batch(body));
            true
        }));
        assert_eq!(bodies.len(), 2);
        let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(second["share"], false);
        assert_eq!(second["marks"][0]["note"], "bad");
        assert!(up.pending() == 0);
    }

    #[test]
    fn uploader_drops_oldest_past_buffer_and_counts() {
        let mut up = DiagUploader::new("v".to_owned());
        let big = "x".repeat(300 * 1024);
        for i in 0..10 {
            up.add_line(DiagLine { t_ms: i, level: "INFO".to_owned(), logger: "app".to_owned(), message: big.clone() });
        }
        let mut dropped_seen = 0i64;
        let mut total_lines = 0usize;
        let mut poster = |_: &str, body: &[u8]| {
            let json: serde_json::Value = serde_json::from_str(&gunzip_batch(body)).unwrap();
            dropped_seen += json.get("dropped").and_then(|d| d.as_i64()).unwrap_or(0);
            total_lines += json.get("lines").map(|l| l.as_array().unwrap().len()).unwrap_or(0);
            true
        };
        assert!(up.flush(1000, Some(&target()), &mut poster));
        assert!(dropped_seen > 0, "overflow counted: {dropped_seen}");
        assert_eq!(dropped_seen + total_lines as i64, 10, "every line sent or counted");
    }

    #[test]
    fn take_and_settle_restores_batch_on_refusal() {
        // The async worker path: take performs no IO, settle(false)
        // puts the exact batch back, settle(true) drops it.
        let mut up = DiagUploader::new("v".to_owned());
        up.add_line(line(1, "kept"));
        up.mark_problem("bad", 2);
        let pending = up.take_batch(1000, &target()).expect("batch waits");
        assert_eq!(up.pending(), 0, "taken lines leave the queue");
        assert!(up.take_batch(1001, &target()).is_none(), "queue empty while in flight");
        assert!(!up.settle_batch(pending, false));
        assert_eq!(up.pending(), 1, "refusal restores the line");
        let pending = up.take_batch(2000, &target()).expect("retry takes it again");
        assert!(up.settle_batch(pending, true));
        assert_eq!(up.pending(), 0);
        assert!(up.flush_due(2000 + 9_999, false) == false, "interval not passed");
        assert!(up.flush_due(2000 + 10_000, false), "interval passed");
        assert!(up.flush_due(2001, true), "force (a mark) is due at once");
    }

    #[test]
    fn fake_worker_records_without_posting() {
        // The UI-thread contract: enqueue is a channel send; the
        // fake records the job and performs no network IO.
        let worker = DiagWorker::fake();
        let mut up = DiagUploader::new("v".to_owned());
        up.add_line(line(1000, "queued"));
        up.mark_problem("original room", 2000);
        let mut batch = up.take_batch(3000, &target()).unwrap();
        let queued = batch.clone();
        assert!(Arc::ptr_eq(&batch.lines, &queued.lines));
        up.end_session_marks(Some(&mut batch));
        assert!(batch.marks.is_empty());
        worker.enqueue(&queued);
        let json: serde_json::Value = serde_json::from_str(&gunzip_batch(&worker.fake_jobs()[0].1)).unwrap();
        assert_eq!(json["lines"][0]["t"], 1500);
        assert_eq!(json["marks"][0]["note"], "original room");
        assert_eq!(worker.fake_jobs().len(), 1);
        assert!(worker.drain_results().is_empty(), "nothing lands until fed back");
        worker.fake_result(true);
        assert_eq!(worker.drain_results(), [true]);
    }

    #[test]
    fn diag_file_rotates_past_cap_and_tails_bounded() {
        let dir = std::env::temp_dir().join(format!("starsync-diagfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("logs").join("starsync.log");
        let mut file = DiagFile::open(path.clone());
        let chunk = "y".repeat(600);
        for _ in 0..2200 {
            file.write_line(&chunk);
        }
        file.write_line("the last line");
        let rotated = rotated_path(&path);
        assert!(rotated.exists(), "rotated file kept");
        let current = std::fs::metadata(&path).unwrap().len();
        assert!(current <= DIAG_FILE_MAX_BYTES + 2000, "current file bounded: {current}");
        let tail = file.tail(1000);
        assert!(tail.len() <= 1000, "tail bounded: {}", tail.len());
        assert!(tail.contains("the last line"), "tail keeps the newest");
        drop(file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ring_caps_lines_and_bytes() {
        let mut ring = DiagRing::new();
        for i in 0..250 {
            ring.push(&format!("line {i}"), &[]);
        }
        assert_eq!(ring.len(), DiagRing::MAX_LINES);
        assert!(ring.text().contains("line 249"));
        assert!(!ring.text().contains("line 0\n"));
        let mut ring = DiagRing::new();
        let big = "x".repeat(1024);
        for _ in 0..100 {
            ring.push(&big, &[]);
        }
        assert!(ring.text().len() <= DiagRing::MAX_BYTES, "byte cap holds: {}", ring.text().len());
    }
}
