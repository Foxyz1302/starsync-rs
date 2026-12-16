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

fn eq_ci(bytes: &[u8], at: usize, pat: &[u8]) -> bool {
    bytes.len() >= at + pat.len()
        && bytes[at..at + pat.len()]
            .iter()
            .zip(pat.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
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
    if !boundary(bytes, at) {
        return None;
    }
    SECRET_NAMES.iter().copied().find(|name| eq_ci(bytes, at, name))
}

fn header_name_at(bytes: &[u8], at: usize) -> Option<&'static [u8]> {
    if !boundary(bytes, at) {
        return None;
    }
    HEADER_NAMES.iter().copied().find(|name| eq_ci(bytes, at, name))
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
    if s.is_empty() {
        return s.to_owned();
    }
    let mut out = redact_urls(s);
    out = redact_path_tokens(&out);
    out = redact_json_secrets(&out);
    out = redact_header_secrets(&out);
    out = redact_pair_secrets(&out, true);
    out = redact_pair_secrets(&out, false);
    out = redact_bearer(&out);
    out
}

/// Replace every literal secret (len >= 4) with `***` — the app's
/// own belt-and-braces on top of the name rules (a password that
/// happens to ride a bare value still goes).
pub fn scrub_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        if secret.len() >= 4 {
            out = out.replace(secret.as_str(), "***");
        }
    }
    out
}

fn redact_urls(s: &str) -> String {
    let bytes = s.as_bytes();
    let schemes: [&[u8]; 5] = [b"https://", b"http://", b"wss://", b"ws://", b"starsync://"];
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        let scheme = schemes.iter().find(|scheme| eq_ci(bytes, i, scheme) && boundary(bytes, i));
        match scheme {
            Some(scheme) => {
                let start = i;
                let mut end = i + scheme.len();
                while end < bytes.len() && !matches!(bytes[end], b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'<' | b'>') {
                    end += 1;
                }
                out.push_str(&s[i..start]);
                out.push_str(&redact_url(&s[start..end]));
                i = end;
            }
            None => {
                // Push one UTF-8 char at a time.
                let ch_len = utf8_len(bytes[i]);
                out.push_str(&s[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    out
}

fn utf8_len(byte: u8) -> usize {
    if byte < 0x80 {
        1
    } else if byte >= 0xF0 {
        4
    } else if byte >= 0xE0 {
        3
    } else {
        2
    }
    .min(4)
}

/// `/[rmjail]/<seg>/<32 hex>` -> seg prefix kept, token starred.
fn redact_path_tokens(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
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
                out.push_str(&s[i..tok_start]);
                out.push_str("***");
                i = tok_end;
                continue;
            }
        }
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&s[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// `"name" : "value"` -> `"name":"***"` (name case preserved).
fn redact_json_secrets(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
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
                                out.push_str(&s[i..name_end + 1]);
                                out.push_str(":\"***\"");
                                i = k + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&s[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// `Authorization: <rest of line>` -> `Authorization: ***`.
fn redact_header_secrets(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(name) = header_name_at(bytes, i) {
            let name_end = i + name.len();
            let j = skip_ws(bytes, name_end);
            if j < bytes.len() && bytes[j] == b':' {
                out.push_str(&s[i..name_end]);
                out.push_str(": ***");
                // Runs to the end of the line.
                let mut k = j + 1;
                while k < bytes.len() && bytes[k] != b'\n' {
                    k += 1;
                }
                i = k;
                continue;
            }
        }
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&s[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// `name="value"` (quoted) or `name=value` (pair) -> starred value.
fn redact_pair_secrets(s: &str, quoted: bool) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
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
                            out.push_str(&s[i..name_end]);
                            out.push_str("=\"***\"");
                            i = v + 1 + close + 1;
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
                        out.push_str(&s[i..name_end]);
                        out.push_str("=***");
                        i = k;
                        continue;
                    }
                }
            }
        }
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&s[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// `Bearer <token>` / `Basic <token>` -> `Bearer ***`.
fn redact_bearer(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        let scheme = [b"bearer".as_slice(), b"basic".as_slice()]
            .into_iter()
            .find(|scheme| boundary(bytes, i) && eq_ci(bytes, i, scheme));
        if let Some(scheme) = scheme {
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
                    out.push_str(&s[i..name_end]);
                    out.push_str(" ***");
                    i = k;
                    continue;
                }
            }
        }
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&s[i..i + ch_len]);
        i += ch_len;
    }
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

    pub fn push(&mut self, line: &str, secrets: &[String]) {
        let clean = scrub_secrets(&redact_log(line), secrets);
        let clean = clean.trim_end_matches(['\n', '\r']).to_owned();
        self.bytes += clean.len() + 1;
        self.lines.push_back(clean);
        while self.lines.len() > Self::MAX_LINES || self.bytes > Self::MAX_BYTES {
            match self.lines.pop_front() {
                Some(old) => self.bytes = self.bytes.saturating_sub(old.len() + 1),
                None => break,
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn scrub_secrets_literals() {
        let out = scrub_secrets("the pw is hunter2secret ok", &["hunter2secret".to_owned(), "x".to_owned()]);
        assert_eq!(out, "the pw is *** ok");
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
