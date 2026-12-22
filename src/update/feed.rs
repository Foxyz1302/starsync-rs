//! The Flutter publisher's detached signature format (signing.dart).
//! This client requires a different product and raw executable assets.
//! A valid Flutter archive must never replace a Rune executable.
use super::{
    Result, UpdateChannel,
    notes::{ReleaseChanges, ReleaseNotes, release_highlights},
    remote::{self, RemoteConfig, RemoteConfigSource},
};
use crate::state::settings::{base64_decode, base64_encode};
use ring::signature::{ED25519, UnparsedPublicKey};
use semver::Version;
use serde_json::Value;
use std::{cmp::Ordering, io::Read, path::PathBuf, time::Duration};

pub const MAX_BYTES: u64 = 512 * 1024 * 1024;
const ROOT: &str = "https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates";
const REFUSED: &str = "Update refused: it is not signed by Starsync's developer";
const INVALID: &str = "Update refused: invalid Starsync RS release metadata.";
const NO_ASSET: &str = "No update for this platform.";
const MISSING: &str = "No signed release feed is available for this channel.";
// distribution.dart public key. Forks pin their own at build time.
// The mirror and the signed document cannot choose the verification key.
pub const PUBLIC_KEY: &str = match option_env!("STARSYNC_UPDATE_PUBLIC_KEY") {
    Some(key) => key,
    None => "+uteUAH5TdDH7P3dFdf/hxw6IuSsB0aXIsBp9EcvmVk=",
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Bundle {
    pub url: String,
    pub bytes: u64,
    pub sha256: String,
    /// Only set by the fixed GitHub Actions source, never a signed feed.
    pub actions_id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Release {
    pub version: Version,
    pub protocol: u64,
    pub notes: String,
    pub changes: Option<ReleaseChanges>,
    pub highlights: Vec<String>,
    /// Raw executable for signed feeds, or the artifact link for Actions.
    pub url: String,
    pub digest: String,
    pub bytes: u64,
    /// Whole-install archive for Actions or a signed bundle manifest.
    pub bundle: Option<Bundle>,
}

impl Release {
    pub(crate) fn is_actions(&self) -> bool {
        self.bundle.as_ref().is_some_and(|b| b.actions_id.is_some())
    }

    pub(crate) fn newer_than(&self, current: &str) -> bool {
        // The local, unstamped build uses -rune, which sorts above -dev.N.
        if self.is_actions() && current == concat!(env!("CARGO_PKG_VERSION"), "-rune") {
            return is_newer_version(concat!(env!("CARGO_PKG_VERSION"), "-dev.0"), &self.version);
        }
        is_newer_version(current, &self.version)
    }

    /// Newer wire protocol: this build cannot join servers running it.
    pub(crate) fn is_required(&self) -> bool {
        self.protocol > starsync_core::constants::PROTO_VERSION as u64
    }

    pub(crate) fn notes(&self) -> ReleaseNotes {
        ReleaseNotes::of(self)
    }
}

pub(crate) fn platform() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("linux-x64"),
        ("windows", "x86_64") => Ok("windows-x64"),
        _ => Err("No signed updates for this platform."),
    }
}

pub(crate) fn https(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|u| {
        u.scheme() == "https"
            && u.host_str().is_some()
            && u.username().is_empty()
            && u.password().is_none()
            && u.fragment().is_none()
            && u.query().is_none()
    })
}

pub fn agent(seconds: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(5)
        .timeout_global(Some(Duration::from_secs(seconds)))
        .user_agent("Starsync-RS updater")
        .build()
        .new_agent()
}

pub(super) fn fetch(address: &str, limit: usize) -> Result<Vec<u8>> {
    let mut res = agent(12).get(address).call().map_err(|_| MISSING)?;
    if res.status().as_u16() != 200 {
        return Err(MISSING);
    }
    let mut data = Vec::new();
    res.body_mut()
        .as_reader()
        .take(limit as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| MISSING)?;
    if data.len() > limit {
        return Err(INVALID);
    }
    Ok(data)
}

fn decode(text: &str, len: usize) -> Option<Vec<u8>> {
    let data = base64_decode(text.trim())?;
    (data.len() == len && base64_encode(&data) == text.trim()).then_some(data)
}

pub(super) fn decode_public_key(key: &str) -> Option<Vec<u8>> {
    decode(key, 32)
}

/// Index of the key (oldest first) that made a signature in `sig` (one
/// base64 signature per line, signing.dart `verifyDetached`); the last
/// matching key wins so a handover retires the keys before it.
pub(super) fn verify_detached(data: &[u8], sig: &[u8], keys: &[String]) -> Option<usize> {
    let sigs: Vec<Vec<u8>> = String::from_utf8_lossy(sig)
        .split(['\n', '\r'])
        .filter_map(|line| decode(line, 64))
        .collect();
    for (index, key) in keys.iter().enumerate().rev() {
        let Some(key) = decode(key, 32) else { continue };
        let key = UnparsedPublicKey::new(&ED25519, key);
        if sigs
            .iter()
            .any(|signature| key.verify(data, signature).is_ok())
        {
            return Some(index);
        }
    }
    None
}

fn signed_with(keys: &[String], data: &[u8], sig: &[u8]) -> Result<Value> {
    if verify_detached(data, sig, keys).is_none() {
        return Err(REFUSED);
    }
    let value: Value = serde_json::from_slice(data).map_err(|_| INVALID)?;
    if value["product"] != "starsync-rs" || value["schema"] != 1 {
        return Err(INVALID);
    }
    Ok(value)
}

fn signed(key: &str, data: &[u8], sig: &[u8]) -> Result<Value> {
    signed_with(&[key.to_owned()], data, sig)
}

fn document(
    get: &impl Fn(&str, usize) -> Result<Vec<u8>>,
    keys: &[String],
    url: &str,
) -> Result<Value> {
    if !https(url) {
        return Err("Use an HTTPS update address without credentials, query or fragment.");
    }
    let body = get(url, 256 * 1024)?;
    let signature = get(&format!("{url}.sig"), 4096).map_err(|_| REFUSED)?;
    signed_with(keys, &body, &signature)
}

pub(super) fn hex_sha(value: &str) -> Result<String> {
    if value.len() == 64 && value.bytes().all(|c| c.is_ascii_hexdigit()) {
        Ok(value.to_ascii_lowercase())
    } else {
        Err(INVALID)
    }
}

fn release(value: &Value, channel: &str, platform: &str) -> Result<Release> {
    if value["artifact"] != "executable" || value["channel"] != channel {
        return Err(INVALID);
    }
    let version = Version::parse(value["version"].as_str().ok_or(INVALID)?).map_err(|_| INVALID)?;
    if (channel == "stable") != version.pre.is_empty() {
        return Err(INVALID);
    }
    let protocol = value["protocol"]
        .as_u64()
        .filter(|p| *p > 0)
        .ok_or(INVALID)?;
    let url = value["assets"][platform].as_str().ok_or(NO_ASSET)?;
    let digest = value["assetSha256"][platform].as_str().ok_or(INVALID)?;
    let bytes = value["assetBytes"][platform]
        .as_u64()
        .filter(|n| (1..=MAX_BYTES).contains(n))
        .ok_or(INVALID)?;
    if !https(url) {
        return Err(INVALID);
    }
    let digest = hex_sha(digest)?;
    let bundle = match value.get("bundles") {
        None | Some(Value::Null) => None,
        Some(Value::Object(bundles)) => match bundles.get(platform) {
            None => None,
            Some(Value::Object(entry)) => {
                let url = entry.get("url").and_then(Value::as_str).ok_or(INVALID)?;
                let sha = entry.get("sha256").and_then(Value::as_str).ok_or(INVALID)?;
                let bytes = entry
                    .get("bytes")
                    .and_then(Value::as_u64)
                    .filter(|n| (1..=MAX_BYTES).contains(n))
                    .ok_or(INVALID)?;
                if !https(url) {
                    return Err(INVALID);
                }
                Some(Bundle {
                    actions_id: None,
                    url: url.to_owned(),
                    bytes,
                    sha256: hex_sha(sha)?,
                })
            }
            Some(_) => return Err(INVALID),
        },
        Some(_) => return Err(INVALID),
    };
    let notes = value["notes"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(1200)
        .collect();
    Ok(Release {
        version,
        protocol,
        notes,
        changes: value
            .get("changes")
            .and_then(ReleaseChanges::from_json),
        highlights: release_highlights(value.get("highlights")),
        url: url.into(),
        digest,
        bytes,
        bundle,
    })
}

/// Checks the feed for `channel` and returns the latest manifest on it
/// (newer than, equal to or older than [current] — the controller decides
/// how to present it). `mirror` is Settings → Updates → More, "Config
/// address"; empty: only the signed config's / built-in addresses.
pub(crate) fn check(
    channel: UpdateChannel,
    mirror: &str,
    current: &str,
    config_dir: Option<PathBuf>,
) -> Result<Release> {
    if channel == UpdateChannel::Actions {
        return super::actions::check(platform()?, &fetch);
    }
    let mut source = RemoteConfigSource::with_defaults(config_dir, Some(mirror.to_owned()));
    let config = source.refresh();
    let keys = source.keys().to_vec();
    check_resolved(
        &fetch,
        &keys,
        platform()?,
        current,
        channel,
        &config,
    )
}

fn check_with(
    get: impl Fn(&str, usize) -> Result<Vec<u8>>,
    key: &str,
    platform: &str,
    current: &str,
    channel: UpdateChannel,
    mirror: &str,
) -> Result<Release> {
    let mut source = RemoteConfigSource::new(
        None,
        Some(mirror.to_owned()),
        vec![key.to_owned()],
        vec![remote::CONFIG_URL.to_owned()],
        RemoteConfig::built_in(),
    );
    let config = source.refresh_with(&get);
    let keys = source.keys().to_vec();
    check_resolved(&get, &keys, platform, current, channel, &config)
}

fn check_resolved(
    get: &impl Fn(&str, usize) -> Result<Vec<u8>>,
    keys: &[String],
    platform: &str,
    current: &str,
    channel: UpdateChannel,
    config: &RemoteConfig,
) -> Result<Release> {
    let _current = Version::parse(current).map_err(|_| "Cannot compare this build's version.")?;
    let mut stable: Option<Release> = None;
    let mut dev: Option<Release> = None;
    let mut found = false;
    let mut unavailable = MISSING;
    let channels: &[UpdateChannel] = if channel == UpdateChannel::Dev {
        &[UpdateChannel::Stable, UpdateChannel::Dev]
    } else {
        &[UpdateChannel::Stable]
    };
    for &ch in channels {
        let configured = if ch == UpdateChannel::Stable {
            &config.stable
        } else {
            &config.dev
        };
        let mut urls: Vec<String> = configured.iter().take(3).cloned().collect();
        let fallback = if ch == UpdateChannel::Stable {
            format!("{ROOT}/manifest.json")
        } else {
            format!("{ROOT}/manifest-dev.json")
        };
        if !urls.iter().any(|url| url == &fallback) {
            urls.push(fallback);
        }
        for url in urls {
            let doc = match document(get, keys, &url) {
                Err(MISSING) => continue,
                result => result?,
            };
            let candidate = match release(&doc, ch.as_str(), platform) {
                Err(NO_ASSET) => {
                    unavailable = NO_ASSET;
                    continue;
                }
                result => result?,
            };
            found = true;
            match ch {
                UpdateChannel::Stable => stable = Some(candidate),
                UpdateChannel::Dev => dev = Some(candidate),
                UpdateChannel::Actions => return Err(INVALID),
            }
            break;
        }
    }
    if !found {
        return Err(unavailable);
    }
    let chosen = match channel {
        UpdateChannel::Actions => return Err(INVALID),
        UpdateChannel::Stable => stable.ok_or(unavailable)?,
        UpdateChannel::Dev => match (stable, dev) {
            (Some(stable), Some(dev)) => {
                if dev.version.cmp_precedence(&stable.version) == Ordering::Greater {
                    dev
                } else {
                    stable
                }
            }
            (Some(stable), None) => stable,
            (None, Some(dev)) => dev,
            (None, None) => return Err(unavailable),
        },
    };
    Ok(chosen)
}

/// CLI check path: signed config refresh (optional saved dir/mirror) plus
/// manifest fetch for [channel], with optional test address/key overrides.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fetch_latest_with(
    get: &dyn Fn(&str, usize) -> Result<Vec<u8>>,
    keys: Vec<String>,
    platform: &str,
    current: &str,
    channel: UpdateChannel,
    config_dir: Option<PathBuf>,
    extra_config_url: Option<String>,
    manifest_urls: Option<Vec<String>>,
    dev_urls: Option<Vec<String>>,
) -> Result<Release> {
    if channel == UpdateChannel::Actions {
        return super::actions::check(platform, get);
    }
    let mut source = RemoteConfigSource::new(
        config_dir,
        extra_config_url,
        keys,
        vec![remote::CONFIG_URL.to_owned()],
        RemoteConfig::built_in(),
    );
    let mut config = source.refresh_with(|url, limit| get(url, limit));
    let keys = source.keys().to_vec();
    if let Some(urls) = manifest_urls {
        config.stable = urls;
    }
    if let Some(urls) = dev_urls {
        config.dev = urls;
    }
    let fetch = |url: &str, limit: usize| get(url, limit);
    check_resolved(&fetch, &keys, platform, current, channel, &config)
}

/// The latest stable release when it is older than this test build
/// (`stableToGoBackTo`); `None` when it is not, or the check failed.
pub(crate) fn stable_to_go_back_to(
    mirror: &str,
    current: &str,
    config_dir: Option<PathBuf>,
) -> Option<Release> {
    let mut source = RemoteConfigSource::with_defaults(config_dir, Some(mirror.to_owned()));
    let config = source.refresh();
    let keys = source.keys().to_vec();
    let platform = platform().ok()?;
    let release = check_resolved(
        &fetch,
        &keys,
        platform,
        current,
        UpdateChannel::Stable,
        &config,
    )
    .ok()?;
    is_stable_behind(current, &release).then_some(release)
}

/// Whether `latest` is newer than `current` by semver precedence (build
/// metadata ignored; a release outranks its prereleases).
pub(crate) fn is_newer_version(current: &str, latest: &Version) -> bool {
    Version::parse(current).is_ok_and(|current| latest.cmp_precedence(&current).is_gt())
}

/// A stable `latest` older than this running test build: offered only
/// after asking ("Go back to stable X?"), never as an update.
pub(crate) fn is_stable_behind(current_version: &str, latest: &Release) -> bool {
    if !super::is_dev_build(current_version) || super::is_dev_build(&latest.version.to_string()) {
        return false;
    }
    Version::parse(current_version)
        .is_ok_and(|current| latest.version.cmp_precedence(&current) == Ordering::Less)
}

#[cfg(test)]
mod tests;
