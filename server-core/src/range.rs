// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/range.rs
//! Port of the HTTP Range helpers behind the media endpoint:
//! `RangeRequest` and `contentTypeForFile` from
//! `packages/core/lib/src/media_source.dart`, and `MediaGate`,
//! `MediaResolution`, `resolveMediaRequest` and `MediaLog` from
//! `packages/server/lib/src/media_endpoint.dart` (the pure core of the
//! `/m/...` routes; mounting the routes themselves is the server crate's
//! SRV-12 work).
//!
//! Parity sources: the Range table in ARCHITECTURE.md ("Host local file")
//! and the pure-table group of `packages/server/test/media_endpoint_test.dart`,
//! ported whole below, header value by header value. The `mpv` wire patterns
//! recorded in ARCHITECTURE.md (probe, `bytes=0-`, tail cues, seek storm) are
//! exercised byte-exactly in `tests/watch_range_parity.rs`.
//!
//! Scope notes, matching the Dart reference:
//! - [`RangeRequest::parse`] handles one range only; a raw multi-range
//!   header is unsatisfiable there. The mounted endpoint instead takes the
//!   first range of the typed header the framework hands it and keeps the
//!   unit ([`first_range_header`]), so a multi-range request serves its
//!   first range and a non-`bytes` unit still gets 416.
//! - The endpoint ignores `If-Range` and has no HEAD branch (the routes are
//!   mounted GET-only; the log records the method verbatim); neither affects
//!   the resolution.
//! - `int.tryParse` is mirrored for signed decimal forms only, see
//!   [`parse_int`].

use std::fmt;

use indexmap::IndexMap;

/// Whether a media request may be served at all. Mirrors `MediaGate` in the
/// Dart server's `session.dart`: bad or unknown token -> `Unauthorized`,
/// unknown session -> `Gone`, no media/file on the host -> `Offline`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MediaGate {
    /// Serve the media.
    #[default]
    Ok,
    /// Unknown session: 410.
    Gone,
    /// Bad or unknown viewer token: 401.
    Unauthorized,
    /// The host has no file (or is still fetching it): 503.
    Offline,
}

/// One satisfiable `bytes=` range of an item `size` bytes long. Ported from
/// `RangeRequest` in `media_source.dart`; sizes are `i64` to keep Dart's
/// signed arithmetic (a suffix can reach below zero before clamping).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeRequest {
    /// First byte offset to serve.
    pub start: i64,
    /// Last byte offset to serve, or None for an open-ended range (to EOF).
    pub end: Option<i64>,
    /// The media's byte count the header was parsed against.
    pub size: i64,
}

impl RangeRequest {
    /// Bytes the range covers: `(end ?? size - 1) - start + 1`.
    pub fn content_length(&self) -> i64 {
        self.end.unwrap_or(self.size - 1) - self.start + 1
    }

    /// The `Content-Range` header value: `bytes a-b/size` (open-ended reads
    /// to `size - 1`).
    pub fn content_range(&self) -> String {
        let end = self.end.unwrap_or(self.size - 1);
        let (start, size) = (self.start, self.size);
        format!("bytes {start}-{end}/{size}")
    }

    /// Parses a `Range` header against an item `size` bytes long, exactly
    /// like the Dart reference:
    ///
    /// - None, empty, not `bytes=` or a foreign unit: None;
    /// - `bytes=-n`: last `n` bytes (clamped to the whole item); `n <= 0`
    ///   or unparseable: None;
    /// - `bytes=a-`: from `a` to EOF; `a` unparseable, negative or past the
    ///   end: None;
    /// - `bytes=a-b`: `a..=b` with `b` clamped to the last byte; more than
    ///   one `-` (a raw multi-range header), `b < a` or unparseable: None.
    pub fn parse(header: Option<&str>, size: i64) -> Option<Self> {
        let header = header?;
        if header.is_empty() {
            return None;
        }
        let value = header.trim();
        let spec = value.strip_prefix("bytes=")?;
        if let Some(suffix) = spec.strip_prefix('-') {
            let suffix = parse_int(suffix)?;
            if suffix <= 0 {
                return None;
            }
            let start = (size - suffix).clamp(0, size);
            return Some(Self {
                start,
                end: None,
                size,
            });
        }
        let mut parts = spec.split('-');
        let first = parts.next()?;
        let second = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let start = parse_int(first.trim())?;
        if start < 0 || start >= size {
            return None;
        }
        let end = second.trim();
        if end.is_empty() {
            return Some(Self {
                start,
                end: None,
                size,
            });
        }
        let end = parse_int(end)?;
        if end < start {
            return None;
        }
        Some(Self {
            start,
            end: Some(end.clamp(0, size - 1)),
            size,
        })
    }
}

/// Dart `int.tryParse` for the shapes a Range header can carry: an optional
/// sign and decimal digits, nothing else. (Dart also accepts `0x` hex and
/// digit-separator underscores; no player sends those and no test covers
/// them, so they stay unparsed here.)
fn parse_int(s: &str) -> Option<i64> {
    let digits = s
        .strip_prefix('+')
        .or_else(|| s.strip_prefix('-'))
        .unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

/// The endpoint's typed-header reduction (`mountMediaRoute` /
/// `mountSessionMediaRoute`): the server framework hands the `Range` header
/// over as a typed header of unit + ranges; the endpoint takes the first
/// range and keeps the unit, so a multi-range request serves its first range
/// and a non-`bytes` unit re-serializes into something
/// [`RangeRequest::parse`] rejects (416). A raw header that cannot be typed
/// at all reduces to None, which the route then serves like a request
/// without a Range (200 full).
pub fn first_range_header(raw: &str) -> Option<String> {
    let (unit, specs) = raw.trim().split_once('=')?;
    let first = specs.split(',').next()?.trim();
    let (start, end) = first.split_once('-')?;
    let (start, end) = (start.trim(), end.trim());
    if start.is_empty() && end.is_empty() {
        return None;
    }
    for part in [start, end] {
        if !part.is_empty() && parse_int(part).is_none() {
            return None;
        }
    }
    Some(format!("{unit}={start}-{end}"))
}

/// The response shape the media routes build from a resolution: status,
/// headers in construction order (like the Dart map), and the byte window to
/// stream (`end` None = to EOF; error statuses carry `start 0, end 0`).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaResolution {
    pub status: u16,
    pub headers: IndexMap<String, String>,
    pub start: i64,
    pub end: Option<i64>,
}

impl MediaResolution {
    /// Bytes to send for an item `size` bytes long:
    /// `(end ?? size - 1) - start + 1`.
    pub fn content_length(&self, size: i64) -> i64 {
        self.end.unwrap_or(size - 1) - self.start + 1
    }
}

/// One media request for the log (a `MediaLog` in the Dart endpoint): route,
/// range, outcome and bytes, a few per member and outcome every 30 s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaLog {
    pub method: String,
    pub path: String,
    pub range_header: Option<String>,
    pub status: u16,
    pub bytes_written: i64,
    pub duration_ms: i64,
}

impl fmt::Display for MediaLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} range={} -> {} bytes={} {}ms",
            self.method,
            self.path,
            self.range_header.as_deref().unwrap_or("-"),
            self.status,
            self.bytes_written,
            self.duration_ms
        )
    }
}

fn base(content_type: &str) -> IndexMap<String, String> {
    IndexMap::from([
        ("accept-ranges".to_string(), "bytes".to_string()),
        ("content-type".to_string(), content_type.to_string()),
    ])
}

/// The pure Range table every media route goes through, ported from
/// `resolveMediaRequest`:
///
/// | Request | Response |
/// |---|---|
/// | gated (`Gone`/`Unauthorized`/`Offline`) | 410 / 401 / 503 + `Retry-After: 2` |
/// | no Range | 200, `Content-Length` = size |
/// | `bytes=a-b` | 206, `Content-Range: bytes a-b/size` |
/// | `bytes=a-` | 206 to EOF |
/// | `bytes=-n` | 206 last n bytes |
/// | unsatisfiable | 416, `Content-Range: bytes */size` |
///
/// Always `Accept-Ranges: bytes` and a `Content-Type` from the extension
/// ([`content_type_for_file`]).
pub fn resolve_media_request(
    range_header: Option<&str>,
    size: i64,
    filename: &str,
    gate: MediaGate,
) -> MediaResolution {
    let content_type = content_type_for_file(filename);
    match gate {
        MediaGate::Gone => MediaResolution {
            status: 410,
            headers: base(content_type),
            start: 0,
            end: Some(0),
        },
        MediaGate::Unauthorized => MediaResolution {
            status: 401,
            headers: base(content_type),
            start: 0,
            end: Some(0),
        },
        MediaGate::Offline => {
            let mut headers = base(content_type);
            headers.insert("retry-after".to_string(), "2".to_string());
            MediaResolution {
                status: 503,
                headers,
                start: 0,
                end: Some(0),
            }
        }
        MediaGate::Ok => resolve_ok(range_header, size, base(content_type)),
    }
}

fn resolve_ok(
    range_header: Option<&str>,
    size: i64,
    base: IndexMap<String, String>,
) -> MediaResolution {
    if range_header.is_none_or(|h| h.trim().is_empty()) {
        let mut headers = base;
        headers.insert("content-length".to_string(), size.to_string());
        return MediaResolution {
            status: 200,
            headers,
            start: 0,
            end: None,
        };
    }
    let Some(parsed) = RangeRequest::parse(range_header, size) else {
        let mut headers = base;
        headers.insert("content-range".to_string(), format!("bytes */{size}"));
        return MediaResolution {
            status: 416,
            headers,
            start: 0,
            end: Some(0),
        };
    };
    let start = parsed.start;
    let end = parsed.end.unwrap_or(size - 1);
    let mut headers = base;
    headers.insert(
        "content-range".to_string(),
        format!("bytes {start}-{end}/{size}"),
    );
    headers.insert("content-length".to_string(), (end - start + 1).to_string());
    MediaResolution {
        status: 206,
        headers,
        start: parsed.start,
        end: parsed.end,
    }
}

/// The media `Content-Type` for a filename, from its (case-insensitive)
/// extension; everything unknown, including a name without a dot, is
/// `application/octet-stream`.
pub fn content_type_for_file(filename: &str) -> &'static str {
    let ext = match filename.rfind('.') {
        Some(dot) => filename[dot..].to_ascii_lowercase(),
        None => String::new(),
    };
    match ext.as_str() {
        ".mkv" => "video/x-matroska",
        ".mp4" | ".m4v" => "video/mp4",
        ".webm" => "video/webm",
        ".avi" => "video/x-msvideo",
        ".mov" => "video/quicktime",
        ".ts" => "video/mp2t",
        ".mp3" => "audio/mpeg",
        ".mka" => "audio/x-matroska",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: i64 = 1000;

    fn header<'a>(res: &'a MediaResolution, name: &str) -> Option<&'a str> {
        res.headers.get(name).map(String::as_str)
    }

    // ---- the Dart pure table (media_endpoint_test.dart) ----

    #[test]
    fn no_range_is_200_full_with_exact_length() {
        let r = resolve_media_request(None, SIZE, "a.mkv", MediaGate::Ok);
        assert_eq!(r.status, 200);
        assert_eq!(header(&r, "accept-ranges"), Some("bytes"));
        assert_eq!(header(&r, "content-type"), Some("video/x-matroska"));
        assert_eq!(header(&r, "content-length"), Some("1000"));
        assert_eq!(r.start, 0);
        assert_eq!(r.end, None);
        assert_eq!(r.content_length(SIZE), SIZE);
    }

    #[test]
    fn closed_range_is_206_exact_bytes_with_content_range() {
        let r = resolve_media_request(Some("bytes=0-99"), SIZE, "a.mkv", MediaGate::Ok);
        assert_eq!(r.status, 206);
        assert_eq!(header(&r, "content-range"), Some("bytes 0-99/1000"));
        assert_eq!(header(&r, "content-length"), Some("100"));
    }

    #[test]
    fn open_ended_range_is_206_to_eof() {
        let r = resolve_media_request(Some("bytes=900-"), SIZE, "b.mp4", MediaGate::Ok);
        assert_eq!(r.status, 206);
        assert_eq!(header(&r, "content-range"), Some("bytes 900-999/1000"));
        assert_eq!(header(&r, "content-length"), Some("100"));
        assert_eq!(header(&r, "content-type"), Some("video/mp4"));
    }

    #[test]
    fn suffix_range_serves_the_tail_mkv_cues_probe() {
        let r = resolve_media_request(Some("bytes=-500"), SIZE, "c.mkv", MediaGate::Ok);
        assert_eq!(r.status, 206);
        assert_eq!(r.start, 500);
        assert_eq!(header(&r, "content-length"), Some("500"));
    }

    #[test]
    fn out_of_range_start_is_416_with_bytes_star_size() {
        let r = resolve_media_request(Some("bytes=5000-6000"), SIZE, "a.mkv", MediaGate::Ok);
        assert_eq!(r.status, 416);
        assert_eq!(header(&r, "content-range"), Some("bytes */1000"));
    }

    #[test]
    fn gates_gone_auth_and_offline() {
        assert_eq!(
            resolve_media_request(None, 10, "a.mkv", MediaGate::Gone).status,
            410
        );
        assert_eq!(
            resolve_media_request(None, 10, "a.mkv", MediaGate::Unauthorized).status,
            401
        );
        let off = resolve_media_request(None, 10, "a.mkv", MediaGate::Offline);
        assert_eq!(off.status, 503);
        assert!(!header(&off, "retry-after").unwrap_or_default().is_empty());
    }

    #[test]
    fn content_types_by_extension() {
        assert_eq!(content_type_for_file("x.MKV"), "video/x-matroska");
        assert_eq!(content_type_for_file("x.mp4"), "video/mp4");
        assert_eq!(content_type_for_file("x.webm"), "video/webm");
        assert_eq!(content_type_for_file("x.avi"), "video/x-msvideo");
        assert_eq!(
            content_type_for_file("x.unknown"),
            "application/octet-stream"
        );
        // The full extension table from media_source.dart.
        assert_eq!(content_type_for_file("x.m4v"), "video/mp4");
        assert_eq!(content_type_for_file("x.mov"), "video/quicktime");
        assert_eq!(content_type_for_file("x.ts"), "video/mp2t");
        assert_eq!(content_type_for_file("x.mp3"), "audio/mpeg");
        assert_eq!(content_type_for_file("x.mka"), "audio/x-matroska");
        assert_eq!(content_type_for_file("noext"), "application/octet-stream");
        assert_eq!(content_type_for_file("x."), "application/octet-stream");
    }

    // ---- RangeRequest::parse edges (media_source.dart) ----

    #[test]
    fn parse_rejects_missing_malformed_and_foreign_units() {
        assert_eq!(RangeRequest::parse(None, SIZE), None);
        assert_eq!(RangeRequest::parse(Some(""), SIZE), None);
        assert_eq!(RangeRequest::parse(Some("   "), SIZE), None);
        assert_eq!(RangeRequest::parse(Some("items=0-5"), SIZE), None);
        assert_eq!(RangeRequest::parse(Some("bytes="), SIZE), None);
        assert_eq!(RangeRequest::parse(Some("bytes=-"), SIZE), None);
        assert_eq!(RangeRequest::parse(Some("bytes=0"), SIZE), None);
        assert_eq!(RangeRequest::parse(Some("bytes=0-99-200"), SIZE), None);
        assert_eq!(RangeRequest::parse(Some("bytes=abc-"), SIZE), None);
        assert_eq!(RangeRequest::parse(Some("bytes=5-3"), SIZE), None);
        // A raw multi-range header is unsatisfiable; the endpoint's typed
        // reduction serves its first range instead (first_range_header).
        assert_eq!(RangeRequest::parse(Some("bytes=0-99,200-299"), SIZE), None);
    }

    #[test]
    fn parse_open_ended_and_suffix_shapes() {
        let open = RangeRequest::parse(Some("bytes=0-"), SIZE).unwrap();
        assert_eq!((open.start, open.end), (0, None));
        let last_byte = RangeRequest::parse(Some("bytes=999-"), SIZE).unwrap();
        assert_eq!(last_byte.content_length(), 1);
        let suffix = RangeRequest::parse(Some("bytes=-500"), SIZE).unwrap();
        assert_eq!((suffix.start, suffix.end), (500, None));
        assert_eq!(suffix.content_length(), 500);
        let last = RangeRequest::parse(Some("bytes=-1"), SIZE).unwrap();
        assert_eq!(last.start, 999);
        // A suffix larger than the item clamps to the whole item.
        let whole = RangeRequest::parse(Some("bytes=-5000"), SIZE).unwrap();
        assert_eq!(whole.start, 0);
        assert_eq!(whole.content_length(), SIZE);
        assert_eq!(RangeRequest::parse(Some("bytes=-0"), SIZE), None);
        assert_eq!(RangeRequest::parse(Some("bytes=-x"), SIZE), None);
        assert_eq!(RangeRequest::parse(Some("bytes=1000-"), SIZE), None);
    }

    #[test]
    fn parse_clamps_ends_and_tolerates_padding() {
        let clamped = RangeRequest::parse(Some("bytes=0-5000"), SIZE).unwrap();
        assert_eq!(clamped.end, Some(999));
        assert_eq!(clamped.content_length(), SIZE);
        assert_eq!(clamped.content_range(), "bytes 0-999/1000");
        let spaced = RangeRequest::parse(Some(" bytes= 0 - 99 "), SIZE).unwrap();
        assert_eq!((spaced.start, spaced.end), (0, Some(99)));
        let open_range = RangeRequest::parse(Some("bytes=0-"), SIZE).unwrap();
        assert_eq!(open_range.content_range(), "bytes 0-999/1000");
    }

    #[test]
    fn parse_with_a_zero_size_is_unsatisfiable_but_never_panics() {
        assert_eq!(RangeRequest::parse(Some("bytes=0-"), 0), None);
        // Dart's arithmetic: a suffix clamps to start 0 and reads to "EOF".
        let empty = RangeRequest::parse(Some("bytes=-5"), 0).unwrap();
        assert_eq!(empty.start, 0);
        assert_eq!(empty.content_length(), 0);
        let full = resolve_media_request(None, 0, "x.ts", MediaGate::Ok);
        assert_eq!(full.status, 200);
        assert_eq!(header(&full, "content-length"), Some("0"));
        assert_eq!(content_type_for_file("x.ts"), "video/mp2t");
    }

    // ---- the endpoint's typed-header reduction ----

    #[test]
    fn first_range_reduction_keeps_the_unit_and_the_first_spec() {
        assert_eq!(
            first_range_header("bytes=0-9,20-29").as_deref(),
            Some("bytes=0-9")
        );
        assert_eq!(
            first_range_header("bytes=-500").as_deref(),
            Some("bytes=-500")
        );
        assert_eq!(
            first_range_header("bytes=900-").as_deref(),
            Some("bytes=900-")
        );
        assert_eq!(
            first_range_header("items=0-5").as_deref(),
            Some("items=0-5")
        );
        assert_eq!(
            first_range_header(" bytes= 0 - 9 ").as_deref(),
            Some("bytes=0-9")
        );
        assert_eq!(first_range_header("no-unit"), None);
        assert_eq!(first_range_header("bytes=broken"), None);
        assert_eq!(first_range_header("bytes=-"), None);
    }

    #[test]
    fn empty_header_strings_resolve_as_a_full_200_like_dart() {
        let r = resolve_media_request(Some("   "), SIZE, "a.mkv", MediaGate::Ok);
        assert_eq!(r.status, 200);
        assert_eq!(header(&r, "content-length"), Some("1000"));
    }

    // ---- the log line ----

    #[test]
    fn media_log_line_matches_the_dart_format() {
        let log = MediaLog {
            method: "get".to_string(),
            path: "/m/s1/tok/clip.mkv".to_string(),
            range_header: Some("bytes=0-9".to_string()),
            status: 206,
            bytes_written: 10,
            duration_ms: 3,
        };
        assert_eq!(
            log.to_string(),
            "get /m/s1/tok/clip.mkv range=bytes=0-9 -> 206 bytes=10 3ms"
        );
        let none = MediaLog {
            range_header: None,
            status: 503,
            ..log.clone()
        };
        assert!(none.to_string().contains("range=- -> 503"));
    }
}
