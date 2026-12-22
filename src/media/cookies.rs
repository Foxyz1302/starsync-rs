//! On-disk yt-dlp cookie storage: `<data>/yt-dlp/cookies.txt` (private
//! 0600 copy) or `<data>/yt-dlp/cookies-browser` (the
//! `BROWSER[:PROFILE]` spec), never both. Adapted from Dart
//! `YtDlpCookies` (`packages/core/lib/src/cookies.dart`) and
//! poland4000's MIT port (`crates/starsync-core/src/cookies.rs`); the
//! pure parsing/grouping lives in `starsync_core::cookies`, and every
//! read here is bounded (a cookies file holds logins and could be
//! arbitrarily large).

use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use starsync_core::cookies::{
    COOKIE_BROWSERS, CookieBrowser, CookieFile, CookieSource, CookiesError, NetscapeCookie,
    cookies_by_site, netscape_cookies_text, parse_cookies,
};

/// Cap on a cookies file read (private copy or picked export).
pub const MAX_COOKIE_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Cap on the tiny `cookies-browser` spec file read.
const MAX_BROWSER_SPEC_BYTES: u64 = 16 * 1024;

/// Read a text file with a hard byte bound; too large is an error.
pub fn read_bounded(path: &Path, limit: u64) -> Result<String, std::io::Error> {
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file is larger than {} bytes", limit),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Read a picked cookies.txt / JSON export, bounded.
pub fn read_cookie_file(path: &Path) -> Result<String, CookiesError> {
    Ok(read_bounded(path, MAX_COOKIE_FILE_BYTES)?)
}

/// Deletes a file when it exists, propagating real failures (Dart
/// `_delete`).
fn delete_if_exists(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// Staged in the private store. Dropping a superseded result removes
/// the temporary file without changing the active cookie source.
pub(crate) struct CookieImport {
    store: YtDlpCookies,
    part: tempfile::NamedTempFile,
    summary: CookieFile,
}

impl CookieImport {
    pub(crate) fn install(self) -> Result<CookieFile, CookiesError> {
        self.part.persist(self.store.file_path()).map_err(|error| error.error)?;
        delete_if_exists(&self.store.browser_path())?;
        Ok(self.summary)
    }
}

/// The cookie setting kept in a yt-dlp folder: `cookies.txt` (mode
/// 0600) or `cookies-browser`, never both.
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

    pub fn browser_path(&self) -> PathBuf {
        self.dir.join("cookies-browser")
    }

    /// The current source, or none. Parses the file ([`CookieFile::count`]
    /// -1 and no sites otherwise).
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
                let spec = read_bounded(&self.browser_path(), MAX_BROWSER_SPEC_BYTES).ok()?;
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
                let text = read_cookie_file(&self.file_path()).ok()?;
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

    /// yt-dlp arguments for the current source.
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
                match browser_arg(&browser.spec()) {
                    Ok(spec) => vec!["--cookies-from-browser".to_string(), spec],
                    Err(_) => Vec::new(),
                }
            }
            None => Vec::new(),
        }
    }

    /// Keeps `cookies` as the private copy, replacing any browser setting.
    /// The part file is private (mode 0600 on unix) before anything is
    /// written into it, then atomically renamed into place.
    pub fn save_file(&self, cookies: &[NetscapeCookie]) -> Result<CookieFile, CookiesError> {
        self.prepare_file(cookies)?.install()
    }

    pub(crate) fn prepare_file(&self, cookies: &[NetscapeCookie]) -> Result<CookieImport, CookiesError> {
        fs::create_dir_all(&self.dir)?;
        // Exclusive creation in the destination directory. tempfile uses
        // mode 0600 on Unix and cleans up unsuccessful writes on drop.
        let mut part = tempfile::Builder::new().prefix(".cookies.part").tempfile_in(&self.dir)?;
        part.write_all(netscape_cookies_text(cookies).as_bytes())?;
        part.as_file().sync_all()?;
        let summary = CookieFile {
            path: self.file_path().display().to_string(),
            count: cookies.len() as i64,
            sites: cookies_by_site(cookies).keys().cloned().collect(),
        };
        Ok(CookieImport { store: self.clone(), part, summary })
    }

    /// Converts the cookies.txt or JSON export at `source` into the private
    /// copy, keeping only `sites` ([`cookie_site`]s; none: all).
    pub fn import(
        &self,
        source: impl AsRef<Path>,
        sites: Option<&[&str]>,
    ) -> Result<CookieFile, CookiesError> {
        let text = read_cookie_file(source.as_ref())?;
        let all = parse_cookies(&text)?;
        let kept: Vec<NetscapeCookie> = match sites {
            None => all,
            Some(wanted) => all
                .into_iter()
                .filter(|c| wanted.contains(&starsync_core::cookies::cookie_site(&c.host()).as_str()))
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

// Zen uses the Firefox backend. Resolve its profile locally only when
// selected and keep the logical Zen choice in the private store.
use std::collections::{BTreeMap, BTreeSet};
const ZEN: &str = "Choose a Zen profile by name or enter its full directory path";

fn zen_roots() -> Vec<PathBuf> {
    let mut roots = vec![];
    let var = |key| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        if let Some(base) = var("APPDATA") {
            roots.push(base.join("zen"));
        }
    } else if let Some(home) = var("HOME") {
        roots.push(
            var("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home.join(".config"))
                .join("zen"),
        );
        roots.push(home.join(".zen"));
        roots.push(home.join(".var/app/app.zen_browser.zen/config/zen"));
        roots.push(home.join(".var/app/app.zen_browser.zen/.zen"));
    }
    roots
}

fn zen_profile(root: &Path, selector: &str) -> Option<PathBuf> {
    let mut ini = String::new();
    fs::File::open(root.join("profiles.ini"))
        .ok()?
        .take(256 * 1024)
        .read_to_string(&mut ini)
        .ok()?;
    let mut sections = Vec::new();
    for line in ini.lines().map(str::trim) {
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            sections.push((section, BTreeMap::new()));
        } else if let (Some((_, map)), Some((key, value))) =
            (sections.last_mut(), line.split_once('='))
        {
            map.insert(key.trim(), value.trim());
        }
    }
    let profiles: Vec<_> = sections
        .iter()
        .filter(|(name, _)| name.starts_with("Profile"))
        .filter_map(|(_, map)| {
            let path = root.join(*map.get("Path")?);
            path.is_dir().then_some((map, path))
        })
        .collect();
    if !selector.is_empty() {
        return profiles
            .into_iter()
            .find(|(m, p)| {
                m.get("Name") == Some(&selector) || p.file_name() == Some(selector.as_ref())
            })
            .map(|(_, p)| p);
    }
    // The install-specific profile can differ from the legacy Default=1.
    let defaults: BTreeSet<_> = sections
        .iter()
        .filter(|(name, _)| name.starts_with("Install"))
        .filter_map(|(_, m)| Some(root.join(*m.get("Default")?)))
        .filter(|p| profiles.iter().any(|(_, dir)| dir == p))
        .collect();
    if !defaults.is_empty() {
        return if defaults.len() == 1 {
            defaults.into_iter().next()
        } else {
            None
        };
    }
    if profiles.len() == 1 {
        return profiles.into_iter().next().map(|(_, p)| p);
    }
    profiles
        .into_iter()
        .find(|(m, _)| m.get("Default") == Some(&"1"))
        .map(|(_, p)| p)
}

pub fn browser_arg(spec: &str) -> Result<String, &'static str> {
    let (browser, profile) = spec.split_once(':').unwrap_or((spec, ""));
    if browser != "zen" {
        return Ok(spec.into());
    }
    let path = Path::new(profile);
    let dir = if path.is_absolute() {
        path.is_dir().then(|| path.to_path_buf())
    } else {
        zen_roots()
            .into_iter()
            .find_map(|root| zen_profile(&root, profile))
    }
    .ok_or(ZEN)?;
    let profile = dir.to_str().filter(|s| !s.contains("::")).ok_or(ZEN)?;
    Ok(format!("firefox:{profile}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const JSON_EXPORT: &str = r#"[
  {"domain": ".bilibili.com", "name": "SESSDATA", "value": "s1", "path": "/", "expirationDate": 1893456000.5,
   "hostOnly": false, "httpOnly": true, "secure": true, "session": false},
  {"domain": "www.youtube.com", "name": "PREF", "value": "a=b", "hostOnly": true, "session": true},
  {"domain": "accounts.google.com", "name": "SID", "value": "g", "expires": 1893456000},
  {"domain": ".example.co.uk", "name": "x", "value": "y", "path": "/p"}
]"#;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("starsync-cookies-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn saving_does_not_reuse_a_preexisting_part_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = YtDlpCookies::new(dir.path().to_owned());
        let old = dir.path().join(format!("cookies.txt.part{}", std::process::id()));
        fs::write(&old, "untouched").unwrap();
        store.save_file(&parse_cookies(JSON_EXPORT).unwrap()).unwrap();
        assert_eq!(fs::read_to_string(old).unwrap(), "untouched");
    }

    #[test]
    fn json_export_imports_into_private_copy_and_args_point_at_it() {
        let dir = temp_dir("import");
        let src = dir.join("export.json");
        fs::write(&src, JSON_EXPORT).unwrap();
        let cookies = YtDlpCookies::new(dir.join("yt-dlp, a=b"));
        assert!(cookies.args().is_empty(), "nothing configured yet");
        assert!(cookies.read().is_none());

        let kept = cookies.import(&src, Some(&["bilibili.com"])).expect("import");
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
        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("#HttpOnly_.bilibili.com\tTRUE\t/\tTRUE\t1893456000\tSESSDATA\ts1"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "private before anything is written");
        }
        // No stray part file left behind.
        let leftovers: Vec<_> = fs::read_dir(cookies.dir())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".part"))
            .collect();
        assert!(leftovers.is_empty(), "part file cleaned up: {leftovers:?}");

        // Importing all sites folds google into youtube and keeps counts.
        let all = cookies.import(&src, None).expect("import all");
        assert_eq!(all.count, 4);
        assert_eq!(all.sites, ["bilibili.com", "example.co.uk", "youtube.com"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_all_and_error_paths() {
        let dir = temp_dir("errors");
        let src = dir.join("export.json");
        fs::write(&src, JSON_EXPORT).unwrap();
        let cookies = YtDlpCookies::new(dir.join("yt-dlp"));

        let kept = cookies.import(&src, None).expect("import all");
        assert_eq!(kept.count, 4);
        assert_eq!(kept.sites, ["bilibili.com", "example.co.uk", "youtube.com"]);

        let err = cookies.import(&src, Some(&["vimeo.com"])).expect_err("no cookies");
        assert_eq!(err.to_string(), "no cookies for the chosen sites");

        let bad = dir.join("bad.json");
        fs::write(&bad, "[{\"domain\": \".a.com\", \"name\":").unwrap();
        let err = cookies.import(&bad, None).expect_err("invalid json");
        assert_eq!(err.to_string(), "not valid JSON");
        assert!(!err.to_string().contains("name"), "input is never quoted");

        let missing = dir.join("missing.txt");
        assert!(matches!(cookies.import(&missing, None), Err(CookiesError::Io(_))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_setting_replaces_file_and_validates() {
        let dir = temp_dir("browser");
        let src = dir.join("export.json");
        fs::write(&src, JSON_EXPORT).unwrap();
        let cookies = YtDlpCookies::new(dir.join("yt-dlp"));
        cookies.import(&src, None).unwrap();
        let file = cookies.file_path();
        assert!(file.exists());

        let err = cookies.save_browser("safari", "").expect_err("unknown");
        assert_eq!(err.to_string(), "Invalid argument (browser): safari");
        assert!(file.exists(), "failed save leaves the current source");

        cookies.save_browser("firefox", "  work  ").expect("save browser");
        assert!(!file.exists(), "the file is replaced by the browser setting");
        assert_eq!(
            cookies.read(),
            Some(CookieSource::Browser(CookieBrowser::with_profile("firefox", "work")))
        );
        assert_eq!(cookies.args(), ["--cookies-from-browser", "firefox:work"]);

        // The browser spec wins even if a cookies.txt exists afterwards.
        fs::write(&file, ".a.com\tTRUE\t/\tFALSE\t0\tn\tv\n").unwrap();
        assert!(matches!(cookies.read(), Some(CookieSource::Browser(_))));
        assert_eq!(cookies.args(), ["--cookies-from-browser", "firefox:work"]);

        cookies.remove().expect("remove");
        assert!(cookies.read().is_none());
        assert!(cookies.args().is_empty());
        assert!(!file.exists());
        assert!(!cookies.browser_path().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_reading_is_bounded_and_unreadable_reads_as_none() {
        let dir = temp_dir("read");
        let cookies = YtDlpCookies::new(dir.clone());

        fs::write(cookies.file_path(), "garbage without tabs\n").unwrap();
        assert!(cookies.read().is_none(), "unparseable file reads as none");
        assert_eq!(
            cookies.read_with_count(false),
            Some(CookieSource::File(CookieFile::new(
                cookies.file_path().display().to_string(),
                -1,
                Vec::new(),
            ))),
            "unparsed when count is off"
        );

        // Oversized export is refused rather than read whole.
        let huge = dir.join("huge.txt");
        let mut over = vec![b'#'; MAX_COOKIE_FILE_BYTES as usize + 1];
        over.extend_from_slice(b"\n");
        fs::write(&huge, over).unwrap();
        assert!(matches!(cookies.import(&huge, None), Err(CookiesError::Io(_))));

        // Empty browser spec falls through to the file.
        fs::write(
            cookies.file_path(),
            ".a.com\tTRUE\t/\tFALSE\t0\tn\tv\n",
        )
        .unwrap();
        fs::write(cookies.browser_path(), "   \n").unwrap();
        assert!(matches!(cookies.read(), Some(CookieSource::File(_))));
        // A colon splits browser + profile on the first colon.
        fs::write(cookies.browser_path(), "chromium:profile 1\n").unwrap();
        assert_eq!(
            cookies.read(),
            Some(CookieSource::Browser(CookieBrowser::with_profile("chromium", "profile 1")))
        );
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn zen_prefers_installed_profile_and_honours_override() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for folder in ["legacy", "active profile", "other"] {
            fs::create_dir(root.join(folder)).unwrap();
        }
        let ini = "[Profile1]\nName=old\nPath=legacy\nDefault=1\n[Profile0]\nName=main\nPath=active profile\n[Profile2]\nName=work\nPath=other\n[InstallABC]\nDefault=active profile\n";
        fs::write(root.join("profiles.ini"), ini).unwrap();
        assert_eq!(zen_profile(root, ""), Some(root.join("active profile")));
        assert_eq!(zen_profile(root, "work"), Some(root.join("other")));
        assert_eq!(zen_profile(root, "legacy"), Some(root.join("legacy")));
        assert_eq!(zen_profile(root, "unknown"), None);
        let folder = root.join("active profile");
        assert_eq!(
            browser_arg(&format!("zen:{}", folder.display())).unwrap(),
            format!("firefox:{}", folder.display())
        );
        assert_eq!(browser_arg("firefox:work").unwrap(), "firefox:work");
        fs::write(
            root.join("profiles.ini"),
            format!("{ini}[InstallXYZ]\nDefault=legacy\n"),
        )
        .unwrap();
        assert_eq!(zen_profile(root, ""), None);
    }

    #[test]
    #[ignore = "requires a local Zen installation, reads only profiles.ini"]
    fn zen_installation_resolves_to_an_existing_directory() {
        let arg = browser_arg("zen").unwrap();
        assert!(Path::new(arg.strip_prefix("firefox:").unwrap()).is_dir());
    }
}
