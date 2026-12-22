use super::*;
use crate::update::{UpdateChannel, feed, install};
use serde_json::json;

fn fixture() -> (Value, Value) {
    let sha = "ab".repeat(20);
    let repo = json!({"id":REPO_ID,"full_name":REPO});
    let run = json!({
        "id":123,"run_number":44,"path":".github/workflows/desktop.yml",
        "repository":repo,"head_repository":repo,"event":"push","head_branch":"main",
        "head_sha":sha,"status":"completed","conclusion":"success"
    });
    let artifact = |id, suffix: &str| {
        json!({
            "id":id,"name":format!("starsync-0.1.0-dev.44+gabababab-{suffix}"),
            "expired":false,"size_in_bytes":20,"digest":format!("sha256:{}", "ac".repeat(32)),
            "workflow_run":{"id":123,"repository_id":REPO_ID,"head_repository_id":REPO_ID,"head_branch":"main","head_sha":sha}
        })
    };
    (
        run,
        json!([
            artifact(1, "linux-x64.tar.gz"),
            artifact(2, "windows-x64.zip")
        ]),
    )
}

fn lookup(platform: &str, run: &Value, artifacts: &Value) -> Result<Release> {
    feed::fetch_latest_with(
        &|url, _| {
            let document = if url == RUNS {
                json!({"workflow_runs":[run]})
            } else {
                assert_eq!(
                    url,
                    format!("https://api.github.com/repos/{REPO}/actions/runs/123/artifacts")
                );
                json!({"artifacts":artifacts})
            };
            Ok(serde_json::to_vec(&document).unwrap())
        },
        vec![],
        platform,
        "0.1.0-dev.41",
        UpdateChannel::Actions,
        None,
        Some("https://unused.invalid".into()),
        None,
        None,
    )
}

#[test]
fn selects_exact_bundle_and_ignores_signed_feed_mirrors() {
    let (run, artifacts) = fixture();
    for (platform, id) in [("linux-x64", 1), ("windows-x64", 2)] {
        let release = lookup(platform, &run, &artifacts).unwrap();
        assert!(release.is_actions());
        assert!(!release.is_required());
        assert_eq!(release.bundle.as_ref().unwrap().actions_id, Some(id));
        assert!(release.newer_than("0.1.0-dev.43"));
        assert!(release.newer_than("0.1.0-rune"));
        assert!(!release.newer_than("0.1.0-dev.44+gfeedface"));
        assert!(!release.newer_than("0.1.0-dev.45"));
        assert!(!release.newer_than("0.1.0"));
    }
    assert!(lookup("linux-arm64", &run, &artifacts).is_err());
}

#[test]
fn refuses_wrong_workflow_branch_fork_or_unsuccessful_build() {
    let (run, a) = fixture();
    for (field, value) in [
        ("event", json!("pull_request")),
        ("head_branch", json!("build/test")),
        ("path", json!("other.yml")),
        ("status", json!("queued")),
        ("conclusion", json!("cancelled")),
        ("head_repository", json!({"id":5,"full_name":REPO})),
        ("head_sha", json!("short")),
    ] {
        let mut bad = run.clone();
        bad[field] = value;
        assert!(lookup("linux-x64", &bad, &a).is_err(), "{field}");
    }
}

#[test]
fn refuses_missing_expired_ambiguous_mismatched_or_unverifiable_artifacts() {
    let (run, a) = fixture();
    for (key, value) in [
        ("expired", json!(true)),
        ("id", json!(0)),
        ("size_in_bytes", json!(MAX_BYTES + 1)),
        ("digest", json!("sha256:bad")),
        ("workflow_run", json!({"id":456})),
        (
            "name",
            json!("starsync-0.1.0-dev.45+gabababab-linux-x64.tar.gz"),
        ),
        (
            "name",
            json!("starsync-0.1.0-dev.44+gdeadbeef-linux-x64.tar.gz"),
        ),
    ] {
        let mut bad = a.clone();
        bad[0][key] = value;
        assert!(lookup("linux-x64", &run, &bad).is_err(), "{key}");
    }
    assert!(lookup("linux-x64", &run, &json!([])).is_err());
    assert!(lookup("linux-x64", &run, &json!([a[0], a[0]])).is_err());
}

#[test]
fn verifies_stream_length_and_digest_before_extraction() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("asset");
    let digest = format!("{:x}", Sha256::digest(b"abc"));
    for data in [b"ab".as_slice(), b"abcd", b"xyz"] {
        assert!(install::write_verified(data, &dest, 3, &digest, &mut |_| {}).is_err());
    }
    let mut pct = 0;
    install::write_verified(&b"abc"[..], &dest, 3, &digest, &mut |p| pct = p).unwrap();
    assert_eq!(pct, 100);
}

#[test]
#[ignore = "uses GitHub and signed-in gh, installs into a temporary directory only"]
fn actions_live_bundle_in_temp_directory() {
    let release = feed::check(UpdateChannel::Actions, "", "0.0.0", None).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let exe = root.join(install::app_binary_name());
    let server = root.join(install::server_binary_name());
    std::fs::write(&exe, b"old").unwrap();
    std::fs::write(&server, b"old").unwrap();
    let installed = install::download_and_apply(&release, root, &exe, |_| {}, &mut |_| {}).unwrap();
    assert!(installed.bundle);
    for binary in [exe, server] {
        assert!(binary.metadata().unwrap().len() > 1024);
    }
    eprintln!("Verified and staged {}", release.version);
}
