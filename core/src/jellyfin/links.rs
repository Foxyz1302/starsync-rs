//! Server URL normalisation and Jellyfin link recognition (port of
//! Dart `packages/core/lib/src/jellyfin/links.dart`).
//!
//! Dart leans on `Uri.parse`/`uri.pathSegments`/`uri.host`; there is
//! no URL crate in core, so the small authority/path/fragment shapes
//! these functions need are parsed by hand. Observable differences
//! from Dart's parser, all in corners the Dart tests do not cover:
//! userinfo is dropped (Dart's `_base` drops it too), an explicit
//! default port stays explicit (Dart `hasPort`), host case folds to
//! lower (Dart lowercases `uri.host`; scheme too), and a bare IPv6
//! host is bracketed in `_base` output where Dart interpolates
//! `uri.host` raw (the same documented divergence as core
//! `relay::authority`).

use crate::relay::encode_component;

/// Dart `Uri.encodeQueryComponent`: alphanumerics and `-_.~` pass
/// through, a space is `+`, every other UTF-8 byte is `%XX` with
/// upper-case hex. (Distinct from `encode_component`, whose safe set
/// is larger and which writes `%20`.)
pub fn encode_query_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Percent-decodes `%XX` sequences (invalid ones pass through) and,
/// for query strings, `+` as a space (Dart `pathSegments` decode `%`
/// only; `splitQueryString` decodes `+` too).
fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() + 0 && i + 2 <= bytes.len().saturating_sub(1) => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(value) => {
                        out.push(value);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The authority/path/fragment pieces these functions read.
struct SplitUrl {
    scheme: String,
    host: String,
    /// Explicit port as written (validated numeric), if any.
    port: Option<u16>,
    /// Percent-decoded path segments, empties kept out (Dart
    /// `pathSegments` drops the empty pieces around slashes).
    segments: Vec<String>,
    fragment: String,
}

/// Splits an absolute http(s) URL the way Dart's `Uri.parse` exposes
/// the parts used here. `None` for a missing scheme/host or a
/// non-numeric/out-of-range port (Dart throws `FormatException`).
fn split_url(text: &str) -> Option<SplitUrl> {
    let (scheme_raw, rest) = text.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if authority.is_empty() {
        return None;
    }
    let (host_raw, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (inside, after) = v6.split_once(']')?;
            inside.parse::<std::net::Ipv6Addr>().ok()?;
            let port = match after.strip_prefix(':') {
                Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
                    Some(digits.parse::<u16>().ok()?)
                }
                Some(_) => return None, // "[]:" with no digits
                None if after.is_empty() => None,
                None => return None,
            };
            (format!("[{inside}]"), port)
        }
        None => match authority.rsplit_once(':') {
            Some((host, digits)) if !host.contains(':') && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
                (host.to_owned(), Some(digits.parse::<u16>().ok()?))
            }
            Some(_) => return None,
            None => (authority.to_owned(), None),
        },
    };
    if host_raw.is_empty() || host_raw.contains(char::is_whitespace) {
        return None;
    }
    let host = host_raw.to_ascii_lowercase();
    // Dart Uri.hasPort excludes the default port, even when typed explicitly.
    let default_port = if scheme == "http" { 80 } else { 443 };
    let port = port.filter(|&p| p != default_port);
    let (path, fragment) = match tail.split_once('#') {
        Some((before, frag)) => (before, frag.to_owned()),
        None => (tail, String::new()),
    };
    let path = path.split('?').next().unwrap_or(path);
    let segments: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode(s, false))
        .collect();
    Some(SplitUrl {
        scheme,
        host,
        port,
        segments,
        fragment,
    })
}

/// `<scheme>://<host>[:port][/seg/seg]` (links.dart:135-141): every
/// base segment component-encoded.
fn base_of(url: &SplitUrl, path_segments: &[String]) -> String {
    let port = url.port.map(|p| format!(":{p}")).unwrap_or_default();
    let path = if path_segments.is_empty() {
        String::new()
    } else {
        format!(
            "/{}",
            path_segments
                .iter()
                .map(|s| encode_component(s))
                .collect::<Vec<_>>()
                .join("/")
        )
    };
    format!("{}://{}{}{}", url.scheme, url.host, port, path)
}

/// The server base of a Jellyfin link or address: everything before a
/// `web` segment, else the whole path (links.dart:129-133).
fn base_path(segments: &[String]) -> Vec<String> {
    match segments.iter().position(|s| s.eq_ignore_ascii_case("web")) {
        Some(at) => segments[..at].to_vec(),
        None => segments.to_vec(),
    }
}

/// Normalises what a user typed as a server address into a base URL
/// without a trailing slash (links.dart:10-32): `jelly.example.com/web/#/home`
/// -> `https://jelly.example.com`. A base path (a reverse-proxy
/// sub-path) is kept. No scheme means https, except for localhost and
/// IP addresses, which get http. Returns `None` when the input is not
/// a usable http(s) URL.
pub fn normalize_server_url(input: &str) -> Option<String> {
    let mut text = input.trim();
    if text.is_empty() {
        return None;
    }
    let owned;
    if !text.contains("://") {
        let host = text.split(['/', ':', '#', '?']).next().unwrap_or("");
        let local = host.eq_ignore_ascii_case("localhost")
            || is_ipv4_shape(host)
            || text.starts_with('[');
        owned = format!("{}://{}", if local { "http" } else { "https" }, text);
        text = &owned;
    }
    if let Some(link) = parse_jellyfin_link(text) {
        return Some(link.base_url);
    }
    let uri = split_url(text)?;
    Some(base_of(&uri, &base_path(&uri.segments)))
}

fn is_ipv4_shape(host: &str) -> bool {
    // Dart: ^\d{1,3}(\.\d{1,3}){3}$ (shape only, no range check).
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// A Jellyfin item recognised in a pasted link. `server_id` is only
/// known when the link carried it (web UI links do); otherwise it is
/// resolved with a probe of `/System/Info/Public` on `base_url`
/// (links.dart:37-55).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JellyfinLink {
    pub base_url: String,
    pub item_id: String,
    pub server_id: Option<String>,
}

fn is_hex32_or_dashed(id: &str) -> bool {
    // ^([0-9a-fA-F]{32}|[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})$
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    if id.len() == 32 && hex(id) {
        return true;
    }
    if id.len() == 36 {
        let parts: Vec<&str> = id.split('-').collect();
        return parts.len() == 5
            && parts[0].len() == 8
            && parts[1].len() == 4
            && parts[2].len() == 4
            && parts[3].len() == 4
            && parts[4].len() == 12
            && parts.iter().all(|p| hex(p));
    }
    false
}

/// Jellyfin ids are GUIDs; the API prints them as 32 lowercase hex
/// digits. Returns that form, or `None` when [id] is not a GUID
/// (links.dart:62-65).
pub fn normalize_item_id(id: &str) -> Option<String> {
    if !is_hex32_or_dashed(id) {
        return None;
    }
    Some(id.replace('-', "").to_ascii_lowercase())
}

/// [item_id]'s page in the web UI of the server at [base_url] (the
/// form [`parse_jellyfin_link`] reads back). No credentials: whoever
/// opens it signs in on that server (links.dart:70-74).
pub fn jellyfin_web_url(base_url: &str, item_id: &str, server_id: Option<&str>) -> String {
    let base = base_url.trim_end_matches('/');
    let server = match server_id.filter(|s| !s.is_empty()) {
        Some(sid) => format!("&serverId={}", encode_query_component(sid)),
        None => String::new(),
    };
    format!(
        "{base}/web/#/details?id={}{server}",
        encode_query_component(item_id)
    )
}

/// Splits a query string the way Dart `Uri.splitQueryString` does:
/// `&`-separated `k=v` (a bare key reads empty), both sides
/// percent-decoded with `+` as a space; later duplicates win.
fn split_query(query: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k, true), percent_decode(v, true)),
            None => (percent_decode(pair, true), String::new()),
        };
        out.push((k, v));
    }
    out
}

/// Recognises a Jellyfin item link and reduces it to (baseUrl,
/// itemId) (links.dart:83-125): web UI routes (`/web/#/details?id=X&serverId=S`,
/// any `#/...?id=X` under a `web` segment) and API paths
/// (`<base>/(Users/<u>/)?(Items|Videos|Audio|UserItems)/<id>/...`).
/// `None` for anything else, including non-Jellyfin URLs. Scheme
/// matching is case insensitive, as for server addresses.
pub fn parse_jellyfin_link(input: &str) -> Option<JellyfinLink> {
    let text = input.trim();
    let uri = split_url(text)?;

    // Web UI: the route lives in the fragment, e.g. "/details?id=...".
    if let Some(web_at) = uri
        .segments
        .iter()
        .position(|s| s.eq_ignore_ascii_case("web"))
        && !uri.fragment.is_empty()
    {
        let frag = uri.fragment.strip_prefix('!').unwrap_or(&uri.fragment);
        if let Some(q) = frag.find('?') {
            let params = split_query(&frag[q + 1..]);
            let param = |key: &str| {
                params
                    .iter()
                    .rev()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.clone())
            };
            if let Some(id) = param("id").and_then(|raw| normalize_item_id(&raw)) {
                let server_id = param("serverId").map(|sid| normalize_item_id(&sid).unwrap_or(sid));
                return Some(JellyfinLink {
                    base_url: base_of(&uri, &uri.segments[..web_at]),
                    item_id: id,
                    server_id,
                });
            }
        }
    }

    // API paths: <base>/(Users/<u>/)?(Items|Videos|Audio|UserItems)/<id>/...
    let segs = &uri.segments;
    for i in 0..segs.len().saturating_sub(1) {
        let s = segs[i].to_ascii_lowercase();
        if !matches!(s.as_str(), "items" | "videos" | "audio" | "useritems") {
            continue;
        }
        let Some(id) = normalize_item_id(&segs[i + 1]) else {
            continue;
        };
        let mut base_end = i;
        if i >= 2 && segs[i - 2].eq_ignore_ascii_case("users") {
            base_end = i - 2;
        }
        return Some(JellyfinLink {
            base_url: base_of(&uri, &segs[..base_end]),
            item_id: id,
            server_id: None,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "a43e1cfa5013da4ea9323c2ebdc22c3c";
    const SID: &str = "a3c3646f1fc722c7a34e0e47e5450b05";

    #[test]
    fn dart_normalize_server_url_table() {
        // jellyfin_links_test.dart:9-21.
        let cases: Vec<(&str, &str)> = vec![
            ("jelly.example.com", "https://jelly.example.com"),
            ("  https://jelly.example.com/  ", "https://jelly.example.com"),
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
            ("https://example.com/jellyfin/", "https://example.com/jellyfin"),
            ("HTTPS://Jelly.Example.com", "https://jelly.example.com"),
            (
                "https://jelly.example.com/Items/a43e1cfa5013da4ea9323c2ebdc22c3c/Download?api_key=x",
                "https://jelly.example.com",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(normalize_server_url(input).as_deref(), Some(want), "input {input:?}");
        }
        // Rejects junk (jellyfin_links_test.dart:26-29).
        assert_eq!(normalize_server_url(""), None);
        assert_eq!(normalize_server_url("ftp://x.com"), None);
    }

    #[test]
    fn invalid_authorities_and_mixed_case_item_links() {
        for bad in ["host:", "https://host:/path", "http://[]", "[bad]:80", "http://[::1]:", "a:b:80"] {
            assert_eq!(normalize_server_url(bad), None, "{bad}");
        }
        assert_eq!(normalize_server_url("LOCALHOST:8096").as_deref(), Some("http://localhost:8096"));
        let link = format!("HTTPS://EXAMPLE.ORG/base/Items/{ID}/Download");
        assert_eq!(normalize_server_url(&link).as_deref(), Some("https://example.org/base"));
        assert_eq!(parse_jellyfin_link(&link).unwrap().item_id, ID);
    }

    #[test]
    fn jellyfin_bases_omit_only_the_scheme_default_port() {
        for (address, base) in [
            ("HTTP://EXAMPLE.COM:80", "http://example.com"),
            ("https://example.com:443/jf/", "https://example.com/jf"),
            ("https://example.com:80", "https://example.com:80"),
            ("http://example.com:443", "http://example.com:443"),
            ("http://[::1]:8096", "http://[::1]:8096"),
        ] {
            assert_eq!(normalize_server_url(address).as_deref(), Some(base));
        }
        for path in [format!("web/#/details?id={ID}"), format!("Items/{ID}/Download")] {
            let link = parse_jellyfin_link(&format!("https://example.com:443/jf/{path}")).unwrap();
            assert_eq!(link.base_url, "https://example.com/jf");
        }
    }

    #[test]
    fn dart_parse_jellyfin_link_cases() {
        // jellyfin_links_test.dart:33-71.
        assert_eq!(
            parse_jellyfin_link(&format!(
                "https://jelly.example.com/web/#/details?id={ID}&serverId={SID}"
            )),
            Some(JellyfinLink {
                base_url: "https://jelly.example.com".to_owned(),
                item_id: ID.to_owned(),
                server_id: Some(SID.to_owned()),
            })
        );
        let old = parse_jellyfin_link(&format!(
            "https://jelly.example.com/web/index.html#!/details?id={ID}"
        ))
        .expect("old web link");
        assert_eq!(
            (old.base_url.as_str(), old.item_id.as_str(), old.server_id.as_deref()),
            ("https://jelly.example.com", ID, None)
        );
        assert_eq!(
            parse_jellyfin_link(&format!("http://10.0.0.2:8096/jf/web/#/details?id={ID}"))
                .unwrap()
                .base_url,
            "http://10.0.0.2:8096/jf"
        );
        for url in [
            format!("https://jelly.example.com/Items/{ID}/Download?api_key=k"),
            format!("https://jelly.example.com/Videos/{ID}/stream?static=true&mediaSourceId={ID}"),
            format!("https://jelly.example.com/Videos/{ID}/stream.mkv"),
            format!("https://jelly.example.com/Items/{ID}/Images/Primary?tag=x"),
            format!("https://jelly.example.com/Users/95b50af4ac466551c3887fd2f9f3e785/Items/{ID}"),
            format!("https://jelly.example.com/Items/{ID}"),
        ] {
            assert_eq!(
                parse_jellyfin_link(&url),
                Some(JellyfinLink {
                    base_url: "https://jelly.example.com".to_owned(),
                    item_id: ID.to_owned(),
                    server_id: None,
                }),
                "url {url}"
            );
        }
        // Dashed and upper-case GUIDs are normalised.
        assert_eq!(
            parse_jellyfin_link(
                "https://j.example.com/Items/A43E1CFA-5013-DA4E-A932-3C2EBDC22C3C"
            )
            .unwrap()
            .item_id,
            ID
        );
        // Not Jellyfin.
        assert_eq!(parse_jellyfin_link("https://www.youtube.com/watch?v=abc"), None);
        assert_eq!(parse_jellyfin_link("https://jelly.example.com/web/#/home.html"), None);
        assert_eq!(parse_jellyfin_link("https://jelly.example.com/Items/notanid"), None);
        assert_eq!(parse_jellyfin_link("/local/file.mkv"), None);
    }

    #[test]
    fn web_url_round_trips_through_parse() {
        let url = jellyfin_web_url("https://jelly.example.com/jf/", ID, Some(SID));
        assert_eq!(
            url,
            format!("https://jelly.example.com/jf/web/#/details?id={ID}&serverId={SID}")
        );
        let link = parse_jellyfin_link(&url).expect("our own web URL parses");
        assert_eq!(link.base_url, "https://jelly.example.com/jf");
        assert_eq!(link.item_id, ID);
        assert_eq!(link.server_id.as_deref(), Some(SID));
        // No server id: the parameter is omitted entirely.
        assert_eq!(
            jellyfin_web_url("https://h", ID, None),
            format!("https://h/web/#/details?id={ID}")
        );
    }

    #[test]
    fn normalize_item_id_forms() {
        assert_eq!(normalize_item_id(ID).as_deref(), Some(ID));
        assert_eq!(
            normalize_item_id("A43E1CFA-5013-DA4E-A932-3C2EBDC22C3C").as_deref(),
            Some(ID)
        );
        assert_eq!(normalize_item_id("notanid"), None);
        assert_eq!(normalize_item_id(""), None);
        assert_eq!(normalize_item_id(&"a".repeat(33)), None);
    }
}
