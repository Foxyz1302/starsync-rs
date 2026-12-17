// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/jellyfin/links.rs
//! Server URL normalisation and Jellyfin link recognition.
//!
//! Port of `packages/core/lib/src/jellyfin/links.dart`. Helpers mirror the
//! Dart API:
//!
//! - [`normalize_server_url`] (`normalizeServerUrl`)
//! - [`JellyfinLink`]
//! - [`normalize_item_id`] (`normalizeItemId`)
//! - [`jellyfin_web_url`] (`jellyfinWebUrl`)
//! - [`parse_jellyfin_link`] (`parseJellyfinLink`)
//!
//! URL parsing follows the Dart `Uri` behavior where it is observable:
//! schemes and hosts are lower-cased, default ports are omitted, path
//! segments are percent-decoded and re-encoded with Dart's
//! `Uri.encodeComponent` rules when a base URL is rebuilt, and IPv6 hosts
//! are rendered without brackets exactly as Dart's `Uri.host` does.

use std::collections::HashMap;
use std::fmt;

use url::{Host, Url};

/// Normalises what a user typed as a server address into a base URL without
/// a trailing slash, e.g. `jelly.example.com/web/#/home` ->
/// `https://jelly.example.com`. A base path (reverse proxy sub-path such as
/// `https://example.com/jellyfin`) is kept. No scheme means https, except
/// for localhost and IP addresses, which get http. Returns `None` when the
/// input is not a usable http(s) URL.
pub fn normalize_server_url(input: &str) -> Option<String> {
    let mut text = input.trim().to_string();
    if text.is_empty() {
        return None;
    }
    if !text.contains("://") {
        let host = text
            .split(|c| matches!(c, '/' | ':' | '#' | '?'))
            .next()
            .unwrap_or("");
        let local = host == "localhost" || looks_like_ipv4(host) || text.starts_with('[');
        text = format!("{}://{}", if local { "http" } else { "https" }, text);
    }
    if let Some(scheme_end) = text.find("://") {
        let authority = text[scheme_end + 3..]
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("");
        if authority.is_empty() {
            return None;
        }
    }
    if let Some(link) = parse_jellyfin_link(&text) {
        return Some(link.base_url);
    }
    let uri = Url::parse(&text).ok()?;
    if (uri.scheme() != "http" && uri.scheme() != "https") || dart_host(&uri).is_empty() {
        return None;
    }
    let segments = decoded_path_segments(&uri)?;
    let base_path = base_path(&segments);
    Some(base(&uri, base_path))
}

/// A Jellyfin item recognised in a pasted link. [`server_id`](Self::server_id)
/// is only known when the link carried it (web UI links do); otherwise
/// resolve it with `JellyfinClient.publicInfo()` on [`base_url`](Self::base_url).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JellyfinLink {
    /// Server base URL (scheme, host, explicit non-default port, base path).
    pub base_url: String,
    /// Normalised Jellyfin item id (32 lowercase hex digits).
    pub item_id: String,
    /// Normalised or raw `serverId` when present in a web UI link.
    pub server_id: Option<String>,
}

impl JellyfinLink {
    /// Builds a link description. Equivalent to Dart's
    /// `JellyfinLink(baseUrl: ..., itemId: ..., serverId: ...)`.
    pub fn new(
        base_url: impl Into<String>,
        item_id: impl Into<String>,
        server_id: Option<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            item_id: item_id.into(),
            server_id,
        }
    }
}

impl fmt::Display for JellyfinLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "JellyfinLink({}, {}, serverId: {})",
            self.base_url,
            self.item_id,
            self.server_id.as_deref().unwrap_or("null")
        )
    }
}

/// Jellyfin ids are GUIDs; the API prints them as 32 lowercase hex digits.
/// Returns that form, or `None` when `id` is not a GUID.
pub fn normalize_item_id(id: &str) -> Option<String> {
    let bytes = id.as_bytes();
    let valid = match bytes.len() {
        32 => bytes.iter().all(|b| b.is_ascii_hexdigit()),
        36 => {
            bytes[8] == b'-'
                && bytes[13] == b'-'
                && bytes[18] == b'-'
                && bytes[23] == b'-'
                && bytes
                    .iter()
                    .enumerate()
                    .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
        }
        _ => false,
    };
    if !valid {
        return None;
    }
    let mut out = String::with_capacity(32);
    for &b in bytes {
        if b != b'-' {
            out.push((b as char).to_ascii_lowercase());
        }
    }
    Some(out)
}

/// `item_id`'s page in the web UI of the server at `base_url` (the form
/// [`parse_jellyfin_link`] reads back). No credentials: whoever opens it
/// signs in on that server.
pub fn jellyfin_web_url(base_url: &str, item_id: &str, server_id: Option<&str>) -> String {
    let base = base_url.trim_end_matches('/');
    let server = match server_id {
        Some(sid) if !sid.is_empty() => format!("&serverId={}", encode_query_component(sid)),
        _ => String::new(),
    };
    format!(
        "{}/web/#/details?id={}{}",
        base,
        encode_query_component(item_id),
        server
    )
}

/// Recognises a Jellyfin item link and reduces it to `(baseUrl, itemId)`:
///
/// - web UI: `/web/#/details?id=X&serverId=S`, `/web/index.html#!/details?id=X`,
///   any `#/...?id=X` route;
/// - API: `/Items/X/...`, `/Users/U/Items/X`, `/Videos/X/stream...`,
///   `/Audio/X/...`, `/UserItems/X/...`.
///
/// Returns `None` for anything else (including non-Jellyfin URLs, where it
/// cannot be sure).
pub fn parse_jellyfin_link(input: &str) -> Option<JellyfinLink> {
    let text = input.trim();
    if !text.starts_with("http://") && !text.starts_with("https://") {
        return None;
    }
    let uri = Url::parse(text).ok()?;
    if dart_host(&uri).is_empty() {
        return None;
    }
    let segments = decoded_path_segments(&uri)?;

    // Web UI: the route lives in the fragment, e.g. "/details?id=...".
    if let Some(web_at) = segments.iter().position(|s| s.eq_ignore_ascii_case("web")) {
        let fragment = uri.fragment().unwrap_or("");
        if !fragment.is_empty() {
            let frag = fragment.strip_prefix('!').unwrap_or(fragment);
            if let Some(q) = frag.find('?') {
                let params = match parse_query_params(&frag[q + 1..]) {
                    Some(params) => params,
                    // Dart throws on malformed percent-encoding here; keep
                    // the API fallible and behave as "not a Jellyfin link".
                    None => return None,
                };
                if let Some(id) = params.get("id").and_then(|value| normalize_item_id(value)) {
                    let server_id = params
                        .get("serverId")
                        .map(|sid| normalize_item_id(sid).unwrap_or_else(|| sid.clone()));
                    return Some(JellyfinLink {
                        base_url: base(&uri, &segments[..web_at]),
                        item_id: id,
                        server_id,
                    });
                }
            }
        }
    }

    // API paths: <base>/(Users/<u>/)?(Items|Videos|Audio|UserItems)/<id>/...
    if segments.len() >= 2 {
        for i in 0..segments.len() - 1 {
            let s = segments[i].to_ascii_lowercase();
            if !matches!(s.as_str(), "items" | "videos" | "audio" | "useritems") {
                continue;
            }
            let Some(id) = normalize_item_id(&segments[i + 1]) else {
                continue;
            };
            let base_end = if i >= 2 && segments[i - 2].eq_ignore_ascii_case("users") {
                i - 2
            } else {
                i
            };
            return Some(JellyfinLink {
                base_url: base(&uri, &segments[..base_end]),
                item_id: id,
                server_id: None,
            });
        }
    }
    None
}

/// Whether `host` looks like the Dart regexp `^\d{1,3}(\.\d{1,3}){3}$`.
fn looks_like_ipv4(host: &str) -> bool {
    let mut count = 0;
    for part in host.split('.') {
        count += 1;
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    count == 4
}

/// Path segments of the server base: everything before a `web` segment
/// (the web UI lives at `<base>/web/`), otherwise the whole path.
fn base_path(segments: &[String]) -> &[String] {
    match segments.iter().position(|s| s.eq_ignore_ascii_case("web")) {
        Some(web_at) => &segments[..web_at],
        None => segments,
    }
}

/// Dart's `Uri.host`: lower-cased domain, no brackets around IPv6 literals.
fn dart_host(uri: &Url) -> String {
    match uri.host() {
        Some(Host::Domain(domain)) => domain.to_string(),
        Some(Host::Ipv4(addr)) => addr.to_string(),
        Some(Host::Ipv6(addr)) => addr.to_string(),
        None => String::new(),
    }
}

/// Mirrors Dart `_base`: scheme, host, explicit non-default port and
/// [`encode_component`]-encoded base path, dropping query, fragment and
/// userinfo.
fn base(uri: &Url, path_segments: &[String]) -> String {
    let port = match uri.port() {
        Some(port) => format!(":{port}"),
        None => String::new(),
    };
    let path = if path_segments.is_empty() {
        String::new()
    } else {
        let encoded: Vec<String> = path_segments.iter().map(|s| encode_component(s)).collect();
        format!("/{}", encoded.join("/"))
    };
    format!("{}://{}{}{}", uri.scheme(), dart_host(uri), port, path)
}

/// Decoded non-empty path segments of `uri`, matching Dart's
/// `uri.pathSegments.where((s) => s.isNotEmpty)`.
///
/// `url::Url::path_segments` returns percent-encoded segments, so each one
/// is decoded the way Dart decodes path components. Invalid percent escapes
/// are kept literally (Dart's `Uri.parse` canonicalises them the same way),
/// while invalid UTF-8 rejects the URL (Dart throws `FormatException`).
fn decoded_path_segments(uri: &Url) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    for raw in uri.path_segments()? {
        let decoded = decode_path_segment(raw)?;
        if !decoded.is_empty() {
            segments.push(decoded);
        }
    }
    Some(segments)
}

fn decode_path_segment(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// Dart `Uri.splitQueryString` for a fragment's query portion.
///
/// Splits on `&`, later duplicate keys win, a pair without `=` has an empty
/// value, empty parts are ignored, and `+` decodes to a space. Malformed
/// percent escapes or UTF-8 make parsing fail instead of panicking.
fn parse_query_params(query: &str) -> Option<HashMap<String, String>> {
    let mut params = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        let key = decode_query_component(raw_key)?;
        let value = decode_query_component(raw_value)?;
        params.insert(key, value);
    }
    Some(params)
}

fn decode_query_component(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = hex_val(bytes[i + 1])?;
                let lo = hex_val(bytes[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Dart `Uri.encodeComponent`: all bytes except ASCII alphanumerics and
/// `-_.!~*'()` are percent-encoded with upper-case hex digits.
fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(byte as char);
        } else {
            push_percent(&mut out, byte);
        }
    }
    out
}

/// Dart `Uri.encodeQueryComponent`: spaces become `+`; only ASCII
/// alphanumerics and `-_.~` stay literal.
fn encode_query_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else if byte == b' ' {
            out.push('+');
        } else {
            push_percent(&mut out, byte);
        }
    }
    out
}

fn push_percent(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push('%');
    out.push(HEX[(byte >> 4) as usize] as char);
    out.push(HEX[(byte & 0x0F) as usize] as char);
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "b18826be994070a79f9b52bc0f66f052";
    const SID: &str = "122fce17c5b9413088af4be266bad6f4";

    #[test]
    fn normalize_server_url_cases() {
        let cases = [
            ("jelly.example.com", "https://jelly.example.com"),
            (
                "  https://jelly.example.com/  ",
                "https://jelly.example.com",
            ),
            (
                "https://jelly.example.com/web/#/home.html",
                "https://jelly.example.com",
            ),
            (
                "https://jelly.example.com/web/index.html",
                "https://jelly.example.com",
            ),
            ("http://192.168.1.5:8096", "http://192.168.1.5:8096"),
            ("192.168.1.5:8096/web/", "http://192.168.1.5:8096"),
            ("localhost:8096", "http://localhost:8096"),
            (
                "https://example.com/jellyfin/web/#/home",
                "https://example.com/jellyfin",
            ),
            (
                "https://example.com/jellyfin/",
                "https://example.com/jellyfin",
            ),
            ("HTTPS://Jelly.Example.com", "https://jelly.example.com"),
            (
                "https://jelly.example.com/Items/b18826be994070a79f9b52bc0f66f052/Download?api_key=x",
                "https://jelly.example.com",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(
                normalize_server_url(input).as_deref(),
                Some(want),
                "{input}"
            );
        }
    }

    #[test]
    fn normalize_server_url_rejects_junk() {
        assert_eq!(normalize_server_url(""), None);
        assert_eq!(normalize_server_url("   "), None);
        assert_eq!(normalize_server_url("ftp://x.com"), None);
        assert_eq!(normalize_server_url("http://"), None);
        assert_eq!(normalize_server_url("https:///foo"), None);
        assert_eq!(normalize_server_url("/local/file.mkv"), None);
    }

    #[test]
    fn normalize_server_url_edge_cases() {
        // Explicit default ports are dropped (Dart `Uri.hasPort` is false).
        assert_eq!(
            normalize_server_url("HTTP://EXAMPLE.COM:80"),
            Some("http://example.com".to_string())
        );
        assert_eq!(
            normalize_server_url("https://example.com:443/jellyfin/"),
            Some("https://example.com/jellyfin".to_string())
        );

        // Non-default ports survive; query, fragment and userinfo do not.
        assert_eq!(
            normalize_server_url("example.com:8096/path?x=1#f"),
            Some("https://example.com:8096/path".to_string())
        );
        assert_eq!(
            normalize_server_url("http://user:pass@example.com/jellyfin/"),
            Some("http://example.com/jellyfin".to_string())
        );

        // The `localhost` shortcut is case-sensitive; the URI host is lowered.
        assert_eq!(
            normalize_server_url("LOCALHOST:8096"),
            Some("https://localhost:8096".to_string())
        );
        assert_eq!(
            normalize_server_url("localhost"),
            Some("http://localhost".to_string())
        );
        assert_eq!(
            normalize_server_url("127.0.0.1"),
            Some("http://127.0.0.1".to_string())
        );

        // Path segments are decoded and re-encoded with Dart's rules.
        assert_eq!(
            normalize_server_url("https://example.com/a%20b/web/"),
            Some("https://example.com/a%20b".to_string())
        );
        assert_eq!(
            normalize_server_url("https://example.com/a+b/web/"),
            Some("https://example.com/a%2Bb".to_string())
        );
        assert_eq!(
            normalize_server_url("https://example.com//a//web//b"),
            Some("https://example.com/a".to_string())
        );
        // Dot segments are normalised by the URL parser.
        assert_eq!(
            normalize_server_url("https://example.com/a/../jellyfin/"),
            Some("https://example.com/jellyfin".to_string())
        );

        // A recognised API link wins over the ordinary `_basePath` cut.
        assert_eq!(
            normalize_server_url(
                "https://example.com/Items/notanid/Items/b18826be994070a79f9b52bc0f66f052"
            ),
            Some("https://example.com/Items/notanid".to_string())
        );

        // Dart renders IPv6 hosts without brackets; preserve that behavior.
        assert_eq!(
            normalize_server_url("http://[::1]:8096"),
            Some("http://::1:8096".to_string())
        );
        assert_eq!(
            normalize_server_url("[::1]:8096"),
            Some("http://::1:8096".to_string())
        );
    }

    #[test]
    fn web_details_link_with_server_id() {
        let link = parse_jellyfin_link(&format!(
            "https://jelly.example.com/web/#/details?id={ID}&serverId={SID}"
        ));
        assert_eq!(
            link,
            Some(JellyfinLink {
                base_url: "https://jelly.example.com".to_string(),
                item_id: ID.to_string(),
                server_id: Some(SID.to_string()),
            })
        );
    }

    #[test]
    fn old_web_link_index_html_bang() {
        let link = parse_jellyfin_link(&format!(
            "https://jelly.example.com/web/index.html#!/details?id={ID}"
        ))
        .expect("old web link");
        assert_eq!(
            (
                link.base_url.as_str(),
                link.item_id.as_str(),
                link.server_id
            ),
            ("https://jelly.example.com", ID, None)
        );
    }

    #[test]
    fn sub_path_and_port_are_kept() {
        let link = parse_jellyfin_link(&format!("http://10.0.0.2:8096/jf/web/#/details?id={ID}"))
            .expect("link");
        assert_eq!(link.base_url, "http://10.0.0.2:8096/jf");
    }

    #[test]
    fn api_links() {
        let urls = [
            format!("https://jelly.example.com/Items/{ID}/Download?api_key=k"),
            format!("https://jelly.example.com/Videos/{ID}/stream?static=true&mediaSourceId={ID}"),
            format!("https://jelly.example.com/Videos/{ID}/stream.mkv"),
            format!("https://jelly.example.com/Items/{ID}/Images/Primary?tag=x"),
            format!("https://jelly.example.com/Users/f00703a1d1ac44fe8a8a0ddf2ca05757/Items/{ID}"),
            format!("https://jelly.example.com/Items/{ID}"),
            format!("https://jelly.example.com/Audio/{ID}/universal"),
            format!("https://jelly.example.com/UserItems/{ID}/Download"),
        ];
        for url in urls {
            assert_eq!(
                parse_jellyfin_link(&url),
                Some(JellyfinLink {
                    base_url: "https://jelly.example.com".to_string(),
                    item_id: ID.to_string(),
                    server_id: None,
                }),
                "{url}"
            );
        }
    }

    #[test]
    fn dashed_and_upper_case_guids_are_normalised() {
        let link =
            parse_jellyfin_link("https://j.example.com/Items/B18826BE-9940-70A7-9F9B-52BC0F66F052")
                .expect("link");
        assert_eq!(link.item_id, ID);
    }

    #[test]
    fn not_jellyfin() {
        assert_eq!(
            parse_jellyfin_link("https://www.youtube.com/watch?v=abc"),
            None
        );
        assert_eq!(
            parse_jellyfin_link("https://jelly.example.com/web/#/home.html"),
            None
        );
        assert_eq!(
            parse_jellyfin_link("https://jelly.example.com/Items/notanid"),
            None
        );
        assert_eq!(parse_jellyfin_link("/local/file.mkv"), None);
        assert_eq!(
            parse_jellyfin_link("ftp://example.com/Items/b18826be994070a79f9b52bc0f66f052"),
            None
        );
        // The scheme prefix check is case-sensitive, as in Dart.
        assert_eq!(
            parse_jellyfin_link(&format!("HTTPS://jelly.example.com/Items/{ID}")),
            None
        );
    }

    #[test]
    fn parse_jellyfin_link_edges() {
        // Case-insensitive path keywords and `Users/<u>/Items` stripping.
        assert_eq!(
            parse_jellyfin_link(&format!("https://example.com/x/USERS/u1/ITEMS/{ID}")),
            Some(JellyfinLink {
                base_url: "https://example.com/x".to_string(),
                item_id: ID.to_string(),
                server_id: None,
            })
        );
        assert_eq!(
            parse_jellyfin_link(&format!("https://example.com/USERS/u1/ITEMS/{ID}"))
                .expect("link")
                .base_url,
            "https://example.com"
        );

        // The loop skips non-GUID candidates and keeps scanning.
        let link = parse_jellyfin_link(&format!("https://example.com/Items/notanid/Items/{ID}"))
            .expect("link");
        assert_eq!(link.item_id, ID);
        assert_eq!(link.base_url, "https://example.com/Items/notanid");

        // A web fragment that yields no id falls through to the API scan.
        assert_eq!(
            parse_jellyfin_link(&format!("https://example.com/Items/{ID}/web/#/home")),
            Some(JellyfinLink {
                base_url: "https://example.com".to_string(),
                item_id: ID.to_string(),
                server_id: None,
            })
        );
        assert_eq!(
            parse_jellyfin_link("https://example.com/web/#/details?id=notanid"),
            None
        );

        // serverId: GUIDs normalise; other ids stay as written; empty stays
        // empty (Dart `params['serverId']` is present but empty).
        let link = parse_jellyfin_link(&format!(
            "https://example.com/web/#/details?serverId=ABC-DEF&id={ID}"
        ))
        .expect("link");
        assert_eq!(link.server_id.as_deref(), Some("ABC-DEF"));

        let link = parse_jellyfin_link(&format!(
            "https://example.com/web/#/details?id={ID}&serverId=B18826BE-9940-70A7-9F9B-52BC0F66F052"
        ))
        .expect("link");
        assert_eq!(link.server_id.as_deref(), Some(ID));

        let link = parse_jellyfin_link(&format!(
            "https://example.com/web/#/details?id={ID}&serverId="
        ))
        .expect("link");
        assert_eq!(link.server_id.as_deref(), Some(""));

        // Query decoding: `%2B` -> `+`, `+` -> space; later duplicate wins.
        let link = parse_jellyfin_link(&format!(
            "https://example.com/web/#/details?id={ID}&serverId=a%2Bb"
        ))
        .expect("link");
        assert_eq!(link.server_id.as_deref(), Some("a+b"));
        let link = parse_jellyfin_link(&format!(
            "https://example.com/web/#/details?id={ID}&serverId=a+b"
        ))
        .expect("link");
        assert_eq!(link.server_id.as_deref(), Some("a b"));
        let link = parse_jellyfin_link(&format!(
            "https://example.com/web/#/details?id=notanid&id={ID}"
        ))
        .expect("link");
        assert_eq!(link.item_id, ID);

        // Leading whitespace is trimmed; trailing query/hash on the URL do
        // not matter.
        assert!(parse_jellyfin_link(&format!("  https://example.com/Items/{ID}  ")).is_some());
        assert!(
            parse_jellyfin_link(&format!("https://example.com/Items/{ID}?api_key=x#frag"))
                .is_some()
        );

        // Malformed percent-encoding in the fragment query is rejected
        // rather than panicking.
        assert_eq!(
            parse_jellyfin_link(&format!("https://example.com/web/#/details?id={ID}%ZZ")),
            None
        );
        assert_eq!(
            parse_jellyfin_link(&format!("https://example.com/web/#/details?id={ID}&x=%2")),
            None
        );

        // Percent-encoded path segments are decoded for matching and
        // re-encoded in the base URL.
        let link =
            parse_jellyfin_link(&format!("https://example.com/a%20b/Items/{ID}")).expect("link");
        assert_eq!(link.base_url, "https://example.com/a%20b");
    }

    #[test]
    fn jellyfin_web_url_cases() {
        assert_eq!(
            jellyfin_web_url("https://x.com///", "id x", Some("a b+c")),
            "https://x.com/web/#/details?id=id+x&serverId=a+b%2Bc"
        );
        assert_eq!(
            jellyfin_web_url("https://x.com", ID, None),
            format!("https://x.com/web/#/details?id={ID}")
        );
        assert_eq!(
            jellyfin_web_url("https://x.com", ID, Some("")),
            format!("https://x.com/web/#/details?id={ID}")
        );
        assert_eq!(
            jellyfin_web_url("https://x.com/", ID, Some(SID)),
            format!("https://x.com/web/#/details?id={ID}&serverId={SID}")
        );
        // Encoding matches Dart's `Uri.encodeQueryComponent` /
        // `Uri.encodeComponent`.
        assert_eq!(
            encode_query_component("a b+c/d?e&f=g#h~!*'()é"),
            "a+b%2Bc%2Fd%3Fe%26f%3Dg%23h~%21%2A%27%28%29%C3%A9"
        );
        assert_eq!(
            encode_component("a b+c/d?e&f=g#h~!*'()é"),
            "a%20b%2Bc%2Fd%3Fe%26f%3Dg%23h~!*'()%C3%A9"
        );
    }

    #[test]
    fn web_url_round_trips_through_parser() {
        let url = jellyfin_web_url("https://example.com/jf", ID, Some(SID));
        let link = parse_jellyfin_link(&url).expect("round-trip");
        assert_eq!(
            link,
            JellyfinLink {
                base_url: "https://example.com/jf".to_string(),
                item_id: ID.to_string(),
                server_id: Some(SID.to_string()),
            }
        );
        assert_eq!(
            url,
            format!("https://example.com/jf/web/#/details?id={ID}&serverId={SID}")
        );
    }

    #[test]
    fn normalize_item_id_cases() {
        assert_eq!(normalize_item_id(ID), Some(ID.to_string()));
        assert_eq!(
            normalize_item_id("B18826BE-9940-70A7-9F9B-52BC0F66F052"),
            Some(ID.to_string())
        );
        assert_eq!(
            normalize_item_id("b18826be-9940-70a7-9f9b-52bc0f66f052"),
            Some(ID.to_string())
        );
        assert_eq!(
            normalize_item_id("B18826BE994070A79F9B52BC0F66F052"),
            Some(ID.to_string())
        );
        // Invalid shapes and characters.
        assert_eq!(normalize_item_id("b18826be994070a79f9b52bc0f66f05"), None);
        assert_eq!(normalize_item_id("b18826be994070a79f9b52bc0f66f05g"), None);
        assert_eq!(normalize_item_id(" b18826be994070a79f9b52bc0f66f052"), None);
        assert_eq!(
            normalize_item_id("b18826be-9940-70a7-9f9b-52bc0f66f05"),
            None
        );
        assert_eq!(
            normalize_item_id("b18826be_9940_70a7_9f9b_52bc0f66f052"),
            None
        );
        assert_eq!(normalize_item_id(""), None);
    }

    #[test]
    fn display_matches_dart_to_string() {
        let link = JellyfinLink {
            base_url: "https://x".to_string(),
            item_id: ID.to_string(),
            server_id: None,
        };
        assert_eq!(
            link.to_string(),
            format!("JellyfinLink(https://x, {ID}, serverId: null)")
        );
        let link = JellyfinLink::new("https://x", ID, Some("sid".to_string()));
        assert_eq!(
            link.to_string(),
            format!("JellyfinLink(https://x, {ID}, serverId: sid)")
        );
    }

    #[test]
    fn internals_match_dart_helpers() {
        assert!(looks_like_ipv4("192.168.1.5"));
        assert!(looks_like_ipv4("999.1.1.1"));
        assert!(!looks_like_ipv4("example.com"));
        assert!(!looks_like_ipv4("1.2.3"));
        assert!(!looks_like_ipv4("1.2.3.4.5"));
        assert!(!looks_like_ipv4("1.2.3.1234"));

        assert_eq!(
            base_path(&["jellyfin".to_string(), "WEB".to_string(), "x".to_string()]),
            ["jellyfin".to_string()].as_slice()
        );
        assert_eq!(
            base_path(&["a".to_string(), "b".to_string()]),
            ["a".to_string(), "b".to_string()].as_slice()
        );

        let mut params = parse_query_params("a=1&&b&a=2&c=x=y").expect("query");
        assert_eq!(params.remove("a").as_deref(), Some("2"));
        assert_eq!(params.remove("b").as_deref(), Some(""));
        assert_eq!(params.remove("c").as_deref(), Some("x=y"));
        assert_eq!(parse_query_params("").expect("empty").len(), 0);
        assert_eq!(parse_query_params("a=%ZZ"), None);
        assert_eq!(parse_query_params("a=%FF"), None);
        assert_eq!(parse_query_params("a=%2"), None);
    }
}
