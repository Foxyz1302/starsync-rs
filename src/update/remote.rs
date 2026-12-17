//! Flutter's signed remote config and key handover (remote_config.dart,
//! distribution.dart) for the Starsync RS update stack.
//!
//! Flutter -> Starsync RS built-in mapping:
//! - `trustedKeys` -> `feed::PUBLIC_KEY` (`STARSYNC_UPDATE_PUBLIC_KEY`
//!   build-time pin override).
//! - `builtInConfigUrls` ->
//!   `https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates/starsync-config.json`.
//! - `builtInStableManifestUrls` ->
//!   `https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates/manifest.json`
//!   (starsync-rs schema 1, product "starsync-rs").
//! - `builtInDevManifestUrls` ->
//!   `https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates/manifest-dev.json`
//!   (the Rust publisher's prerelease manifest name, scripts/sign-update.py).
//!
//! The saved copy and handed-over keys use Flutter's file names
//! (`starsync-config.json`, `starsync-config.json.sig`, `starsync-keys.json`)
//! in the data directory. Address validation uses the app's HTTPS-only
//! `feed::https` rule instead of Flutter's http(s) `_isWebUrl`: plain HTTP
//! and addresses with credentials, a query or a fragment are dropped.

use super::{Result, feed};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub(crate) const CONFIG_FILE_NAME: &str = "starsync-config.json";
pub(crate) const CONFIG_KEYS_FILE_NAME: &str = "starsync-keys.json";
pub(crate) const CONFIG_URL: &str =
    "https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates/starsync-config.json";
pub(crate) const STABLE_MANIFEST_URL: &str =
    "https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates/manifest.json";
pub(crate) const DEV_MANIFEST_URL: &str =
    "https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates/manifest-dev.json";
const CONFIG_MAX_BYTES: usize = 64 * 1024;
const CONFIG_SIG_MAX_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConfigError {
    Format(&'static str),
    Refused {
        message: &'static str,
        detail: String,
    },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Format(message) => f.write_str(message),
            Self::Refused { message, detail } => write!(f, "{message} ({detail})"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteConfig {
    pub(crate) serial: u64,
    pub(crate) config_urls: Vec<String>,
    pub(crate) stable: Vec<String>,
    pub(crate) dev: Vec<String>,
    pub(crate) next_key: Option<String>,
}

fn web_urls(value: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(Value::Array(items)) = value {
        for item in items {
            if let Some(text) = item.as_str() {
                let text = text.trim();
                if feed::https(text) {
                    out.push(text.to_owned());
                }
            }
        }
    }
    out
}

impl RemoteConfig {
    pub(crate) fn built_in() -> Self {
        Self {
            serial: 0,
            config_urls: Vec::new(),
            stable: vec![STABLE_MANIFEST_URL.to_owned()],
            dev: vec![DEV_MANIFEST_URL.to_owned()],
            next_key: None,
        }
    }

    pub(crate) fn from_json(json: &Value) -> std::result::Result<Self, ConfigError> {
        let root = json
            .as_object()
            .ok_or(ConfigError::Format("config is not a JSON object"))?;
        if root.get("schema").and_then(Value::as_i64) != Some(1) {
            return Err(ConfigError::Format(
                "config schema does not match this build's schema 1",
            ));
        }
        let serial = root
            .get("serial")
            .and_then(Value::as_u64)
            .filter(|serial| *serial >= 1)
            .ok_or(ConfigError::Format(
                "config serial is not a positive integer",
            ))?;
        let updates = root
            .get("updates")
            .and_then(Value::as_object)
            .ok_or(ConfigError::Format("config has no updates"))?;
        let next_key = match root.get("nextKey") {
            None | Some(Value::Null) => None,
            Some(Value::String(key)) => {
                let key = key.trim();
                if feed::decode_public_key(key).is_none() {
                    return Err(ConfigError::Format("config nextKey is not a public key"));
                }
                Some(key.to_owned())
            }
            Some(_) => return Err(ConfigError::Format("config nextKey is not a public key")),
        };
        let config_urls = web_urls(root.get("configUrls"));
        let stable = web_urls(updates.get("stable"));
        if stable.is_empty() {
            return Err(ConfigError::Format("config has no stable addresses"));
        }
        let dev = web_urls(updates.get("dev"));
        if dev.is_empty() {
            return Err(ConfigError::Format("config has no dev addresses"));
        }
        Ok(Self {
            serial,
            config_urls,
            stable,
            dev,
            next_key,
        })
    }
}

pub(crate) struct RemoteConfigSource {
    dir: Option<PathBuf>,
    extra_url: Option<String>,
    built_in_keys: Vec<String>,
    built_in_urls: Vec<String>,
    current: RemoteConfig,
    keys: Vec<String>,
    loaded: bool,
}

impl RemoteConfigSource {
    pub(crate) fn new(
        dir: Option<PathBuf>,
        extra_url: Option<String>,
        built_in_keys: Vec<String>,
        built_in_urls: Vec<String>,
        built_in: RemoteConfig,
    ) -> Self {
        let current = built_in;
        let keys = built_in_keys.clone();
        Self {
            dir,
            extra_url,
            built_in_keys,
            built_in_urls,
            current,
            keys,
            loaded: false,
        }
    }

    pub(crate) fn with_defaults(dir: Option<PathBuf>, extra_url: Option<String>) -> Self {
        Self::new(
            dir,
            extra_url,
            vec![feed::PUBLIC_KEY.trim().to_owned()],
            vec![CONFIG_URL.to_owned()],
            RemoteConfig::built_in(),
        )
    }

    pub(crate) fn current(&self) -> &RemoteConfig {
        &self.current
    }

    pub(crate) fn keys(&self) -> &[String] {
        &self.keys
    }

    pub(crate) fn candidates(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let extra = self.extra_url.as_deref().unwrap_or("").trim().to_owned();
        if feed::https(&extra) && seen.insert(extra.clone()) {
            out.push(extra);
        }
        for url in self
            .current
            .config_urls
            .iter()
            .chain(self.built_in_urls.iter())
        {
            if seen.insert(url.clone()) {
                out.push(url.clone());
            }
        }
        out
    }

    pub(crate) fn load(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Some(dir) = self.dir.clone() else {
            return;
        };
        let keys_path = dir.join(CONFIG_KEYS_FILE_NAME);
        if keys_path.exists() {
            match load_saved_keys(&keys_path) {
                Ok(keys) => {
                    if !keys.is_empty() {
                        self.keys = keys;
                    }
                }
                Err(error) => eprintln!("starsync: config: saved keys ignored: {error}"),
            }
        }
        let file = dir.join(CONFIG_FILE_NAME);
        let sig_file = dir.join(format!("{CONFIG_FILE_NAME}.sig"));
        if !file.exists() || !sig_file.exists() {
            return;
        }
        match load_saved_config(&file, &sig_file, &self.keys) {
            Ok(config) => {
                if config.serial > self.current.serial {
                    self.current = config;
                }
            }
            Err(error) => eprintln!("starsync: config: saved config ignored: {error}"),
        }
    }

    pub(crate) fn refresh(&mut self) -> RemoteConfig {
        self.refresh_with(|url, limit| feed::fetch(url, limit))
    }

    pub(crate) fn refresh_with(
        &mut self,
        get: impl Fn(&str, usize) -> Result<Vec<u8>>,
    ) -> RemoteConfig {
        self.load();
        for url in self.candidates() {
            let Ok(body) = get(&url, CONFIG_MAX_BYTES) else {
                continue;
            };
            let sig = get(&format!("{url}.sig"), CONFIG_SIG_MAX_BYTES).ok();
            match self.accept_from(&body, sig.as_deref(), &url) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => match error {
                    ConfigError::Format(message) => {
                        eprintln!("starsync: config {url}: {message}")
                    }
                    ConfigError::Refused { .. } => {}
                },
            }
        }
        self.current.clone()
    }

    pub(crate) fn accept(
        &mut self,
        body: &[u8],
        sig: Option<&[u8]>,
    ) -> std::result::Result<bool, ConfigError> {
        self.accept_from(body, sig, "config")
    }

    pub(crate) fn accept_from(
        &mut self,
        body: &[u8],
        sig: Option<&[u8]>,
        from: &str,
    ) -> std::result::Result<bool, ConfigError> {
        let signer = sig.and_then(|sig| feed::verify_detached(body, sig, &self.keys));
        let Some(signer) = signer else {
            let reason = if sig.is_none() {
                "no signature"
            } else {
                "signature not good"
            };
            eprintln!("starsync: config from {from} refused: {reason}");
            return Err(ConfigError::Refused {
                message: "The config is not signed by Starsync's developer",
                detail: format!("{from}: {reason}"),
            });
        };
        let value: Value = serde_json::from_slice(body)
            .map_err(|_| ConfigError::Format("config is not a JSON object"))?;
        let config = RemoteConfig::from_json(&value)?;
        if config.serial <= self.current.serial {
            return Ok(false);
        }
        let signer_key = &self.keys[signer];
        let mut keys = if self.built_in_keys.iter().any(|key| key == signer_key) {
            self.keys.clone()
        } else {
            self.keys[signer..].to_vec()
        };
        if let Some(next) = &config.next_key {
            if !keys.iter().any(|key| key == next) {
                keys.push(next.clone());
            }
        }
        if let Err(error) = self.save(body, sig.expect("verified signature is present"), &keys) {
            eprintln!("starsync: config: saving the config: {error}");
        }
        self.current = config;
        self.keys = keys;
        Ok(true)
    }

    fn save(&self, body: &[u8], sig: &[u8], keys: &[String]) -> std::io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        fs::create_dir_all(dir)?;
        let keys_path = dir.join(CONFIG_KEYS_FILE_NAME);
        if keys == self.built_in_keys.as_slice() {
            if keys_path.exists() {
                fs::remove_file(&keys_path)?;
            }
        } else {
            let encoded = serde_json::to_vec(keys).map_err(std::io::Error::other)?;
            write_atomic(&keys_path, &encoded)?;
        }
        write_atomic(&dir.join(format!("{CONFIG_FILE_NAME}.sig")), sig)?;
        write_atomic(&dir.join(CONFIG_FILE_NAME), body)?;
        Ok(())
    }
}

fn load_saved_keys(path: &Path) -> std::result::Result<Vec<String>, String> {
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    let Value::Array(items) = value else {
        return Ok(Vec::new());
    };
    Ok(items
        .into_iter()
        .filter_map(|item| match item {
            Value::String(key) if feed::decode_public_key(&key).is_some() => Some(key),
            _ => None,
        })
        .collect())
}

fn load_saved_config(
    file: &Path,
    sig_file: &Path,
    keys: &[String],
) -> std::result::Result<RemoteConfig, ConfigError> {
    let body = fs::read(file).map_err(|_| ConfigError::Format("cannot read the saved config"))?;
    let sig =
        fs::read(sig_file).map_err(|_| ConfigError::Format("cannot read the saved signature"))?;
    if feed::verify_detached(&body, &sig, keys).is_none() {
        return Err(ConfigError::Format("its signature is not good"));
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| ConfigError::Format("config is not a JSON object"))?;
    RemoteConfig::from_json(&value)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests;
