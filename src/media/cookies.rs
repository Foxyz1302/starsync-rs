//! Import a user-picked export for yt-dlp. Only yt-dlp handles browser
//! data. Zen's profiles.ini is used solely to resolve the selected profile.
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

const INVALID: &str = "Choose a valid Netscape cookies.txt or JSON cookie export";
const SAVE: &str = "Could not save the private cookies file";
const ZEN: &str = "Choose a Zen profile by name or enter its full directory path";
const LIMIT: u64 = 8 << 20;

// No Debug implementation: rows contain credentials.
pub(crate) struct Export {
    body: String,
    pub count: usize,
    pub sites: BTreeSet<String>,
}

impl Export {
    pub fn read(path: &Path) -> Result<Self, &'static str> {
        let mut text = String::new();
        let file = File::open(path).map_err(|_| INVALID)?;
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            return Err(INVALID);
        }
        file.take(LIMIT + 1)
            .read_to_string(&mut text)
            .map_err(|_| INVALID)?;
        if text.len() as u64 > LIMIT {
            return Err("Cookie export exceeds 8 MiB");
        }
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let mut export = Self {
            body: "# Netscape HTTP Cookie File\n".into(),
            count: 0,
            sites: BTreeSet::new(),
        };
        let text = text.trim_start_matches('\u{feff}').trim_start();
        if text.starts_with(['[', '{']) {
            let json: Value = serde_json::from_str(text).map_err(|_| INVALID)?;
            let rows = json
                .as_array()
                .or_else(|| json.get("cookies")?.as_array())
                .ok_or(INVALID)?;
            for row in rows {
                let field = |name: &str| row.get(name)?.as_str();
                let flag = |name: &str| row.get(name).and_then(Value::as_bool) == Some(true);
                let (Some(domain), Some(name), Some(value)) =
                    (field("domain"), field("name"), field("value"))
                else {
                    continue;
                };
                let expires = if flag("session") {
                    0
                } else {
                    ["expirationDate", "expires", "expiry"]
                        .iter()
                        .find_map(|k| row.get(*k)?.as_f64())
                        .unwrap_or(0.0)
                        .max(0.0) as i64
                };
                let subdomains = row
                    .get("hostOnly")
                    .and_then(Value::as_bool)
                    .map(|v| !v)
                    .unwrap_or_else(|| domain.starts_with('.'));
                let path = field("path").filter(|p| !p.is_empty()).unwrap_or("/");
                export.add(
                    [domain, path, name, value],
                    subdomains,
                    flag("secure"),
                    flag("httpOnly"),
                    expires,
                )?;
            }
        } else {
            for line in text.lines() {
                let http = line.starts_with("#HttpOnly_");
                if !http && (line.starts_with('#') || line.trim().is_empty()) {
                    continue;
                }
                let fields: Vec<_> = line.trim_start_matches("#HttpOnly_").split('\t').collect();
                let [domain, subs, path, secure, expiry, name, value] = fields.as_slice() else {
                    return Err(INVALID);
                };
                let flag = |s: &str| s.to_ascii_lowercase().parse::<bool>().map_err(|_| INVALID);
                let expires = if expiry.is_empty() {
                    0
                } else {
                    expiry.parse::<i64>().map_err(|_| INVALID)?
                };
                export.add(
                    [domain, path, name, value],
                    flag(subs)?,
                    flag(secure)?,
                    http,
                    expires,
                )?;
            }
        }
        if export.count == 0 || export.body.len() as u64 > LIMIT {
            return Err(INVALID);
        }
        Ok(export)
    }

    fn add(
        &mut self,
        fields: [&str; 4],
        subs: bool,
        secure: bool,
        http: bool,
        expires: i64,
    ) -> Result<(), &'static str> {
        let [domain, path, name, value] = fields;
        let host = domain.trim_start_matches('.');
        if host.is_empty()
            || !host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_:".contains(&c))
            || !path.starts_with('/')
            || name.is_empty()
            || fields.iter().any(|v| v.chars().any(char::is_control))
        {
            return Err(INVALID);
        }
        let flag = |b| if b { "TRUE" } else { "FALSE" };
        let prefix = if http { "#HttpOnly_" } else { "" };
        let dot = if subs { "." } else { "" };
        self.body.push_str(&format!(
            "{prefix}{dot}{host}\t{}\t{path}\t{}\t{expires}\t{name}\t{value}\n",
            flag(subs),
            flag(secure)
        ));
        self.count += 1;
        self.sites.insert(host.to_ascii_lowercase());
        Ok(())
    }

    pub fn save(&self, dir: &Path) -> Result<PathBuf, &'static str> {
        let dest = managed_path(dir);
        let parent = dest.parent().ok_or(SAVE)?;
        fs::create_dir_all(parent).map_err(|_| SAVE)?;
        let mut file = NamedTempFile::new_in(parent).map_err(|_| SAVE)?;
        file.write_all(self.body.as_bytes()).map_err(|_| SAVE)?;
        file.as_file().sync_all().map_err(|_| SAVE)?;
        file.persist(&dest).map_err(|_| SAVE)?;
        Ok(dest)
    }

    // yt-dlp writes updates back to --cookies. Give each invocation its
    // own file, including for old settings pointing at the original export.
    pub fn temporary(&self) -> Result<NamedTempFile, &'static str> {
        let mut file = NamedTempFile::new().map_err(|_| SAVE)?;
        file.write_all(self.body.as_bytes()).map_err(|_| SAVE)?;
        Ok(file)
    }
}

pub fn managed_path(dir: &Path) -> PathBuf {
    dir.join("yt-dlp/imported-cookies.txt")
}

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
    File::open(root.join("profiles.ini"))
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

    #[test]
    fn cookies_json_and_netscape_round_trip_without_changing_scope() {
        let data = r#"{"cookies":[
            {"domain":"example.test","name":"a","value":"one","httpOnly":true,"secure":true,"hostOnly":false,"expirationDate":1893456000.25},
            {"domain":".sub.example.test","name":"b","value":"two","hostOnly":true,"path":"/media","session":true,"expires":100}
        ]}"#;
        let export = Export::parse(data).unwrap();
        assert_eq!(export.count, 2);
        assert!(
            export
                .body
                .contains("#HttpOnly_.example.test\tTRUE\t/\tTRUE\t1893456000\ta\tone\n")
        );
        assert!(
            export
                .body
                .contains("sub.example.test\tFALSE\t/media\tFALSE\t0\tb\ttwo\n")
        );
        let dir = tempfile::tempdir().unwrap();
        let saved = export.save(dir.path()).unwrap();
        let reloaded = Export::read(&saved).unwrap();
        assert!(reloaded.body == export.body);
        let temp = export.temporary().unwrap();
        let path = temp.path().to_owned();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [&path, &saved] {
                assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            }
        }
        drop(temp);
        assert!(!path.exists());
        assert!(saved.exists());
    }

    #[test]
    fn cookies_reject_broken_exports_and_row_injection() {
        for input in [
            "[]",
            "{",
            "not cookies",
            r#"[{"domain":"test","name":"a","value":"bad\nrow"}]"#,
            r#"[{"domain":"test","name":"a","value":"bad\tfield"}]"#,
        ] {
            assert!(Export::parse(input).is_err());
        }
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
