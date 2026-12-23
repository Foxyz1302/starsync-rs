//! Platform path resolution: ONE resolver for every per-user path
//! the app touches (data dir, cache dir, thumbnails, screenshots,
//! runtime/IPC files), transcribed bit-for-bit from the scattered
//! resolvers it replaces (identity/settings/accounts beside the
//! identity file, `files::thumbnails::default_cache_dir`,
//! `state::screenshots::screenshot_folder`, the single-instance
//! socket/runtime dir). Linux behavior is unchanged — the tests pin
//! the old results, including the thumbnails `thumbs`/`thumbnails`
//! split between the HOME and XDG_CACHE_HOME branches.
//!
//! Every resolver is a pure function over an injected environment
//! lookup so the Windows branches are host-testable on Linux:
//! [`current`] reads the real environment; tests pass a map.

use std::ffi::OsString;
use std::path::PathBuf;

/// The OS family a resolution targets. Only the two desktop
/// platforms exist here (Android comes after desktop parity and
/// gets its own resolver then, not guesses now).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Windows,
}

/// The host OS.
pub fn current() -> Os {
    if cfg!(windows) {
        Os::Windows
    } else {
        Os::Linux
    }
}

/// Environment lookup injected into the pure resolvers.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

fn std_env(key: &str) -> Option<OsString> {
    std::env::var_os(key)
}

/// The real-environment lookup.
pub fn env() -> Env<'static> {
    &std_env
}

/// Non-empty env value as a path.
fn var_path(env: Env<'_>, key: &str) -> Option<PathBuf> {
    env(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// `$HOME` as the old screenshot code read it: `std::env::var`
/// semantics (missing or non-UTF-8 → `"/"`, empty stays empty).
fn home_string(env: Env<'_>) -> String {
    env("HOME")
        .and_then(|v| v.into_string().ok())
        .unwrap_or_else(|| "/".to_owned())
}

/// The data directory (identity/settings/accounts/logs/lock live
/// beside each other here).
///
/// Linux (unchanged): `$XDG_DATA_HOME/starsync`, else
/// `~/.local/share/starsync`, else `.local/share/starsync`.
/// Windows: `%APPDATA%\Starsync`, else
/// `%USERPROFILE%\AppData\Roaming\Starsync`, else `Starsync`.
pub fn data_dir(os: Os, env: Env<'_>) -> PathBuf {
    match os {
        Os::Linux => {
            let base = var_path(env, "XDG_DATA_HOME")
                .or_else(|| var_path(env, "HOME").map(|h| h.join(".local/share")))
                .unwrap_or_else(|| PathBuf::from(".local/share"));
            base.join("starsync")
        }
        Os::Windows => {
            if let Some(appdata) = var_path(env, "APPDATA") {
                return appdata.join("Starsync");
            }
            if let Some(profile) = var_path(env, "USERPROFILE") {
                return profile.join("AppData").join("Roaming").join("Starsync");
            }
            PathBuf::from("Starsync")
        }
    }
}

/// The identity file (`<data dir>/identity.txt`).
pub fn identity_path(os: Os, env: Env<'_>) -> PathBuf {
    data_dir(os, env).join("identity.txt")
}

/// The app cache root.
///
/// Linux (unchanged): `$XDG_CACHE_HOME/starsync`, else
/// `~/.cache/starsync`, else `.cache/starsync`.
/// Windows: `%LOCALAPPDATA%\Starsync\cache`, else
/// `%USERPROFILE%\AppData\Local\Starsync\cache`, else
/// `Starsync/cache`.
pub fn cache_dir(os: Os, env: Env<'_>) -> PathBuf {
    match os {
        Os::Linux => {
            if let Some(x) = var_path(env, "XDG_CACHE_HOME") {
                return x.join("starsync");
            }
            if let Some(h) = var_path(env, "HOME") {
                return h.join(".cache/starsync");
            }
            PathBuf::from(".cache/starsync")
        }
        Os::Windows => {
            if let Some(local) = var_path(env, "LOCALAPPDATA") {
                return local.join("Starsync").join("cache");
            }
            if let Some(profile) = var_path(env, "USERPROFILE") {
                return profile
                    .join("AppData")
                    .join("Local")
                    .join("Starsync")
                    .join("cache");
            }
            PathBuf::from("Starsync").join("cache")
        }
    }
}

/// The thumbnail cache directory. Linux preserves the pre-existing
/// split exactly: the XDG_CACHE_HOME branch ends in `thumbnails`,
/// the HOME/relative branches in `thumbs`. Windows uses the single
/// `thumbnails` name under the cache root.
pub fn thumbnails_dir(os: Os, env: Env<'_>) -> PathBuf {
    match os {
        Os::Linux => {
            if let Some(x) = var_path(env, "XDG_CACHE_HOME") {
                return x.join("starsync").join("thumbnails");
            }
            if let Some(h) = var_path(env, "HOME") {
                return h.join(".cache/starsync/thumbs");
            }
            PathBuf::from(".cache/starsync/thumbs")
        }
        Os::Windows => cache_dir(Os::Windows, env).join("thumbnails"),
    }
}

/// The config directory (Linux: where `user-dirs.dirs` is read
/// from). Windows has no separate config concept here — it is the
/// data dir, unused by the one consumer.
pub fn config_dir(os: Os, env: Env<'_>) -> PathBuf {
    match os {
        Os::Linux => {
            if let Some(x) = env("XDG_CONFIG_HOME")
                .and_then(|v| v.into_string().ok())
                .filter(|v| !v.is_empty())
            {
                return PathBuf::from(x);
            }
            PathBuf::from(format!("{}/.config", home_string(env)))
        }
        Os::Windows => data_dir(Os::Windows, env),
    }
}

/// The runtime dir for the single-instance socket (Linux):
/// `$XDG_RUNTIME_DIR` when set non-empty and absolute (per the XDG
/// spec a relative one is ignored). `None` on Windows — the IPC
/// port file lives in the data dir there.
pub fn runtime_dir(os: Os, env: Env<'_>) -> Option<PathBuf> {
    match os {
        Os::Linux => var_path(env, "XDG_RUNTIME_DIR").filter(|p| p.is_absolute()),
        Os::Windows => None,
    }
}

/// The user's Pictures folder (screenshots go to
/// `<pictures>/Starsync`).
///
/// Linux (unchanged, Dart `shot_files.dart`): the
/// `XDG_PICTURES_DIR` from `user-dirs.dirs` text when present and
/// sane ([`xdg_pictures_dir`]), else `$HOME/Pictures`.
/// Windows: `%USERPROFILE%\Pictures`, else `$HOME\Pictures`, else
/// `Pictures`.
pub fn pictures_dir(os: Os, env: Env<'_>, user_dirs_text: Option<&str>) -> PathBuf {
    match os {
        Os::Linux => {
            let home = home_string(env);
            let pictures = user_dirs_text
                .and_then(|text| xdg_pictures_dir(text, &home))
                .unwrap_or_else(|| format!("{home}/Pictures"));
            PathBuf::from(pictures)
        }
        Os::Windows => {
            if let Some(profile) = var_path(env, "USERPROFILE") {
                return profile.join("Pictures");
            }
            if let Some(home) = var_path(env, "HOME") {
                return home.join("Pictures");
            }
            PathBuf::from("Pictures")
        }
    }
}

/// `<data dir>/starsync.lock` — the single-instance lock file.
pub fn lock_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("starsync.lock")
}

/// `<data dir>/starsync.port` — the Windows single-instance IPC
/// port file (loopback TCP port of the primary, beside the lock).
pub fn port_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("starsync.port")
}

/// The Pictures folder from `user-dirs.dirs` text
/// (shot_files.dart:75-91).
pub fn xdg_pictures_dir(user_dirs: &str, home: &str) -> Option<String> {
    for raw in user_dirs.lines() {
        let line = raw.trim();
        let Some(v) = line.strip_prefix("XDG_PICTURES_DIR=") else { continue };
        let mut v = v.trim().to_owned();
        if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
            v = v[1..v.len() - 1].to_owned();
        }
        if let Some(rest) = v.strip_prefix("$HOME") {
            v = format!("{home}{rest}");
        } else if let Some(rest) = v.strip_prefix("${HOME}") {
            v = format!("{home}{rest}");
        }
        let v = v.trim_end_matches('/');
        let home_clean = home.trim_end_matches('/');
        if !v.starts_with('/') || v == home_clean || v.is_empty() {
            return None;
        }
        return Some(v.to_owned());
    }
    None
}

// -- real-environment wrappers --------------------------------------

/// Directory for mpv's on-disk demuxer cache. Must be
/// disk-backed, never a RAM tmpfs.
pub fn mpv_cache_dir_current() -> PathBuf {
    cache_dir(current(), env()).join("mpv")
}

pub fn data_dir_current() -> PathBuf {
    data_dir(current(), env())
}

pub fn identity_path_current() -> PathBuf {
    identity_path(current(), env())
}

pub fn thumbnails_dir_current() -> PathBuf {
    thumbnails_dir(current(), env())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> =
            pairs.iter().map(|(k, v)| ((*k).to_owned(), OsString::from(*v))).collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn linux_data_dir_matrix() {
        let e = env_of(&[("XDG_DATA_HOME", "/xdg/data"), ("HOME", "/home/me")]);
        assert_eq!(data_dir(Os::Linux, &e), PathBuf::from("/xdg/data/starsync"));
        assert_eq!(identity_path(Os::Linux, &e), PathBuf::from("/xdg/data/starsync/identity.txt"));

        let e = env_of(&[("HOME", "/home/me")]);
        assert_eq!(data_dir(Os::Linux, &e), PathBuf::from("/home/me/.local/share/starsync"));

        // Empty XDG_DATA_HOME is ignored (old filter semantics).
        let e = env_of(&[("XDG_DATA_HOME", ""), ("HOME", "/home/me")]);
        assert_eq!(data_dir(Os::Linux, &e), PathBuf::from("/home/me/.local/share/starsync"));

        let e = env_of(&[]);
        assert_eq!(data_dir(Os::Linux, &e), PathBuf::from(".local/share/starsync"));
    }

    #[test]
    fn linux_cache_and_thumbs_matrix() {
        let e = env_of(&[("XDG_CACHE_HOME", "/xdg/cache"), ("HOME", "/home/me")]);
        assert_eq!(cache_dir(Os::Linux, &e), PathBuf::from("/xdg/cache/starsync"));
        assert_eq!(
            thumbnails_dir(Os::Linux, &e),
            PathBuf::from("/xdg/cache/starsync/thumbnails")
        );

        let e = env_of(&[("HOME", "/home/me")]);
        assert_eq!(cache_dir(Os::Linux, &e), PathBuf::from("/home/me/.cache/starsync"));
        // The HOME branch's `thumbs` (not `thumbnails`) is the old
        // behavior, preserved bit-for-bit.
        assert_eq!(thumbnails_dir(Os::Linux, &e), PathBuf::from("/home/me/.cache/starsync/thumbs"));

        let e = env_of(&[]);
        assert_eq!(cache_dir(Os::Linux, &e), PathBuf::from(".cache/starsync"));
        assert_eq!(thumbnails_dir(Os::Linux, &e), PathBuf::from(".cache/starsync/thumbs"));
    }

    #[test]
    fn linux_runtime_dir_rules() {
        let e = env_of(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        assert_eq!(runtime_dir(Os::Linux, &e), Some(PathBuf::from("/run/user/1000")));

        let e = env_of(&[("XDG_RUNTIME_DIR", "relative/run")]);
        assert_eq!(runtime_dir(Os::Linux, &e), None, "relative runtime dir ignored (XDG spec)");

        let e = env_of(&[]);
        assert_eq!(runtime_dir(Os::Linux, &e), None);
    }

    #[test]
    fn linux_config_and_pictures_matrix() {
        let e = env_of(&[("XDG_CONFIG_HOME", "/xdg/config"), ("HOME", "/home/me")]);
        assert_eq!(config_dir(Os::Linux, &e), PathBuf::from("/xdg/config"));
        assert_eq!(pictures_dir(Os::Linux, &e, None), PathBuf::from("/home/me/Pictures"));

        let text = "XDG_PICTURES_DIR=\"$HOME/Shots\"\n";
        assert_eq!(pictures_dir(Os::Linux, &e, Some(text)), PathBuf::from("/home/me/Shots"));

        let e = env_of(&[("HOME", "/home/me")]);
        assert_eq!(config_dir(Os::Linux, &e), PathBuf::from("/home/me/.config"));

        // HOME missing: the old screenshot code fell back to "/".
        let e = env_of(&[]);
        assert_eq!(config_dir(Os::Linux, &e), PathBuf::from("//.config"));
        assert_eq!(pictures_dir(Os::Linux, &e, None), PathBuf::from("//Pictures"));
    }

    #[test]
    fn xdg_pictures_dir_rules() {
        let text = "XDG_DOCUMENTS_DIR=\"$HOME/Documents\"\nXDG_PICTURES_DIR=\"$HOME/Pictures\"\n";
        assert_eq!(xdg_pictures_dir(text, "/home/me"), Some("/home/me/Pictures".to_owned()));
        assert_eq!(xdg_pictures_dir("XDG_PICTURES_DIR=/data/pics/", "/home/me"), Some("/data/pics".to_owned()));
        assert_eq!(
            xdg_pictures_dir("XDG_PICTURES_DIR=\"${HOME}/shots\"", "/home/me"),
            Some("/home/me/shots".to_owned())
        );
        // The home folder itself means "none".
        assert_eq!(xdg_pictures_dir("XDG_PICTURES_DIR=\"$HOME\"", "/home/me"), None);
        assert_eq!(xdg_pictures_dir("XDG_MUSIC_DIR=\"$HOME/Music\"", "/home/me"), None);
    }

    #[test]
    fn windows_data_and_cache_matrix() {
        let appdata = r"C:\Users\me\AppData\Roaming";
        let local = r"C:\Users\me\AppData\Local";
        let profile = r"C:\Users\me";
        let e = env_of(&[
            ("APPDATA", appdata),
            ("LOCALAPPDATA", local),
            ("USERPROFILE", profile),
        ]);
        assert_eq!(
            data_dir(Os::Windows, &e),
            PathBuf::from(appdata).join("Starsync")
        );
        assert_eq!(
            identity_path(Os::Windows, &e),
            PathBuf::from(appdata).join("Starsync").join("identity.txt")
        );
        assert_eq!(
            cache_dir(Os::Windows, &e),
            PathBuf::from(local).join("Starsync").join("cache")
        );
        assert_eq!(
            thumbnails_dir(Os::Windows, &e),
            PathBuf::from(local).join("Starsync").join("cache").join("thumbnails")
        );
        assert_eq!(
            pictures_dir(Os::Windows, &e, None),
            PathBuf::from(profile).join("Pictures")
        );
        assert_eq!(runtime_dir(Os::Windows, &e), None);
        assert_eq!(
            config_dir(Os::Windows, &e),
            PathBuf::from(appdata).join("Starsync"),
            "windows config dir is the data dir"
        );

        // APPDATA/LOCALAPPDATA missing: USERPROFILE fallbacks.
        let e = env_of(&[("USERPROFILE", profile)]);
        assert_eq!(
            data_dir(Os::Windows, &e),
            PathBuf::from(profile).join("AppData").join("Roaming").join("Starsync")
        );
        assert_eq!(
            cache_dir(Os::Windows, &e),
            PathBuf::from(profile).join("AppData").join("Local").join("Starsync").join("cache")
        );

        // Nothing set: deterministic relative fallbacks.
        let e = env_of(&[]);
        assert_eq!(data_dir(Os::Windows, &e), PathBuf::from("Starsync"));
        assert_eq!(cache_dir(Os::Windows, &e), PathBuf::from("Starsync").join("cache"));
        assert_eq!(pictures_dir(Os::Windows, &e, None), PathBuf::from("Pictures"));
    }

    #[test]
    fn lock_and_port_paths() {
        let dir = PathBuf::from("/data/starsync");
        assert_eq!(lock_path(&dir), PathBuf::from("/data/starsync/starsync.lock"));
        assert_eq!(port_path(&dir), PathBuf::from("/data/starsync/starsync.port"));
    }
}
