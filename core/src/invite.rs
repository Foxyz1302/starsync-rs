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
    fn address_and_key() {
        assert_eq!(link("192.168.1.20", 8080).address(), "192.168.1.20:8080");
        assert_eq!(link("fe80::1", 8080).address(), "[fe80::1]:8080");
        assert_eq!(link("EXAMPLE.com", 8080).key(), "example.com:8080");
    }
}
