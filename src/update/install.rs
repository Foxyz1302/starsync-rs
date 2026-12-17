//! Only one executable is in scope. Never unpack paths from a download
//! or let metadata supply the installation destination.
use super::{
    Result,
    feed::{self, Release},
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

const WRITE: &str = "Cannot stage the update beside Starsync. Check space and folder permissions.";
const BAD: &str = "Update refused. The executable does not match the signed release.";
const DOWNLOAD: &str = "The update download failed. Check the connection and try again.";
const SWAP: &str = "Could not replace Starsync. The original is still installed.";

pub fn download(release: &Release, progress: impl FnMut(u8)) -> Result<PathBuf> {
    let target = std::env::current_exe().map_err(|_| WRITE)?;
    let name = if cfg!(windows) {
        "starsync-rs.exe"
    } else {
        "starsync-rs"
    };
    if target.file_name() != Some(name.as_ref()) {
        return Err("Only the standalone starsync-rs executable can update itself.");
    }
    let mut response = feed::agent(300)
        .get(&release.url)
        .call()
        .map_err(|_| DOWNLOAD)?;
    if response.status().as_u16() != 200 {
        return Err(DOWNLOAD);
    }
    install(&target, release, response.body_mut().as_reader(), progress)
}

pub(super) fn install(
    target: &Path,
    release: &Release,
    mut input: impl Read,
    mut progress: impl FnMut(u8),
) -> Result<PathBuf> {
    let original = fs::symlink_metadata(target).map_err(|_| WRITE)?;
    if !original.is_file() {
        return Err(WRITE);
    }
    let dir = target.parent().ok_or(WRITE)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".starsync-backup-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let stage = builder.tempdir_in(dir).map_err(|_| WRITE)?;
    let next = stage.path().join("pending");
    let backup = stage.path().join(target.file_name().ok_or(WRITE)?);
    let mut file = fs::File::create_new(&next).map_err(|_| WRITE)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut received = 0u64;
    let mut last = 0;
    let mut header = Vec::new();
    loop {
        let n = input.read(&mut buffer).map_err(|_| DOWNLOAD)?;
        if n == 0 {
            break;
        }
        received += n as u64;
        if received > release.bytes || received > feed::MAX_BYTES {
            return Err(BAD);
        }
        if header.len() < 4 {
            header.extend_from_slice(&buffer[..n.min(4 - header.len())])
        }
        hash.update(&buffer[..n]);
        file.write_all(&buffer[..n]).map_err(|_| WRITE)?;
        let percent = (100 * received / release.bytes) as u8;
        if percent > last {
            progress(percent);
            last = percent
        }
    }
    if received != release.bytes || format!("{:x}", hash.finalize()) != release.digest {
        return Err(BAD);
    }
    let executable = if cfg!(windows) {
        header.starts_with(b"MZ")
    } else {
        header == b"\x7fELF"
    };
    if !executable {
        return Err(BAD);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = original.permissions().mode() & 0o777;
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|_| WRITE)?;
    }
    file.sync_all().map_err(|_| WRITE)?;
    drop(file);
    // On Unix the old binary stays live at its original path until the
    // replacement rename succeeds. Keep an independent name for rollback.
    #[cfg(not(windows))]
    {
        fs::hard_link(target, &backup).map_err(|_| SWAP)?;
        fs::rename(&next, target).map_err(|_| SWAP)?;
    }
    #[cfg(windows)]
    {
        // A running executable cannot be overwritten on Windows. Keep the
        // backup even if an external lock prevents both moves.
        fs::rename(target, &backup).map_err(|_| SWAP)?;
        if fs::rename(&next, target).is_err() {
            if fs::rename(&backup, target).is_err() {
                let _ = stage.keep();
                return Err(
                    "Restore starsync-rs.exe from the .starsync-backup folder beside the app.",
                );
            }
            return Err(SWAP);
        }
    }
    let _ = stage.keep();
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Vec<u8>, Release) {
        let bytes = if cfg!(windows) {
            b"MZdemo".to_vec()
        } else {
            b"\x7fELFdemo".to_vec()
        };
        let release = Release {
            version: "2.0.0".parse().unwrap(),
            protocol: 17,
            url: "https://example.org/release".into(),
            notes: String::new(),
            digest: format!("{:x}", Sha256::digest(&bytes)),
            bytes: bytes.len() as u64,
        };
        (bytes, release)
    }
    #[test]
    fn verified_swap_retains_original_and_progress() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("starsync-rs");
        fs::write(&target, b"old").unwrap();
        let (bytes, release) = fixture();
        let mut percent = 0;
        let backup = install(&target, &release, &bytes[..], |p| percent = p).unwrap();
        assert_eq!(percent, 100);
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert_eq!(fs::read(backup).unwrap(), b"old");
    }
    #[test]
    fn wrong_digest_length_or_format_never_replaces_the_binary() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("starsync-rs");
        fs::write(&target, b"old").unwrap();
        let (mut data, mut release) = fixture();
        assert!(install(&target, &release, &data[1..], |_| {}).is_err());
        data[0] = 0;
        assert!(install(&target, &release, &data[..], |_| {}).is_err());
        release.digest = format!("{:x}", Sha256::digest(&data));
        assert!(install(&target, &release, &data[..], |_| {}).is_err());
        data.push(1);
        assert!(install(&target, &release, &data[..], |_| {}).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
