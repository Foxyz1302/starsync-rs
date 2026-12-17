//! What a pasted link is, and why a link cannot be played, in plain
//! words: a pure port of Dart `link_probe.dart`'s classifier and
//! `playErrorText` rules (the HTTP `Range` probe network step of
//! Dart's `probeLink` is not ported here; the app classifies by URL,
//! as Dart's media plan does — see [`is_page_url`]).

/// Media file extensions (Dart `_mediaExtensions`, link_probe.dart:17).
const MEDIA_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "webm", "mov", "avi", "wmv", "flv", "ts", "m2ts", "mpg", "mpeg", "ogv", "mp3",
    "m4a", "flac", "opus", "ogg", "wav",
];
/// Content types that name a single media file (Dart `_fileTypes`, :22).
const FILE_TYPES: &[&str] = &["application/mp4", "application/ogg", "application/x-matroska"];
/// Content types that say nothing (Dart `_genericTypes`, :23).
const GENERIC_TYPES: &[&str] = &["", "application/octet-stream", "binary/octet-stream", "application/binary"];

pub const NEEDS_COOKIES_TEXT: &str =
    "This site needs cookies — Settings → Library & accounts → Web links → Cookies";
pub const NO_FORMATS_TEXT: &str =
    "No video found: it may need signing in (cookies: Settings → Library & accounts → Web links)";
pub const NOT_ALLOWED_TEXT: &str = "Not allowed (403)";
pub const NOT_FOUND_TEXT: &str = "Not found (404)";
pub const UNSUPPORTED_URL_TEXT: &str = "Not a video page yt-dlp knows";
pub const UNREACHABLE_TEXT: &str = "Couldn't reach the site";

/// The URL's scheme, lowercased (`http`, `https`, ...), or `None` when
/// the text has no valid scheme before any `/`, `?` or `#`.
pub fn scheme_of(url: &str) -> Option<String> {
    let colon = url.find(':')?;
    let scheme = &url[..colon];
    if scheme.is_empty()
        || !scheme
            .chars()
            .enumerate()
            .all(|(i, c)| c.is_ascii_alphanumeric() || (i > 0 && (c == '+' || c == '-' || c == '.')))
        || !scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    Some(scheme.to_ascii_lowercase())
}

/// Strip query and fragment before looking for slashes. Even a URL
/// without a path can have a full media URL in its query.
fn url_path(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let Some((_, rest)) = path.split_once("://") else {
        return path;
    };
    rest.split_once('/').map_or("", |(_, path)| path)
}

/// True when [url]'s file name ends in a media extension (`.mkv`,
/// `.mp4`, ...). Port of Dart `hasMediaExtension` (link_probe.dart:37):
/// the last non-empty path segment, a dot not in first position, and
/// the lowercased tail in the media set.
pub fn has_media_extension(url: &str) -> bool {
    let path = url_path(url);
    let Some(last) = path.split('/').rev().find(|s| !s.is_empty()) else {
        return false;
    };
    // Dart Uri.pathSegments decodes each segment once after splitting.
    let last = percent_encoding::percent_decode_str(last).decode_utf8_lossy();
    match last.rfind('.') {
        Some(dot) if dot > 0 => MEDIA_EXTENSIONS.contains(&last[dot + 1..].to_ascii_lowercase().as_str()),
        _ => false,
    }
}

/// Whether [url] is a web page to resolve through yt-dlp rather than
/// a media file to open as-is: Dart's media-plan rule
/// (`media_plan.dart:221`: http(s) and not named like a media file).
/// The pipeline's `_isPage` (media_pipeline.dart:201-207) also
/// excludes this server's own host; that exclusion lives at the sink
/// (`url_is_on_server`), and the coordinator's viewer plan
/// (`media_plan::plan_viewer_media`) decides `/r/`/`/j/`/`/m/` URLs
/// before a URL ever reaches classification as a page.
pub fn is_page_url(url: &str) -> bool {
    matches!(scheme_of(url).as_deref(), Some("http" | "https")) && !has_media_extension(url)
}

/// True when a `Range: bytes=0-0` answer ([status], [content_type]'s
/// mime type or "" when absent) means [url] is a media file: a
/// video/audio type, or a generic one on a media file name. Pages,
/// HLS playlists and errors are not. Port of Dart
/// `looksLikeMediaFile` (link_probe.dart:28).
pub fn looks_like_media_file(status: i64, content_type: &str, url: &str) -> bool {
    if status != 200 && status != 206 {
        return false;
    }
    let ty = content_type.to_ascii_lowercase();
    if ty.contains("mpegurl") {
        return false;
    }
    if ty.starts_with("video/") || ty.starts_with("audio/") || FILE_TYPES.contains(&ty.as_str()) {
        return true;
    }
    GENERIC_TYPES.contains(&ty.as_str()) && has_media_extension(url)
}

/// A page's `og:title`, else its `<title>`, entities decoded; `None`
/// if neither. Port of Dart `htmlTitle`/`_unescape`
/// (link_probe.dart:45-70), with the regexes replaced by a small
/// hand scan (same inputs, same result on the shapes pages take).
pub fn html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    // <meta ... property|name="og:title" ... content="...">, any order.
    let mut from = 0;
    while let Some(rel) = lower[from..].find("<meta") {
        let start = from + rel;
        let Some(gt) = lower[start..].find('>') else { break };
        let tag_end = start + gt;
        let tag = &html[start..=tag_end];
        let tag_lower = &lower[start..=tag_end];
        from = tag_end + 1;
        let is_og = ["property", "name"].iter().any(|attr| {
            attr_value(tag_lower, attr).is_some_and(|(a, b)| tag_lower[a..b].eq_ignore_ascii_case("og:title"))
        });
        if !is_og {
            continue;
        }
        if let Some(content) = attr_value(tag_lower, "content") {
            // Offsets line up: ascii-lowercasing preserves byte indices.
            let v = unescape(&tag[content.0..content.1]);
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    let t = lower.find("<title")?;
    let open_end = lower[t..].find('>')? + t + 1;
    let close = lower[open_end..].find("</title")? + open_end;
    let v = unescape(&html[open_end..close]);
    if v.is_empty() { None } else { Some(v) }
}

/// The (start, end) byte range of [attr]'s quoted value inside a
/// lowercased tag, for `attr\s*=\s*"..."` / `'...'` shapes.
fn attr_value(tag_lower: &str, attr: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(rel) = tag_lower[from..].find(attr) {
        let at = from + rel;
        // Attribute name must not be the tail of a longer name.
        if at > 0 {
            let prev = tag_lower.as_bytes()[at - 1];
            if prev.is_ascii_alphanumeric() || prev == b'-' || prev == b'_' {
                from = at + attr.len();
                continue;
            }
        }
        let mut i = at + attr.len();
        let bytes = tag_lower.as_bytes();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            from = at + attr.len();
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || !(bytes[i] == b'"' || bytes[i] == b'\'') {
            from = at + attr.len();
            continue;
        }
        let quote = bytes[i];
        let start = i + 1;
        let end = tag_lower[start..].find(quote as char)? + start;
        return Some((start, end));
    }
    None
}

/// Dart `_unescape` (link_probe.dart:58): numeric character references
/// first, then the named ones in order (ampersand last, so `&amp;amp;`
/// decodes once), whitespace collapsed, trimmed.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find("&#") {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 2..];
        let hex = tail.starts_with(['x', 'X']);
        let digits: String = tail
            .chars()
            .skip(if hex { 1 } else { 0 })
            .take_while(|c| {
                if hex {
                    c.is_ascii_hexdigit()
                } else {
                    c.is_ascii_digit()
                }
            })
            .collect();
        let after = &tail[(if hex { 1 } else { 0 }) + digits.len()..];
        let decoded = if after.starts_with(';') && !digits.is_empty() {
            u32::from_str_radix(&digits, if hex { 16 } else { 10 })
                .ok()
                .and_then(char::from_u32)
        } else {
            None
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &after[1..];
            }
            None => {
                // Not a reference Dart would decode: keep the `&#` and
                // move on (the digits are re-scanned as plain text).
                out.push_str("&#");
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    let named = [
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&nbsp;", " "),
        ("&amp;", "&"),
    ];
    for (from, to) in named {
        out = out.replace(from, to);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `\b<digits>\b` presence in [lower] (already lowercased).
fn contains_word_number(lower: &str, num: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(rel) = lower[from..].find(num) {
        let at = from + rel;
        let end = at + num.len();
        let before_ok = at == 0 || !is_word_byte(bytes[at - 1]);
        let after_ok = end >= bytes.len() || !is_word_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        from = at + 1;
    }
    false
}

/// `(^|[\s(:])403\b` / `404\b` (Dart `_forbidden`/`_notFound`): the
/// number at the start or after whitespace, `(` or `:`, ending on a
/// word boundary.
fn contains_prefixed_number(lower: &str, num: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(rel) = lower[from..].find(num) {
        let at = from + rel;
        let end = at + num.len();
        let before_ok = at == 0 || bytes[at - 1].is_ascii_whitespace() || bytes[at - 1] == b'(' || bytes[at - 1] == b':';
        let after_ok = end >= bytes.len() || !is_word_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        from = at + 1;
    }
    false
}

/// `log ?in\b` / `sign ?in\b` (Dart `_cookiesHint`): the word with an
/// optional single space, ending on a word boundary.
fn contains_login_word(lower: &str, stem: &str) -> bool {
    for pat in [stem.to_owned(), format!("{stem} ")].iter() {
        let needle = format!("{pat}in");
        let bytes = lower.as_bytes();
        let mut from = 0;
        while let Some(rel) = lower[from..].find(&needle) {
            let at = from + rel;
            let end = at + needle.len();
            if end >= bytes.len() || !is_word_byte(bytes[end]) {
                return true;
            }
            from = at + 1;
        }
    }
    false
}

/// Dart `_cookiesHint` (link_probe.dart:90): `\b412\b|precondition|
/// log ?in\b|logged|cookies|sign ?in\b`, case-insensitive.
fn cookies_hint(lower: &str) -> bool {
    contains_word_number(lower, "412")
        || lower.contains("precondition")
        || contains_login_word(lower, "log")
        || lower.contains("logged")
        || lower.contains("cookies")
        || contains_login_word(lower, "sign")
}

/// Dart `_unreachable` (link_probe.dart:93-96): the socket/DNS/timeout
/// spellings, case-insensitive.
fn unreachable_hint(lower: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "socketexception",
        "handshakeexception",
        "timeoutexception",
        "timed out",
        "failed host lookup",
        "connection refused",
        "connection reset",
        "connection closed",
        "network is unreachable",
        "no route to host",
        "name or service not known",
        "getaddrinfo",
        "unable to download webpage",
    ];
    NEEDLES.iter().any(|n| lower.contains(n))
}

/// yt-dlp's [error] (plain words or raw) may be about signing in:
/// worth saying which cookies were used (D11). Port of Dart
/// `mayNeedSignIn` (link_probe.dart:100).
pub fn may_need_sign_in(error: &str) -> bool {
    let t = play_error_text(error);
    t == NEEDS_COOKIES_TEXT || t == NO_FORMATS_TEXT
}

/// [plain] ([`play_error_text`]) with the cookies [note] (D11), for
/// the two texts about signing in; anything else as is. Port of Dart
/// `withCookieNote` (link_probe.dart:107).
pub fn with_cookie_note(plain: &str, note: Option<&str>) -> String {
    let Some(note) = note.filter(|n| !n.is_empty()) else {
        return plain.to_owned();
    };
    if plain == NEEDS_COOKIES_TEXT {
        format!("This site needs cookies ({note}) — Settings → Library & accounts → Web links → Cookies")
    } else if plain == NO_FORMATS_TEXT {
        format!("No video found: it may need signing in ({note})")
    } else {
        plain.to_owned()
    }
}

/// Why a link or media cannot be played, in plain words, from the raw
/// error of yt-dlp, ffmpeg/mpv or the link probe; anything it does
/// not know comes back as is (one line, at most 100 characters).
/// Port of Dart `playErrorText` (link_probe.dart:117-129); the regex
/// hints are hand scans with the same matches.
pub fn play_error_text(raw: &str) -> String {
    let s = raw.trim();
    let lower = s.to_ascii_lowercase();
    // First: its message quotes the URL, which may say anything.
    if lower.contains("unsupported url") {
        return UNSUPPORTED_URL_TEXT.to_owned();
    }
    if cookies_hint(&lower) {
        return NEEDS_COOKIES_TEXT.to_owned();
    }
    if lower.contains("no video formats found") {
        return NO_FORMATS_TEXT.to_owned();
    }
    if contains_prefixed_number(&lower, "403") || lower.contains("forbidden") {
        return NOT_ALLOWED_TEXT.to_owned();
    }
    if contains_prefixed_number(&lower, "404") || contains_word_number(&lower, "410") || lower.contains("not found") {
        return NOT_FOUND_TEXT.to_owned();
    }
    if unreachable_hint(&lower) {
        return UNREACHABLE_TEXT.to_owned();
    }
    let line: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return "Couldn't open it".to_owned();
    }
    if line.chars().count() > 100 {
        let cut: String = line.chars().take(99).collect();
        format!("{cut}…")
    } else {
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_errors_in_plain_words() {
        // Dart yt_dlp_test.dart:118-136.
        assert_eq!(
            play_error_text("[BiliBili] BV1x: Unable to download webpage: HTTP Error 412: Precondition Failed"),
            NEEDS_COOKIES_TEXT
        );
        assert_eq!(play_error_text("Sign in to confirm your age"), NEEDS_COOKIES_TEXT);
        assert_eq!(
            play_error_text(
                "ERROR: [BiliBili] 1Zzpp6WEda: No video formats found!; please report this issue on https://github.com/yt-dlp/yt-dlp/issues"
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
            UNSUPPORTED_URL_TEXT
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
    }

    #[test]
    fn play_error_text_ordering_and_edges() {
        // Unsupported beats a 403 quoted in the URL (checked first).
        assert_eq!(play_error_text("Unsupported URL: https://x/403"), UNSUPPORTED_URL_TEXT);
        // 412 as part of a longer number is not the hint.
        assert_ne!(play_error_text("error 4120 here"), NEEDS_COOKIES_TEXT);
        assert_eq!(play_error_text("HTTP 410 Gone"), NOT_FOUND_TEXT);
        assert_eq!(play_error_text(""), "Couldn't open it");
        assert_eq!(play_error_text("  \n "), "Couldn't open it");
        // One line, at most 100 characters (99 + ellipsis).
        let long = "word ".repeat(40);
        let t = play_error_text(&long);
        assert_eq!(t.chars().count(), 100);
        assert!(t.ends_with('…'));
        // Sign-in detection and the note embedding (Dart :100-112).
        assert!(may_need_sign_in("HTTP Error 412: Precondition Failed"));
        assert!(!may_need_sign_in("HTTP Error 404: Not Found"));
        assert_eq!(
            with_cookie_note(NEEDS_COOKIES_TEXT, Some("no cookies were used")),
            "This site needs cookies (no cookies were used) — Settings → Library & accounts → Web links → Cookies"
        );
        assert_eq!(
            with_cookie_note(NO_FORMATS_TEXT, Some("used the cookies file")),
            "No video found: it may need signing in (used the cookies file)"
        );
        assert_eq!(with_cookie_note(NOT_FOUND_TEXT, Some("no cookies were used")), NOT_FOUND_TEXT);
        assert_eq!(with_cookie_note(NEEDS_COOKIES_TEXT, None), NEEDS_COOKIES_TEXT);
        assert_eq!(with_cookie_note(NEEDS_COOKIES_TEXT, Some("")), NEEDS_COOKIES_TEXT);
    }

    #[test]
    fn link_classifier_media_types_and_names() {
        // Dart yt_dlp_test.dart:169-180.
        let file = |status, ty, url| looks_like_media_file(status, ty, url);
        assert!(file(206, "video/mp4", "https://a/watch"));
        assert!(file(200, "audio/mpeg", "https://a/x"));
        assert!(file(206, "application/octet-stream", "https://a/dir/ep%201.MKV?sig=1"));
        assert!(!file(206, "application/octet-stream", "https://a/download"));
        assert!(!file(200, "text/html", "https://x.com/u/status/1/video/1"));
        assert!(!file(200, "text/html", "https://a/fake.mp4"));
        assert!(!file(200, "application/vnd.apple.mpegurl", "https://a/index.m3u8"));
        assert!(!file(403, "video/mp4", "https://a/x.mp4"));
    }

    #[test]
    fn classify_only_the_decoded_filename() {
        for url in [
            "https://host/?next=/clip.mp4",
            "https://host?next=/clip.mp4",
            "https://host#/clip.mkv",
            "https://host/watch?next=https://cdn/file.mp4",
            "https://host/file%252Emp4",
        ] {
            assert!(is_page_url(url), "{url}");
        }
        for url in [
            "https://host/ep%2Em%70%34",
            "https://host/ep%2emkv/?token=1",
            "https://host/ep.wav?next=https://cdn/path",
        ] {
            assert!(!is_page_url(url), "{url}");
            assert!(looks_like_media_file(206, "application/octet-stream", url));
        }
    }

    #[test]
    fn page_url_rule_is_http_non_media_name() {
        // Dart media_plan.dart:220-221 (page := web && !hasMediaExtension).
        assert!(is_page_url("https://www.youtube.com/watch?v=abc"));
        assert!(is_page_url("https://x.com/u/status/1/video/1"));
        assert!(is_page_url("http://cdn.example/watch"));
        assert!(!is_page_url("https://cdn.example/ep06.mkv?sig=1"));
        assert!(!is_page_url("https://cdn.example/dir/ep%201.MP4"));
        assert!(!is_page_url("file:///home/me/ep.mkv"));
        assert!(!is_page_url("/home/me/ep.mkv"));
        assert!(!is_page_url("edl://!no_clip;%3%a;b"));
        assert!(!is_page_url("rtmp://x/y"));
        // A dot-file name has no extension (Dart dot > 0).
        assert!(!has_media_extension("https://a/.mkv"));
        assert!(has_media_extension("https://a/x.m2ts"));
    }

    #[test]
    fn page_title_og_first_else_title_entities_decoded() {
        // Dart yt_dlp_test.dart:186-191.
        assert_eq!(
            html_title("<title>Plain</title><meta content=\"Tom &amp; Jerry &#39;24\" property=\"og:title\">").as_deref(),
            Some("Tom & Jerry '24")
        );
        assert_eq!(
            html_title("<head><TITLE>\n  A  &quot;page&quot;\n</TITLE></head>").as_deref(),
            Some("A \"page\"")
        );
        assert_eq!(html_title("<p>nothing</p>"), None);
        // Ampersand decodes last: &amp;amp; stays an entity once decoded.
        assert_eq!(html_title("<title>&amp;amp;</title>").as_deref(), Some("&amp;"));
        assert_eq!(html_title("<title>a&nbsp; b</title>").as_deref(), Some("a b"));
    }
}
