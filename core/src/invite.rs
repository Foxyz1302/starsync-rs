//! Invite links (`InviteLink` in the Dart desktop app's
//! `session/invite.dart`, PROTOCOL.md "Invite link").
//!
//! A `starsync://host:port/?name=…&pw=…` link: where to join, the
//! server's name for the prompt, and the password when the server has
//! one. The password never shows in [`InviteLink::to_string_redacted`]
//! (nor in `Debug`/`Display`); [`InviteLink::to_uri`] carries it.

use std::fmt;

/// The URL scheme of an invite link.
pub const INVITE_SCHEME: &str = "starsync";
/// The port a link without one means.
pub const DEFAULT_INVITE_PORT: u16 = 8080;

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct InviteLink {
    pub host: String,
    pub port: u16,
    pub name: Option<String>,
    pub password: Option<String>,
}

impl InviteLink {
    /// What goes in a Join card's address and port (`host:port`, IPv6 in
    /// brackets).
    pub fn address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// One per server (for "already asked about this one"): the host
    /// lower-cased plus port, as in Dart (no brackets for IPv6).
    pub fn key(&self) -> String {
        format!("{}:{}", self.host.to_lowercase(), self.port)
    }

    fn uri_with(&self, with_password: bool) -> String {
        let mut query: Vec<String> = Vec::new();
        if let Some(name) = &self.name {
            if !name.is_empty() {
                query.push(format!("name={}", encode_query_component(name)));
            }
        }
        if with_password {
            if let Some(password) = &self.password {
                if !password.is_empty() {
                    query.push(format!("pw={}", encode_query_component(password)));
                }
            }
        }
        if query.is_empty() {
            format!("{INVITE_SCHEME}://{}", self.address())
        } else {
            format!("{INVITE_SCHEME}://{}/?{}", self.address(), query.join("&"))
        }
    }

    /// The link itself (with the password, when it has one): what
    /// "Invite" copies, nothing around it.
    pub fn to_uri(&self) -> String {
        self.uri_with(true)
    }

    /// The link without the password: safe to show and to log.
    pub fn to_string_redacted(&self) -> String {
        self.uri_with(false)
    }

    /// `None` unless [text] is a `starsync://` link with a host and a
    /// usable port (none means [`DEFAULT_INVITE_PORT`]).
    ///
    /// Follows PROTOCOL.md: scheme `starsync`, IPv6 hosts in brackets,
    /// no port means 8080, the path is `/` or empty, an explicit port
    /// must be within 1..=65535, unknown query keys are ignored, and
    /// the `name` is shown without control characters (at most 64
    /// characters). Host parsing mirrors Dart's `Uri.parse` where the
    /// docs are silent: the host is lower-cased (and percent-decoded),
    /// userinfo before an `@` is discarded, and an empty port after
    /// `:` means no port. A fragment is ignored.
    pub fn parse(text: &str) -> Option<InviteLink> {
        // Single-instance handoffs frame each invite as one line. Check the
        // original string before trimming or discarding a fragment.
        if text.contains(['\r', '\n']) {
            return None;
        }
        let trimmed = text.trim();
        let rest = strip_scheme(trimmed)?;
        // A fragment is not part of the link.
        let before_fragment = rest.split('#').next().unwrap_or(rest);
        let (before_query, query) = match before_fragment.find('?') {
            Some(index) => (
                &before_fragment[..index],
                Some(&before_fragment[index + 1..]),
            ),
            None => (before_fragment, None),
        };
        let (authority, path) = match before_query.find('/') {
            Some(index) => (&before_query[..index], &before_query[index..]),
            None => (before_query, ""),
        };
        if !(path.is_empty() || path == "/") {
            return None;
        }
        // Dart `Uri.parse` keeps userinfo separate from the host.
        let host_port = match authority.rfind('@') {
            Some(index) => &authority[index + 1..],
            None => authority,
        };
        let (host_raw, port_raw) = if let Some(after_bracket) = host_port.strip_prefix('[') {
            let close = after_bracket.find(']')?;
            let host = &after_bracket[..close];
            let remainder = &after_bracket[close + 1..];
            let port = if remainder.is_empty() {
                None
            } else if let Some(port) = remainder.strip_prefix(':') {
                Some(port)
            } else {
                return None;
            };
            (host, port)
        } else {
            match host_port.find(':') {
                Some(index) => (&host_port[..index], Some(&host_port[index + 1..])),
                None => (host_port, None),
            }
        };
        let port = parse_port(port_raw)?;
        let host = percent_decode(host_raw, false).to_ascii_lowercase();
        if host.is_empty() || !host.bytes().all(is_host_byte) {
            return None;
        }
        let mut name_raw: Option<String> = None;
        let mut password_raw: Option<String> = None;
        if let Some(query) = query {
            for pair in query.split('&') {
                if pair.is_empty() {
                    continue;
                }
                let (key, value) = match pair.find('=') {
                    Some(index) => (&pair[..index], &pair[index + 1..]),
                    None => (pair, ""),
                };
                let key = percent_decode(key, true);
                let value = percent_decode(value, true);
                match key.as_str() {
                    "name" => name_raw = Some(value),
                    "pw" => password_raw = Some(value),
                    _ => {}
                }
            }
        }
        Some(InviteLink {
            host,
            port,
            name: name_raw.as_deref().and_then(clean_name),
            password: password_raw.filter(|password| !password.is_empty()),
        })
    }
}

/// An open link (`starsync://open?url=…`): a browser extension (or any
/// local sender) hands a web page URL to the running app, which shows
/// the handoff confirm card for it — never playing or queueing it
/// unauthenticated. The sender is local but unauthenticated input, so
/// validation here is the gate: http(s) only, the Bilibili host
/// allowlist (the same hosts `is_bili` treats specially app-side),
/// no whitespace or control characters, and a length cap. `url` is
/// percent-decoded once and kept verbatim (part/timestamp params pass
/// through to yt-dlp untouched).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenLink {
    pub url: String,
}

/// Cap on a decoded open-link URL (the wire line cap is 64 KiB; a
/// page URL never needs anywhere near this).
pub const OPEN_LINK_MAX_URL_BYTES: usize = 8 * 1024;

impl OpenLink {
    /// `None` unless [text] is a `starsync://open?url=…` link (host
    /// `open` with an empty/`/` path, or any host with path `/open`)
    /// carrying exactly one `url` query parameter whose decoded
    /// value is an allowlisted http(s) URL. Unknown query keys are
    /// ignored, like invites. A fragment is ignored.
    pub fn parse(text: &str) -> Option<OpenLink> {
        if text.contains(['\r', '\n']) {
            return None;
        }
        let trimmed = text.trim();
        let rest = strip_scheme(trimmed)?;
        let before_fragment = rest.split('#').next().unwrap_or(rest);
        let query_at = before_fragment.find('?')?;
        let (before_query, query) = (&before_fragment[..query_at], &before_fragment[query_at + 1..]);
        let (authority, path) = match before_query.find('/') {
            Some(index) => (&before_query[..index], &before_query[index..]),
            None => (before_query, ""),
        };
        let action_ok = (authority.eq_ignore_ascii_case("open") && (path.is_empty() || path == "/"))
            || path == "/open";
        if !action_ok {
            return None;
        }
        let mut found: Option<String> = None;
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = match pair.find('=') {
                Some(index) => (&pair[..index], &pair[index + 1..]),
                None => (pair, ""),
            };
            if percent_decode(key, true) == "url" {
                if found.is_some() {
                    return None;
                }
                found = Some(percent_decode(value, true));
            }
        }
        let url = found?;
        if url.is_empty() || url.len() > OPEN_LINK_MAX_URL_BYTES {
            return None;
        }
        if url.chars().any(|c| c.is_whitespace() || (c as u32) < 0x20 || (c as u32) == 0x7f) {
            return None;
        }
        let parsed = url::Url::parse(&url).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let host = parsed.host_str()?;
        if host.is_empty() || !is_open_link_host(host) {
            return None;
        }
        Some(OpenLink { url })
    }
}

/// Whether [text] is shaped like an open link (host `open` or path
/// `/open`, valid or not). Such lines must never fall through to
/// invite parsing, which would read `starsync://open?url=…` as an
/// invite for host `open`.
pub fn looks_like_open_link(text: &str) -> bool {
    if text.contains(['\r', '\n']) {
        return false;
    }
    let Some(rest) = strip_scheme(text.trim()) else {
        return false;
    };
    let before_fragment = rest.split('#').next().unwrap_or(rest);
    let before_query = before_fragment.split('?').next().unwrap_or(before_fragment);
    let (authority, path) = match before_query.find('/') {
        Some(index) => (&before_query[..index], &before_query[index..]),
        None => (before_query, ""),
    };
    authority.eq_ignore_ascii_case("open") || path == "/open" || path.starts_with("/open/")
}

/// The MVP allowlist for open links: Bilibili's own hosts, mirroring
/// the app-side `is_bili` host rule.
fn is_open_link_host(host: &str) -> bool {
    matches!(host, "bilibili.com" | "b23.tv") || host.ends_with(".bilibili.com")
}

impl fmt::Display for InviteLink {
    /// The redacted link: the password never shows.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_redacted())
    }
}

impl fmt::Debug for InviteLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = f.debug_struct("InviteLink");
        builder
            .field("host", &self.host)
            .field("port", &self.port)
            .field("name", &self.name)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

fn is_host_byte(byte: u8) -> bool {
    matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b':' | b'-')
}

fn strip_scheme(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    const SCHEME: &[u8] = b"starsync://";
    if bytes.len() < SCHEME.len() || !bytes[..SCHEME.len()].eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    text.get(SCHEME.len()..)
}

fn parse_port(port_raw: Option<&str>) -> Option<u16> {
    let raw = match port_raw {
        None => return Some(DEFAULT_INVITE_PORT),
        Some(raw) => raw.trim(),
    };
    if raw.is_empty() {
        return Some(DEFAULT_INVITE_PORT);
    }
    let digits = raw.strip_prefix('+').unwrap_or(raw);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value: u32 = digits.parse().ok()?;
    if value == 0 || value > 65535 {
        return None;
    }
    Some(value as u16)
}

/// Percent-decodes bytes; `+` becomes a space only in query components
/// (Dart `Uri.queryParameters` semantics). Invalid `%` sequences stay
/// literal, as Dart leaves them. The result is UTF-8 with replacement.
fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut output: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = |byte: u8| -> Option<u8> {
                    match byte {
                        b'0'..=b'9' => Some(byte - b'0'),
                        b'a'..=b'f' => Some(byte - b'a' + 10),
                        b'A'..=b'F' => Some(byte - b'A' + 10),
                        _ => None,
                    }
                };
                match (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        output.push((high << 4) | low);
                        index += 3;
                    }
                    _ => {
                        output.push(b'%');
                        index += 1;
                    }
                }
            }
            b'+' if plus_as_space => {
                output.push(b' ');
                index += 1;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// Dart `Uri.encodeQueryComponent`: alphanumerics and `-_.~` pass
/// through, a space becomes `+`, every other UTF-8 byte becomes `%XX`
/// with upper-case hex.
fn encode_query_component(input: &str) -> String {
    let mut output = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            b' ' => output.push('+'),
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

/// Only the start of a long text is searched (a clipboard can hold a
/// book) — Dart `inviteIn`'s `_searchLimit` (4096 UTF-16 code units;
/// chars here).
pub const INVITE_SEARCH_LIMIT: usize = 4096;

/// The invite in [text] (Dart `inviteIn`, invite.dart:140-150): a
/// `starsync://` link anywhere in the first [`INVITE_SEARCH_LIMIT`]
/// characters (up to whitespace or `"<>'` `` ` ``), else the address
/// of a plain 1.3.x invite ("Join me on Starsync: 192.168.1.20:8080",
/// what 1.3.x copied). A bare address alone is not an invite. When
/// the first link-shaped token does not parse, the result is `None`
/// (Dart does not keep searching).
pub fn invite_in(text: &str) -> Option<InviteLink> {
    let t: String = text.chars().take(INVITE_SEARCH_LIMIT).collect();
    if let Some(at) = find_scheme(&t) {
        let token: String = t[at..]
            .chars()
            .take_while(|c| !(c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`')))
            .collect();
        // An open link would otherwise read as an invite for host
        // `open` (the clipboard-offer and drop paths land here).
        if looks_like_open_link(&token) {
            return None;
        }
        return InviteLink::parse(&token);
    }
    let marker = "Join me on Starsync:";
    let at = t.find(marker)? + marker.len();
    let rest = t[at..].trim_start();
    let token_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let (host, port_raw) = address_in(&rest[..token_end])?;
    let port: u16 = port_raw.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some(InviteLink {
        host,
        port,
        name: None,
        password: None,
    })
}

/// Case-insensitive byte index of the first `starsync://`.
fn find_scheme(text: &str) -> Option<usize> {
    let needle = b"starsync://";
    let bytes = text.as_bytes();
    if bytes.len() < needle.len() {
        return None;
    }
    (0..=bytes.len() - needle.len())
        .find(|at| bytes[*at..at + needle.len()].eq_ignore_ascii_case(needle))
}

/// The `host:port` in a pasted invite (or a bare address) — Dart
/// `addressIn` (invite.dart:154-159): the first
/// `(\[[0-9a-fA-F:]+\]|[A-Za-z0-9.-]+):(\d{1,5})\b`, host without
/// brackets. Hand-scanned (leftmost-longest, like the regex).
pub fn address_in(text: &str) -> Option<(String, String)> {
    let bytes = text.as_bytes();
    let mut start = 0;
    'outer: while start < bytes.len() {
        let mut i = start;
        let host: String = if bytes[i] == b'[' {
            let begin = i + 1;
            let mut j = begin;
            while j < bytes.len() && (bytes[j].is_ascii_hexdigit() || bytes[j] == b':') {
                j += 1;
            }
            if j == begin || j >= bytes.len() || bytes[j] != b']' {
                start += 1;
                continue 'outer;
            }
            let host = text[begin..j].to_owned();
            i = j + 1;
            host
        } else {
            let begin = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'.' | b'-'))
            {
                i += 1;
            }
            if i == begin {
                start += 1;
                continue 'outer;
            }
            text[begin..i].to_owned()
        };
        if i >= bytes.len() || bytes[i] != b':' {
            start += 1;
            continue 'outer;
        }
        i += 1;
        let port_begin = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() && i - port_begin < 5 {
            i += 1;
        }
        let digits = i - port_begin;
        if digits == 0 {
            start += 1;
            continue 'outer;
        }
        // `\b` after the digits: a following word byte (letter,
        // digit, underscore) means this port run is longer than
        // five digits or glued to a word — no match here.
        if i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
        {
            start += 1;
            continue 'outer;
        }
        return Some((host, text[port_begin..i].to_owned()));
    }
    None
}

/// A fingerprint of [link] (password included) for "already asked":
/// the link itself is never stored. Dart `inviteFingerprint`
/// (join_offers.dart:58-59): the first 24 hex chars of the SHA-256
/// of `starsync-invite:<uri>`.
pub fn invite_fingerprint(link: &InviteLink) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(format!("starsync-invite:{}", link.to_uri()).as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..24].to_owned()
}

/// A link's name as shown in the prompt: no control characters, trimmed,
/// at most 64 characters; nothing left means no name.
fn clean_name(raw: &str) -> Option<String> {
    let without_controls: String = raw
        .chars()
        .filter(|c| !((*c as u32) < 0x20 || (*c as u32) == 0x7f))
        .collect();
    let trimmed = without_controls.trim();
    let truncated: String = trimmed.chars().take(64).collect();
    if truncated.is_empty() {
        None
    } else {
        Some(truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(host: &str, port: u16) -> InviteLink {
        InviteLink {
            host: host.to_string(),
            port,
            name: None,
            password: None,
        }
    }

    #[test]
    fn round_trip_address_name_and_password() {
        let link = InviteLink {
            host: "203.0.113.7".to_string(),
            port: 9000,
            name: Some("Bob's server & co".to_string()),
            password: Some("p@ss w&rd=1".to_string()),
        };
        assert!(
            link.to_uri()
                .starts_with("starsync://203.0.113.7:9000/?name=")
        );
        assert_eq!(InviteLink::parse(&link.to_uri()), Some(link.clone()));
        assert!(!link.to_string_redacted().contains("p@ss"));
        assert!(!format!("{link:?}").contains("p@ss"));
        assert!(!format!("{link}").contains("p@ss"));
        assert!(link.to_string_redacted().contains("name=Bob"));
    }

    #[test]
    fn bare_links_ipv6_and_the_default_port() {
        assert_eq!(
            InviteLink::parse("starsync://192.168.1.20:8080"),
            Some(link("192.168.1.20", 8080))
        );
        assert_eq!(
            link("192.168.1.20", 8080).to_uri(),
            "starsync://192.168.1.20:8080"
        );
        assert_eq!(
            InviteLink::parse("STARSYNC://vps.example.com"),
            Some(link("vps.example.com", 8080))
        );
        let v6 = link("fe80::1", 8080);
        assert_eq!(v6.to_uri(), "starsync://[fe80::1]:8080");
        assert_eq!(InviteLink::parse(&v6.to_uri()), Some(v6.clone()));
        assert_eq!(InviteLink::parse(&v6.to_uri()).unwrap().port, 8080);
        assert_eq!(InviteLink::parse("starsync://host:99999"), None);
        assert_eq!(InviteLink::parse("starsync://host:0"), None);
        assert_eq!(InviteLink::parse("starsync://"), None);
        assert_eq!(InviteLink::parse("https://192.168.1.20:8080"), None);
        assert_eq!(InviteLink::parse("starsync://a b:1"), None);
        assert_eq!(InviteLink::parse("starsync://:8080"), None);
    }

    #[test]
    fn the_invite_is_just_its_link_with_the_password_when_set() {
        let invite = InviteLink {
            host: "192.168.1.20".to_string(),
            port: 8080,
            name: Some("Bob's server".to_string()),
            password: Some("hunter2".to_string()),
        };
        assert_eq!(
            invite.to_uri(),
            "starsync://192.168.1.20:8080/?name=Bob%27s+server&pw=hunter2"
        );
        assert_eq!(
            invite.to_string_redacted(),
            "starsync://192.168.1.20:8080/?name=Bob%27s+server"
        );
        assert_eq!(
            InviteLink::parse(&invite.to_string_redacted())
                .unwrap()
                .password,
            None
        );
        assert_eq!(
            link("192.168.1.20", 8080).to_uri(),
            "starsync://192.168.1.20:8080"
        );
    }

    #[test]
    fn protocol_examples() {
        let parsed =
            InviteLink::parse("starsync://203.0.113.7:8080/?name=Bob%27s+server&pw=hunter2")
                .unwrap();
        assert_eq!(parsed.host, "203.0.113.7");
        assert_eq!(parsed.name.as_deref(), Some("Bob's server"));
        assert_eq!(parsed.password.as_deref(), Some("hunter2"));
        assert_eq!(
            InviteLink::parse("starsync://192.168.1.20:8080"),
            Some(link("192.168.1.20", 8080))
        );
        assert_eq!(
            InviteLink::parse("starsync://[fe80::1]:8080"),
            Some(link("fe80::1", 8080))
        );
    }

    #[test]
    fn unknown_query_keys_are_ignored_and_the_path_is_checked() {
        let parsed =
            InviteLink::parse("starsync://host.example:9000/?name=Ann&extra=1&pw=x").unwrap();
        assert_eq!(parsed.name.as_deref(), Some("Ann"));
        assert_eq!(parsed.password.as_deref(), Some("x"));
        assert!(!parsed.to_uri().contains("extra"));
        assert_eq!(
            InviteLink::parse("starsync://host.example:9000/some/path"),
            None
        );
        assert!(InviteLink::parse("starsync://host.example:9000/").is_some());
        assert!(InviteLink::parse("starsync://host.example:9000").is_some());
    }

    #[test]
    fn invite_is_one_line_even_with_a_fragment() {
        assert!(InviteLink::parse("starsync://h/?name=A\nB").is_none());
        assert!(InviteLink::parse("starsync://h/#note\r").is_none());
        assert!(InviteLink::parse("starsync://h/?name=A%0AB").is_some());
    }

    #[test]
    fn host_is_lower_cased_and_name_is_cleaned() {
        let parsed =
            InviteLink::parse("STARSYNC://VPS.EXAMPLE.COM:8080/?name=%01Bob%7fSmith%20").unwrap();
        assert_eq!(parsed.host, "vps.example.com");
        assert_eq!(parsed.name.as_deref(), Some("BobSmith"));
        let long = format!("starsync://h:1/?name={}", "x".repeat(100));
        let parsed = InviteLink::parse(&long).unwrap();
        assert_eq!(parsed.name.unwrap().chars().count(), 64);
        assert_eq!(
            InviteLink::parse("starsync://h:1/?pw=").unwrap().password,
            None
        );
    }

    #[test]
    fn invite_in_finds_links_embedded_in_text() {
        let text = "hey, join us: starsync://example.org:9000/?name=Bob%27s&pw=x (tonight!)";
        let found = invite_in(text).expect("link found");
        assert_eq!(found.host, "example.org");
        assert_eq!(found.name.as_deref(), Some("Bob's"));
        assert_eq!(found.password.as_deref(), Some("x"));
        // Scheme case does not matter; trailing copy stops at quotes.
        let quoted = invite_in("\"STARSYNC://H.EXAMPLE:1\"");
        assert_eq!(quoted.map(|l| l.host), Some("h.example".to_owned()));
    }

    #[test]
    fn invite_in_ignores_open_links() {
        // An open link must never read as an invite for host `open`
        // (clipboard-offer and drop paths land here).
        assert_eq!(
            invite_in("starsync://open?url=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1"),
            None
        );
        assert_eq!(
            invite_in("watch starsync://open?url=https%3A%2F%2Fb23.tv%2Fx later"),
            None
        );
    }

    #[test]
    fn invite_in_plain_13x_and_bare_address_rules() {
        let plain = invite_in("Join me on Starsync: 192.168.1.20:8080");
        assert_eq!(plain, Some(link("192.168.1.20", 8080)));
        let v6 = invite_in("Join me on Starsync: [fe80::1]:9000").expect("v6 plain invite");
        assert_eq!(v6.host, "fe80::1");
        assert_eq!(v6.port, 9000);
        // A bare address is not an invite; a bad plain port neither.
        assert_eq!(invite_in("192.168.1.20:8080"), None);
        assert_eq!(invite_in("Join me on Starsync: h.example:0"), None);
        assert_eq!(invite_in("Join me on Starsync: h.example:99999"), None);
        assert_eq!(invite_in("nothing to see here"), None);
        assert_eq!(invite_in(""), None);
    }

    #[test]
    fn invite_in_search_limit_and_first_token_wins() {
        // Link starting past the 4096-char window is not seen.
        let far = format!("{}starsync://h.example:1", "x".repeat(4100));
        assert_eq!(invite_in(&far), None);
        // Link inside the window after padding is found.
        let near = format!("{} starsync://h.example:1", "x".repeat(4000));
        assert_eq!(invite_in(&near).map(|l| l.port), Some(1));
        // Dart parity: an unparseable first link token ends the
        // search instead of falling through to a later good link.
        assert_eq!(invite_in("starsync:// then starsync://h.example:1"), None);
    }

    #[test]
    fn address_in_scans_like_the_regex() {
        assert_eq!(
            address_in("at 192.168.1.20:8080 fast"),
            Some(("192.168.1.20".to_owned(), "8080".to_owned()))
        );
        assert_eq!(
            address_in("[fe80::1]:9000"),
            Some(("fe80::1".to_owned(), "9000".to_owned()))
        );
        assert_eq!(address_in("no colon 8080"), None);
        assert_eq!(address_in("h:123456"), None, "six digits is not a port");
        assert_eq!(address_in("h:8080x"), None, "word boundary required");
        // Leftmost match past a non-match.
        assert_eq!(
            address_in("bad:xx then good.example:9000"),
            Some(("good.example".to_owned(), "9000".to_owned()))
        );
    }

    #[test]
    fn fingerprint_matches_dart_sha256_prefix() {
        // Dart inviteFingerprint: sha256("starsync-invite:<uri>")[..24]
        let with_pw = InviteLink {
            host: "203.0.113.7".to_string(),
            port: 9000,
            name: Some("Bob's server".to_string()),
            password: Some("hunter2".to_string()),
        };
        assert_eq!(invite_fingerprint(&with_pw), "ce9299f0ac2ecd2e738828d9");
        assert_eq!(
            invite_fingerprint(&link("example.org", 9000)),
            "36dc2c80e2d688d87acc1ef3"
        );
        // The password changes the fingerprint (it is included).
        let no_pw = InviteLink { password: None, ..with_pw.clone() };
        assert_ne!(invite_fingerprint(&with_pw), invite_fingerprint(&no_pw));
    }

    fn open(uri: &str) -> Option<String> {
        OpenLink::parse(uri).map(|link| link.url)
    }

    #[test]
    fn open_link_accepts_allowlisted_pages() {
        // BV video, percent-encoded once.
        assert_eq!(
            open("starsync://open?url=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1xx411c7mD"),
            Some("https://www.bilibili.com/video/BV1xx411c7mD".to_owned())
        );
        // Bangumi episode.
        assert_eq!(
            open("starsync://open?url=https%3A%2F%2Fwww.bilibili.com%2Fbangumi%2Fplay%2Fep21495"),
            Some("https://www.bilibili.com/bangumi/play/ep21495".to_owned())
        );
        // b23.tv short link.
        assert_eq!(
            open("starsync://open?url=https%3A%2F%2Fb23.tv%2Fabc123"),
            Some("https://b23.tv/abc123".to_owned())
        );
        // Mobile host and multi-part query pass through verbatim.
        assert_eq!(
            open("starsync://open?url=https%3A%2F%2Fm.bilibili.com%2Fvideo%2FBV1xx411c7mD%3Fp%3D2"),
            Some("https://m.bilibili.com/video/BV1xx411c7mD?p=2".to_owned())
        );
        // Raw (unencoded) inner URL and the `/open` path spelling.
        assert_eq!(
            open("starsync://open?url=https://www.bilibili.com/video/BV1xx411c7mD?t=65"),
            Some("https://www.bilibili.com/video/BV1xx411c7mD?t=65".to_owned())
        );
        assert_eq!(
            open("starsync://host.example/open?url=https%3A%2F%2Fb23.tv%2Fabc123"),
            Some("https://b23.tv/abc123".to_owned())
        );
    }

    #[test]
    fn open_link_rejects_bad_shapes() {
        let good = "https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1xx411c7mD";
        // Wrong action path / host.
        assert_eq!(open(&format!("starsync://open/evil?url={good}")), None);
        assert_eq!(open(&format!("starsync://example.org?url={good}")), None);
        assert_eq!(open(&format!("starsync://openx?url={good}")), None);
        // Missing or duplicate url param; no query at all.
        assert_eq!(open("starsync://open?other=1"), None);
        assert_eq!(open("starsync://open"), None);
        assert_eq!(open(&format!("starsync://open?url={good}&url={good}")), None);
        assert_eq!(open("starsync://open?url="), None);
        // Non-http(s) inner scheme.
        assert_eq!(
            open("starsync://open?url=ftp%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1"),
            None
        );
        assert_eq!(open("starsync://open?url=file%3A%2F%2F%2Fetc%2Fpasswd"), None);
        // Off-allowlist hosts, including lookalikes.
        assert_eq!(
            open("starsync://open?url=https%3A%2F%2Fexample.com%2Fvideo%2FBV1"),
            None
        );
        assert_eq!(
            open("starsync://open?url=https%3A%2F%2Fbilibili.com.evil.com%2Fvideo%2FBV1"),
            None
        );
        assert_eq!(
            open("starsync://open?url=https%3A%2F%2Fevilbilibili.com%2Fvideo%2FBV1"),
            None
        );
        // Whitespace / control injection, raw newline framing.
        assert_eq!(
            open("starsync://open?url=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1%20x"),
            None
        );
        assert_eq!(
            open("starsync://open?url=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1%0Aevil"),
            None
        );
        assert_eq!(open(&format!("starsync://open?url={good}\n")), None);
        // Over the length cap.
        let long = format!("starsync://open?url=https://www.bilibili.com/{}", "a".repeat(9000));
        assert_eq!(open(&long), None);
        // An invite is not an open link (host `open` only via the action).
        assert_eq!(open("starsync://example.org:9000/?name=Bob"), None);
        // Open-shaped but invalid lines are still open attempts (they
        // must never be re-read as invites for host `open`).
        assert!(looks_like_open_link(
            "starsync://open?url=https%3A%2F%2Fexample.com%2Fwatch"
        ));
        assert!(looks_like_open_link("starsync://open/evil?url=x"));
        assert!(!looks_like_open_link("starsync://example.org:9000/?name=Bob"));
        assert!(!looks_like_open_link("https://www.bilibili.com/video/BV1xx411c7mD"));
    }

    #[test]
    fn address_and_key() {
        assert_eq!(link("192.168.1.20", 8080).address(), "192.168.1.20:8080");
        assert_eq!(link("fe80::1", 8080).address(), "[fe80::1]:8080");
        assert_eq!(link("EXAMPLE.com", 8080).key(), "example.com:8080");
    }
}
