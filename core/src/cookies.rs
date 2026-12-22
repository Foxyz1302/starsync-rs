//! Cookies for yt-dlp: parse Netscape cookies.txt files and browser-
//! extension JSON exports, convert to Netscape lines, and group them by
//! site. A pure port of Dart `packages/core/lib/src/cookies.dart`,
//! adapted from poland4000's Rust port in the friend tree
//! (`crates/starsync-core/src/cookies.rs`, MIT). The private on-disk
//! copy and yt-dlp argument wiring live app-side; cookie values are
//! login secrets and never appear in `Debug` or error text.

use std::collections::BTreeMap;
use std::fmt;

/// One cookie, as a line of a Netscape cookies.txt.
///
/// The `value` field is deliberately left out of [`fmt::Debug`] so
/// cookies are never logged by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct NetscapeCookie {
    /// With a leading '.' when [`Self::include_subdomains`].
    pub domain: String,
    pub include_subdomains: bool,
    pub path: String,
    pub secure: bool,
    /// Unix seconds; 0 for a session cookie.
    pub expires: i64,
    pub name: String,
    pub value: String,
    pub http_only: bool,
}

impl NetscapeCookie {
    /// A cookie with the Dart defaults: subdomains included, path `/`,
    /// not secure, a session cookie (expires 0), not http-only.
    pub fn new(
        domain: impl Into<String>,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        Self {
            domain: domain.into(),
            include_subdomains: true,
            path: "/".to_string(),
            secure: false,
            expires: 0,
            name: name.into(),
            value: value.into(),
            http_only: false,
        }
    }

    /// The host without a leading '.', lowercase.
    pub fn host(&self) -> String {
        self.domain.strip_prefix('.').unwrap_or(&self.domain).to_lowercase()
    }

    /// The Netscape cookies.txt line for this cookie (what yt-dlp's
    /// `--cookies` reads).
    pub fn to_line(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(7);
        parts.push(if self.http_only {
            format!("#HttpOnly_{}", self.domain)
        } else {
            self.domain.clone()
        });
        parts.push(if self.include_subdomains { "TRUE" } else { "FALSE" }.to_string());
        parts.push(self.path.clone());
        parts.push(if self.secure { "TRUE" } else { "FALSE" }.to_string());
        parts.push(self.expires.to_string());
        parts.push(self.name.clone());
        parts.push(self.value.clone());
        parts.join("\t")
    }
}

impl fmt::Debug for NetscapeCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetscapeCookie")
            .field("domain", &self.domain)
            .field("include_subdomains", &self.include_subdomains)
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("expires", &self.expires)
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("http_only", &self.http_only)
            .finish()
    }
}

/// Error shapes of the Dart `FormatException`s (and the browser guard),
/// with the exact user-visible messages.
#[derive(Debug)]
pub enum CookiesError {
    NoCookies,
    NotJson,
    NotJsonArray,
    NoCookiesInJson,
    NoCookiesForSites,
    UnknownBrowser(String),
    Io(std::io::Error),
}

impl fmt::Display for CookiesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CookiesError::NoCookies => {
                f.write_str("no cookies found (expected a cookies.txt or a JSON export)")
            }
            CookiesError::NotJson => f.write_str("not valid JSON"),
            CookiesError::NotJsonArray => f.write_str("expected a JSON array of cookies"),
            CookiesError::NoCookiesInJson => f.write_str("no cookies found in the JSON"),
            CookiesError::NoCookiesForSites => f.write_str("no cookies for the chosen sites"),
            CookiesError::UnknownBrowser(browser) => {
                write!(f, "Invalid argument (browser): {browser}")
            }
            CookiesError::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for CookiesError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CookiesError::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for CookiesError {
    fn from(error: std::io::Error) -> Self {
        CookiesError::Io(error)
    }
}

/// Reads a Netscape cookies.txt or the JSON array browser extensions
/// export (Cookie-Editor, "Get cookies.txt" style: objects with name,
/// value, domain, path, expirationDate or expires, httpOnly, secure,
/// hostOnly, session; also `{"cookies": [...]}`). Fails without quoting
/// the input (it holds logins).
pub fn parse_cookies(text: &str) -> Result<Vec<NetscapeCookie>, CookiesError> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        return cookies_from_json(text);
    }
    let mut out = Vec::new();
    for mut line in split_lines(text) {
        let mut http_only = false;
        if let Some(rest) = line.strip_prefix("#HttpOnly_") {
            http_only = true;
            line = rest;
        } else if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 7 {
            continue;
        }
        out.push(NetscapeCookie {
            domain: fields[0].to_string(),
            include_subdomains: fields[1].to_uppercase() == "TRUE",
            path: fields[2].to_string(),
            secure: fields[3].to_uppercase() == "TRUE",
            expires: fields[4]
                .parse::<i64>()
                .ok()
                .or_else(|| fields[4].parse::<f64>().ok().map(|d| d as i64))
                .unwrap_or(0),
            name: fields[5].to_string(),
            // A value may contain tabs; everything from field 7 on is it.
            value: fields[6..].join("\t"),
            http_only,
        });
    }
    if out.is_empty() {
        return Err(CookiesError::NoCookies);
    }
    Ok(out)
}

/// Splits like Dart's `LineSplitter`: on "\n", "\r" and "\r\n", with no
/// empty tail after a final terminator.
fn split_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                out.push(&text[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                out.push(&text[start..i]);
                i += if bytes.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

fn json_flag(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> bool {
    map.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn cookies_from_json(text: &str) -> Result<Vec<NetscapeCookie>, CookiesError> {
    let root: serde_json::Value =
        serde_json::from_str(text).map_err(|_| CookiesError::NotJson)?;
    let items: &[serde_json::Value] = match &root {
        serde_json::Value::Array(array) => array,
        serde_json::Value::Object(map) => match map.get("cookies") {
            Some(serde_json::Value::Array(array)) => array,
            _ => return Err(CookiesError::NotJsonArray),
        },
        _ => return Err(CookiesError::NotJsonArray),
    };
    let mut out = Vec::new();
    for item in items {
        let Some(map) = item.as_object() else {
            continue;
        };
        let name = map.get("name").and_then(|v| v.as_str());
        let value = map.get("value").and_then(|v| v.as_str());
        let domain = map.get("domain").and_then(|v| v.as_str());
        let (Some(name), Some(value), Some(domain)) = (name, value, domain) else {
            continue;
        };
        if domain.trim_matches('.').is_empty()
            || domain.contains(char::is_whitespace)
            || domain.trim_start_matches('.').starts_with('#')
        {
            continue;
        }
        let host_only = json_flag(map, "hostOnly");
        let expiry = ["expirationDate", "expires", "expiry"]
            .iter()
            .find_map(|key| map.get(*key))
            .filter(|v| !v.is_null())
            .and_then(|v| v.as_f64());
        let session = json_flag(map, "session") || expiry.is_none_or(|e| e <= 0.0);
        let path = match map.get("path").and_then(|v| v.as_str()) {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => "/".to_string(),
        };
        // JSON strings may contain delimiters that become new Netscape
        // columns or records when exported. Skip only the malformed item.
        if [domain, name, value, path.as_str()].iter().any(|s| s.contains(char::is_control)) {
            continue;
        }
        let domain_field = if host_only {
            domain.strip_prefix('.').unwrap_or(domain).to_string()
        } else if domain.starts_with('.') {
            domain.to_string()
        } else {
            format!(".{domain}")
        };
        out.push(NetscapeCookie {
            domain: domain_field,
            include_subdomains: !host_only,
            path,
            secure: json_flag(map, "secure"),
            expires: if session {
                0
            } else {
                expiry.map(|e| e as i64).unwrap_or(0)
            },
            name: name.to_string(),
            value: value.to_string(),
            http_only: json_flag(map, "httpOnly"),
        });
    }
    if out.is_empty() {
        return Err(CookiesError::NoCookiesInJson);
    }
    Ok(out)
}

/// [`NetscapeCookie`]s as a Netscape cookies.txt (what yt-dlp's
/// `--cookies` reads).
pub fn netscape_cookies_text(cookies: &[NetscapeCookie]) -> String {
    let mut parts = vec![
        "# Netscape HTTP Cookie File".to_string(),
        "# Written by Starsync for yt-dlp. Holds logins: keep it private.".to_string(),
        String::new(),
    ];
    parts.extend(cookies.iter().map(NetscapeCookie::to_line));
    parts.push(String::new());
    parts.join("\n")
}

/// Second-level labels under which a country code needs a third label
/// (bbc.co.uk, example.com.cn).
const SECOND_LEVEL: &[&str] = &["co", "com", "net", "org", "ac", "gov", "edu", "ne", "or", "go"];

/// Domains one login spans, filed under one site.
const SITE_ALIASES: &[(&str, &str)] = &[
    ("google.com", "youtube.com"),
    ("youtu.be", "youtube.com"),
    ("hdslb.com", "bilibili.com"),
    ("bilivideo.com", "bilibili.com"),
    ("biliapi.net", "bilibili.com"),
    ("b23.tv", "bilibili.com"),
    ("x.com", "twitter.com"),
];

/// The registrable domain of `host` (`www.bilibili.com` -> `bilibili.com`,
/// `a.bbc.co.uk` -> `bbc.co.uk`), by a short rule rather than the full
/// public suffix list.
pub fn registrable_domain(host: &str) -> String {
    let lower = host.to_lowercase();
    let labels: Vec<&str> = lower
        .trim_start_matches('.')
        .split('.')
        .filter(|label| !label.is_empty())
        .collect();
    if labels.len() <= 2 {
        return labels.join(".");
    }
    let n = labels.len();
    let keep = if labels[n - 1].len() == 2 && SECOND_LEVEL.contains(&labels[n - 2]) {
        3
    } else {
        2
    };
    labels[n - keep..].join(".")
}

/// The site a cookie of `host` belongs to: its registrable domain, with
/// the domains one login spans folded together (google.com under
/// youtube.com).
pub fn cookie_site(host: &str) -> String {
    let domain = registrable_domain(host);
    SITE_ALIASES
        .iter()
        .find(|(from, _)| *from == domain)
        .map(|(_, to)| (*to).to_string())
        .unwrap_or(domain)
}

/// [`NetscapeCookie`]s grouped by [`cookie_site`], sites sorted by name.
pub fn cookies_by_site(cookies: &[NetscapeCookie]) -> BTreeMap<String, Vec<NetscapeCookie>> {
    let mut grouped: BTreeMap<String, Vec<NetscapeCookie>> = BTreeMap::new();
    for cookie in cookies {
        grouped
            .entry(cookie_site(&cookie.host()))
            .or_default()
            .push(cookie.clone());
    }
    grouped
}

/// [`parse_cookies`], or empty for a file without any.
pub fn parse_cookies_or_empty(text: &str) -> Vec<NetscapeCookie> {
    parse_cookies(text).unwrap_or_default()
}

/// What reading a browser's cookies gave (`count` -1: unknown; `error`:
/// why yt-dlp could not read them). Dart record `({int count, String?
/// error})`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserCookieRead {
    pub count: i64,
    pub error: Option<String>,
}

impl BrowserCookieRead {
    pub fn counted(count: i64) -> Self {
        Self { count, error: None }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self { count: -1, error: Some(error.into()) }
    }
}

/// "Firefox", "Chrome", "Firefox (work)": a browser and its profile.
pub fn browser_label(browser: &CookieBrowser) -> String {
    let mut name = browser.browser.clone();
    if !name.is_empty() {
        let mut chars = name.chars();
        if let Some(first) = chars.next() {
            name = format!("{}{}", first.to_uppercase(), chars.as_str());
        }
    }
    if browser.profile.is_empty() {
        name
    } else {
        format!("{name} ({})", browser.profile)
    }
}

/// The cookies part of a sign-in error (D11): which cookies were used
/// and how many of them are for `site` (`count` -1: unknown; `read`:
/// what reading a browser's gave).
pub fn cookie_note_text(
    source: Option<&CookieSource>,
    site: &str,
    count: i64,
    read: Option<BrowserCookieRead>,
) -> String {
    match source {
        None => "no cookies were used".to_string(),
        Some(CookieSource::File(_)) => {
            if count < 0 {
                "used the cookies file".to_string()
            } else if count == 0 {
                format!("used the cookies file, which has none for {site}")
            } else {
                format!("used the cookies file ({count} for {site}: signed out or expired?)")
            }
        }
        Some(CookieSource::Browser(browser)) => {
            let who = format!("{}'s cookies", browser_label(browser));
            if let Some(error) = read.as_ref().and_then(|r| r.error.as_deref()) {
                return format!("used {who}, but yt-dlp couldn't read them: {error}");
            }
            let n = read.as_ref().map(|r| r.count).unwrap_or(count);
            if n < 0 {
                format!("used {who}")
            } else if n == 0 {
                format!("used {who}, which have none for {site}: sign in to {site} there")
            } else {
                format!("used {who} ({n} for {site}: that account may not see it)")
            }
        }
    }
}

/// Sites ticked by default after an import: those yt-dlp is usually
/// given cookies for.
pub const SUGGESTED_COOKIE_SITES: &[&str] = &["bilibili.com", "youtube.com"];

/// Browsers `--cookies-from-browser` reads.
pub const COOKIE_BROWSERS: &[&str] = &[
    "firefox", "zen", "chrome", "chromium", "brave", "edge", "opera", "vivaldi",
];

/// Where a machine's yt-dlp gets cookies: a private file or a browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CookieSource {
    /// The private copy in the yt-dlp folder.
    File(CookieFile),
    /// A browser `--cookies-from-browser` reads.
    Browser(CookieBrowser),
}

/// The private cookies.txt copy: its path, how many cookies it holds
/// (`count` -1: not parsed) and its [`cookie_site`]s, sorted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookieFile {
    pub path: String,
    pub count: i64,
    pub sites: Vec<String>,
}

impl CookieFile {
    pub fn new(path: impl Into<String>, count: i64, sites: Vec<String>) -> Self {
        Self {
            path: path.into(),
            count,
            sites,
        }
    }
}

/// A browser (one of [`COOKIE_BROWSERS`]) and its profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookieBrowser {
    pub browser: String,
    /// Empty: the browser's default profile.
    pub profile: String,
}

impl CookieBrowser {
    pub fn new(browser: impl Into<String>) -> Self {
        Self {
            browser: browser.into(),
            profile: String::new(),
        }
    }

    pub fn with_profile(browser: impl Into<String>, profile: impl Into<String>) -> Self {
        Self {
            browser: browser.into(),
            profile: profile.into(),
        }
    }

    /// `BROWSER[:PROFILE]`, as `--cookies-from-browser` takes it.
    pub fn spec(&self) -> String {
        if self.profile.is_empty() {
            self.browser.clone()
        } else {
            format!("{}:{}", self.browser, self.profile)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic fixtures adapted from the friend tree's
    // starsync-core/src/cookies.rs tests and Dart cookies_test.dart.
    const JSON_EXPORT: &str = r#"[
  {"domain": ".bilibili.com", "name": "SESSDATA", "value": "s1", "path": "/", "expirationDate": 1893456000.5,
   "hostOnly": false, "httpOnly": true, "secure": true, "session": false},
  {"domain": "www.youtube.com", "name": "PREF", "value": "a=b", "hostOnly": true, "session": true},
  {"domain": "accounts.google.com", "name": "SID", "value": "g", "expires": 1893456000},
  {"domain": ".example.co.uk", "name": "x", "value": "y", "path": "/p"}
]"#;

    #[test]
    fn json_export_converts_to_netscape_lines_grouped_by_site() {
        let cookies = parse_cookies(JSON_EXPORT).expect("parses");
        let lines: Vec<String> = cookies.iter().map(NetscapeCookie::to_line).collect();
        assert_eq!(
            lines,
            vec![
                "#HttpOnly_.bilibili.com\tTRUE\t/\tTRUE\t1893456000\tSESSDATA\ts1",
                "www.youtube.com\tFALSE\t/\tFALSE\t0\tPREF\ta=b",
                ".accounts.google.com\tTRUE\t/\tFALSE\t1893456000\tSID\tg",
                ".example.co.uk\tTRUE\t/p\tFALSE\t0\tx\ty",
            ]
        );
        let grouped = cookies_by_site(&cookies);
        let sites: Vec<&str> = grouped.keys().map(String::as_str).collect();
        assert_eq!(sites, ["bilibili.com", "example.co.uk", "youtube.com"]);
        // Per-site grouping counts (google folds into youtube).
        let counts: Vec<(String, usize)> = grouped
            .iter()
            .map(|(site, list)| (site.clone(), list.len()))
            .collect();
        assert_eq!(
            counts,
            vec![
                ("bilibili.com".to_owned(), 1),
                ("example.co.uk".to_owned(), 1),
                ("youtube.com".to_owned(), 2),
            ]
        );
        // Netscape text reads back the same.
        let again = parse_cookies(&netscape_cookies_text(&cookies)).expect("round trip");
        let again_lines: Vec<String> = again.iter().map(NetscapeCookie::to_line).collect();
        assert_eq!(again_lines, lines);
    }

    #[test]
    fn json_cookies_cannot_create_extra_rows_or_columns() {
        let cookies = parse_cookies(r#"[
            {"domain":".","hostOnly":true,"name":"a","value":"x"},
            {"domain":"  ","name":"a","value":"x"},
            {"domain":"bad\nsite","name":"a","value":"x"},
            {"domain":"site","name":"a\tb","value":"x"},
            {"domain":"site","name":"a","value":"x\rnext"},
            {"domain":"site","name":"a","value":"x","path":"/\t"},
            {"domain":"site","name":"ok","value":"x"}
        ]"#).unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].name, "ok");
        assert_eq!(cookies[0].to_line().split('\t').count(), 7);
    }

    #[test]
    fn json_variants_and_malformed_entries() {
        let wrapped =
            parse_cookies(r#"{"cookies": [{"name": "a", "value": "b", "domain": "x.com"}]}"#)
                .expect("wrapper");
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].domain, ".x.com");

        let err = parse_cookies(r#"{"nope": []}"#).expect_err("not a list");
        assert_eq!(err.to_string(), "expected a JSON array of cookies");
        let err = parse_cookies("3").expect_err("scalar");
        assert_eq!(
            err.to_string(),
            "no cookies found (expected a cookies.txt or a JSON export)"
        );
        let err = parse_cookies("[{").expect_err("broken");
        assert_eq!(err.to_string(), "not valid JSON");
        let err = parse_cookies("[]").expect_err("empty");
        assert_eq!(err.to_string(), "no cookies found in the JSON");
        let err = parse_cookies(r#"{"cookies": []}"#).expect_err("empty wrapper");
        assert_eq!(err.to_string(), "no cookies found in the JSON");

        let picked = parse_cookies(
            r#"[
            "a string", 42,
            {"name": "a", "value": "b"},
            {"name": "a", "value": "b", "domain": ""},
            {"value": "b", "domain": "x.com"},
            {"name": "a", "domain": "x.com"},
            {"name": 1, "value": "b", "domain": "x.com"},
            {"name": "ok", "value": "b", "domain": "keep.com"}
        ]"#,
        )
        .expect("parses");
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].name, "ok");

        let expiry_kinds = parse_cookies(
            r#"[
            {"name": "past", "value": "1", "domain": "a.com", "expirationDate": 0},
            {"name": "negative", "value": "2", "domain": "a.com", "expires": -5.5},
            {"name": "absent", "value": "3", "domain": "a.com"},
            {"name": "textual", "value": "4", "domain": "a.com", "expires": "soon"},
            {"name": "flagged", "value": "5", "domain": "a.com", "expirationDate": 99, "session": true},
            {"name": "thirdname", "value": "6", "domain": "a.com", "expiry": 123.9}
        ]"#,
        )
        .expect("parses");
        let expires: Vec<i64> = expiry_kinds.iter().map(|c| c.expires).collect();
        assert_eq!(expires, [0, 0, 0, 0, 0, 123]);
        assert!(expiry_kinds[5].include_subdomains, "subdomains by default");
        assert_eq!(expiry_kinds[5].domain, ".a.com");

        let host_only = parse_cookies(
            r#"[{"name": "h", "value": "v", "domain": ".pinned.com", "hostOnly": true, "secure": true, "httpOnly": true}]"#,
        )
        .expect("parses");
        assert_eq!(host_only[0].domain, "pinned.com");
        assert!(!host_only[0].include_subdomains);
        assert!(host_only[0].secure);
        assert!(host_only[0].http_only);
        assert_eq!(
            host_only[0].to_line(),
            "#HttpOnly_pinned.com\tFALSE\t/\tTRUE\t0\th\tv"
        );
    }

    #[test]
    fn netscape_edge_cases_malformed_skipped_and_httponly() {
        let text = "# Netscape HTTP Cookie File\n\
                    \n\
                    # a comment\n   \n\
                    #HttpOnly_.h.com\tTRUE\t/\tTRUE\t100\tsecret\thv\n\
                    .sub.com\ttrue\t/p\tfalse\t1.9\tv\twith\ttabs\n\
                    short.com\tTRUE\t/\tTRUE\t100\tname\n\
                    junk.com\tTRUE\t/\tTRUE\tnotanumber\tn\tv\n\
                    .expired.com\tFALSE\t/\tFALSE\t-5\told\tvalue\n";
        let cookies = parse_cookies(text).expect("parses");
        assert_eq!(cookies.len(), 4, "short/malformed lines are skipped");
        assert_eq!(
            cookies[0].to_line(),
            "#HttpOnly_.h.com\tTRUE\t/\tTRUE\t100\tsecret\thv"
        );
        assert!(cookies[0].http_only);
        assert_eq!(cookies[1].value, "with\ttabs");
        assert!(cookies[1].include_subdomains);
        assert!(!cookies[1].secure);
        assert_eq!(cookies[1].expires, 1);
        assert_eq!(cookies[2].expires, 0, "junk expiry");
        assert_eq!(cookies[3].domain, ".expired.com");
        assert_eq!(cookies[3].expires, -5, "an expired cookie is kept as it is");

        let err = parse_cookies("# Netscape HTTP Cookie File\n").expect_err("no cookies");
        assert_eq!(
            err.to_string(),
            "no cookies found (expected a cookies.txt or a JSON export)"
        );
        assert!(parse_cookies_or_empty("# only a header\n").is_empty());
        assert_eq!(parse_cookies_or_empty(text).len(), 4);
        assert!(parse_cookies("").is_err());

        // CRLF/CR line endings split like Dart's LineSplitter.
        let mixed = "# Netscape HTTP Cookie File\r\n.a.com\tTRUE\t/\tFALSE\t0\tn\tv\r\n.b.com\tTRUE\t/\tFALSE\t0\tm\tw\r";
        assert_eq!(parse_cookies(mixed).expect("mixed endings").len(), 2);
    }

    #[test]
    fn site_grouping_rules() {
        assert_eq!(registrable_domain("www.bilibili.com"), "bilibili.com");
        assert_eq!(registrable_domain("a.bbc.co.uk"), "bbc.co.uk");
        assert_eq!(registrable_domain("a.b.example.com"), "example.com");
        assert_eq!(registrable_domain("example.com"), "example.com");
        assert_eq!(registrable_domain("BILIBILI.COM"), "bilibili.com");
        assert_eq!(registrable_domain("..deep..example.org"), "example.org");
        assert_eq!(registrable_domain("com"), "com");
        assert_eq!(registrable_domain("a.b.museum"), "b.museum");
        assert_eq!(registrable_domain("a.b.co"), "b.co");

        assert_eq!(cookie_site("accounts.google.com"), "youtube.com");
        assert_eq!(cookie_site("youtu.be"), "youtube.com");
        assert_eq!(cookie_site("www.youtube.com"), "youtube.com");
        assert_eq!(cookie_site("upos-hz.akamaized.net"), "akamaized.net");
        assert_eq!(cookie_site("hdslb.com"), "bilibili.com");
        assert_eq!(cookie_site("static.hdslb.com"), "bilibili.com");
        assert_eq!(cookie_site("b23.tv"), "bilibili.com");
        assert_eq!(cookie_site("x.com"), "twitter.com");
        assert_eq!(cookie_site("api.x.com"), "twitter.com");
        assert_eq!(cookie_site("twimg.com"), "twimg.com");

        let cookie = NetscapeCookie::new(".Upload.Example.COM", "n", "v");
        assert_eq!(cookie.host(), "upload.example.com");
        assert_eq!(cookie_site(&cookie.host()), "example.com");
    }

    #[test]
    fn cookie_notes_the_texts() {
        assert_eq!(
            cookie_note_text(None, "bilibili.com", -1, None),
            "no cookies were used"
        );
        let file = CookieSource::File(CookieFile::new("/x", 3, vec!["youtube.com".to_string()]));
        assert_eq!(
            cookie_note_text(Some(&file), "bilibili.com", 0, None),
            "used the cookies file, which has none for bilibili.com"
        );
        assert_eq!(
            cookie_note_text(Some(&file), "bilibili.com", 4, None),
            "used the cookies file (4 for bilibili.com: signed out or expired?)"
        );
        assert_eq!(
            cookie_note_text(Some(&file), "bilibili.com", -1, None),
            "used the cookies file"
        );
        let ff = CookieSource::Browser(CookieBrowser::with_profile("firefox", "work"));
        assert_eq!(
            cookie_note_text(
                Some(&ff),
                "bilibili.com",
                -1,
                Some(BrowserCookieRead::counted(0))
            ),
            "used Firefox (work)'s cookies, which have none for bilibili.com: sign in to bilibili.com there"
        );
        assert_eq!(
            cookie_note_text(
                Some(&ff),
                "bilibili.com",
                -1,
                Some(BrowserCookieRead::counted(12))
            ),
            "used Firefox (work)'s cookies (12 for bilibili.com: that account may not see it)"
        );
        let chrome = CookieSource::Browser(CookieBrowser::new("chrome"));
        assert_eq!(
            cookie_note_text(
                Some(&chrome),
                "x.com",
                -1,
                Some(BrowserCookieRead::failed("locked"))
            ),
            "used Chrome's cookies, but yt-dlp couldn't read them: locked"
        );
        assert_eq!(
            cookie_note_text(
                Some(&chrome),
                "x.com",
                7,
                Some(BrowserCookieRead::counted(2))
            ),
            "used Chrome's cookies (2 for x.com: that account may not see it)"
        );
        assert_eq!(
            cookie_note_text(Some(&chrome), "x.com", -1, None),
            "used Chrome's cookies"
        );
    }

    #[test]
    fn debug_output_redacts_values() {
        let cookie = NetscapeCookie::new(".bilibili.com", "SESSDATA", "super-secret-login");
        let debug = format!("{cookie:?}");
        assert!(debug.contains("<redacted>"), "value redacted: {debug}");
        assert!(
            !debug.contains("super-secret-login"),
            "value leaked: {debug}"
        );
        assert!(debug.contains("SESSDATA"));

        let file = CookieSource::File(CookieFile::new("/x", 2, vec!["youtube.com".to_string()]));
        assert!(format!("{file:?}").contains("/x"));
        let browser = CookieSource::Browser(CookieBrowser::with_profile("edge", "work"));
        assert!(format!("{browser:?}").contains("work"));
    }

    #[test]
    fn browser_labels_specs_and_constants() {
        assert_eq!(browser_label(&CookieBrowser::new("firefox")), "Firefox");
        assert_eq!(browser_label(&CookieBrowser::new("")), "");
        assert_eq!(
            browser_label(&CookieBrowser::with_profile("chrome", "work")),
            "Chrome (work)"
        );
        assert_eq!(CookieBrowser::new("vivaldi").spec(), "vivaldi");
        assert_eq!(CookieBrowser::with_profile("edge", "work").spec(), "edge:work");
        assert_eq!(SUGGESTED_COOKIE_SITES, ["bilibili.com", "youtube.com"]);
        for browser in [
            "firefox", "zen", "chrome", "chromium", "brave", "edge", "opera", "vivaldi",
        ] {
            assert!(COOKIE_BROWSERS.contains(&browser));
        }
        assert!(!COOKIE_BROWSERS.contains(&"safari"));
    }
}
