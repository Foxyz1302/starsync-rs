//! `starsync-rs --upgrade` / `--check-update` (Dart `runUpgrade`,
//! `packages/core/lib/src/updater.dart`). Prints the running version,
//! checks the signed feed by default or the explicit --actions source,
//! reports or installs the verified release, and exits with Dart's codes:
//! 0 ok / already current, 1 failure, 2 not a packaged install.
use super::{
    Result, UpdateChannel, cleanup_update_leftovers, feed, find_install_root, install,
    is_refused, required_update_note,
};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub(crate) struct UpgradeOptions {
    pub current_version: String,
    /// `None`: default from the running version (Dart `defaultUpdateChannel`).
    pub channel: Option<UpdateChannel>,
    pub config_dir: Option<PathBuf>,
    pub extra_config_url: Option<String>,
    pub manifest_urls: Option<Vec<String>>,
    pub dev_urls: Option<Vec<String>>,
    pub keys: Option<Vec<String>>,
    pub platform: Option<String>,
    pub executable_path: Option<PathBuf>,
    pub install_root: Option<PathBuf>,
    pub program: String,
    pub check_only: bool,
}

impl UpgradeOptions {
    pub(crate) fn app(check_only: bool) -> Self {
        Self {
            current_version: crate::sync::APP_VERSION.to_owned(),
            channel: None,
            config_dir: None,
            extra_config_url: None,
            manifest_urls: None,
            dev_urls: None,
            keys: None,
            platform: None,
            executable_path: None,
            install_root: None,
            program: "starsync-rs".to_owned(),
            check_only,
        }
    }
}

impl Default for UpgradeOptions {
    fn default() -> Self {
        Self::app(false)
    }
}

/// Runs the CLI flow against the real HTTPS feed and stdout.
pub(crate) fn run_upgrade(options: UpgradeOptions) -> i32 {
    let get = |url: &str, limit: usize| feed::fetch(url, limit);
    let download = |url: &str,
                    dest: &Path,
                    bytes: u64,
                    sha: &str,
                    progress: &mut dyn FnMut(u8)|
     -> Result<()> {
        install::download_https(url, dest, bytes, sha, progress)
    };
    let mut stdout = std::io::stdout();
    let code = run_upgrade_with(&options, &get, &download, &mut stdout);
    let _ = stdout.flush();
    code
}

/// Testable CLI core (injected document fetch / asset download / output).
pub(crate) fn run_upgrade_with(
    options: &UpgradeOptions,
    get: &dyn Fn(&str, usize) -> Result<Vec<u8>>,
    download: &dyn Fn(&str, &Path, u64, &str, &mut dyn FnMut(u8)) -> Result<()>,
    out: &mut dyn Write,
) -> i32 {
    let out = std::cell::RefCell::new(out);
    macro_rules! line {
        ($($arg:tt)*) => {
            let _ = writeln!(out.borrow_mut(), $($arg)*);
        };
    }
    line!(
        "{} {} (proto {})",
        options.program,
        options.current_version,
        starsync_core::constants::PROTO_VERSION
    );
    let keys = options
        .keys
        .clone()
        .unwrap_or_else(|| vec![feed::PUBLIC_KEY.trim().to_owned()]);
    let channel = options
        .channel
        .unwrap_or_else(|| UpdateChannel::default_for(&options.current_version));
    let platform = match options.platform.clone() {
        Some(platform) => platform,
        None => match feed::platform() {
            Ok(platform) => platform.to_owned(),
            Err(error) => {
                line!("update check failed: {error}");
                return 1;
            }
        },
    };
    let release = match feed::fetch_latest_with(
        get,
        keys,
        &platform,
        &options.current_version,
        channel,
        options.config_dir.clone(),
        options.extra_config_url.clone(),
        options.manifest_urls.clone(),
        options.dev_urls.clone(),
    ) {
        Ok(release) => release,
        Err(error) => {
            if is_refused(error) {
                line!("{error}.");
            } else {
                line!("update check failed: {error}");
            }
            return 1;
        }
    };
    if !release.newer_than(&options.current_version) {
        line!("already up to date ({}).", release.version);
        return 0;
    }
    if release.is_actions() {
        line!("GitHub Actions update available: {}", release.version);
    } else {
        line!("update available: {} (proto {})", release.version, release.protocol);
    }
    if !release.notes.is_empty() {
        line!("{}", release.notes);
    }
    if release.is_required() {
        line!("{}", required_update_note(&release));
    }
    if options.check_only {
        return 0;
    }
    let exe = options
        .executable_path
        .clone()
        .unwrap_or_else(|| PathBuf::from(install::current_executable_path()));
    let root = match &options.install_root {
        Some(root) => Some(root.clone()),
        None => find_install_root(&exe),
    };
    let Some(root) = root else {
        line!("not a packaged install — download the tarball and update manually.");
        return 2;
    };
    cleanup_update_leftovers(&root);
    let mut say = |text: &str| {
        line!("{text}");
    };
    let mut last_pct = -1i32;
    let mut progress = |pct: u8| {
        let pct = i32::from(pct);
        if pct == 100 || pct / 10 > last_pct / 10 {
            last_pct = pct;
            line!("downloading… {pct}%");
        }
    };
    let result = install::download_and_apply_with(
        &release,
        &root,
        &exe,
        &mut progress,
        &mut say,
        download,
    );
    match result {
        Ok(installed) => {
            line!("updated to {} — restart the app to use it.", release.version);
            if installed.bundle {
                line!("If the bundled server is running (for example under systemd), restart it too.");
            } else {
                line!("The signed manifest has no bundle archive; only starsync-rs was updated. Download the full release for starsync-server, update.sh and supporting files.");
            }
            0
        }
        Err(error) => {
            line!("update failed: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::settings::base64_encode;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn pair() -> Ed25519KeyPair {
        let pkcs = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        Ed25519KeyPair::from_pkcs8(pkcs.as_ref()).unwrap()
    }

    fn signer() -> (String, Ed25519KeyPair) {
        let pair = pair();
        (base64_encode(pair.public_key().as_ref()), pair)
    }

    fn publish(files: &mut HashMap<String, Vec<u8>>, url: &str, value: Value, signer: &Ed25519KeyPair) {
        let data = serde_json::to_vec(&value).unwrap();
        let sig = format!("{}\n", base64_encode(signer.sign(&data).as_ref()));
        files.insert(url.to_owned(), data);
        files.insert(format!("{url}.sig"), sig.into_bytes());
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn sha_hex(data: &[u8]) -> String {
        use sha2::Digest as _;
        format!("{:x}", sha2::Sha256::digest(data))
    }

    fn bundle_archive() -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data, mode) in [
            ("starsync-0.2.0/starsync-rs", &b"new-app"[..], 0o755),
            ("starsync-0.2.0/starsync-server", &b"new-server"[..], 0o755),
            ("starsync-0.2.0/update.sh", &b"#!/bin/sh\necho upd\n"[..], 0o755),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(data.len() as u64);
            header.set_mode(mode);
            builder.append_data(&mut header, name, data).unwrap();
        }
        gzip(&builder.into_inner().unwrap())
    }

    fn manifest(version: &str, protocol: u64, bundle: Option<&str>, sha: &str, bytes: u64) -> Value {
        let mut value = json!({
            "schema": 1,
            "product": "starsync-rs",
            "artifact": "executable",
            "channel": if version.contains('-') { "dev" } else { "stable" },
            "protocol": protocol,
            "version": version,
            "assets": {"linux-x64": "https://example.org/starsync-rs-1.bin"},
            "assetBytes": {"linux-x64": 10},
            "assetSha256": {"linux-x64": "ab".repeat(32)},
            "notes": "test build",
            "highlights": ["A highlight"],
            "changes": {"added": ["One"], "fixed": ["Two"]},
        });
        if let Some(bundle) = bundle {
            value["bundles"] = json!({
                "linux-x64": {"url": bundle, "bytes": bytes, "sha256": sha}
            });
        }
        value
    }

    const ROOT: &str = "https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates";

    struct Fixture {
        dir: tempfile::TempDir,
        root: PathBuf,
        key: String,
        files: HashMap<String, Vec<u8>>,
        downloads: std::sync::Arc<Mutex<Vec<String>>>,
    }

    fn setup_fixture(manifest_version: &str, check_only: bool) -> (Fixture, UpgradeOptions) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("starsync-rs"), b"old").unwrap();
        std::fs::write(root.join("starsync-server"), b"old-server").unwrap();
        let (key, signer) = signer();
        let mut files = HashMap::new();
        let archive = bundle_archive();
        let sha = sha_hex(&archive);
        publish(
            &mut files,
            &format!("{ROOT}/manifest.json"),
            manifest(
                manifest_version,
                17,
                Some("https://example.org/starsync-0.2.0.tar.gz"),
                &sha,
                archive.len() as u64,
            ),
            &signer,
        );
        let _ = archive;
        let exe = root.join("starsync-rs");
        let options = UpgradeOptions {
            current_version: "0.1.0".to_owned(),
            channel: Some(UpdateChannel::Stable),
            config_dir: None,
            extra_config_url: None,
            manifest_urls: Some(vec![format!("{ROOT}/manifest.json")]),
            dev_urls: Some(vec![format!("{ROOT}/manifest-dev.json")]),
            keys: Some(vec![key.clone()]),
            platform: Some("linux-x64".to_owned()),
            executable_path: Some(exe),
            install_root: None,
            program: "starsync-rs".to_owned(),
            check_only,
        };
        (
            Fixture {
                dir,
                root,
                key,
                files,
                downloads: std::sync::Arc::new(Mutex::new(Vec::new())),
            },
            options,
        )
    }

    #[test]
    fn check_update_reports_without_installing() {
        let (fixture, options) = setup_fixture("0.2.0", true);
        let before = std::fs::read(fixture.root.join("starsync-rs")).unwrap();
        let get = |url: &str, _: usize| {
            fixture
                .files
                .get(url)
                .cloned()
                .ok_or("No signed release feed is available for this channel.")
        };
        let archive = bundle_archive();
        let download = |_: &str, _: &Path, _: u64, _: &str, _: &mut dyn FnMut(u8)| -> Result<()> {
            panic!("check-update must not download")
        };
        let mut out = Vec::new();
        let code = run_upgrade_with(&options, &get, &download, &mut out);
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("starsync-rs 0.1.0 (proto 17)"), "{text}");
        assert!(text.contains("update available: 0.2.0 (proto 17)"), "{text}");
        assert!(text.contains("test build"), "{text}");
        assert_eq!(std::fs::read(fixture.root.join("starsync-rs")).unwrap(), before);
        assert!(!fixture.root.join(".update-staging").exists());
        let _ = archive;
        let _ = fixture.key;
    }

    #[test]
    fn up_to_date_and_not_packaged_exit_codes() {
        let (fixture, options) = setup_fixture("0.1.0", false);
        let get = |url: &str, _: usize| {
            fixture
                .files
                .get(url)
                .cloned()
                .ok_or("No signed release feed is available for this channel.")
        };
        let download = |_: &str, _: &Path, _: u64, _: &str, _: &mut dyn FnMut(u8)| -> Result<()> {
            panic!("up to date must not download")
        };
        let mut out = Vec::new();
        assert_eq!(run_upgrade_with(&options, &get, &download, &mut out), 0);
        assert!(String::from_utf8(out).unwrap().contains("already up to date (0.1.0)."));

        let (fixture, mut options) = setup_fixture("0.2.0", false);
        options.install_root = None;
        options.executable_path = Some(fixture.dir.path().join("stray-binary"));
        let get = |url: &str, _: usize| {
            fixture
                .files
                .get(url)
                .cloned()
                .ok_or("No signed release feed is available for this channel.")
        };
        let download = |_: &str, _: &Path, _: u64, _: &str, _: &mut dyn FnMut(u8)| -> Result<()> {
            panic!("not packaged must not download")
        };
        let mut out = Vec::new();
        assert_eq!(run_upgrade_with(&options, &get, &download, &mut out), 2);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("not a packaged install"));
    }

    #[test]
    fn upgrade_downloads_verified_bundle_and_swaps_folder() {
        let (fixture, options) = setup_fixture("0.2.0", false);
        let archive = bundle_archive();
        let files = fixture.files.clone();
        let downloads = fixture.downloads.clone();
        let archive_for_get = archive.clone();
        let get = move |url: &str, _: usize| {
            files
                .get(url)
                .cloned()
                .ok_or("No signed release feed is available for this channel.")
        };
        let downloads_for_download = downloads.clone();
        let download = move |url: &str,
                             dest: &Path,
                             bytes: u64,
                             sha: &str,
                             progress: &mut dyn FnMut(u8)|
              -> Result<()> {
            downloads_for_download.lock().unwrap().push(url.to_owned());
            assert_eq!(bytes, archive_for_get.len() as u64);
            assert_eq!(sha, sha_hex(&archive_for_get));
            std::fs::write(dest, &archive_for_get).unwrap();
            progress(50);
            progress(100);
            Ok(())
        };
        let mut out = Vec::new();
        let code = run_upgrade_with(&options, &get, &download, &mut out);
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("verified, applying over"), "{text}");
        assert!(text.contains("updated to 0.2.0 — restart the app to use it."), "{text}");
        assert!(text.contains("restart it too"), "{text}");
        assert_eq!(std::fs::read(fixture.root.join("starsync-rs")).unwrap(), b"new-app");
        assert_eq!(
            std::fs::read(fixture.root.join("starsync-server")).unwrap(),
            b"new-server"
        );
        assert_eq!(
            std::fs::read(fixture.root.join("update.sh")).unwrap(),
            b"#!/bin/sh\necho upd\n"
        );
        assert!(!fixture.root.join(".update-staging").exists());
        assert!(!fixture.root.join(".update-download").exists());
        assert_eq!(downloads.lock().unwrap().len(), 1);
    }

    #[test]
    fn unsigned_manifest_is_refused_and_required_note_printed() {
        let (fixture, options) = setup_fixture("0.2.0", true);
        let get = |url: &str, _: usize| {
            if url.ends_with(".sig") {
                return Err("No signed release feed is available for this channel.");
            }
            fixture
                .files
                .get(url)
                .cloned()
                .ok_or("No signed release feed is available for this channel.")
        };
        let download = |_: &str, _: &Path, _: u64, _: &str, _: &mut dyn FnMut(u8)| -> Result<()> {
            panic!("unsigned manifest must not download")
        };
        let mut out = Vec::new();
        assert_eq!(run_upgrade_with(&options, &get, &download, &mut out), 1);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("not signed by Starsync's developer"), "{text}");

        let (_fixture, options) = setup_fixture("0.2.0", true);
        // Replace the manifest with a newer protocol one, re-signed.
        let archive = bundle_archive();
        let sha = sha_hex(&archive);
        let key_dir = tempfile::tempdir().unwrap();
        let root = key_dir.path().join("install");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("starsync-rs"), b"old").unwrap();
        std::fs::write(root.join("starsync-server"), b"old-server").unwrap();
        let (key, signer) = signer();
        let mut files = HashMap::new();
        publish(
            &mut files,
            &format!("{ROOT}/manifest.json"),
            manifest("0.2.0", 18, Some("https://example.org/b.tar.gz"), &sha, archive.len() as u64),
            &signer,
        );
        let options = UpgradeOptions {
            keys: Some(vec![key]),
            executable_path: Some(root.join("starsync-rs")),
            ..options
        };
        let get = |url: &str, _: usize| {
            files
                .get(url)
                .cloned()
                .ok_or("No signed release feed is available for this channel.")
        };
        let download = |_: &str, _: &Path, _: u64, _: &str, _: &mut dyn FnMut(u8)| -> Result<()> {
            panic!("required update is not installed by check-update")
        };
        let mut out = Vec::new();
        assert_eq!(run_upgrade_with(&options, &get, &download, &mut out), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("Required update: servers on 0.2.0 speak protocol 18"),
            "{text}"
        );
    }

    #[test]
    fn dev_builds_use_dev_channel_and_release_outranks_test_build() {
        let dir = tempfile::tempdir().unwrap();
        let (key, signer) = signer();
        let mut files = HashMap::new();
        publish(
            &mut files,
            &format!("{ROOT}/manifest.json"),
            manifest("1.4.0", 17, None, &"ab".repeat(32), 10),
            &signer,
        );
        publish(
            &mut files,
            &format!("{ROOT}/manifest-dev.json"),
            manifest("1.4.0-dev.3", 17, None, &"ab".repeat(32), 10),
            &signer,
        );
        let get = |url: &str, _: usize| {
            files
                .get(url)
                .cloned()
                .ok_or("No signed release feed is available for this channel.")
        };
        let download = |_: &str, _: &Path, _: u64, _: &str, _: &mut dyn FnMut(u8)| -> Result<()> {
            panic!("check only")
        };
        let mut options = UpgradeOptions {
            current_version: "1.4.0-dev.2".to_owned(),
            keys: Some(vec![key]),
            manifest_urls: Some(vec![format!("{ROOT}/manifest.json")]),
            dev_urls: Some(vec![format!("{ROOT}/manifest-dev.json")]),
            platform: Some("linux-x64".to_owned()),
            check_only: true,
            ..UpgradeOptions::default()
        };
        let mut out = Vec::new();
        assert_eq!(run_upgrade_with(&options, &get, &download, &mut out), 0);
        assert!(String::from_utf8(out).unwrap().contains("update available: 1.4.0"));
        options.current_version = "1.4.0-dev.4".to_owned();
        let mut out = Vec::new();
        assert_eq!(run_upgrade_with(&options, &get, &download, &mut out), 0);
        // stable 1.4.0 outranks 1.4.0-dev.3, so still offered.
        assert!(String::from_utf8(out).unwrap().contains("update available: 1.4.0"));
    }
}
