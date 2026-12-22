// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/link_probe.rs
//! Port of `packages/core/lib/src/link_probe.dart` (CORE-18).
//!
//! What a pasted link is: a media file (range-readable as is) or a web page
//! that yt-dlp turns into one. Used where the bytes are fetched: the
//! putter's app (preview, "I pass it on") and the server ("the server
//! fetches it").
//!
//! # Layout (against the Dart file)
//!
//! - media classification: [`looks_like_media_file`], [`has_media_extension`]
//! - page titles: [`html_title`]
//! - plain-words error texts: [`play_error_text`], [`may_need_sign_in`],
//!   [`with_cookie_note`], [`not_a_video_text`], and the text constants
//! - [`LinkProbe`] — what [`probe_link`] found
//! - the probe itself: [`probe_link`] / [`probe_link_with`] over an
//!   injectable [`ProbeTransport`] (the Dart `HttpClient:` parameter)
//! - [`PageRelayMedia`] (Dart `PageRelayMedia` with its `_PageTrack` /
//!   `_PagePieces`), [`LinkRelayMedia`]
//!
//! # Sibling modules
//!
//! `yt_dlp.rs`, `relay.rs`, `relay_pieces.rs`, `constants.rs` and
//! `logging.rs` own the other halves of the Dart interfaces this file
//! implements (`RelayMedia`/`RelayBytes`/`RelayPieces` for the page
//! relay; `YtDlp.resolve` for the probe). The pieces this module consumes:
//!
//! - `crate::relay`: `RelayError = Box<dyn Error + Send + Sync>` (Dart's
//!   untyped exceptions; an [`UpstreamHttpException`] is downcast out of
//!   it), `RelayByteStream = BoxStream<'static, Result<Bytes, RelayError>>`,
//!   the `RelayBytes`/`RelayPieces`/`RelayMedia` traits, `RelayTrack`,
//!   and `HttpRelayBytes` (`with_headers(url, headers).chunk_size(u64)`,
//!   `IndexMap` headers, chunk size in bytes).
//! - `crate::relay_pieces`: `LIVE_STREAM_TEXT`, `RelayPieceList` with
//!   `same_shape`, `RelayPiecesException`, `UpstreamPieces`,
//!   `DashFragment`, `dash_pieces(&[DashFragment])`,
//!   `fetch_hls_playlist(&reqwest::Client, Url, &HashMap<String, String>)`,
//!   and the cold `read_piece(reqwest::Client, PieceSource, HashMap)`.
//! - `crate::yt_dlp`: `YtDlp::resolve(&self, &str) ->
//!   Result<YtDlpInfo, YtDlpException { message, cookies }>`, `YtDlpInfo`
//!   (`title`, `is_live`, `tracks`, `formats: IndexMap<String,
//!   YtDlpFormat>`), `YtDlpFormat` (`is_pieces()`, `chunk_size` in bytes,
//!   `fragments: Option<Vec<YtDlpFragment>>`).
//! - `crate::constants`: `RelayConstants::RELAY_UPSTREAM_CHUNK_BYTES`.
//! - `crate::logging`: `create_logger(name) -> Logger` with
//!   `info`/`warning`, and `log_url(impl Display) -> String`.

use std::collections::HashMap;
use std::fmt::{self, Display};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use regex::Regex;
use tokio::sync::watch;
use url::Url;

use crate::constants::RelayConstants;
use crate::logging::{create_logger, log_url};
use crate::relay::{
    HttpRelayBytes, RelayByteStream, RelayBytes, RelayError, RelayMedia, RelayPieces, RelayTrack,
    UpstreamHttpException,
};
use crate::relay_pieces::{
    DashFragment, LIVE_STREAM_TEXT, RelayPieceList, RelayPiecesException, UpstreamPieces,
    dash_pieces, fetch_hls_playlist, read_piece,
};
use crate::yt_dlp::{YtDlp, YtDlpException, YtDlpFormat, YtDlpInfo, YtDlpTrack};

// -------------------------------------------------------------- classification

/// File name extensions that are a media file (Dart `_mediaExtensions`).
const MEDIA_EXTENSIONS: [&str; 18] = [
    "mkv", "mp4", "m4v", "webm", "mov", "avi", "wmv", "flv", "ts", "m2ts", "mpg", "mpeg", "ogv",
    "mp3", "m4a", "flac", "opus", "ogg",
];

/// MIME types that count as video/audio although they are `application/…`
/// (Dart `_fileTypes`).
const FILE_TYPES: [&str; 3] = [
    "application/mp4",
    "application/ogg",
    "application/x-matroska",
];

/// MIME types that say nothing (`application/octet-stream` and friends);
/// a media file name decides (Dart `_genericTypes`).
const GENERIC_TYPES: [&str; 4] = [
    "",
    "application/octet-stream",
    "binary/octet-stream",
    "application/binary",
];

/// True when a `Range: bytes=0-0` answer ([`status`], [`content_type`]'s
/// mime type) means [`url`] is a media file: a video/audio type, or a
/// generic one on a media file name. Pages, HLS playlists and errors are
/// not.
pub fn looks_like_media_file(status: u16, content_type: &str, url: &Url) -> bool {
    if status != 200 && status != 206 {
        return false;
    }
    let type_ = content_type.to_lowercase();
    if type_.contains("mpegurl") {
        return false;
    }
    if type_.starts_with("video/")
        || type_.starts_with("audio/")
        || FILE_TYPES.contains(&type_.as_str())
    {
        return true;
    }
    GENERIC_TYPES.contains(&type_.as_str()) && has_media_extension(url)
}

/// [`url`]'s file name ends in a media extension (`.mkv`, `.mp4`, ...).
pub fn has_media_extension(url: &Url) -> bool {
    let Some(last) = url
        .path_segments()
        .and_then(|s| s.filter(|seg| !seg.is_empty()).last())
    else {
        return false;
    };
    // Dart's `Uri.pathSegments` is percent-decoded (`ep%201.MKV` → `ep 1.MKV`).
    let last = percent_encoding::percent_decode_str(last).decode_utf8_lossy();
    let Some(dot) = last.rfind('.') else {
        return false;
    };
    dot > 0 && MEDIA_EXTENSIONS.contains(&last[(dot + 1)..].to_lowercase().as_str())
}

// ------------------------------------------------------------------ page title

/// A page's `og:title`, else its `<title>`, entities decoded; null if
/// neither.
pub fn html_title(html: &str) -> Option<String> {
    for tag in regex("(?i)<meta\\b[^>]*>").find_iter(html) {
        let t = tag.as_str();
        if !regex("(?i)(?:property|name)\\s*=\\s*[\"']og:title[\"']").is_match(t) {
            continue;
        }
        let content = regex("(?i)content\\s*=\\s*(?:\"([^\"]*)\"|'([^']*)')").captures(t);
        let value = unescape(
            content
                .and_then(|c| {
                    c.get(1)
                        .or_else(|| c.get(2))
                        .map(|m| m.as_str().to_string())
                })
                .unwrap_or_default(),
        );
        if !value.is_empty() {
            return Some(value);
        }
    }
    let title = regex("(?i)<title[^>]*>([\\s\\S]*?)</title>").captures(html);
    let value = unescape(
        title
            .and_then(|m| m.get(1).map(|g| g.as_str().to_string()))
            .unwrap_or_default(),
    );
    if value.is_empty() { None } else { Some(value) }
}

fn unescape(s: impl AsRef<str>) -> String {
    let s = s.as_ref();
    let mut out = regex("&#(x?)([0-9a-fA-F]+);")
        .replace_all(s, |c: &regex::Captures| {
            let radix = if c.get(1).unwrap().as_str().is_empty() {
                10
            } else {
                16
            };
            match i64::from_str_radix(c.get(2).unwrap().as_str(), radix) {
                // Dart's `String.fromCharCode` would throw for a code point
                // beyond 0x10FFFF (and cannot hold a lone surrogate); keep
                // the entity instead.
                Ok(n) if (0..=0x10FFFF).contains(&n) => char::from_u32(n as u32).map_or_else(
                    || c.get(0).unwrap().as_str().to_string(),
                    |ch| ch.to_string(),
                ),
                _ => c.get(0).unwrap().as_str().to_string(),
            }
        })
        .into_owned();
    for (from, to) in [
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&nbsp;", " "),
        ("&amp;", "&"),
    ] {
        out = out.replace(from, to);
    }
    regex("\\s+").replace_all(&out, " ").trim().to_string()
}

// --------------------------------------------------------------- plain texts

/// The text for a page yt-dlp cannot read.
pub fn not_a_video_text(yt_dlp_error: Option<&str>) -> String {
    match yt_dlp_error {
        None => "Not a video".to_string(),
        Some(e) => format!("Not a video (and yt-dlp couldn't read it: {e})"),
    }
}

/// The text for a page with no video a relay can read.
pub const NO_RELAY_FORMAT_TEXT: &str =
    "This page has no video a relay can read. Choose 'Everyone fetches it' instead.";

/// The plain-words texts of [`play_error_text`].
pub const NEEDS_COOKIES_TEXT: &str =
    "This site needs cookies — Settings → Player → yt-dlp → Cookies";
/// yt-dlp read the page but got no video, typically a site that hides it
/// from signed-out visitors (Bilibili does for some videos).
pub const NO_FORMATS_TEXT: &str =
    "No video found: it may need signing in (cookies: Settings → Player → yt-dlp)";
pub const NOT_ALLOWED_TEXT: &str = "Not allowed (403)";
pub const NOT_FOUND_TEXT: &str = "Not found (404)";
pub const NOT_A_VIDEO_PAGE_TEXT: &str = "Not a video page yt-dlp knows";
pub const UNREACHABLE_TEXT: &str = "Couldn't reach the site";

/// The texts a probe's 4xx status defers to (Dart `_plainTexts`; note
/// [`NO_FORMATS_TEXT`] is not one of them).
const PLAIN_TEXTS: [&str; 5] = [
    NEEDS_COOKIES_TEXT,
    NOT_ALLOWED_TEXT,
    NOT_FOUND_TEXT,
    NOT_A_VIDEO_PAGE_TEXT,
    UNREACHABLE_TEXT,
];

fn cookies_hint_re() -> &'static Regex {
    regex("(?i)\\b412\\b|precondition|log ?in\\b|logged|cookies|sign ?in\\b")
}

fn forbidden_re() -> &'static Regex {
    regex("(?i)(^|[\\s(:])403\\b|forbidden")
}

fn not_found_re() -> &'static Regex {
    regex("(?i)(^|[\\s(:])404\\b|\\b410\\b|not found")
}

fn unreachable_re() -> &'static Regex {
    regex(
        "(?i)SocketException|HandshakeException|TimeoutException|timed out|failed host lookup|\
connection (refused|reset|closed)|network is unreachable|no route to host|name or service not known|\
getaddrinfo|unable to download webpage",
    )
}

/// yt-dlp's [`error`] (plain words or raw) may be about signing in: worth
/// saying which cookies were used (D11).
pub fn may_need_sign_in(error: &str) -> bool {
    let t = play_error_text(error);
    t == NEEDS_COOKIES_TEXT || t == NO_FORMATS_TEXT
}

/// [`plain`] ([`play_error_text`]) with the cookies [`note`] (D11), for the
/// two texts about signing in; anything else as is.
pub fn with_cookie_note(plain: &str, note: Option<&str>) -> String {
    let Some(note) = note.filter(|n| !n.is_empty()) else {
        return plain.to_string();
    };
    if plain == NEEDS_COOKIES_TEXT {
        return format!("This site needs cookies ({note}) — Settings → Player → yt-dlp → Cookies");
    }
    if plain == NO_FORMATS_TEXT {
        return format!("No video found: it may need signing in ({note})");
    }
    plain.to_string()
}

/// Why a link or media cannot be played, in plain words, from the raw
/// error of yt-dlp, ffmpeg/mpv or the link probe; anything it does not
/// know comes back as is (one line, at most 100 characters).
pub fn play_error_text(raw: &str) -> String {
    let s = raw.trim();
    // First: its message quotes the URL, which may say anything.
    if s.to_lowercase().contains("unsupported url") {
        return NOT_A_VIDEO_PAGE_TEXT.to_string();
    }
    if cookies_hint_re().is_match(s) {
        return NEEDS_COOKIES_TEXT.to_string();
    }
    if s.to_lowercase().contains("no video formats found") {
        return NO_FORMATS_TEXT.to_string();
    }
    if forbidden_re().is_match(s) {
        return NOT_ALLOWED_TEXT.to_string();
    }
    if not_found_re().is_match(s) {
        return NOT_FOUND_TEXT.to_string();
    }
    if unreachable_re().is_match(s) {
        return UNREACHABLE_TEXT.to_string();
    }
    let line = regex("\\s+").replace_all(s, " ").into_owned();
    if line.is_empty() {
        return "Couldn't open it".to_string();
    }
    // Dart measures in UTF-16 code units (`String.length`, `substring`).
    if line.encode_utf16().count() > 100 {
        let mut end = 0;
        let mut units = 0;
        for (i, ch) in line.char_indices() {
            let width = if (ch as u32) > 0xFFFF { 2 } else { 1 };
            if units + width > 99 {
                break;
            }
            units += width;
            end = i + ch.len_utf8();
        }
        return format!("{}…", &line[..end]);
    }
    line
}

// ------------------------------------------------------------------ the probe

/// Why a link cannot be probed at all (Dart `LinkProbeException`; its
/// `Display` is the message, like the Dart `toString`).
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct LinkProbeError(pub String);

/// Which cookies a re-resolve shares with its joiners (the error text of
/// Dart's shared `_refreshing` future).
#[derive(Debug, Clone)]
struct SharedError(String);

impl Display for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SharedError {}

/// What [`probe_link`] found.
#[derive(Debug, Clone)]
pub struct LinkProbe {
    pub url: Url,
    pub is_page: bool,
    /// A file's byte size; -1 when unknown or a page.
    pub size: i64,
    /// yt-dlp's answer for a page it could read.
    pub info: Option<YtDlpInfo>,
    /// A page's title from its HTML when yt-dlp could not read it.
    pub page_title: Option<String>,
    /// Why yt-dlp could not read the page.
    pub yt_dlp_error: Option<String>,
    /// Which cookies that run used (`YtDlp.cookieNote`), when it may be
    /// about signing in.
    pub cookies: Option<String>,
    /// The HTTP status of the probe's GET; 0 when unknown.
    pub status: u16,
}

impl LinkProbe {
    /// A media file of [`size`] bytes (Dart `LinkProbe.file`).
    pub fn file(url: Url, size: i64) -> Self {
        Self {
            url,
            is_page: false,
            size,
            info: None,
            page_title: None,
            yt_dlp_error: None,
            cookies: None,
            status: 0,
        }
    }

    /// A web page (Dart `LinkProbe.page`; [`status`] 0 when unknown).
    pub fn page(
        url: Url,
        info: Option<YtDlpInfo>,
        page_title: Option<String>,
        yt_dlp_error: Option<String>,
        cookies: Option<String>,
        status: u16,
    ) -> Self {
        Self {
            url,
            is_page: true,
            size: -1,
            info,
            page_title,
            yt_dlp_error,
            cookies,
            status,
        }
    }

    /// Why nobody may be able to play this link ([`play_error_text`]), or
    /// null when it looks playable: a page yt-dlp could not read, or a
    /// link answering 4xx.
    pub fn problem(&self) -> Option<String> {
        if !self.is_page || self.info.is_some() {
            return None;
        }
        let err = self.yt_dlp_error.as_deref().map(play_error_text);
        // A 4xx says more than yt-dlp's words it has no plain text for.
        let known = err.as_deref().is_some_and(|e| PLAIN_TEXTS.contains(&e));
        if !known && self.status >= 400 && self.status < 500 {
            return Some(play_error_text(&format!("HTTP Error {}", self.status)));
        }
        err.map(|e| with_cookie_note(&e, self.cookies.as_deref()))
    }

    /// The name to show: yt-dlp's title, the page's, else the host; null
    /// for a file (named by its file name).
    pub fn title(&self) -> Option<String> {
        if !self.is_page {
            return None;
        }
        let t = match &self.info {
            Some(info) => info.title.as_str(),
            None => self.page_title.as_deref().unwrap_or(""),
        };
        Some(if t.is_empty() {
            self.url.host_str().unwrap_or("").to_string()
        } else {
            t.to_string()
        })
    }

    /// Why a relay cannot read this link, or null when it can.
    pub fn relay_problem(&self) -> Option<String> {
        if !self.is_page {
            return None;
        }
        match &self.info {
            None => Some(not_a_video_text(self.yt_dlp_error.as_deref())),
            Some(info) => {
                if info.is_live {
                    Some(LIVE_STREAM_TEXT.to_string())
                } else if info.tracks.is_empty() {
                    Some(NO_RELAY_FORMAT_TEXT.to_string())
                } else {
                    None
                }
            }
        }
    }
}

fn log() -> crate::logging::Logger {
    create_logger("link")
}

/// The most the probe reads of a page's HTML (Dart `_probeLimit`).
const PROBE_LIMIT: usize = 512 * 1024;

/// One GET's answer, once its headers arrived (a body that fails or stalls
/// mid-way leaves what arrived, like Dart's `_readText`).
#[derive(Clone)]
pub struct ProbeResponse {
    pub status: u16,
    /// The response's mime type — lowercased, without parameters; empty
    /// when there is none (Dart `contentType?.mimeType ?? ''`).
    pub content_type: String,
    /// The total after the `/` of `Content-Range`, when it parses.
    pub content_range_total: Option<i64>,
    /// `Content-Length` (-1 in Dart when unknown; `None` here).
    pub content_length: Option<i64>,
    /// Up to [`ProbeTransport::get`]'s `max_body` bytes of the body.
    pub body: Vec<u8>,
}

/// Where the probe reads from (the Dart `HttpClient:` parameter of
/// `probeLink`). Real transports follow redirects — Dart's client follows
/// up to 5 — and answer with the final response.
#[async_trait]
pub trait ProbeTransport: Send + Sync {
    async fn get(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        max_body: usize,
    ) -> Result<ProbeResponse, String>;
}

/// The default transport over reqwest: connect timeout 10 s, 15 s for the
/// response headers, 15 s per body chunk (the Dart client's timeouts), at
/// most 5 redirects.
pub struct HttpProbeTransport {
    client: reqwest::Client,
}

impl Default for HttpProbeTransport {
    fn default() -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .expect("the probe HTTP client");
        Self { client }
    }
}

impl HttpProbeTransport {
    pub fn new() -> Self {
        Self::default()
    }
}

fn mime_type_of(value: &str) -> String {
    value.split(';').next().unwrap_or("").trim().to_lowercase()
}

fn content_range_total_of(value: &str) -> Option<i64> {
    // `bytes 0-0/12345` → the total after the last `/`.
    value
        .rsplit('/')
        .next()
        .and_then(|last| last.parse::<i64>().ok())
}

fn describe_http_error(e: &reqwest::Error) -> String {
    // The whole chain: reqwest's own `Display` stops before the OS error
    // whose words the plain-text mapping looks for.
    let mut text = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        text.push_str(": ");
        text.push_str(&s.to_string());
        source = s.source();
    }
    if e.is_timeout() {
        format!("TimeoutException: {text}")
    } else if e.is_connect() {
        format!("SocketException: {text}")
    } else {
        text
    }
}

#[async_trait]
impl ProbeTransport for HttpProbeTransport {
    async fn get(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        max_body: usize,
    ) -> Result<ProbeResponse, String> {
        let mut request = self.client.get(url.clone());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = tokio::time::timeout(Duration::from_secs(15), request.send())
            .await
            .map_err(|_| "TimeoutException: the probe request did not answer in 15 s".to_string())?
            .map_err(|e| describe_http_error(&e))?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(mime_type_of)
            .unwrap_or_default();
        let content_range_total = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(content_range_total_of);
        let content_length = response.content_length().map(|n| n as i64);
        // Read at most `max_body` bytes; a body that fails or stalls
        // mid-way leaves what arrived (Dart's `_readText` swallows it).
        let mut body = Vec::new();
        let mut response = response;
        while body.len() < max_body {
            match tokio::time::timeout(Duration::from_secs(15), response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    body.extend_from_slice(&chunk);
                    if body.len() >= max_body {
                        break;
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
            }
        }
        Ok(ProbeResponse {
            status,
            content_type,
            content_range_total,
            content_length,
            body,
        })
    }
}

/// What the probe asks yt-dlp with (Dart's `YtDlp?` parameter, so a fake
/// can stand in for the process-running [`YtDlp`]).
#[async_trait]
pub trait YtDlpResolver: Send + Sync {
    async fn resolve(&self, url: &str) -> Result<YtDlpInfo, YtDlpException>;
}

#[async_trait]
impl YtDlpResolver for YtDlp {
    async fn resolve(&self, url: &str) -> Result<YtDlpInfo, YtDlpException> {
        YtDlp::resolve(self, url).await
    }
}

/// Finds out what [`url`] is: a `Range: bytes=0-0` GET; a media file is
/// done, anything else goes to yt-dlp ([`yt_dlp`] null: no yt-dlp), and
/// when yt-dlp cannot read it, the page's own title. Throws
/// [`LinkProbeError`] when the link cannot be reached at all.
pub async fn probe_link(
    url: &Url,
    yt_dlp: Option<&dyn YtDlpResolver>,
) -> Result<LinkProbe, LinkProbeError> {
    let transport = HttpProbeTransport::new();
    probe_link_with(url, yt_dlp, &transport).await
}

/// [`probe_link`] over an injected transport (the Dart `client:` parameter).
pub async fn probe_link_with(
    url: &Url,
    yt_dlp: Option<&dyn YtDlpResolver>,
    transport: &dyn ProbeTransport,
) -> Result<LinkProbe, LinkProbeError> {
    let probe = probe_link_inner(url, yt_dlp, transport).await?;
    log().info(&format!(
        "probe {}: {}{}{}{}{}{}",
        log_url(url),
        if probe.is_page {
            "page".to_string()
        } else {
            format!("file of {} bytes", probe.size)
        },
        if probe.status == 0 {
            String::new()
        } else {
            format!(", HTTP {}", probe.status)
        },
        if probe.info.is_some() {
            ", yt-dlp read it"
        } else {
            ""
        },
        probe
            .yt_dlp_error
            .as_ref()
            .map(|e| format!(", yt-dlp: {e}"))
            .unwrap_or_default(),
        probe
            .problem()
            .map(|x| format!("; problem: {x}"))
            .unwrap_or_default(),
        probe
            .relay_problem()
            .map(|x| format!("; relay: {x}"))
            .unwrap_or_default(),
    ));
    Ok(probe)
}

async fn probe_link_inner(
    url: &Url,
    yt_dlp: Option<&dyn YtDlpResolver>,
    transport: &dyn ProbeTransport,
) -> Result<LinkProbe, LinkProbeError> {
    let mut body: Option<String> = None;
    let mut get_error: Option<String> = None;
    let mut status: u16 = 0;
    match transport
        .get(
            url,
            &[("Range", "bytes=0-0"), ("Accept-Encoding", "identity")],
            PROBE_LIMIT,
        )
        .await
    {
        Ok(res) => {
            status = res.status;
            let type_ = res.content_type.clone();
            if looks_like_media_file(status, &type_, url) {
                // `bytes 0-0/12345`; a server ignoring Range answers 200
                // with the length.
                let total = res.content_range_total.unwrap_or(if status == 200 {
                    res.content_length.unwrap_or(-1)
                } else {
                    -1
                });
                return Ok(LinkProbe::file(
                    url.clone(),
                    if total > 0 { total } else { -1 },
                ));
            }
            if type_.contains("html") {
                body = Some(String::from_utf8_lossy(&res.body).into_owned());
            }
        }
        Err(e) => get_error = Some(e),
    }
    let mut yt_err: Option<String> = None;
    let mut cookies: Option<String> = None;
    if let Some(y) = yt_dlp {
        match y.resolve(url.as_str()).await {
            Ok(info) => {
                return Ok(LinkProbe::page(
                    url.clone(),
                    Some(info),
                    None,
                    None,
                    None,
                    status,
                ));
            }
            Err(e) => {
                yt_err = Some(e.message);
                cookies = e.cookies;
            }
        }
    }
    if let Some(get) = get_error {
        let with_yt = yt_err
            .as_ref()
            .map(|y| format!(" (yt-dlp: {y})"))
            .unwrap_or_default();
        log().warning(&format!(
            "probe {}: cannot open it: {get}{with_yt}",
            log_url(url)
        ));
        return Err(LinkProbeError(format!(
            "cannot open the link: {get}{with_yt}"
        )));
    }
    // A server honouring the Range sent one byte of the page: get it all.
    if body.as_ref().is_some_and(|b| b.encode_utf16().count() < 2) {
        if let Ok(res) = transport.get(url, &[], PROBE_LIMIT).await {
            body = Some(String::from_utf8_lossy(&res.body).into_owned());
        }
    }
    Ok(LinkProbe::page(
        url.clone(),
        None,
        body.as_deref().and_then(html_title),
        yt_err,
        cookies,
        status,
    ))
}

// -------------------------------------------------------------- relay media

/// How soon after a resolve another expiry is refused (Dart's default
/// `refreshGap`).
pub const DEFAULT_REFRESH_GAP: Duration = Duration::from_secs(60);

/// Why a re-resolve gave up: the page's formats moved under the relay.
fn video_changed() -> LinkProbeError {
    LinkProbeError("the video changed on the page".into())
}

/// A format URL the site no longer takes: 403, 410, or Bilibili's 412.
fn expired_status(error: &RelayError) -> Option<u16> {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error.as_ref());
    while let Some(err) = current {
        if let Some(upstream) = err.downcast_ref::<UpstreamHttpException>() {
            if matches!(upstream.status, 403 | 410 | 412) {
                return Some(upstream.status);
            }
        }
        current = err.source();
    }
    None
}

/// A page's relay tracks (see `YtDlpInfo.tracks`: one file, video +
/// audio, or segmented playlists). A byte track is range-read with
/// yt-dlp's headers in GETs of the format's `http_chunk_size`; a pieces
/// track's playlist (or DASH fragments) is read on first use, then each
/// piece is one GET. Format URLs expire: on 403/410/412 from any track the
/// page is resolved again once for all tracks (same format ids, same sizes
/// and piece counts) and the read goes on from where it stopped. Another
/// expiry within [`PageRelayMedia::refresh_gap`] of that resolve fails the
/// read instead (the server backs off and asks again), so a site refusing
/// the fresh URLs too is not resolved again and again.
pub struct PageRelayMedia {
    core: Arc<PageCore>,
}

struct PageCore {
    page: Url,
    yt_dlp: Arc<dyn YtDlpResolver>,
    refresh_gap: Duration,
    http: reqwest::Client,
    state: tokio::sync::Mutex<PageState>,
    /// One refresh at a time; joiners share its outcome (Dart's
    /// `_refreshing` future).
    refresh_slot: parking_lot::Mutex<Option<RefreshShared>>,
}

struct PageState {
    picked: Option<Vec<YtDlpTrack>>,
    inner: Vec<Option<Arc<HttpRelayBytes>>>,
    pieces: Vec<Option<Arc<UpstreamPieces>>>,
    tracks: Option<Vec<RelayTrack>>,
    sizes: HashMap<usize, i64>,
    generation: usize,
}

#[derive(Clone)]
enum RefreshOutcome {
    Running,
    Done(Result<(), SharedError>),
}

impl RefreshOutcome {
    fn is_done(&self) -> bool {
        matches!(self, RefreshOutcome::Done(_))
    }
}

struct RefreshShared {
    started: Instant,
    rx: watch::Receiver<RefreshOutcome>,
}

impl RefreshShared {
    fn is_done(&self) -> bool {
        // A dropped leader closes its watch channel without publishing Done.
        self.rx.has_changed().is_err() || self.rx.borrow().is_done()
    }
}

enum ReadState {
    Start {
        pos: u64,
        retried: bool,
    },
    Reading {
        inner: RelayByteStream,
        pos: u64,
        retried: bool,
        generation: usize,
        _bytes: Arc<HttpRelayBytes>,
    },
    Done,
}

enum PieceState {
    Start {
        retried: bool,
    },
    Reading {
        inner: RelayByteStream,
        retried: bool,
        generation: usize,
    },
    Done,
}

impl PageRelayMedia {
    /// [`tracks`]: the probe's picked formats (none: the page is resolved
    /// on first [`RelayMedia::open`]); [`refresh_gap`]: how soon after a
    /// resolve another expiry is refused.
    pub fn new(
        page: Url,
        yt_dlp: Arc<dyn YtDlpResolver>,
        tracks: Option<Vec<YtDlpTrack>>,
        refresh_gap: Duration,
    ) -> Self {
        Self {
            core: Arc::new(PageCore {
                page,
                yt_dlp,
                refresh_gap,
                http: reqwest::Client::builder()
                    .build()
                    .expect("the page relay HTTP client"),
                state: tokio::sync::Mutex::new(PageState {
                    picked: tracks,
                    inner: Vec::new(),
                    pieces: Vec::new(),
                    tracks: None,
                    sizes: HashMap::new(),
                    generation: 0,
                }),
                refresh_slot: parking_lot::Mutex::new(None),
            }),
        }
    }

    /// The page this media resolves.
    pub fn page(&self) -> &Url {
        &self.core.page
    }

    /// How soon after a resolve another expiry is refused.
    pub fn refresh_gap(&self) -> Duration {
        self.core.refresh_gap
    }
}

impl PageCore {
    async fn open(self: &Arc<Self>) -> Result<Vec<RelayTrack>, RelayError> {
        let mut st = self.state.lock().await;
        if let Some(tracks) = &st.tracks {
            return Ok(tracks.clone());
        }
        if st.picked.is_none() {
            st.picked = Some(self.info().await?.tracks);
        }
        let picked = st.picked.as_ref().expect("just set").clone();
        if picked.is_empty() {
            return Err(LinkProbeError(NO_RELAY_FORMAT_TEXT.into()).into());
        }
        st.inner = (0..picked.len()).map(|_| None).collect();
        st.pieces = (0..picked.len()).map(|_| None).collect();
        let mut tracks = Vec::with_capacity(picked.len());
        for (i, t) in picked.iter().enumerate() {
            if t.format.is_pieces() {
                tracks.push(RelayTrack::pieces(
                    t.kind.clone(),
                    Arc::new(PagePieces {
                        media: self.clone(),
                        index: i,
                    }),
                ));
            } else {
                tracks.push(RelayTrack::bytes(
                    t.kind.clone(),
                    Arc::new(PageTrack {
                        media: self.clone(),
                        index: i,
                    }),
                ));
            }
        }
        st.tracks = Some(tracks.clone());
        Ok(tracks)
    }

    async fn close(self: &Arc<Self>) {
        let inner = self.state.lock().await.inner.clone();
        for b in inner {
            if let Some(b) = b {
                let _ = b.close().await;
            }
        }
        // The HTTP client itself is closed when the last `Arc<PageCore>`
        // goes away (reqwest has no force close; Dart's is force-closed).
    }

    async fn info(&self) -> Result<YtDlpInfo, RelayError> {
        let info = self.yt_dlp.resolve(self.page.as_str()).await?;
        if info.is_live {
            return Err(LinkProbeError(LIVE_STREAM_TEXT.into()).into());
        }
        Ok(info)
    }

    /// The bytes of track [`index`], made once per format generation
    /// (Dart `_open`).
    fn open_bytes(&self, st: &mut PageState, index: usize) -> Arc<HttpRelayBytes> {
        if let Some(bytes) = &st.inner[index] {
            return bytes.clone();
        }
        let format = &st.picked.as_ref().expect("open first")[index].format;
        let bytes = Arc::new(
            HttpRelayBytes::with_headers(format.url.clone(), format.headers.clone()).chunk_size(
                format
                    .chunk_size
                    .unwrap_or(RelayConstants::RELAY_UPSTREAM_CHUNK_BYTES as i64)
                    as u64,
            ),
        );
        st.inner[index] = Some(bytes.clone());
        bytes
    }

    /// Reads track [`format`]'s playlist (or DASH fragments) into pieces
    /// (Dart `_loadPieces`).
    async fn load_pieces(&self, format: &YtDlpFormat) -> Result<UpstreamPieces, RelayError> {
        if format.protocol == "http_dash_segments" {
            let Some(fragments) = &format.fragments else {
                return Err(RelayPiecesException::new("no DASH fragments").into());
            };
            let fragments: Vec<DashFragment> = fragments
                .iter()
                .map(|f| DashFragment {
                    url: f.url.clone(),
                    duration: f.duration,
                })
                .collect();
            Ok(dash_pieces(&fragments)?)
        } else {
            let headers: HashMap<String, String> = format
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            Ok(fetch_hls_playlist(&self.http, format.url.clone(), &headers).await?)
        }
    }

    async fn size(self: &Arc<Self>, index: usize) -> Result<i64, RelayError> {
        if let Some(known) = self.state.lock().await.sizes.get(&index) {
            return Ok(*known);
        }
        let generation = self.state.lock().await.generation;
        let bytes = {
            let mut st = self.state.lock().await;
            self.open_bytes(&mut st, index)
        };
        match bytes.size().await {
            Ok(n) => {
                self.state.lock().await.sizes.insert(index, n as i64);
                Ok(n as i64)
            }
            Err(e) => {
                if expired_status(&e).is_none() {
                    return Err(e);
                }
                self.refresh(generation, e).await?;
                let bytes = {
                    let mut st = self.state.lock().await;
                    self.open_bytes(&mut st, index)
                };
                let n = bytes.size().await?;
                self.state.lock().await.sizes.insert(index, n as i64);
                Ok(n as i64)
            }
        }
    }

    async fn pieces_of(self: &Arc<Self>, index: usize) -> Result<Arc<UpstreamPieces>, RelayError> {
        if let Some(known) = self.state.lock().await.pieces[index].clone() {
            return Ok(known);
        }
        let generation = self.state.lock().await.generation;
        let format = {
            let st = self.state.lock().await;
            st.picked.as_ref().expect("open first")[index]
                .format
                .clone()
        };
        match self.load_pieces(&format).await {
            Ok(pieces) => {
                let pieces = Arc::new(pieces);
                self.state.lock().await.pieces[index] = Some(pieces.clone());
                Ok(pieces)
            }
            Err(e) => {
                if expired_status(&e).is_none() {
                    return Err(e);
                }
                self.refresh(generation, e).await?;
                if let Some(known) = self.state.lock().await.pieces[index].clone() {
                    return Ok(known);
                }
                let format = {
                    let st = self.state.lock().await;
                    st.picked.as_ref().expect("open first")[index]
                        .format
                        .clone()
                };
                let pieces = self.load_pieces(&format).await?;
                let pieces = Arc::new(pieces);
                self.state.lock().await.pieces[index] = Some(pieces.clone());
                Ok(pieces)
            }
        }
    }

    /// Track [`index`]'s bytes from [`start`] to [`end`], retried once
    /// after a re-resolve when a format URL expired (Dart `_read`).
    fn read(self: &Arc<Self>, index: usize, start: u64, end: u64) -> RelayByteStream {
        let media = self.clone();
        Box::pin(stream::unfold(
            ReadState::Start {
                pos: start,
                retried: false,
            },
            move |mut state| {
                let media = media.clone();
                async move {
                    loop {
                        state = match state {
                            ReadState::Start { pos, retried } => {
                                let generation = media.state.lock().await.generation;
                                let bytes = {
                                    let mut st = media.state.lock().await;
                                    media.open_bytes(&mut st, index)
                                };
                                let inner = bytes.read(pos, end);
                                ReadState::Reading {
                                    inner,
                                    pos,
                                    retried,
                                    generation,
                                    _bytes: bytes,
                                }
                            }
                            ReadState::Reading {
                                mut inner,
                                pos,
                                retried,
                                generation,
                                _bytes,
                            } => match inner.next().await {
                                Some(Ok(chunk)) => {
                                    let pos = pos + chunk.len() as u64;
                                    return Some((
                                        Ok(chunk),
                                        ReadState::Reading {
                                            inner,
                                            pos,
                                            retried,
                                            generation,
                                            _bytes,
                                        },
                                    ));
                                }
                                Some(Err(e)) => {
                                    if retried || expired_status(&e).is_none() {
                                        return Some((Err(e), ReadState::Done));
                                    }
                                    match media.refresh(generation, e).await {
                                        Ok(()) => ReadState::Start { pos, retried: true },
                                        Err(err) => return Some((Err(err), ReadState::Done)),
                                    }
                                }
                                None => return None,
                            },
                            ReadState::Done => return None,
                        };
                    }
                }
            },
        ))
    }

    /// Piece [`piece`] of track [`index`]; on expiry once more after a
    /// re-resolve (nothing was sent yet: an expired URL fails before its
    /// first byte) (Dart `_readPiece`).
    fn read_piece(self: &Arc<Self>, index: usize, piece: usize) -> RelayByteStream {
        let media = self.clone();
        Box::pin(stream::unfold(
            PieceState::Start { retried: false },
            move |mut state| {
                let media = media.clone();
                async move {
                    loop {
                        state = match state {
                            PieceState::Start { retried } => {
                                let generation = media.state.lock().await.generation;
                                let pieces = match media.pieces_of(index).await {
                                    Ok(p) => p,
                                    Err(e) => return Some((Err(e), PieceState::Done)),
                                };
                                if piece >= pieces.sources.len() {
                                    let e: RelayError = format!(
                                        "RangeError (piece): Invalid value: Not in inclusive range 0..{}: {}",
                                        pieces.sources.len(),
                                        piece
                                    )
                                    .into();
                                    return Some((Err(e), PieceState::Done));
                                }
                                let headers: HashMap<String, String> = {
                                    let st = media.state.lock().await;
                                    st.picked.as_ref().expect("open first")[index]
                                        .format
                                        .headers
                                        .iter()
                                        .map(|(k, v)| (k.clone(), v.clone()))
                                        .collect()
                                };
                                // Cold, like Dart's `async*`: the refusal
                                // surfaces as the stream's first item.
                                let inner = Box::pin(read_piece(
                                    media.http.clone(),
                                    pieces.sources[piece].clone(),
                                    headers,
                                ));
                                PieceState::Reading {
                                    inner,
                                    retried,
                                    generation,
                                }
                            }
                            PieceState::Reading {
                                mut inner,
                                retried,
                                generation,
                            } => match inner.next().await {
                                Some(Ok(chunk)) => {
                                    return Some((
                                        Ok(chunk),
                                        PieceState::Reading {
                                            inner,
                                            retried,
                                            generation,
                                        },
                                    ));
                                }
                                Some(Err(e)) => {
                                    if retried || expired_status(&e).is_none() {
                                        return Some((Err(e), PieceState::Done));
                                    }
                                    match media.refresh(generation, e).await {
                                        Ok(()) => PieceState::Start { retried: true },
                                        Err(err) => return Some((Err(err), PieceState::Done)),
                                    }
                                }
                                None => return None,
                            },
                            PieceState::Done => return None,
                        };
                    }
                }
            },
        ))
    }

    /// Resolves the page again: the same format ids with the same sizes
    /// and piece shapes, else the video changed (Dart `_refresh`).
    async fn refresh(
        self: &Arc<Self>,
        generation: usize,
        cause: RelayError,
    ) -> Result<(), RelayError> {
        let current = self.state.lock().await.generation;
        if current != generation {
            return Ok(());
        }
        // Claim or join under a single lock so simultaneous readers cannot
        // both start a resolve. Keep the retry gap even on cancellation.
        let claim = {
            let mut slot = self.refresh_slot.lock();
            match slot.as_ref() {
                Some(active) if !active.is_done() => Err(active.rx.clone()),
                Some(last) if last.started.elapsed() < self.refresh_gap => return Err(cause),
                _ => {
                    let (tx, rx) = watch::channel(RefreshOutcome::Running);
                    *slot = Some(RefreshShared {
                        started: Instant::now(),
                        rx,
                    });
                    Ok(tx)
                }
            }
        };
        let tx = match claim {
            Ok(tx) => tx,
            Err(mut rx) => {
                return match rx.wait_for(RefreshOutcome::is_done).await {
                    Ok(rx) => match (*rx).clone() {
                        RefreshOutcome::Done(Ok(())) => Ok(()),
                        RefreshOutcome::Done(Err(e)) => Err(e.0.into()),
                        RefreshOutcome::Running => Err("the re-resolve did not finish".into()),
                    },
                    Err(_) => Err("the re-resolve ended without an answer".into()),
                };
            }
        };
        log().info(format!(
            "relay of {}: a format URL expired (HTTP {}), resolving the page again",
            log_url(&self.page),
            cause
                .downcast_ref::<UpstreamHttpException>()
                .map(|upstream| upstream.status.to_string())
                .unwrap_or_else(|| "?".to_string()),
        ));
        let result = self.refresh_body().await;
        let outcome = result
            .as_ref()
            .map(|_| ())
            .map_err(|e| SharedError(e.to_string()));
        let _ = tx.send(RefreshOutcome::Done(outcome));
        result
    }

    async fn refresh_body(self: &Arc<Self>) -> Result<(), RelayError> {
        let info = self.info().await?;
        let picked = self
            .state
            .lock()
            .await
            .picked
            .as_ref()
            .expect("open first")
            .clone();
        let mut next = Vec::with_capacity(picked.len());
        for t in &picked {
            let Some(format) = info.formats.get(&t.format.id) else {
                return Err(video_changed().into());
            };
            if format.is_pieces() != t.format.is_pieces() {
                return Err(video_changed().into());
            }
            next.push(YtDlpTrack {
                kind: t.kind.clone(),
                format: format.clone(),
            });
        }
        // The playlists of the tracks that were read: same shape, else the
        // video changed.
        let had: Vec<(usize, Arc<UpstreamPieces>)> = {
            let st = self.state.lock().await;
            st.pieces
                .iter()
                .enumerate()
                .filter_map(|(i, p)| p.as_ref().map(|p| (i, p.clone())))
                .collect()
        };
        let mut pieces: Vec<Option<Arc<UpstreamPieces>>> = (0..next.len()).map(|_| None).collect();
        for (i, old) in &had {
            let p = self.load_pieces(&next[*i].format).await?;
            if !p.list.same_shape(&old.list) {
                return Err(video_changed().into());
            }
            pieces[*i] = Some(Arc::new(p));
        }
        let old_inner = {
            let mut st = self.state.lock().await;
            let old_inner = std::mem::take(&mut st.inner);
            st.picked = Some(next);
            st.pieces = pieces;
            st.inner = (0..picked.len()).map(|_| None).collect();
            old_inner
        };
        // The sizes must hold for the fresh URLs. (Dart iterates its live
        // `_sizes` map, which would throw on a concurrent write; a
        // snapshot cannot.)
        let sizes: Vec<(usize, i64)> = {
            let st = self.state.lock().await;
            st.sizes.iter().map(|(k, v)| (*k, *v)).collect()
        };
        for (index, want) in sizes {
            let bytes = {
                let mut st = self.state.lock().await;
                self.open_bytes(&mut st, index)
            };
            if bytes.size().await? as i64 != want {
                return Err(video_changed().into());
            }
        }
        self.state.lock().await.generation += 1;
        for b in old_inner {
            if let Some(b) = b {
                let _ = b.close().await;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl RelayMedia for PageRelayMedia {
    async fn open(&self) -> Result<Vec<RelayTrack>, RelayError> {
        self.core.open().await.map_err(RelayError::from)
    }

    async fn close(&self) -> Result<(), RelayError> {
        self.core.close().await;
        Ok(())
    }
}

/// Track [`index`] of a [`PageRelayMedia`] as a byte stream (Dart
/// `_PageTrack`).
struct PageTrack {
    media: Arc<PageCore>,
    index: usize,
}

#[async_trait]
impl RelayBytes for PageTrack {
    async fn size(&self) -> Result<u64, RelayError> {
        let n = self.media.size(self.index).await?;
        u64::try_from(n).map_err(|_| "negative track size".into())
    }

    fn read(&self, start: u64, end: u64) -> RelayByteStream {
        self.media.read(self.index, start, end)
    }

    /// The media closes its tracks.
    async fn close(&self) -> Result<(), RelayError> {
        Ok(())
    }
}

/// Track [`index`] of a [`PageRelayMedia`] as pieces (Dart `_PagePieces`).
struct PagePieces {
    media: Arc<PageCore>,
    index: usize,
}

#[async_trait]
impl RelayPieces for PagePieces {
    async fn list(&self) -> Result<RelayPieceList, RelayError> {
        Ok(self.media.pieces_of(self.index).await?.list.clone())
    }

    fn read(&self, piece: u64) -> RelayByteStream {
        self.media.read_piece(self.index, piece as usize)
    }

    /// The media closes its tracks.
    async fn close(&self) -> Result<(), RelayError> {
        Ok(())
    }
}

/// One file as a single track (Dart `RelayMedia.single` over
/// `_SingleRelayMedia`).
struct SingleRelayMedia {
    bytes: Arc<dyn RelayBytes>,
}

#[async_trait]
impl RelayMedia for SingleRelayMedia {
    async fn open(&self) -> Result<Vec<RelayTrack>, RelayError> {
        Ok(vec![RelayTrack::bytes(String::new(), self.bytes.clone())])
    }

    async fn close(&self) -> Result<(), RelayError> {
        self.bytes.close().await
    }
}

/// A link of either kind, probed on first [`RelayMedia::open`] (or given
/// [`LinkRelayMedia::with_probe`]): a file as one track
/// ([`HttpRelayBytes`]), a page as its picked formats ([`PageRelayMedia`]).
/// Throws [`LinkProbeError`] with the reason when it cannot be relayed.
pub struct LinkRelayMedia {
    url: Url,
    yt_dlp: Option<Arc<dyn YtDlpResolver>>,
    probe: tokio::sync::Mutex<Option<LinkProbe>>,
    inner: tokio::sync::Mutex<Option<Box<dyn RelayMedia>>>,
}

impl LinkRelayMedia {
    pub fn new(url: Url, yt_dlp: Option<Arc<dyn YtDlpResolver>>) -> Self {
        Self {
            url,
            yt_dlp,
            probe: tokio::sync::Mutex::new(None),
            inner: tokio::sync::Mutex::new(None),
        }
    }

    /// A link whose probe already ran (Dart's `probe:` parameter; the
    /// probe is remembered and the media is built from it on open).
    pub fn with_probe(url: Url, yt_dlp: Option<Arc<dyn YtDlpResolver>>, probe: LinkProbe) -> Self {
        Self {
            url,
            yt_dlp,
            probe: tokio::sync::Mutex::new(Some(probe)),
            inner: tokio::sync::Mutex::new(None),
        }
    }

    /// The probe, once [`RelayMedia::open`] has run (Dart `probe`).
    pub async fn probe(&self) -> Option<LinkProbe> {
        self.probe.lock().await.clone()
    }
}

#[async_trait]
impl RelayMedia for LinkRelayMedia {
    async fn open(&self) -> Result<Vec<RelayTrack>, RelayError> {
        let mut probe_slot = self.probe.lock().await;
        let mut inner = self.inner.lock().await;
        if inner.is_none() {
            if probe_slot.is_none() {
                *probe_slot = Some(probe_link(&self.url, self.yt_dlp.as_deref()).await?);
            }
            let probe = probe_slot.as_ref().expect("just set");
            if let Some(problem) = probe.relay_problem() {
                return Err(LinkProbeError(problem).into());
            }
            *inner = Some(if probe.is_page {
                let tracks = probe
                    .info
                    .as_ref()
                    .expect("a page probe yt-dlp read")
                    .tracks
                    .clone();
                let yt_dlp = self
                    .yt_dlp
                    .clone()
                    .ok_or_else(|| LinkProbeError("a page link needs yt-dlp".into()))?;
                Box::new(PageRelayMedia::new(
                    self.url.clone(),
                    yt_dlp,
                    Some(tracks),
                    DEFAULT_REFRESH_GAP,
                ))
            } else {
                Box::new(SingleRelayMedia {
                    bytes: Arc::new(HttpRelayBytes::new(self.url.clone())),
                })
            });
        }
        drop(probe_slot);
        inner.as_ref().expect("just set").open().await
    }

    async fn close(&self) -> Result<(), RelayError> {
        if let Some(inner) = &*self.inner.lock().await {
            inner.close().await?;
        }
        Ok(())
    }
}

// --------------------------------------------------------- shared regex cache

fn regex(pattern: &'static str) -> &'static Regex {
    static CACHE: OnceLock<parking_lot::Mutex<HashMap<&'static str, &'static Regex>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| parking_lot::Mutex::new(HashMap::new()));
    let mut map = cache.lock();
    if let Some(re) = map.get(pattern) {
        return re;
    }
    let compiled: &'static Regex = Box::leak(Box::new(
        Regex::new(pattern).expect("a static, valid regex"),
    ));
    map.insert(pattern, compiled);
    compiled
}

// --------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    struct Pending;
    #[async_trait]
    impl YtDlpResolver for Pending {
        async fn resolve(&self, _: &str) -> Result<YtDlpInfo, YtDlpException> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn segment_reads_share_the_cached_playlist() {
        let media = PageRelayMedia::new(
            url("https://example.invalid/page"),
            Arc::new(Pending),
            None,
            Duration::ZERO,
        );
        let playlist = Arc::new(crate::relay_pieces::parse_hls_playlist(
            "#EXTM3U\n#EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n#EXT-X-ENDLIST\n",
            media.page(),
        ).unwrap());
        media.core.state.lock().await.pieces.push(Some(playlist.clone()));
        let cached = media.core.pieces_of(0).await.unwrap();
        assert!(Arc::ptr_eq(&playlist, &cached));
        let track = PagePieces { media: media.core.clone(), index: 0 };
        assert_eq!(track.list().await.unwrap(), playlist.list);
    }

    #[tokio::test]
    async fn cancelled_refresh_allows_a_new_resolver() {
        let media = PageRelayMedia::new(
            url("https://example.invalid/page"),
            Arc::new(Pending),
            None,
            Duration::ZERO,
        );
        let refresh = || Box::pin(media.core.refresh(0, "expired".into()));
        let mut leader = refresh();
        let mut joiner = refresh();
        assert!(futures_util::poll!(&mut leader).is_pending());
        assert!(futures_util::poll!(&mut joiner).is_pending());
        drop(leader);
        assert!(matches!(
            futures_util::poll!(&mut joiner),
            std::task::Poll::Ready(Err(_))
        ));
        let mut replacement = refresh();
        assert!(futures_util::poll!(&mut replacement).is_pending());
    }

    /// 'link classifier: media types and media file names are files; pages,
    /// HLS, errors are not' (`yt_dlp_test.dart`).
    #[test]
    fn link_classifier() {
        let file =
            |status: u16, type_: &str, link: &str| looks_like_media_file(status, type_, &url(link));
        assert!(file(206, "video/mp4", "https://a/watch"));
        assert!(file(200, "audio/mpeg", "https://a/x"));
        assert!(file(
            206,
            "application/octet-stream",
            "https://a/dir/ep%201.MKV?sig=1"
        ));
        assert!(file(200, "binary/octet-stream", "https://a/f.mp4"));
        assert!(!file(206, "application/octet-stream", "https://a/download"));
        assert!(!file(200, "text/html", "https://x.com/u/status/1/video/1"));
        assert!(!file(200, "text/html", "https://a/fake.mp4"));
        assert!(!file(
            200,
            "application/vnd.apple.mpegurl",
            "https://a/index.m3u8"
        ));
        assert!(!file(403, "video/mp4", "https://a/x.mp4"));
        assert!(file(206, "application/x-matroska", "https://a/watch"));
    }

    /// Media file name edges of [`has_media_extension`].
    #[test]
    fn media_extension_edges() {
        assert!(has_media_extension(&url("https://a/dir/ep%201.MKV?sig=1")));
        assert!(has_media_extension(&url("https://a/x.MP4")));
        assert!(!has_media_extension(&url("https://a/download")));
        assert!(!has_media_extension(&url("https://a/.mkv")));
        assert!(!has_media_extension(&url("https://a/x.txt")));
        assert!(!has_media_extension(&url("https://a/x.mkvv")));
        assert!(!has_media_extension(&url("https://a/dir/")));
        assert!(!has_media_extension(&url("mailto:someone@example.com")));
    }

    /// 'page title: og:title first (any attribute order), else `<title>`,
    /// entities decoded' (`yt_dlp_test.dart`).
    #[test]
    fn page_title() {
        assert_eq!(
            html_title(
                "<title>Plain</title><meta content=\"Tom &amp; Jerry &#39;24\" property=\"og:title\">"
            ),
            Some("Tom & Jerry '24".to_string())
        );
        assert_eq!(
            html_title("<head><TITLE>\n  A  &quot;page&quot;\n</TITLE></head>"),
            Some("A \"page\"".to_string())
        );
        assert_eq!(html_title("<p>nothing</p>"), None);
        // Any attribute order, name= too, single-quoted content.
        assert_eq!(
            html_title("<meta name=\"og:title\" content=\"Named\">"),
            Some("Named".to_string())
        );
        assert_eq!(
            html_title("<meta property=\"og:title\" content='SQ'>"),
            Some("SQ".to_string())
        );
        // An empty og:title falls through to the next source.
        assert_eq!(
            html_title("<meta content=\"\" property=\"og:title\"><title>Fall</title>"),
            Some("Fall".to_string())
        );
    }

    /// Entities: numeric first (so `&#38;lt;` ends up `<`), named last
    /// (so `&amp;quot;` stays once-escaped), whitespace collapsed.
    #[test]
    fn unescape_entity_order() {
        assert_eq!(
            html_title("<title>&amp;quot; &#38;lt; &#x41; &#65; &#99999999999;</title>"),
            Some("&quot; < A A &#99999999999;".to_string())
        );
    }

    /// 'play errors in plain words' (`yt_dlp_test.dart`) plus the status
    /// code edges.
    #[test]
    fn play_errors_plain_words() {
        assert_eq!(
            play_error_text(
                "[BiliBili] BV1x: Unable to download webpage: HTTP Error 412: Precondition Failed"
            ),
            NEEDS_COOKIES_TEXT
        );
        assert_eq!(
            play_error_text("Sign in to confirm your age"),
            NEEDS_COOKIES_TEXT
        );
        assert_eq!(
            play_error_text(
                "ERROR: [BiliBili] 1Zzpp6WEda: No video formats found!; please report this issue on \
https://github.com/yt-dlp/yt-dlp/issues"
            ),
            NO_FORMATS_TEXT
        );
        assert_eq!(
            play_error_text("the video server answered HTTP error 403 Forbidden"),
            NOT_ALLOWED_TEXT
        );
        assert_eq!(play_error_text("HTTP Error 404: Not Found"), NOT_FOUND_TEXT);
        assert_eq!(
            play_error_text("Unsupported URL: https://example.com/login/403"),
            NOT_A_VIDEO_PAGE_TEXT
        );
        assert_eq!(
            play_error_text("cannot open the link: SocketException: Failed host lookup"),
            UNREACHABLE_TEXT
        );
        assert_eq!(
            play_error_text("the video stream could not be opened"),
            "the video stream could not be opened"
        );
        assert_eq!(play_error_text(NOT_ALLOWED_TEXT), NOT_ALLOWED_TEXT);
        // 410 is not found; a 4xx without plain words stays as is.
        assert_eq!(play_error_text("HTTP Error 410: Gone"), NOT_FOUND_TEXT);
        assert_eq!(
            play_error_text("HTTP Error 401: Unauthorized"),
            "HTTP Error 401: Unauthorized"
        );
    }

    /// Empty collapses to "Couldn't open it"; over 100 characters truncates
    /// to 99 plus the ellipsis (Dart counts UTF-16 code units).
    #[test]
    fn play_error_length() {
        assert_eq!(play_error_text("   "), "Couldn't open it");
        assert_eq!(play_error_text(""), "Couldn't open it");
        let long = "x".repeat(150);
        let t = play_error_text(&long);
        assert!(t.starts_with(&"x".repeat(99)));
        assert!(t.ends_with('…'));
        assert_eq!(t.chars().count(), 100);
        let exactly_100 = "y".repeat(100);
        assert_eq!(play_error_text(&exactly_100), exactly_100);
        // An astral character counts as two UTF-16 units, like Dart.
        let emoji = "Anime4K ﬁx 🌈 for the session".repeat(4);
        let t = play_error_text(&emoji);
        assert!(t.ends_with('…'));
        assert!(t.encode_utf16().count() <= 100);
    }

    /// Cookies mention logic (D11).
    #[test]
    fn cookies_mention_logic() {
        assert!(may_need_sign_in("HTTP Error 412: Precondition Failed"));
        assert!(may_need_sign_in("No video formats found!"));
        assert!(!may_need_sign_in(
            "the video server answered HTTP error 403 Forbidden"
        ));
        let note = "used Firefox's cookies, which have none for bilibili.com: sign in to bilibili.com there";
        assert_eq!(
            with_cookie_note(NEEDS_COOKIES_TEXT, Some(note)),
            format!("This site needs cookies ({note}) — Settings → Player → yt-dlp → Cookies")
        );
        assert_eq!(
            with_cookie_note(NO_FORMATS_TEXT, Some("no cookies were used")),
            "No video found: it may need signing in (no cookies were used)"
        );
        assert_eq!(
            with_cookie_note(NOT_ALLOWED_TEXT, Some("note")),
            NOT_ALLOWED_TEXT
        );
        assert_eq!(
            with_cookie_note(NEEDS_COOKIES_TEXT, None),
            NEEDS_COOKIES_TEXT
        );
        assert_eq!(
            with_cookie_note(NEEDS_COOKIES_TEXT, Some("")),
            NEEDS_COOKIES_TEXT
        );
    }

    #[test]
    fn not_a_video() {
        assert_eq!(not_a_video_text(None), "Not a video");
        assert_eq!(
            not_a_video_text(Some("Unsupported URL: https://x")),
            "Not a video (and yt-dlp couldn't read it: Unsupported URL: https://x)"
        );
    }
}
