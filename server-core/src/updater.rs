// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/updater.rs
//! The updater for the app and the dedicated server.
//!
//! Port of `packages/core/lib/src/updater.dart`. Both programs ship in the
//! same release archive, so either one swaps the whole install folder: fetch
//! the manifest, download the archive, verify its sha256, apply it over the
//! live install (staging on the same filesystem, so every move is a rename)
//! and roll everything back on any failure.
//!
//! Linux: unlinking/renaming files under a running process is fine; only
//! opening the running binary for writing is refused (ETXTBSY), so the swap
//! moves each top-level bundle entry aside, moves the new one in, and rolls
//! everything back on failure. Windows: a running exe/dll can be renamed but
//! not deleted, so in-use files go to `*.old`, new files move in, and `*.old`
//! is swept on the next start ([`cleanup_update_leftovers`]).

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::io::{Cursor, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use futures_util::StreamExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::constants::PROTO_VERSION;
use crate::logging::create_logger;

/// Stable release manifest.
pub const UPDATE_MANIFEST_URL: &str =
    "https://git.senkochan.moe/Foxyz/sync_replay_project/raw/branch/main/updates/manifest.json";

/// Test builds (`tool/dev_release.sh`): one Gitea prerelease, tag `dev`,
/// whose assets each run replaces. Only dev builds read it.
pub const DEV_MANIFEST_URL: &str =
    "https://git.senkochan.moe/Foxyz/sync_replay_project/releases/download/dev/manifest.json";

/// Version stamped into the binaries at build time (`APP_VERSION`), or
/// `0.0.0-dev` for dev runs.
pub const APP_VERSION: &str = match option_env!("APP_VERSION") {
    Some(version) => version,
    None => "0.0.0-dev",
};

/// The app's binary in a release bundle (`.exe` on Windows).
pub const APP_BINARY_NAME: &str = "starsync";

/// The dedicated server's binary next to it (`.exe` on Windows).
pub const SERVER_BINARY_NAME: &str = "starsync-server";

/// The names up to 1.2.x. The archive still carries launchers by these
/// names: a 1.2.x updater checks that its own name is in the archive and
/// restarts it, and VPS units and `update.sh` copies run the old server name.
pub const LEGACY_APP_BINARY_NAME: &str = "watch_together";

/// The old server binary name, alongside [`LEGACY_APP_BINARY_NAME`].
pub const LEGACY_SERVER_BINARY_NAME: &str = "watch-together-server";

const STAGING_DIR: &str = ".update-staging";
const BACKUP_DIR: &str = ".update-backup";
const DOWNLOAD_FILE: &str = ".update-download";
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
const MAX_UNPACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 16_384;
const EXECUTABLE_DELETED_SUFFIX: &str = " (deleted)";

/// Manifest assets are keyed by platform, e.g. `linux-x64`, `windows-x64`.
///
/// Matches Dart's `updatePlatform`: the operating system name Dart reports
/// plus `-x64`. [`platform_key`] maps a Rust `(os, arch)` pair for callers
/// that need the architecture too.
pub fn update_platform() -> String {
    update_platform_for(std::env::consts::OS)
}

/// Dart's `updatePlatform` for a given operating-system name.
pub fn update_platform_for(os: &str) -> String {
    format!("{os}-x64")
}

/// Maps a Rust target `(os, arch)` to a manifest asset key, normalizing
/// Rust's architecture names (`x86_64` -> `x64`, `aarch64` -> `arm64`).
pub fn platform_key(os: &str, arch: &str) -> String {
    let arch = match arch {
        "x86_64" | "amd64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{os}-{arch}")
}

/// Updater failure, with the same message text the Dart implementation puts
/// on its exceptions (`FormatException`, `HttpException`,
/// `FileSystemException`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdaterError {
    /// A bad manifest, checksum, archive layout, or unsafe archive entry.
    #[error("FormatException: {0}")]
    Format(String),
    /// HTTP status, transport, timeout, or truncation failures.
    #[error("HttpException: {0}")]
    Http(String),
    /// Filesystem operation failures.
    #[error("FileSystemException: {0}")]
    FileSystem(String),
}

impl From<std::io::Error> for UpdaterError {
    fn from(error: std::io::Error) -> Self {
        Self::FileSystem(error.to_string())
    }
}

impl From<reqwest::Error> for UpdaterError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error.to_string())
    }
}

impl From<serde_json::Error> for UpdaterError {
    fn from(error: serde_json::Error) -> Self {
        Self::Format(error.to_string())
    }
}

fn log_warning(message: &str) {
    create_logger("update").warning(message);
}

fn log_fine(message: &str) {
    create_logger("update").fine(message);
}

fn log_severe(message: &str) {
    create_logger("update").severe(message);
}

/// What a release changed, in the words of CHANGELOG.md: the manifest's
/// `changes` (`{"added": [...], "changed": [...], "fixed": [...]}`).
/// Manifests from before it have only `notes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseChanges {
    /// New features.
    pub added: Vec<String>,
    /// Changes to existing behavior.
    pub changed: Vec<String>,
    /// Bug fixes.
    pub fixed: Vec<String>,
}

impl ReleaseChanges {
    /// Null for anything that is not a map, or one with no items; entries
    /// that are not strings (or blank) are dropped, unknown keys ignored.
    pub fn from_json(json: &Value) -> Option<Self> {
        let map = json.as_object()?;
        let list = |key: &str| -> Vec<String> {
            map.get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let changes = Self {
            added: list("added"),
            changed: list("changed"),
            fixed: list("fixed"),
        };
        if changes.is_empty() {
            None
        } else {
            Some(changes)
        }
    }

    /// The map shape the manifest uses.
    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert(
            "added".to_string(),
            Value::Array(self.added.iter().cloned().map(Value::String).collect()),
        );
        map.insert(
            "changed".to_string(),
            Value::Array(self.changed.iter().cloned().map(Value::String).collect()),
        );
        map.insert(
            "fixed".to_string(),
            Value::Array(self.fixed.iter().cloned().map(Value::String).collect()),
        );
        Value::Object(map)
    }

    /// True when there is nothing to show.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.fixed.is_empty()
    }

    /// Total number of list items.
    pub fn len(&self) -> usize {
        self.added.len() + self.changed.len() + self.fixed.len()
    }
}

/// A parsed release manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateManifest {
    /// Release version string.
    pub version: String,
    /// Wire protocol the release speaks.
    pub protocol: i64,
    /// Selected archive URL (the platform's `assets` entry, or top-level
    /// `url` for manifests from before `assets` existed).
    pub url: String,
    /// Optional sha256 of the archive.
    pub sha256: Option<String>,
    /// One line for every app (1.2.x and 1.3.x show only this).
    pub notes: String,
    /// Null in manifests from before the changelog (show [`notes`] then).
    ///
    /// [`notes`]: UpdateManifest::notes
    pub changes: Option<ReleaseChanges>,
}

impl UpdateManifest {
    /// Builds a manifest with no checksum and no structured changes.
    pub fn new(
        version: impl Into<String>,
        protocol: i64,
        url: impl Into<String>,
        notes: impl Into<String>,
    ) -> Self {
        Self {
            version: version.into(),
            protocol,
            url: url.into(),
            sha256: None,
            notes: notes.into(),
            changes: None,
        }
    }

    /// Parses a manifest object. `platform` defaults to [`update_platform`].
    ///
    /// `assets` maps platform -> archive URL. Top-level `url` is the Linux
    /// tarball, kept for builds from before `assets` existed (<= 0.2.1).
    pub fn from_json(json: &Value, platform: Option<&str>) -> Result<Self, UpdaterError> {
        let platform_name = platform.map(str::to_owned).unwrap_or_else(update_platform);
        let version_value = json.get("version");
        let protocol_value = json.get("protocol");
        let assets = json.get("assets").filter(|value| value.is_object());
        let url_value = match assets {
            Some(map) => map.get(&platform_name),
            None => json.get("url"),
        };
        let version = version_value.and_then(Value::as_str);
        let protocol = protocol_value.and_then(Value::as_i64);
        let url = url_value.and_then(Value::as_str);
        let valid = matches!(
            (version, protocol, url),
            (Some(version), Some(_), Some(url)) if !version.is_empty() && !url.is_empty()
        );
        if !valid {
            if assets.is_some() && version.is_some() {
                return Err(UpdaterError::Format(format!(
                    "release {} has no {platform_name} build",
                    version.unwrap_or_default()
                )));
            }
            return Err(UpdaterError::Format(
                "update manifest missing version/protocol/url".to_string(),
            ));
        }
        let sha = json
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|sha| !sha.is_empty())
            .map(str::to_owned);
        let notes = json
            .get("notes")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let changes = json.get("changes").and_then(ReleaseChanges::from_json);
        Ok(Self {
            version: version.unwrap_or_default().to_string(),
            protocol: protocol.unwrap_or_default(),
            url: url.unwrap_or_default().to_string(),
            sha256: sha,
            notes,
            changes,
        })
    }

    /// Newer wire protocol: this build can't join servers running it.
    pub fn is_required(&self) -> bool {
        self.protocol > PROTO_VERSION as i64
    }
}

/// Parses the numeric core of a version (`major.minor.patch`), padding to
/// three components with zeros.
pub fn parse_version(version: &str) -> [u64; 3] {
    let core = version
        .split('+')
        .next()
        .unwrap_or(version)
        .split('-')
        .next()
        .unwrap_or(version);
    let mut out = [0u64; 3];
    let mut len = 0usize;
    for part in core.split('.') {
        let Some(start) = part.find(|c: char| c.is_ascii_digit()) else {
            break;
        };
        let digits: String = part[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        out[len] = digits.parse::<u64>().unwrap_or(u64::MAX);
        len += 1;
        if len == 3 {
            break;
        }
    }
    out
}

/// Semver precedence: core numbers, then a prerelease sorts below its
/// release (`1.2.3-rc1 < 1.2.3`); prerelease identifiers compare dot by dot,
/// numeric ones numerically and below alphanumeric ones. Build metadata
/// (`+...`) is ignored.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let ca = parse_version(a);
    let cb = parse_version(b);
    for (left, right) in ca.iter().zip(cb.iter()) {
        if left != right {
            return left.cmp(right);
        }
    }
    let pre = |version: &str| -> Option<String> {
        let no_build = version.split('+').next().unwrap_or("");
        no_build
            .find('-')
            .map(|index| no_build[index + 1..].to_string())
    };
    let pa = pre(a);
    let pb = pre(b);
    match (pa, pb) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(pa), Some(pb)) => {
            let ia: Vec<&str> = pa.split('.').collect();
            let ib: Vec<&str> = pb.split('.').collect();
            for (left, right) in ia.iter().zip(ib.iter()) {
                let na = left.parse::<i64>().ok();
                let nb = right.parse::<i64>().ok();
                let ordering = match (na, nb) {
                    (Some(x), Some(y)) => x.cmp(&y),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => left.cmp(right),
                };
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            ia.len().cmp(&ib.len())
        }
    }
}

/// True when `latest` is newer than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    compare_versions(latest, current) == Ordering::Greater
}

/// Fetches and parses the manifest at `url`, creating a client when `http`
/// is `None`.
pub async fn fetch_manifest(
    http: Option<&reqwest::Client>,
    url: &str,
) -> Result<UpdateManifest, UpdaterError> {
    let owned_client = if http.is_none() {
        Some(
            reqwest::Client::builder()
                .build()
                .map_err(|error| UpdaterError::Http(error.to_string()))?,
        )
    } else {
        None
    };
    let client = http
        .or(owned_client.as_ref())
        .ok_or_else(|| UpdaterError::Http("no HTTP client".to_string()))?;
    let response = tokio::time::timeout(Duration::from_secs(15), client.get(url).send())
        .await
        .map_err(|_| UpdaterError::Http("manifest fetch timed out".to_string()))?
        .map_err(|error| UpdaterError::Http(error.to_string()))?;
    let status = response.status();
    let body_bytes = response
        .bytes()
        .await
        .map_err(|error| UpdaterError::Http(error.to_string()))?;
    let body = String::from_utf8(body_bytes.to_vec())
        .map_err(|error| UpdaterError::Format(error.to_string()))?;
    if status != reqwest::StatusCode::OK {
        return Err(UpdaterError::Http(format!(
            "manifest fetch failed: HTTP {}",
            status.as_u16()
        )));
    }
    let decoded: Value =
        serde_json::from_str(&body).map_err(|error| UpdaterError::Format(error.to_string()))?;
    if !decoded.is_object() {
        return Err(UpdaterError::Format(
            "manifest is not a JSON object".to_string(),
        ));
    }
    UpdateManifest::from_json(&decoded, None)
}

/// A test build (`1.1.3-dev.4`); `0.0.0-dev` (a dev run) is not one.
pub fn is_dev_build(version: &str) -> bool {
    version.contains("-dev.")
}

/// Where an install takes its updates from. `Stable`: releases only.
/// `Dev`: test builds as well (`DEV_MANIFEST_URL`), whichever of the two is
/// newer, so a release newer than the running test build is installed and
/// the next test line after it still is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateChannel {
    /// Releases only.
    Stable,
    /// Test builds and releases, whichever is newer.
    Dev,
}

impl UpdateChannel {
    /// The manifest/settings name (`stable` or `dev`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Dev => "dev",
        }
    }

    /// Parses `stable` or `dev`; anything else is `None`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "stable" => Some(Self::Stable),
            "dev" => Some(Self::Dev),
            _ => None,
        }
    }
}

impl std::fmt::Display for UpdateChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The channel of an install that never chose one: [`UpdateChannel::Dev`]
/// for a test build, else [`UpdateChannel::Stable`].
pub fn default_update_channel(version: &str) -> UpdateChannel {
    if is_dev_build(version) {
        UpdateChannel::Dev
    } else {
        UpdateChannel::Stable
    }
}

/// Of the stable and dev manifests read (`None`: that one failed), the one
/// `channel` updates from: on stable the stable one, on dev the newer of
/// the two by semver (a release outranks its own test builds).
pub fn pick_manifest(
    channel: UpdateChannel,
    stable: Option<&UpdateManifest>,
    dev: Option<&UpdateManifest>,
) -> Option<UpdateManifest> {
    if channel == UpdateChannel::Stable || dev.is_none() {
        return stable.cloned();
    }
    let dev = dev?;
    let Some(stable) = stable else {
        return Some(dev.clone());
    };
    if is_newer_version(&stable.version, &dev.version) {
        Some(dev.clone())
    } else {
        Some(stable.clone())
    }
}

/// A stable `latest` that is older than the running test build
/// `current_version`: on [`UpdateChannel::Stable`] it is offered only after
/// asking ("go back to stable X?"), never as an update.
pub fn is_stable_behind(current_version: &str, latest: &UpdateManifest) -> bool {
    is_dev_build(current_version)
        && !is_dev_build(&latest.version)
        && compare_versions(&latest.version, current_version) == Ordering::Less
}

/// The manifest to update from on `channel` (default by `current_version`:
/// [`default_update_channel`]): the stable one, and on dev also the dev
/// one, the newer of the two ([`pick_manifest`]; either alone if the other
/// fails).
pub async fn fetch_latest_manifest(
    http: Option<&reqwest::Client>,
    current_version: &str,
    channel: Option<UpdateChannel>,
    url: &str,
    dev_url: &str,
) -> Result<UpdateManifest, UpdaterError> {
    let channel = channel.unwrap_or_else(|| default_update_channel(current_version));
    if channel == UpdateChannel::Stable {
        return fetch_manifest(http, url).await;
    }
    let (stable_result, dev_result) =
        tokio::join!(fetch_manifest(http, url), fetch_manifest(http, dev_url));
    let dev = match dev_result {
        Ok(manifest) => manifest,
        Err(error) => {
            log_warning(&format!("dev manifest: {error}"));
            return stable_result;
        }
    };
    match stable_result {
        Ok(stable) => {
            Ok(pick_manifest(UpdateChannel::Dev, Some(&stable), Some(&dev)).unwrap_or(dev))
        }
        Err(_) => Ok(dev),
    }
}

/// Convenience wrapper around [`fetch_latest_manifest`] using the default
/// manifest URLs and a fresh HTTP client.
pub async fn fetch_latest_manifest_default(
    current_version: &str,
    channel: Option<UpdateChannel>,
) -> Result<UpdateManifest, UpdaterError> {
    fetch_latest_manifest(
        None,
        current_version,
        channel,
        UPDATE_MANIFEST_URL,
        DEV_MANIFEST_URL,
    )
    .await
}

/// Progress callback: bytes received so far and total length when known.
pub type DownloadProgress<'a> = dyn FnMut(u64, Option<u64>) + 'a;

fn bounded_download_total(received: u64, chunk: usize) -> Result<u64, UpdaterError> {
    received
        .checked_add(chunk as u64)
        .filter(|bytes| *bytes <= MAX_DOWNLOAD_BYTES)
        .ok_or_else(|| UpdaterError::Format("update download too large".to_string()))
}

/// Streams `url` into `dest` (truncating it). Leaves a partial file behind
/// on failure; [`download_and_apply`] removes it in its cleanup path.
pub async fn download_file(
    url: &str,
    dest: &Path,
    http: Option<&reqwest::Client>,
    mut on_progress: Option<&mut DownloadProgress<'_>>,
) -> Result<(), UpdaterError> {
    let owned_client = if http.is_none() {
        Some(
            reqwest::Client::builder()
                .build()
                .map_err(|error| UpdaterError::Http(error.to_string()))?,
        )
    } else {
        None
    };
    let client = http
        .or(owned_client.as_ref())
        .ok_or_else(|| UpdaterError::Http("no HTTP client".to_string()))?;
    let response = tokio::time::timeout(Duration::from_secs(15), client.get(url).send())
        .await
        .map_err(|_| UpdaterError::Http("download request timed out".to_string()))?
        .map_err(|error| UpdaterError::Http(error.to_string()))?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        return Err(UpdaterError::Http(format!(
            "download failed: HTTP {}",
            status.as_u16()
        )));
    }
    let total = response.content_length();
    if total.is_some_and(|bytes| bytes > MAX_DOWNLOAD_BYTES) {
        return Err(UpdaterError::Format("update download too large".to_string()));
    }
    let mut file = tokio::fs::File::create(dest).await?;
    let mut stream = response.bytes_stream();
    let mut received: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| UpdaterError::Http(error.to_string()))?;
        received = bounded_download_total(received, chunk.len())?;
        file.write_all(&chunk).await?;
        if let Some(callback) = on_progress.as_mut() {
            let callback: &mut DownloadProgress<'_> = &mut **callback;
            callback(received, total);
        }
    }
    file.flush().await?;
    if let Some(total) = total
        && received != total
    {
        return Err(UpdaterError::Http(format!(
            "download truncated: {received} of {total} bytes"
        )));
    }
    Ok(())
}

/// Verifies `file`'s sha256 against `want` (trimmed, case-insensitive hex).
pub async fn verify_sha256(file: &Path, want: &str) -> Result<(), UpdaterError> {
    let mut source = tokio::fs::File::open(file).await?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = source.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hex::encode(hasher.finalize());
    if digest != want.trim().to_lowercase() {
        return Err(UpdaterError::Format(
            "sha256 mismatch — download is corrupt".to_string(),
        ));
    }
    Ok(())
}

// Release bundle layout is <root>/<binary> with <root>/data and <root>/lib
// siblings (Windows: data/ next to flutter_windows.dll, no lib/).
// Anything else (dev runs, dart run) is not a packaged install.
fn is_bundle(dir: &Path, windows: bool) -> bool {
    if !dir.join("data").is_dir() {
        return false;
    }
    if windows {
        dir.join("flutter_windows.dll").is_file()
    } else {
        dir.join("lib").is_dir()
    }
}

/// Finds the install root of a packaged bundle, or `None` for a stray
/// binary (dev runs, `dart run`).
pub fn find_install_root(
    executable_path: impl AsRef<Path>,
    windows: Option<bool>,
) -> Option<PathBuf> {
    let path = executable_path.as_ref();
    let mut dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(PathBuf::new);
    if dir.as_os_str().is_empty() {
        dir = PathBuf::from(".");
    }
    if is_bundle(&dir, windows.unwrap_or(cfg!(windows))) {
        Some(dir)
    } else {
        None
    }
}

fn basename(path: &str) -> String {
    path.replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

/// Path of the running binary. Read it before applying: after the swap,
/// `/proc/self/exe` points at the replaced inode ("... (deleted)").
pub fn current_executable_path() -> String {
    let path = std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    match path.strip_suffix(EXECUTABLE_DELETED_SUFFIX) {
        Some(stripped) => stripped.to_string(),
        None => path,
    }
}

fn renamed_binary(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let is_exe = bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe");
    let stem = if is_exe {
        &name[..name.len() - 4]
    } else {
        name
    };
    let renamed = match stem {
        LEGACY_APP_BINARY_NAME => APP_BINARY_NAME,
        LEGACY_SERVER_BINARY_NAME => SERVER_BINARY_NAME,
        _ => return None,
    };
    if is_exe {
        Some(format!("{renamed}{}", &name[name.len() - 4..]))
    } else {
        Some(renamed.to_string())
    }
}

/// The binary to start after an update replaced `executable_path`: the
/// same one, except that an old name (a launcher, or on Windows a copy of
/// the new binary) gives way to the new binary next to it.
pub fn relaunch_executable(executable_path: &str) -> String {
    let normalized = executable_path.replace('\\', "/");
    let cut_plus_one = normalized.rfind('/').map_or(0, |cut| cut + 1);
    let Some(renamed) = renamed_binary(&normalized[cut_plus_one..]) else {
        return executable_path.to_string();
    };
    let next = format!("{}{renamed}", &executable_path[..cut_plus_one]);
    if std::fs::metadata(&next).is_ok_and(|meta| meta.is_file()) {
        next
    } else {
        executable_path.to_string()
    }
}

/// Sweeps what a previous apply left behind: staging/backup dirs from an
/// interrupted run, and Windows `*.old` files that were still in use. The
/// running app is complete (it started), so leftovers are garbage.
pub async fn cleanup_update_leftovers(root: &Path) -> Result<(), UpdaterError> {
    for name in [STAGING_DIR, BACKUP_DIR, DOWNLOAD_FILE] {
        delete_quietly(&root.join(name)).await;
    }
    if !tokio::fs::metadata(root)
        .await
        .is_ok_and(|meta| meta.is_dir())
    {
        return Ok(());
    }
    let mut old_files = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|error| UpdaterError::FileSystem(error.to_string()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if is_old_leftover_name(&name) {
            old_files.push(entry.path().to_path_buf());
        }
    }
    for path in old_files {
        if let Err(error) = tokio::fs::remove_file(&path).await {
            log_fine(&format!(
                "still in use, retry next start: {} ({error})",
                path.display()
            ));
        }
    }
    Ok(())
}

fn is_old_leftover_name(name: &str) -> bool {
    if name.ends_with(".old") {
        return true;
    }
    match name.rfind(".old.") {
        Some(index) => {
            let tail = &name[index + 5..];
            !tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit())
        }
        None => false,
    }
}

async fn delete_quietly(path: &Path) {
    let meta = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => {
            log_warning(&format!("could not remove {}: {error}", path.display()));
            return;
        }
    };
    let result = if meta.file_type().is_dir() {
        tokio::fs::remove_dir_all(path).await
    } else {
        tokio::fs::remove_file(path).await
    };
    if let Err(error) = result {
        log_warning(&format!("could not remove {}: {error}", path.display()));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ArchiveEntryKind {
    File(Vec<u8>),
    Directory,
    Symlink(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ArchiveEntry {
    name: String,
    kind: ArchiveEntryKind,
    mode: u32,
}

fn decode_archive(raw: &[u8]) -> Result<Vec<ArchiveEntry>, UpdaterError> {
    if raw.len() as u64 > MAX_DOWNLOAD_BYTES {
        return Err(UpdaterError::Format("update download too large".to_string()));
    }
    if raw.len() > 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        return decode_tar_gz(raw);
    }
    if raw.len() > 2 && raw[0] == 0x50 && raw[1] == 0x4b {
        return decode_zip(raw);
    }
    Err(UpdaterError::Format(
        "update is neither .tar.gz nor .zip".to_string(),
    ))
}

fn read_entry_bounded(reader: &mut impl Read, remaining: u64) -> Result<Vec<u8>, UpdaterError> {
    let mut content = Vec::new();
    reader
        .take(remaining + 1)
        .read_to_end(&mut content)
        .map_err(|error| UpdaterError::Format(error.to_string()))?;
    if content.len() as u64 > remaining {
        return Err(UpdaterError::Format("update archive expands past the size limit".to_string()));
    }
    Ok(content)
}

fn decode_tar_gz(raw: &[u8]) -> Result<Vec<ArchiveEntry>, UpdaterError> {
    let decoder = GzDecoder::new(Cursor::new(raw));
    let mut archive = tar::Archive::new(decoder);
    let mut entries = Vec::new();
    let mut unpacked = 0u64;
    let iterator = archive
        .entries()
        .map_err(|error| UpdaterError::Format(error.to_string()))?;
    for entry in iterator {
        if entries.len() >= MAX_ARCHIVE_ENTRIES {
            return Err(UpdaterError::Format("update archive has too many entries".to_string()));
        }
        let mut entry = entry.map_err(|error| UpdaterError::Format(error.to_string()))?;
        let name = {
            let bytes = entry.path_bytes();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let link_target = entry.link_name_bytes().and_then(|bytes| {
            let target = String::from_utf8_lossy(&bytes).into_owned();
            if target.is_empty() {
                None
            } else {
                Some(target)
            }
        });
        let mode = entry.header().mode().unwrap_or(0);
        let is_dir = entry.header().entry_type() == tar::EntryType::Directory;
        let kind = if let Some(target) = link_target {
            ArchiveEntryKind::Symlink(target)
        } else if is_dir {
            ArchiveEntryKind::Directory
        } else {
            let content = read_entry_bounded(&mut entry, MAX_UNPACKED_BYTES - unpacked)?;
            unpacked += content.len() as u64;
            ArchiveEntryKind::File(content)
        };
        entries.push(ArchiveEntry { name, kind, mode });
    }
    Ok(entries)
}

fn decode_zip(raw: &[u8]) -> Result<Vec<ArchiveEntry>, UpdaterError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(raw))
        .map_err(|error| UpdaterError::Format(error.to_string()))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(UpdaterError::Format("update archive has too many entries".to_string()));
    }
    let mut entries = Vec::with_capacity(archive.len());
    let mut unpacked = 0u64;
    for index in 0..archive.len() {
        let mut file = archive
            .by_index(index)
            .map_err(|error| UpdaterError::Format(error.to_string()))?;
        let name = file.name().to_string();
        let is_directory = name.ends_with('/') || name.ends_with('\\');
        let mode = file.unix_mode().unwrap_or(0);
        let kind = if file.is_symlink() {
            let content = read_entry_bounded(&mut file, MAX_UNPACKED_BYTES - unpacked)?;
            unpacked += content.len() as u64;
            if content.is_empty() {
                if is_directory {
                    ArchiveEntryKind::Directory
                } else {
                    ArchiveEntryKind::File(content)
                }
            } else {
                let target = String::from_utf8(content)
                    .map_err(|error| UpdaterError::Format(error.to_string()))?;
                ArchiveEntryKind::Symlink(target)
            }
        } else if is_directory {
            ArchiveEntryKind::Directory
        } else {
            let content = read_entry_bounded(&mut file, MAX_UNPACKED_BYTES - unpacked)?;
            unpacked += content.len() as u64;
            ArchiveEntryKind::File(content)
        };
        entries.push(ArchiveEntry { name, kind, mode });
    }
    Ok(entries)
}

// Archive-relative path -> clean segments; rejects anything that could
// escape the target directory.
fn safe_segments(name: &str) -> Result<Vec<String>, UpdaterError> {
    let normalized = name.replace('\\', "/");
    let bytes = normalized.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if normalized.starts_with('/') || has_drive {
        return Err(UpdaterError::Format(format!(
            "unsafe archive entry: {name}"
        )));
    }
    let segments: Vec<String> = normalized
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .map(str::to_owned)
        .collect();
    if segments.iter().any(|segment| segment == "..") {
        return Err(UpdaterError::Format(format!(
            "unsafe archive entry: {name}"
        )));
    }
    Ok(segments)
}

// Release archives wrap the bundle in one top-level folder
// (starsync-<ver>/, see tool/package_linux.sh). Strip it; a flat archive
// (data/, lib/ and the binary at the top) is used as is.
fn wrapper_depth(entries: &[Vec<String>]) -> usize {
    let tops: BTreeSet<&str> = entries
        .iter()
        .filter_map(|segments| segments.first().map(String::as_str))
        .collect();
    if tops.len() != 1 {
        return 0;
    }
    let Some(top) = tops.into_iter().next() else {
        return 0;
    };
    if top == "data" || top == "lib" {
        return 0;
    }
    if entries.iter().any(|segments| segments.len() > 1) {
        1
    } else {
        0
    }
}

// Symlink targets must stay inside the bundle.
fn link_stays_inside(link_dir: &[String], target: &str) -> bool {
    if target.starts_with('/') || target.contains(['\\', ':']) {
        return false;
    }
    let mut stack: Vec<&str> = link_dir.iter().map(String::as_str).collect();
    for segment in target.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if stack.pop().is_none() {
                return false;
            }
        } else {
            stack.push(segment);
        }
    }
    true
}

fn create_symlink(target: &str, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link)
            .or_else(|_| std::os::windows::fs::symlink_dir(target, link))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(std::io::Error::new(
            ErrorKind::Unsupported,
            "symbolic links are not supported on this platform",
        ))
    }
}

fn set_file_permissions(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

async fn extract(raw: &[u8], stage: &Path, posix: bool) -> Result<(), UpdaterError> {
    let entries = decode_archive(raw)?;
    let segments = entries
        .iter()
        .map(|entry| safe_segments(&entry.name))
        .collect::<Result<Vec<_>, _>>()?;
    let depth = wrapper_depth(&segments);
    let mut modes: Vec<(u32, Vec<PathBuf>)> = Vec::new();
    let mut links: Vec<(PathBuf, String)> = Vec::new();
    for (entry, segments) in entries.iter().zip(segments.iter()) {
        if segments.len() <= depth {
            continue;
        }
        let rel = &segments[depth..];
        let mut path = stage.to_path_buf();
        for segment in rel {
            path.push(segment);
        }
        match &entry.kind {
            ArchiveEntryKind::Symlink(target) => {
                if !link_stays_inside(&rel[..rel.len() - 1], target) {
                    return Err(UpdaterError::Format(format!(
                        "unsafe symlink: {} -> {target}",
                        entry.name
                    )));
                }
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                links.push((path, target.clone()));
            }
            ArchiveEntryKind::Directory => {
                tokio::fs::create_dir_all(&path).await?;
            }
            ArchiveEntryKind::File(content) => {
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                tokio::fs::write(&path, content).await?;
                let mode = entry.mode & 0x1ff;
                if posix && (mode & 0x49) != 0 {
                    match modes.iter_mut().find(|(known, _)| *known == mode) {
                        Some((_, paths)) => paths.push(path.clone()),
                        None => modes.push((mode, vec![path.clone()])),
                    }
                }
            }
        }
    }
    for (mode, paths) in modes {
        for path in paths {
            set_file_permissions(&path, mode)
                .map_err(|error| UpdaterError::FileSystem(format!("chmod failed: {error}")))?;
        }
    }
    // Create links only after all regular files and real parent directories.
    // An archive link cannot redirect a later extraction write.
    for (path, target) in links {
        if tokio::fs::symlink_metadata(&path).await.is_ok() {
            return Err(UpdaterError::Format("unsafe symlink: archive entry collision".to_string()));
        }
        create_symlink(&target, &path)
            .map_err(|error| UpdaterError::FileSystem(error.to_string()))?;
    }
    Ok(())
}

async fn exists_no_follow(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path).await.is_ok()
}

async fn rename_path(from: &Path, to: &Path) -> Result<(), UpdaterError> {
    tokio::fs::symlink_metadata(from).await.map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            UpdaterError::FileSystem(format!("missing, path = '{}'", from.display()))
        } else {
            UpdaterError::FileSystem(error.to_string())
        }
    })?;
    tokio::fs::rename(from, to)
        .await
        .map_err(|error| UpdaterError::FileSystem(error.to_string()))
}

/// Test seam: called before each move with a step label; returning an error
/// simulates a mid-swap failure.
pub trait ApplyHook {
    /// Called with `aside:<name>`, `in:<name>` (POSIX) or `aside:<rel>`,
    /// `in:<rel>` (Windows).
    fn call(&mut self, step: &str) -> Result<(), UpdaterError>;
}

impl<F> ApplyHook for F
where
    F: FnMut(&str) -> Result<(), UpdaterError>,
{
    fn call(&mut self, step: &str) -> Result<(), UpdaterError> {
        self(step)
    }
}

fn call_hook(hook: &mut Option<&mut dyn ApplyHook>, step: &str) -> Result<(), UpdaterError> {
    if let Some(hook) = hook.as_mut() {
        let hook: &mut dyn ApplyHook = &mut **hook;
        hook.call(step)
    } else {
        Ok(())
    }
}

fn has_binary(dir: &Path, name: &str) -> bool {
    if dir.join(name).is_file() {
        return true;
    }
    renamed_binary(name).is_some_and(|renamed| dir.join(renamed).is_file())
}

struct Moved {
    name: String,
    had_old: bool,
    moved_in: bool,
}

async fn swap_posix(
    stage: &Path,
    root: &Path,
    hook: &mut Option<&mut dyn ApplyHook>,
) -> Result<(), UpdaterError> {
    let backup = root.join(BACKUP_DIR);
    if tokio::fs::metadata(&backup)
        .await
        .is_ok_and(|meta| meta.is_dir())
    {
        tokio::fs::remove_dir_all(&backup).await?;
    }
    tokio::fs::create_dir(&backup).await?;
    let mut names = Vec::new();
    let mut entries = tokio::fs::read_dir(stage).await?;
    while let Some(entry) = entries.next_entry().await? {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    let mut done: Vec<Moved> = Vec::new();
    let swap_result: Result<(), UpdaterError> = async {
        for name in &names {
            let current = root.join(name);
            let had_old = exists_no_follow(&current).await;
            if had_old {
                call_hook(hook, &format!("aside:{name}"))?;
                rename_path(&current, &backup.join(name)).await?;
            }
            done.push(Moved {
                name: name.clone(),
                had_old,
                moved_in: false,
            });
            call_hook(hook, &format!("in:{name}"))?;
            rename_path(&stage.join(name), &current).await?;
            if let Some(last) = done.last_mut() {
                last.moved_in = true;
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = swap_result {
        log_warning(&format!("swap failed, rolling back: {error}"));
        for moved in done.iter().rev() {
            let current = root.join(&moved.name);
            let rollback: Result<(), UpdaterError> = async {
                if moved.moved_in {
                    rename_path(&current, &stage.join(&moved.name)).await?;
                }
                if moved.had_old {
                    rename_path(&backup.join(&moved.name), &current).await?;
                }
                Ok(())
            }
            .await;
            if let Err(rollback_error) = rollback {
                log_severe(&format!(
                    "rollback of {} failed: {rollback_error} (old files kept in {})",
                    moved.name,
                    backup.display()
                ));
                return Err(rollback_error);
            }
        }
        delete_quietly(&backup).await;
        return Err(error);
    }
    delete_quietly(&backup).await;
    Ok(())
}

struct WinMoved {
    rel: String,
    old: Option<PathBuf>,
    moved_in: bool,
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn relative_slash_path(base: &Path, path: &Path) -> Result<String, UpdaterError> {
    let relative = path
        .strip_prefix(base)
        .map_err(|error| UpdaterError::FileSystem(error.to_string()))?;
    let parts: Vec<String> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    Ok(parts.join("/"))
}

async fn swap_windows(
    stage: &Path,
    root: &Path,
    hook: &mut Option<&mut dyn ApplyHook>,
) -> Result<(), UpdaterError> {
    let mut rels = Vec::new();
    for entry in walkdir::WalkDir::new(stage).follow_links(false) {
        let entry = entry.map_err(|error| UpdaterError::FileSystem(error.to_string()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        rels.push(relative_slash_path(stage, entry.path())?);
    }
    rels.sort();
    let mut done: Vec<WinMoved> = Vec::new();
    let swap_result: Result<(), UpdaterError> = async {
        for rel in &rels {
            let current = root.join(rel);
            let mut old: Option<PathBuf> = None;
            if tokio::fs::metadata(&current)
                .await
                .is_ok_and(|meta| meta.is_file())
            {
                let mut old_path = append_suffix(&current, ".old");
                if tokio::fs::metadata(&old_path)
                    .await
                    .is_ok_and(|meta| meta.is_file())
                    && tokio::fs::remove_file(&old_path).await.is_err()
                {
                    let timestamp = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|duration| duration.as_millis())
                        .unwrap_or(0);
                    old_path = append_suffix(&current, &format!(".old.{timestamp}"));
                }
                call_hook(hook, &format!("aside:{rel}"))?;
                rename_path(&current, &old_path).await?;
                old = Some(old_path);
            }
            done.push(WinMoved {
                rel: rel.clone(),
                old: old.clone(),
                moved_in: false,
            });
            if let Some(parent) = current.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            call_hook(hook, &format!("in:{rel}"))?;
            rename_path(&stage.join(rel), &current).await?;
            if let Some(last) = done.last_mut() {
                last.moved_in = true;
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = swap_result {
        log_warning(&format!("swap failed, rolling back: {error}"));
        for moved in done.iter().rev() {
            let current = root.join(&moved.rel);
            if moved.moved_in {
                tokio::fs::remove_file(&current).await?;
            }
            if let Some(old) = &moved.old {
                rename_path(old, &current).await?;
            }
        }
        return Err(error);
    }
    for moved in &done {
        if let Some(old) = &moved.old {
            let _ = tokio::fs::remove_file(old).await;
        }
    }
    Ok(())
}

/// Unpacks `archive` into a staging dir inside `root`, then swaps it in.
/// On failure the install is left exactly as it was.
pub async fn apply_update(
    archive: &Path,
    root: &Path,
    executable_name: Option<&str>,
    windows: Option<bool>,
    hook: Option<&mut dyn ApplyHook>,
) -> Result<(), UpdaterError> {
    let win = windows.unwrap_or(cfg!(windows));
    let stage = root.join(STAGING_DIR);
    if tokio::fs::metadata(&stage)
        .await
        .is_ok_and(|meta| meta.is_dir())
    {
        tokio::fs::remove_dir_all(&stage).await?;
    }
    tokio::fs::create_dir(&stage).await?;
    let mut hook = hook;
    let result: Result<(), UpdaterError> = async {
        let mut source = tokio::fs::File::open(archive).await?;
        let mut raw = Vec::new();
        source.take(MAX_DOWNLOAD_BYTES + 1).read_to_end(&mut raw).await?;
        if raw.len() as u64 > MAX_DOWNLOAD_BYTES {
            return Err(UpdaterError::Format("update download too large".to_string()));
        }
        extract(&raw, &stage, !win).await?;
        let missing_binary = match executable_name {
            Some(name) => !has_binary(&stage, name),
            None => false,
        };
        if !is_bundle(&stage, win) || missing_binary {
            return Err(UpdaterError::Format(
                "archive is not a release bundle (missing data/, lib/ or binary)".to_string(),
            ));
        }
        if win {
            swap_windows(&stage, root, &mut hook).await
        } else {
            swap_posix(&stage, root, &mut hook).await
        }
    }
    .await;
    delete_quietly(&stage).await;
    result
}

fn say_line(say: &mut Option<&mut dyn FnMut(&str)>, line: &str) {
    if let Some(callback) = say.as_mut() {
        let callback: &mut dyn FnMut(&str) = &mut **callback;
        callback(line);
    }
}

/// Shared by the CLI and the in-app banner: download next to the install
/// (same filesystem), verify, apply, clean up.
pub async fn download_and_apply(
    manifest: &UpdateManifest,
    root: &Path,
    http: Option<&reqwest::Client>,
    on_progress: Option<&mut DownloadProgress<'_>>,
    executable_name: Option<&str>,
    mut say: Option<&mut dyn FnMut(&str)>,
) -> Result<(), UpdaterError> {
    let file = root.join(DOWNLOAD_FILE);
    let result: Result<(), UpdaterError> = async {
        say_line(&mut say, &format!("downloading {} ...", manifest.url));
        download_file(&manifest.url, &file, http, on_progress).await?;
        if let Some(sha256) = &manifest.sha256 {
            verify_sha256(&file, sha256).await?;
        } else {
            say_line(
                &mut say,
                "no checksum in manifest — skipping verification (HTTPS transit + gzip CRC still apply).",
            );
        }
        say_line(
            &mut say,
            &format!("verified, applying over {} ...", root.display()),
        );
        apply_update(&file, root, executable_name, None, None).await
    }
    .await;
    delete_quietly(&file).await;
    result
}

/// The explanation printed when a manifest's protocol is newer than this
/// build's.
pub fn required_update_note(manifest: &UpdateManifest) -> String {
    format!(
        "Required update: servers on {} speak protocol {}, this build speaks {PROTO_VERSION} and cannot join them.",
        manifest.version, manifest.protocol
    )
}

/// Default final line after `starsync --upgrade`.
pub fn app_restart_note(version: &str) -> String {
    format!("updated to {version} — restart the app to use it.")
}

/// Final line after `starsync-server --upgrade`.
pub fn server_restart_note(version: &str) -> String {
    format!("updated to {version} — restart the server to run {version}.")
}

/// Options for [`run_upgrade`], mirroring the named parameters of Dart's
/// `runUpgrade`.
pub struct UpgradeOptions<'a> {
    /// Running version (defaults to [`APP_VERSION`]).
    pub current_version: &'a str,
    /// Stable manifest URL (defaults to [`UPDATE_MANIFEST_URL`]).
    pub manifest_url: &'a str,
    /// Optional shared HTTP client.
    pub http: Option<&'a reqwest::Client>,
    /// The running binary path; defaults to [`current_executable_path`].
    pub executable_path: Option<&'a Path>,
    /// Overrides install-root discovery (tests, embedded server).
    pub install_root: Option<&'a Path>,
    /// Program name printed in the first line (`starsync` or
    /// `starsync-server`).
    pub program: &'a str,
    /// Last line after an update; defaults to [`app_restart_note`].
    pub restart_note: Option<&'a dyn Fn(&str) -> String>,
    /// Reports what is available and changes nothing.
    pub check_only: bool,
}

impl<'a> UpgradeOptions<'a> {
    /// Options for `starsync-server --upgrade` / `--check-update`: program
    /// `starsync-server` and [`server_restart_note`].
    pub fn server(check_only: bool) -> Self {
        Self {
            program: SERVER_BINARY_NAME,
            restart_note: Some(&server_restart_note),
            check_only,
            ..Self::default()
        }
    }
}

impl Default for UpgradeOptions<'_> {
    fn default() -> Self {
        Self {
            current_version: APP_VERSION,
            manifest_url: UPDATE_MANIFEST_URL,
            http: None,
            executable_path: None,
            install_root: None,
            program: APP_BINARY_NAME,
            restart_note: None,
            check_only: false,
        }
    }
}

/// CLI upgrade flow shared by `starsync --upgrade` and
/// `starsync-server --upgrade`.
///
/// Returns a process exit code: 0 ok / already current, 1 failure, 2 not a
/// packaged install (update manually).
pub async fn run_upgrade(options: UpgradeOptions<'_>) -> i32 {
    let UpgradeOptions {
        current_version,
        manifest_url,
        http,
        executable_path,
        install_root,
        program,
        restart_note,
        check_only,
    } = options;
    println!("{program} {current_version} (proto {PROTO_VERSION})");
    let manifest =
        match fetch_latest_manifest(http, current_version, None, manifest_url, DEV_MANIFEST_URL)
            .await
        {
            Ok(manifest) => manifest,
            Err(error) => {
                println!("update check failed: {error}");
                return 1;
            }
        };
    if !is_newer_version(current_version, &manifest.version) {
        println!("already up to date ({}).", manifest.version);
        return 0;
    }
    println!(
        "update available: {} (proto {})",
        manifest.version, manifest.protocol
    );
    if !manifest.notes.is_empty() {
        println!("{}", manifest.notes);
    }
    if manifest.is_required() {
        println!("{}", required_update_note(&manifest));
    }
    if check_only {
        return 0;
    }
    let exe = match executable_path {
        Some(path) => path.to_string_lossy().into_owned(),
        None => current_executable_path(),
    };
    let root_owned = if install_root.is_none() {
        find_install_root(Path::new(&exe), None)
    } else {
        None
    };
    let root = match install_root {
        Some(root) => Some(root),
        None => root_owned.as_deref(),
    };
    let Some(root) = root else {
        println!("not a packaged install — download the tarball and update manually.");
        return 2;
    };
    let executable_name = if install_root.is_none() {
        Some(basename(&exe))
    } else {
        None
    };
    let mut say = |line: &str| println!("{line}");
    let result = async {
        cleanup_update_leftovers(root).await?;
        download_and_apply(
            &manifest,
            root,
            http,
            None,
            executable_name.as_deref(),
            Some(&mut say),
        )
        .await
    }
    .await;
    if let Err(error) = result {
        println!("update failed: {error}");
        return 1;
    }
    let note = match restart_note {
        Some(callback) => callback(&manifest.version),
        None => app_restart_note(&manifest.version),
    };
    println!("{note}");
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn manifest(version: &str) -> UpdateManifest {
        UpdateManifest::new(version, 1, format!("http://x/{version}"), "")
    }

    #[test]
    fn version_compare_matches_dart_cases() {
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.1.0", "1.0.0"));
        assert!(is_newer_version("0.0.0-dev", "0.1.0"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(is_newer_version("1.2.3-rc1", "1.2.3"));
        assert!(!is_newer_version("1.2.3", "1.2.3-rc1"));
        assert!(is_newer_version("1.2.3-rc1", "1.2.3-rc2"));
        assert!(is_newer_version("1.2.3-rc.2", "1.2.3-rc.10"));
        assert!(is_newer_version("1.2.3-alpha", "1.2.3-beta"));
        assert!(is_newer_version("1.2.2", "1.2.3-rc1"));
        assert_eq!(compare_versions("1.2.3+build5", "1.2.3"), Ordering::Equal);
        assert_eq!(compare_versions("1.2.3-rc1", "1.2.3-rc1"), Ordering::Equal);
    }

    #[test]
    fn version_parse_cases() {
        assert_eq!(parse_version("1.2.3"), [1, 2, 3]);
        assert_eq!(parse_version("v1.2"), [1, 2, 0]);
        assert_eq!(parse_version("1.2.3.4"), [1, 2, 3]);
        assert_eq!(parse_version("1.2.3-rc1+build"), [1, 2, 3]);
        assert_eq!(parse_version("1.x.3"), [1, 0, 0]);
        assert_eq!(parse_version("1..3"), [1, 0, 0]);
        assert_eq!(parse_version(""), [0, 0, 0]);
        assert_eq!(parse_version("v10.20.30"), [10, 20, 30]);
    }

    #[test]
    fn version_prerelease_edge_cases() {
        assert_eq!(compare_versions("1.2.3-1", "1.2.3-alpha"), Ordering::Less);
        assert_eq!(compare_versions("1.2.3-rc", "1.2.3-rc.1"), Ordering::Less);
        assert_eq!(
            compare_versions("1.2.3-rc.1", "1.2.3-rc"),
            Ordering::Greater
        );
        assert_eq!(
            compare_versions("1.2.3+build5", "1.2.3+build9"),
            Ordering::Equal
        );
        assert_eq!(compare_versions("1.2.3-", "1.2.3"), Ordering::Less);
        assert_eq!(compare_versions("1.2.3-01", "1.2.3-1"), Ordering::Equal);
    }

    #[test]
    fn manifest_rejects_missing_fields_and_optional_sha256() {
        let missing = UpdateManifest::from_json(&json!({}), None).unwrap_err();
        assert_eq!(
            missing,
            UpdaterError::Format("update manifest missing version/protocol/url".to_string())
        );
        let missing_url =
            UpdateManifest::from_json(&json!({"version": "0.2.0", "protocol": 4}), None)
                .unwrap_err();
        assert_eq!(
            missing_url,
            UpdaterError::Format("update manifest missing version/protocol/url".to_string())
        );
        let no_sha = UpdateManifest::from_json(
            &json!({
                "version": "0.2.0",
                "protocol": PROTO_VERSION,
                "url": "https://x/y.tar.gz",
            }),
            None,
        )
        .unwrap();
        assert_eq!(no_sha.sha256, None);
        assert!(!no_sha.is_required());
        assert_eq!(no_sha.notes, "");
        assert_eq!(no_sha.changes, None);
        let required = UpdateManifest::from_json(
            &json!({
                "version": "0.2.0",
                "protocol": PROTO_VERSION + 1,
                "url": "https://x/y.tar.gz",
            }),
            None,
        )
        .unwrap();
        assert!(required.is_required());
        assert_eq!(
            UpdateManifest::from_json(
                &json!({"version": "0.2.0", "protocol": 16.0, "url": "u"}),
                None
            )
            .unwrap_err(),
            UpdaterError::Format("update manifest missing version/protocol/url".to_string())
        );
    }

    #[test]
    fn manifest_changes_and_lenient_fields() {
        let base = json!({
            "version": "1.3.3",
            "protocol": PROTO_VERSION,
            "url": "https://x/y.tar.gz",
            "notes": "One line for older apps.",
        });
        let old = UpdateManifest::from_json(&base, None).unwrap();
        assert_eq!(old.changes, None);
        assert_eq!(old.notes, "One line for older apps.");

        let m = UpdateManifest::from_json(
            &json!({
                "version": "1.3.3",
                "protocol": PROTO_VERSION,
                "url": "https://x/y.tar.gz",
                "notes": "One line for older apps.",
                "changes": {
                    "added": ["Danmaku style notifications", "  ", 7],
                    "fixed": ["Various bug fixes"],
                    "later": ["unknown kinds are ignored"],
                },
            }),
            None,
        )
        .unwrap();
        assert_eq!(m.notes, "One line for older apps.");
        let changes = m.changes.as_ref().unwrap();
        assert_eq!(changes.added, vec!["Danmaku style notifications"]);
        assert!(changes.changed.is_empty());
        assert_eq!(changes.fixed, vec!["Various bug fixes"]);
        assert_eq!(changes.len(), 2);
        assert!(!changes.is_empty());
        let round_trip = ReleaseChanges::from_json(&changes.to_json()).unwrap();
        assert_eq!(round_trip.to_json(), changes.to_json());
        assert_eq!(
            round_trip.to_json(),
            json!({
                "added": ["Danmaku style notifications"],
                "changed": [],
                "fixed": ["Various bug fixes"],
            })
        );

        for junk in [
            json!(null),
            json!("text"),
            json!([]),
            json!({}),
            json!({"added": "no list"}),
        ] {
            let m = UpdateManifest::from_json(
                &json!({
                    "version": "1.3.3",
                    "protocol": PROTO_VERSION,
                    "url": "https://x/y.tar.gz",
                    "changes": junk,
                }),
                None,
            )
            .unwrap();
            assert_eq!(m.changes, None);
        }
        let notes_non_string = UpdateManifest::from_json(
            &json!({
                "version": "1.3.3",
                "protocol": PROTO_VERSION,
                "url": "https://x/y.tar.gz",
                "notes": 3,
            }),
            None,
        )
        .unwrap();
        assert_eq!(notes_non_string.notes, "");
        assert_eq!(ReleaseChanges::default().len(), 0);
        assert!(ReleaseChanges::default().is_empty());
    }

    #[test]
    fn manifest_selects_asset_for_platform() {
        let json = json!({
            "version": "0.2.2",
            "protocol": PROTO_VERSION,
            "url": "https://x/linux.tar.gz",
            "assets": {
                "linux-x64": "https://x/linux.tar.gz",
                "windows-x64": "https://x/windows.zip",
            },
        });
        assert_eq!(
            UpdateManifest::from_json(&json, Some("windows-x64"))
                .unwrap()
                .url,
            "https://x/windows.zip"
        );
        assert_eq!(
            UpdateManifest::from_json(&json, Some("linux-x64"))
                .unwrap()
                .url,
            "https://x/linux.tar.gz"
        );
        assert_eq!(
            UpdateManifest::from_json(&json, Some("macos-x64")).unwrap_err(),
            UpdaterError::Format("release 0.2.2 has no macos-x64 build".to_string())
        );
        let no_assets = json!({
            "version": "0.2.1",
            "protocol": PROTO_VERSION,
            "url": "https://x/linux.tar.gz",
        });
        assert_eq!(
            UpdateManifest::from_json(&no_assets, Some("windows-x64"))
                .unwrap()
                .url,
            "https://x/linux.tar.gz"
        );
        let non_map_assets = json!({
            "version": "0.2.1",
            "protocol": PROTO_VERSION,
            "url": "https://x/linux.tar.gz",
            "assets": ["nope"],
        });
        assert_eq!(
            UpdateManifest::from_json(&non_map_assets, Some("windows-x64"))
                .unwrap()
                .url,
            "https://x/linux.tar.gz"
        );
        let missing_protocol = json!({
            "version": "0.2.2",
            "assets": {"linux-x64": "https://x/linux.tar.gz"},
        });
        assert_eq!(
            UpdateManifest::from_json(&missing_protocol, Some("linux-x64")).unwrap_err(),
            UpdaterError::Format("release 0.2.2 has no linux-x64 build".to_string())
        );
        let sha = UpdateManifest::from_json(
            &json!({
                "version": "0.2.0",
                "protocol": PROTO_VERSION,
                "url": "https://x/y.tar.gz",
                "sha256": "abc123",
            }),
            None,
        )
        .unwrap();
        assert_eq!(sha.sha256.as_deref(), Some("abc123"));
        assert_eq!(
            UpdateManifest::from_json(
                &json!({
                    "version": "0.2.0",
                    "protocol": PROTO_VERSION,
                    "url": "https://x/y.tar.gz",
                    "sha256": "",
                }),
                None,
            )
            .unwrap()
            .sha256,
            None
        );
        let mut assets = serde_json::Map::new();
        assets.insert(
            update_platform(),
            Value::String("https://x/detected.tar.gz".to_string()),
        );
        let detected = UpdateManifest::from_json(
            &json!({
                "version": "0.2.2",
                "protocol": PROTO_VERSION,
                "url": "https://x/fallback.tar.gz",
                "assets": Value::Object(assets),
            }),
            None,
        )
        .unwrap();
        assert_eq!(detected.url, "https://x/detected.tar.gz");
    }

    #[test]
    fn channels_default_pick_and_stable_behind() {
        assert_eq!(UpdateChannel::from_name("dev"), Some(UpdateChannel::Dev));
        assert_eq!(
            UpdateChannel::from_name("stable"),
            Some(UpdateChannel::Stable)
        );
        assert_eq!(UpdateChannel::from_name("beta"), None);
        assert_eq!(UpdateChannel::Dev.as_str(), "dev");
        assert_eq!(UpdateChannel::Stable.to_string(), "stable");
        assert_eq!(default_update_channel("1.4.0-dev.3"), UpdateChannel::Dev);
        assert_eq!(default_update_channel("1.4.0"), UpdateChannel::Stable);
        assert_eq!(default_update_channel("0.0.0-dev"), UpdateChannel::Stable);
        let pick = |channel: UpdateChannel, stable: Option<&str>, dev: Option<&str>| {
            let stable_manifest = stable.map(manifest);
            let dev_manifest = dev.map(manifest);
            pick_manifest(channel, stable_manifest.as_ref(), dev_manifest.as_ref())
                .map(|picked| picked.version)
        };
        assert_eq!(
            pick(UpdateChannel::Dev, Some("1.4.0"), Some("1.4.0-dev.3")),
            Some("1.4.0".to_string())
        );
        assert_eq!(
            pick(UpdateChannel::Dev, Some("1.4.0"), Some("1.4.1-dev.1")),
            Some("1.4.1-dev.1".to_string())
        );
        assert_eq!(
            pick(UpdateChannel::Dev, Some("1.3.2"), Some("1.4.0-dev.3")),
            Some("1.4.0-dev.3".to_string())
        );
        assert_eq!(
            pick(UpdateChannel::Dev, None, Some("1.4.0-dev.3")),
            Some("1.4.0-dev.3".to_string())
        );
        assert_eq!(
            pick(UpdateChannel::Dev, Some("1.3.2"), None),
            Some("1.3.2".to_string())
        );
        assert_eq!(
            pick(UpdateChannel::Stable, Some("1.3.2"), Some("1.4.0-dev.3")),
            Some("1.3.2".to_string())
        );
        assert_eq!(pick(UpdateChannel::Stable, None, None), None);
        assert!(is_stable_behind("1.4.0-dev.3", &manifest("1.3.2")));
        assert!(!is_stable_behind("1.4.0-dev.3", &manifest("1.4.0")));
        assert!(!is_stable_behind("1.3.2", &manifest("1.3.1")));
        assert!(!is_stable_behind("1.4.0-dev.3", &manifest("1.4.0-dev.2")));
    }

    #[test]
    fn notes_and_platform_helpers() {
        let required =
            UpdateManifest::new("2.0.0", PROTO_VERSION as i64 + 1, "https://x/y.tar.gz", "");
        assert_eq!(
            required_update_note(&required),
            format!(
                "Required update: servers on 2.0.0 speak protocol {}, this build speaks {PROTO_VERSION} and cannot join them.",
                PROTO_VERSION as i64 + 1
            )
        );
        assert_eq!(
            app_restart_note("1.2.3"),
            "updated to 1.2.3 — restart the app to use it."
        );
        assert_eq!(
            server_restart_note("1.2.3"),
            "updated to 1.2.3 — restart the server to run 1.2.3."
        );
        let server_options = UpgradeOptions::server(true);
        assert_eq!(server_options.program, SERVER_BINARY_NAME);
        assert!(server_options.check_only);
        assert_eq!(
            (server_options.restart_note.unwrap())("1.2.3"),
            "updated to 1.2.3 — restart the server to run 1.2.3."
        );
        assert_eq!(update_platform_for("linux"), "linux-x64");
        assert_eq!(platform_key("linux", "x86_64"), "linux-x64");
        assert_eq!(platform_key("linux", "aarch64"), "linux-arm64");
        assert_eq!(platform_key("windows", "riscv64"), "windows-riscv64");
        assert!(!current_executable_path().ends_with(" (deleted)"));
    }

    #[test]
    fn dev_build_detection() {
        assert!(is_dev_build("1.1.3-dev.4"));
        assert!(is_dev_build("1.4.0-dev.3"));
        assert!(!is_dev_build("0.0.0-dev"));
        assert!(!is_dev_build("1.4.0"));
        assert!(!is_dev_build("1.1.3-dev"));
    }

    #[test]
    fn binary_names_and_basename() {
        assert_eq!(
            renamed_binary("watch_together"),
            Some("starsync".to_string())
        );
        assert_eq!(
            renamed_binary("watch_together.exe"),
            Some("starsync.exe".to_string())
        );
        assert_eq!(
            renamed_binary("watch_together.EXE"),
            Some("starsync.EXE".to_string())
        );
        assert_eq!(
            renamed_binary("watch-together-server"),
            Some("starsync-server".to_string())
        );
        assert_eq!(
            renamed_binary("watch-together-server.exe"),
            Some("starsync-server.exe".to_string())
        );
        assert_eq!(renamed_binary("starsync"), None);
        assert_eq!(renamed_binary("other.exe"), None);
        assert_eq!(basename("/a/b/watch_together"), "watch_together");
        assert_eq!(basename(r"C:\x\watch_together.exe"), "watch_together.exe");
        assert_eq!(basename("plain"), "plain");
        assert_eq!(basename("/a/b/"), "");
    }

    #[test]
    fn relaunch_executable_maps_old_names() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["starsync", "starsync.exe", "starsync-server"] {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        let base = dir.path().to_string_lossy();
        assert_eq!(
            relaunch_executable(&format!("{base}/watch_together")),
            format!("{base}/starsync")
        );
        assert_eq!(
            relaunch_executable(&format!("{base}/watch_together.exe")),
            format!("{base}/starsync.exe")
        );
        assert_eq!(
            relaunch_executable(&format!("{base}/watch-together-server")),
            format!("{base}/starsync-server")
        );
        assert_eq!(
            relaunch_executable(&format!("{base}/starsync")),
            format!("{base}/starsync")
        );
        assert_eq!(
            relaunch_executable(&format!("{base}/other")),
            format!("{base}/other")
        );
        let empty = tempfile::tempdir().unwrap();
        let missing = empty.path().to_string_lossy();
        assert_eq!(
            relaunch_executable(&format!("{missing}/watch_together")),
            format!("{missing}/watch_together")
        );
        assert_eq!(
            relaunch_executable(r"C:\x\watch_together.exe"),
            r"C:\x\watch_together.exe"
        );
    }

    fn make_posix_bundle_at(root: &Path) {
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(root.join("data/old.cfg"), b"old-config").unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(root.join("lib/libgone.so"), b"lib-v1").unwrap();
        std::fs::write(root.join("watch_together"), b"binary-v1").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                root.join("watch_together"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        std::fs::write(root.join("user-notes.txt"), b"mine").unwrap();
    }

    fn fake_posix_root(base: &Path) -> PathBuf {
        let root = base.join("install");
        make_posix_bundle_at(&root);
        root
    }

    fn fake_windows_root(base: &Path) -> PathBuf {
        let root = base.join("install");
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(root.join("data/old.cfg"), b"old-config").unwrap();
        std::fs::write(root.join("watch_together.exe"), b"binary-v1").unwrap();
        std::fs::write(root.join("flutter_windows.dll"), b"dll-v1").unwrap();
        std::fs::write(root.join("user-notes.txt"), b"mine").unwrap();
        root
    }

    fn leftovers(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".update"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn find_install_root_honors_bundle_layout() {
        let work = tempfile::tempdir().unwrap();
        let root = fake_posix_root(work.path());
        assert_eq!(
            find_install_root(root.join("watch_together"), Some(false)),
            Some(root.clone())
        );
        let stray = work.path().join("stray-binary");
        std::fs::write(&stray, "x").unwrap();
        assert_eq!(find_install_root(&stray, Some(false)), None);
        let win_work = tempfile::tempdir().unwrap();
        let win = fake_windows_root(win_work.path());
        assert_eq!(
            find_install_root(win.join("watch_together.exe"), Some(true)),
            Some(win.clone())
        );
        assert_eq!(
            find_install_root(win.join("watch_together.exe"), Some(false)),
            None
        );
        let no_data = win_work.path().join("nodata");
        std::fs::create_dir_all(no_data.join("lib")).unwrap();
        std::fs::write(no_data.join("flutter_windows.dll"), "x").unwrap();
        assert_eq!(
            find_install_root(no_data.join("starsync.exe"), Some(true)),
            None
        );
    }

    #[test]
    fn safe_segments_rejects_traversal_and_drive_paths() {
        assert_eq!(
            safe_segments("starsync-0.2.0/lib/x.so").unwrap(),
            vec!["starsync-0.2.0", "lib", "x.so"]
        );
        assert_eq!(safe_segments(r"a\b/./c").unwrap(), vec!["a", "b", "c"]);
        assert_eq!(safe_segments("./").unwrap(), Vec::<String>::new());
        assert_eq!(
            safe_segments("..hidden/foo..bar").unwrap(),
            vec!["..hidden", "foo..bar"]
        );
        for bad in [
            "/etc/passwd",
            "//x",
            "C:/x",
            r"c:\x",
            "x/../../escape",
            "../x",
            "a/../b",
        ] {
            assert_eq!(
                safe_segments(bad).unwrap_err(),
                UpdaterError::Format(format!("unsafe archive entry: {bad}"))
            );
        }
    }

    #[test]
    fn wrapper_depth_rules() {
        let seg = |value: &str| safe_segments(value).unwrap();
        assert_eq!(
            wrapper_depth(&[seg("starsync-0.2.0/data/x"), seg("starsync-0.2.0/starsync"),]),
            1
        );
        assert_eq!(wrapper_depth(&[seg("data/x"), seg("lib/a")]), 0);
        assert_eq!(wrapper_depth(&[seg("starsync-0.2.0/starsync")]), 1);
        assert_eq!(wrapper_depth(&[seg("starsync-0.2.0")]), 0);
        assert_eq!(wrapper_depth(&[seg("a/x"), seg("b/y")]), 0);
        assert_eq!(wrapper_depth(&[]), 0);
        assert_eq!(wrapper_depth(&[seg("starsync-0.2.0/")]), 0);
    }

    #[test]
    fn symlink_targets_must_stay_inside_bundle() {
        let dir = ["lib".to_string()];
        assert!(link_stays_inside(&dir, "libapp.so.1"));
        assert!(link_stays_inside(&dir, "../root.txt"));
        assert!(link_stays_inside(&dir, "./a/../b"));
        assert!(link_stays_inside(&dir, "a/../../b"));
        assert!(!link_stays_inside(&dir, "../../etc/passwd"));
        assert!(!link_stays_inside(&dir, "a/../../../b"));
        assert!(!link_stays_inside(&dir, "/etc/passwd"));
        assert!(!link_stays_inside(&dir, r"a\b"));
        assert!(!link_stays_inside(&dir, "C:/outside"));
        assert!(!link_stays_inside(&dir, "C:outside"));
        assert!(!link_stays_inside(&[], "../x"));
    }

    #[test]
    fn archive_entry_reader_stops_at_the_remaining_budget() {
        assert_eq!(read_entry_bounded(&mut &b"abc"[..], 3).unwrap(), b"abc");
        assert_eq!(
            read_entry_bounded(&mut &b"abc"[..], 2).unwrap_err(),
            UpdaterError::Format("update archive expands past the size limit".to_string())
        );
    }

    #[test]
    fn download_count_rejects_oversized_and_overflowing_streams() {
        assert_eq!(bounded_download_total(MAX_DOWNLOAD_BYTES - 1, 1).unwrap(), MAX_DOWNLOAD_BYTES);
        let too_large = UpdaterError::Format("update download too large".to_string());
        assert_eq!(bounded_download_total(MAX_DOWNLOAD_BYTES, 1).unwrap_err(), too_large);
        assert_eq!(bounded_download_total(u64::MAX, 1).unwrap_err(), too_large);
    }

    #[test]
    fn old_leftover_name_pattern() {
        for name in ["foo.old", "foo.dll.old", "foo.old.123", ".old.1"] {
            assert!(is_old_leftover_name(name), "{name}");
        }
        for name in ["foo.old.", "foo.old.x", "foo.older", "old"] {
            assert!(!is_old_leftover_name(name), "{name}");
        }
    }

    fn append_file(builder: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8], mode: u32) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(data.len() as u64);
        header.set_mode(mode);
        builder.append_data(&mut header, path, data).unwrap();
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn flat_tar_gz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data, mode) in entries {
            append_file(&mut builder, path, data, *mode);
        }
        gzip(&builder.into_inner().unwrap())
    }

    fn simple_release_tar_gz(version: &str) -> Vec<u8> {
        let root = format!("starsync-{version}");
        let starsync = format!("{root}/starsync");
        let data = format!("{root}/data/fresh.cfg");
        let lib = format!("{root}/lib/libapp.so.1");
        flat_tar_gz(&[
            (starsync.as_str(), b"binary-v2".as_slice(), 0o755),
            (data.as_str(), b"fresh-config".as_slice(), 0o644),
            (lib.as_str(), b"lib-v2".as_slice(), 0o644),
        ])
    }

    #[cfg(unix)]
    fn posix_release_tar_gz(version: &str, binary: &[u8]) -> Vec<u8> {
        let root = format!("starsync-{version}");
        let mut builder = tar::Builder::new(Vec::new());
        let starsync = format!("{root}/starsync");
        let launcher = format!("{root}/watch_together");
        let update = format!("{root}/update.sh");
        let fresh = format!("{root}/data/flutter_assets/fresh.cfg");
        let lib = format!("{root}/lib/libapp.so.1");
        let link = format!("{root}/lib/libapp.so");
        append_file(&mut builder, &starsync, binary, 0o755);
        append_file(
            &mut builder,
            &launcher,
            b"#!/bin/sh\nexec ./starsync \"$@\"\n",
            0o755,
        );
        append_file(
            &mut builder,
            &update,
            b"#!/bin/sh\nexec ./starsync-server --upgrade\n",
            0o755,
        );
        append_file(&mut builder, &fresh, b"fresh-config", 0o644);
        append_file(&mut builder, &lib, b"lib-v2", 0o644);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder
            .append_link(&mut header, &link, "libapp.so.1")
            .unwrap();
        gzip(&builder.into_inner().unwrap())
    }

    fn windows_release_tar_gz(version: &str) -> Vec<u8> {
        let root = format!("starsync-{version}");
        let exe = format!("{root}/starsync.exe");
        let legacy = format!("{root}/watch_together.exe");
        let dll = format!("{root}/flutter_windows.dll");
        let fresh = format!("{root}/data/flutter_assets/fresh.cfg");
        flat_tar_gz(&[
            (exe.as_str(), b"binary-v2".as_slice(), 0o644),
            (legacy.as_str(), b"binary-v2".as_slice(), 0o644),
            (dll.as_str(), b"dll-v2".as_slice(), 0o644),
            (fresh.as_str(), b"fresh-config".as_slice(), 0o644),
        ])
    }

    fn unsafe_tar_gz_entry(name: &str) -> Vec<u8> {
        let data = b"bad";
        let mut header = tar::Header::new_gnu();
        {
            let bytes = header.as_mut_bytes();
            bytes[..name.len()].copy_from_slice(name.as_bytes());
        }
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder.append(&header, &data[..]).unwrap();
        gzip(&builder.into_inner().unwrap())
    }

    fn unsafe_symlink_tar_gz() -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder
            .append_link(&mut header, "w/lib/x.so", "../../../etc/passwd")
            .unwrap();
        gzip(&builder.into_inner().unwrap())
    }

    fn zip_with_entry(name: &str, data: &[u8], mode: u32) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .unix_permissions(mode);
        writer.start_file(name, options).unwrap();
        writer.write_all(data).unwrap();
        let cursor = writer.finish().unwrap();
        cursor.into_inner()
    }

    #[cfg(unix)]
    fn is_executable(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o100 != 0)
    }

    fn assert_posix_untouched(root: &Path) {
        assert_eq!(
            std::fs::read(root.join("watch_together")).unwrap(),
            b"binary-v1"
        );
        assert_eq!(
            std::fs::read(root.join("lib/libgone.so")).unwrap(),
            b"lib-v1"
        );
        assert_eq!(
            std::fs::read(root.join("data/old.cfg")).unwrap(),
            b"old-config"
        );
        assert!(!root.join("update.sh").exists());
        assert!(!root.join("starsync").exists());
        assert!(leftovers(root).is_empty());
        assert_eq!(std::fs::read(root.join("user-notes.txt")).unwrap(), b"mine");
    }

    #[tokio::test]
    async fn cleanup_sweeps_leftovers_and_old_files() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().join("install");
        std::fs::create_dir_all(root.join(".update-staging/x")).unwrap();
        std::fs::create_dir_all(root.join(".update-backup")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(root.join(".update-download"), b"partial").unwrap();
        std::fs::write(root.join("data/thing.dll.old"), b"o").unwrap();
        std::fs::write(root.join("data/thing.dll.old.123"), b"o").unwrap();
        std::fs::write(root.join("data/keep.oldx"), b"k").unwrap();
        std::fs::write(root.join("data/keep.txt"), b"k").unwrap();
        cleanup_update_leftovers(&root).await.unwrap();
        assert!(leftovers(&root).is_empty());
        assert!(!root.join("data/thing.dll.old").exists());
        assert!(!root.join("data/thing.dll.old.123").exists());
        assert!(root.join("data/keep.oldx").exists());
        assert!(root.join("data/keep.txt").exists());
        cleanup_update_leftovers(&root.join("missing"))
            .await
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn archive_link_cannot_redirect_a_later_file_write() {
        let work = tempfile::tempdir().unwrap();
        let stage = work.path().join("stage");
        tokio::fs::create_dir(&stage).await.unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        append_file(&mut builder, "w/inside/keep", b"keep", 0o644);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder.append_link(&mut header, "w/lib", "inside").unwrap();
        append_file(&mut builder, "w/lib/injected", b"bad", 0o644);
        let raw = gzip(&builder.into_inner().unwrap());
        assert_eq!(
            extract(&raw, &stage, true).await.unwrap_err(),
            UpdaterError::Format("unsafe symlink: archive entry collision".to_string())
        );
        assert!(!stage.join("inside/injected").exists());
    }

    #[tokio::test]
    async fn extract_flat_archive_without_wrapper() {
        let work = tempfile::tempdir().unwrap();
        let stage = work.path().join("stage");
        tokio::fs::create_dir(&stage).await.unwrap();
        let raw = flat_tar_gz(&[
            ("data/a.cfg", b"cfg".as_slice(), 0o644),
            ("bin", b"b".as_slice(), 0o755),
        ]);
        extract(&raw, &stage, false).await.unwrap();
        assert_eq!(
            tokio::fs::read(stage.join("data/a.cfg")).await.unwrap(),
            b"cfg"
        );
        assert_eq!(tokio::fs::read(stage.join("bin")).await.unwrap(), b"b");
        assert!(!stage.join("data/data").exists());
    }

    #[tokio::test]
    async fn extract_zip_strips_wrapper() {
        let work = tempfile::tempdir().unwrap();
        let stage = work.path().join("stage");
        tokio::fs::create_dir(&stage).await.unwrap();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let executable = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .unix_permissions(0o755);
        writer
            .start_file("starsync-0.2.0/starsync", executable)
            .unwrap();
        writer.write_all(b"binary-v2").unwrap();
        writer
            .add_directory(
                "starsync-0.2.0/data/",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer
            .start_file(
                "starsync-0.2.0/data/cfg",
                zip::write::SimpleFileOptions::default().unix_permissions(0o644),
            )
            .unwrap();
        writer.write_all(b"cfg-v2").unwrap();
        let raw = writer.finish().unwrap().into_inner();
        extract(&raw, &stage, false).await.unwrap();
        assert_eq!(
            tokio::fs::read(stage.join("starsync")).await.unwrap(),
            b"binary-v2"
        );
        assert_eq!(
            tokio::fs::read(stage.join("data/cfg")).await.unwrap(),
            b"cfg-v2"
        );
        assert!(!stage.join("starsync-0.2.0").exists());
    }

    #[tokio::test]
    async fn unsafe_zip_entry_is_rejected() {
        let work = tempfile::tempdir().unwrap();
        let stage = work.path().join("stage");
        tokio::fs::create_dir(&stage).await.unwrap();
        let raw = zip_with_entry("x/../../escape", b"bad", 0o644);
        assert_eq!(
            extract(&raw, &stage, false).await.unwrap_err(),
            UpdaterError::Format("unsafe archive entry: x/../../escape".to_string())
        );
        assert!(!work.path().join("escape").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extract_strips_wrapper_keeps_modes_and_symlinks() {
        let work = tempfile::tempdir().unwrap();
        let stage = work.path().join("stage");
        tokio::fs::create_dir(&stage).await.unwrap();
        let raw = posix_release_tar_gz("0.2.0", b"binary-v2");
        extract(&raw, &stage, true).await.unwrap();
        assert!(!stage.join("starsync-0.2.0").exists());
        assert_eq!(
            tokio::fs::read(stage.join("starsync")).await.unwrap(),
            b"binary-v2"
        );
        assert_eq!(
            tokio::fs::read(stage.join("data/flutter_assets/fresh.cfg"))
                .await
                .unwrap(),
            b"fresh-config"
        );
        assert_eq!(
            tokio::fs::read_link(stage.join("lib/libapp.so"))
                .await
                .unwrap(),
            PathBuf::from("libapp.so.1")
        );
        assert!(is_executable(&stage.join("starsync")));
        assert!(is_executable(&stage.join("update.sh")));
        assert!(is_executable(&stage.join("watch_together")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extract_zip_symlink() {
        let work = tempfile::tempdir().unwrap();
        let stage = work.path().join("stage");
        tokio::fs::create_dir(&stage).await.unwrap();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .unix_permissions(0o777);
        writer
            .add_symlink("starsync-0.2.0/lib/libapp.so", "libapp.so.1", options)
            .unwrap();
        writer
            .start_file(
                "starsync-0.2.0/lib/libapp.so.1",
                options.unix_permissions(0o644),
            )
            .unwrap();
        writer.write_all(b"lib-v2").unwrap();
        let raw = writer.finish().unwrap().into_inner();
        extract(&raw, &stage, true).await.unwrap();
        assert_eq!(
            tokio::fs::read_link(stage.join("lib/libapp.so"))
                .await
                .unwrap(),
            PathBuf::from("libapp.so.1")
        );
        assert_eq!(
            tokio::fs::read(stage.join("lib/libapp.so.1"))
                .await
                .unwrap(),
            b"lib-v2"
        );
    }

    #[tokio::test]
    async fn apply_rejects_unsafe_archives_and_leaves_install_untouched() {
        let work = tempfile::tempdir().unwrap();
        let root = fake_posix_root(work.path());
        let archive = work.path().join("evil.tar.gz");
        std::fs::write(&archive, unsafe_tar_gz_entry("x/../../escape")).unwrap();
        assert_eq!(
            apply_update(&archive, &root, None, Some(false), None)
                .await
                .unwrap_err(),
            UpdaterError::Format("unsafe archive entry: x/../../escape".to_string())
        );
        assert!(!work.path().join("escape").exists());
        assert!(!root.join("escape").exists());
        assert_posix_untouched(&root);

        std::fs::write(&archive, unsafe_symlink_tar_gz()).unwrap();
        assert_eq!(
            apply_update(&archive, &root, None, Some(false), None)
                .await
                .unwrap_err(),
            UpdaterError::Format("unsafe symlink: w/lib/x.so -> ../../../etc/passwd".to_string())
        );
        assert_posix_untouched(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_posix_release_layout_lands_at_root() {
        let work = tempfile::tempdir().unwrap();
        let root = fake_posix_root(work.path());
        let archive = work.path().join("u.tar.gz");
        std::fs::write(&archive, posix_release_tar_gz("0.2.0", b"binary-v2")).unwrap();
        apply_update(
            &archive,
            &root,
            Some(LEGACY_APP_BINARY_NAME),
            Some(false),
            None,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(root.join("starsync")).unwrap(), b"binary-v2");
        assert_eq!(
            std::fs::read(root.join("data/flutter_assets/fresh.cfg")).unwrap(),
            b"fresh-config"
        );
        assert!(!root.join("starsync-0.2.0").exists());
        assert!(is_executable(&root.join("starsync")));
        assert!(is_executable(&root.join("watch_together")));
        assert!(is_executable(&root.join("update.sh")));
        assert_eq!(
            std::fs::read_link(root.join("lib/libapp.so")).unwrap(),
            PathBuf::from("libapp.so.1")
        );
        assert_eq!(
            std::fs::read(root.join("lib/libapp.so.1")).unwrap(),
            b"lib-v2"
        );
        assert!(!root.join("lib/libgone.so").exists());
        assert!(!root.join("data/old.cfg").exists());
        assert_eq!(std::fs::read(root.join("user-notes.txt")).unwrap(), b"mine");
        assert!(leftovers(&root).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_posix_rolls_back_every_failing_step() {
        let work = tempfile::tempdir().unwrap();
        let archive = work.path().join("u.tar.gz");
        std::fs::write(&archive, posix_release_tar_gz("0.2.0", b"binary-v2")).unwrap();
        for (index, step) in [
            "aside:data",
            "in:data",
            "aside:lib",
            "in:starsync",
            "in:update.sh",
            "aside:watch_together",
            "in:watch_together",
        ]
        .into_iter()
        .enumerate()
        {
            let base = work.path().join(format!("case-{index}"));
            std::fs::create_dir_all(&base).unwrap();
            let root = fake_posix_root(&base);
            let mut hook = |s: &str| {
                if s == step {
                    Err(UpdaterError::FileSystem("injected".to_string()))
                } else {
                    Ok(())
                }
            };
            let error = apply_update(
                &archive,
                &root,
                Some(LEGACY_APP_BINARY_NAME),
                Some(false),
                Some(&mut hook),
            )
            .await
            .unwrap_err();
            assert!(matches!(error, UpdaterError::FileSystem(_)), "{step}");
            assert_posix_untouched(&root);
        }
    }

    #[tokio::test]
    async fn apply_rejects_archive_that_is_not_a_bundle() {
        let work = tempfile::tempdir().unwrap();
        let root = fake_posix_root(work.path());
        let archive = work.path().join("u.tar.gz");
        let raw = flat_tar_gz(&[
            ("starsync-0.2.0/starsync", b"binary-v2".as_slice(), 0o755),
            ("starsync-0.2.0/data/fresh.cfg", b"fresh".as_slice(), 0o644),
        ]);
        std::fs::write(&archive, raw).unwrap();
        assert_eq!(
            apply_update(&archive, &root, None, Some(false), None)
                .await
                .unwrap_err(),
            UpdaterError::Format(
                "archive is not a release bundle (missing data/, lib/ or binary)".to_string()
            )
        );
        assert_posix_untouched(&root);
    }

    #[tokio::test]
    async fn old_name_is_satisfied_by_new_binary() {
        let work = tempfile::tempdir().unwrap();
        let root = fake_posix_root(work.path());
        let archive = work.path().join("plain.tar.gz");
        std::fs::write(&archive, simple_release_tar_gz("0.2.0")).unwrap();
        apply_update(
            &archive,
            &root,
            Some(LEGACY_APP_BINARY_NAME),
            Some(false),
            None,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(root.join("starsync")).unwrap(), b"binary-v2");
        let unknown_work = tempfile::tempdir().unwrap();
        let unknown_root = fake_posix_root(unknown_work.path());
        let again = unknown_work.path().join("plain2.tar.gz");
        std::fs::write(&again, simple_release_tar_gz("0.3.0")).unwrap();
        assert_eq!(
            apply_update(&again, &unknown_root, Some("other"), Some(false), None)
                .await
                .unwrap_err(),
            UpdaterError::Format(
                "archive is not a release bundle (missing data/, lib/ or binary)".to_string()
            )
        );
        assert_posix_untouched(&unknown_root);
    }

    #[tokio::test]
    async fn apply_stages_inside_the_install_root() {
        let work = tempfile::tempdir().unwrap();
        let root = fake_posix_root(work.path());
        let archive = work.path().join("plain.tar.gz");
        std::fs::write(&archive, simple_release_tar_gz("0.2.0")).unwrap();
        let seen = std::cell::Cell::new(false);
        let mut hook = |_step: &str| {
            if !seen.get() {
                seen.set(root.join(STAGING_DIR).is_dir());
            }
            Ok(())
        };
        apply_update(&archive, &root, None, Some(false), Some(&mut hook))
            .await
            .unwrap();
        assert!(seen.get());
    }

    #[tokio::test]
    async fn windows_swap_applies_and_deletes_unused_old_files() {
        let work = tempfile::tempdir().unwrap();
        let root = fake_windows_root(work.path());
        let archive = work.path().join("u.tar.gz");
        std::fs::write(&archive, windows_release_tar_gz("0.2.0")).unwrap();
        apply_update(&archive, &root, None, Some(true), None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(root.join("starsync.exe")).unwrap(),
            b"binary-v2"
        );
        assert_eq!(
            std::fs::read(root.join("watch_together.exe")).unwrap(),
            b"binary-v2"
        );
        assert_eq!(
            std::fs::read(root.join("flutter_windows.dll")).unwrap(),
            b"dll-v2"
        );
        assert_eq!(
            std::fs::read(root.join("data/flutter_assets/fresh.cfg")).unwrap(),
            b"fresh-config"
        );
        assert!(!root.join("watch_together.exe.old").exists());
        assert!(!root.join("flutter_windows.dll.old").exists());
        assert!(leftovers(&root).is_empty());
        assert_eq!(std::fs::read(root.join("user-notes.txt")).unwrap(), b"mine");
        assert_eq!(
            std::fs::read(root.join("data/old.cfg")).unwrap(),
            b"old-config"
        );
    }

    #[tokio::test]
    async fn windows_swap_rolls_back() {
        let work = tempfile::tempdir().unwrap();
        let root = fake_windows_root(work.path());
        let archive = work.path().join("u.tar.gz");
        std::fs::write(&archive, windows_release_tar_gz("0.2.0")).unwrap();
        let mut hook = |step: &str| {
            if step == "in:watch_together.exe" {
                Err(UpdaterError::FileSystem("injected".to_string()))
            } else {
                Ok(())
            }
        };
        let error = apply_update(&archive, &root, None, Some(true), Some(&mut hook))
            .await
            .unwrap_err();
        assert!(matches!(error, UpdaterError::FileSystem(_)));
        assert_eq!(
            std::fs::read(root.join("watch_together.exe")).unwrap(),
            b"binary-v1"
        );
        assert_eq!(
            std::fs::read(root.join("flutter_windows.dll")).unwrap(),
            b"dll-v1"
        );
        assert!(!root.join("data/flutter_assets/fresh.cfg").exists());
        assert!(!root.join("starsync.exe").exists());
        assert!(!root.join("flutter_windows.dll.old").exists());
        assert!(!root.join("watch_together.exe.old").exists());
        assert!(leftovers(&root).is_empty());
    }
}
