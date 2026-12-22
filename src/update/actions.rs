//! Opt-in unsigned builds from the upstream desktop workflow. Never accept
//! repository, download URL or authentication instructions from a mirror.
use super::{
    Result,
    feed::{Bundle, MAX_BYTES, Release},
};
use semver::Version;
use serde_json::Value;
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

const REPO: &str = "Foxyz1302/starsync-rs";
const REPO_ID: u64 = 1500518177;
const RUNS: &str = "https://api.github.com/repos/Foxyz1302/starsync-rs/actions/workflows/desktop.yml/runs?branch=main&event=push&status=success&per_page=1";
const INVALID: &str = "Update refused: unexpected GitHub Actions build metadata.";
const MISSING: &str =
    "No current GitHub Actions bundle for this platform. Artifacts expire after 14 days.";
const API: &str =
    "Cannot reach GitHub Actions. Check your connection or retry after the API rate limit resets.";
const AUTH: &str = "Cannot download this artifact. Sign in with gh auth login and check that the build has not expired.";

pub(super) fn check(
    platform: &str,
    get: &dyn Fn(&str, usize) -> Result<Vec<u8>>,
) -> Result<Release> {
    let suffix = match platform {
        "linux-x64" => "-linux-x64.tar.gz",
        "windows-x64" => "-windows-x64.zip",
        _ => return Err(MISSING),
    };
    let json = |url: &str| -> Result<Value> {
        let bytes = get(url, 256 * 1024).map_err(|_| API)?;
        serde_json::from_slice(&bytes).map_err(|_| INVALID)
    };
    let runs = json(RUNS)?;
    let run = runs["workflow_runs"]
        .as_array()
        .ok_or(INVALID)?
        .first()
        .ok_or(MISSING)?;
    let id = run["id"].as_u64().ok_or(INVALID)?;
    let number = run["run_number"].as_u64().ok_or(INVALID)?;
    let sha = run["head_sha"].as_str().ok_or(INVALID)?;
    if run["path"] != ".github/workflows/desktop.yml"
        || run["repository"]["id"] != REPO_ID
        || run["head_repository"]["id"] != REPO_ID
        || run["repository"]["full_name"] != REPO
        || run["head_repository"]["full_name"] != REPO
        || run["event"] != "push"
        || run["head_branch"] != "main"
        || run["status"] != "completed"
        || run["conclusion"] != "success"
        || sha.len() != 40
        || !sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(INVALID);
    }
    let artifacts = json(&format!(
        "https://api.github.com/repos/{REPO}/actions/runs/{id}/artifacts"
    ))?;
    let mut matches = artifacts["artifacts"]
        .as_array()
        .ok_or(INVALID)?
        .iter()
        .filter_map(|a| {
            let name = a["name"]
                .as_str()?
                .strip_prefix("starsync-")?
                .strip_suffix(suffix)?;
            Some((a, name))
        });
    let (a, name) = matches.next().ok_or(MISSING)?;
    if a["expired"] == true {
        return Err(MISSING);
    }
    let source = &a["workflow_run"];
    let version = Version::parse(name).map_err(|_| INVALID)?;
    if matches.next().is_some()
        || a["expired"] != false
        || source["id"] != id
        || source["head_sha"] != sha
        || source["head_branch"] != "main"
        || source["repository_id"] != REPO_ID
        || source["head_repository_id"] != REPO_ID
        || version.pre.as_str() != format!("dev.{number}")
        || version.build.as_str() != format!("g{}", &sha[..8])
    {
        return Err(INVALID);
    }
    let artifact = a["id"].as_u64().filter(|id| *id > 0).ok_or(INVALID)?;
    let bytes = a["size_in_bytes"]
        .as_u64()
        .filter(|n| (1..=MAX_BYTES).contains(n))
        .ok_or(INVALID)?;
    let digest = a["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .ok_or(INVALID)?;
    let digest = super::feed::hex_sha(digest).map_err(|_| INVALID)?;
    let url = format!("https://github.com/{REPO}/actions/runs/{id}/artifacts/{artifact}");
    Ok(Release {
        version,
        // CI has no publisher manifest and cannot require a protocol upgrade.
        protocol: starsync_core::constants::PROTO_VERSION as u64,
        notes: format!(
            "Unsigned GitHub Actions build from main at {}. Installing requires GitHub CLI signed in to github.com.",
            &sha[..8]
        ),
        changes: None,
        highlights: vec![],
        url: url.clone(),
        digest: digest.clone(),
        bytes,
        bundle: Some(Bundle {
            url,
            bytes,
            sha256: digest,
            actions_id: Some(artifact),
        }),
    })
}

/// Let gh handle credentials and redirects. Only the numeric artifact ID
/// enters the command. Never expose signed storage URLs or stderr in logs.
pub(super) fn download(
    id: u64,
    dest: &Path,
    bytes: u64,
    sha: &str,
    progress: &mut dyn FnMut(u8),
) -> Result<()> {
    let mut command = Command::new("gh");
    command
        .args([
            "api",
            "--hostname",
            "github.com",
            &format!("repos/{REPO}/actions/artifacts/{id}/zip"),
        ])
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command
        .spawn()
        .map_err(|_| "Install GitHub CLI (gh) and sign in with gh auth login.")?;
    let mut pipe = child.stdout.take().ok_or(AUTH)?;
    // Bound a stalled transfer even when the pipe is blocked waiting for data.
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = scope.spawn(move || {
            if rx.recv_timeout(Duration::from_secs(300)) != Ok(true) {
                let _ = child.kill();
            }
            child.wait()
        });
        let mut header = [0; 1];
        let result = pipe
            .read_exact(&mut header)
            .map_err(|_| AUTH)
            .and_then(|_| {
                super::install::write_verified(
                    header.as_slice().chain(pipe),
                    dest,
                    bytes,
                    sha,
                    progress,
                )
            });
        let _ = tx.send(result.is_ok());
        let status = waiter.join().map_err(|_| AUTH)?.map_err(|_| AUTH)?;
        result?;
        if !status.success() {
            return Err(AUTH);
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests;
