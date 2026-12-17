//! The Flutter publisher's detached signature format (signing.dart).
//! This client requires a different product and raw executable assets.
//! A valid Flutter archive must never replace a Rune executable.
use super::{
    Result,
    remote::{self, RemoteConfig, RemoteConfigSource},
};
use crate::state::settings::{base64_decode, base64_encode};
use ring::signature::{ED25519, UnparsedPublicKey};
use semver::Version;
use serde_json::Value;
use std::{io::Read, time::Duration};

pub const MAX_BYTES: u64 = 512 * 1024 * 1024;
const ROOT: &str = "https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates";
const REFUSED: &str = "Update refused. The publisher signature is missing or invalid.";
const INVALID: &str = "Update refused. Invalid Starsync RS release metadata.";
const NO_ASSET: &str = "No update for this platform.";
const MISSING: &str = "No signed release feed is available for this channel.";
// distribution.dart public key. Forks pin their own at build time.
// The mirror and the signed document cannot choose the verification key.
pub const PUBLIC_KEY: &str = match option_env!("STARSYNC_UPDATE_PUBLIC_KEY") {
    Some(key) => key,
    None => "+uteUAH5TdDH7P3dFdf/hxw6IuSsB0aXIsBp9EcvmVk=",
};

#[derive(Clone, Debug)]
pub struct Release {
    pub version: Version,
    pub protocol: u64,
    pub notes: String,
    pub url: String,
    pub digest: String,
    pub bytes: u64,
}

pub fn platform() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("linux-x64"),
        ("windows", "x86_64") => Ok("windows-x64"),
        _ => Err("No signed updates for this platform."),
    }
}

pub fn https(value: &str) -> bool {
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
    if !https(url) || digest.len() != 64 || !digest.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(INVALID);
    }
    Ok(Release {
        version,
        protocol,
        url: url.into(),
        bytes,
        digest: digest.to_ascii_lowercase(),
        notes: value["notes"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(1200)
            .collect(),
    })
}

pub fn check(dev: bool, mirror: &str) -> Result<Option<Release>> {
    let mut source = RemoteConfigSource::with_defaults(
        Some(crate::platform::paths::data_dir_current()),
        Some(mirror.to_owned()),
    );
    let config = source.refresh();
    let keys = source.keys().to_vec();
    check_resolved(
        &fetch,
        &keys,
        platform()?,
        crate::sync::APP_VERSION,
        dev,
        &config,
    )
}

fn check_with(
    get: impl Fn(&str, usize) -> Result<Vec<u8>>,
    key: &str,
    platform: &str,
    current: &str,
    dev: bool,
    mirror: &str,
) -> Result<Option<Release>> {
    let mut source = RemoteConfigSource::new(
        None,
        Some(mirror.to_owned()),
        vec![key.to_owned()],
        vec![remote::CONFIG_URL.to_owned()],
        RemoteConfig::built_in(),
    );
    let config = source.refresh_with(&get);
    let keys = source.keys().to_vec();
    check_resolved(&get, &keys, platform, current, dev, &config)
}

fn check_resolved(
    get: &impl Fn(&str, usize) -> Result<Vec<u8>>,
    keys: &[String],
    platform: &str,
    current: &str,
    dev: bool,
    config: &RemoteConfig,
) -> Result<Option<Release>> {
    let current = Version::parse(current).map_err(|_| "Cannot compare this build's version.")?;
    let mut best: Option<Release> = None;
    let mut found = false;
    let mut unavailable = MISSING;
    for channel in if dev {
        &["stable", "dev"][..]
    } else {
        &["stable"][..]
    } {
        let configured = if *channel == "stable" {
            &config.stable
        } else {
            &config.dev
        };
        let mut urls: Vec<String> = configured.iter().take(3).cloned().collect();
        let fallback = if *channel == "stable" {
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
            let candidate = match release(&doc, channel, platform) {
                Err(NO_ASSET) => {
                    unavailable = NO_ASSET;
                    continue;
                }
                result => result?,
            };
            found = true;
            if candidate.version.cmp_precedence(&current).is_gt()
                && best
                    .as_ref()
                    .is_none_or(|b| candidate.version.cmp_precedence(&b.version).is_gt())
            {
                best = Some(candidate);
            }
            break;
        }
    }
    if !found {
        return Err(unavailable);
    }
    Ok(best)
}

#[cfg(test)]
mod tests;
