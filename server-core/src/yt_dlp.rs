// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/yt_dlp.rs
//! yt-dlp manager, format selection, and page/player parsing.
//!
//! Complete port of `packages/core/lib/src/yt_dlp.dart`: turns a web page
//! (YouTube, Twitter/X, ...) into media URLs. The app and the server each
//! keep their own copy, the official standalone build downloaded from
//! GitHub and checked against the release's `SHA2-256SUMS`, refreshed at
//! most once a day. Nothing is installed by hand.
//!
//! Network and process I/O is async (`reqwest`, `tokio::process`); parsing,
//! selection, header/cookie handling and error text are pure functions.

use std::cmp::Ordering as CmpOrdering;
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use futures_util::StreamExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;
use url::Url;

use crate::cookies::{
    BrowserCookieRead, CookieBrowser, CookieSource, YtDlpCookies, cookie_note_text, cookie_site,
    parse_cookies, parse_cookies_or_empty,
};
use crate::link_probe::may_need_sign_in;
use crate::logging::{create_logger, log_url};
use crate::relay::mpv_edl;

/// `bv*[height<=1080]+ba/b`: the best video up to 1080p with the best audio,
/// else the best single file (yt-dlp's `-f`).
pub const PLAY_FORMAT: &str = "bv*[height<=1080]+ba/b";

/// Every language but Bilibili's danmaku (an XML comment feed, not subtitles).
pub const PLAY_SUB_LANGS: &str = "all,-danmaku";

/// Default height bound for format selection.
pub const DEFAULT_MAX_HEIGHT: i64 = 1080;

const PIECES_PROTOCOLS: [&str; 3] = ["m3u8_native", "m3u8", "http_dash_segments"];
const SINGLE_FILE_EXTS: [&str; 5] = ["mp4", "webm", "mov", "m4v", "mkv"];
const AUDIO_EXTS: [&str; 6] = ["m4a", "mp4", "webm", "opus", "ogg", "mp3"];

// ---------------------------------------------------------------- logging

fn log_info(message: &str) {
    create_logger("yt-dlp").info(message);
}

fn log_warning(message: &str) {
    create_logger("yt-dlp").warning(message);
}

fn log_url_text(url: &str) -> String {
    log_url(url)
}

// ------------------------------------------------------ sibling adapters

fn new_cookies(dir: &str) -> YtDlpCookies {
    YtDlpCookies::new(dir.to_string())
}

fn browser_spec(browser: &CookieBrowser) -> String {
    browser.spec()
}

fn cookie_note_for(
    source: Option<&CookieSource>,
    site: &str,
    count: i64,
    read: Option<BrowserCookieRead>,
) -> String {
    cookie_note_text(source, site, count, read)
}

// --------------------------------------------------------------- errors

/// A yt-dlp failure: its message (yt-dlp's own words when it ran) and, when
/// the failure may be about signing in, which cookies the run used
/// ([`YtDlp::cookie_note`], D11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtDlpException {
    pub message: String,
    /// Which cookies the run used and what they hold for the site, when the
    /// failure may be about signing in.
    pub cookies: Option<String>,
}

impl YtDlpException {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cookies: None,
        }
    }

    pub fn with_cookies(message: impl Into<String>, cookies: Option<String>) -> Self {
        Self {
            message: message.into(),
            cookies,
        }
    }
}

impl fmt::Display for YtDlpException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.message, f)
    }
}

impl std::error::Error for YtDlpException {}

/// Name used by sibling port tests (`link_probe_parity`) for the same type.
pub use self::YtDlpException as YtDlpError;

// -------------------------------------------------------------- formats

/// One playable format of a resolved page: a URL and the headers yt-dlp
/// says to send with it. A segmented format ([`YtDlpFormat::is_pieces`]) is
/// an HLS media playlist at `url`, or DASH `fragments`.
#[derive(Debug, Clone, PartialEq)]
pub struct YtDlpFormat {
    pub id: String,
    pub url: Url,
    pub headers: HashMap<String, String>,
    pub height: Option<i64>,
    pub ext: String,
    /// yt-dlp's `downloader_options.http_chunk_size`: the longest GET the
    /// site serves at full speed.
    pub chunk_size: Option<i64>,
    /// yt-dlp's `protocol`: `https`/`http` (a file), `m3u8_native`/`m3u8`
    /// (an HLS media playlist), `http_dash_segments` (`fragments`).
    pub protocol: String,
    /// DASH fragments (a first one without a duration is the init section).
    pub fragments: Option<Vec<YtDlpFragment>>,
}

/// One DASH fragment: its absolute http(s) URL and optional duration in
/// seconds. Shared with `relay_pieces` (Dart's anonymous record type
/// `({Uri url, double? duration})` is used by both modules).
pub use crate::relay_pieces::DashFragment as YtDlpFragment;

/// Alias for the anonymous Dart record `({Uri url, double? duration})`.
pub type Fragment = YtDlpFragment;

impl YtDlpFormat {
    pub fn new(id: impl Into<String>, url: Url) -> Self {
        Self {
            id: id.into(),
            url,
            headers: HashMap::new(),
            height: None,
            ext: String::new(),
            chunk_size: None,
            protocol: "https".to_string(),
            fragments: None,
        }
    }

    /// For the log: no URL query, header names only.
    pub fn describe(&self) -> String {
        let height = match self.height {
            Some(h) => format!(" {}p", h),
            None => String::new(),
        };
        let names: Vec<&str> = self.headers.keys().map(String::as_str).collect();
        let chunk = match self.chunk_size {
            Some(c) => format!(" chunk={}", c),
            None => String::new(),
        };
        let fragments = match &self.fragments {
            Some(f) => format!(" fragments={}", f.len()),
            None => String::new(),
        };
        format!(
            "{} {} {}{} @{} headers=[{}]{}{}",
            self.id,
            self.protocol,
            self.ext,
            height,
            self.url.host_str().unwrap_or(""),
            names.join(","),
            chunk,
            fragments
        )
    }

    /// Relayed as pieces (see `relay_pieces`), not as a byte stream.
    pub fn is_pieces(&self) -> bool {
        PIECES_PROTOCOLS.contains(&self.protocol.as_str())
    }

    /// From one of yt-dlp's formats: its `http_headers` plus its `cookies`
    /// as a Cookie header, the same a player gets ([`YtDlpPlay::parse`]).
    /// Returns `None` when the value is not a format with a parseable URL.
    pub fn from_value(f: &Value) -> Option<YtDlpFormat> {
        format_from_map(f.as_object()?)
    }
}

fn format_id_of(map: &Map<String, Value>) -> String {
    match map.get("format_id") {
        None | Some(Value::Null) => String::new(),
        Some(v) => value_to_dart_string(Some(v)),
    }
}

fn format_from_map(map: &Map<String, Value>) -> Option<YtDlpFormat> {
    let url_str = map.get("url")?.as_str()?;
    if !safe_web_url(url_str) {
        return None;
    }
    let url = Url::parse(url_str).ok()?;
    let mut headers: HashMap<String, String> = HashMap::new();
    if let Some(Value::Object(hs)) = map.get("http_headers") {
        for (k, v) in hs {
            headers.insert(k.clone(), value_to_dart_string(Some(v)));
        }
    }
    let cookie = cookie_header_of(map.get("cookies"));
    if !cookie.is_empty() {
        headers.insert("Cookie".to_string(), cookie);
    }
    let chunk_val = map
        .get("downloader_options")
        .and_then(|o| o.as_object())
        .and_then(|o| o.get("http_chunk_size"));
    let chunk_size = chunk_val.and_then(positive_int);
    let h = height_of(map);
    let protocol = value_to_dart_string(map.get("protocol"));
    let fragments = if map.get("protocol").and_then(|v| v.as_str()) == Some("http_dash_segments") {
        fragments_from_map(map)
    } else {
        None
    };
    Some(YtDlpFormat {
        id: format_id_of(map),
        url,
        headers,
        height: if h == 0 { None } else { Some(h) },
        ext: value_to_dart_string(map.get("ext")),
        chunk_size,
        protocol,
        fragments,
    })
}

/// yt-dlp's `fragments` (`url`, or `path` under `fragment_base_url`), or
/// `None` when one is not plain http(s).
fn fragments_from_map(map: &Map<String, Value>) -> Option<Vec<YtDlpFragment>> {
    let raw = map.get("fragments")?;
    let arr = raw.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let base_str = match map.get("fragment_base_url").filter(|v| !v.is_null()) {
        Some(v) => value_to_dart_string(Some(v)),
        None => match map.get("url").filter(|v| !v.is_null()) {
            Some(v) => value_to_dart_string(Some(v)),
            None => String::new(),
        },
    };
    let base = safe_web_url(&base_str).then(|| Url::parse(&base_str).ok()).flatten();
    let mut out = Vec::with_capacity(arr.len());
    for fr in arr {
        let fm = fr.as_object()?;
        let u = if let Some(Value::String(s)) = fm.get("url") {
            safe_web_url(s).then(|| Url::parse(s).ok()).flatten()
        } else if let Some(Value::String(p)) = fm.get("path") {
            (!p.chars().any(char::is_control))
                .then(|| base.as_ref().and_then(|b| b.join(p).ok()))
                .flatten()
        } else {
            None
        }?;
        if u.scheme() != "http" && u.scheme() != "https" {
            return None;
        }
        let duration = fm.get("duration").and_then(value_as_f64);
        out.push(YtDlpFragment { url: u, duration });
    }
    Some(out)
}

/// A format a relay plays as one of a media's tracks (`kind` `video` or
/// `audio`; empty for a single file holding both).
#[derive(Debug, Clone, PartialEq)]
pub struct YtDlpTrack {
    pub kind: String,
    pub format: YtDlpFormat,
}

impl YtDlpTrack {
    pub fn new(kind: impl Into<String>, format: YtDlpFormat) -> Self {
        Self {
            kind: kind.into(),
            format,
        }
    }
}

/// What `yt-dlp -J` says about a page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct YtDlpInfo {
    pub title: String,
    pub uploader: String,
    pub extractor: String,
    pub webpage_url: String,
    /// Seconds; `None` when unknown (a live stream).
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    /// A live stream (never relayed).
    pub is_live: bool,
    /// What a relay reads (see [`pick_tracks`]): one file, a video and an
    /// audio file, or segmented playlists; empty when there is nothing (or
    /// live).
    pub tracks: Vec<YtDlpTrack>,
    /// Every relayable format by id, to find `tracks` again after a
    /// re-resolve.
    pub formats: IndexMap<String, YtDlpFormat>,
    /// What a player opens for this page ([`YtDlpPlay`]); `None` when
    /// yt-dlp picked nothing a player can open.
    pub play: Option<YtDlpPlay>,
}

impl YtDlpInfo {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }

    /// One line for the log: extractor, duration, live, and each picked
    /// track's format (id, protocol, container, height, CDN host, the names
    /// of the headers it is fetched with).
    pub fn describe(&self) -> String {
        let t = if self.tracks.is_empty() {
            "nothing a relay can read".to_string()
        } else {
            self.tracks
                .iter()
                .map(|t| {
                    let kind = if t.kind.is_empty() {
                        "file"
                    } else {
                        t.kind.as_str()
                    };
                    format!("{} {}", kind, t.format.describe())
                })
                .collect::<Vec<_>>()
                .join(" + ")
        };
        format!(
            "{}{}, {} s, {} relayable formats; tracks: {}",
            self.extractor,
            if self.is_live { " live" } else { "" },
            self.duration
                .map(|d| format!("{:.0}", d))
                .unwrap_or_else(|| "?".to_string()),
            self.formats.len(),
            t
        )
    }

    /// Parses `yt-dlp -J` output; a playlist answer uses its first entry.
    pub fn parse(j: &Value) -> Result<YtDlpInfo, YtDlpException> {
        let Some(map) = j.as_object() else {
            return Err(YtDlpException::new("not an object"));
        };
        if map.get("_type").and_then(|v| v.as_str()) == Some("playlist") {
            if let Some(Value::Array(entries)) = map.get("entries") {
                let Some(first) = entries.iter().find(|e| e.is_object()) else {
                    return Err(YtDlpException::new("the page has no videos"));
                };
                return YtDlpInfo::parse(first);
            }
        }
        let str_field = |k: &str| -> String {
            map.get(k)
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let title = {
            let t = str_field("title");
            if t.is_empty() {
                str_field("fulltitle")
            } else {
                t
            }
        };
        let uploader = {
            let u = str_field("uploader");
            if u.is_empty() {
                str_field("channel")
            } else {
                u
            }
        };
        let extractor = {
            let e = str_field("extractor_key");
            if e.is_empty() {
                str_field("extractor")
            } else {
                e
            }
        };
        let webpage_url = str_field("webpage_url");
        let duration = map.get("duration").and_then(value_as_f64);
        let thumbnail = {
            let t = str_field("thumbnail");
            if t.is_empty() { None } else { Some(t) }
        };
        let is_live = map.get("is_live") == Some(&Value::Bool(true))
            || map.get("live_status").and_then(|v| v.as_str()) == Some("is_live")
            || map.get("live_status").and_then(|v| v.as_str()) == Some("is_upcoming");
        let formats: Vec<Value> = match map.get("formats") {
            Some(Value::Array(arr)) => arr.clone(),
            _ => {
                if map.get("url").map(|v| v.is_string()).unwrap_or(false) {
                    vec![j.clone()]
                } else {
                    Vec::new()
                }
            }
        };
        let mut formats_map: IndexMap<String, YtDlpFormat> = IndexMap::new();
        for f in &formats {
            if !(http_url(f) || pieces_url(f)) {
                continue;
            }
            let Some(fm) = f.as_object() else { continue };
            if let Some(fmt) = format_from_map(fm) {
                formats_map.insert(format_id_of(fm), fmt);
            }
        }
        let tracks = if is_live {
            Vec::new()
        } else {
            pick_tracks(&formats, DEFAULT_MAX_HEIGHT)
        };
        Ok(YtDlpInfo {
            title,
            uploader,
            extractor,
            webpage_url,
            duration,
            thumbnail,
            is_live,
            tracks,
            formats: formats_map,
            play: YtDlpPlay::parse(j),
        })
    }

    /// [`YtDlpInfo::parse`] for a JSON object map.
    pub fn parse_map(map: &Map<String, Value>) -> Result<YtDlpInfo, YtDlpException> {
        YtDlpInfo::parse(&Value::Object(map.clone()))
    }
}

// ------------------------------------------------------- json helpers

fn value_as_i64(v: &Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        Some(i)
    } else if let Some(u) = v.as_u64() {
        i64::try_from(u).ok()
    } else {
        v.as_f64().map(|f| f as i64)
    }
}

fn value_as_f64(v: &Value) -> Option<f64> {
    v.as_f64()
}

/// Dart's `'${value}'` interpolation for the JSON values yt-dlp emits.
fn value_to_dart_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                return i.to_string();
            }
            if let Some(u) = n.as_u64() {
                return u.to_string();
            }
            match n.as_f64() {
                Some(f) if f.fract() == 0.0 && f.is_finite() && f.abs() < 1e21 => {
                    format!("{:.1}", f)
                }
                Some(f) => f.to_string(),
                None => n.to_string(),
            }
        }
        Some(other) => other.to_string(),
    }
}

fn positive_int(v: &Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        return if i > 0 { Some(i) } else { None };
    }
    if let Some(u) = v.as_u64() {
        return if u > 0 { i64::try_from(u).ok() } else { None };
    }
    if let Some(f) = v.as_f64() {
        return if f > 0.0 { Some(f as i64) } else { None };
    }
    None
}

fn height_of(map: &Map<String, Value>) -> i64 {
    map.get("height").and_then(value_as_i64).unwrap_or(0)
}

fn tbr_of(map: &Map<String, Value>) -> f64 {
    if let Some(v) = map.get("tbr").and_then(value_as_f64) {
        v
    } else if let Some(v) = map.get("abr").and_then(value_as_f64) {
        v
    } else {
        0.0
    }
}

fn is_none_codec(map: &Map<String, Value>, key: &str) -> bool {
    matches!(map.get(key), Some(Value::String(s)) if s.as_str() == "none")
}

fn non_none_codec_string(map: &Map<String, Value>, key: &str) -> bool {
    matches!(map.get(key), Some(Value::String(s)) if s.as_str() != "none")
}

fn single_file_ext(map: &Map<String, Value>) -> bool {
    matches!(map.get("ext"), Some(Value::String(e)) if SINGLE_FILE_EXTS.contains(&e.as_str()))
}

fn audio_ext(map: &Map<String, Value>) -> bool {
    matches!(map.get("ext"), Some(Value::String(e)) if AUDIO_EXTS.contains(&e.as_str()))
}

fn is_mp4(map: &Map<String, Value>) -> bool {
    matches!(map.get("ext"), Some(Value::String(e)) if e.as_str() == "mp4" || e.as_str() == "webm")
}

// ------------------------------------------------------ relayable check

fn safe_web_url(raw: &str) -> bool {
    if raw.trim() != raw || raw.chars().any(char::is_control) {
        return false;
    }
    if !raw.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        && !raw.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        return false;
    }
    Url::parse(raw).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| !host.is_empty())
    })
}

/// A plain http(s) format with a URL, not DRM-protected.
fn http_url(f: &Value) -> bool {
    let Some(map) = f.as_object() else {
        return false;
    };
    if map.get("has_drm") == Some(&Value::Bool(true)) {
        return false;
    }
    let Some(url) = map.get("url").and_then(|v| v.as_str()) else {
        return false;
    };
    let Some(protocol) = map.get("protocol").and_then(|v| v.as_str()) else {
        return false;
    };
    if protocol != "http" && protocol != "https" {
        return false;
    }
    safe_web_url(url)
}

/// A segmented format (HLS playlist or DASH fragments) over http(s), not
/// DRM-protected (the playlist's keys are checked when it is read).
fn pieces_url(f: &Value) -> bool {
    let Some(map) = f.as_object() else {
        return false;
    };
    if map.get("has_drm") == Some(&Value::Bool(true)) {
        return false;
    }
    let Some(protocol) = map.get("protocol").and_then(|v| v.as_str()) else {
        return false;
    };
    if !PIECES_PROTOCOLS.contains(&protocol) {
        return false;
    }
    let Some(url) = map.get("url").and_then(|v| v.as_str()) else {
        return false;
    };
    if !safe_web_url(url) {
        return false;
    }
    if protocol == "http_dash_segments" && fragments_from_map(map).is_none() {
        return false;
    }
    true
}

// ------------------------------------------------------------ ordering

/// Height order: up to `max_height` the tallest first, then the shortest
/// above it.
fn by_height(ha: i64, hb: i64, max_height: i64) -> CmpOrdering {
    let ina = ha <= max_height;
    let inb = hb <= max_height;
    if ina != inb {
        return if ina {
            CmpOrdering::Less
        } else {
            CmpOrdering::Greater
        };
    }
    if ha == hb {
        return CmpOrdering::Equal;
    }
    if ina { hb.cmp(&ha) } else { ha.cmp(&hb) }
}

fn video_codec_rank(map: &Map<String, Value>) -> u8 {
    let c = value_to_dart_string(map.get("vcodec")).to_lowercase();
    if c.starts_with("hvc") || c.starts_with("hev") || c.starts_with("h265") {
        0
    } else if c.starts_with("av01") {
        1
    } else if c.starts_with("vp9") || c.starts_with("vp09") {
        2
    } else if c.starts_with("avc") || c.starts_with("h264") {
        3
    } else {
        4
    }
}

fn drc_of(map: &Map<String, Value>) -> bool {
    value_to_dart_string(map.get("format_id")).contains("drc")
}

fn language_preference_of(map: &Map<String, Value>) -> i64 {
    map.get("language_preference")
        .and_then(value_as_i64)
        .unwrap_or(0)
}

fn aac_of(map: &Map<String, Value>) -> bool {
    let ext = map.get("ext").and_then(|v| v.as_str());
    let acodec = value_to_dart_string(map.get("acodec"));
    ext == Some("m4a") || acodec.starts_with("mp4a")
}

type FormatRef<'a> = (&'a Value, &'a Map<String, Value>);

// ------------------------------------------------------------ selection

/// The best single-file format of `formats` (yt-dlp format maps): video
/// and audio both present (or not known to be absent), plain http(s), a
/// video container; the tallest up to `max_height`, else the shortest above
/// it; mp4/webm and higher bitrate break ties.
pub fn pick_single_file(formats: &[Value], max_height: i64) -> Option<YtDlpFormat> {
    let mut ok: Vec<FormatRef<'_>> = Vec::new();
    for f in formats {
        if !http_url(f) {
            continue;
        }
        let Some(map) = f.as_object() else { continue };
        if is_none_codec(map, "vcodec") || is_none_codec(map, "acodec") || !single_file_ext(map) {
            continue;
        }
        ok.push((f, map));
    }
    if ok.is_empty() {
        return None;
    }
    ok.sort_by(|a, b| {
        let h = by_height(height_of(a.1), height_of(b.1), max_height);
        if h != CmpOrdering::Equal {
            return h;
        }
        let amp4 = is_mp4(a.1);
        let bmp4 = is_mp4(b.1);
        if amp4 != bmp4 {
            return if amp4 {
                CmpOrdering::Less
            } else {
                CmpOrdering::Greater
            };
        }
        let at = tbr_of(a.1);
        let bt = tbr_of(b.1);
        bt.partial_cmp(&at).unwrap_or(CmpOrdering::Equal)
    });
    format_from_map(ok[0].1)
}

/// The best video-only + audio-only pair of plain http(s) files (YouTube's
/// DASH formats), or `None`. Video: the tallest up to `max_height` (else
/// the shortest above), HEVC before AV1 before VP9 before h264 (smallest
/// first, see [`video_codec_rank`]), then bitrate. Audio: the original
/// language, not a `-drc` variant, m4a/aac before others (opus), then
/// bitrate.
pub fn pick_split(formats: &[Value], max_height: i64) -> Option<(YtDlpFormat, YtDlpFormat)> {
    let mut video: Vec<FormatRef<'_>> = Vec::new();
    let mut audio: Vec<FormatRef<'_>> = Vec::new();
    for f in formats {
        if !http_url(f) {
            continue;
        }
        let Some(map) = f.as_object() else { continue };
        if is_none_codec(map, "acodec")
            && non_none_codec_string(map, "vcodec")
            && single_file_ext(map)
        {
            video.push((f, map));
        }
        if is_none_codec(map, "vcodec") && non_none_codec_string(map, "acodec") && audio_ext(map) {
            audio.push((f, map));
        }
    }
    pick_pair(video, audio, max_height)
}

fn pick_pair(
    mut video: Vec<FormatRef<'_>>,
    mut audio: Vec<FormatRef<'_>>,
    max_height: i64,
) -> Option<(YtDlpFormat, YtDlpFormat)> {
    if video.is_empty() || audio.is_empty() {
        return None;
    }
    video.sort_by(|a, b| {
        let h = by_height(height_of(a.1), height_of(b.1), max_height);
        if h != CmpOrdering::Equal {
            return h;
        }
        let c = video_codec_rank(a.1).cmp(&video_codec_rank(b.1));
        if c != CmpOrdering::Equal {
            return c;
        }
        let at = tbr_of(a.1);
        let bt = tbr_of(b.1);
        bt.partial_cmp(&at).unwrap_or(CmpOrdering::Equal)
    });
    audio.sort_by(|a, b| {
        let dra = drc_of(a.1);
        let drb = drc_of(b.1);
        if dra != drb {
            return if dra {
                CmpOrdering::Greater
            } else {
                CmpOrdering::Less
            };
        }
        let l = language_preference_of(b.1).cmp(&language_preference_of(a.1));
        if l != CmpOrdering::Equal {
            return l;
        }
        let aa = aac_of(a.1);
        let ab = aac_of(b.1);
        if aa != ab {
            return if aa {
                CmpOrdering::Less
            } else {
                CmpOrdering::Greater
            };
        }
        let at = tbr_of(a.1);
        let bt = tbr_of(b.1);
        bt.partial_cmp(&at).unwrap_or(CmpOrdering::Equal)
    });
    let v = format_from_map(video[0].1)?;
    let a = format_from_map(audio[0].1)?;
    Some((v, a))
}

/// The pair if its video is taller than `single` (by the `max_height` rule).
fn pair_wins(
    pair: Option<&(YtDlpFormat, YtDlpFormat)>,
    single: Option<&YtDlpFormat>,
    max_height: i64,
) -> bool {
    let Some((video, _)) = pair else { return false };
    let Some(single) = single else { return true };
    match (single.height, video.height) {
        (Some(sh), Some(vh)) => by_height(vh, sh, max_height) == CmpOrdering::Less,
        _ => false,
    }
}

/// Segmented formats (HLS / DASH): one muxed playlist (video and audio not
/// known to be absent) unless a video-only + audio-only pair is taller; the
/// same height, codec and audio rules as files.
pub fn pick_pieces(formats: &[Value], max_height: i64) -> Vec<YtDlpTrack> {
    let mut muxed: Vec<FormatRef<'_>> = Vec::new();
    let mut video: Vec<FormatRef<'_>> = Vec::new();
    let mut audio: Vec<FormatRef<'_>> = Vec::new();
    for f in formats {
        if !pieces_url(f) {
            continue;
        }
        let Some(map) = f.as_object() else { continue };
        let v_none = is_none_codec(map, "vcodec");
        let a_none = is_none_codec(map, "acodec");
        if !v_none && !a_none {
            muxed.push((f, map));
        }
        if a_none && !v_none {
            video.push((f, map));
        }
        if v_none && !a_none {
            audio.push((f, map));
        }
    }
    muxed.sort_by(|a, b| {
        let h = by_height(height_of(a.1), height_of(b.1), max_height);
        if h != CmpOrdering::Equal {
            return h;
        }
        let at = tbr_of(a.1);
        let bt = tbr_of(b.1);
        bt.partial_cmp(&at).unwrap_or(CmpOrdering::Equal)
    });
    let pair = pick_pair(video, audio, max_height);
    let single = muxed.first().and_then(|r| format_from_map(r.1));
    if pair_wins(pair.as_ref(), single.as_ref(), max_height) {
        if let Some((video, audio)) = pair {
            return vec![
                YtDlpTrack {
                    kind: "video".to_string(),
                    format: video,
                },
                YtDlpTrack {
                    kind: "audio".to_string(),
                    format: audio,
                },
            ];
        }
    }
    match single {
        Some(format) => vec![YtDlpTrack {
            kind: "video".to_string(),
            format,
        }],
        None => Vec::new(),
    }
}

/// What a relay reads of `formats`: the single file ([`pick_single_file`])
/// unless a video + audio pair ([`pick_split`]) is taller (both by the
/// `max_height` rule); with neither, segmented playlists ([`pick_pieces`]);
/// empty when there is nothing.
pub fn pick_tracks(formats: &[Value], max_height: i64) -> Vec<YtDlpTrack> {
    let single = pick_single_file(formats, max_height);
    let split = pick_split(formats, max_height);
    if pair_wins(split.as_ref(), single.as_ref(), max_height) {
        if let Some((video, audio)) = split {
            return vec![
                YtDlpTrack {
                    kind: "video".to_string(),
                    format: video,
                },
                YtDlpTrack {
                    kind: "audio".to_string(),
                    format: audio,
                },
            ];
        }
    }
    if let Some(format) = single {
        return vec![YtDlpTrack {
            kind: String::new(),
            format,
        }];
    }
    pick_pieces(formats, max_height)
}

// ------------------------------------------------------ platform assets

/// The platforms yt-dlp has official standalone builds for (a Rust-shaped
/// subset of `dart:ffi`'s `Abi`, plus [`Abi::Other`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Abi {
    AndroidArm,
    AndroidArm64,
    AndroidIA32,
    AndroidX64,
    FuchsiaArm64,
    FuchsiaX64,
    IosArm,
    IosArm64,
    IosX64,
    LinuxArm,
    LinuxArm64,
    LinuxIA32,
    LinuxX64,
    LinuxRiscv32,
    LinuxRiscv64,
    MacosArm64,
    MacosX64,
    WindowsArm,
    WindowsArm64,
    WindowsIA32,
    WindowsX64,
    Wasm,
    Other,
}

impl Abi {
    /// The platform this build is running on.
    pub fn current() -> Abi {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => Abi::LinuxX64,
            ("linux", "aarch64") => Abi::LinuxArm64,
            ("linux", "arm") | ("linux", "armv7") => Abi::LinuxArm,
            ("linux", "x86") => Abi::LinuxIA32,
            ("linux", "riscv32") => Abi::LinuxRiscv32,
            ("linux", "riscv64") => Abi::LinuxRiscv64,
            ("android", "arm") | ("android", "armv7") => Abi::AndroidArm,
            ("android", "aarch64") => Abi::AndroidArm64,
            ("android", "x86") => Abi::AndroidIA32,
            ("android", "x86_64") => Abi::AndroidX64,
            ("windows", "x86_64") => Abi::WindowsX64,
            ("windows", "aarch64") => Abi::WindowsArm64,
            ("windows", "x86") => Abi::WindowsIA32,
            ("windows", "arm") => Abi::WindowsArm,
            ("macos", "x86_64") => Abi::MacosX64,
            ("macos", "aarch64") => Abi::MacosArm64,
            ("ios", "arm") => Abi::IosArm,
            ("ios", "aarch64") => Abi::IosArm64,
            ("ios", "x86_64") => Abi::IosX64,
            ("fuchsia", "aarch64") => Abi::FuchsiaArm64,
            ("fuchsia", "x86_64") => Abi::FuchsiaX64,
            (_, "wasm32") => Abi::Wasm,
            _ => Abi::Other,
        }
    }

    /// The `dart:ffi` `Abi` name, as Dart prints it (for error messages).
    pub fn dart_name(self) -> &'static str {
        match self {
            Abi::AndroidArm => "androidArm",
            Abi::AndroidArm64 => "androidArm64",
            Abi::AndroidIA32 => "androidIA32",
            Abi::AndroidX64 => "androidX64",
            Abi::FuchsiaArm64 => "fuchsiaArm64",
            Abi::FuchsiaX64 => "fuchsiaX64",
            Abi::IosArm => "iosArm",
            Abi::IosArm64 => "iosArm64",
            Abi::IosX64 => "iosX64",
            Abi::LinuxArm => "linuxArm",
            Abi::LinuxArm64 => "linuxArm64",
            Abi::LinuxIA32 => "linuxIA32",
            Abi::LinuxX64 => "linuxX64",
            Abi::LinuxRiscv32 => "linuxRiscv32",
            Abi::LinuxRiscv64 => "linuxRiscv64",
            Abi::MacosArm64 => "macosArm64",
            Abi::MacosX64 => "macosX64",
            Abi::WindowsArm => "windowsArm",
            Abi::WindowsArm64 => "windowsArm64",
            Abi::WindowsIA32 => "windowsIA32",
            Abi::WindowsX64 => "windowsX64",
            Abi::Wasm => "wasm",
            Abi::Other => "other",
        }
    }
}

impl fmt::Display for Abi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Abi.{}", self.dart_name())
    }
}

/// The official standalone build for this platform, or `None` if there is
/// none.
pub fn yt_dlp_asset_name(abi: Abi, musl: bool) -> Option<&'static str> {
    match abi {
        Abi::LinuxX64 => Some(if musl {
            "yt-dlp_musllinux"
        } else {
            "yt-dlp_linux"
        }),
        Abi::LinuxArm64 => Some(if musl {
            "yt-dlp_musllinux_aarch64"
        } else {
            "yt-dlp_linux_aarch64"
        }),
        Abi::WindowsX64 => Some("yt-dlp.exe"),
        Abi::WindowsArm64 => Some("yt-dlp_arm64.exe"),
        Abi::WindowsIA32 => Some("yt-dlp_x86.exe"),
        Abi::MacosX64 | Abi::MacosArm64 => Some("yt-dlp_macos"),
        _ => None,
    }
}

fn sha_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([0-9a-fA-F]{64})\s+\*?(\S+)\s*$").expect("valid sha line regex")
    })
}

/// `SHA2-256SUMS` lines (`<hex>  <name>`) as name -> lowercase hex.
pub fn parse_sha256_sums(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in dart_lines(text) {
        if let Some(caps) = sha_line_re().captures(line) {
            if let (Some(hex_m), Some(name_m)) = (caps.get(1), caps.get(2)) {
                out.insert(name_m.as_str().to_string(), hex_m.as_str().to_lowercase());
            }
        }
    }
    out
}

// ------------------------------------------------------ player format

/// A page's subtitle track for a player (`requested_subtitles`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtDlpSubtitle {
    pub lang: String,
    pub name: String,
    pub url: String,
    pub ext: String,
}

impl YtDlpSubtitle {
    pub fn new(lang: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            lang: lang.into(),
            name: String::new(),
            url: url.into(),
            ext: String::new(),
        }
    }

    pub fn with_name_ext(mut self, name: impl Into<String>, ext: impl Into<String>) -> Self {
        self.name = name.into();
        self.ext = ext.into();
        self
    }
}

/// What a player opens for a page, as yt-dlp resolved it ([`PLAY_FORMAT`]):
/// one file, or a video and an audio stream played together, with the
/// headers its CDN wants (the first format's `http_headers`, plus its
/// `cookies` as a Cookie header) and the subtitles ([`PLAY_SUB_LANGS`]).
/// URLs are bound to the resolving machine (its address, its cookies).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct YtDlpPlay {
    pub urls: Vec<String>,
    pub headers: HashMap<String, String>,
    pub subtitles: Vec<YtDlpSubtitle>,
    /// Sites such as Bilibili provide rendered SRT text instead of a track URL.
    pub inline_srt: Vec<(String, String)>,
}

impl YtDlpPlay {
    pub fn new(urls: Vec<String>) -> Self {
        Self {
            urls,
            headers: HashMap::new(),
            subtitles: Vec::new(),
            inline_srt: Vec::new(),
        }
    }

    /// The URL mpv opens: the file, or an EDL of the streams.
    pub fn mpv_url(&self) -> String {
        if self.urls.len() == 1 {
            self.urls[0].clone()
        } else {
            mpv_edl(&self.urls)
        }
    }

    /// From `yt-dlp -J`: its `requested_formats`, else the top-level format;
    /// `None` when none of them is something a player can open.
    pub fn parse(j: &Value) -> Option<YtDlpPlay> {
        let map = j.as_object()?;
        let picked: Vec<&Map<String, Value>> = match map.get("requested_formats") {
            Some(Value::Array(arr)) => arr.iter().filter_map(|f| f.as_object()).collect(),
            _ => {
                if map.get("url").map(|v| v.is_string()).unwrap_or(false) {
                    vec![map]
                } else {
                    Vec::new()
                }
            }
        };
        if picked.is_empty() {
            return None;
        }
        let mut urls = Vec::with_capacity(picked.len());
        for f in &picked {
            urls.push(play_url(*f)?);
        }
        let first = picked[0];
        let mut headers: HashMap<String, String> = HashMap::new();
        if let Some(Value::Object(hs)) = first.get("http_headers") {
            for (k, v) in hs {
                if let Some(s) = v.as_str() {
                    headers.insert(k.clone(), s.to_string());
                }
            }
        }
        let cookie = cookie_header_of(first.get("cookies"));
        if !cookie.is_empty() {
            headers.insert("Cookie".to_string(), cookie);
        }
        let mut subtitles = Vec::new();
        let mut inline_srt = Vec::new();
        if let Some(Value::Object(requested)) = map.get("requested_subtitles") {
            for (lang, v) in requested {
                if lang.as_str() == "danmaku" {
                    continue;
                }
                let Some(vm) = v.as_object() else { continue };
                if vm.get("ext").and_then(Value::as_str) == Some("srt")
                    && let Some(data) = vm.get("data").and_then(Value::as_str)
                    && data.len() <= 4_194_304
                    && !data.trim().is_empty()
                    && inline_srt.len() < 32
                {
                    inline_srt.push((lang.clone(), data.to_owned()));
                }
                let Some(url) = vm.get("url").and_then(|u| u.as_str()) else {
                    continue;
                };
                let ext = vm.get("ext").and_then(|e| e.as_str()).unwrap_or("");
                if ext == "xml" || ext == "json" {
                    continue;
                }
                let name = vm.get("name").and_then(|n| n.as_str()).unwrap_or("");
                subtitles.push(YtDlpSubtitle {
                    lang: lang.clone(),
                    name: name.to_string(),
                    url: url.to_string(),
                    ext: ext.to_string(),
                });
            }
        }
        Some(YtDlpPlay {
            urls,
            headers,
            subtitles,
            inline_srt,
        })
    }
}

fn play_url(f: &Map<String, Value>) -> Option<String> {
    let protocol = f
        .get("protocol")
        .and_then(|v| v.as_str())
        .unwrap_or("https");
    if protocol.starts_with("http_dash") {
        let manifest = f.get("manifest_url").and_then(|v| v.as_str());
        return match manifest {
            Some(m) if safe_web_url(m) => Some(m.to_string()),
            _ => None,
        };
    }
    let url = f.get("url").and_then(|v| v.as_str())?;
    if !safe_web_url(url) {
        return None;
    }
    match protocol {
        "http" | "https" | "m3u8" | "m3u8_native" => Some(url.to_string()),
        _ => None,
    }
}

/// A Cookie header from yt-dlp's `cookies` field (`name=value; Domain=...;
/// Path=/; name2=value2; ...`): the name=value pairs, attributes dropped.
pub fn cookie_header_of(cookies: Option<&Value>) -> String {
    let Some(Value::String(text)) = cookies else {
        return String::new();
    };
    if text.trim().is_empty() {
        return String::new();
    }
    const ATTRIBUTES: [&str; 9] = [
        "domain", "path", "expires", "max-age", "secure", "httponly", "samesite", "comment",
        "version",
    ];
    let mut pairs: Vec<String> = Vec::new();
    for part in text.split(';') {
        let t = part.trim();
        let Some(i) = t.find('=') else { continue };
        if i == 0 {
            continue;
        }
        let name = t[..i].trim();
        if ATTRIBUTES.contains(&name.to_lowercase().as_str()) {
            continue;
        }
        pairs.push(format!("{}={}", name, t[i + 1..].trim()));
    }
    pairs.join("; ")
}

// --------------------------------------------------------- error text

fn dart_lines(text: &str) -> Vec<&str> {
    text.split(|c| c == '\n' || c == '\r').collect()
}

fn error_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[[^\]]+\]\s*[^:\s]*:\s*").expect("valid error tag regex"))
}

/// The last `ERROR:` line of yt-dlp's stderr without its prefixes
/// (`ERROR: [twitter] 123: No video` -> `No video`), else the last line.
pub fn yt_dlp_error_text(stderr: &str) -> String {
    let lines: Vec<&str> = dart_lines(stderr)
        .into_iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return "yt-dlp failed".to_string();
    }
    let last = lines[lines.len() - 1];
    let err = lines
        .iter()
        .rev()
        .find(|l| l.starts_with("ERROR:"))
        .copied()
        .unwrap_or(last);
    let s = err
        .strip_prefix("ERROR:")
        .map(|rest| rest.trim_start())
        .unwrap_or(err);
    error_tag_re().replace(s, "").into_owned()
}

/// `args` for the log: the cookie source named, not its path or spec.
pub fn args_for_log<S: AsRef<str>>(args: &[S]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_ref();
        if (a == "--cookies" || a == "--cookies-from-browser") && i + 1 < args.len() {
            out.push(if a == "--cookies" {
                "--cookies <file>".to_string()
            } else {
                "--cookies-from-browser <browser>".to_string()
            });
            i += 1;
        } else if a == "--" {
            break;
        } else {
            out.push(a.to_string());
        }
        i += 1;
    }
    out.join(" ")
}

/// The last lines of yt-dlp's stderr, indented.
pub fn tail(stderr: &str, lines: usize) -> String {
    let all: Vec<&str> = dart_lines(stderr)
        .into_iter()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let start = if all.len() > lines {
        all.len() - lines
    } else {
        0
    };
    all[start..]
        .iter()
        .map(|l| format!("    {}", l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// True when `dir` holds a musl loader (`ld-musl-*`).
pub fn musl_in_dir(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().starts_with("ld-musl-"))
}

fn is_musl() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    musl_in_dir(Path::new("/lib"))
}

fn parse_stamp(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(nd) = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f") {
        return Local
            .from_local_datetime(&nd)
            .earliest()
            .map(|d| d.with_timezone(&Utc));
    }
    if let Ok(nd) = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S") {
        return Local
            .from_local_datetime(&nd)
            .earliest()
            .map(|d| d.with_timezone(&Utc));
    }
    None
}

fn stamp_is_fresh(text: &str, now: DateTime<Utc>, every: Duration) -> bool {
    let Some(at) = parse_stamp(text.trim()) else {
        return false;
    };
    let elapsed = now.signed_duration_since(at);
    match elapsed.to_std() {
        Ok(e) => e < every,
        Err(_) => elapsed < chrono::Duration::zero(),
    }
}

fn format_stamp(nd: NaiveDateTime) -> String {
    if nd.and_utc().timestamp_subsec_micros() % 1000 == 0 {
        nd.format("%Y-%m-%dT%H:%M:%S%.3f").to_string()
    } else {
        nd.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

// -------------------------------------------------------------- manager

struct YtDlpInner {
    path: Mutex<Option<String>>,
    version: Mutex<Option<String>>,
    last_error: Mutex<Option<String>>,
    busy: AtomicBool,
    changes: Mutex<Option<broadcast::Sender<()>>>,
    ensure_lock: tokio::sync::Mutex<()>,
    ensure_generation: AtomicU64,
    ensure_result: Mutex<Option<Option<String>>>,
    update_lock: tokio::sync::Mutex<()>,
}

/// Finds, downloads, updates and runs yt-dlp. The managed copy lives in
/// `dir` (writable); without it a `yt-dlp` on PATH is the fallback when
/// the download fails. Every failure is non-fatal: [`YtDlp::last_error`]
/// says why.
pub struct YtDlp {
    inner: Arc<YtDlpInner>,
    pub dir: String,
    /// Cookies every resolve sends (see `YtDlpCookies`), kept in `dir`.
    pub cookies: YtDlpCookies,
    pub enabled: bool,
    /// How often [`YtDlp::ensure`] looks for a newer release in the
    /// background.
    pub update_every: Duration,
}

impl Clone for YtDlp {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            dir: self.dir.clone(),
            cookies: new_cookies(&self.dir),
            enabled: self.enabled,
            update_every: self.update_every,
        }
    }
}

impl YtDlp {
    pub const RELEASES: &'static str = "https://github.com/yt-dlp/yt-dlp/releases";

    pub fn new(dir: impl Into<String>) -> Self {
        Self::with_options(dir, true, Duration::from_secs(24 * 60 * 60))
    }

    pub fn with_options(dir: impl Into<String>, enabled: bool, update_every: Duration) -> Self {
        let dir = dir.into();
        let cookies = new_cookies(&dir);
        let (tx, _) = broadcast::channel::<()>(32);
        Self {
            inner: Arc::new(YtDlpInner {
                path: Mutex::new(None),
                version: Mutex::new(None),
                last_error: Mutex::new(None),
                busy: AtomicBool::new(false),
                changes: Mutex::new(Some(tx)),
                ensure_lock: tokio::sync::Mutex::new(()),
                ensure_generation: AtomicU64::new(0),
                ensure_result: Mutex::new(None),
                update_lock: tokio::sync::Mutex::new(()),
            }),
            dir,
            cookies,
            enabled,
            update_every,
        }
    }

    pub fn dir(&self) -> &str {
        &self.dir
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn update_every(&self) -> Duration {
        self.update_every
    }

    pub fn cookies(&self) -> &YtDlpCookies {
        &self.cookies
    }

    /// The binary in use, once found.
    pub fn path(&self) -> Option<String> {
        self.inner.path.lock().clone()
    }

    /// `yt-dlp --version` of [`YtDlp::path`].
    pub fn version(&self) -> Option<String> {
        self.inner.version.lock().clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.inner.last_error.lock().clone()
    }

    /// A download or update is running.
    pub fn busy(&self) -> bool {
        self.inner.busy.load(Ordering::SeqCst)
    }

    /// Fires when [`YtDlp::version`], [`YtDlp::last_error`] or
    /// [`YtDlp::busy`] change.
    pub fn changes(&self) -> broadcast::Receiver<()> {
        let guard = self.inner.changes.lock();
        match guard.as_ref() {
            Some(tx) => tx.subscribe(),
            None => {
                let (tx, rx) = broadcast::channel::<()>(1);
                drop(tx);
                rx
            }
        }
    }

    pub fn managed_path(&self) -> String {
        Path::new(&self.dir)
            .join(if cfg!(windows) {
                "yt-dlp.exe"
            } else {
                "yt-dlp"
            })
            .to_string_lossy()
            .into_owned()
    }

    fn stamp_path(&self) -> String {
        Path::new(&self.dir)
            .join("last-check")
            .to_string_lossy()
            .into_owned()
    }

    fn changed(&self) {
        let guard = self.inner.changes.lock();
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(());
        }
    }

    fn fail(&self, message: &str) {
        *self.inner.last_error.lock() = Some(message.to_string());
        log_warning(message);
        self.changed();
    }

    fn use_path(&self, path: &str, version: &str) {
        *self.inner.path.lock() = Some(path.to_string());
        *self.inner.version.lock() = Some(version.to_string());
        self.changed();
    }

    /// The binary to run, downloading it first if needed; `None` (see
    /// [`YtDlp::last_error`]) when there is none. A newer release is looked
    /// for in the background at most every [`YtDlp::update_every`].
    pub async fn ensure(&self) -> Option<String> {
        if let Some(known) = self.path() {
            if known == "yt-dlp" || Path::new(&known).is_file() {
                self.spawn_update(false);
                return Some(known);
            }
        }
        let gen_before = self.inner.ensure_generation.load(Ordering::SeqCst);
        let _guard = self.inner.ensure_lock.lock().await;
        if self.inner.ensure_generation.load(Ordering::SeqCst) != gen_before {
            if let Some(result) = self.inner.ensure_result.lock().clone() {
                return result;
            }
        }
        let result = self.ensure_inner().await;
        *self.inner.ensure_result.lock() = Some(result.clone());
        self.inner.ensure_generation.fetch_add(1, Ordering::SeqCst);
        result
    }

    async fn ensure_inner(&self) -> Option<String> {
        if !self.enabled {
            *self.inner.last_error.lock() = Some("yt-dlp is turned off".to_string());
            return None;
        }
        let managed = self.managed_path();
        if Path::new(&managed).is_file() {
            if let Some(v) = self.version_of(&managed).await {
                self.use_path(&managed, &v);
                self.spawn_update(false);
                return Some(managed);
            }
        }
        match self.download_latest().await {
            Ok(()) => Some(managed),
            Err(e) => {
                if let Some(on_path) = self.version_of("yt-dlp").await {
                    self.use_path("yt-dlp", &on_path);
                    self.fail(&format!(
                        "could not download yt-dlp ({}); using the one on PATH",
                        e
                    ));
                    return Some("yt-dlp".to_string());
                }
                self.fail(&format!("could not download yt-dlp: {}", e));
                None
            }
        }
    }

    fn spawn_update(&self, force: bool) {
        let me = self.clone();
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::spawn(async move {
                me.update(force).await;
            });
        }
    }

    async fn version_of(&self, exe: &str) -> Option<String> {
        let fut = async {
            let output = tokio::process::Command::new(exe)
                .arg("--version")
                .kill_on_drop(true)
                .output()
                .await
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let v = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if v.is_empty() { None } else { Some(v) }
        };
        tokio::time::timeout(Duration::from_secs(20), fut)
            .await
            .ok()
            .flatten()
    }

    /// Replaces the managed copy when a newer release is out. Without
    /// `force`, at most every [`YtDlp::update_every`] (remembered across
    /// restarts).
    pub async fn update(&self, force: bool) {
        if !self.enabled {
            return;
        }
        match self.inner.update_lock.try_lock() {
            Ok(_guard) => {
                if let Err(e) = self.update_inner(force).await {
                    self.fail(&format!("yt-dlp update failed: {}", e));
                }
            }
            Err(_) => {
                // An update is already running; wait for it like the shared
                // in-flight future in the Dart implementation.
                let _guard = self.inner.update_lock.lock().await;
            }
        }
    }

    async fn update_inner(&self, force: bool) -> Result<(), YtDlpException> {
        if !force {
            let stamp = self.stamp_path();
            if Path::new(&stamp).is_file() {
                let text = tokio::fs::read_to_string(&stamp)
                    .await
                    .map_err(|e| YtDlpException::new(e.to_string()))?;
                if stamp_is_fresh(&text, Utc::now(), self.update_every) {
                    return Ok(());
                }
            }
        }
        let tag = self.latest_tag().await?;
        let managed = self.managed_path();
        let managed_version = if Path::new(&managed).is_file() {
            self.version_of(&managed).await
        } else {
            None
        };
        if managed_version.as_deref() != Some(tag.as_str()) {
            self.download(&tag).await?;
        } else {
            let version = managed_version.unwrap_or_default();
            self.use_path(&managed, &version);
            self.stamp().await;
        }
        let had_error = {
            let mut guard = self.inner.last_error.lock();
            let had = guard.is_some();
            if had {
                *guard = None;
            }
            had
        };
        if had_error {
            self.changed();
        }
        Ok(())
    }

    async fn stamp(&self) {
        let text = format_stamp(Local::now().naive_local());
        let _ = tokio::fs::write(self.stamp_path(), text).await;
    }

    /// The tag `releases/latest` redirects to.
    async fn latest_tag(&self) -> Result<String, YtDlpException> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| YtDlpException::new(e.to_string()))?;
        let url = format!("{}/latest", Self::RELEASES);
        let resp = tokio::time::timeout(Duration::from_secs(20), client.get(url.as_str()).send())
            .await
            .map_err(|_| YtDlpException::new("TimeoutException: latest release request timed out"))?
            .map_err(|e| YtDlpException::new(e.to_string()))?;
        let status = resp.status();
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let _ = tokio::time::timeout(Duration::from_secs(20), resp.bytes()).await;
        let tag = Url::parse(&location)
            .ok()
            .and_then(|u| {
                u.path_segments()
                    .and_then(|segs| segs.last().map(|s| s.to_string()))
            })
            .unwrap_or_default();
        let is_redirect = matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308);
        if !is_redirect || tag.is_empty() || tag == "latest" {
            return Err(YtDlpException::new(format!(
                "no latest release (HTTP {})",
                status.as_u16()
            )));
        }
        Ok(tag)
    }

    async fn download_latest(&self) -> Result<(), YtDlpException> {
        let tag = self.latest_tag().await?;
        self.download(&tag).await
    }

    async fn download(&self, tag: &str) -> Result<(), YtDlpException> {
        let asset = match yt_dlp_asset_name(Abi::current(), is_musl()) {
            Some(a) => a,
            None => {
                return Err(YtDlpException::new(format!(
                    "no yt-dlp build for {}",
                    Abi::current()
                )));
            }
        };
        self.inner.busy.store(true, Ordering::SeqCst);
        self.changed();
        let managed_path = self.managed_path();
        let part_path = format!("{}.part{}", managed_path, std::process::id());
        let result = self
            .download_inner(tag, asset, &managed_path, &part_path)
            .await;
        if Path::new(&part_path).is_file() {
            let _ = tokio::fs::remove_file(&part_path).await;
        }
        self.inner.busy.store(false, Ordering::SeqCst);
        self.changed();
        result
    }

    async fn download_inner(
        &self,
        tag: &str,
        asset: &str,
        managed_path: &str,
        part_path: &str,
    ) -> Result<(), YtDlpException> {
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| YtDlpException::new(e.to_string()))?;
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|e| YtDlpException::new(e.to_string()))?;
        let sums_bytes = self
            .get(
                &client,
                &format!("{}/download/{}/SHA2-256SUMS", Self::RELEASES, tag),
            )
            .await?;
        let sums_text = String::from_utf8(sums_bytes)
            .map_err(|e| YtDlpException::new(format!("FormatException: {}", e)))?;
        let sums = parse_sha256_sums(&sums_text);
        let want = sums.get(asset).cloned().ok_or_else(|| {
            YtDlpException::new(format!("{} is not in the release checksums", asset))
        })?;
        log_info(&format!("downloading yt-dlp {} ({})", tag, asset));
        let url = format!("{}/download/{}/{}", Self::RELEASES, tag, asset);
        let resp = tokio::time::timeout(Duration::from_secs(30), client.get(url.as_str()).send())
            .await
            .map_err(|_| YtDlpException::new("TimeoutException: download request timed out"))?
            .map_err(|e| YtDlpException::new(e.to_string()))?;
        let status = resp.status();
        if status.as_u16() != 200 {
            let _ = resp.bytes().await;
            return Err(YtDlpException::new(format!(
                "download HTTP {}",
                status.as_u16()
            )));
        }
        let mut file = tokio::fs::File::create(part_path)
            .await
            .map_err(|e| YtDlpException::new(e.to_string()))?;
        let mut hasher = Sha256::new();
        let mut stream = resp.bytes_stream();
        loop {
            match tokio::time::timeout(Duration::from_secs(60), stream.next()).await {
                Err(_) => {
                    return Err(YtDlpException::new(
                        "TimeoutException: download stalled for 60 s",
                    ));
                }
                Ok(None) => break,
                Ok(Some(Ok(chunk))) => {
                    hasher.update(&chunk);
                    file.write_all(&chunk)
                        .await
                        .map_err(|e| YtDlpException::new(e.to_string()))?;
                }
                Ok(Some(Err(e))) => return Err(YtDlpException::new(e.to_string())),
            }
        }
        file.flush()
            .await
            .map_err(|e| YtDlpException::new(e.to_string()))?;
        drop(file);
        let got = hex::encode(hasher.finalize());
        if got != want {
            return Err(YtDlpException::new("checksum mismatch"));
        }
        #[cfg(not(windows))]
        {
            let out = tokio::process::Command::new("chmod")
                .arg("755")
                .arg(part_path)
                .output()
                .await
                .map_err(|e| YtDlpException::new(e.to_string()))?;
            if !out.status.success() {
                return Err(YtDlpException::new(format!(
                    "chmod failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                )));
            }
        }
        let v = self
            .version_of(part_path)
            .await
            .ok_or_else(|| YtDlpException::new("the downloaded yt-dlp does not run"))?;
        #[cfg(windows)]
        {
            if Path::new(managed_path).is_file() {
                let _ = tokio::fs::remove_file(managed_path).await;
            }
        }
        tokio::fs::rename(part_path, managed_path)
            .await
            .map_err(|e| YtDlpException::new(e.to_string()))?;
        self.use_path(managed_path, &v);
        self.stamp().await;
        log_info(&format!("yt-dlp {} ready at {}", v, managed_path));
        Ok(())
    }

    async fn get(&self, client: &reqwest::Client, url: &str) -> Result<Vec<u8>, YtDlpException> {
        let resp = tokio::time::timeout(Duration::from_secs(20), client.get(url).send())
            .await
            .map_err(|_| YtDlpException::new("TimeoutException: request timed out"))?
            .map_err(|e| YtDlpException::new(e.to_string()))?;
        let status = resp.status();
        if status.as_u16() != 200 {
            let _ = resp.bytes().await;
            return Err(YtDlpException::new(format!(
                "{}: HTTP {}",
                url,
                status.as_u16()
            )));
        }
        let mut out = Vec::new();
        let mut stream = resp.bytes_stream();
        loop {
            match tokio::time::timeout(Duration::from_secs(20), stream.next()).await {
                Err(_) => return Err(YtDlpException::new("TimeoutException: response timed out")),
                Ok(None) => break,
                Ok(Some(Ok(chunk))) => out.extend_from_slice(&chunk),
                Ok(Some(Err(e))) => return Err(YtDlpException::new(e.to_string())),
            }
        }
        Ok(out)
    }

    /// Asks yt-dlp what `url` is, with cookies if any. Returns
    /// [`YtDlpException`] with yt-dlp's own reason on failure.
    pub async fn resolve(&self, url: &str) -> Result<YtDlpInfo, YtDlpException> {
        self.resolve_with_timeout(url, Duration::from_secs(25))
            .await
    }

    /// [`YtDlp::resolve`] with an explicit timeout.
    pub async fn resolve_with_timeout(
        &self,
        url: &str,
        timeout: Duration,
    ) -> Result<YtDlpInfo, YtDlpException> {
        let exe = match self.ensure().await {
            Some(exe) => exe,
            None => {
                return Err(YtDlpException::new(
                    self.last_error()
                        .unwrap_or_else(|| "yt-dlp is not available".to_string()),
                ));
            }
        };
        let args = self.resolve_args(url);
        let sw = Instant::now();
        let version = self.version().unwrap_or_else(|| "null".to_string());
        log_info(&format!(
            "resolve {} (yt-dlp {}, {})",
            log_url_text(url),
            version,
            args_for_log(&args)
        ));
        let spawn = tokio::process::Command::new(&exe)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match spawn {
            Ok(c) => c,
            Err(e) => return Err(YtDlpException::new(e.to_string())),
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let out_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut s) = stdout {
                let _ = s.read_to_end(&mut buf).await;
            }
            buf
        });
        let err_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr {
                let _ = s.read_to_end(&mut buf).await;
            }
            buf
        });
        let status = match tokio::time::timeout(timeout, child.wait()).await {
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                out_task.abort();
                err_task.abort();
                log_warning(&format!(
                    "resolve {}: no answer in {} s, killed",
                    log_url_text(url),
                    timeout.as_secs()
                ));
                return Err(YtDlpException::new(format!(
                    "yt-dlp took longer than {} s",
                    timeout.as_secs()
                )));
            }
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                out_task.abort();
                err_task.abort();
                return Err(YtDlpException::new(e.to_string()));
            }
        };
        let out_bytes = out_task.await.unwrap_or_default();
        let err_bytes = err_task.await.unwrap_or_default();
        let err_text = String::from_utf8_lossy(&err_bytes).into_owned();
        if !status.success() {
            let code = status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string());
            log_warning(&format!(
                "resolve {}: exit {} after {} ms; stderr tail:\n{}",
                log_url_text(url),
                code,
                sw.elapsed().as_millis(),
                tail(&err_text, 8)
            ));
            let text = yt_dlp_error_text(&err_text);
            let note = if may_need_sign_in(&text) {
                Some(self.cookie_note(url).await)
            } else {
                None
            };
            if let Some(n) = &note {
                log_info(&format!("resolve {}: {}", log_url_text(url), n));
            }
            return Err(YtDlpException::with_cookies(text, note));
        }
        let stdout_text = match String::from_utf8(out_bytes) {
            Ok(s) => s,
            Err(e) => {
                log_warning(&format!(
                    "resolve {}: unreadable output ({})",
                    log_url_text(url),
                    e
                ));
                return Err(YtDlpException::new(format!(
                    "unreadable yt-dlp output: {}",
                    e
                )));
            }
        };
        let parsed: Value = match serde_json::from_str(&stdout_text) {
            Ok(v) => v,
            Err(e) => {
                log_warning(&format!(
                    "resolve {}: unreadable output ({})",
                    log_url_text(url),
                    e
                ));
                return Err(YtDlpException::new(format!(
                    "unreadable yt-dlp output: {}",
                    e
                )));
            }
        };
        if !parsed.is_object() {
            log_warning(&format!(
                "resolve {}: unreadable output (not an object)",
                log_url_text(url)
            ));
            return Err(YtDlpException::new(
                "unreadable yt-dlp output: not an object",
            ));
        }
        let info = YtDlpInfo::parse(&parsed)?;
        log_info(&format!(
            "resolved {} in {} ms: {}",
            log_url_text(url),
            sw.elapsed().as_millis(),
            info.describe()
        ));
        Ok(info)
    }

    /// Which cookies a run for `url` uses and what they hold for its site
    /// ([`cookie_site`]), in plain words (D11): none; the private file and
    /// how many of its cookies are for the site; a browser, and how many
    /// cookies for the site yt-dlp could read from it (one run of yt-dlp
    /// that writes the browser's cookies to a private file in `dir`,
    /// counted and deleted at once; values are never logged).
    pub async fn cookie_note(&self, url: &str) -> String {
        let site = cookie_site(&url_host(url));
        let source = self.cookies.read_with_count(false);
        match source.as_ref() {
            None => "no cookies were used".to_string(),
            Some(CookieSource::File(file)) => {
                let count = match tokio::fs::read_to_string(&file.path).await {
                    Ok(text) => match parse_cookies(&text) {
                        Ok(cookies) => cookies
                            .iter()
                            .filter(|c| cookie_site(&c.host()) == site)
                            .count() as i64,
                        Err(_) => -1,
                    },
                    Err(_) => -1,
                };
                cookie_note_for(source.as_ref(), &site, count, None)
            }
            Some(CookieSource::Browser(browser)) => {
                let read = self.browser_cookies(browser, &site).await;
                cookie_note_for(
                    source.as_ref(),
                    &site,
                    -1,
                    Some(BrowserCookieRead {
                        count: read.count,
                        error: read.error,
                    }),
                )
            }
        }
    }

    /// How many cookies for `site` yt-dlp reads from `browser`, or why it
    /// cannot.
    async fn browser_cookies(&self, browser: &CookieBrowser, site: &str) -> BrowserCookies {
        let exe = match self.ensure().await {
            Some(exe) => exe,
            None => {
                return BrowserCookies {
                    count: -1,
                    error: Some(
                        self.last_error()
                            .unwrap_or_else(|| "yt-dlp is not available".to_string()),
                    ),
                };
            }
        };
        let jar_path = Path::new(&self.dir)
            .join(format!(".cookie-check-{}.txt", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let result: Result<BrowserCookies, String> = async {
            tokio::fs::write(&jar_path, "# Netscape HTTP Cookie File\n")
                .await
                .map_err(|e| e.to_string())?;
            #[cfg(not(windows))]
            {
                // Private before yt-dlp writes into it (it keeps the mode).
                let _out = tokio::process::Command::new("chmod")
                    .arg("600")
                    .arg(&jar_path)
                    .output()
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let spec = browser_spec(browser);
            let run = async {
                tokio::process::Command::new(&exe)
                    .arg("--ignore-config")
                    .arg("--cookies-from-browser")
                    .arg(&spec)
                    .arg("--cookies")
                    .arg(&jar_path)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .output()
                    .await
            };
            let output = match tokio::time::timeout(Duration::from_secs(30), run).await {
                Err(_) => return Err("yt-dlp took longer than 30 s reading them".to_string()),
                Ok(Err(e)) => return Err(e.to_string()),
                Ok(Ok(o)) => o,
            };
            let jar_text = tokio::fs::read_to_string(&jar_path)
                .await
                .map_err(|e| e.to_string())?;
            let cookies = parse_cookies_or_empty(&jar_text);
            let err = String::from_utf8_lossy(&output.stderr);
            if cookies.is_empty()
                && err.contains("ERROR:")
                && !err.contains("provide at least one URL")
            {
                return Ok(BrowserCookies {
                    count: -1,
                    error: Some(yt_dlp_error_text(&err)),
                });
            }
            let count = cookies
                .iter()
                .filter(|c| cookie_site(&c.host()).as_str() == site)
                .count() as i64;
            Ok(BrowserCookies { count, error: None })
        }
        .await;
        let _ = tokio::fs::remove_file(&jar_path).await;
        match result {
            Ok(r) => r,
            Err(e) => BrowserCookies {
                count: -1,
                error: Some(e),
            },
        }
    }

    /// The command line [`YtDlp::resolve`] runs.
    pub fn resolve_args(&self, url: &str) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "-J",
            "--no-playlist",
            "--no-warnings",
            "--ignore-config",
            "-f",
            PLAY_FORMAT,
            "--write-subs",
            "--sub-langs",
            PLAY_SUB_LANGS,
        ]
        .into_iter()
        .map(String::from)
        .collect();
        args.extend(self.cookie_args());
        args.push("--".to_string());
        args.push(url.to_string());
        args
    }

    fn cookie_args(&self) -> Vec<String> {
        match self.cookies.read_with_count(false) {
            Some(CookieSource::File(file)) => vec!["--cookies".to_string(), file.path],
            Some(CookieSource::Browser(browser)) => {
                vec!["--cookies-from-browser".to_string(), browser_spec(&browser)]
            }
            None => Vec::new(),
        }
    }

    /// Closes the changes stream: subscribers see it end.
    pub fn close(&self) {
        let _ = self.inner.changes.lock().take();
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct BrowserCookies {
    count: i64,
    error: Option<String>,
}

fn url_host(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default()
}

// ================================================================ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn f(
        id: &str,
        protocol: &str,
        vcodec: Option<&str>,
        acodec: Option<&str>,
        height: Option<i64>,
    ) -> Value {
        json!({
            "format_id": id,
            "protocol": protocol,
            "vcodec": vcodec,
            "acodec": acodec,
            "height": height,
            "ext": "mp4",
            "tbr": 0,
            "url": format!("https://cdn.example/{}", id),
            "http_headers": {"User-Agent": "UA"},
        })
    }

    #[test]
    fn resolved_formats_require_explicit_control_free_web_urls() {
        for bad in ["httpx://host/video", "http:relative", "https://cdn.example/video\n", "av://lavfi:color"] {
            let mut format = f("video", "https", Some("avc1"), Some("mp4a"), Some(720));
            format["url"] = json!(bad);
            assert!(!http_url(&format), "{bad:?}");
            assert!(!pieces_url(&format), "{bad:?}");
            assert!(YtDlpFormat::from_value(&format).is_none(), "{bad:?}");
            assert!(play_url(format.as_object().unwrap()).is_none(), "{bad:?}");
            format["protocol"] = json!("http_dash_segments");
            format["manifest_url"] = json!(bad);
            assert!(play_url(format.as_object().unwrap()).is_none(), "{bad:?}");
        }
        assert!(safe_web_url("https://cdn.example/video.mp4"));
    }

    fn with_ext_tbr(mut v: Value, ext: &str, tbr: i64) -> Value {
        v["ext"] = json!(ext);
        v["tbr"] = json!(tbr);
        v
    }

    fn fmt_json(v: &Value) -> YtDlpFormat {
        YtDlpFormat::from_value(v).unwrap()
    }

    fn youtube_formats() -> Vec<Value> {
        vec![
            with_ext_tbr(
                f("139", "https", Some("none"), Some("mp4a.40.5"), None),
                "m4a",
                49,
            ),
            with_ext_tbr(
                f("140", "https", Some("none"), Some("mp4a.40.2"), None),
                "m4a",
                129,
            ),
            with_ext_tbr(
                f("140-drc", "https", Some("none"), Some("mp4a.40.2"), None),
                "m4a",
                129,
            ),
            with_ext_tbr(
                f("251", "https", Some("none"), Some("opus"), None),
                "webm",
                135,
            ),
            with_ext_tbr(
                f("248", "https", Some("vp9"), Some("none"), Some(1080)),
                "webm",
                2600,
            ),
            f(
                "137",
                "https",
                Some("avc1.640028"),
                Some("none"),
                Some(1080),
            ),
            {
                let mut v = with_ext_tbr(
                    f(
                        "299",
                        "https",
                        Some("avc1.64002a"),
                        Some("none"),
                        Some(1080),
                    ),
                    "mp4",
                    6000,
                );
                v["downloader_options"] = json!({"http_chunk_size": 10485760});
                v
            },
            with_ext_tbr(
                f(
                    "401",
                    "https",
                    Some("av01.0.12M.08"),
                    Some("none"),
                    Some(2160),
                ),
                "mp4",
                18000,
            ),
            f("96", "m3u8_native", Some("avc1"), Some("mp4a"), Some(1080)),
        ]
    }

    #[test]
    fn single_file_pick_prefers_tallest_progressive_mp4() {
        let formats = vec![
            f("hls-audio", "m3u8_native", Some("none"), None, None),
            with_ext_tbr(f("http-256", "https", None, None, Some(270)), "mp4", 256),
            with_ext_tbr(f("http-2176", "https", None, None, Some(598)), "mp4", 2176),
            with_ext_tbr(f("http-832", "https", None, None, Some(360)), "mp4", 832),
            f(
                "hls-430",
                "m3u8_native",
                Some("avc1"),
                Some("none"),
                Some(598),
            ),
        ];
        let picked = pick_single_file(&formats, 1080).unwrap();
        assert_eq!(
            (picked.id.as_str(), picked.height),
            ("http-2176", Some(598))
        );
        assert_eq!(picked.headers.len(), 1);
        assert_eq!(
            picked.headers.get("User-Agent").map(String::as_str),
            Some("UA")
        );

        let split_or_hls = vec![
            with_ext_tbr(
                f("140", "https", Some("none"), Some("mp4a"), None),
                "m4a",
                0,
            ),
            f("137", "https", Some("avc1"), Some("none"), Some(1080)),
            f("96", "m3u8_native", Some("avc1"), Some("mp4a"), Some(1080)),
        ];
        assert!(pick_single_file(&split_or_hls, 1080).is_none());
    }

    #[test]
    fn single_file_pick_height_rule_and_tie_breaks() {
        let mut four_k = f("4k", "https", Some("vp9"), Some("opus"), Some(2160));
        four_k["ext"] = json!("webm");
        let formats = vec![
            four_k,
            f("720", "https", Some("avc1"), Some("mp4a"), Some(720)),
            with_ext_tbr(
                f("1080mkv", "https", Some("avc1"), Some("mp4a"), Some(1080)),
                "mkv",
                0,
            ),
            f("1080", "https", Some("avc1"), Some("mp4a"), Some(1080)),
        ];
        assert_eq!(pick_single_file(&formats, 1080).unwrap().id, "1080");

        let formats = vec![
            with_ext_tbr(
                f("4k", "https", Some("vp9"), Some("opus"), Some(2160)),
                "webm",
                0,
            ),
            with_ext_tbr(
                f("1440", "https", Some("vp9"), Some("opus"), Some(1440)),
                "webm",
                0,
            ),
        ];
        assert_eq!(pick_single_file(&formats, 1080).unwrap().id, "1440");
    }

    #[test]
    fn info_parse_playlist_uses_first_entry_and_metadata() {
        let info = YtDlpInfo::parse(&json!({
            "_type": "playlist",
            "entries": [{
                "title": "a girl. - https://t.co/x",
                "uploader": "a girl.",
                "duration": 6.3,
                "thumbnail": "https://pbs/x.jpg",
                "extractor_key": "Twitter",
                "formats": [f("http-2176", "https", None, None, Some(598))],
            }],
        }))
        .unwrap();
        assert_eq!(info.title, "a girl. - https://t.co/x");
        assert_eq!(info.uploader, "a girl.");
        assert_eq!(info.duration, Some(6.3));
        assert_eq!(info.thumbnail.as_deref(), Some("https://pbs/x.jpg"));
        assert_eq!(info.extractor, "Twitter");
        assert_eq!(info.tracks.len(), 1);
        assert_eq!(info.tracks[0].format.id, "http-2176");

        let err = YtDlpInfo::parse(&json!({"_type": "playlist", "entries": []})).unwrap_err();
        assert_eq!(err.message, "the page has no videos");
    }

    #[test]
    fn info_parse_fallbacks_and_top_level_format() {
        let info = YtDlpInfo::parse(&json!({
            "fulltitle": "Full",
            "title": "   ",
            "channel": "Chan",
            "extractor": "Generic",
            "webpage_url": "https://x/page",
            "duration": 12,
            "is_live": false,
            "live_status": "is_live",
            "url": "https://video/x.mp4",
            "protocol": "https",
            "formats": [],
        }))
        .unwrap();
        assert_eq!(info.title, "Full");
        assert_eq!(info.uploader, "Chan");
        assert_eq!(info.extractor, "Generic");
        assert_eq!(info.webpage_url, "https://x/page");
        assert_eq!(info.duration, Some(12.0));
        assert!(info.is_live);
        assert!(info.tracks.is_empty());
        assert!(info.thumbnail.is_none());

        let info = YtDlpInfo::parse(&json!({
            "title": "T", "url": "https://video/x.mp4", "protocol": "https", "ext": "mp4", "height": 720,
            "vcodec": "avc1", "acodec": "mp4a",
        }))
        .unwrap();
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats.get("").unwrap().id, "");
        assert!(info.play.is_some());
        assert_eq!(info.tracks.len(), 1);
        assert_eq!(info.tracks[0].kind, "");
        assert_eq!(info.tracks[0].format.height, Some(720));

        let info = YtDlpInfo::parse(&json!({
            "title": "T",
            "formats": [f("hls", "m3u8_native", Some("avc1"), Some("mp4a"), Some(720))],
        }))
        .unwrap();
        assert_eq!(info.formats.len(), 1);
        assert!(info.formats.get("hls").unwrap().is_pieces());
        assert_eq!(info.formats.get("hls").unwrap().height, Some(720));
    }

    #[test]
    fn youtube_tracks_are_hevc_av1_vp9_h264_rules_and_drc() {
        let youtube = youtube_formats();
        let tracks = pick_tracks(&youtube, 1080);
        assert_eq!(tracks.len(), 2);
        assert_eq!(
            (tracks[0].kind.as_str(), tracks[0].format.id.as_str()),
            ("video", "248")
        );
        assert_eq!(
            (tracks[1].kind.as_str(), tracks[1].format.id.as_str()),
            ("audio", "140")
        );
        let parsed = YtDlpInfo::parse(&json!({"title": "x", "formats": youtube.clone()})).unwrap();
        assert_eq!(
            parsed.formats.get("299").and_then(|f| f.chunk_size),
            Some(10485760)
        );
        assert_eq!(parsed.formats.get("137").and_then(|f| f.height), Some(1080));

        let single = f("22", "https", Some("avc1"), Some("mp4a"), Some(720));
        let mut formats = vec![single];
        formats.extend(youtube.clone());
        assert_eq!(
            pick_tracks(&formats, 1080)
                .iter()
                .map(|t| t.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["video", "audio"]
        );

        let mut formats = vec![f("18", "https", Some("avc1"), Some("mp4a"), Some(1080))];
        formats.extend(youtube.clone());
        let tracks = pick_tracks(&formats, 1080);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].format.id, "18");
        assert_eq!(tracks[0].kind, "");

        let hls = pick_tracks(
            &[f(
                "96",
                "m3u8_native",
                Some("avc1"),
                Some("mp4a"),
                Some(1080),
            )],
            1080,
        );
        assert_eq!(hls.len(), 1);
        assert!(hls[0].format.is_pieces());
        assert_eq!(hls[0].kind, "video");

        assert!(
            pick_tracks(
                &[f("96", "rtmp", Some("avc1"), Some("mp4a"), Some(1080))],
                1080
            )
            .is_empty()
        );

        let live =
            YtDlpInfo::parse(&json!({"title": "x", "is_live": true, "formats": youtube.clone()}))
                .unwrap();
        assert!(live.is_live);
        assert!(live.tracks.is_empty());
        assert!(
            YtDlpInfo::parse(&json!({"title": "x", "live_status": "is_upcoming"}))
                .unwrap()
                .is_live
        );

        let drc = pick_tracks(&[youtube[2].clone(), youtube[4].clone()], 1080);
        assert_eq!(
            drc.iter().map(|t| t.format.id.as_str()).collect::<Vec<_>>(),
            vec!["248", "140-drc"]
        );
    }

    #[test]
    fn pieces_only_without_a_file_and_dash_fragments() {
        let tweet = vec![
            with_ext_tbr(
                f(
                    "hls-audio-128000-Audio",
                    "m3u8_native",
                    Some("none"),
                    None,
                    None,
                ),
                "mp4",
                128,
            ),
            with_ext_tbr(
                f(
                    "hls-430",
                    "m3u8_native",
                    Some("avc1.64001F"),
                    Some("none"),
                    Some(598),
                ),
                "mp4",
                430,
            ),
        ];
        let tracks = pick_tracks(&tweet, 1080);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].kind, "video");
        assert_eq!(tracks[0].format.id, "hls-430");
        assert!(tracks[0].format.is_pieces());
        assert_eq!(tracks[1].kind, "audio");
        assert_eq!(tracks[1].format.id, "hls-audio-128000-Audio");
        assert!(tracks[1].format.is_pieces());

        let mut with_byte = tweet.clone();
        with_byte.push(f("http-832", "https", None, None, Some(360)));
        let picked = pick_tracks(&with_byte, 1080);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].format.id, "http-832");

        let mut dash = f(
            "v",
            "http_dash_segments",
            Some("avc1"),
            Some("none"),
            Some(1080),
        );
        dash["fragment_base_url"] = json!("https://cdn.example/b/");
        dash["fragments"] = json!([
            {"path": "init.mp4"},
            {"path": "s1.m4s", "duration": 4.0},
            {"url": "https://other.example/s2.m4s", "duration": 2.5}
        ]);
        let mut dash_audio = f("a", "http_dash_segments", Some("none"), Some("mp4a"), None);
        dash_audio["fragments"] = json!([{"url": "https://cdn.example/a", "duration": 6.5}]);
        let tracks = pick_tracks(&[dash, dash_audio], 1080);
        assert_eq!(tracks.len(), 2);
        let frags = tracks[0].format.fragments.as_ref().unwrap();
        assert_eq!(frags.len(), 3);
        assert_eq!(frags[0].url.as_str(), "https://cdn.example/b/init.mp4");
        assert_eq!(frags[0].duration, None);
        assert_eq!(frags[1].url.as_str(), "https://cdn.example/b/s1.m4s");
        assert_eq!(frags[1].duration, Some(4.0));
        assert_eq!(frags[2].url.as_str(), "https://other.example/s2.m4s");
        assert_eq!(frags[2].duration, Some(2.5));
        assert_eq!(
            tracks[1].format.fragments.as_ref().unwrap()[0].duration,
            Some(6.5)
        );

        let muxed = f("m", "m3u8_native", Some("avc1"), Some("mp4a"), Some(720));
        let mut formats = vec![muxed];
        formats.extend(tweet);
        let picked = pick_tracks(&formats, 1080);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].format.id, "m");
        assert_eq!(picked[0].kind, "video");

        // DASH fragments that are not plain http(s) reject the format.
        let mut bad_dash = f(
            "bad-dash",
            "http_dash_segments",
            Some("avc1"),
            Some("mp4a"),
            Some(720),
        );
        bad_dash["fragment_base_url"] = json!("ftp://cdn.example/b/");
        bad_dash["fragments"] = json!([{"path": "init.mp4"}]);
        assert!(pick_tracks(&[bad_dash], 1080).is_empty());
    }

    #[test]
    fn codec_order_and_audio_preferences() {
        let audio = f("140", "https", Some("none"), Some("mp4a.40.2"), None);
        let pick = |codecs: &[&str]| -> String {
            let mut formats: Vec<Value> = codecs
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    f(
                        &format!("v{}", i),
                        "https",
                        Some(*c),
                        Some("none"),
                        Some(1080),
                    )
                })
                .collect();
            formats.push(audio.clone());
            pick_split(&formats, 1080).unwrap().0.id
        };
        assert_eq!(
            pick(&[
                "avc1.640033",
                "vp09.00.40.08",
                "av01.0.08M.08",
                "hvc1.1.6.L12"
            ]),
            "v3"
        );
        assert_eq!(
            pick(&["avc1.640033", "vp09.00.40.08", "av01.0.08M.08"]),
            "v2"
        );
        assert_eq!(pick(&["avc1.640033", "vp09.00.40.08"]), "v1");

        let video = f("v", "https", Some("avc1"), Some("none"), Some(1080));
        let audio_format =
            |id: &str, ext: &str, acodec: &str, tbr: i64, lang: Option<i64>| -> Value {
                let mut v =
                    with_ext_tbr(f(id, "https", Some("none"), Some(acodec), None), ext, tbr);
                if let Some(l) = lang {
                    v["language_preference"] = json!(l);
                }
                v
            };
        let formats = vec![
            video.clone(),
            audio_format("drc-high", "m4a", "mp4a.40.2", 999, Some(10)),
            audio_format("orig-low", "m4a", "mp4a.40.2", 64, Some(1)),
            audio_format("orig-high", "m4a", "mp4a.40.2", 128, Some(1)),
            audio_format("opus", "webm", "opus", 160, Some(1)),
        ];
        assert_eq!(pick_split(&formats, 1080).unwrap().1.id, "orig-high");

        let formats = vec![
            video.clone(),
            audio_format("opus", "webm", "opus", 160, None),
            audio_format("aac", "m4a", "mp4a.40.2", 128, None),
        ];
        assert_eq!(pick_split(&formats, 1080).unwrap().1.id, "aac");

        let formats = vec![
            video,
            audio_format("m4a-drc", "m4a", "mp4a.40.2", 128, None),
        ];
        assert_eq!(pick_split(&formats, 1080).unwrap().1.id, "m4a-drc");
    }

    #[test]
    fn drm_and_non_http_formats_are_not_relayable() {
        let mut drm = f("drm", "https", Some("avc1"), Some("mp4a"), Some(720));
        drm["has_drm"] = json!(true);
        let mut drm_pieces = f(
            "drm-hls",
            "m3u8_native",
            Some("avc1"),
            Some("mp4a"),
            Some(720),
        );
        drm_pieces["has_drm"] = json!(true);
        let mut bad_url = f("bad", "https", Some("avc1"), Some("mp4a"), Some(720));
        bad_url["url"] = json!("file:///tmp/x.mp4");
        let dash_no_frags = f(
            "dash",
            "http_dash_segments",
            Some("avc1"),
            Some("mp4a"),
            Some(720),
        );
        let formats = vec![
            drm,
            drm_pieces,
            bad_url,
            dash_no_frags,
            f("ok", "https", Some("avc1"), Some("mp4a"), Some(720)),
        ];
        let info = YtDlpInfo::parse(&json!({"title": "x", "formats": formats})).unwrap();
        assert_eq!(
            info.formats.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["ok"]
        );
        assert_eq!(info.tracks.len(), 1);
        assert_eq!(info.tracks[0].format.id, "ok");

        let mut drm_dash = f(
            "drm-dash",
            "http_dash_segments",
            Some("avc1"),
            Some("mp4a"),
            Some(720),
        );
        drm_dash["fragments"] = json!([{"url": "https://cdn.example/f.m4s", "duration": 2.0}]);
        drm_dash["has_drm"] = json!(true);
        assert!(pick_tracks(&[drm_dash], 1080).is_empty());
    }

    #[test]
    fn formats_and_player_carry_headers_cookies_and_subtitles() {
        const COOKIES: &str = "SESSDATA=abc; Domain=.bilibili.com; Path=/; Secure; Expires=1999999999; buvid3=xyz; Domain=.bilibili.com";
        let mk = |id: &str, vcodec: &str, acodec: &str, height: Option<i64>| -> Value {
            json!({
                "format_id": id,
                "url": format!("https://cdn/{}.m4s", id),
                "protocol": "https",
                "ext": "mp4",
                "vcodec": vcodec,
                "acodec": acodec,
                "height": height,
                "http_headers": {"Referer": "https://www.bilibili.com/", "User-Agent": "UA"},
                "cookies": COOKIES,
            })
        };
        let v = mk("30080", "avc1.640032", "none", Some(1080));
        let a = mk("30280", "none", "mp4a.40.2", None);
        let info = YtDlpInfo::parse(&json!({
            "title": "Page",
            "formats": [v.clone(), a.clone()],
            "requested_formats": [v.clone(), a.clone()],
        }))
        .unwrap();
        let want = [
            ("Referer", "https://www.bilibili.com/"),
            ("User-Agent", "UA"),
            ("Cookie", "SESSDATA=abc; buvid3=xyz"),
        ];
        assert_eq!(
            info.tracks
                .iter()
                .map(|t| t.format.id.as_str())
                .collect::<Vec<_>>(),
            vec!["30080", "30280"]
        );
        for t in &info.tracks {
            assert_eq!(t.format.headers.len(), 3, "{}", t.kind);
            for (k, val) in want {
                assert_eq!(t.format.headers.get(k).map(String::as_str), Some(val));
            }
        }
        let play = info.play.as_ref().unwrap();
        assert_eq!(play.headers.len(), 3);
        for (k, val) in want {
            assert_eq!(play.headers.get(k).map(String::as_str), Some(val));
        }
        let desc = info.formats.get("30080").unwrap().describe();
        assert!(!desc.contains("SESSDATA"), "the log names headers only");

        let fmt = fmt_json(&json!({
            "format_id": "x", "url": "https://x/f", "protocol": "https", "ext": "mp4",
            "http_headers": {"X-N": 5},
        }));
        assert_eq!(fmt.headers.get("X-N").map(String::as_str), Some("5"));
        assert_eq!(fmt.protocol, "https");
    }

    #[test]
    fn player_parse_picks_formats_headers_subtitles_without_danmaku() {
        let split = YtDlpInfo::parse(&json!({
            "title": "Page",
            "formats": [],
            "requested_formats": [
                {
                    "format_id": "v", "url": "https://cdn/v.m4s", "protocol": "https",
                    "http_headers": {"Referer": "https://www.bilibili.com/", "User-Agent": "UA"},
                    "cookies": "SESSDATA=abc; Domain=.bilibili.com; Path=/; Secure; Expires=1999999999; buvid3=xyz; Domain=.bilibili.com",
                },
                {
                    "format_id": "a", "url": "https://cdn/a.m4s", "protocol": "https",
                    "http_headers": {"Referer": "other"},
                },
            ],
            "requested_subtitles": {
                "ai-en":{"ext":"srt","data":"inline text"},"zh-CN": {"url": "https://subs/zh.vtt", "ext": "vtt", "name": "Chinese"},
                "danmaku": {"url": "https://comment/1.xml", "ext": "xml"},
            },
        }))
        .unwrap();
        let play = split.play.unwrap();
        assert_eq!(play.inline_srt, [("ai-en".into(), "inline text".into())]);
        assert_eq!(play.urls, vec!["https://cdn/v.m4s", "https://cdn/a.m4s"]);
        assert_eq!(
            play.mpv_url(),
            "edl://!no_clip;%17%https://cdn/v.m4s;!new_stream;!no_clip;%17%https://cdn/a.m4s"
        );
        assert_eq!(
            play.headers.get("Cookie").map(String::as_str),
            Some("SESSDATA=abc; buvid3=xyz")
        );
        assert_eq!(
            play.headers.get("Referer").map(String::as_str),
            Some("https://www.bilibili.com/")
        );
        assert_eq!(
            play.headers.get("User-Agent").map(String::as_str),
            Some("UA")
        );
        assert_eq!(play.subtitles.len(), 1);
        let s = &play.subtitles[0];
        assert_eq!(
            (s.lang.as_str(), s.name.as_str(), s.url.as_str()),
            ("zh-CN", "Chinese", "https://subs/zh.vtt")
        );
        assert_eq!(s.ext, "vtt");

        let single = YtDlpInfo::parse(&json!({
            "title": "Tweet", "url": "https://video.twimg.com/v.mp4", "protocol": "https", "ext": "mp4",
            "http_headers": {"User-Agent": "UA"},
        }))
        .unwrap()
        .play
        .unwrap();
        assert_eq!(single.mpv_url(), "https://video.twimg.com/v.mp4");
        assert_eq!(
            single.headers.get("User-Agent").map(String::as_str),
            Some("UA")
        );

        let hls = YtDlpInfo::parse(&json!({
            "title": "Live", "is_live": true,
            "requested_formats": [{"url": "https://x/live.m3u8", "protocol": "m3u8_native"}],
        }))
        .unwrap();
        assert!(hls.is_live);
        assert_eq!(hls.play.unwrap().mpv_url(), "https://x/live.m3u8");

        let dash = YtDlpInfo::parse(&json!({
            "title": "DASH",
            "requested_formats": [{
                "url": "https://x/f", "protocol": "http_dash_segments", "manifest_url": "https://x/m.mpd"
            }],
        }))
        .unwrap();
        assert_eq!(dash.play.unwrap().mpv_url(), "https://x/m.mpd");

        assert!(
            YtDlpInfo::parse(&json!({"title": "none", "formats": []}))
                .unwrap()
                .play
                .is_none()
        );
        assert!(
            YtDlpInfo::parse(&json!({"title": "rtmp", "url": "rtmp://x/y", "protocol": "rtmp"}))
                .unwrap()
                .play
                .is_none()
        );
        assert!(
            YtDlpPlay::parse(&json!({
                "requested_formats": [{"url": "https://x/f", "protocol": "http_dash_segments"}]
            }))
            .is_none()
        );
        assert!(
            YtDlpPlay::parse(&json!({
                "requested_formats": [{"url": "rtmp://x/f", "protocol": "https"}]
            }))
            .is_none()
        );
        assert!(YtDlpPlay::parse(&json!({"requested_formats": []})).is_none());
        assert!(
            YtDlpPlay::parse(&json!({
                "requested_subtitles": {"en": {"url": "https://s/en.vtt", "ext": "vtt"}},
                "requested_formats": [{
                    "url": "https://x/v", "protocol": "https",
                }],
            }))
            .map(|p| p.subtitles.len())
                == Some(1)
        );

        // Subtitles: xml/json and missing/non-string URLs are skipped.
        let play = YtDlpPlay::parse(&json!({
            "requested_formats": [{"url": "https://x/v", "protocol": "https"}],
            "requested_subtitles": {
                "a": {"url": "https://s/a.vtt", "ext": "vtt", "name": "A"},
                "b": {"url": "https://s/b.srt", "ext": "srt"},
                "c": {"url": "https://s/c.xml", "ext": "xml"},
                "d": {"url": "https://s/d.json", "ext": "json"},
                "e": {"ext": "vtt"},
                "f": {"url": 5, "ext": "vtt"},
                "g": 5,
            },
        }))
        .unwrap();
        assert_eq!(
            play.subtitles
                .iter()
                .map(|s| s.lang.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(play.subtitles[1].name, "");
        assert_eq!(play.subtitles[1].ext, "srt");

        assert_eq!(cookie_header_of(None), "");
        assert_eq!(
            cookie_header_of(Some(&json!("a=1; Path=/; HttpOnly; b=2=3"))),
            "a=1; b=2=3"
        );
        assert_eq!(cookie_header_of(Some(&json!("   "))), "");
        assert_eq!(
            cookie_header_of(Some(&json!("a=1; Domain=.x.com; PATH=/; mac=2"))),
            "a=1; mac=2"
        );
        assert_eq!(cookie_header_of(Some(&json!(5))), "");
    }

    #[test]
    fn release_checksums_assets_and_error_text() {
        let sum_a = "a".repeat(64);
        let sum_b = "B".repeat(64);
        let sum_b_lower = sum_b.to_lowercase();
        let sum_c = "c".repeat(64);
        let text = format!(
            "{}  yt-dlp\n{}  yt-dlp.exe\ngarbage\n{} *yt-dlp_linux\n",
            sum_a, sum_b, sum_c
        );
        let sums = parse_sha256_sums(&text);
        assert_eq!(sums.len(), 3);
        assert_eq!(sums.get("yt-dlp").map(String::as_str), Some(sum_a.as_str()));
        assert_eq!(
            sums.get("yt-dlp.exe").map(String::as_str),
            Some(sum_b_lower.as_str())
        );
        assert_eq!(
            sums.get("yt-dlp_linux").map(String::as_str),
            Some(sum_c.as_str())
        );

        assert_eq!(
            yt_dlp_asset_name(Abi::LinuxX64, false),
            Some("yt-dlp_linux")
        );
        assert_eq!(
            yt_dlp_asset_name(Abi::LinuxX64, true),
            Some("yt-dlp_musllinux")
        );
        assert_eq!(
            yt_dlp_asset_name(Abi::LinuxArm64, true),
            Some("yt-dlp_musllinux_aarch64")
        );
        assert_eq!(
            yt_dlp_asset_name(Abi::LinuxArm64, false),
            Some("yt-dlp_linux_aarch64")
        );
        assert_eq!(
            yt_dlp_asset_name(Abi::WindowsX64, false),
            Some("yt-dlp.exe")
        );
        assert_eq!(
            yt_dlp_asset_name(Abi::WindowsArm64, false),
            Some("yt-dlp_arm64.exe")
        );
        assert_eq!(
            yt_dlp_asset_name(Abi::WindowsIA32, false),
            Some("yt-dlp_x86.exe")
        );
        assert_eq!(
            yt_dlp_asset_name(Abi::MacosX64, false),
            Some("yt-dlp_macos")
        );
        assert_eq!(
            yt_dlp_asset_name(Abi::MacosArm64, false),
            Some("yt-dlp_macos")
        );
        assert_eq!(yt_dlp_asset_name(Abi::AndroidArm, false), None);
        assert_eq!(yt_dlp_asset_name(Abi::AndroidArm64, false), None);
        assert_eq!(Abi::LinuxX64.to_string(), "Abi.linuxX64");

        assert_eq!(
            yt_dlp_error_text(
                "WARNING: x\nERROR: [twitter] 123: No video could be found in this tweet\n"
            ),
            "No video could be found in this tweet"
        );
        assert_eq!(
            yt_dlp_error_text("ERROR: Unsupported URL: https://example.com/"),
            "Unsupported URL: https://example.com/"
        );
        assert_eq!(yt_dlp_error_text(""), "yt-dlp failed");
        assert_eq!(
            yt_dlp_error_text("WARNING: a\nlast line\nERROR: boom\n"),
            "boom"
        );
        assert_eq!(
            yt_dlp_error_text(
                "[BiliBili] BV1x: Unable to download webpage: HTTP Error 412: Precondition Failed"
            ),
            "Unable to download webpage: HTTP Error 412: Precondition Failed"
        );
        assert_eq!(yt_dlp_error_text("odd failure"), "odd failure");
        assert_eq!(YtDlpException::new("oops").to_string(), "oops");
    }

    #[test]
    fn args_paths_tail_stamp_and_musl_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().into_owned();
        let y = YtDlp::new(dir_str.clone());
        assert_eq!(y.dir, dir_str);
        assert!(y.enabled);
        assert_eq!(y.update_every, Duration::from_secs(24 * 60 * 60));
        let base = vec![
            "-J",
            "--no-playlist",
            "--no-warnings",
            "--ignore-config",
            "-f",
            PLAY_FORMAT,
            "--write-subs",
            "--sub-langs",
            PLAY_SUB_LANGS,
            "--",
            "U",
        ];
        assert_eq!(
            y.resolve_args("U"),
            base.iter().map(|s| s.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(
            args_for_log(&y.resolve_args("U")),
            format!(
                "-J --no-playlist --no-warnings --ignore-config -f {} --write-subs --sub-langs {}",
                PLAY_FORMAT, PLAY_SUB_LANGS
            )
        );

        let cookies_path = dir.path().join("cookies.txt");
        std::fs::write(
            &cookies_path,
            ".bilibili.com\tTRUE\t/\tTRUE\t0\tSESSDATA\tx\n",
        )
        .unwrap();
        let args = y.resolve_args("U");
        assert_eq!(args.len(), 13);
        assert_eq!(args[9], "--cookies");
        assert_eq!(args[10], cookies_path.to_string_lossy().into_owned());
        assert_eq!(args[11], "--");
        assert_eq!(args[12], "U");
        let logged = args_for_log(&args);
        assert_eq!(
            logged,
            format!(
                "-J --no-playlist --no-warnings --ignore-config -f {} --write-subs --sub-langs {} --cookies <file>",
                PLAY_FORMAT, PLAY_SUB_LANGS
            )
        );
        assert!(!logged.contains("cookies.txt"));
        std::fs::remove_file(&cookies_path).unwrap();

        std::fs::write(dir.path().join("cookies-browser"), "firefox:work").unwrap();
        let args = y.resolve_args("U");
        assert_eq!(args[9], "--cookies-from-browser");
        assert_eq!(args[10], "firefox:work");
        assert_eq!(args[11], "--");
        assert_eq!(args[12], "U");
        let logged = args_for_log(&args);
        assert!(logged.ends_with("--cookies-from-browser <browser>"));
        assert!(!logged.contains("firefox"));
        assert!(!logged.contains(" -- "));
        std::fs::remove_file(dir.path().join("cookies-browser")).unwrap();

        assert_eq!(args_for_log(&["--cookies"]), "--cookies");
        assert_eq!(
            args_for_log(&["-J", "--", "secret", "--cookies", "x"]),
            "-J"
        );
        assert_eq!(
            args_for_log(&["--cookies-from-browser", "firefox"]),
            "--cookies-from-browser <browser>"
        );

        assert_eq!(tail("a\n\n  b\nc\nd\r\n", 2), "    c\n    d");
        assert_eq!(tail(" \n\n", 8), "");
        assert!(y.managed_path().ends_with(if cfg!(windows) {
            "yt-dlp.exe"
        } else {
            "yt-dlp"
        }));

        let now = Utc::now();
        let stamp = format_stamp(Local::now().naive_local());
        assert!(stamp_is_fresh(&stamp, now, Duration::from_secs(3600)));
        assert!(stamp_is_fresh(
            &now.to_rfc3339(),
            now,
            Duration::from_secs(60)
        ));
        assert!(!stamp_is_fresh(
            &now.to_rfc3339(),
            now + chrono::Duration::seconds(120),
            Duration::from_secs(60)
        ));
        assert!(stamp_is_fresh(
            &now.to_rfc3339(),
            now - chrono::Duration::seconds(120),
            Duration::from_secs(60)
        ));
        assert!(!stamp_is_fresh("not a time", now, Duration::from_secs(60)));

        let musl_dir = tempfile::tempdir().unwrap();
        assert!(!musl_in_dir(musl_dir.path()));
        std::fs::write(musl_dir.path().join("ld-musl-x86_64.so.1"), b"").unwrap();
        assert!(musl_in_dir(musl_dir.path()));
        assert!(!musl_in_dir(Path::new("/definitely/not/a/dir")));
    }

    #[test]
    fn format_constructors_and_public_helpers() {
        let url = Url::parse("https://cdn.example/x").unwrap();
        let mut fmt = YtDlpFormat::new("x", url);
        fmt.height = Some(720);
        let track = YtDlpTrack::new("video", fmt);
        assert_eq!(track.kind, "video");
        let play = YtDlpPlay::new(vec!["https://cdn.example/x".to_string()]);
        assert_eq!(play.mpv_url(), "https://cdn.example/x");
        assert_eq!(YtDlpSubtitle::new("en", "https://s/en.vtt").lang, "en");
        assert_eq!(
            YtDlpSubtitle::new("en", "https://s/en.vtt")
                .with_name_ext("English", "vtt")
                .name,
            "English"
        );
        let info = YtDlpInfo::new("Title");
        assert_eq!(info.title, "Title");
        assert_eq!(
            info.describe(),
            ", ? s, 0 relayable formats; tracks: nothing a relay can read"
        );

        let described = fmt_json(&json!({
            "format_id": "299", "url": "https://cdn.example/x?token=secret",
            "protocol": "https", "ext": "mp4", "height": 1080,
            "http_headers": {"User-Agent": "UA"},
            "downloader_options": {"http_chunk_size": 10485760},
        }));
        assert_eq!(
            described.describe(),
            "299 https mp4 1080p @cdn.example headers=[User-Agent] chunk=10485760"
        );
        assert!(!described.describe().contains("token"));
    }

    #[tokio::test]
    async fn disabled_manager_reports_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let y = YtDlp::with_options(
            dir.path().to_string_lossy().to_string(),
            false,
            Duration::from_secs(86400),
        );
        assert_eq!(y.ensure().await, None);
        assert_eq!(y.last_error().as_deref(), Some("yt-dlp is turned off"));
        y.update(false).await;
        assert_eq!(y.last_error().as_deref(), Some("yt-dlp is turned off"));
    }

    #[cfg(unix)]
    fn write_fake_ytdlp(dir: &Path, script: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("yt-dlp");
        std::fs::write(&p, script).unwrap();
        let mut perm = std::fs::metadata(&p).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&p, perm).unwrap();
        p
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_resolve_and_cookie_note_with_stand_in_ytdlp() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
case "$1" in --version) echo 2099.01.01; exit 0;; esac
jar=""; prev=""
for a in "$@"; do [ "$prev" = "--cookies" ] && jar="$a"; prev="$a"; done
case "$*" in *-J*) echo "ERROR: [BiliBili] BV1: No video formats found!" >&2; exit 1;; esac
printf '# Netscape HTTP Cookie File\n.bilibili.com\tTRUE\t/\tTRUE\t2000000000\tSESSDATA\tx\n.bilibili.com\tTRUE\t/\tFALSE\t2000000000\tbuvid3\ty\n.other.org\tTRUE\t/\tFALSE\t0\ta\tb\n' > "$jar"
echo "Extracted 3 cookies from firefox" >&2
echo "yt-dlp: error: You must provide at least one URL." >&2; exit 2
"#;
        write_fake_ytdlp(dir.path(), script);
        std::fs::write(
            dir.path().join("last-check"),
            format_stamp(Local::now().naive_local()),
        )
        .unwrap();
        let y = YtDlp::with_options(
            dir.path().to_string_lossy().to_string(),
            true,
            Duration::from_secs(86400 * 9999),
        );
        let exe = y.ensure().await;
        assert_eq!(exe, Some(y.managed_path()));
        assert_eq!(y.version().as_deref(), Some("2099.01.01"));
        assert_eq!(y.path(), Some(y.managed_path()));
        assert!(y.last_error().is_none());

        const PAGE: &str = "https://www.bilibili.com/video/BV1";
        let err = y.resolve(PAGE).await.unwrap_err();
        assert!(err.message.contains("No video formats found"));
        assert_eq!(err.cookies.as_deref(), Some("no cookies were used"));

        std::fs::write(
            dir.path().join("cookies.txt"),
            ".youtube.com\tTRUE\t/\tFALSE\t0\tSID\tv\n",
        )
        .unwrap();
        let err = y.resolve(PAGE).await.unwrap_err();
        assert_eq!(
            err.cookies.as_deref(),
            Some("used the cookies file, which has none for bilibili.com")
        );

        std::fs::remove_file(dir.path().join("cookies.txt")).unwrap();
        std::fs::write(dir.path().join("cookies-browser"), "firefox").unwrap();
        let err = y.resolve(PAGE).await.unwrap_err();
        assert!(err.message.contains("No video formats found"));
        assert_eq!(
            err.cookies.as_deref(),
            Some("used Firefox's cookies (2 for bilibili.com: that account may not see it)")
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("cookie-check"))
            .collect();
        assert!(leftovers.is_empty(), "the browser jar is deleted at once");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_parses_stand_in_ytdlp_output() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
case "$1" in --version) echo 2099.01.01; exit 0;; esac
cat <<'EOF'
{"title":"Fake page","uploader":"Chan","duration":30,"extractor_key":"fake","formats":[{"format_id":"v","url":"https://cdn/v.m4s","protocol":"https","ext":"mp4","vcodec":"avc1.64001F","acodec":"none","height":1080,"http_headers":{"Referer":"https://r/"},"cookies":"SESSDATA=abc; Domain=.127.0.0.1; Path=/"},{"format_id":"a","url":"https://cdn/a.m4s","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","http_headers":{"Referer":"https://r/"},"cookies":"SESSDATA=abc; Domain=.127.0.0.1; Path=/"},{"format_id":"hls","url":"https://cdn/v.m3u8","protocol":"m3u8_native","ext":"mp4","vcodec":"avc1","acodec":"mp4a","height":1080}],"requested_formats":[{"format_id":"v","url":"https://cdn/v.m4s","protocol":"https","http_headers":{"Referer":"https://r/"},"cookies":"SESSDATA=abc; Domain=.127.0.0.1; Path=/"},{"format_id":"a","url":"https://cdn/a.m4s","protocol":"https","http_headers":{"Referer":"https://r/"}}],"requested_subtitles":{"en":{"url":"https://cdn/en.vtt","ext":"vtt","name":"English"},"danmaku":{"url":"https://cdn/d.xml","ext":"xml"}}}
EOF
"#;
        write_fake_ytdlp(dir.path(), script);
        std::fs::write(
            dir.path().join("last-check"),
            format_stamp(Local::now().naive_local()),
        )
        .unwrap();
        let y = YtDlp::with_options(
            dir.path().to_string_lossy().to_string(),
            true,
            Duration::from_secs(86400 * 9999),
        );
        let info = y.resolve("https://x/page").await.unwrap();
        assert_eq!(info.title, "Fake page");
        assert_eq!(info.uploader, "Chan");
        assert_eq!(info.duration, Some(30.0));
        assert_eq!(info.extractor, "fake");
        assert_eq!(info.tracks.len(), 2);
        assert_eq!(
            (
                info.tracks[0].kind.as_str(),
                info.tracks[0].format.id.as_str()
            ),
            ("video", "v")
        );
        assert_eq!(
            (
                info.tracks[1].kind.as_str(),
                info.tracks[1].format.id.as_str()
            ),
            ("audio", "a")
        );
        for t in &info.tracks {
            assert_eq!(
                t.format.headers.get("Referer").map(String::as_str),
                Some("https://r/")
            );
            assert_eq!(
                t.format.headers.get("Cookie").map(String::as_str),
                Some("SESSDATA=abc")
            );
        }
        let play = info.play.as_ref().unwrap();
        assert_eq!(play.urls, vec!["https://cdn/v.m4s", "https://cdn/a.m4s"]);
        assert_eq!(
            play.headers.get("Cookie").map(String::as_str),
            Some("SESSDATA=abc")
        );
        assert_eq!(play.subtitles.len(), 1);
        assert_eq!(play.subtitles[0].lang, "en");
        assert_eq!(play.subtitles[0].name, "English");
        assert_eq!(play.subtitles[0].url, "https://cdn/en.vtt");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_times_out_and_kills_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let script = "#!/bin/sh\ncase \"$1\" in --version) echo 1; exit 0;; esac\nsleep 5\n";
        write_fake_ytdlp(dir.path(), script);
        std::fs::write(
            dir.path().join("last-check"),
            format_stamp(Local::now().naive_local()),
        )
        .unwrap();
        let y = YtDlp::with_options(
            dir.path().to_string_lossy().to_string(),
            true,
            Duration::from_secs(86400 * 9999),
        );
        let started = Instant::now();
        let err = y
            .resolve_with_timeout("https://x/page", Duration::from_millis(150))
            .await
            .unwrap_err();
        assert_eq!(err.message, "yt-dlp took longer than 0 s");
        assert!(started.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn update_with_fresh_stamp_does_not_network() {
        let dir = tempfile::tempdir().unwrap();
        write_fake_ytdlp(dir.path(), "#!/bin/sh\necho 2099.01.01\n");
        std::fs::write(
            dir.path().join("last-check"),
            format_stamp(Local::now().naive_local()),
        )
        .unwrap();
        let y = YtDlp::with_options(
            dir.path().to_string_lossy().to_string(),
            true,
            Duration::from_secs(86400 * 9999),
        );
        let res = tokio::time::timeout(Duration::from_secs(2), y.update(false)).await;
        assert!(res.is_ok(), "a fresh stamp skips the update check");
        assert!(y.last_error().is_none());
    }
}
