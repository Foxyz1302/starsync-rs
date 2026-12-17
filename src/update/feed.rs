//! The Flutter publisher's detached signature format (signing.dart).
//! This client requires a different product and raw executable assets.
//! A valid Flutter archive must never replace a Rune executable.
use super::Result;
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

fn fetch(address: &str, limit: usize) -> Result<Vec<u8>> {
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

fn signed(key: &str, data: &[u8], sig: &[u8]) -> Result<Value> {
    let key = UnparsedPublicKey::new(&ED25519, decode(key, 32).ok_or(REFUSED)?);
    let verified = std::str::from_utf8(sig)
        .map_err(|_| REFUSED)?
        .lines()
        .filter_map(|line| decode(line, 64))
        .any(|signature| key.verify(data, &signature).is_ok());
    if !verified {
        return Err(REFUSED);
    }
    let value: Value = serde_json::from_slice(data).map_err(|_| INVALID)?;
    if value["product"] != "starsync-rs" || value["schema"] != 1 {
        return Err(INVALID);
    }
    Ok(value)
}

fn document(get: &impl Fn(&str, usize) -> Result<Vec<u8>>, key: &str, url: &str) -> Result<Value> {
    if !https(url) {
        return Err("Use an HTTPS update address without credentials, query or fragment.");
    }
    let body = get(url, 256 * 1024)?;
    let signature = get(&format!("{url}.sig"), 4096).map_err(|_| REFUSED)?;
    signed(key, &body, &signature)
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
    check_with(
        fetch,
        PUBLIC_KEY,
        platform()?,
        crate::sync::APP_VERSION,
        dev,
        mirror,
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
    let current = Version::parse(current).map_err(|_| "Cannot compare this build's version.")?;
    let config = if mirror.is_empty() {
        None
    } else {
        let config = document(&get, key, mirror)?;
        if !config["updates"].is_object() {
            return Err(INVALID);
        }
        Some(config)
    };
    let mut best: Option<Release> = None;
    let mut found = false;
    let mut unavailable = MISSING;
    for channel in if dev {
        &["stable", "dev"][..]
    } else {
        &["stable"][..]
    } {
        let mut urls = Vec::new();
        if let Some(config) = &config {
            for item in config["updates"][channel]
                .as_array()
                .ok_or(INVALID)?
                .iter()
                .take(3)
            {
                urls.push(item.as_str().ok_or(INVALID)?.to_owned());
            }
        }
        let name = if *channel == "stable" {
            "manifest.json"
        } else {
            "manifest-dev.json"
        };
        urls.push(format!("{ROOT}/{name}"));
        for url in urls {
            let doc = match document(&get, key, &url) {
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
