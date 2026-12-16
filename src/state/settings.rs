//! Connect-form persistence: last-used name/address/password plus a
//! recents list (most recent first, capped at [`RECENTS_CAP`]), in a
//! plain `key=value` file next to the identity file (`settings.txt`
//! beside `identity.txt`), unix 0600, written atomically (temp file +
//! rename) — the same pattern as `IdentityStore`. Values are
//! percent-escaped (`%`, tab, CR, LF) so passwords with `=` or tabs
//! survive; the file never leaves the machine and passwords are never
//! logged or shown in status text.

use std::io::Write;
use std::path::PathBuf;

use crate::sync::IdentityStore;

/// Recents kept (task scope: "max ~8").
pub const RECENTS_CAP: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub struct Recent {
    pub name: String,
    pub address: String,
    pub password: String,
}

/// A link put up from the Library Link tab before (Dart
/// `RecentLink`, library_link.dart; newest first, capped).
#[derive(Debug, Clone, PartialEq)]
pub struct RecentLink {
    pub url: String,
    pub title: String,
}

/// Recent links kept (Dart `maxRecentLinks`).
pub const RECENT_LINKS_CAP: usize = 12;

/// Local files played last (Dart folder_store.dart `maxRecentFiles`,
/// most recent first, no duplicates).
pub const RECENT_FILES_CAP: usize = 30;

#[derive(Debug, Clone)]
pub struct ConnectSettings {
    pub name: String,
    pub address: String,
    pub password: String,
    pub recents: Vec<Recent>,
    /// Library Files folders, in the order they were added (Dart
    /// `FolderStore.folders`; the shell slice put them here — the
    /// local-library slice keeps that shape and adds recents).
    pub folders: Vec<String>,
    /// Local files played last, most recent first (Dart
    /// `FolderStore.recent`).
    pub recent_files: Vec<String>,
    pub recent_links: Vec<RecentLink>,
    /// An episode this install puts up is continued by the next one
    /// (Dart `autoAdvance`, settings.dart:159; default on).
    pub auto_advance: bool,
    /// Sharp video: render at screen size instead of the capped
    /// render size (Dart `ScreenResSetting`'s screen-resolution
    /// rendering, player_settings.dart:246-268; default off).
    pub sharp_video: bool,
    /// The timeline's right-hand time counts down instead of
    /// showing the total (Dart `timeDisplay`, default elapsed).
    pub time_remaining: bool,
    path: Option<PathBuf>,
}

impl Default for ConnectSettings {
    fn default() -> Self {
        Self::ephemeral()
    }
}

impl ConnectSettings {
    /// Empty settings with no file behind them (`State::default` and
    /// tests must not touch the disk).
    pub fn ephemeral() -> Self {
        Self {
            name: String::new(),
            address: String::new(),
            password: String::new(),
            recents: Vec::new(),
            folders: Vec::new(),
            recent_files: Vec::new(),
            recent_links: Vec::new(),
            auto_advance: true,
            sharp_video: false,
            time_remaining: false,
            path: None,
        }
    }

    pub fn load(path: PathBuf) -> Self {
        let mut settings = Self {
            path: Some(path.clone()),
            ..Self::ephemeral()
        };
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                let value = unescape(value.trim());
                match key.trim() {
                    "name" => settings.name = value,
                    "address" => settings.address = value,
                    "password" => settings.password = value,
                    "recent" => {
                        let mut parts = value.splitn(3, '\t');
                        let (Some(name), Some(address), Some(password)) =
                            (parts.next(), parts.next(), parts.next())
                        else {
                            continue;
                        };
                        settings.recents.push(Recent {
                            name: name.to_owned(),
                            address: address.to_owned(),
                            password: password.to_owned(),
                        });
                    }
                    "folder" => {
                        if !value.is_empty() && !settings.folders.contains(&value) {
                            settings.folders.push(value);
                        }
                    }
                    "recentfile" => {
                        if !value.is_empty() && !settings.recent_files.contains(&value) {
                            settings.recent_files.push(value);
                        }
                    }
                    "link" => {
                        let mut parts = value.splitn(2, '\t');
                        if let Some(url) = parts.next() {
                            let title = parts.next().unwrap_or("");
                            if !url.is_empty() {
                                settings.recent_links.push(RecentLink {
                                    url: url.to_owned(),
                                    title: title.to_owned(),
                                });
                            }
                        }
                    }
                    "auto-advance" => settings.auto_advance = value != "0",
                    "sharp-video" => settings.sharp_video = value == "1",
                    "time-remaining" => settings.time_remaining = value == "1",
                    _ => {}
                }
            }
        }
        settings.recents.truncate(RECENTS_CAP);
        settings.recent_links.truncate(RECENT_LINKS_CAP);
        settings.recent_files.truncate(RECENT_FILES_CAP);
        settings
    }

    /// `settings.txt` beside the identity file (same data dir).
    pub fn load_default() -> Self {
        let path = IdentityStore::default_path()
            .parent()
            .map(|dir| dir.join("settings.txt"))
            .unwrap_or_else(|| PathBuf::from("settings.txt"));
        Self::load(path)
    }

    /// Record a connect attempt as the last-used values and the newest
    /// recent (exact duplicates move to the front), then persist.
    pub fn record(&mut self, name: &str, address: &str, password: &str) {
        self.name = name.to_owned();
        self.address = address.to_owned();
        self.password = password.to_owned();
        self.recents
            .retain(|r| !(r.name == name && r.address == address && r.password == password));
        self.recents.insert(
            0,
            Recent {
                name: name.to_owned(),
                address: address.to_owned(),
                password: password.to_owned(),
            },
        );
        self.recents.truncate(RECENTS_CAP);
        self.persist();
    }

    /// Add a Library folder (deduped), then persist.
    pub fn add_folder(&mut self, path: &str) {
        let path = path.trim();
        if path.is_empty() || self.folders.iter().any(|f| f == path) {
            return;
        }
        self.folders.push(path.to_owned());
        self.persist();
    }

    pub fn remove_folder(&mut self, index: usize) {
        if index < self.folders.len() {
            self.folders.remove(index);
            self.persist();
        }
    }

    pub fn remove_folder_path(&mut self, path: &str) {
        self.folders.retain(|f| f != path);
        self.persist();
    }

    /// Moves [path] to the top of the recent files (Dart
    /// `FolderStore.addRecent`).
    pub fn add_recent_file(&mut self, path: &str) {
        self.recent_files.retain(|p| p != path);
        self.recent_files.insert(0, path.to_owned());
        self.recent_files.truncate(RECENT_FILES_CAP);
        self.persist();
    }

    pub fn remove_recent_file(&mut self, path: &str) {
        self.recent_files.retain(|p| p != path);
        self.persist();
    }

    /// Persist the player toggles (auto-advance / sharp video /
    /// remaining-time) probed by the Minimal player's panel.
    pub fn set_player_toggles(&mut self, auto_advance: bool, sharp_video: bool, time_remaining: bool) {
        self.auto_advance = auto_advance;
        self.sharp_video = sharp_video;
        self.time_remaining = time_remaining;
        self.persist();
    }

    /// Remember a just-opened link (newest first, deduped by URL,
    /// capped — Dart `pushRecentLink`), then persist.
    pub fn add_recent_link(&mut self, url: &str, title: &str) {
        let url = url.trim();
        if url.is_empty() {
            return;
        }
        self.recent_links.retain(|l| l.url != url);
        self.recent_links.insert(
            0,
            RecentLink {
                url: url.to_owned(),
                title: title.to_owned(),
            },
        );
        self.recent_links.truncate(RECENT_LINKS_CAP);
        self.persist();
    }

    pub fn remove_recent_link(&mut self, index: usize) {
        if index < self.recent_links.len() {
            self.recent_links.remove(index);
            self.persist();
        }
    }

    /// Forget one recent by index (the popover's ×; Dart
    /// `forms.forget`), then persist.
    pub fn forget_recent(&mut self, index: usize) {
        if index < self.recents.len() {
            self.recents.remove(index);
            self.persist();
        }
    }

    fn persist(&self) {
        let Some(path) = &self.path else { return };
        let Some(parent) = path.parent() else { return };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let tmp = parent.join(format!("settings.txt.tmp-{}", std::process::id()));
        let mut body = format!(
            "name={}\naddress={}\npassword={}\n",
            escape(&self.name),
            escape(&self.address),
            escape(&self.password)
        );
        for recent in &self.recents {
            body.push_str(&format!(
                "recent={}\t{}\t{}\n",
                escape(&recent.name),
                escape(&recent.address),
                escape(&recent.password)
            ));
        }
        for folder in &self.folders {
            body.push_str(&format!("folder={}\n", escape(folder)));
        }
        for file in &self.recent_files {
            body.push_str(&format!("recentfile={}\n", escape(file)));
        }
        for link in &self.recent_links {
            body.push_str(&format!(
                "link={}\t{}\n",
                escape(&link.url),
                escape(&link.title)
            ));
        }
        body.push_str(&format!(
            "auto-advance={}\nsharp-video={}\ntime-remaining={}\n",
            if self.auto_advance { 1 } else { 0 },
            if self.sharp_video { 1 } else { 0 },
            if self.time_remaining { 1 } else { 0 },
        ));
        let written = (|| -> std::io::Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

pub(crate) fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\t' => out.push_str("%09"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            let hi = chars.next();
            let lo = chars.next();
            match (hi, lo) {
                (Some('2'), Some('5')) => out.push('%'),
                (Some('0'), Some('9')) => out.push('\t'),
                (Some('0'), Some('D')) => out.push('\r'),
                (Some('0'), Some('A')) => out.push('\n'),
                (Some(a), Some(b)) => {
                    out.push('%');
                    out.push(a);
                    out.push(b);
                }
                (Some(a), None) => {
                    out.push('%');
                    out.push(a);
                }
                _ => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_cap_and_dedup() {
        let dir = std::env::temp_dir().join(format!(
            "starsync-settings-test-{}",
            std::process::id()
        ));
        let path = dir.join("settings.txt");
        let mut s = ConnectSettings::load(path.clone());
        s.record("Bob", "example.org:8080", "pw\ttab=%x");
        for i in 1..10 {
            s.record(
                &format!("N{i}"),
                &format!("h{i}:9000"),
                &format!("p{i}"),
            );
        }
        assert_eq!(s.recents.len(), RECENTS_CAP, "recents capped");
        // Re-recording the oldest kept entry moves it to the front.
        let front = s.recents[0].clone();
        s.record(&front.name, &front.address, &front.password);
        assert_eq!(s.recents.len(), RECENTS_CAP, "dedup keeps the cap");

        let reloaded = ConnectSettings::load(path.clone());
        assert_eq!(reloaded.name, s.name);
        assert_eq!(reloaded.address, s.address);
        assert_eq!(reloaded.password, s.password);
        assert_eq!(reloaded.recents, s.recents);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "settings file is 0600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folders_and_recent_files_round_trip_dedup_and_cap() {
        let dir = std::env::temp_dir().join(format!(
            "starsync-settings-files-{}",
            std::process::id()
        ));
        let path = dir.join("settings.txt");
        let mut s = ConnectSettings::load(path.clone());
        s.add_folder("/lib/Anime");
        s.add_folder("/lib/Anime");
        assert_eq!(s.folders, ["/lib/Anime".to_owned()], "folders deduped");
        s.add_recent_file("/lib/Anime/[Grp] Show - 01.mkv");
        s.add_recent_file("/lib/Anime/[Grp] Show - 02.mkv");
        s.add_recent_file("/lib/Anime/[Grp] Show - 01.mkv");
        assert_eq!(
            s.recent_files,
            [
                "/lib/Anime/[Grp] Show - 01.mkv".to_owned(),
                "/lib/Anime/[Grp] Show - 02.mkv".to_owned()
            ],
            "recent moves to front, no duplicates"
        );
        for i in 0..40 {
            s.add_recent_file(&format!("/lib/f{i}.mkv"));
        }
        assert_eq!(s.recent_files.len(), RECENT_FILES_CAP);
        let mut reloaded = ConnectSettings::load(path.clone());
        assert_eq!(reloaded.folders, s.folders);
        assert_eq!(reloaded.recent_files, s.recent_files);
        reloaded.remove_recent_file("/lib/f39.mkv");
        let mut again = ConnectSettings::load(path.clone());
        assert!(!again.recent_files.contains(&"/lib/f39.mkv".to_owned()));
        again.remove_folder_path("/lib/Anime");
        assert!(ConnectSettings::load(path).folders.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_round_trips_password_characters() {
        for value in ["", "plain", "a%b", "tab\there", "nl\nhere", "%09"] {
            assert_eq!(unescape(&escape(value)), value);
        }
    }
}
