//! The managed yt-dlp download/update worker (Dart `YtDlp` in
//! packages/core yt_dlp.dart:465-668): find the latest release,
//! verify the download against the release's SHA2-256SUMS, install
//! atomically beside the app, and re-check at most daily.
//!
//! Every network read is bounded: sums are capped at 1 MiB, the
//! binary streams to the `.part` file with a byte cap, and no body
//! is ever collected whole. Failures come back as plain-words
//! errors (Dart `YtDlpException` texts); PATH fallback stays the
//! resolver's job (`locate_binary`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// The release tree (Dart `YtDlp.releases`).
pub const RELEASES_BASE: &str = "https://github.com/yt-dlp/yt-dlp/releases";
/// Fallback tag source when the redirect answer can't be read.
pub const RELEASES_API: &str = "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest";
/// How often a non-forced update looks for a newer release (Dart:
/// `updateEvery` from `ensure`, one day).
pub const UPDATE_EVERY_MS: i64 = 86_400_000;
/// Download cap (the real binary is ~18 MB; a stub or a hostile
/// server never fills the disk past this).
pub const MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;
/// SHA2-256SUMS bound (the real file is a few KB).
pub const MAX_SUMS_BYTES: u64 = 1024 * 1024;

/// What one download run is asked to do. The base URLs are fields
/// so tests can point the worker at a local stub server.
#[derive(Clone, Debug)]
pub struct DownloadConfig {
    pub releases_base: String,
    pub api_url: String,
    /// The managed dir (`<data>/yt-dlp` in production).
    pub dir: PathBuf,
    /// The release asset to fetch (e.g. `yt-dlp_linux`).
    pub asset: String,
    /// The on-disk binary name (`yt-dlp` / `yt-dlp.exe`).
    pub exe_name: String,
}

impl DownloadConfig {
    pub fn managed_path(&self) -> PathBuf {
        self.dir.join(&self.exe_name)
    }

    fn stamp_path(&self) -> PathBuf {
        self.dir.join("last-check")
    }
}

/// How a download run ended.
#[derive(Clone, Debug, PartialEq)]
pub enum DownloadOutcome {
    /// A binary was downloaded, verified and installed.
    Ready { version: String, path: PathBuf },
    /// The managed copy already runs the latest release.
    UpToDate { version: String },
    /// Plain-words failure (nothing installed).
    Failed(String),
}

pub(crate) enum UpdateEvent {
    Located { path: Option<PathBuf>, version: Option<String>, checking: bool },
    Finished(DownloadOutcome),
}

/// Publish the installed version before any network wait. Reuse that
/// probe only for this run and this exact path. A downloaded candidate
/// must always pass its own execution check.
pub(crate) fn probe_and_update(
    path: Option<PathBuf>,
    config: Option<&DownloadConfig>,
    force: bool,
    now_ms: i64,
    version_of: &dyn Fn(&Path) -> Option<String>,
    mut send: impl FnMut(UpdateEvent),
) {
    let version = path.as_deref().and_then(|path| {
        if let Some(cfg) = config.filter(|c| path == c.managed_path()) {
            if let Some(version) = cached_version(cfg, force, now_ms) {
                return Some(version);
            }
        }
        version_of(path)
    });
    send(UpdateEvent::Located {
        path: path.clone(),
        version: version.clone(),
        checking: config.is_some(),
    });
    if let Some(cfg) = config {
        let managed = cfg.managed_path();
        let outcome = run_download(cfg, force, now_ms, &|candidate| {
            if candidate == managed && Some(candidate) == path.as_deref() {
                version.clone()
            } else {
                version_of(candidate)
            }
        });
        send(UpdateEvent::Finished(outcome));
    }
}

/// The release asset for a platform/arch (Dart `ytDlpAssetName`,
/// yt_dlp.dart:345-353; musl Linux builds preferred when present).
pub fn asset_name(os: &str, arch: &str, musl: bool) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some(if musl { "yt-dlp_musllinux" } else { "yt-dlp_linux" }),
        ("linux", "aarch64") => {
            Some(if musl { "yt-dlp_musllinux_aarch64" } else { "yt-dlp_linux_aarch64" })
        }
        ("windows", "x86_64") => Some("yt-dlp.exe"),
        ("windows", "aarch64") => Some("yt-dlp_arm64.exe"),
        ("windows", "x86") => Some("yt-dlp_x86.exe"),
        ("macos", "x86_64") | ("macos", "aarch64") => Some("yt-dlp_macos"),
        _ => None,
    }
}

/// The on-disk name for a release asset (Dart `managedPath`).
pub fn exe_name_for_asset(asset: &str) -> &'static str {
    if asset.ends_with(".exe") { "yt-dlp.exe" } else { "yt-dlp" }
}

/// `SHA2-256SUMS` lines (`<hex>  <name>`) as name -> lowercase hex
/// (Dart `parseSha256Sums`, yt_dlp.dart:356-360).
pub fn parse_sha256_sums(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hex), Some(name)) = (parts.next(), parts.next()) else { continue };
        let name = name.strip_prefix('*').unwrap_or(name);
        if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            out.insert(name.to_owned(), hex.to_ascii_lowercase());
        }
    }
    out
}

/// Whether a non-forced check is due (Dart `_update`'s stamp rule):
/// no stamp, or the stamp is at least [`UPDATE_EVERY_MS`] old.
pub fn refresh_due(stamp_ms: Option<i64>, now_ms: i64) -> bool {
    match stamp_ms {
        None => true,
        Some(at) => now_ms - at >= UPDATE_EVERY_MS,
    }
}

/// Read the `last-check` stamp (ISO-8601 ms), if any. Bounded:
/// only the first 64 bytes are read (a stamp is ~30).
pub fn read_stamp(dir: &Path) -> Option<i64> {
    use std::io::Read as _;
    let mut text = String::new();
    std::fs::File::open(dir.join("last-check")).ok()?.take(64).read_to_string(&mut text).ok()?;
    starsync_core::parse_iso8601_utc_ms(text.trim())
}

fn write_stamp(dir: &Path, now_ms: i64) {
    let _ = std::fs::write(
        dir.join("last-check"),
        starsync_core::format_iso8601_utc_ms(now_ms),
    );
}

// A fresh stamp alone cannot tell the settings panel which version is
// installed. Reuse a successful probe only for the same managed file.
fn identity(cfg: &DownloadConfig) -> Option<String> {
    let meta = cfg.managed_path().metadata().ok()?;
    if !meta.is_file() { return None; }
    let nanos = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    Some(format!("{}-{nanos}-{}", meta.len(), cfg.exe_name))
}

fn cached_version(cfg: &DownloadConfig, force: bool, now_ms: i64) -> Option<String> {
    use std::io::Read;
    if force || refresh_due(read_stamp(&cfg.dir), now_ms) { return None; }
    let mut text = String::new();
    std::fs::File::open(cfg.dir.join("checked-version")).ok()?.take(512)
        .read_to_string(&mut text).ok()?;
    let (file, version) = text.split_once('\n')?;
    (file == identity(cfg)? && !version.is_empty() && version.len() < 128
        && !version.chars().any(char::is_control)).then(|| version.to_owned())
}

fn remember_version(cfg: &DownloadConfig, version: &str) {
    use std::io::Write;
    if let Some(file) = identity(cfg) {
        if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&cfg.dir) {
            if write!(tmp, "{file}\n{version}").is_ok() {
                let _ = tmp.persist(cfg.dir.join("checked-version"));
            }
        }
    }
}

fn http_agent(timeout: Duration, max_redirects: u32) -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(timeout))
            .max_redirects(max_redirects)
            .build(),
    )
}

/// The tag `releases/latest` redirects to (Dart `_latestTag`); the
/// GitHub API is the fallback when the redirect answer is unreadable.
fn latest_tag(cfg: &DownloadConfig) -> Result<String, String> {
    let url = format!("{}/latest", cfg.releases_base.trim_end_matches('/'));
    let agent = http_agent(Duration::from_secs(20), 0);
    let redirect_tag = match agent.get(&url).header("User-Agent", "starsync").call() {
        Ok(resp) if (300..400).contains(&resp.status().as_u16()) => resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(|loc| loc.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_owned())
            .filter(|tag| !tag.is_empty() && tag != "latest"),
        _ => None,
    };
    match redirect_tag {
        Some(tag) => Ok(tag),
        None => {
            // Redirects refused as errors (agent config variance):
            // ask the API for the same answer.
            let agent = http_agent(Duration::from_secs(20), 5);
            let text = get_bounded(&agent, &cfg.api_url, 256 * 1024)?;
            let value: serde_json::Value =
                serde_json::from_slice(&text).map_err(|e| format!("no latest release ({e})"))?;
            value
                .get("tag_name")
                .and_then(|t| t.as_str())
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| "no latest release".to_owned())
        }
    }
}

/// One GET, body bounded to [cap] bytes (plain-words errors).
fn get_bounded(agent: &ureq::Agent, url: &str, cap: u64) -> Result<Vec<u8>, String> {
    let mut resp = agent
        .get(url)
        .header("User-Agent", "starsync")
        .call()
        .map_err(|e| format!("{url}: {e}"))?;
    if resp.status().as_u16() != 200 {
        return Err(format!("{url}: HTTP {}", resp.status().as_u16()));
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match resp.body_mut().as_reader().read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() as u64 + n as u64 > cap {
                    return Err(format!("{url}: response too large"));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) => return Err(format!("{url}: {e}")),
        }
    }
    Ok(out)
}

/// Stream [url] into [part], hashing as it goes and stopping past
/// [`MAX_DOWNLOAD_BYTES`]. Returns the lowercase hex digest.
fn stream_to_file(agent: &ureq::Agent, url: &str, part: &Path) -> Result<String, String> {
    let mut resp = agent
        .get(url)
        .header("User-Agent", "starsync")
        .call()
        .map_err(|e| format!("download HTTP {e}"))?;
    if resp.status().as_u16() != 200 {
        return Err(format!("download HTTP {}", resp.status().as_u16()));
    }
    let mut file = std::fs::File::create(part)
        .map_err(|e| format!("could not write the download: {e}"))?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        match resp.body_mut().as_reader().read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n as u64;
                if total > MAX_DOWNLOAD_BYTES {
                    return Err("download too large".to_owned());
                }
                hasher.update(&buf[..n]);
                file.write_all(&buf[..n])
                    .map_err(|e| format!("could not write the download: {e}"))?;
            }
            Err(e) => return Err(format!("download failed: {e}")),
        }
    }
    let _ = file.flush();
    Ok(format!("{:x}", hasher.finalize()))
}

/// Run one download/update pass on the caller's thread (spawn it).
/// [version_of] runs `<path> --version` and returns the trimmed
/// version (injected so tests can fake a runnable binary).
/// [now_ms] is the caller's clock (epoch ms, for the stamp).
pub fn run_download(
    cfg: &DownloadConfig,
    force: bool,
    now_ms: i64,
    version_of: &dyn Fn(&Path) -> Option<String>,
) -> DownloadOutcome {
    let managed = cfg.managed_path();
    if let Some(version) = cached_version(cfg, force, now_ms) {
        return DownloadOutcome::UpToDate { version };
    }
    let managed_version = if managed.is_file() { version_of(&managed) } else { None };
    if !force && !refresh_due(read_stamp(&cfg.dir), now_ms) && managed_version.is_some() {
        let version = managed_version.unwrap();
        remember_version(cfg, &version);
        return DownloadOutcome::UpToDate { version };
    }
    let tag = match latest_tag(cfg) {
        Ok(tag) => tag,
        Err(e) => return DownloadOutcome::Failed(format!("could not download yt-dlp: {e}")),
    };
    if !force {
        if let Some(version) = &managed_version {
            if *version == tag {
                let _ = std::fs::create_dir_all(&cfg.dir);
                remember_version(cfg, version);
                write_stamp(&cfg.dir, now_ms);
                return DownloadOutcome::UpToDate { version: version.clone() };
            }
        }
    }
    let _ = std::fs::create_dir_all(&cfg.dir);
    let agent = http_agent(Duration::from_secs(180), 10);
    let base = cfg.releases_base.trim_end_matches('/');
    let sums_url = format!("{base}/download/{tag}/SHA2-256SUMS");
    let sums = match get_bounded(&agent, &sums_url, MAX_SUMS_BYTES) {
        Ok(bytes) => parse_sha256_sums(&String::from_utf8_lossy(&bytes)),
        Err(e) => return DownloadOutcome::Failed(format!("could not download yt-dlp: {e}")),
    };
    let Some(want) = sums.get(&cfg.asset) else {
        return DownloadOutcome::Failed(format!(
            "could not download yt-dlp: {} is not in the release checksums",
            cfg.asset
        ));
    };
    let part = PathBuf::from(format!("{}.part{}", managed.display(), std::process::id()));
    let asset_url = format!("{base}/download/{tag}/{}", cfg.asset);
    let cleanup = |part: &Path| {
        let _ = std::fs::remove_file(part);
    };
    let digest = match stream_to_file(&agent, &asset_url, &part) {
        Ok(d) => d,
        Err(e) => {
            cleanup(&part);
            return DownloadOutcome::Failed(format!("could not download yt-dlp: {e}"));
        }
    };
    if digest != *want {
        cleanup(&part);
        return DownloadOutcome::Failed("could not download yt-dlp: checksum mismatch".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755));
    }
    let Some(version) = version_of(&part) else {
        cleanup(&part);
        return DownloadOutcome::Failed(
            "could not download yt-dlp: the downloaded yt-dlp does not run".to_owned(),
        );
    };
    #[cfg(windows)]
    if managed.exists() {
        let _ = std::fs::remove_file(&managed);
    }
    if let Err(e) = std::fs::rename(&part, &managed) {
        cleanup(&part);
        return DownloadOutcome::Failed(format!("could not download yt-dlp: {e}"));
    }
    remember_version(cfg, &version);
    write_stamp(&cfg.dir, now_ms);
    DownloadOutcome::Ready { version, path: managed }
}

/// Production config for this machine (Dart `YtDlp(dir)` with the
/// app-support dir mapped to our data dir).
pub fn production_config() -> Option<DownloadConfig> {
    let asset = asset_name(
        std::env::consts::OS,
        std::env::consts::ARCH,
        is_musl(),
    )?;
    Some(DownloadConfig {
        releases_base: RELEASES_BASE.to_owned(),
        api_url: RELEASES_API.to_owned(),
        dir: crate::platform::paths::data_dir_current().join("yt-dlp"),
        asset: asset.to_owned(),
        exe_name: exe_name_for_asset(asset).to_owned(),
    })
}

/// Dart `_isMusl`: a `ld-musl-*` under /lib.
pub fn is_musl() -> bool {
    if std::env::consts::OS != "linux" {
        return false;
    }
    std::fs::read_dir("/lib")
        .map(|entries| {
            entries.flatten().any(|e| {
                e.file_name().to_string_lossy().starts_with("ld-musl-")
            })
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_managed_version_skips_process_until_binary_changes() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DownloadConfig {
            dir: dir.path().to_owned(), exe_name: "yt-dlp".into(),
            releases_base: String::new(), api_url: String::new(), asset: String::new(),
        };
        std::fs::write(cfg.managed_path(), b"one").unwrap();
        let now = 1_700_000_000_000;
        write_stamp(&cfg.dir, now);
        remember_version(&cfg, "v1");
        probe_and_update(Some(cfg.managed_path()), Some(&cfg), false, now + 10,
            &|_| panic!("unexpected subprocess"), |_| {});
        assert!(cached_version(&cfg, true, now).is_none());
        assert!(cached_version(&cfg, false, now + UPDATE_EVERY_MS).is_none());
        std::fs::write(cfg.managed_path(), b"changed").unwrap();
        assert!(cached_version(&cfg, false, now).is_none());
    }

    #[test]
    fn startup_reuses_the_installed_version_and_probe_only_skips_updates() {
        use std::cell::Cell;
        let dir = tempfile::tempdir().unwrap();
        let cfg = DownloadConfig {
            dir: dir.path().to_owned(), exe_name: "yt-dlp".into(),
            releases_base: String::new(), api_url: String::new(), asset: String::new(),
        };
        std::fs::write(cfg.managed_path(), b"fixture").unwrap();
        write_stamp(&cfg.dir, 1_700_000_000_000);
        for config in [None, Some(&cfg)] {
            let calls = Cell::new(0);
            let events = Cell::new(0);
            probe_and_update(Some(cfg.managed_path()), config, false, 1_700_000_000_100,
                &|_| { calls.set(calls.get() + 1); Some("v1".into()) },
                |event| {
                    match event {
                        UpdateEvent::Located { checking, version, .. } => {
                            assert_eq!(events.get(), 0);
                            assert_eq!(checking, config.is_some());
                            assert_eq!(version.as_deref(), Some("v1"));
                        }
                        UpdateEvent::Finished(DownloadOutcome::UpToDate { version }) => {
                            assert_eq!(events.get(), 1);
                            assert_eq!(version, "v1");
                        }
                        _ => panic!("unexpected update result"),
                    }
                    events.set(events.get() + 1);
                });
            assert_eq!(calls.get(), 1);
            assert_eq!(events.get(), if config.is_some() { 2 } else { 1 });
        }
    }

    #[test]
    fn asset_names_match_dart() {
        assert_eq!(asset_name("linux", "x86_64", false), Some("yt-dlp_linux"));
        assert_eq!(asset_name("linux", "x86_64", true), Some("yt-dlp_musllinux"));
        assert_eq!(asset_name("linux", "aarch64", false), Some("yt-dlp_linux_aarch64"));
        assert_eq!(asset_name("windows", "x86_64", false), Some("yt-dlp.exe"));
        assert_eq!(asset_name("windows", "aarch64", false), Some("yt-dlp_arm64.exe"));
        assert_eq!(asset_name("windows", "x86", false), Some("yt-dlp_x86.exe"));
        assert_eq!(asset_name("macos", "aarch64", false), Some("yt-dlp_macos"));
        assert_eq!(asset_name("android", "x86_64", false), None);
    }

    #[test]
    fn sums_parse_like_dart() {
        let text = "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789  yt-dlp_linux\n\
                    0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef *yt-dlp.exe\n\
                    garbage line\n\
                    short  name\n";
        let sums = parse_sha256_sums(text);
        assert_eq!(
            sums.get("yt-dlp_linux").map(String::as_str),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
        assert_eq!(
            sums.get("yt-dlp.exe").map(String::as_str),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(sums.len(), 2);
    }

    /// One-shot HTTP stub for the download worker: serves the
    /// `releases/latest` redirect (or not), the sums file, the
    /// binary and (optionally) the API tag answer.
    fn stub_server(
        binary: &'static [u8],
        good_checksum: bool,
        redirect: bool,
    ) -> (String, String) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}/releases");
        let api = format!("http://127.0.0.1:{port}/api/latest");
        std::thread::spawn(move || {
            for _ in 0..64 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut req = [0u8; 2048];
                let n = stream.read(&mut req).unwrap_or(0);
                let text = String::from_utf8_lossy(&req[..n]).to_lowercase();
                let path = text
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_owned();
                let (status, headers, body): (&str, String, Vec<u8>) = if path.ends_with("/latest") && path.contains("/releases") {
                    if redirect {
                        (
                            "302 Found",
                            format!("location: http://127.0.0.1:{port}/releases/tag/v9.9.9\r\n"),
                            Vec::new(),
                        )
                    } else {
                        ("404 Not Found".to_owned().leak(), String::new(), Vec::new())
                    }
                } else if path.contains("/api/latest") {
                    (
                        "200 OK",
                        String::new(),
                        br#"{"tag_name":"v9.9.9"}"#.to_vec(),
                    )
                } else if path.ends_with("sha2-256sums") {
                    let real = format!("{:x}", Sha256::digest(binary));
                    let shown = if good_checksum { real } else { "0".repeat(64) };
                    (
                        "200 OK",
                        String::new(),
                        format!("{shown}  yt-dlp_linux\n").into_bytes(),
                    )
                } else if path.ends_with("yt-dlp_linux") {
                    ("200 OK", String::new(), binary.to_vec())
                } else {
                    ("404 Not Found", String::new(), Vec::new())
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n{headers}\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        (base, api)
    }

    fn stub_cfg(dir: &Path, base: String, api: String) -> DownloadConfig {
        DownloadConfig {
            releases_base: base,
            api_url: api,
            dir: dir.to_path_buf(),
            asset: "yt-dlp_linux".to_owned(),
            exe_name: "yt-dlp".to_owned(),
        }
    }

    fn real_version(path: &Path) -> Option<String> {
        std::process::Command::new(path)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|text| text.trim().lines().next().unwrap_or("").trim().to_owned())
            .filter(|v| !v.is_empty())
    }

    #[test]
    fn download_installs_verified_managed_binary() {
        const FAKE: &[u8] = b"#!/bin/sh\necho 9.9.9\n";
        let dir = std::env::temp_dir().join(format!("starsync-ytdlp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // API endpoint unreachable: the redirect tag answer must do.
        let (base, _api) = stub_server(FAKE, true, true);
        let cfg = stub_cfg(&dir, base, "http://127.0.0.1:1/nope".to_owned());
        let probes = std::cell::RefCell::new(Vec::new());
        let mut outcome = None;
        probe_and_update(None, Some(&cfg), true, 1_700_000_000_000, &|path| {
            probes.borrow_mut().push(path.to_owned());
            real_version(path)
        }, |event| {
            if let UpdateEvent::Finished(result) = event {
                outcome = Some(result);
            }
        });
        let probes = probes.into_inner();
        assert_eq!(probes.len(), 1);
        assert_ne!(probes[0], cfg.managed_path(), "probe the staged binary before installing");
        let outcome = outcome.unwrap();
        assert_eq!(
            outcome,
            DownloadOutcome::Ready {
                version: "9.9.9".to_owned(),
                path: dir.join("yt-dlp"),
            },
            "verified download installs"
        );
        assert_eq!(std::fs::read(dir.join("yt-dlp")).unwrap(), FAKE);
        assert!(dir.join("last-check").is_file(), "stamp written");
        assert_eq!(read_stamp(&dir), Some(1_700_000_000_000));
        // Fresh stamp + running copy: no re-download (daily rule).
        let again = run_download(&cfg, false, 1_700_000_000_000 + 3_600_000, &real_version);
        assert_eq!(again, DownloadOutcome::UpToDate { version: "9.9.9".to_owned() });
        // Forced with a bad checksum now fails and installs nothing.
        let (base2, _api2) = stub_server(FAKE, false, true);
        let cfg2 = stub_cfg(&dir, base2, _api2);
        let refused = run_download(&cfg2, true, 1_700_000_000_000 + 7_200_000, &real_version);
        assert!(
            matches!(refused, DownloadOutcome::Failed(ref e) if e.contains("checksum mismatch")),
            "bad checksum refused: {refused:?}"
        );
        assert_eq!(std::fs::read(dir.join("yt-dlp")).unwrap(), FAKE, "old binary untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_falls_back_to_api_tag() {
        const FAKE: &[u8] = b"#!/bin/sh\necho 9.9.9\n";
        let dir = std::env::temp_dir().join(format!("starsync-ytdlp-api-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (base, api) = stub_server(FAKE, true, false);
        let cfg = stub_cfg(&dir, base, api);
        let outcome = run_download(&cfg, true, 1_700_000_000_000, &real_version);
        assert!(
            matches!(outcome, DownloadOutcome::Ready { ref version, .. } if version == "9.9.9"),
            "API tag fallback installs: {outcome:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_due_daily_rule() {
        let day = UPDATE_EVERY_MS;
        assert!(refresh_due(None, 0));
        assert!(!refresh_due(Some(1_000), 1_000 + day - 1));
        assert!(refresh_due(Some(1_000), 1_000 + day));
    }
}
