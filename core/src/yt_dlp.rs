//! yt-dlp's answers, parsed: what a page resolved to (title, live,
//! formats, subtitles), which formats a relay reads, and what a
//! player opens. A pure port of Dart `yt_dlp.dart`'s parsing and
//! picking (the subprocess, download and cookies-file machinery
//! stays app-side). Input is `yt-dlp -J` JSON as `serde_json::Value`.

use std::cmp::Ordering;
use std::collections::HashMap;

use serde_json::Value;

use crate::link_probe::scheme_of;

/// The formats a player opens for a page: the best video up to 1080p
/// with the best audio, else the best single file (Dart `playFormat`,
/// yt_dlp.dart:364). Sent to yt-dlp as `-f`; its pick comes back as
/// `requested_formats`.
pub const PLAY_FORMAT: &str = "bv*[height<=1080]+ba/b";
/// The subtitles a player gets: every language but Bilibili's danmaku
/// (Dart `playSubLangs`, yt_dlp.dart:367).
pub const PLAY_SUB_LANGS: &str = "all,-danmaku";
/// Default height cap for the pickers (Dart `maxHeight = 1080`).
pub const MAX_HEIGHT: i64 = 1080;

const PIECES_PROTOCOLS: &[&str] = &["m3u8_native", "m3u8", "http_dash_segments"];
const SINGLE_FILE_EXTS: &[&str] = &["mp4", "webm", "mov", "m4v", "mkv"];
const AUDIO_EXTS: &[&str] = &["m4a", "mp4", "webm", "opus", "ogg", "mp3"];

/// Dart string interpolation of a JSON scalar (`'${value}'`): null
/// reads "null", strings themselves, numbers/booleans their text.
fn dart_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        _ => "null".to_owned(),
    }
}

fn str_field<'a>(m: &'a serde_json::Map<String, Value>, key: &str) -> String {
    match m.get(key) {
        Some(Value::String(s)) => s.trim().to_owned(),
        _ => String::new(),
    }
}

fn num_field(m: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    m.get(key).and_then(Value::as_f64)
}

/// The host of [url] for log lines (Dart `Uri.host`): after the
/// scheme, before the first `/`, `?`, `#` or port colon.
pub fn host_of(url: &str) -> String {
    let rest = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or("").to_owned(),
        None => authority.split(':').next().unwrap_or("").to_owned(),
    }
}

/// One DASH fragment of a segmented format (Dart `fragments`):
/// its URL and duration when yt-dlp gave one (a first fragment
/// without a duration is the init section).
#[derive(Clone, Debug, PartialEq)]
pub struct YtDlpFragment {
    pub url: String,
    pub duration: Option<f64>,
}

/// One playable format of a resolved page: a URL and the headers
/// yt-dlp says to send with it. Port of Dart `YtDlpFormat`
/// (yt_dlp.dart:36-110); headers keep Dart's map order (a `Vec` of
/// pairs; the Cookie replacement keeps its first position).
#[derive(Clone, Debug, PartialEq)]
pub struct YtDlpFormat {
    pub id: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub height: Option<i64>,
    pub ext: String,
    /// yt-dlp's `downloader_options.http_chunk_size`.
    pub chunk_size: Option<i64>,
    /// The format's exact byte size (`filesize`) when yt-dlp
    /// reported one. Kept apart from the approximation below: only
    /// an exact size may stand in for a range probe, and even then
    /// only as fallback metadata (the serving side probes the
    /// authoritative length itself, as Dart's `HttpRelayBytes.size`
    /// does, relay.dart:148-160).
    pub filesize: Option<i64>,
    /// The format's approximate byte size (`filesize_approx`):
    /// metadata only, never an authoritative length.
    pub filesize_approx: Option<i64>,
    /// yt-dlp's `protocol` (`https`, `m3u8_native`, ...).
    pub protocol: String,
    /// DASH fragments (`http_dash_segments` only).
    pub fragments: Option<Vec<YtDlpFragment>>,
}

impl YtDlpFormat {
    /// From one of yt-dlp's formats: its `http_headers` plus its
    /// `cookies` as a Cookie header (Dart `_of`, yt_dlp.dart:70).
    pub fn of(f: &serde_json::Map<String, Value>) -> Self {
        let mut headers: Vec<(String, String)> = Vec::new();
        if let Some(Value::Object(h)) = f.get("http_headers") {
            for (k, v) in h {
                headers.push((k.clone(), dart_str(v)));
            }
        }
        let cookie = cookie_header_of(f.get("cookies"));
        if !cookie.is_empty() {
            set_header(&mut headers, "Cookie".to_owned(), cookie);
        }
        let h = num_field(f, "height").map(|n| n as i64).unwrap_or(0);
        let chunk = f
            .get("downloader_options")
            .and_then(Value::as_object)
            .and_then(|o| o.get("http_chunk_size"))
            .and_then(Value::as_f64)
            .filter(|n| *n > 0.0)
            .map(|n| n as i64);
        YtDlpFormat {
            // Dart `'${f['format_id'] ?? ''}'`: absent/null reads empty.
            id: match f.get("format_id") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => String::new(),
                Some(other) => dart_str(other),
            },
            url: f.get("url").and_then(Value::as_str).unwrap_or_default().to_owned(),
            headers,
            height: (h != 0).then_some(h),
            ext: f.get("ext").map(dart_str).unwrap_or_default(),
            chunk_size: chunk,
            filesize: num_field(f, "filesize")
                .filter(|n| *n > 0.0)
                .map(|n| n as i64),
            filesize_approx: num_field(f, "filesize_approx")
                .filter(|n| *n > 0.0)
                .map(|n| n as i64),
            protocol: f.get("protocol").map(dart_str).unwrap_or_default(),
            fragments: if f.get("protocol").and_then(Value::as_str) == Some("http_dash_segments") {
                fragments_of(f)
            } else {
                None
            },
        }
    }

    /// Relayed as pieces (see the relay slice), not as a byte stream.
    pub fn is_pieces(&self) -> bool {
        PIECES_PROTOCOLS.contains(&self.protocol.as_str())
    }

    /// For the log: no URL query, header names only (Dart `describe`).
    pub fn describe(&self) -> String {
        let names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        let mut s = format!("{} {} {}", self.id, self.protocol, self.ext);
        if let Some(h) = self.height {
            s.push_str(&format!(" {h}p"));
        }
        s.push_str(&format!(" @{} headers=[{}]", host_of(&self.url), names.join(",")));
        if let Some(c) = self.chunk_size {
            s.push_str(&format!(" chunk={c}"));
        }
        if let Some(frags) = &self.fragments {
            s.push_str(&format!(" fragments={}", frags.len()));
        }
        s
    }
}

/// Set `name` in [headers] Dart-map style: replace in place when the
/// name is already there, else append.
fn set_header(headers: &mut Vec<(String, String)>, name: String, value: String) {
    if let Some(slot) = headers.iter_mut().find(|(k, _)| *k == name) {
        slot.1 = value;
    } else {
        headers.push((name, value));
    }
}

/// yt-dlp's `fragments` (`url`, or `path` under `fragment_base_url`),
/// or `None` when one is not plain http(s) (Dart `_fragments`,
/// yt_dlp.dart:93). Relative paths resolve per RFC 3986 (Dart
/// `Uri.resolve`), dot segments included.
fn fragments_of(f: &serde_json::Map<String, Value>) -> Option<Vec<YtDlpFragment>> {
    let raw = f.get("fragments")?.as_array()?;
    if raw.is_empty() {
        return None;
    }
    let base = f
        .get("fragment_base_url")
        .and_then(Value::as_str)
        .or_else(|| f.get("url").and_then(Value::as_str))
        .unwrap_or("");
    let mut out = Vec::with_capacity(raw.len());
    for fr in raw {
        let fr = fr.as_object()?;
        let url = match fr.get("url").and_then(Value::as_str) {
            Some(u) => u.to_owned(),
            None => {
                let path = fr.get("path")?.as_str()?;
                resolve_reference(base, path)?
            }
        };
        if !matches!(scheme_of(&url).as_deref(), Some("http" | "https")) {
            return None;
        }
        out.push(YtDlpFragment {
            url,
            duration: fr.get("duration").and_then(Value::as_f64),
        });
    }
    Some(out)
}

/// The five components of an RFC 3986 URI reference (appendix B).
#[derive(Debug, Default)]
struct RefParts<'a> {
    scheme: Option<&'a str>,
    authority: Option<&'a str>,
    path: &'a str,
    query: Option<&'a str>,
    fragment: Option<&'a str>,
}

/// Split [s] into scheme, authority, path, query and fragment without
/// decoding or normalising anything (RFC 3986 appendix B grammar).
fn split_reference(s: &str) -> RefParts<'_> {
    let (rest, fragment) = match s.find('#') {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let (rest, query) = match rest.find('?') {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    let (scheme, rest) = match rest.find(':') {
        Some(i) => {
            let candidate = &rest[..i];
            let valid = candidate.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && candidate
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
            if valid {
                (Some(candidate), &rest[i + 1..])
            } else {
                (None, rest)
            }
        }
        None => (None, rest),
    };
    let (authority, path) = match rest.strip_prefix("//") {
        Some(after) => match after.find('/') {
            Some(i) => (Some(&after[..i]), &after[i..]),
            None => (Some(after), ""),
        },
        None => (None, rest),
    };
    RefParts { scheme, authority, path, query, fragment }
}

/// RFC 3986 §5.2.4 `remove_dot_segments`.
fn remove_dot_segments(path: &str) -> String {
    let mut input = path.to_owned();
    let mut output = String::new();
    while !input.is_empty() {
        if input.starts_with("../") {
            input.drain(..3);
        } else if input.starts_with("./") {
            input.drain(..2);
        } else if input.starts_with("/./") {
            input.replace_range(..3, "/");
        } else if input == "/." {
            input = "/".to_owned();
        } else if input.starts_with("/../") {
            input.replace_range(..4, "/");
            if let Some(i) = output.rfind('/') {
                output.truncate(i);
            }
        } else if input == "/.." {
            input = "/".to_owned();
            if let Some(i) = output.rfind('/') {
                output.truncate(i);
            }
        } else if input == "." || input == ".." {
            input.clear();
        } else {
            let start = usize::from(input.starts_with('/'));
            let end = input[start..].find('/').map_or(input.len(), |i| start + i);
            output.push_str(&input[..end]);
            input.drain(..end);
        }
    }
    output
}

fn merge_paths(base: &RefParts<'_>, reference_path: &str) -> String {
    if base.authority.is_some() && base.path.is_empty() {
        return format!("/{reference_path}");
    }
    match base.path.rfind('/') {
        Some(i) => format!("{}{}", &base.path[..=i], reference_path),
        None => reference_path.to_owned(),
    }
}

fn build_reference(
    scheme: Option<&str>,
    authority: Option<&str>,
    path: &str,
    query: Option<&str>,
    fragment: Option<&str>,
) -> String {
    let mut out = String::new();
    if let Some(s) = scheme {
        out.push_str(s);
        out.push(':');
    }
    if let Some(a) = authority {
        out.push_str("//");
        out.push_str(a);
    }
    out.push_str(path);
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// RFC 3986 §5.2.2 reference resolution against [base] (Dart
/// `Uri.resolve` semantics): parent/dot segments, query-only and
/// fragment-only references, network-path and absolute-path forms.
/// [reference]'s own query or fragment is never parsed as path text.
fn resolve_reference(base: &str, reference: &str) -> Option<String> {
    let b = split_reference(base);
    let base_scheme = b.scheme?;
    let r = split_reference(reference);
    if let Some(s) = r.scheme {
        let path = remove_dot_segments(r.path);
        return Some(build_reference(Some(s), r.authority, &path, r.query, r.fragment));
    }
    if r.authority.is_some() {
        let path = remove_dot_segments(r.path);
        return Some(build_reference(Some(base_scheme), r.authority, &path, r.query, r.fragment));
    }
    if r.path.is_empty() {
        let query = r.query.or(b.query);
        return Some(build_reference(
            Some(base_scheme),
            b.authority,
            b.path,
            query,
            r.fragment,
        ));
    }
    let path = if r.path.starts_with('/') {
        remove_dot_segments(r.path)
    } else {
        remove_dot_segments(&merge_paths(&b, r.path))
    };
    Some(build_reference(
        Some(base_scheme),
        b.authority,
        &path,
        r.query,
        r.fragment,
    ))
}

/// A format a relay plays as one of a media's tracks: `kind` is
/// `video` or `audio`, empty for a single file holding both
/// (Dart `YtDlpTrack`, yt_dlp.dart:116).
#[derive(Clone, Debug, PartialEq)]
pub struct YtDlpTrack {
    pub kind: String,
    pub format: YtDlpFormat,
}

/// A page's subtitle track for a player (`requested_subtitles`,
/// Dart `YtDlpSubtitle`, yt_dlp.dart:370). Data only; the subtitle
/// menu wiring is a later slice.
#[derive(Clone, Debug, PartialEq)]
pub struct YtDlpSubtitle {
    pub lang: String,
    pub name: String,
    pub url: String,
    pub ext: String,
}

/// What a player opens for a page, as yt-dlp resolved it
/// ([`PLAY_FORMAT`]): one file, or a video and an audio stream
/// played together, with the headers its CDN wants. Port of Dart
/// `YtDlpPlay` (yt_dlp.dart:383-438); URLs are bound to the
/// resolving machine (its address, its cookies).
#[derive(Clone, Debug, PartialEq)]
pub struct YtDlpPlay {
    pub urls: Vec<String>,
    pub headers: Vec<(String, String)>,
    pub subtitles: Vec<YtDlpSubtitle>,
}

impl YtDlpPlay {
    /// The URL mpv opens: the file, or an EDL of the streams.
    pub fn mpv_url(&self) -> String {
        if self.urls.len() == 1 {
            self.urls[0].clone()
        } else {
            mpv_edl(&self.urls)
        }
    }

    /// From `yt-dlp -J`: its `requested_formats`, else the top-level
    /// format; `None` when none of them is something a player can
    /// open (Dart `YtDlpPlay.parse`, yt_dlp.dart:394).
    pub fn parse(j: &serde_json::Map<String, Value>) -> Option<YtDlpPlay> {
        let picked: Vec<&serde_json::Map<String, Value>> = match j.get("requested_formats") {
            Some(Value::Array(list)) => list.iter().filter_map(Value::as_object).collect(),
            _ => match j.get("url") {
                Some(Value::String(_)) => vec![j],
                _ => Vec::new(),
            },
        };
        if picked.is_empty() {
            return None;
        }
        let mut urls = Vec::with_capacity(picked.len());
        for f in &picked {
            urls.push(play_url(f)?);
        }
        let first = picked[0];
        let mut headers: Vec<(String, String)> = Vec::new();
        if let Some(Value::Object(h)) = first.get("http_headers") {
            for (k, v) in h {
                if let Some(vs) = v.as_str() {
                    headers.push((k.clone(), vs.to_owned()));
                }
            }
        }
        let cookie = cookie_header_of(first.get("cookies"));
        if !cookie.is_empty() {
            set_header(&mut headers, "Cookie".to_owned(), cookie);
        }
        let mut subtitles = Vec::new();
        if let Some(Value::Object(requested)) = j.get("requested_subtitles") {
            for (lang, v) in requested {
                let Some(v) = v.as_object() else { continue };
                if lang == "danmaku" {
                    continue;
                }
                let Some(url) = v.get("url").and_then(Value::as_str) else {
                    continue;
                };
                let ext = v.get("ext").and_then(Value::as_str).unwrap_or("");
                if ext == "xml" || ext == "json" {
                    continue;
                }
                subtitles.push(YtDlpSubtitle {
                    lang: lang.clone(),
                    name: v
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    url: url.to_owned(),
                    ext: ext.to_owned(),
                });
            }
        }
        Some(YtDlpPlay { urls, headers, subtitles })
    }
}

fn play_url(f: &serde_json::Map<String, Value>) -> Option<String> {
    let protocol = f.get("protocol").and_then(Value::as_str).unwrap_or("https");
    if protocol.starts_with("http_dash") {
        let manifest = f.get("manifest_url")?.as_str()?;
        return manifest.starts_with("http").then(|| manifest.to_owned());
    }
    let url = f.get("url")?.as_str()?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    ["http", "https", "m3u8", "m3u8_native"]
        .contains(&protocol)
        .then(|| url.to_owned())
}

/// An mpv `edl://` URL playing [urls] as the streams of one file,
/// each `%<byte length>%`-framed so `;` and `,` inside a URL are
/// safe (Dart `mpvEdl`, relay.dart:61).
pub fn mpv_edl(urls: &[String]) -> String {
    let parts: Vec<String> = urls.iter().map(|u| format!("!no_clip;%{}%{}", u.len(), u)).collect();
    format!("edl://{}", parts.join(";!new_stream;"))
}

/// A Cookie header from yt-dlp's `cookies` field (`name=value;
/// Domain=...; Path=/; ...`): the name=value pairs, attributes
/// dropped (Dart `cookieHeaderOf`, yt_dlp.dart:442).
pub fn cookie_header_of(cookies: Option<&Value>) -> String {
    let Some(s) = cookies.and_then(Value::as_str) else {
        return String::new();
    };
    if s.trim().is_empty() {
        return String::new();
    }
    const ATTRIBUTES: &[&str] = &[
        "domain", "path", "expires", "max-age", "secure", "httponly", "samesite", "comment", "version",
    ];
    let mut pairs = Vec::new();
    for part in s.split(';') {
        let t = part.trim();
        let Some(i) = t.find('=') else { continue };
        let name = t[..i].trim();
        if i == 0 || ATTRIBUTES.contains(&name.to_ascii_lowercase().as_str()) {
            continue;
        }
        pairs.push(format!("{}={}", name, t[i + 1..].trim()));
    }
    pairs.join("; ")
}

/// The last `ERROR:` line of yt-dlp's stderr without its prefixes
/// (`ERROR: [twitter] 123: No video` -> `No video`), else the last
/// line (Dart `ytDlpErrorText`, yt_dlp.dart:458).
pub fn yt_dlp_error_text(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.is_empty() {
        return "yt-dlp failed".to_owned();
    }
    let err = lines
        .iter()
        .rev()
        .find(|l| l.starts_with("ERROR:"))
        .copied()
        .unwrap_or(lines[lines.len() - 1]);
    let err = err.strip_prefix("ERROR:").unwrap_or(err).trim_start();
    // `^\[[^\]]+\]\s*[^:\s]*:\s*`
    if let Some(rest) = err.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            let after = rest[close + 1..].trim_start();
            let token_end = after.find(|c: char| c == ':' || c.is_whitespace()).unwrap_or(after.len());
            // The regex needs the token then ':'; a token reaching the
            // end without ':' does not match, so [x] alone stays.
            if token_end < after.len() && after[token_end..].starts_with(':') {
                return after[token_end + 1..].trim_start().to_owned();
            }
        }
    }
    err.to_owned()
}

// ---------------------------------------------------------------- picks

type FmtMap<'a> = &'a serde_json::Map<String, Value>;

/// A plain http(s) format with a URL, not DRM-protected (Dart
/// `_httpUrl`, yt_dlp.dart:197). Storyboard-shaped formats carry
/// neither a single-file extension nor a video codec pair below, so
/// the picks exclude them without a special case.
fn http_url(f: &Value) -> bool {
    let Some(f) = f.as_object() else { return false };
    if f.get("has_drm") == Some(&Value::Bool(true)) {
        return false;
    }
    let (Some(url), Some(protocol)) = (f.get("url").and_then(Value::as_str), f.get("protocol").and_then(Value::as_str))
    else {
        return false;
    };
    if protocol != "http" && protocol != "https" {
        return false;
    }
    matches!(scheme_of(url).as_deref(), Some("http" | "https"))
}

/// A segmented format (HLS playlist or DASH fragments) over http(s),
/// not DRM-protected (Dart `_piecesUrl`, yt_dlp.dart:208).
fn pieces_url(f: &Value) -> bool {
    let Some(f) = f.as_object() else { return false };
    if f.get("has_drm") == Some(&Value::Bool(true)) {
        return false;
    }
    let Some(protocol) = f.get("protocol").and_then(Value::as_str) else {
        return false;
    };
    if !PIECES_PROTOCOLS.contains(&protocol) {
        return false;
    }
    let Some(url) = f.get("url").and_then(Value::as_str) else {
        return false;
    };
    if !matches!(scheme_of(url).as_deref(), Some("http" | "https")) {
        return false;
    }
    protocol != "http_dash_segments" || fragments_of(f).is_some()
}

fn height_of(f: FmtMap) -> i64 {
    num_field(f, "height").map(|n| n as i64).unwrap_or(0)
}

/// `tbr`, else `abr`, else 0 (Dart `_tbr`, yt_dlp.dart:217).
fn tbr_of(f: FmtMap) -> f64 {
    num_field(f, "tbr").or_else(|| num_field(f, "abr")).unwrap_or(0.0)
}

/// Height order: up to [max_height] the tallest first, then the
/// shortest above it (Dart `_byHeight`, yt_dlp.dart:222).
fn by_height(ha: i64, hb: i64, max_height: i64) -> Ordering {
    let ina = ha <= max_height;
    let inb = hb <= max_height;
    if ina != inb {
        return if ina { Ordering::Less } else { Ordering::Greater };
    }
    if ina {
        hb.cmp(&ha)
    } else {
        ha.cmp(&hb)
    }
}

fn codec_is(f: FmtMap, key: &str, want_none: bool) -> bool {
    match f.get(key) {
        Some(Value::String(s)) => (s == "none") == want_none,
        // Dart: absent/null codec is "not none" for the single-file
        // rule and "not a string" (excluded) for the split lists.
        _ => !want_none,
    }
}

fn codec_present_string(f: FmtMap, key: &str) -> bool {
    matches!(f.get(key), Some(Value::String(s)) if s != "none")
}

fn ext_in(f: FmtMap, set: &[&str]) -> bool {
    set.contains(&f.get("ext").and_then(Value::as_str).unwrap_or(""))
}

/// The best single-file format of [formats]: video and audio both
/// present (or not known to be absent), plain http(s), a video
/// container; the tallest up to [max_height], else the shortest
/// above it; mp4/webm and higher bitrate break ties (Dart
/// `pickSingleFile`, yt_dlp.dart:232).
pub fn pick_single_file(formats: &[Value], max_height: i64) -> Option<YtDlpFormat> {
    let mut ok: Vec<FmtMap> = formats
        .iter()
        .filter(|f| http_url(f))
        .filter_map(Value::as_object)
        .filter(|f| !codec_is(f, "vcodec", true) && !codec_is(f, "acodec", true) && ext_in(f, SINGLE_FILE_EXTS))
        .collect();
    if ok.is_empty() {
        return None;
    }
    let mp4 = |f: FmtMap| matches!(f.get("ext").and_then(Value::as_str), Some("mp4" | "webm"));
    ok.sort_by(|a, b| {
        let h = by_height(height_of(a), height_of(b), max_height);
        if h != Ordering::Equal {
            return h;
        }
        if mp4(a) != mp4(b) {
            return if mp4(a) { Ordering::Less } else { Ordering::Greater };
        }
        tbr_of(b).partial_cmp(&tbr_of(a)).unwrap_or(Ordering::Equal)
    });
    Some(YtDlpFormat::of(ok[0]))
}

/// Codec compactness rank (Dart `_videoCodecRank`, yt_dlp.dart:253):
/// HEVC, then AV1, then VP9, then h264, then anything else.
fn video_codec_rank(f: FmtMap) -> i64 {
    let c = f.get("vcodec").map(dart_str).unwrap_or_default().to_ascii_lowercase();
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

fn pick_pair(mut video: Vec<FmtMap>, mut audio: Vec<FmtMap>, max_height: i64) -> Option<(YtDlpFormat, YtDlpFormat)> {
    if video.is_empty() || audio.is_empty() {
        return None;
    }
    video.sort_by(|a, b| {
        let h = by_height(height_of(a), height_of(b), max_height);
        if h != Ordering::Equal {
            return h;
        }
        let c = video_codec_rank(a).cmp(&video_codec_rank(b));
        if c != Ordering::Equal {
            return c;
        }
        tbr_of(b).partial_cmp(&tbr_of(a)).unwrap_or(Ordering::Equal)
    });
    let drc = |f: FmtMap| f.get("format_id").map(dart_str).unwrap_or_default().contains("drc");
    let lang = |f: FmtMap| num_field(f, "language_preference").map(|n| n as i64).unwrap_or(0);
    let aac = |f: FmtMap| {
        f.get("ext").and_then(Value::as_str) == Some("m4a")
            || f.get("acodec").map(dart_str).unwrap_or_default().starts_with("mp4a")
    };
    audio.sort_by(|a, b| {
        if drc(a) != drc(b) {
            return if drc(a) { Ordering::Greater } else { Ordering::Less };
        }
        let l = lang(b).cmp(&lang(a));
        if l != Ordering::Equal {
            return l;
        }
        if aac(a) != aac(b) {
            return if aac(a) { Ordering::Less } else { Ordering::Greater };
        }
        tbr_of(b).partial_cmp(&tbr_of(a)).unwrap_or(Ordering::Equal)
    });
    Some((YtDlpFormat::of(video[0]), YtDlpFormat::of(audio[0])))
}

/// The best video-only + audio-only pair of plain http(s) files, or
/// `None` (Dart `pickSplit`, yt_dlp.dart:267).
pub fn pick_split(formats: &[Value], max_height: i64) -> Option<(YtDlpFormat, YtDlpFormat)> {
    let video: Vec<FmtMap> = formats
        .iter()
        .filter(|f| http_url(f))
        .filter_map(Value::as_object)
        .filter(|f| codec_is(f, "acodec", true) && codec_present_string(f, "vcodec") && ext_in(f, SINGLE_FILE_EXTS))
        .collect();
    let audio: Vec<FmtMap> = formats
        .iter()
        .filter(|f| http_url(f))
        .filter_map(Value::as_object)
        .filter(|f| codec_is(f, "vcodec", true) && codec_present_string(f, "acodec") && ext_in(f, AUDIO_EXTS))
        .collect();
    pick_pair(video, audio, max_height)
}

fn pair_wins(pair: &Option<(YtDlpFormat, YtDlpFormat)>, single: &Option<YtDlpFormat>, max_height: i64) -> bool {
    let Some(pair) = pair else { return false };
    let Some(single) = single else { return true };
    match (single.height, pair.0.height) {
        (Some(sh), Some(ph)) => by_height(ph, sh, max_height) == Ordering::Less,
        _ => false,
    }
}

/// Segmented formats (HLS / DASH): one muxed playlist unless a
/// video-only + audio-only pair is taller (Dart `pickPieces`,
/// yt_dlp.dart:314). A lone muxed playlist's track kind is `video`,
/// as in Dart.
pub fn pick_pieces(formats: &[Value], max_height: i64) -> Vec<YtDlpTrack> {
    let ok: Vec<FmtMap> = formats.iter().filter(|f| pieces_url(f)).filter_map(Value::as_object).collect();
    let mut muxed: Vec<FmtMap> = ok
        .iter()
        .copied()
        .filter(|f| !codec_is(f, "vcodec", true) && !codec_is(f, "acodec", true))
        .collect();
    muxed.sort_by(|a, b| {
        let h = by_height(height_of(a), height_of(b), max_height);
        if h != Ordering::Equal {
            h
        } else {
            tbr_of(b).partial_cmp(&tbr_of(a)).unwrap_or(Ordering::Equal)
        }
    });
    let pair = pick_pair(
        ok.iter()
            .copied()
            .filter(|f| codec_is(f, "acodec", true) && !codec_is(f, "vcodec", true))
            .collect(),
        ok.iter()
            .copied()
            .filter(|f| codec_is(f, "vcodec", true) && !codec_is(f, "acodec", true))
            .collect(),
        max_height,
    );
    let single = muxed.first().map(|f| YtDlpFormat::of(f));
    if pair_wins(&pair, &single, max_height) {
        let (v, a) = pair.unwrap();
        return vec![
            YtDlpTrack { kind: "video".to_owned(), format: v },
            YtDlpTrack { kind: "audio".to_owned(), format: a },
        ];
    }
    match single {
        Some(f) => vec![YtDlpTrack { kind: "video".to_owned(), format: f }],
        None => Vec::new(),
    }
}

/// What a relay reads of [formats]: the single file unless a video +
/// audio pair is taller; with neither, segmented playlists; empty
/// when there is nothing (Dart `pickTracks`, yt_dlp.dart:333).
pub fn pick_tracks(formats: &[Value], max_height: i64) -> Vec<YtDlpTrack> {
    let single = pick_single_file(formats, max_height);
    let split = pick_split(formats, max_height);
    if pair_wins(&split, &single, max_height) {
        let (v, a) = split.unwrap();
        return vec![
            YtDlpTrack { kind: "video".to_owned(), format: v },
            YtDlpTrack { kind: "audio".to_owned(), format: a },
        ];
    }
    if let Some(f) = single {
        return vec![YtDlpTrack { kind: String::new(), format: f }];
    }
    pick_pieces(formats, max_height)
}

// ------------------------------------------------------------------ info

/// What `yt-dlp -J` says about a page (Dart `YtDlpInfo`,
/// yt_dlp.dart:119). `tracks` is what a relay reads; `play` is what
/// a player opens.
#[derive(Clone, Debug, PartialEq)]
pub struct YtDlpInfo {
    pub title: String,
    pub uploader: String,
    pub extractor: String,
    pub webpage_url: String,
    /// Seconds; `None` when unknown (a live stream).
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    pub is_live: bool,
    pub tracks: Vec<YtDlpTrack>,
    /// Every relayable format by id.
    pub formats: HashMap<String, YtDlpFormat>,
    pub play: Option<YtDlpPlay>,
}

impl YtDlpInfo {
    /// Parses `yt-dlp -J` output; a playlist answer uses its first
    /// entry (Dart `YtDlpInfo.parse`, yt_dlp.dart:165).
    pub fn parse(j: &serde_json::Map<String, Value>) -> Result<YtDlpInfo, String> {
        if j.get("_type").and_then(Value::as_str) == Some("playlist") {
            if let Some(entries) = j.get("entries").and_then(Value::as_array) {
                let first = entries.iter().filter_map(Value::as_object).next();
                let Some(first) = first else {
                    return Err("the page has no videos".to_owned());
                };
                return YtDlpInfo::parse(first);
            }
        }
        let title = {
            let t = str_field(j, "title");
            if t.is_empty() { str_field(j, "fulltitle") } else { t }
        };
        let uploader = {
            let u = str_field(j, "uploader");
            if u.is_empty() { str_field(j, "channel") } else { u }
        };
        let extractor = {
            let e = str_field(j, "extractor_key");
            if e.is_empty() { str_field(j, "extractor") } else { e }
        };
        let formats: Vec<Value> = match j.get("formats") {
            Some(Value::Array(list)) => list.clone(),
            _ => match j.get("url") {
                Some(Value::String(_)) => vec![Value::Object(j.clone())],
                _ => Vec::new(),
            },
        };
        let live_status = j.get("live_status").and_then(Value::as_str);
        let is_live = j.get("is_live") == Some(&Value::Bool(true))
            || live_status == Some("is_live")
            || live_status == Some("is_upcoming");
        let mut format_map = HashMap::new();
        for f in &formats {
            if http_url(f) || pieces_url(f) {
                if let Some(obj) = f.as_object() {
                    // Dart map comprehension: a later format with the
                    // same id replaces the earlier one.
                    let fmt = YtDlpFormat::of(obj);
                    format_map.insert(fmt.id.clone(), fmt);
                }
            }
        }
        let thumbnail = str_field(j, "thumbnail");
        Ok(YtDlpInfo {
            title,
            uploader,
            extractor,
            webpage_url: str_field(j, "webpage_url"),
            duration: j.get("duration").and_then(Value::as_f64),
            thumbnail: (!thumbnail.is_empty()).then_some(thumbnail),
            is_live,
            tracks: if is_live { Vec::new() } else { pick_tracks(&formats, MAX_HEIGHT) },
            formats: format_map,
            play: YtDlpPlay::parse(j),
        })
    }

    /// One line for the log (Dart `describe`, yt_dlp.dart:156).
    pub fn describe(&self) -> String {
        let t = if self.tracks.is_empty() {
            "nothing a relay can read".to_owned()
        } else {
            self.tracks
                .iter()
                .map(|t| {
                    format!(
                        "{} {}",
                        if t.kind.is_empty() { "file" } else { &t.kind },
                        t.format.describe()
                    )
                })
                .collect::<Vec<_>>()
                .join(" + ")
        };
        let dur = self.duration.map(|d| format!("{d:.0}")).unwrap_or_else(|| "?".to_owned());
        format!(
            "{}{}, {} s, {} relayable formats; tracks: {}",
            self.extractor,
            if self.is_live { " live" } else { "" },
            dur,
            self.formats.len(),
            t
        )
    }
}

/// What the app opens for a resolved page: the load string for mpv
/// (a single URL or an EDL), the headers to send with it, and the
/// page's metadata. Built from [`YtDlpInfo`]: the player pick
/// (`play`, yt-dlp's own `-f` choice) first, as Dart's pipeline
/// plays it; with no player pick but relayable tracks, the tracks
/// (one file, or an EDL of video + audio, first track's headers) —
/// reachable only for dumps made without `-f`.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedMedia {
    pub load: String,
    pub headers: Vec<(String, String)>,
    pub title: String,
    /// Seconds; `None` when unknown (a live stream).
    pub duration_secs: Option<f64>,
    pub is_live: bool,
    pub subtitles: Vec<YtDlpSubtitle>,
    pub thumbnail: Option<String>,
}

impl ResolvedMedia {
    pub fn from_info(info: &YtDlpInfo) -> Result<ResolvedMedia, String> {
        let (load, headers, subtitles) = match &info.play {
            Some(play) => (play.mpv_url(), play.headers.clone(), play.subtitles.clone()),
            None => {
                if info.tracks.is_empty() {
                    return Err("no format a player opens".to_owned());
                }
                let urls: Vec<String> = info.tracks.iter().map(|t| t.format.url.clone()).collect();
                let load = if urls.len() == 1 { urls[0].clone() } else { mpv_edl(&urls) };
                (load, info.tracks[0].format.headers.clone(), Vec::new())
            }
        };
        Ok(ResolvedMedia {
            load,
            headers,
            title: info.title.clone(),
            duration_secs: info.duration,
            is_live: info.is_live,
            subtitles,
            thumbnail: info.thumbnail.clone(),
        })
    }

    /// Parse a `yt-dlp -J` dump straight to what a player opens.
    pub fn from_dump(j: &Value) -> Result<ResolvedMedia, String> {
        let obj = j.as_object().ok_or_else(|| "unreadable yt-dlp output: not an object".to_owned())?;
        let info = YtDlpInfo::parse(obj)?;
        ResolvedMedia::from_info(&info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn f(id: &str, protocol: &str, vcodec: Value, acodec: Value, height: Value) -> Value {
        f_tbr(id, protocol, vcodec, acodec, height, "mp4", 0)
    }

    fn f_tbr(id: &str, protocol: &str, vcodec: Value, acodec: Value, height: Value, ext: &str, tbr: i64) -> Value {
        json!({
            "format_id": id, "protocol": protocol, "vcodec": vcodec, "acodec": acodec,
            "height": height, "ext": ext, "tbr": tbr,
            "url": format!("https://cdn.example/{id}"),
            "http_headers": {"User-Agent": "UA"},
        })
    }

    fn info_of(j: Value) -> YtDlpInfo {
        YtDlpInfo::parse(j.as_object().unwrap()).unwrap()
    }

    #[test]
    fn single_file_pick_tallest_progressive_not_split_hls() {
        // Dart yt_dlp_test.dart:23-33.
        let pick = pick_single_file(
            &[
                f("hls-audio", "m3u8_native", json!("none"), Value::Null, Value::Null),
                f_tbr("http-256", "https", Value::Null, Value::Null, json!(270), "mp4", 256),
                f_tbr("http-2176", "https", Value::Null, Value::Null, json!(598), "mp4", 2176),
                f_tbr("http-832", "https", Value::Null, Value::Null, json!(360), "mp4", 832),
                f("hls-430", "m3u8_native", json!("avc1"), json!("none"), json!(598)),
            ],
            MAX_HEIGHT,
        )
        .unwrap();
        assert_eq!((pick.id.as_str(), pick.height), ("http-2176", Some(598)));
        assert_eq!(pick.headers, vec![("User-Agent".to_owned(), "UA".to_owned())]);
    }

    #[test]
    fn single_file_none_for_split_or_hls_only() {
        // Dart yt_dlp_test.dart:35-43.
        assert!(pick_single_file(
            &[
                f("140", "https", json!("none"), json!("mp4a"), Value::Null),
                f("137", "https", json!("avc1"), json!("none"), json!(1080)),
                f("96", "m3u8_native", json!("avc1"), json!("mp4a"), json!(1080)),
            ],
            MAX_HEIGHT,
        )
        .is_none());
    }

    #[test]
    fn single_file_height_rule_and_mp4_tiebreak() {
        // Dart yt_dlp_test.dart:45-60.
        let pick = pick_single_file(
            &[
                f_tbr("4k", "https", json!("vp9"), json!("opus"), json!(2160), "webm", 0),
                f("720", "https", json!("avc1"), json!("mp4a"), json!(720)),
                f_tbr("1080mkv", "https", json!("avc1"), json!("mp4a"), json!(1080), "mkv", 0),
                f("1080", "https", json!("avc1"), json!("mp4a"), json!(1080)),
            ],
            MAX_HEIGHT,
        )
        .unwrap();
        assert_eq!(pick.id, "1080");
        let pick = pick_single_file(
            &[
                f_tbr("4k", "https", json!("vp9"), json!("opus"), json!(2160), "webm", 0),
                f_tbr("1440", "https", json!("vp9"), json!("opus"), json!(1440), "webm", 0),
            ],
            MAX_HEIGHT,
        )
        .unwrap();
        assert_eq!(pick.id, "1440");
    }

    #[test]
    fn info_metadata_and_playlist_first_entry() {
        // Dart yt_dlp_test.dart:62-75.
        let info = info_of(json!({
            "_type": "playlist",
            "entries": [{
                "title": "a girl. - https://t.co/x", "uploader": "a girl.", "duration": 6.3,
                "thumbnail": "https://pbs/x.jpg", "extractor_key": "Twitter",
                "formats": [f("http-2176", "https", Value::Null, Value::Null, json!(598))],
            }],
        }));
        assert_eq!(info.title, "a girl. - https://t.co/x");
        assert_eq!(info.uploader, "a girl.");
        assert_eq!(info.duration, Some(6.3));
        assert_eq!(info.thumbnail.as_deref(), Some("https://pbs/x.jpg"));
        assert_eq!(info.extractor, "Twitter");
        assert_eq!(info.tracks.len(), 1);
        assert_eq!(info.tracks[0].format.id, "http-2176");
    }

    fn youtube() -> Vec<Value> {
        vec![
            f_tbr("139", "https", json!("none"), json!("mp4a.40.5"), Value::Null, "m4a", 49),
            f_tbr("140", "https", json!("none"), json!("mp4a.40.2"), Value::Null, "m4a", 129),
            f_tbr("140-drc", "https", json!("none"), json!("mp4a.40.2"), Value::Null, "m4a", 129),
            f_tbr("251", "https", json!("none"), json!("opus"), Value::Null, "webm", 135),
            f_tbr("248", "https", json!("vp9"), json!("none"), json!(1080), "webm", 2600),
            f_tbr("137", "https", json!("avc1.640028"), json!("none"), json!(1080), "mp4", 4400),
            json!({
                "format_id": "299", "protocol": "https", "vcodec": "avc1.64002a", "acodec": "none",
                "height": 1080, "ext": "mp4", "tbr": 6000, "url": "https://cdn.example/299",
                "http_headers": {"User-Agent": "UA"},
                "downloader_options": {"http_chunk_size": 10485760},
            }),
            f_tbr("401", "https", json!("av01.0.12M.08"), json!("none"), json!(2160), "mp4", 18000),
            f("96", "m3u8_native", json!("avc1"), json!("mp4a"), json!(1080)),
        ]
    }

    #[test]
    fn youtube_pair_most_compact_codec_and_chunks() {
        // Dart yt_dlp_test.dart:93-98.
        let t = pick_tracks(&youtube(), MAX_HEIGHT);
        let got: Vec<(&str, &str)> = t.iter().map(|x| (x.kind.as_str(), x.format.id.as_str())).collect();
        assert_eq!(got, vec![("video", "248"), ("audio", "140")]);
        let info = info_of(json!({"title": "x", "formats": youtube()}));
        assert_eq!(info.formats["299"].chunk_size, Some(10485760));
        assert_eq!(info.formats["137"].height, Some(1080));
    }

    #[test]
    fn pair_wins_only_when_taller_and_live_has_no_tracks() {
        // Dart yt_dlp_test.dart:100-110.
        let single720 = f("22", "https", json!("avc1"), json!("mp4a"), json!(720));
        let mut with720 = vec![single720];
        with720.extend(youtube());
        let picked720 = pick_tracks(&with720, MAX_HEIGHT);
        let kinds: Vec<&str> = picked720.iter().map(|x| x.kind.as_str()).collect();
        assert_eq!(kinds, vec!["video", "audio"]);
        let single1080 = f("18", "https", json!("avc1"), json!("mp4a"), json!(1080));
        let mut with1080 = vec![single1080];
        with1080.extend(youtube());
        let t = pick_tracks(&with1080, MAX_HEIGHT);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].format.id, "18");
        let hls = f("96", "m3u8_native", json!("avc1"), json!("mp4a"), json!(1080));
        assert!(pick_tracks(&[hls], MAX_HEIGHT)[0].format.is_pieces());
        assert!(pick_tracks(&[f("96", "rtmp", json!("avc1"), json!("mp4a"), json!(1080))], MAX_HEIGHT).is_empty());
        let live = info_of(json!({"title": "x", "is_live": true, "formats": youtube()}));
        assert!(live.is_live);
        assert!(live.tracks.is_empty());
    }

    #[test]
    fn drc_audio_only_when_alone() {
        // Dart yt_dlp_test.dart:112-115.
        let y = youtube();
        let t = pick_tracks(&[y[2].clone(), y[4].clone()], MAX_HEIGHT);
        let ids: Vec<&str> = t.iter().map(|x| x.format.id.as_str()).collect();
        assert_eq!(ids, vec!["248", "140-drc"]);
    }

    #[test]
    fn codec_order_hevc_av1_vp9_h264() {
        // Dart yt_dlp_test.dart:254-263.
        let audio = f("140", "https", json!("none"), json!("mp4a.40.2"), Value::Null);
        let pick = |codecs: &[&str]| -> String {
            let mut formats: Vec<Value> = codecs
                .iter()
                .enumerate()
                .map(|(i, c)| f(&format!("v{i}"), "https", json!(c), json!("none"), json!(1080)))
                .collect();
            formats.push(audio.clone());
            pick_split(&formats, MAX_HEIGHT).unwrap().0.id
        };
        assert_eq!(pick(&["avc1.640033", "vp09.00.40.08", "av01.0.08M.08", "hvc1.1.6.L12"]), "v3");
        assert_eq!(pick(&["avc1.640033", "vp09.00.40.08", "av01.0.08M.08"]), "v2");
        assert_eq!(pick(&["avc1.640033", "vp09.00.40.08"]), "v1");
    }

    #[test]
    fn pieces_pair_and_dash_fragments_and_muxed_win() {
        // Dart yt_dlp_test.dart:227-252 (relay reading of the shapes).
        let tweet = vec![
            f_tbr("hls-audio-128000-Audio", "m3u8_native", json!("none"), Value::Null, Value::Null, "mp4", 128),
            f_tbr("hls-430", "m3u8_native", json!("avc1.64001F"), json!("none"), json!(598), "mp4", 430),
        ];
        let t = pick_tracks(&tweet, MAX_HEIGHT);
        let got: Vec<(&str, &str, bool)> = t.iter().map(|x| (x.kind.as_str(), x.format.id.as_str(), x.format.is_pieces())).collect();
        assert_eq!(got, vec![("video", "hls-430", true), ("audio", "hls-audio-128000-Audio", true)]);
        let mut with_file = tweet.clone();
        with_file.push(f("http-832", "https", Value::Null, Value::Null, json!(360)));
        let t = pick_tracks(&with_file, MAX_HEIGHT);
        assert_eq!(t[0].format.id, "http-832");

        let dash = json!({
            "format_id": "v", "protocol": "http_dash_segments", "vcodec": "avc1", "acodec": "none",
            "height": 1080, "ext": "mp4", "url": "https://cdn.example/v",
            "fragment_base_url": "https://cdn.example/b/",
            "fragments": [
                {"path": "init.mp4"},
                {"path": "s1.m4s", "duration": 4.0},
                {"url": "https://other.example/s2.m4s", "duration": 2.5},
            ],
        });
        let dash_audio = json!({
            "format_id": "a", "protocol": "http_dash_segments", "vcodec": "none", "acodec": "mp4a",
            "ext": "m4a", "url": "https://cdn.example/a",
            "fragments": [{"url": "https://cdn.example/a", "duration": 6.5}],
        });
        let t = pick_tracks(&[dash, dash_audio], MAX_HEIGHT);
        assert_eq!(t.len(), 2);
        let urls: Vec<&str> = t[0].format.fragments.as_ref().unwrap().iter().map(|fr| fr.url.as_str()).collect();
        assert_eq!(urls, vec!["https://cdn.example/b/init.mp4", "https://cdn.example/b/s1.m4s", "https://other.example/s2.m4s"]);

        let muxed = f("m", "m3u8_native", json!("avc1"), json!("mp4a"), json!(720));
        let mut with_muxed = vec![muxed];
        with_muxed.extend(tweet);
        let t = pick_tracks(&with_muxed, MAX_HEIGHT);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].format.id, "m");
        assert_eq!(t[0].kind, "video");
    }

    #[test]
    fn resolve_reference_follows_rfc3986() {
        // Dart Uri.resolve semantics; stronger than the friend's
        // Url::join tests (parent paths, query-only, fragment-only,
        // query slashes, dot segments).
        let base = "https://cdn.example/a/b/index.mpd";
        assert_eq!(resolve_reference(base, "../init.mp4").unwrap(), "https://cdn.example/a/init.mp4");
        assert_eq!(resolve_reference(base, "./seg.m4s").unwrap(), "https://cdn.example/a/b/seg.m4s");
        assert_eq!(resolve_reference(base, "../../x").unwrap(), "https://cdn.example/x");
        assert_eq!(resolve_reference(base, "seg.m4s").unwrap(), "https://cdn.example/a/b/seg.m4s");
        assert_eq!(resolve_reference(base, ".").unwrap(), "https://cdn.example/a/b/");
        assert_eq!(resolve_reference(base, "./").unwrap(), "https://cdn.example/a/b/");
        assert_eq!(
            resolve_reference(base, "/abs/y/../x").unwrap(),
            "https://cdn.example/abs/x"
        );
        assert_eq!(resolve_reference(base, "//host/x").unwrap(), "https://host/x");
        assert_eq!(
            resolve_reference(base, "https://other/a/../b?q=1#z").unwrap(),
            "https://other/b?q=1#z"
        );
        assert_eq!(
            resolve_reference(base, "seg.m4s?tok=a/b").unwrap(),
            "https://cdn.example/a/b/seg.m4s?tok=a/b"
        );

        // Authority without a path merges onto "/".
        assert_eq!(
            resolve_reference("https://cdn.example", "a.mp4").unwrap(),
            "https://cdn.example/a.mp4"
        );

        // Query/fragment in the base must never leak into the path.
        let queried = "https://cdn.example/a/file.mpd?t=a/b#old";
        assert_eq!(
            resolve_reference(queried, "seg.m4s").unwrap(),
            "https://cdn.example/a/seg.m4s"
        );
        assert_eq!(
            resolve_reference(queried, "?x=1").unwrap(),
            "https://cdn.example/a/file.mpd?x=1"
        );
        assert_eq!(
            resolve_reference(queried, "#f").unwrap(),
            "https://cdn.example/a/file.mpd?t=a/b#f"
        );
        assert_eq!(
            resolve_reference(queried, "").unwrap(),
            "https://cdn.example/a/file.mpd?t=a/b"
        );
        assert_eq!(
            resolve_reference("https://cdn.example/a/b/", "").unwrap(),
            "https://cdn.example/a/b/"
        );
        assert_eq!(
            resolve_reference("https://cdn.example/a/b/file.mpd#frag", "x").unwrap(),
            "https://cdn.example/a/b/x"
        );

        // Duplicate slashes stay (RFC remove_dot_segments only).
        assert_eq!(
            resolve_reference("https://cdn.example/a//b/file", "../x").unwrap(),
            "https://cdn.example/a//x"
        );

        // Relative or missing base cannot resolve.
        assert_eq!(resolve_reference("", "a.mp4"), None);
        assert_eq!(resolve_reference("/a/b/c.mpd", "a.mp4"), None);

        // Non-http(s) results still reject at the fragments_of gate.
        let bad = json!({
            "format_id": "v", "protocol": "http_dash_segments", "vcodec": "avc1", "acodec": "none",
            "height": 1080, "ext": "mp4", "url": "ftp://cdn.example/b/",
            "fragment_base_url": "ftp://cdn.example/b/",
            "fragments": [{"path": "../init.mp4"}],
        });
        let fmt = YtDlpFormat::of(bad.as_object().unwrap());
        assert!(fmt.fragments.is_none());
    }

    #[test]
    fn track_headers_carry_cookies_and_describe_hides_values() {
        // Dart yt_dlp_test.dart:265-282.
        const COOKIES: &str =
            "SESSDATA=abc; Domain=.bilibili.com; Path=/; Secure; Expires=1999999999; buvid3=xyz; Domain=.bilibili.com";
        let mk = |id: &str, vcodec: &str, acodec: &str, height: Value| {
            json!({
                "format_id": id, "url": format!("https://cdn/{id}.m4s"), "protocol": "https", "ext": "mp4",
                "vcodec": vcodec, "acodec": acodec, "height": height,
                "http_headers": {"Referer": "https://www.bilibili.com/", "User-Agent": "UA"},
                "cookies": COOKIES,
            })
        };
        let v = mk("30080", "avc1.640032", "none", json!(1080));
        let a = mk("30280", "none", "mp4a.40.2", Value::Null);
        let info = info_of(json!({"title": "Page", "formats": [v.clone(), a.clone()], "requested_formats": [v, a]}));
        let want: Vec<(String, String)> = vec![
            ("Referer".to_owned(), "https://www.bilibili.com/".to_owned()),
            ("User-Agent".to_owned(), "UA".to_owned()),
            ("Cookie".to_owned(), "SESSDATA=abc; buvid3=xyz".to_owned()),
        ];
        let ids: Vec<&str> = info.tracks.iter().map(|t| t.format.id.as_str()).collect();
        assert_eq!(ids, vec!["30080", "30280"]);
        for t in &info.tracks {
            assert_eq!(t.format.headers, want, "track {}", t.kind);
        }
        assert_eq!(info.play.as_ref().unwrap().headers, want);
        assert!(!info.formats["30080"].describe().contains("SESSDATA"));
    }

    #[test]
    fn player_open_edl_headers_subtitles_but_danmaku() {
        // Dart yt_dlp_test.dart:284-324.
        let split = info_of(json!({
            "title": "Page",
            "formats": [],
            "requested_formats": [
                {
                    "format_id": "v", "url": "https://cdn/v.m4s", "protocol": "https",
                    "http_headers": {"Referer": "https://www.bilibili.com/", "User-Agent": "UA"},
                    "cookies": "SESSDATA=abc; Domain=.bilibili.com; Path=/; Secure; Expires=1999999999; buvid3=xyz; Domain=.bilibili.com",
                },
                {"format_id": "a", "url": "https://cdn/a.m4s", "protocol": "https", "http_headers": {"Referer": "other"}},
            ],
            "requested_subtitles": {
                "zh-CN": {"url": "https://subs/zh.vtt", "ext": "vtt", "name": "Chinese"},
                "danmaku": {"url": "https://comment/1.xml", "ext": "xml"},
            },
        }))
        .play
        .unwrap();
        assert_eq!(split.urls, vec!["https://cdn/v.m4s", "https://cdn/a.m4s"]);
        assert_eq!(split.mpv_url(), mpv_edl(&split.urls));
        assert_eq!(
            split.headers,
            vec![
                ("Referer".to_owned(), "https://www.bilibili.com/".to_owned()),
                ("User-Agent".to_owned(), "UA".to_owned()),
                ("Cookie".to_owned(), "SESSDATA=abc; buvid3=xyz".to_owned()),
            ]
        );
        let subs: Vec<String> = split
            .subtitles
            .iter()
            .map(|s| format!("{} {} {}", s.lang, s.name, s.url))
            .collect();
        assert_eq!(subs, vec!["zh-CN Chinese https://subs/zh.vtt"]);

        let single = info_of(json!({
            "title": "Tweet", "url": "https://video.twimg.com/v.mp4", "protocol": "https", "ext": "mp4",
            "http_headers": {"User-Agent": "UA"},
        }))
        .play
        .unwrap();
        assert_eq!(single.mpv_url(), "https://video.twimg.com/v.mp4");
        assert_eq!(single.headers, vec![("User-Agent".to_owned(), "UA".to_owned())]);

        let hls = info_of(json!({
            "title": "Live", "is_live": true,
            "requested_formats": [{"url": "https://x/live.m3u8", "protocol": "m3u8_native"}],
        }))
        .play
        .unwrap();
        assert_eq!(hls.mpv_url(), "https://x/live.m3u8");

        let dash = info_of(json!({
            "title": "DASH",
            "requested_formats": [{"url": "https://x/f", "protocol": "http_dash_segments", "manifest_url": "https://x/m.mpd"}],
        }));
        assert_eq!(dash.play.unwrap().mpv_url(), "https://x/m.mpd");

        assert!(info_of(json!({"title": "none", "formats": []})).play.is_none());
        assert!(info_of(json!({"title": "rtmp", "url": "rtmp://x/y", "protocol": "rtmp"})).play.is_none());

        assert_eq!(cookie_header_of(None), "");
        assert_eq!(cookie_header_of(Some(&json!("a=1; Path=/; HttpOnly; b=2=3"))), "a=1; b=2=3");
    }

    #[test]
    fn edl_framing_and_error_text() {
        // Dart yt_dlp_test.dart:138-146 (mpvEdl) and :200-202.
        assert_eq!(mpv_edl(&["http://x/a;b,c".to_owned()]), "edl://!no_clip;%14%http://x/a;b,c");
        assert_eq!(
            mpv_edl(&["http://h/0/x".to_owned(), "http://h/1/x".to_owned()]),
            "edl://!no_clip;%12%http://h/0/x;!new_stream;!no_clip;%12%http://h/1/x"
        );
        assert_eq!(
            yt_dlp_error_text("WARNING: x\nERROR: [twitter] 123: No video could be found in this tweet\n"),
            "No video could be found in this tweet"
        );
        assert_eq!(
            yt_dlp_error_text("ERROR: Unsupported URL: https://example.com/"),
            "Unsupported URL: https://example.com/"
        );
        assert_eq!(yt_dlp_error_text(""), "yt-dlp failed");
        assert_eq!(yt_dlp_error_text("just a line\nanother\n"), "another");
    }

    #[test]
    fn resolved_media_from_dump_and_storyboard_never_picked() {
        // A storyboard-shaped format (mhtml image strip) is in no
        // single-file ext set and no split codec list: never picked.
        let dump = json!({
            "title": "Page", "duration": 95.5, "thumbnail": "https://img/t.jpg",
            "formats": [
                {"format_id": "sb0", "protocol": "https", "vcodec": "none", "acodec": "none",
                 "ext": "mhtml", "url": "https://cdn.example/sb0"},
                {"format_id": "18", "protocol": "https", "vcodec": "avc1", "acodec": "mp4a",
                 "height": 360, "ext": "mp4", "url": "https://cdn.example/18.m4s",
                 "http_headers": {"User-Agent": "UA"}},
            ],
        });
        let r = ResolvedMedia::from_dump(&dump).unwrap();
        assert_eq!(r.load, "https://cdn.example/18.m4s");
        assert_eq!(r.title, "Page");
        assert_eq!(r.duration_secs, Some(95.5));
        assert!(!r.is_live);
        assert_eq!(r.thumbnail.as_deref(), Some("https://img/t.jpg"));
        assert_eq!(r.headers, vec![("User-Agent".to_owned(), "UA".to_owned())]);
        // Nothing playable at all: plain refusal.
        let err = ResolvedMedia::from_dump(&json!({"title": "x", "formats": []})).unwrap_err();
        assert_eq!(err, "no format a player opens");
    }

    #[test]
    fn format_filesize_and_approx_parse() {
        let f = info_of(json!({
            "title": "x",
            "formats": [
                {"format_id":"a","protocol":"https","vcodec":"avc1","acodec":"none","ext":"mp4","url":"https://cdn/a","filesize":12345},
                {"format_id":"b","protocol":"https","vcodec":"none","acodec":"mp4a","ext":"m4a","url":"https://cdn/b","filesize_approx":678.0},
                {"format_id":"c","protocol":"https","vcodec":"avc1","acodec":"mp4a","ext":"mp4","url":"https://cdn/c"},
            ],
        }));
        assert_eq!(f.formats["a"].filesize, Some(12345));
        assert_eq!(f.formats["a"].filesize_approx, None);
        assert_eq!(f.formats["b"].filesize, None, "approx is not exact");
        assert_eq!(f.formats["b"].filesize_approx, Some(678));
        assert_eq!(f.formats["c"].filesize, None);
        assert_eq!(f.formats["c"].filesize_approx, None);
        let tracks = pick_tracks(&[
            json!({"format_id":"a","protocol":"https","vcodec":"avc1","acodec":"none","ext":"mp4","url":"https://cdn/a","filesize":12345}),
            json!({"format_id":"b","protocol":"https","vcodec":"none","acodec":"mp4a","ext":"m4a","url":"https://cdn/b","filesize_approx":678.0}),
        ], MAX_HEIGHT);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].format.filesize, Some(12345));
    }
}
