// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/config.rs
//! Port of `packages/core/lib/src/config.dart`.
//!
//! [`AppConfig`] and [`JellyfinCredential`] mirror the Dart configuration
//! model: both parse from a primitive JSON/YAML-style map and serialize back
//! with [`to_map`](AppConfig::to_map). [`read_config_map_file`] reads a YAML
//! file, or JSON when the path ends in `.json`, without echoing file contents
//! in parse errors (the file may hold a token).
//!
//! `to_map` deliberately contains secrets (`secret`, `hostKey`, Jellyfin
//! `token`) because it is the representation passed between the app and its
//! hosted server isolate, matching Dart's `AppConfig.toMap()`. Do not log it:
//! `Display`/`Debug` and [`to_redacted_map`](AppConfig::to_redacted_map)
//! redact secrets.
//!
//! `serve`'s map carries two extra keys next to the [`AppConfig`] keys:
//! `loopbackOnly` and `logDir`. `AppConfig::from_map` ignores unknown keys,
//! and [`ServeOptions::from_map`] extracts those two.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::errors::ConfigException;
use crate::jellyfin::client_info::JellyfinClientInfo;

/// Primitive string-keyed map used for config files and `to_map` output.
pub type ConfigMap = Map<String, Value>;

const DEFAULT_PORT: u16 = 8080;
const DEFAULT_NAME: &str = "server";
const DEFAULT_LOG_LEVEL: &str = "INFO";

/// Returns `""` for an empty secret and `"***"` otherwise.
fn redact(value: &str) -> &str {
    if value.is_empty() { "" } else { "***" }
}

/// A Jellyfin login the server uses to relay the current Jellyfin media to
/// viewers without their own access (`GET /j/...`). Primitives only (it is
/// part of [`AppConfig::to_map`]). `client`, `device`, `device_id` and
/// `version` must be the ones `token` was issued with: Jellyfin overwrites a
/// token's stored device fields with whatever the request header says.
#[derive(Clone, PartialEq, Eq)]
pub struct JellyfinCredential {
    /// Server base URL, no trailing slash needed.
    pub base_url: String,
    /// The server's `ServerId`; only refs with this id are relayed. Empty:
    /// the server looks it up at start (`/System/Info/Public`).
    pub server_id: String,
    pub token: String,
    pub client: String,
    pub device: String,
    pub device_id: String,
    pub version: String,
}

impl JellyfinCredential {
    /// Builds a credential from the six required fields; `server_id` is
    /// empty (the Dart constructor's default for `serverId`).
    pub fn new(
        base_url: impl Into<String>,
        token: impl Into<String>,
        client: impl Into<String>,
        device: impl Into<String>,
        device_id: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            server_id: String::new(),
            token: token.into(),
            client: client.into(),
            device: device.into(),
            device_id: device_id.into(),
            version: version.into(),
        }
    }

    /// Returns a copy with `server_id` set (`withServerId` in Dart).
    pub fn with_server_id(&self, id: impl Into<String>) -> Self {
        let mut next = self.clone();
        next.server_id = id.into();
        next
    }

    /// The client-identification fields Jellyfin needs in its
    /// `Authorization` header (`clientInfo` in Dart).
    pub fn client_info(&self) -> JellyfinClientInfo {
        JellyfinClientInfo {
            client: self.client.clone(),
            device: self.device.clone(),
            device_id: self.device_id.clone(),
            version: self.version.clone(),
        }
    }

    /// `None` when `value` is absent or JSON `null`; a [`ConfigException`]
    /// without the values (the map holds a token) when it is not a usable
    /// credential.
    pub fn from_value(value: Option<&Value>) -> Result<Option<Self>, ConfigException> {
        let Some(value) = value else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        let Some(map) = value.as_object() else {
            return Err(ConfigException::new("jellyfin must be a map"));
        };
        Self::from_map(map).map(Some)
    }

    /// Parses a credential map. All fields are trimmed; `serverId` is
    /// optional and defaults to `""` when missing or null.
    pub fn from_map(map: &ConfigMap) -> Result<Self, ConfigException> {
        let base_url = credential_field(map, "baseUrl", true)?;
        let server_id = credential_field(map, "serverId", false)?;
        let token = credential_field(map, "token", true)?;
        let client = credential_field(map, "client", true)?;
        let device = credential_field(map, "device", true)?;
        let device_id = credential_field(map, "deviceId", true)?;
        let version = credential_field(map, "version", true)?;
        Ok(Self {
            base_url,
            server_id,
            token,
            client,
            device,
            device_id,
            version,
        })
    }

    /// Primitive map with the exact Dart keys (`baseUrl`, `serverId`,
    /// `token`, `client`, `device`, `deviceId`, `version`). Contains the
    /// token; do not log it.
    pub fn to_map(&self) -> ConfigMap {
        let mut map = ConfigMap::new();
        map.insert("baseUrl".to_string(), Value::String(self.base_url.clone()));
        map.insert(
            "serverId".to_string(),
            Value::String(self.server_id.clone()),
        );
        map.insert("token".to_string(), Value::String(self.token.clone()));
        map.insert("client".to_string(), Value::String(self.client.clone()));
        map.insert("device".to_string(), Value::String(self.device.clone()));
        map.insert(
            "deviceId".to_string(),
            Value::String(self.device_id.clone()),
        );
        map.insert("version".to_string(), Value::String(self.version.clone()));
        map
    }

    /// Like [`to_map`](Self::to_map), with a non-empty `token` replaced by
    /// `"***"`. Safe to log or attach to diagnostics.
    pub fn to_redacted_map(&self) -> ConfigMap {
        let mut map = self.to_map();
        map.insert(
            "token".to_string(),
            Value::String(redact(&self.token).to_string()),
        );
        map
    }

    /// Loads a credential from a YAML file, or JSON by `.json` extension,
    /// holding just these keys: the dedicated server's `--jellyfin` flag,
    /// keeping the token off the command line.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self, ConfigException> {
        let map = read_config_map_file(path)?;
        Self::from_map(&map)
    }
}

/// Never prints the token (`JellyfinCredential(...)` in Dart).
impl fmt::Display for JellyfinCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "JellyfinCredential({}, serverId: {})",
            self.base_url, self.server_id
        )
    }
}

impl fmt::Debug for JellyfinCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JellyfinCredential")
            .field("base_url", &self.base_url)
            .field("server_id", &self.server_id)
            .field("token", &redact(&self.token))
            .field("client", &self.client)
            .field("device", &self.device)
            .field("device_id", &self.device_id)
            .field("version", &self.version)
            .finish()
    }
}

fn credential_field(map: &ConfigMap, key: &str, required: bool) -> Result<String, ConfigException> {
    let error = || ConfigException::new(format!("jellyfin.{key} must be a non-empty string"));
    let Some(value) = map.get(key) else {
        return if required {
            Err(error())
        } else {
            Ok(String::new())
        };
    };
    if value.is_null() {
        return if required {
            Err(error())
        } else {
            Ok(String::new())
        };
    }
    let Value::String(text) = value else {
        return Err(error());
    };
    let trimmed = text.trim();
    if required && trimmed.is_empty() {
        return Err(error());
    }
    Ok(trimmed.to_string())
}

/// Server configuration (`AppConfig` in Dart).
#[derive(Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub port: u16,
    pub secret: String,
    pub name: String,
    pub media_path: String,
    pub log_level: String,
    /// Optional explicit host for file-media URLs; empty means use the host
    /// the client dialled.
    pub anime_flow: String,
    pub advertise_host: String,
    /// Secret the hosting app's own client sends in hello to be marked host
    /// (`members[].host`). Empty means no member is the host (dedicated
    /// server).
    pub host_key: String,
    /// Optional login for relaying Jellyfin media to guests; `None` = no
    /// relay.
    pub jellyfin: Option<JellyfinCredential>,
    /// "The server fetches it" reads web pages (YouTube, Twitter/X, ...)
    /// through its own yt-dlp, downloaded on first use.
    pub yt_dlp: bool,
    /// Where that yt-dlp lives (writable); empty: a `yt-dlp` folder next to
    /// the server binary, else `~/.cache/watch-together/yt-dlp`.
    pub yt_dlp_dir: String,
    /// Dedicated server: a cookies.txt or browser-extension JSON export
    /// copied (converted) into `yt_dlp_dir` at start, so yt-dlp is logged in
    /// (see `YtDlpCookies`); empty: no cookies.
    pub yt_dlp_cookies: String,
}

impl AppConfig {
    /// Creates a config from the three required fields; the rest take the
    /// Dart constructor defaults.
    pub fn new(port: u16, secret: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            port,
            secret: secret.into(),
            name: name.into(),
            ..Self::defaults()
        }
    }

    /// Defaults: port 8080, empty secret (open server), name `server`,
    /// `INFO` log level, yt-dlp on, no media, host key or Jellyfin login.
    pub fn defaults() -> Self {
        Self {
            anime_flow: Default::default(),
            port: DEFAULT_PORT,
            secret: String::new(),
            name: DEFAULT_NAME.to_string(),
            media_path: String::new(),
            log_level: DEFAULT_LOG_LEVEL.to_string(),
            advertise_host: String::new(),
            host_key: String::new(),
            jellyfin: None,
            yt_dlp: true,
            yt_dlp_dir: String::new(),
            yt_dlp_cookies: String::new(),
        }
    }

    /// Parses an `AppConfig` from a primitive map (the exact keys:
    /// `port`, `secret`, `name`, `mediaPath`, `logLevel`, `advertiseHost`,
    /// `hostKey`, `jellyfin`, `ytDlp`, `ytDlpDir`, `ytDlpCookies`).
    ///
    /// Missing or null keys take their defaults. Unknown keys (`loopbackOnly`,
    /// `logDir`, ...) are ignored. Wrong types and an out-of-range port throw
    /// [`ConfigException`] starting with `invalid config map: `; errors from
    /// the nested `jellyfin` map are kept verbatim and never include values.
    pub fn from_map(map: &ConfigMap) -> Result<Self, ConfigException> {
        let port = parse_port_value(map.get("port"))?;
        let secret = string_field(map, "secret", "")?;
        let name = string_field(map, "name", DEFAULT_NAME)?;
        let media_path = string_field(map, "mediaPath", "")?;
        let log_level = string_field(map, "logLevel", DEFAULT_LOG_LEVEL)?;
        let anime_flow = string_field(map, "animeFlow", "")?
            .trim()
            .trim_end_matches('/')
            .to_owned();
        if !anime_flow.is_empty()
            && !matches!(url::Url::parse(&anime_flow),Ok(u) if matches!(u.scheme(),"https"|"http") && u.host_str().is_some())
        {
            return Err(ConfigException::new(format!(
                "animeFlow must be an http(s) address, got {anime_flow}"
            )));
        }
        let advertise_host = string_field(map, "advertiseHost", "")?;
        let host_key = string_field(map, "hostKey", "")?;
        let jellyfin = JellyfinCredential::from_value(map.get("jellyfin"))?;
        let yt_dlp = bool_field(map, "ytDlp", true)?;
        let yt_dlp_dir = string_field(map, "ytDlpDir", "")?;
        let yt_dlp_cookies = string_field(map, "ytDlpCookies", "")?;
        Ok(Self {
            port,
            secret,
            name,
            media_path,
            log_level,
            anime_flow,
            advertise_host,
            host_key,
            jellyfin,
            yt_dlp,
            yt_dlp_dir,
            yt_dlp_cookies,
        })
    }

    /// Primitive map with the exact Dart keys. `jellyfin` is present only
    /// when configured. Contains `secret`, `hostKey` and a Jellyfin token;
    /// do not log it (use [`to_redacted_map`](Self::to_redacted_map)).
    pub fn to_map(&self) -> ConfigMap {
        let mut map = ConfigMap::new();
        if !self.anime_flow.is_empty() {
            map.insert("animeFlow".into(), self.anime_flow.clone().into());
        }
        map.insert("port".to_string(), Value::from(self.port));
        map.insert("secret".to_string(), Value::String(self.secret.clone()));
        map.insert("name".to_string(), Value::String(self.name.clone()));
        map.insert(
            "mediaPath".to_string(),
            Value::String(self.media_path.clone()),
        );
        map.insert(
            "logLevel".to_string(),
            Value::String(self.log_level.clone()),
        );
        map.insert(
            "advertiseHost".to_string(),
            Value::String(self.advertise_host.clone()),
        );
        map.insert("hostKey".to_string(), Value::String(self.host_key.clone()));
        if let Some(jellyfin) = &self.jellyfin {
            map.insert("jellyfin".to_string(), Value::Object(jellyfin.to_map()));
        }
        map.insert("ytDlp".to_string(), Value::Bool(self.yt_dlp));
        map.insert(
            "ytDlpDir".to_string(),
            Value::String(self.yt_dlp_dir.clone()),
        );
        map.insert(
            "ytDlpCookies".to_string(),
            Value::String(self.yt_dlp_cookies.clone()),
        );
        map
    }

    /// Like [`to_map`](Self::to_map) with non-empty `secret`, `hostKey` and
    /// Jellyfin `token` values replaced by `"***"`. Safe to log or attach to
    /// diagnostics.
    pub fn to_redacted_map(&self) -> ConfigMap {
        let mut map = self.to_map();
        map.insert(
            "secret".to_string(),
            Value::String(redact(&self.secret).to_string()),
        );
        map.insert(
            "hostKey".to_string(),
            Value::String(redact(&self.host_key).to_string()),
        );
        if let Some(jellyfin) = &self.jellyfin {
            map.insert(
                "jellyfin".to_string(),
                Value::Object(jellyfin.to_redacted_map()),
            );
        }
        map
    }

    /// Reads a YAML file, or JSON by `.json` extension, and parses it.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self, ConfigException> {
        let map = read_config_map_file(path)?;
        Self::from_map(&map)
    }

    /// Default config path: `$HOME` (or `%USERPROFILE%`, else `.`) joined
    /// with `.config/<appName>/config.yaml` (`defaultPath` in Dart).
    pub fn default_path(app_name: &str) -> PathBuf {
        default_path(app_name)
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self::defaults()
    }
}

/// Safe summary without secrets; Dart has no custom `toString` for
/// `AppConfig`.
impl fmt::Display for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AppConfig(port: {}, name: {})", self.port, self.name)
    }
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("port", &self.port)
            .field("secret", &redact(&self.secret))
            .field("name", &self.name)
            .field("media_path", &self.media_path)
            .field("log_level", &self.log_level)
            .field("advertise_host", &self.advertise_host)
            .field("host_key", &redact(&self.host_key))
            .field("jellyfin", &self.jellyfin)
            .field("yt_dlp", &self.yt_dlp)
            .field("yt_dlp_dir", &self.yt_dlp_dir)
            .field("yt_dlp_cookies", &self.yt_dlp_cookies)
            .finish()
    }
}

/// Extra keys `serve` accepts next to the [`AppConfig`] keys in its map.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServeOptions {
    /// `'loopbackOnly': true` binds 127.0.0.1 only (the hosting app's own
    /// server).
    pub loopback_only: bool,
    /// `'logDir'`: folder for the session log; empty/non-string means none.
    pub log_dir: Option<String>,
}

impl ServeOptions {
    /// Reads `loopbackOnly` and `logDir` from a `serve` map. Non-boolean
    /// `loopbackOnly` values are false; non-string or empty `logDir` is
    /// `None` (matching Dart's `config['loopbackOnly'] == true` and
    /// `logDir is String && logDir.isNotEmpty`).
    pub fn from_map(map: &ConfigMap) -> Self {
        let loopback_only = matches!(map.get("loopbackOnly"), Some(Value::Bool(true)));
        let log_dir = match map.get("logDir") {
            Some(Value::String(dir)) if !dir.is_empty() => Some(dir.clone()),
            _ => None,
        };
        Self {
            loopback_only,
            log_dir,
        }
    }
}

fn string_field(map: &ConfigMap, key: &str, default: &str) -> Result<String, ConfigException> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default.to_string()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ConfigException::new(format!(
            "invalid config map: {key} must be a string"
        ))),
    }
}

fn bool_field(map: &ConfigMap, key: &str, default: bool) -> Result<bool, ConfigException> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ConfigException::new(format!(
            "invalid config map: {key} must be a bool"
        ))),
    }
}

fn parse_port_value(value: Option<&Value>) -> Result<u16, ConfigException> {
    let Some(value) = value else {
        return Ok(DEFAULT_PORT);
    };
    let invalid_range =
        || ConfigException::new("invalid config map: port must be between 0 and 65535");
    match value {
        Value::Null => Ok(DEFAULT_PORT),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                return u16::try_from(integer).map_err(|_| invalid_range());
            }
            if let Some(unsigned) = number.as_u64() {
                return u16::try_from(unsigned).map_err(|_| invalid_range());
            }
            let Some(float) = number.as_f64() else {
                return Err(ConfigException::new(
                    "invalid config map: port must be a number",
                ));
            };
            if !float.is_finite() {
                return Err(ConfigException::new(
                    "invalid config map: port must be finite",
                ));
            }
            let truncated = float.trunc();
            if !(0.0..=65535.0).contains(&truncated) {
                return Err(invalid_range());
            }
            Ok(truncated as u16)
        }
        _ => Err(ConfigException::new(
            "invalid config map: port must be a number",
        )),
    }
}

/// Parses the dedicated server's `--port` flag value (0..=65535). Errors use
/// the Dart message `bad --port: <value>`.
pub fn parse_port_flag(value: &str) -> Result<u16, ConfigException> {
    match value.parse::<i64>() {
        Ok(port) if (0..=65535).contains(&port) => Ok(port as u16),
        _ => Err(ConfigException::new(format!("bad --port: {value}"))),
    }
}

/// Default config path for `app_name`: `$HOME` (or `%USERPROFILE%`, else
/// `.`) joined with `.config/<app_name>/config.yaml`.
pub fn default_path(app_name: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config").join(app_name).join("config.yaml")
}

/// [`default_path`] with an explicit home directory (for tests and callers
/// that already know it).
pub fn default_path_from(home: &str, app_name: &str) -> PathBuf {
    Path::new(home)
        .join(".config")
        .join(app_name)
        .join("config.yaml")
}

/// Reads a YAML, or JSON by `.json` extension, file whose root is a map.
/// Parse errors are reported without the source excerpt: the file may hold a
/// token.
pub fn read_config_map_file(path: impl AsRef<Path>) -> Result<ConfigMap, ConfigException> {
    let path = path.as_ref();
    let display = path.display();
    if !path.exists() {
        return Err(ConfigException::new(format!(
            "config file not found: {display}"
        )));
    }
    let text = fs::read_to_string(path)
        .map_err(|e| ConfigException::new(format!("failed to read {display}: {e}")))?;
    if path.to_string_lossy().ends_with(".json") {
        let root: Value = serde_json::from_str(&text)
            .map_err(|e| ConfigException::new(format!("failed to parse {display}: {e}")))?;
        let Value::Object(map) = root else {
            return Err(ConfigException::new("root must be a map"));
        };
        return Ok(map);
    }
    let root: serde_yaml::Value = serde_yaml::from_str(&text)
        .map_err(|e| ConfigException::new(format!("failed to parse {display}: {e}")))?;
    let root = yaml_value_to_json(&root)
        .map_err(|reason| ConfigException::new(format!("failed to parse {display}: {reason}")))?;
    let Value::Object(map) = root else {
        return Err(ConfigException::new("root must be a map"));
    };
    Ok(map)
}

fn yaml_key_to_string(key: &serde_yaml::Value) -> String {
    match key {
        serde_yaml::Value::Null => "null".to_string(),
        serde_yaml::Value::Bool(value) => value.to_string(),
        serde_yaml::Value::Number(value) => value.to_string(),
        serde_yaml::Value::String(value) => value.clone(),
        other => serde_yaml::to_string(other)
            .map(|text| text.trim().to_string())
            .unwrap_or_default(),
    }
}

fn yaml_value_to_json(value: &serde_yaml::Value) -> Result<Value, &'static str> {
    match value {
        serde_yaml::Value::Null => Ok(Value::Null),
        serde_yaml::Value::Bool(value) => Ok(Value::Bool(*value)),
        serde_yaml::Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Ok(Value::from(integer))
            } else if let Some(unsigned) = number.as_u64() {
                Ok(Value::from(unsigned))
            } else if let Some(float) = number.as_f64() {
                serde_json::Number::from_f64(float)
                    .map(Value::Number)
                    .ok_or("non-finite number")
            } else {
                Err("invalid number")
            }
        }
        serde_yaml::Value::String(value) => Ok(Value::String(value.clone())),
        serde_yaml::Value::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(yaml_value_to_json(item)?);
            }
            Ok(Value::Array(out))
        }
        serde_yaml::Value::Mapping(mapping) => {
            let mut out = ConfigMap::new();
            for (key, value) in mapping {
                out.insert(yaml_key_to_string(key), yaml_value_to_json(value)?);
            }
            Ok(Value::Object(out))
        }
        serde_yaml::Value::Tagged(tagged) => yaml_value_to_json(&tagged.value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(value: Value) -> ConfigMap {
        match value {
            Value::Object(map) => map,
            other => panic!("expected an object, got {other}"),
        }
    }

    fn get<'a>(map: &'a ConfigMap, key: &str) -> &'a Value {
        map.get(key)
            .unwrap_or_else(|| panic!("missing key {key} in {map:?}"))
    }

    fn sample_credential() -> JellyfinCredential {
        JellyfinCredential {
            base_url: "http://jf.local:8096".to_string(),
            server_id: "abc123".to_string(),
            token: "SECRET-TOKEN".to_string(),
            client: "Watch Together".to_string(),
            device: "host-pc".to_string(),
            device_id: "dev-1".to_string(),
            version: "1.2.3".to_string(),
        }
    }

    #[test]
    fn defaults_match_dart() {
        let config = AppConfig::defaults();
        assert_eq!(config.port, 8080);
        assert_eq!(config.secret, "", "empty password = open server");
        assert_eq!(config.name, "server");
        assert_eq!(config.media_path, "");
        assert_eq!(config.log_level, "INFO");
        assert_eq!(config.advertise_host, "");
        assert_eq!(config.host_key, "");
        assert!(config.jellyfin.is_none());
        assert!(config.yt_dlp);
        assert_eq!(config.yt_dlp_dir, "");
        assert_eq!(config.yt_dlp_cookies, "");
        assert_eq!(AppConfig::default(), config);
        assert_eq!(
            AppConfig::new(1234, "s", "n"),
            AppConfig {
                port: 1234,
                secret: "s".to_string(),
                name: "n".to_string(),
                ..AppConfig::defaults()
            }
        );
    }

    #[test]
    fn from_map_empty_or_nulls_uses_defaults() {
        assert_eq!(
            AppConfig::from_map(&ConfigMap::new()).unwrap(),
            AppConfig::defaults()
        );
        let map = obj(json!({
            "port": null,
            "secret": null,
            "name": null,
            "mediaPath": null,
            "logLevel": null,
            "advertiseHost": null,
            "hostKey": null,
            "jellyfin": null,
            "ytDlp": null,
            "ytDlpDir": null,
            "ytDlpCookies": null,
        }));
        let config = AppConfig::from_map(&map).unwrap();
        assert_eq!(config, AppConfig::defaults());
        assert!(config.jellyfin.is_none());
    }

    #[test]
    fn round_trips_through_map() {
        let config = AppConfig {
            anime_flow: Default::default(),
            port: 1234,
            secret: "s".to_string(),
            name: "n".to_string(),
            media_path: "m".to_string(),
            log_level: "DEBUG".to_string(),
            advertise_host: "1.2.3.4".to_string(),
            host_key: "hk".to_string(),
            jellyfin: Some(sample_credential()),
            yt_dlp: false,
            yt_dlp_dir: "/tmp/yt-dlp".to_string(),
            yt_dlp_cookies: "/tmp/cookies.txt".to_string(),
        };
        let map = config.to_map();
        assert_eq!(map.len(), 11);
        assert_eq!(get(&map, "port"), &json!(1234));
        assert_eq!(get(&map, "secret"), &json!("s"));
        assert_eq!(get(&map, "name"), &json!("n"));
        assert_eq!(get(&map, "mediaPath"), &json!("m"));
        assert_eq!(get(&map, "logLevel"), &json!("DEBUG"));
        assert_eq!(get(&map, "advertiseHost"), &json!("1.2.3.4"));
        assert_eq!(get(&map, "hostKey"), &json!("hk"));
        assert_eq!(get(&map, "ytDlp"), &json!(false));
        assert_eq!(get(&map, "ytDlpDir"), &json!("/tmp/yt-dlp"));
        assert_eq!(get(&map, "ytDlpCookies"), &json!("/tmp/cookies.txt"));
        assert!(map.contains_key("jellyfin"));
        assert_eq!(AppConfig::from_map(&map).unwrap(), config);
    }

    #[test]
    fn jellyfin_key_is_absent_when_unset_and_round_trips_when_set() {
        let no_jf = AppConfig::new(1, "", "n").to_map();
        assert!(!no_jf.contains_key("jellyfin"));
        assert!(AppConfig::from_map(&no_jf).unwrap().jellyfin.is_none());

        let credential = sample_credential();
        let config = AppConfig {
            port: 1,
            secret: String::new(),
            name: "n".to_string(),
            jellyfin: Some(credential.clone()),
            ..AppConfig::defaults()
        };
        let map = config.to_map();
        assert_eq!(
            get(&map, "jellyfin"),
            &json!({
                "baseUrl": "http://jf.local:8096",
                "serverId": "abc123",
                "token": "SECRET-TOKEN",
                "client": "Watch Together",
                "device": "host-pc",
                "deviceId": "dev-1",
                "version": "1.2.3",
            })
        );

        let wire = serde_json::to_string(&Value::Object(map)).unwrap();
        let wire: Value = serde_json::from_str(&wire).unwrap();
        let back = AppConfig::from_map(wire.as_object().unwrap()).unwrap();
        let back_cred = back.jellyfin.unwrap();
        assert_eq!(back_cred.to_map(), credential.to_map());
        assert_eq!(back_cred, credential);
    }

    #[test]
    fn ignores_unknown_keys_and_serve_map_extras() {
        let map = obj(json!({
            "port": 5,
            "loopbackOnly": true,
            "logDir": "/tmp/logs",
            "extra": {"a": 1},
        }));
        let config = AppConfig::from_map(&map).unwrap();
        assert_eq!(config.port, 5);
        let out = config.to_map();
        assert!(!out.contains_key("loopbackOnly"));
        assert!(!out.contains_key("logDir"));
        assert!(!out.contains_key("extra"));

        let options = ServeOptions::from_map(&map);
        assert!(options.loopback_only);
        assert_eq!(options.log_dir.as_deref(), Some("/tmp/logs"));
    }

    #[test]
    fn serve_options_match_dart_coercions() {
        assert_eq!(
            ServeOptions::from_map(&ConfigMap::new()),
            ServeOptions::default()
        );
        let options = ServeOptions::from_map(&obj(json!({
            "loopbackOnly": "true",
            "logDir": "",
        })));
        assert!(!options.loopback_only);
        assert_eq!(options.log_dir, None);

        let options = ServeOptions::from_map(&obj(json!({
            "loopbackOnly": false,
            "logDir": 5,
        })));
        assert!(!options.loopback_only);
        assert_eq!(options.log_dir, None);

        let options = ServeOptions::from_map(&obj(json!({
            "loopbackOnly": 1,
            "logDir": ["x"],
        })));
        assert!(!options.loopback_only);
        assert_eq!(options.log_dir, None);
    }

    #[test]
    fn serve_round_trip_keeps_options_out_of_app_config() {
        let config = AppConfig {
            port: 42,
            secret: "pw".to_string(),
            name: "own".to_string(),
            host_key: "HK".to_string(),
            ..AppConfig::defaults()
        };
        let mut serve_map = config.to_map();
        serve_map.insert("loopbackOnly".to_string(), json!(true));
        serve_map.insert("logDir".to_string(), json!("/tmp/session"));
        assert_eq!(AppConfig::from_map(&serve_map).unwrap(), config);
        let options = ServeOptions::from_map(&serve_map);
        assert!(options.loopback_only);
        assert_eq!(options.log_dir.as_deref(), Some("/tmp/session"));
    }

    #[test]
    fn port_parsing_matches_dart_number_coercion_and_validates_range() {
        let parse =
            |port: Value| AppConfig::from_map(&obj(json!({ "port": port }))).map(|c| c.port);

        assert_eq!(parse(json!(8080)).unwrap(), 8080);
        assert_eq!(parse(json!(0)).unwrap(), 0);
        assert_eq!(parse(json!(65535)).unwrap(), 65535);
        assert_eq!(parse(json!(1234.9)).unwrap(), 1234, "toInt truncates");
        assert_eq!(
            parse(json!(-0.5)).unwrap(),
            0,
            "toInt truncates toward zero"
        );

        assert_eq!(
            parse(json!(-1)).unwrap_err().message,
            "invalid config map: port must be between 0 and 65535"
        );
        assert_eq!(
            parse(json!(65536)).unwrap_err().message,
            "invalid config map: port must be between 0 and 65535"
        );
        assert_eq!(
            parse(json!(1e30)).unwrap_err().message,
            "invalid config map: port must be between 0 and 65535"
        );
        assert_eq!(
            parse(json!("8080")).unwrap_err().message,
            "invalid config map: port must be a number"
        );
        assert_eq!(
            parse(json!(true)).unwrap_err().message,
            "invalid config map: port must be a number"
        );
    }

    #[test]
    fn wrong_field_types_are_rejected_with_invalid_config_map() {
        let cases = [
            (
                json!({"secret": 1}),
                "invalid config map: secret must be a string",
            ),
            (
                json!({"name": true}),
                "invalid config map: name must be a string",
            ),
            (
                json!({"mediaPath": []}),
                "invalid config map: mediaPath must be a string",
            ),
            (
                json!({"logLevel": 5}),
                "invalid config map: logLevel must be a string",
            ),
            (
                json!({"advertiseHost": {}}),
                "invalid config map: advertiseHost must be a string",
            ),
            (
                json!({"hostKey": 1}),
                "invalid config map: hostKey must be a string",
            ),
            (
                json!({"ytDlp": "true"}),
                "invalid config map: ytDlp must be a bool",
            ),
            (
                json!({"ytDlp": 1}),
                "invalid config map: ytDlp must be a bool",
            ),
            (
                json!({"ytDlpDir": 2}),
                "invalid config map: ytDlpDir must be a string",
            ),
            (
                json!({"ytDlpCookies": 2}),
                "invalid config map: ytDlpCookies must be a string",
            ),
        ];
        for (value, expected) in cases {
            let err = AppConfig::from_map(&obj(value)).unwrap_err();
            assert_eq!(err.message, expected);
        }
    }

    #[test]
    fn string_fields_are_preserved_without_trimming() {
        let config = AppConfig::from_map(&obj(json!({
            "secret": " pw ",
            "name": " name ",
            "mediaPath": " path ",
        })))
        .unwrap();
        assert_eq!(config.secret, " pw ");
        assert_eq!(config.name, " name ");
        assert_eq!(config.media_path, " path ");
    }

    #[test]
    fn yt_dlp_flag_is_false_only_when_explicitly_false() {
        assert!(
            !AppConfig::from_map(&obj(json!({"ytDlp": false})))
                .unwrap()
                .yt_dlp
        );
        assert!(
            AppConfig::from_map(&obj(json!({"ytDlp": true})))
                .unwrap()
                .yt_dlp
        );
        assert!(AppConfig::from_map(&ConfigMap::new()).unwrap().yt_dlp);
    }

    #[test]
    fn jellyfin_credential_map_is_exact_and_round_trips() {
        let credential = sample_credential();
        let map = credential.to_map();
        assert_eq!(map.len(), 7);
        assert_eq!(get(&map, "baseUrl"), &json!("http://jf.local:8096"));
        assert_eq!(get(&map, "serverId"), &json!("abc123"));
        assert_eq!(get(&map, "token"), &json!("SECRET-TOKEN"));
        assert_eq!(get(&map, "client"), &json!("Watch Together"));
        assert_eq!(get(&map, "device"), &json!("host-pc"));
        assert_eq!(get(&map, "deviceId"), &json!("dev-1"));
        assert_eq!(get(&map, "version"), &json!("1.2.3"));
        assert_eq!(JellyfinCredential::from_map(&map).unwrap(), credential);
    }

    #[test]
    fn jellyfin_credential_missing_server_id_defaults_to_empty() {
        let mut map = sample_credential().to_map();
        map.remove("serverId");
        assert_eq!(JellyfinCredential::from_map(&map).unwrap().server_id, "");

        let mut map = sample_credential().to_map();
        map.insert("serverId".to_string(), Value::Null);
        assert_eq!(JellyfinCredential::from_map(&map).unwrap().server_id, "");
    }

    #[test]
    fn jellyfin_credential_trims_all_fields() {
        let map = obj(json!({
            "baseUrl": "  http://jf.local:8096  ",
            "serverId": " abc ",
            "token": " tok ",
            "client": " c ",
            "device": " d ",
            "deviceId": " i ",
            "version": " v ",
        }));
        let credential = JellyfinCredential::from_map(&map).unwrap();
        assert_eq!(credential.base_url, "http://jf.local:8096");
        assert_eq!(credential.server_id, "abc");
        assert_eq!(credential.token, "tok");
        assert_eq!(credential.client, "c");
        assert_eq!(credential.device, "d");
        assert_eq!(credential.device_id, "i");
        assert_eq!(credential.version, "v");
    }

    #[test]
    fn jellyfin_credential_missing_or_bad_fields_fail_without_echoing_values() {
        let credential = sample_credential();
        for key in [
            "baseUrl", "token", "client", "device", "deviceId", "version",
        ] {
            let mut map = credential.to_map();
            map.remove(key);
            let err = JellyfinCredential::from_map(&map).unwrap_err();
            assert_eq!(
                err.message,
                format!("jellyfin.{key} must be a non-empty string")
            );
            assert!(!err.message.contains("SECRET"));
        }

        for key in [
            "baseUrl", "token", "client", "device", "deviceId", "version",
        ] {
            let mut map = credential.to_map();
            map.insert(key.to_string(), json!("   "));
            let err = JellyfinCredential::from_map(&map).unwrap_err();
            assert_eq!(
                err.message,
                format!("jellyfin.{key} must be a non-empty string")
            );
        }

        let mut map = credential.to_map();
        map.insert("deviceId".to_string(), json!(5));
        assert_eq!(
            JellyfinCredential::from_map(&map).unwrap_err().message,
            "jellyfin.deviceId must be a non-empty string"
        );

        let mut map = credential.to_map();
        map.insert("serverId".to_string(), json!(5));
        assert_eq!(
            JellyfinCredential::from_map(&map).unwrap_err().message,
            "jellyfin.serverId must be a non-empty string"
        );

        let mut map = credential.to_map();
        map.insert("serverId".to_string(), json!(""));
        assert_eq!(JellyfinCredential::from_map(&map).unwrap().server_id, "");

        let mut bad = credential.to_map();
        bad.remove("device");
        let err = AppConfig::from_map(&obj(json!({ "jellyfin": Value::Object(bad) }))).unwrap_err();
        assert_eq!(err.message, "jellyfin.device must be a non-empty string");
        assert!(!err.message.contains("SECRET"));
        assert!(!err.to_string().contains("SECRET"));
    }

    #[test]
    fn jellyfin_from_value_matches_dart_nullability() {
        assert!(JellyfinCredential::from_value(None).unwrap().is_none());
        assert!(
            JellyfinCredential::from_value(Some(&Value::Null))
                .unwrap()
                .is_none()
        );

        let value = json!({
            "baseUrl": "http://x",
            "token": "t",
            "client": "c",
            "device": "d",
            "deviceId": "i",
            "version": "v",
        });
        let credential = JellyfinCredential::from_value(Some(&value))
            .unwrap()
            .unwrap();
        assert_eq!(credential.server_id, "");
        assert_eq!(credential.base_url, "http://x");

        for bad in [json!("x"), json!([]), json!(1), json!(true)] {
            let err = JellyfinCredential::from_value(Some(&bad)).unwrap_err();
            assert_eq!(err.message, "jellyfin must be a map");
            let err = AppConfig::from_map(&obj(json!({ "jellyfin": bad }))).unwrap_err();
            assert_eq!(err.message, "jellyfin must be a map");
        }
    }

    #[test]
    fn constructor_with_server_id_and_client_info() {
        let credential =
            JellyfinCredential::new("http://jf", "tok", "Watch Together", "pc", "dev", "1.2.3");
        assert_eq!(credential.base_url, "http://jf");
        assert_eq!(credential.server_id, "");
        assert_eq!(credential.token, "tok");
        assert_eq!(credential.client, "Watch Together");
        assert_eq!(credential.device, "pc");
        assert_eq!(credential.device_id, "dev");
        assert_eq!(credential.version, "1.2.3");

        let with_id = credential.with_server_id("abc");
        assert_eq!(with_id.server_id, "abc");
        assert_eq!(with_id.base_url, credential.base_url);
        assert_eq!(with_id.token, credential.token);
        assert_eq!(credential.server_id, "", "original stays unchanged");

        let info = credential.client_info();
        assert_eq!(info.client, "Watch Together");
        assert_eq!(info.device, "pc");
        assert_eq!(info.device_id, "dev");
        assert_eq!(info.version, "1.2.3");
        assert_eq!(
            info.authorization_header(Some("tok")),
            "MediaBrowser Client=\"Watch%20Together\", Device=\"pc\", DeviceId=\"dev\", Version=\"1.2.3\", Token=\"tok\""
        );
    }

    #[test]
    fn display_and_debug_never_print_tokens_or_secrets() {
        let credential = sample_credential();
        assert_eq!(
            credential.to_string(),
            "JellyfinCredential(http://jf.local:8096, serverId: abc123)"
        );
        assert!(!credential.to_string().contains("SECRET"));
        assert!(!format!("{credential:?}").contains("SECRET"));
        assert!(format!("{credential:?}").contains("***"));

        let config = AppConfig {
            port: 1234,
            secret: "hunter2".to_string(),
            name: "n".to_string(),
            host_key: "HK-SECRET".to_string(),
            jellyfin: Some(credential),
            ..AppConfig::defaults()
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("hunter2"));
        assert!(!debug.contains("HK-SECRET"));
        assert!(!debug.contains("SECRET-TOKEN"));
        let display = format!("{config}");
        assert_eq!(display, "AppConfig(port: 1234, name: n)");
        assert!(!display.contains("hunter2"));
        assert!(!display.contains("SECRET-TOKEN"));
    }

    #[test]
    fn redacted_maps_mask_only_non_empty_secrets() {
        let config = AppConfig {
            port: 1234,
            secret: "hunter2".to_string(),
            name: "n".to_string(),
            host_key: "HK-SECRET".to_string(),
            jellyfin: Some(sample_credential()),
            ..AppConfig::defaults()
        };
        let redacted = config.to_redacted_map();
        assert_eq!(get(&redacted, "port"), &json!(1234));
        assert_eq!(get(&redacted, "name"), &json!("n"));
        assert_eq!(get(&redacted, "secret"), &json!("***"));
        assert_eq!(get(&redacted, "hostKey"), &json!("***"));
        let jellyfin = get(&redacted, "jellyfin").as_object().unwrap();
        assert_eq!(jellyfin.get("token"), Some(&json!("***")));
        assert_eq!(
            jellyfin.get("baseUrl"),
            Some(&json!("http://jf.local:8096"))
        );

        let empty = AppConfig::defaults();
        let redacted_empty = empty.to_redacted_map();
        assert_eq!(get(&redacted_empty, "secret"), &json!(""));
        assert_eq!(get(&redacted_empty, "hostKey"), &json!(""));
        assert!(!redacted_empty.contains_key("jellyfin"));

        let redacted_cred =
            JellyfinCredential::new("http://x", "tok", "c", "d", "i", "v").to_redacted_map();
        assert_eq!(get(&redacted_cred, "token"), &json!("***"));
        let empty_token =
            JellyfinCredential::new("http://x", "", "c", "d", "i", "v").to_redacted_map();
        assert_eq!(get(&empty_token, "token"), &json!(""));
    }

    #[test]
    fn parse_port_flag_matches_dart_cli() {
        assert_eq!(parse_port_flag("8080").unwrap(), 8080);
        assert_eq!(parse_port_flag("0").unwrap(), 0);
        assert_eq!(parse_port_flag("65535").unwrap(), 65535);
        assert_eq!(parse_port_flag("+8080").unwrap(), 8080);
        for bad in ["-1", "65536", "abc", "", "80.5", "0x10"] {
            let err = parse_port_flag(bad).unwrap_err();
            assert_eq!(err.message, format!("bad --port: {bad}"));
        }
    }

    #[test]
    fn default_path_uses_dot_config_and_yaml() {
        assert_eq!(
            default_path_from("/home/alice", "starsync"),
            PathBuf::from("/home/alice/.config/starsync/config.yaml")
        );
        assert_eq!(
            default_path_from("", "starsync"),
            PathBuf::from(".config/starsync/config.yaml")
        );
        let expected_suffix = Path::new(".config")
            .join("starsync-d2-test")
            .join("config.yaml");
        let path = default_path("starsync-d2-test");
        assert!(path.ends_with(&expected_suffix));
        assert_eq!(AppConfig::default_path("starsync-d2-test"), path);
    }

    #[test]
    fn missing_config_file_reports_exact_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.yaml");
        let err = AppConfig::load_file(&missing).unwrap_err();
        assert_eq!(
            err.message,
            format!("config file not found: {}", missing.display())
        );
        let err = JellyfinCredential::load_file(&missing).unwrap_err();
        assert_eq!(
            err.message,
            format!("config file not found: {}", missing.display())
        );
    }

    #[test]
    fn yaml_config_file_loads_all_fields_and_jellyfin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.yaml");
        std::fs::write(
            &path,
            r#"port: 9
secret: pw
name: my server
mediaPath: /media/a.mkv
logLevel: DEBUG
advertiseHost: 1.2.3.4
hostKey: HK
ytDlp: false
ytDlpDir: /yt
ytDlpCookies: /cookies.txt
jellyfin:
  baseUrl: http://x
  serverId: sid
  token: SECRET-TOKEN
  client: c
  device: d
  deviceId: i
  version: v
"#,
        )
        .unwrap();
        let config = AppConfig::load_file(&path).unwrap();
        assert_eq!(config.port, 9);
        assert_eq!(config.secret, "pw");
        assert_eq!(config.name, "my server");
        assert_eq!(config.media_path, "/media/a.mkv");
        assert_eq!(config.log_level, "DEBUG");
        assert_eq!(config.advertise_host, "1.2.3.4");
        assert_eq!(config.host_key, "HK");
        assert!(!config.yt_dlp);
        assert_eq!(config.yt_dlp_dir, "/yt");
        assert_eq!(config.yt_dlp_cookies, "/cookies.txt");
        let jellyfin = config.jellyfin.unwrap();
        assert_eq!(jellyfin.base_url, "http://x");
        assert_eq!(jellyfin.server_id, "sid");
        assert_eq!(jellyfin.token, "SECRET-TOKEN");
        assert_eq!(jellyfin.client, "c");
        assert_eq!(jellyfin.device, "d");
        assert_eq!(jellyfin.device_id, "i");
        assert_eq!(jellyfin.version, "v");
    }

    #[test]
    fn json_config_file_loads_all_fields_and_jellyfin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.json");
        std::fs::write(
            &path,
            r#"{
                "port": 10,
                "secret": "pw",
                "name": "json",
                "mediaPath": "",
                "advertiseHost": "host",
                "hostKey": "",
                "ytDlp": true,
                "jellyfin": {
                    "baseUrl": "http://x",
                    "token": "SECRET-TOKEN",
                    "client": "c",
                    "device": "d",
                    "deviceId": "i",
                    "version": "v"
                }
            }"#,
        )
        .unwrap();
        let config = AppConfig::load_file(&path).unwrap();
        assert_eq!(config.port, 10);
        assert_eq!(config.name, "json");
        assert_eq!(config.advertise_host, "host");
        let jellyfin = config.jellyfin.unwrap();
        assert_eq!(jellyfin.server_id, "");
        assert_eq!(jellyfin.device, "d");
    }

    #[test]
    fn jellyfin_credential_file_loads_yaml_and_json() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = dir.path().join("jf.yaml");
        std::fs::write(
            &yaml,
            "baseUrl: http://jf.local:8096\ntoken: SECRET-TOKEN\nclient: Watch Together\n\
             device: host-pc\ndeviceId: dev-1\nversion: 1.2.3\n",
        )
        .unwrap();
        let loaded = JellyfinCredential::load_file(&yaml).unwrap();
        assert_eq!(loaded.base_url, "http://jf.local:8096");
        assert_eq!(loaded.server_id, "");
        assert_eq!(loaded.token, "SECRET-TOKEN");
        assert_eq!(loaded.client, "Watch Together");
        assert_eq!(loaded.device, "host-pc");
        assert_eq!(loaded.device_id, "dev-1");
        assert_eq!(loaded.version, "1.2.3");

        let json = dir.path().join("jf.json");
        std::fs::write(
            &json,
            r#"{"baseUrl":"http://x","serverId":"sid","token":"t","client":"c","device":"d","deviceId":"i","version":"v"}"#,
        )
        .unwrap();
        let loaded = JellyfinCredential::load_file(&json).unwrap();
        assert_eq!(loaded.server_id, "sid");
        assert_eq!(loaded.version, "v");
    }

    #[test]
    fn parse_errors_do_not_echo_file_contents() {
        let dir = tempfile::tempdir().unwrap();

        let broken_yaml = dir.path().join("bad.yaml");
        std::fs::write(&broken_yaml, "token: SECRET-TOKEN\n  : : [\n").unwrap();
        let err = JellyfinCredential::load_file(&broken_yaml).unwrap_err();
        assert!(
            err.message
                .starts_with(&format!("failed to parse {}: ", broken_yaml.display())),
            "unexpected message: {}",
            err.message
        );
        assert!(!err.message.contains("SECRET"));
        assert!(!err.to_string().contains("SECRET"));

        let broken_json = dir.path().join("bad.json");
        std::fs::write(&broken_json, r#"{"token": "SECRET-TOKEN", "port": }"#).unwrap();
        let err = AppConfig::load_file(&broken_json).unwrap_err();
        assert!(
            err.message
                .starts_with(&format!("failed to parse {}: ", broken_json.display())),
            "unexpected message: {}",
            err.message
        );
        assert!(!err.message.contains("SECRET"));
        assert!(!err.to_string().contains("SECRET"));
    }

    #[test]
    fn non_map_roots_are_rejected() {
        let dir = tempfile::tempdir().unwrap();

        let yaml = dir.path().join("list.yaml");
        std::fs::write(&yaml, "- a\n- b\n").unwrap();
        assert_eq!(
            AppConfig::load_file(&yaml).unwrap_err().message,
            "root must be a map"
        );
        assert_eq!(
            JellyfinCredential::load_file(&yaml).unwrap_err().message,
            "root must be a map"
        );

        let json = dir.path().join("list.json");
        std::fs::write(&json, "[1, 2]").unwrap();
        assert_eq!(
            AppConfig::load_file(&json).unwrap_err().message,
            "root must be a map"
        );

        let scalar = dir.path().join("scalar.yaml");
        std::fs::write(&scalar, "just text\n").unwrap();
        assert_eq!(
            AppConfig::load_file(&scalar).unwrap_err().message,
            "root must be a map"
        );

        let empty = dir.path().join("empty.yaml");
        std::fs::write(&empty, "").unwrap();
        assert_eq!(
            AppConfig::load_file(&empty).unwrap_err().message,
            "root must be a map"
        );
    }

    #[test]
    fn yaml_stringifies_non_string_keys_and_handles_nested_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.yaml");
        std::fs::write(
            &path,
            "1: a\ntrue: b\nnull: c\nlist:\n  - 1\n  - two\nnested:\n  k: v\n",
        )
        .unwrap();
        let map = read_config_map_file(&path).unwrap();
        assert_eq!(get(&map, "1"), &json!("a"));
        assert_eq!(get(&map, "true"), &json!("b"));
        assert_eq!(get(&map, "null"), &json!("c"));
        assert_eq!(get(&map, "list"), &json!([1, "two"]));
        assert_eq!(get(&map, "nested"), &json!({"k": "v"}));
    }

    #[test]
    fn yaml_type_errors_surface_as_invalid_config_map() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("badtype.yaml");
        std::fs::write(&path, "port: \"8080\"\n").unwrap();
        let err = AppConfig::load_file(&path).unwrap_err();
        assert_eq!(err.message, "invalid config map: port must be a number");

        let path = dir.path().join("badbool.yaml");
        std::fs::write(&path, "ytDlp: maybe\n").unwrap();
        let err = AppConfig::load_file(&path).unwrap_err();
        assert_eq!(err.message, "invalid config map: ytDlp must be a bool");

        let path = dir.path().join("inf.yaml");
        std::fs::write(&path, "port: .inf\n").unwrap();
        let err = AppConfig::load_file(&path).unwrap_err();
        assert!(err.message.starts_with("failed to parse "));
        assert!(err.message.contains("non-finite number"));
    }
}
