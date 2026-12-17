// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/cookies.rs
//! Port of `packages/core/lib/src/cookies.dart` (CORE-19).
//!
//! Cookies for yt-dlp: some sites refuse guests (Bilibili answers HTTP 412,
//! YouTube may ask to sign in). A machine's yt-dlp folder holds at most one
//! source: a private Netscape cookies.txt (mode 0600) or the name of a
//! browser to read them from. They only ever go to this machine's yt-dlp;
//! values are never logged or sent anywhere ([`NetscapeCookie`]'s `Debug`
//! impl redacts the value).

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// One cookie, as a line of a Netscape cookies.txt.
///
/// The `value` field is a login secret: it is deliberately left out of the
/// [`fmt::Debug`] output so cookies are never logged by accident.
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
    /// A cookie with the Dart defaults: subdomains included, path `/`, not
    /// secure, a session cookie (expires 0), not http-only.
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
        let domain = self.domain.strip_prefix('.').unwrap_or(&self.domain);
        domain.to_lowercase()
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
        parts.push(
            if self.include_subdomains {
                "TRUE"
            } else {
                "FALSE"
            }
            .to_string(),
        );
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
        // Values are logins: never print them.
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
#[derive(Debug, thiserror::Error)]
pub enum CookiesError {
    #[error("no cookies found (expected a cookies.txt or a JSON export)")]
    NoCookies,
    #[error("not valid JSON")]
    NotJson,
    #[error("expected a JSON array of cookies")]
    NotJsonArray,
    #[error("no cookies found in the JSON")]
    NoCookiesInJson,
    #[error("no cookies for the chosen sites")]
    NoCookiesForSites,
    #[error("Invalid argument (browser): {0}")]
    UnknownBrowser(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Reads a Netscape cookies.txt or the JSON array browser extensions export
/// (Cookie-Editor, "Get cookies.txt" style: objects with name, value,
/// domain, path, expirationDate or expires, httpOnly, secure, hostOnly,
/// session; also `{"cookies": [...]}`). Fails with [`CookiesError`] without
/// quoting the input (it holds logins).
pub fn parse_cookies(text: &str) -> Result<Vec<NetscapeCookie>, CookiesError> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        return cookies_from_json(text);
    }
    let mut out = Vec::new();
    for line in split_lines(text) {
        let mut line = line;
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
            // Dart: int.tryParse(..) ?? double.tryParse(..)?.toInt() ?? 0.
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
                i += if bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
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
    let root: serde_json::Value = serde_json::from_str(text).map_err(|_| CookiesError::NotJson)?;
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
        if domain.is_empty() {
            continue;
        }
        let host_only = json_flag(map, "hostOnly");
        // expirationDate ?? expires ?? expiry: the first present, non-null
        // number wins; anything else (missing, null, non-number) counts as
        // no expiry, i.e. a session cookie.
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

/// [`NetscapeCookie`]s as a Netscape cookies.txt (what yt-dlp's `--cookies`
/// reads).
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
const SECOND_LEVEL: &[&str] = &[
    "co", "com", "net", "org", "ac", "gov", "edu", "ne", "or", "go",
];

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

/// The site a cookie of `host` belongs to: its registrable domain, with the
/// domains one login spans folded together (google.com under youtube.com).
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
        Self {
            count: -1,
            error: Some(error.into()),
        }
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

/// The cookies part of a sign-in error (D11): which cookies were used and
/// how many of them are for `site` (`count` -1: unknown; `read`: what
/// reading a browser's gave).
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

/// Sites ticked by default after an import: those yt-dlp is usually given
/// cookies for.
pub const SUGGESTED_COOKIE_SITES: &[&str] = &["bilibili.com", "youtube.com"];

/// Browsers `--cookies-from-browser` reads.
pub const COOKIE_BROWSERS: &[&str] = &[
    "firefox", "chrome", "chromium", "brave", "edge", "opera", "vivaldi",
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

/// Deletes a file when it exists, propagating real failures (Dart
/// `_delete`).
fn delete_if_exists(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// The cookie setting kept in a yt-dlp folder ([`Self::dir`]): `cookies.txt`
/// (mode 0600) or `cookies-browser` (the `BROWSER[:PROFILE]` spec), never
/// both.
#[derive(Debug, Clone)]
pub struct YtDlpCookies {
    dir: PathBuf,
}

impl YtDlpCookies {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn file_path(&self) -> PathBuf {
        self.dir.join("cookies.txt")
    }

    fn browser_path(&self) -> PathBuf {
        self.dir.join("cookies-browser")
    }

    fn part_path(&self) -> PathBuf {
        PathBuf::from(format!(
            "{}.part{}",
            self.file_path().display(),
            std::process::id()
        ))
    }

    /// The current source, or none for none. Parses the file
    /// ([`CookieFile::count`] -1 and no sites otherwise).
    pub fn read(&self) -> Option<CookieSource> {
        self.read_with_count(true)
    }

    /// Like [`Self::read`] with `count: false`: a file is not parsed.
    pub fn read_with_count(&self, count: bool) -> Option<CookieSource> {
        // Dart wraps the whole body in try/catch: any error -> none. The
        // browser file, when present, wins over the cookies.txt; an empty
        // spec falls through to the file.
        (|| -> Option<CookieSource> {
            if self.browser_path().exists() {
                let spec = fs::read_to_string(self.browser_path()).ok()?;
                let spec = spec.trim();
                if !spec.is_empty() {
                    let browser = match spec.find(':') {
                        None => CookieBrowser::new(spec),
                        Some(i) => CookieBrowser::with_profile(&spec[..i], &spec[i + 1..]),
                    };
                    return Some(CookieSource::Browser(browser));
                }
            }
            if self.file_path().exists() {
                let path = self.file_path().display().to_string();
                if !count {
                    return Some(CookieSource::File(CookieFile::new(path, -1, Vec::new())));
                }
                let text = fs::read_to_string(self.file_path()).ok()?;
                let cookies = parse_cookies(&text).ok()?;
                return Some(CookieSource::File(CookieFile {
                    path,
                    count: cookies.len() as i64,
                    sites: cookies_by_site(&cookies).keys().cloned().collect(),
                }));
            }
            None
        })()
    }

    /// yt-dlp arguments for `source` (default: the current one, unparsed).
    pub fn args(&self) -> Vec<String> {
        self.args_for(None)
    }

    /// yt-dlp arguments for an explicit source.
    pub fn args_for(&self, source: Option<&CookieSource>) -> Vec<String> {
        let fallback = if source.is_none() {
            self.read_with_count(false)
        } else {
            None
        };
        match source.or(fallback.as_ref()) {
            Some(CookieSource::File(file)) => vec!["--cookies".to_string(), file.path.clone()],
            Some(CookieSource::Browser(browser)) => {
                vec!["--cookies-from-browser".to_string(), browser.spec()]
            }
            None => Vec::new(),
        }
    }

    /// Keeps `cookies` as the private copy, replacing any browser setting.
    /// The part file is private (mode 0600 on unix) before anything is
    /// written into it, then atomically renamed into place.
    pub fn save_file(&self, cookies: &[NetscapeCookie]) -> Result<CookieFile, CookiesError> {
        fs::create_dir_all(&self.dir)?;
        let part = self.part_path();
        let outcome = self.write_part_private(&part, &netscape_cookies_text(cookies));
        // Dart's finally: the part file never survives, error or not.
        if part.exists() {
            let _ = fs::remove_file(&part);
        }
        outcome?;
        delete_if_exists(&self.browser_path())?;
        Ok(CookieFile {
            path: self.file_path().display().to_string(),
            count: cookies.len() as i64,
            sites: cookies_by_site(cookies).keys().cloned().collect(),
        })
    }

    fn write_part_private(&self, part: &Path, text: &str) -> Result<(), CookiesError> {
        let mut part_file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(part)?;
        // Private before anything is written into it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(part, fs::Permissions::from_mode(0o600)).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, "chmod failed")
            })?;
        }
        part_file.write_all(text.as_bytes())?;
        part_file.sync_all()?;
        drop(part_file);
        let target = self.file_path();
        #[cfg(windows)]
        if target.exists() {
            fs::remove_file(&target)?;
        }
        fs::rename(part, &target)?;
        Ok(())
    }

    /// Converts the cookies.txt or JSON export at `source` into the private
    /// copy, keeping only `sites` ([`cookie_site`]s; none: all).
    pub fn import(
        &self,
        source: impl AsRef<Path>,
        sites: Option<&[&str]>,
    ) -> Result<CookieFile, CookiesError> {
        let text = fs::read_to_string(source)?;
        let all = parse_cookies(&text)?;
        let kept: Vec<NetscapeCookie> = match sites {
            None => all,
            Some(wanted) => all
                .into_iter()
                .filter(|c| wanted.contains(&cookie_site(&c.host()).as_str()))
                .collect(),
        };
        if kept.is_empty() {
            return Err(CookiesError::NoCookiesForSites);
        }
        self.save_file(&kept)
    }

    /// Reads cookies from `browser` (one of [`COOKIE_BROWSERS`]) from now
    /// on, replacing any file.
    pub fn save_browser(&self, browser: &str, profile: &str) -> Result<(), CookiesError> {
        if !COOKIE_BROWSERS.contains(&browser) {
            return Err(CookiesError::UnknownBrowser(browser.to_string()));
        }
        fs::create_dir_all(&self.dir)?;
        fs::write(
            self.browser_path(),
            CookieBrowser::with_profile(browser, profile.trim()).spec(),
        )?;
        delete_if_exists(&self.file_path())?;
        Ok(())
    }

    /// No cookies any more.
    pub fn remove(&self) -> Result<(), CookiesError> {
        delete_if_exists(&self.file_path())?;
        delete_if_exists(&self.browser_path())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let sites: Vec<String> = cookies_by_site(&cookies).keys().cloned().collect();
        assert_eq!(sites, ["bilibili.com", "example.co.uk", "youtube.com"]);
        // Netscape text reads back the same.
        let again = parse_cookies(&netscape_cookies_text(&cookies)).expect("round trip");
        let again_lines: Vec<String> = again.iter().map(NetscapeCookie::to_line).collect();
        assert_eq!(again_lines, lines);
    }

    #[test]
    fn kept_sites_become_a_private_file_yt_dlp_is_pointed_at() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let src = dir.path().join("export.json");
        fs::write(&src, JSON_EXPORT).expect("write export");
        let cookies = YtDlpCookies::new(dir.path().join("yt-dlp, a=b"));
        assert!(cookies.args().is_empty(), "nothing configured yet");
        assert!(cookies.read().is_none());

        let kept = cookies
            .import(&src, Some(&["bilibili.com"]))
            .expect("import");
        assert_eq!(kept.count, 1);
        assert_eq!(kept.sites, ["bilibili.com"]);
        let path = cookies.file_path();
        assert_eq!(
            cookies.args(),
            vec!["--cookies".to_string(), path.display().to_string()]
        );
        assert_eq!(
            cookies.read(),
            Some(CookieSource::File(CookieFile::new(
                path.display().to_string(),
                1,
                vec!["bilibili.com".to_string()],
            )))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("stat").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "private before anything is written");
        }

        cookies
            .save_browser("firefox", "work")
            .expect("save browser");
        assert_eq!(
            cookies.args(),
            vec![
                "--cookies-from-browser".to_string(),
                "firefox:work".to_string()
            ]
        );
        assert!(
            !path.exists(),
            "the file is replaced by the browser setting"
        );
        assert_eq!(
            cookies.read(),
            Some(CookieSource::Browser(CookieBrowser::with_profile(
                "firefox", "work"
            )))
        );

        cookies.remove().expect("remove");
        assert!(cookies.read().is_none());
        assert!(cookies.args().is_empty());
    }

    #[test]
    fn import_all_and_error_paths() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let src = dir.path().join("export.json");
        fs::write(&src, JSON_EXPORT).expect("write export");
        let cookies = YtDlpCookies::new(dir.path().join("yt-dlp"));

        // No site filter: everything is kept, sites sorted.
        let kept = cookies.import(&src, None).expect("import all");
        assert_eq!(kept.count, 4);
        assert_eq!(kept.sites, ["bilibili.com", "example.co.uk", "youtube.com"]);

        // A filter matching nothing fails with the exact message.
        let err = cookies
            .import(&src, Some(&["vimeo.com"]))
            .expect_err("no cookies");
        assert_eq!(err.to_string(), "no cookies for the chosen sites");

        // Malformed input propagates without quoting it.
        let bad = dir.path().join("bad.json");
        fs::write(&bad, "[{\"domain\": \".a.com\", \"name\":").expect("write");
        let err = cookies.import(&bad, None).expect_err("invalid json");
        assert_eq!(err.to_string(), "not valid JSON");
        assert!(!err.to_string().contains("name"), "input is never quoted");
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
        // A read result overrides the passed count for browsers only.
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
    fn json_variants() {
        // {"cookies": [...]} wrapper.
        let wrapped =
            parse_cookies(r#"{"cookies": [{"name": "a", "value": "b", "domain": "x.com"}]}"#)
                .expect("wrapper");
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].domain, ".x.com");

        // A map without a cookies array is not an array of cookies.
        let err = parse_cookies(r#"{"nope": []}"#).expect_err("not a list");
        assert_eq!(err.to_string(), "expected a JSON array of cookies");
        // A bare scalar does not look like JSON, so it takes the
        // cookies.txt path and finds no cookies there.
        let err = parse_cookies("3").expect_err("scalar");
        assert_eq!(
            err.to_string(),
            "no cookies found (expected a cookies.txt or a JSON export)"
        );
        // Invalid JSON.
        let err = parse_cookies("[{").expect_err("broken");
        assert_eq!(err.to_string(), "not valid JSON");
        // An empty cookie list.
        let err = parse_cookies("[]").expect_err("empty");
        assert_eq!(err.to_string(), "no cookies found in the JSON");
        // A map with an explicitly empty cookies list.
        let err = parse_cookies(r#"{"cookies": []}"#).expect_err("empty wrapper");
        assert_eq!(err.to_string(), "no cookies found in the JSON");

        // Entries without usable name/value/domain are skipped; non-objects
        // too.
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

        // Expiry variants: expiry <= 0, a missing expiry, a non-number
        // expiry and session:true all become session cookies (expires 0);
        // "expiry" is the third name tried.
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

        // hostOnly strips the dot and pins the host.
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
    fn netscape_edge_cases() {
        // #HttpOnly_ is parsed although the line starts with '#'; comments,
        // blank lines and short lines are skipped; 'true' is case-insensitive;
        // a tab inside the value survives; a float expiry truncates; a junk
        // expiry becomes 0.
        let text = "# Netscape HTTP Cookie File\n\
                    \n\
                    # a comment\n   \n\
                    #HttpOnly_.h.com\tTRUE\t/\tTRUE\t100\tsecret\thv\n\
                    .sub.com\ttrue\t/p\tfalse\t1.9\tv\twith\ttabs\n\
                    short.com\tTRUE\t/\tTRUE\t100\tname\n\
                    junk.com\tTRUE\t/\tTRUE\tnotanumber\tn\tv\n\
                    .expired.com\tFALSE\t/\tFALSE\t-5\told\tvalue\n";
        let cookies = parse_cookies(text).expect("parses");
        assert_eq!(cookies.len(), 4);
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

        // A file with no cookies at all fails; the empty-tolerant variant
        // returns none.
        let err = parse_cookies("# Netscape HTTP Cookie File\n").expect_err("no cookies");
        assert_eq!(
            err.to_string(),
            "no cookies found (expected a cookies.txt or a JSON export)"
        );
        assert!(parse_cookies_or_empty("# only a header\n").is_empty());
        assert_eq!(parse_cookies_or_empty(text).len(), 4);

        // Empty input has no cookies either.
        assert!(parse_cookies("").is_err());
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
        // Length-2 last label without a second-level label keeps two.
        assert_eq!(registrable_domain("a.b.museum"), "b.museum");
        assert_eq!(registrable_domain("a.b.co"), "b.co");

        // Aliases fold one login's domains together.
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

        // host() lowercases and drops the leading dot.
        let cookie = NetscapeCookie::new(".Upload.Example.COM", "n", "v");
        assert_eq!(cookie.host(), "upload.example.com");
        assert_eq!(cookie_site(&cookie.host()), "example.com");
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

        // The other public shapes carry no secrets.
        let file = CookieSource::File(CookieFile::new("/x", 2, vec!["youtube.com".to_string()]));
        assert!(format!("{file:?}").contains("/x"));
        let browser = CookieSource::Browser(CookieBrowser::with_profile("edge", "work"));
        assert!(format!("{browser:?}").contains("work"));
    }

    #[test]
    fn browser_labels_and_specs() {
        assert_eq!(browser_label(&CookieBrowser::new("firefox")), "Firefox");
        assert_eq!(browser_label(&CookieBrowser::new("")), "");
        assert_eq!(
            browser_label(&CookieBrowser::with_profile("chrome", "work")),
            "Chrome (work)"
        );
        assert_eq!(CookieBrowser::new("vivaldi").spec(), "vivaldi");
        assert_eq!(
            CookieBrowser::with_profile("edge", "work").spec(),
            "edge:work"
        );
    }

    #[test]
    fn suggested_sites_and_browsers() {
        assert_eq!(SUGGESTED_COOKIE_SITES, ["bilibili.com", "youtube.com"]);
        for browser in [
            "firefox", "chrome", "chromium", "brave", "edge", "opera", "vivaldi",
        ] {
            assert!(COOKIE_BROWSERS.contains(&browser));
        }
        assert!(!COOKIE_BROWSERS.contains(&"safari"));
    }

    #[test]
    fn browser_setting_file_shapes() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cookies = YtDlpCookies::new(dir.path());

        // Unknown browsers are refused.
        let err = cookies.save_browser("safari", "").expect_err("unknown");
        assert_eq!(err.to_string(), "Invalid argument (browser): safari");
        assert!(cookies.read().is_none());

        // A profile is trimmed; an empty one stays the default profile.
        // (The browser name itself is validated as given, like Dart.)
        cookies.save_browser("firefox", "  ").expect("save");
        assert_eq!(
            cookies.read(),
            Some(CookieSource::Browser(CookieBrowser::new("firefox")))
        );
        assert_eq!(cookies.args(), ["--cookies-from-browser", "firefox"]);

        // An empty spec file falls through: no source.
        fs::write(cookies.dir().join("cookies-browser"), "   \n").expect("write");
        assert!(cookies.read().is_none());

        // A spec with a colon splits into browser + profile.
        fs::write(
            cookies.dir().join("cookies-browser"),
            "chromium:profile 1\n",
        )
        .expect("write");
        assert_eq!(
            cookies.read(),
            Some(CookieSource::Browser(CookieBrowser::with_profile(
                "chromium",
                "profile 1"
            )))
        );

        // args_for with an explicit source ignores the stored setting.
        assert_eq!(
            cookies.args_for(Some(&CookieSource::Browser(CookieBrowser::new("brave")))),
            ["--cookies-from-browser", "brave"]
        );
        assert_eq!(
            cookies.args_for(Some(&CookieSource::File(CookieFile::new(
                "/tmp/c.txt",
                1,
                Vec::new()
            )))),
            ["--cookies", "/tmp/c.txt"]
        );
    }

    #[test]
    fn unreadable_source_reads_as_none() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cookies = YtDlpCookies::new(dir.path());

        // A cookies.txt that is not a cookies file reads as none rather than
        // failing.
        fs::write(cookies.file_path(), "garbage without tabs\n").expect("write");
        assert!(cookies.read().is_none());
        assert_eq!(
            cookies.read_with_count(false),
            Some(CookieSource::File(CookieFile::new(
                cookies.file_path().display().to_string(),
                -1,
                Vec::new(),
            ))),
            "unparsed when count is off"
        );

        // The browser file wins over the cookies file.
        fs::write(cookies.dir().join("cookies-browser"), "firefox\n").expect("write");
        assert!(matches!(cookies.read(), Some(CookieSource::Browser(_))));
    }
}
