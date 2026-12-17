use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::json;
use std::collections::HashMap;

fn pair() -> Ed25519KeyPair {
    let pkcs = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
    Ed25519KeyPair::from_pkcs8(pkcs.as_ref()).unwrap()
}
fn manifest(version: &str, channel: &str) -> Value {
    json!({"schema":1,"product":"starsync-rs","artifact":"executable","protocol":17,
 "channel":channel,"version":version,"assets":{"linux-x64":"https://example.org/app"},
 "assetBytes":{"linux-x64":30},"assetSha256":{"linux-x64":"ab".repeat(32)}})
}
fn publish(files: &mut HashMap<String, Vec<u8>>, url: &str, pair: &Ed25519KeyPair, value: Value) {
    let data = serde_json::to_vec(&value).unwrap();
    let sig = base64_encode(pair.sign(&data).as_ref());
    files.insert(url.into(), data);
    files.insert(
        format!("{url}.sig"),
        format!("invalid\n{sig}\n").into_bytes(),
    );
}
#[test]
fn detached_signature_binds_exact_bytes_product_and_key() {
    let signer = pair();
    let key = base64_encode(signer.public_key().as_ref());
    let mut bytes = serde_json::to_vec(&manifest("2.0.0", "stable")).unwrap();
    let sig = base64_encode(signer.sign(&bytes).as_ref());
    assert!(signed(&key, &bytes, sig.as_bytes()).is_ok());
    for invalid in ["", "garbage", "===="] {
        assert_eq!(
            signed(&key, &bytes, invalid.as_bytes()).unwrap_err(),
            REFUSED
        )
    }
    let other = base64_encode(pair().public_key().as_ref());
    assert_eq!(signed(&other, &bytes, sig.as_bytes()).unwrap_err(), REFUSED);
    bytes.push(b' ');
    assert_eq!(signed(&key, &bytes, sig.as_bytes()).unwrap_err(), REFUSED);
    let foreign = br#"{"schema":1,"product":"starsync"}"#;
    let valid = base64_encode(signer.sign(foreign).as_ref());
    assert_eq!(
        signed(&key, foreign, valid.as_bytes()).unwrap_err(),
        INVALID
    );
}
#[test]
fn stable_dev_precedence_and_no_reinstallation() {
    let signer = pair();
    let key = base64_encode(signer.public_key().as_ref());
    let mut files = HashMap::new();
    publish(
        &mut files,
        &format!("{ROOT}/manifest.json"),
        &signer,
        manifest("1.0.0", "stable"),
    );
    publish(
        &mut files,
        &format!("{ROOT}/manifest-dev.json"),
        &signer,
        manifest("1.0.1-dev.10", "dev"),
    );
    let check = |channel, current: &str| {
        check_with(
            |url, _| files.get(url).cloned().ok_or(MISSING),
            &key,
            "linux-x64",
            current,
            channel,
            "",
        )
        .unwrap()
    };
    let same = check(UpdateChannel::Stable, "1.0.0+local");
    assert_eq!(same.version.to_string(), "1.0.0");
    assert!(!is_newer_version("1.0.0+local", &same.version));
    assert_eq!(
        check(UpdateChannel::Stable, "1.0.0-dev.1").version.to_string(),
        "1.0.0"
    );
    assert_eq!(
        check(UpdateChannel::Dev, "1.0.1-dev.9").version.to_string(),
        "1.0.1-dev.10"
    );
    let older = check(UpdateChannel::Dev, "1.0.1");
    assert_eq!(older.version.to_string(), "1.0.1-dev.10");
    assert!(!is_newer_version("1.0.1", &older.version));
    // A Windows-only prerelease must not hide an eligible Linux stable build.
    let mut other = manifest("2.0.0-dev.1", "dev");
    other["assets"] = json!({"windows-x64":"https://example.org/app.exe"});
    publish(
        &mut files,
        &format!("{ROOT}/manifest-dev.json"),
        &signer,
        other,
    );
    let selected = check_with(
        |url, _| files.get(url).cloned().ok_or(MISSING),
        &key,
        "linux-x64",
        "0.9.0",
        UpdateChannel::Dev,
        "",
    )
    .unwrap();
    assert_eq!(selected.version.to_string(), "1.0.0");
}
#[test]
fn mirror_cannot_introduce_an_unsigned_feed() {
    let signer = pair();
    let key = base64_encode(signer.public_key().as_ref());
    let mut files = HashMap::new();
    let mirror = "https://mirror.example/config.json";
    let url = "https://mirror.example/release.json";
    publish(
        &mut files,
        mirror,
        &signer,
        json!({
            "schema": 1,
            "serial": 1,
            "configUrls": [],
            "updates": {
                "stable": [url],
                "dev": ["https://mirror.example/dev.json"]
            }
        }),
    );
    publish(&mut files, url, &signer, manifest("2.0.0", "stable"));
    publish(
        &mut files,
        &format!("{ROOT}/manifest.json"),
        &signer,
        manifest("3.0.0", "stable"),
    );
    let check = |f: &HashMap<String, Vec<u8>>| {
        check_with(
            |url, _| f.get(url).cloned().ok_or(MISSING),
            &key,
            "linux-x64",
            "1.0.0",
            UpdateChannel::Stable,
            mirror,
        )
    };
    assert_eq!(check(&files).unwrap().version.to_string(), "2.0.0");
    files.remove(&format!("{url}.sig"));
    assert_eq!(check(&files).unwrap_err(), REFUSED);
    files.get_mut(mirror).unwrap().push(b' ');
    assert_eq!(check(&files).unwrap().version.to_string(), "3.0.0");
}
#[test]
fn reject_wrong_platform_channel_insecure_or_unbounded_asset() {
    let good = manifest("1.0.0", "stable");
    assert!(release(&good, "stable", "windows-x64").is_err());
    assert!(release(&good, "dev", "linux-x64").is_err());
    assert!(release(&manifest("1.0.0-rc.1", "stable"), "stable", "linux-x64").is_err());
    for (field, bad) in [
        ("assets", json!("http://example.org/x")),
        ("assets", json!("https://x:y@example.org/x")),
        ("assetBytes", json!(MAX_BYTES + 1)),
        ("assetSha256", json!("z".repeat(64))),
        ("assetSha256", Value::Null),
    ] {
        let mut data = good.clone();
        data[field]["linux-x64"] = bad;
        assert!(release(&data, "stable", "linux-x64").is_err());
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Python 3 and OpenSSL with Ed25519 support"]
fn publisher_tool_to_verified_install() {
    use std::{fs, process::Command};
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let key = dir.join("test.pem");
    let source = dir.join("release");
    let dest = dir.join("starsync-rs");
    let output = dir.join("assets");
    fs::write(&source, b"\x7fELFsynthetic-release").unwrap();
    fs::write(&dest, b"previous").unwrap();
    assert!(
        Command::new("openssl")
            .args(["genpkey", "-algorithm", "ED25519", "-out"])
            .arg(&key)
            .status()
            .unwrap()
            .success()
    );
    let signed = Command::new("python3")
        .arg("scripts/sign-update.py")
        .arg("--key")
        .arg(&key)
        .arg("--output")
        .arg(&output)
        .args([
            "--version",
            "1.2.0",
            "--base-url",
            "https://example.org/releases",
            "--linux",
        ])
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        signed.status.success(),
        "{}",
        String::from_utf8_lossy(&signed.stderr)
    );
    let key = String::from_utf8(signed.stdout).unwrap();
    let get =
        |url: &str, _| fs::read(output.join(url.rsplit('/').next().unwrap())).map_err(|_| MISSING);
    let release = check_with(
        get,
        key.trim(),
        "linux-x64",
        "1.1.0",
        UpdateChannel::Stable,
        "",
    )
    .unwrap();
    let data = get(&release.url, 0).unwrap();
    let backup = crate::update::install::install(&dest, &release, &data[..], |_| {}).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), fs::read(&source).unwrap());
    assert_eq!(fs::read(&backup).unwrap(), b"previous");
}
