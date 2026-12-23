//! Verified installs: the standalone raw executable swap and the
//! whole-bundle archive update (app + server + scripts), mirroring
//! `packaging/update.py` and Dart `updater.dart`.
//!
//! Staging and backups live inside the install root (same filesystem, so
//! every move is a rename; `/tmp` may be tmpfs). Nothing from a download
//! is trusted before its byte length and SHA-256 match the selected source metadata;
//! archive entries are checked so they cannot escape the staging folder.
use super::{
    Result,
    feed::{self, Release},
};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const WRITE: &str = "Cannot stage the update beside Starsync. Check space and folder permissions.";
const BAD: &str = "Update refused: the download does not match its checksum";
const DOWNLOAD: &str = "The update download failed. Check the connection and try again.";
const SWAP: &str = "Could not replace Starsync. The original is still installed.";
const MISSING_BINARY: &str = "Cannot update: the installed executable is missing.";
const NOT_BUNDLE: &str =
    "Update refused: the archive is not a Starsync RS release bundle (missing starsync-rs or starsync-server).";

const STAGING_DIR: &str = ".update-staging";
const BACKUP_DIR: &str = ".update-backup";
const DOWNLOAD_FILE: &str = ".update-download";
const MAX_UNPACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const EXECUTABLE_DELETED_SUFFIX: &str = " (deleted)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Installed {
    pub bundle: bool,
    pub backup: Option<PathBuf>,
}

pub(crate) fn app_binary_name() -> &'static str {
    if cfg!(windows) {
        "starsync-rs.exe"
    } else {
        "starsync-rs"
    }
}

pub(crate) fn server_binary_name() -> &'static str {
    if cfg!(windows) {
        "starsync-server.exe"
    } else {
        "starsync-server"
    }
}

/// Path of the running binary. Read it before applying: after the swap,
/// `/proc/self/exe` points at the replaced inode ("... (deleted)").
pub(crate) fn current_executable_path() -> String {
    let path = std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.strip_suffix(EXECUTABLE_DELETED_SUFFIX)
        .map(str::to_owned)
        .unwrap_or(path)
}

/// The relative name for the app executable after an update (same as
/// `relaunchExecutable`: the new binary next to an old launcher name).
pub(crate) fn relaunch_executable(executable_path: &str) -> String {
    executable_path.to_owned()
}

/// A packaged Starsync RS install has both the desktop app and the
/// dedicated server binary beside each other.
pub(crate) fn is_bundle_dir(dir: &Path) -> bool {
    dir.join(app_binary_name()).is_file() && dir.join(server_binary_name()).is_file()
}

/// The install root of a packaged bundle, or `None` for a stray binary
/// (dev runs, `cargo run`).
pub(crate) fn find_install_root(executable_path: &Path) -> Option<PathBuf> {
    let dir = executable_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    is_bundle_dir(&dir).then_some(dir)
}

fn delete_quietly(path: &Path) {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            eprintln!("starsync: update: could not remove {}: {error}", path.display());
            return;
        }
    };
    let result = if meta.file_type().is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    if let Err(error) = result {
        eprintln!("starsync: update: could not remove {}: {error}", path.display());
    }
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

fn sweep_old_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            sweep_old_files(&path);
        } else if file_type.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if is_old_leftover_name(&name) {
                if let Err(error) = fs::remove_file(&path) {
                    eprintln!(
                        "starsync: update: still in use, retry next start: {} ({error})",
                        path.display()
                    );
                }
            }
        }
    }
}

/// Sweeps what a previous apply left behind: staging/backup dirs from an
/// interrupted run, the download, and Windows-style `*.old` files.
pub(crate) fn cleanup_update_leftovers(root: &Path) {
    for name in [STAGING_DIR, BACKUP_DIR, DOWNLOAD_FILE] {
        delete_quietly(&root.join(name));
    }
    if root.is_dir() {
        sweep_old_files(root);
    }
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

fn create_dir_0700(path: &Path) -> io::Result<()> {
    fs::create_dir(path)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn create_symlink(target: &str, link: &Path) -> io::Result<()> {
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
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symbolic links are not supported on this platform",
        ))
    }
}

/// Streams an HTTPS asset to `dest`, verifying exact length and SHA-256.
pub(crate) fn download_https(
    url: &str,
    dest: &Path,
    expected_bytes: u64,
    expected_sha: &str,
    progress: &mut dyn FnMut(u8),
) -> Result<()> {
    if !feed::https(url) {
        return Err("Use an HTTPS update address without credentials, query or fragment.");
    }
    let mut response = feed::agent(300).get(url).call().map_err(|_| DOWNLOAD)?;
    if response.status().as_u16() != 200 {
        return Err(DOWNLOAD);
    }
    write_verified(response.body_mut().as_reader(), dest, expected_bytes, expected_sha, progress)
}

pub(super) fn write_verified(
    mut reader: impl Read,
    dest: &Path,
    expected_bytes: u64,
    expected_sha: &str,
    progress: &mut dyn FnMut(u8),
) -> Result<()> {
    let mut file = fs::File::create(dest).map_err(|_| WRITE)?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut received = 0u64;
    let mut last = 0u8;
    loop {
        let n = reader.read(&mut buffer).map_err(|_| DOWNLOAD)?;
        if n == 0 {
            break;
        }
        received += n as u64;
        if received > expected_bytes || received > feed::MAX_BYTES {
            return Err(BAD);
        }
        hash.update(&buffer[..n]);
        file.write_all(&buffer[..n]).map_err(|_| WRITE)?;
        let percent = (100 * received / expected_bytes.max(1)).min(100) as u8;
        if percent > last {
            last = percent;
            progress(percent);
        }
    }
    file.sync_all().map_err(|_| WRITE)?;
    drop(file);
    if received != expected_bytes || format!("{:x}", hash.finalize()) != expected_sha {
        return Err(BAD);
    }
    Ok(())
}

fn target_for(root: &Path, exe: &Path) -> PathBuf {
    if exe.parent() == Some(root) {
        exe.to_path_buf()
    } else {
        root.join(app_binary_name())
    }
}

/// Downloads and applies [release]: a whole bundle when the manifest
/// carries `bundles.<platform>`, otherwise the verified raw executable.
pub(crate) fn download_and_apply(
    release: &Release,
    root: &Path,
    exe: &Path,
    mut progress: impl FnMut(u8),
    say: &mut dyn FnMut(&str),
) -> Result<Installed> {
    if release.bundle.is_none() {
        let target = target_for(root, exe);
        let meta = fs::symlink_metadata(&target).map_err(|_| MISSING_BINARY)?;
        if !meta.is_file() {
            return Err(WRITE);
        }
        say(&format!("downloading {} ...", release.url));
        let mut response = feed::agent(300)
            .get(&release.url)
            .call()
            .map_err(|_| DOWNLOAD)?;
        if response.status().as_u16() != 200 {
            return Err(DOWNLOAD);
        }
        let backup =
            install(&target, release, response.body_mut().as_reader(), &mut progress)?;
        return Ok(Installed {
            bundle: false,
            backup: Some(backup),
        });
    }
    download_and_apply_with(
        release,
        root,
        exe,
        &mut progress,
        say,
        &download_https,
    )
}

/// Testable core of [`download_and_apply`]; `download` writes an asset
/// to a path after verifying its size and SHA-256.
pub(crate) fn download_and_apply_with(
    release: &Release,
    root: &Path,
    exe: &Path,
    progress: &mut dyn FnMut(u8),
    say: &mut dyn FnMut(&str),
    download: &dyn Fn(&str, &Path, u64, &str, &mut dyn FnMut(u8)) -> Result<()>,
) -> Result<Installed> {
    if let Some(bundle) = &release.bundle {
        let file = root.join(DOWNLOAD_FILE);
        let _ = fs::remove_file(&file);
        let result = (|| -> Result<Installed> {
            say(&format!("downloading {} ...", bundle.url));
            if let Some(id) = bundle.actions_id {
                super::actions::download(id, &file, bundle.bytes, &bundle.sha256, progress)?;
            } else {
                download(&bundle.url, &file, bundle.bytes, &bundle.sha256, progress)?;
            }
            say(&format!("verified, applying over {} ...", root.display()));
            apply_bundle(&file, root)?;
            Ok(Installed {
                bundle: true,
                backup: None,
            })
        })();
        let _ = fs::remove_file(&file);
        result
    } else {
        let target = target_for(root, exe);
        let meta = fs::symlink_metadata(&target).map_err(|_| MISSING_BINARY)?;
        if !meta.is_file() {
            return Err(WRITE);
        }
        let file = root.join(DOWNLOAD_FILE);
        let _ = fs::remove_file(&file);
        let result = (|| -> Result<Installed> {
            say(&format!("downloading {} ...", release.url));
            download(
                &release.url,
                &file,
                release.bytes,
                &release.digest,
                &mut |p| progress(p),
            )?;
            let input = fs::File::open(&file).map_err(|_| DOWNLOAD)?;
            let backup = install(&target, release, input, &mut |p| progress(p))?;
            Ok(Installed {
                bundle: false,
                backup: Some(backup),
            })
        })();
        let _ = fs::remove_file(&file);
        result
    }
}

/// Verified raw-executable swap. The previous executable is kept under a
/// `.starsync-backup-*` folder beside it for manual rollback.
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
        let percent = (100 * received / release.bytes.max(1)) as u8;
        if percent > last {
            progress(percent);
            last = percent;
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

// ---------------------------------------------------------------------
// Whole-bundle archives (.tar.gz / .zip)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryKind {
    File,
    Directory,
    Symlink(String),
}

#[derive(Debug, Clone)]
struct EntryMeta {
    name: String,
    kind: EntryKind,
    mode: u32,
    size: u64,
}

fn safe_segments(name: &str) -> Result<Vec<String>> {
    let norm = name.replace('\\', "/");
    // Each component will be joined separately, including after wrapper
    // stripping. Never let one replace the path prefix on Windows.
    if norm.starts_with('/') || norm.contains(':') {
        return Err("Update refused: unsafe archive entry.");
    }
    let segments: Vec<String> = norm
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .map(str::to_owned)
        .collect();
    if segments.iter().any(|segment| segment == "..") {
        return Err("Update refused: unsafe archive entry.");
    }
    Ok(segments)
}

fn wrapper_depth(segments: &[Vec<String>]) -> usize {
    let tops: BTreeSet<&str> = segments
        .iter()
        .filter_map(|segments| segments.first().map(String::as_str))
        .collect();
    if tops.len() != 1 {
        return 0;
    }
    let top = tops.into_iter().next().unwrap_or("");
    if top == "data" || top == "lib" {
        return 0;
    }
    if segments.iter().any(|segments| segments.len() > 1) {
        1
    } else {
        0
    }
}

fn link_stays_inside(link_dir: &[String], target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') || target.contains(['\\', ':']) {
        return false;
    }
    // Leading parents are relative to real directories we created. Once
    // a named component could be another link, counting ".." is unsafe.
    let mut parents = link_dir.len();
    for segment in target.split('/') {
        match segment {
            "" | "." => {}
            ".." if parents > 0 => parents -= 1,
            ".." => return false,
            _ => parents = 0,
        }
    }
    true
}

/// Both decoders write to a freshly created private stage. Finish all
/// directory creation before adding any links. A link used as a parent
/// will collide with that real directory and cannot redirect a write.
fn finish_links(meta: &[EntryMeta], segments: &[Vec<String>], depth: usize, stage: &Path) -> Result<()> {
    let mut links = Vec::new();
    for (entry, parts) in meta.iter().zip(segments) {
        let EntryKind::Symlink(target) = &entry.kind else { continue };
        let Some((name, dirs)) = parts.get(depth..).and_then(|rel| rel.split_last()) else {
            return Err("Update refused: unsafe symlink.");
        };
        if !link_stays_inside(dirs, target) {
            return Err("Update refused: unsafe symlink.");
        }
        let parent = dirs.iter().fold(stage.to_path_buf(), |p, s| p.join(s));
        fs::create_dir_all(&parent).map_err(|_| WRITE)?;
        links.push((parent.join(name), target));
    }
    for (path, target) in links {
        if exists_no_follow(&path) {
            return Err("Update refused: unsafe symlink.");
        }
        create_symlink(target, &path).map_err(|_| WRITE)?;
    }
    Ok(())
}

fn decode_tar_meta(archive: &Path) -> Result<Vec<EntryMeta>> {
    let file = fs::File::open(archive).map_err(|_| WRITE)?;
    let decoder = GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    let entries = tar
        .entries()
        .map_err(|_| "Update refused: unreadable archive.")?;
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| "Update refused: unreadable archive.")?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let mode = entry.header().mode().unwrap_or(0);
        let ty = entry.header().entry_type();
        let kind = if ty == tar::EntryType::Symlink {
            let Some(target) = entry.link_name_bytes() else {
                return Err("Update refused: unsafe symlink.");
            };
            let target = String::from_utf8_lossy(&target).into_owned();
            EntryKind::Symlink(target)
        } else if ty == tar::EntryType::Directory {
            EntryKind::Directory
        } else if ty == tar::EntryType::Regular || ty == tar::EntryType::Continuous {
            EntryKind::File
        } else {
            return Err("Update refused: unsupported archive entry.");
        };
        let size = if matches!(kind, EntryKind::File) {
            entry.size()
        } else {
            0
        };
        out.push(EntryMeta {
            name,
            kind,
            mode,
            size,
        });
    }
    Ok(out)
}

fn extract_tar(archive: &Path, meta: &[EntryMeta], segments: &[Vec<String>], depth: usize, stage: &Path) -> Result<()> {
    let file = fs::File::open(archive).map_err(|_| WRITE)?;
    let decoder = GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    let entries = tar
        .entries()
        .map_err(|_| "Update refused: unreadable archive.")?;
    let mut written = 0u64;
    for (index, entry) in entries.enumerate() {
        let mut entry = entry.map_err(|_| "Update refused: unreadable archive.")?;
        let Some(m) = meta.get(index) else {
            return Err("Update refused: unreadable archive.");
        };
        let segs = &segments[index];
        if segs.len() <= depth {
            continue;
        }
        let rel = &segs[depth..];
        let path = rel.iter().fold(stage.to_path_buf(), |p, s| p.join(s));
        match &m.kind {
            EntryKind::Symlink(_) => continue,
            EntryKind::Directory => {
                fs::create_dir_all(&path).map_err(|_| WRITE)?;
            }
            EntryKind::File => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|_| WRITE)?;
                }
                let mut out = fs::File::create(&path).map_err(|_| WRITE)?;
                let remaining = MAX_UNPACKED_BYTES.saturating_sub(written);
                let copied = io::copy(&mut entry.by_ref().take(remaining + 1), &mut out)
                    .map_err(|_| WRITE)?;
                written = written.saturating_add(copied);
                if written > MAX_UNPACKED_BYTES {
                    return Err("Update refused: archive expands past the size limit.");
                }
                out.sync_all().map_err(|_| WRITE)?;
                drop(out);
                if m.mode != 0 {
                    set_mode(&path, m.mode).map_err(|_| WRITE)?;
                }
            }
        }
    }
    Ok(())
}

fn decode_zip_meta(archive: &Path) -> Result<Vec<EntryMeta>> {
    let file = fs::File::open(archive).map_err(|_| WRITE)?;
    let mut zip = zip::ZipArchive::new(file).map_err(|_| "Update refused: unreadable archive.")?;
    let mut out = Vec::with_capacity(zip.len());
    for index in 0..zip.len() {
        let mut file = zip
            .by_index(index)
            .map_err(|_| "Update refused: unreadable archive.")?;
        let name = file.name().to_owned();
        let mode = file.unix_mode().unwrap_or(0);
        let is_dir = file.is_dir() || name.ends_with('/') || name.ends_with('\\');
        let kind = if file.is_symlink() {
            let mut content = Vec::new();
            file.by_ref()
                .take(4097)
                .read_to_end(&mut content)
                .map_err(|_| "Update refused: unreadable archive.")?;
            if content.len() > 4096 {
                return Err("Update refused: unsafe symlink.");
            }
            if content.is_empty() {
                EntryKind::File
            } else {
                EntryKind::Symlink(
                    String::from_utf8(content)
                        .map_err(|_| "Update refused: unsafe symlink.")?,
                )
            }
        } else if is_dir {
            EntryKind::Directory
        } else {
            EntryKind::File
        };
        let size = if matches!(kind, EntryKind::File) {
            file.size()
        } else {
            0
        };
        out.push(EntryMeta {
            name,
            kind,
            mode,
            size,
        });
    }
    Ok(out)
}

fn extract_zip(archive: &Path, meta: &[EntryMeta], segments: &[Vec<String>], depth: usize, stage: &Path) -> Result<()> {
    let file = fs::File::open(archive).map_err(|_| WRITE)?;
    let mut zip = zip::ZipArchive::new(file).map_err(|_| "Update refused: unreadable archive.")?;
    let mut written = 0u64;
    for index in 0..zip.len() {
        let Some(m) = meta.get(index) else {
            return Err("Update refused: unreadable archive.");
        };
        let segs = &segments[index];
        if segs.len() <= depth {
            continue;
        }
        let rel = &segs[depth..];
        let path = rel.iter().fold(stage.to_path_buf(), |p, s| p.join(s));
        match &m.kind {
            EntryKind::Symlink(_) => continue,
            EntryKind::Directory => {
                fs::create_dir_all(&path).map_err(|_| WRITE)?;
            }
            EntryKind::File => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|_| WRITE)?;
                }
                let mut entry = zip
                    .by_index(index)
                    .map_err(|_| "Update refused: unreadable archive.")?;
                let mut out = fs::File::create(&path).map_err(|_| WRITE)?;
                let remaining = MAX_UNPACKED_BYTES.saturating_sub(written);
                let copied = io::copy(&mut entry.by_ref().take(remaining + 1), &mut out)
                    .map_err(|_| WRITE)?;
                written = written.saturating_add(copied);
                if written > MAX_UNPACKED_BYTES {
                    return Err("Update refused: archive expands past the size limit.");
                }
                out.sync_all().map_err(|_| WRITE)?;
                drop(out);
                if m.mode & 0o777 != 0 {
                    set_mode(&path, m.mode).map_err(|_| WRITE)?;
                }
            }
        }
    }
    Ok(())
}

fn validate_sizes(sizes: impl IntoIterator<Item = u64>) -> Result<()> {
    let mut remaining = MAX_UNPACKED_BYTES;
    for size in sizes {
        remaining = remaining.checked_sub(size)
            .ok_or("Update refused: archive expands past the size limit.")?;
    }
    Ok(())
}

fn extract_archive(archive: &Path, stage: &Path) -> Result<()> {
    let mut head = [0u8; 4];
    let mut file = fs::File::open(archive).map_err(|_| WRITE)?;
    let n = file.read(&mut head).map_err(|_| WRITE)?;
    let _ = n;
    let meta = if head.starts_with(&[0x1f, 0x8b]) {
        decode_tar_meta(archive)?
    } else if head.starts_with(b"PK") {
        decode_zip_meta(archive)?
    } else {
        return Err("Update refused: the archive is neither .tar.gz nor .zip.");
    };
    let segments: Vec<Vec<String>> = meta
        .iter()
        .map(|entry| safe_segments(&entry.name))
        .collect::<Result<Vec<_>>>()?;
    validate_sizes(meta.iter().map(|entry| entry.size))?;
    let depth = wrapper_depth(&segments);
    // The swap operates on top-level names after removing the wrapper.
    for name in segments.iter().filter_map(|path| path.get(depth)) {
        let name = name.trim_end_matches(['.', ' ']);
        if [STAGING_DIR, BACKUP_DIR, DOWNLOAD_FILE].iter().any(|reserved| name.eq_ignore_ascii_case(reserved)) {
            return Err("Update refused: reserved archive entry.");
        }
    }
    if head.starts_with(&[0x1f, 0x8b]) {
        extract_tar(archive, &meta, &segments, depth, stage)?;
    } else {
        extract_zip(archive, &meta, &segments, depth, stage)?;
    }
    finish_links(&meta, &segments, depth, stage)
}

struct Moved {
    name: String,
    had_old: bool,
    moved_in: bool,
}

fn hook_call(
    hook: &mut Option<&mut dyn FnMut(&str) -> Result<()>>,
    step: &str,
) -> Result<()> {
    if let Some(callback) = hook.as_mut() {
        callback(step)?;
    }
    Ok(())
}

fn exists_no_follow(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn swap_posix(
    stage: &Path,
    root: &Path,
    hook: &mut Option<&mut dyn FnMut(&str) -> Result<()>>,
) -> Result<()> {
    let backup = root.join(BACKUP_DIR);
    delete_quietly(&backup);
    create_dir_0700(&backup).map_err(|_| WRITE)?;
    let mut names: Vec<String> = fs::read_dir(stage)
        .map_err(|_| WRITE)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut done: Vec<Moved> = Vec::new();
    let result: Result<()> = (|| {
        for name in &names {
            let current = root.join(name);
            let had_old = exists_no_follow(&current);
            if had_old {
                hook_call(hook, &format!("aside:{name}"))?;
                fs::rename(&current, backup.join(name)).map_err(|_| SWAP)?;
            }
            done.push(Moved {
                name: name.clone(),
                had_old,
                moved_in: false,
            });
            hook_call(hook, &format!("in:{name}"))?;
            fs::rename(stage.join(name), &current).map_err(|_| SWAP)?;
            if let Some(last) = done.last_mut() {
                last.moved_in = true;
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!("starsync: update: swap failed, rolling back: {error}");
        for moved in done.iter().rev() {
            let current = root.join(&moved.name);
            let rollback: Result<()> = (|| {
                if moved.moved_in && exists_no_follow(&current) {
                    fs::rename(&current, stage.join(&moved.name)).map_err(|_| SWAP)?;
                }
                if moved.had_old {
                    fs::rename(backup.join(&moved.name), &current).map_err(|_| SWAP)?;
                }
                Ok(())
            })();
            if let Err(rollback_error) = rollback {
                eprintln!(
                    "starsync: update: rollback of {} failed: {rollback_error} (old files kept in {})",
                    moved.name,
                    backup.display()
                );
                return Err(SWAP);
            }
        }
        delete_quietly(&backup);
        return Err(error);
    }
    delete_quietly(&backup);
    Ok(())
}

struct WinMoved {
    rel: String,
    old: Option<PathBuf>,
    moved_in: bool,
}

fn relative_paths(dir: &Path, base: &Path, out: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            relative_paths(&path, base, out)?;
        } else if file_type.is_file() || file_type.is_symlink() {
            let rel = path
                .strip_prefix(base)
                .map_err(|_| io::Error::other("relative path"))?;
            let rel: Vec<String> = rel
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect();
            out.push(rel.join("/"));
        }
    }
    Ok(())
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn swap_windows(
    stage: &Path,
    root: &Path,
    hook: &mut Option<&mut dyn FnMut(&str) -> Result<()>>,
) -> Result<()> {
    let mut rels = Vec::new();
    relative_paths(stage, stage, &mut rels).map_err(|_| WRITE)?;
    rels.sort();
    let mut done: Vec<WinMoved> = Vec::new();
    let result: Result<()> = (|| {
        for rel in &rels {
            let current = root.join(rel);
            let mut old: Option<PathBuf> = None;
            if exists_no_follow(&current) {
                let mut old_path = append_suffix(&current, ".old");
                if fs::symlink_metadata(&old_path).is_ok() && fs::remove_file(&old_path).is_err() {
                    let stamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|duration| duration.as_millis())
                        .unwrap_or(0);
                    old_path = append_suffix(&current, &format!(".old.{stamp}"));
                }
                hook_call(hook, &format!("aside:{rel}"))?;
                fs::rename(&current, &old_path).map_err(|_| SWAP)?;
                old = Some(old_path);
            }
            done.push(WinMoved {
                rel: rel.clone(),
                old: old.clone(),
                moved_in: false,
            });
            if let Some(parent) = current.parent() {
                fs::create_dir_all(parent).map_err(|_| WRITE)?;
            }
            hook_call(hook, &format!("in:{rel}"))?;
            fs::rename(stage.join(rel), &current).map_err(|_| SWAP)?;
            if let Some(last) = done.last_mut() {
                last.moved_in = true;
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!("starsync: update: swap failed, rolling back: {error}");
        for moved in done.iter().rev() {
            let current = root.join(&moved.rel);
            let rollback: Result<()> = (|| {
                if moved.moved_in && exists_no_follow(&current) {
                    fs::remove_file(&current).map_err(|_| SWAP)?;
                }
                if let Some(old) = &moved.old {
                    if exists_no_follow(old) {
                        fs::rename(old, &current).map_err(|_| SWAP)?;
                    }
                }
                Ok(())
            })();
            if let Err(rollback_error) = rollback {
                eprintln!(
                    "starsync: update: rollback of {} failed: {rollback_error}",
                    moved.rel
                );
                return Err(SWAP);
            }
        }
        return Err(error);
    }
    for moved in &done {
        if let Some(old) = &moved.old {
            let _ = fs::remove_file(old);
        }
    }
    Ok(())
}

/// Unpacks [archive] into a staging dir inside [root], then swaps it in.
/// On failure the install is left exactly as it was.
pub(crate) fn apply_bundle(archive: &Path, root: &Path) -> Result<()> {
    apply_bundle_with_hook(archive, root, None)
}

pub(crate) fn apply_bundle_with_hook(
    archive: &Path,
    root: &Path,
    hook: Option<&mut dyn FnMut(&str) -> Result<()>>,
) -> Result<()> {
    let stage = root.join(STAGING_DIR);
    delete_quietly(&stage);
    create_dir_0700(&stage).map_err(|_| WRITE)?;
    let mut hook = hook;
    let result = (|| -> Result<()> {
        extract_archive(archive, &stage)?;
        if !stage.join(app_binary_name()).is_file()
            || !stage.join(server_binary_name()).is_file()
        {
            return Err(NOT_BUNDLE);
        }
        if cfg!(windows) {
            swap_windows(&stage, root, &mut hook)
        } else {
            swap_posix(&stage, root, &mut hook)
        }
    })();
    delete_quietly(&stage);
    result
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
            changes: None,
            highlights: Vec::new(),
            digest: format!("{:x}", Sha256::digest(&bytes)),
            bytes: bytes.len() as u64,
            bundle: None,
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

    fn raw_tarball(entries: &[(&str, &[u8], u32)], link: Option<(&str, &str)>) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data, mode) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(data.len() as u64);
            header.set_mode(*mode);
            let gnu = header.as_gnu_mut().unwrap();
            gnu.name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            builder.append(&header, *data).unwrap();
        }
        if let Some((name, target)) = link {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            let gnu = header.as_gnu_mut().unwrap();
            gnu.name[..name.len()].copy_from_slice(name.as_bytes());
            gnu.linkname[..target.len()].copy_from_slice(target.as_bytes());
            header.set_cksum();
            builder.append(&header, &[][..]).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn tarball(entries: &[(&str, &[u8], u32)], link: Option<(&str, &str)>) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data, mode) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(data.len() as u64);
            header.set_mode(*mode);
            builder.append_data(&mut header, name, *data).unwrap();
        }
        if let Some((name, target)) = link {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            builder.append_link(&mut header, name, target).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn fake_root(dir: &Path) {
        fs::create_dir_all(dir.join("share/doc")).unwrap();
        fs::write(dir.join("starsync-rs"), b"old-app").unwrap();
        fs::write(dir.join("starsync-server"), b"old-server").unwrap();
        fs::write(dir.join("update.sh"), b"old-update").unwrap();
        fs::write(dir.join("share/doc/note.txt"), b"old-note").unwrap();
        fs::write(dir.join("user-notes.txt"), b"mine").unwrap();
    }

    #[test]
    fn bundle_archive_strips_wrapper_swaps_and_keeps_unrelated_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        fake_root(&root);
        let tar = tarball(
            &[
                ("starsync-0.2.0/starsync-rs", b"new-app", 0o755),
                ("starsync-0.2.0/starsync-server", b"new-server", 0o755),
                ("starsync-0.2.0/update.sh", b"new-update", 0o755),
                ("starsync-0.2.0/share/doc/note.txt", b"new-note", 0o644),
                (
                    "starsync-0.2.0/share/doc/fresh.txt",
                    b"fresh",
                    0o644,
                ),
            ],
            Some(("starsync-0.2.0/update-link", "update.sh")),
        );
        let archive = dir.path().join("update.tar.gz");
        fs::write(&archive, gzip(&tar)).unwrap();
        apply_bundle(&archive, &root).unwrap();
        assert_eq!(fs::read(root.join("starsync-rs")).unwrap(), b"new-app");
        assert_eq!(fs::read(root.join("starsync-server")).unwrap(), b"new-server");
        assert_eq!(fs::read(root.join("update.sh")).unwrap(), b"new-update");
        assert_eq!(fs::read(root.join("share/doc/fresh.txt")).unwrap(), b"fresh");
        assert_eq!(fs::read(root.join("user-notes.txt")).unwrap(), b"mine");
        assert!(root.join("share/doc/note.txt").exists(), "same-name kept");
        assert!(!root.join("starsync-0.2.0").exists(), "wrapper stripped");
        assert!(!root.join(STAGING_DIR).exists());
        assert!(!root.join(BACKUP_DIR).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(root.join("starsync-rs")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
            let link = fs::read_link(root.join("update-link")).unwrap();
            assert_eq!(link, PathBuf::from("update.sh"));
        }
    }

    #[test]
    fn loop_clone_does_not_include_old_removed_files() {
        // The swap moves whole top-level entries, so an old file under a
        // same-named top-level dir is replaced with the new tree.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        fake_root(&root);
        fs::write(root.join("share/doc/obsolete.txt"), b"gone").unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        // Only a new share file, no starsync binaries -> not a bundle.
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(3);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, "starsync-x/share/doc/note.txt", &b"new"[..])
            .unwrap();
        let raw = builder.into_inner().unwrap();
        let archive = dir.path().join("bad.tar.gz");
        fs::write(&archive, gzip(&raw)).unwrap();
        assert!(apply_bundle(&archive, &root).is_err());
        assert_eq!(fs::read(root.join("starsync-rs")).unwrap(), b"old-app");
        assert_eq!(fs::read(root.join("share/doc/obsolete.txt")).unwrap(), b"gone");
        assert!(!root.join(STAGING_DIR).exists());
    }

    #[test]
    fn bundle_preflight_bounds_sizes_and_reserves_updater_paths() {
        assert!(validate_sizes([MAX_UNPACKED_BYTES, 0]).is_ok());
        assert!(validate_sizes([MAX_UNPACKED_BYTES, 1]).is_err());
        assert!(validate_sizes([1, u64::MAX]).is_err());
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("bundle.tar.gz");
        for name in [".update-staging/file", ".UPDATE-BACKUP. /file", DOWNLOAD_FILE] {
            let entry = format!("wrapper/{name}");
            let raw = raw_tarball(&[(&entry, b"bad", 0o644)], None);
            fs::write(&archive, gzip(&raw)).unwrap();
            assert_eq!(extract_archive(&archive, dir.path()), Err("Update refused: reserved archive entry."));
        }
    }

    #[test]
    fn unsafe_archive_entries_and_links_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        fake_root(&root);
        for entries in [
            vec![("starsync-x/../../escape", &b"bad"[..], 0o644)],
            vec![("/abs", &b"bad"[..], 0o644)],
        ] {
            let archive = dir.path().join("evil.tar.gz");
            fs::write(&archive, gzip(&raw_tarball(&entries, None))).unwrap();
            assert!(apply_bundle(&archive, &root).is_err());
            assert!(!root.join(STAGING_DIR).exists());
        }
        let link = raw_tarball(
            &[
                ("starsync-x/starsync-rs", b"a", 0o755),
                ("starsync-x/starsync-server", b"b", 0o755),
            ],
            Some(("starsync-x/link", "../../../etc/passwd")),
        );
        let archive = dir.path().join("link.tar.gz");
        fs::write(&archive, gzip(&link)).unwrap();
        assert!(apply_bundle(&archive, &root).is_err());
        assert_eq!(fs::read(root.join("starsync-rs")).unwrap(), b"old-app");
    }

    #[test]
    fn bundle_links_require_portable_relative_targets() {
        let dirs = ["lib".to_owned()];
        assert!(link_stays_inside(&dirs, "../bin/tool"));
        assert!(link_stays_inside(&dirs, "libmpv.so.2"));
        for target in ["C:/tool", "D:tool", "alias/../tool", "../../tool", "/tool"] {
            assert!(!link_stays_inside(&dirs, target));
        }
        assert!(safe_segments("bundle/C:/tool").is_err());
    }

    #[test]
    fn bundle_links_cannot_share_paths_with_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        fake_root(&root);
        let files = [
            ("bundle/starsync-rs", &b"app"[..], 0o755),
            ("bundle/starsync-server", &b"server"[..], 0o755),
            ("bundle/lib/helper", &b"helper"[..], 0o644),
        ];
        let tar = dir.path().join("test.tar.gz");
        fs::write(&tar, gzip(&tarball(&files, Some(("bundle/lib", "bin"))))).unwrap();
        let zip = dir.path().join("test.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&zip).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        writer.add_symlink("bundle/lib", "bin", opts).unwrap();
        for (name, data, _) in files {
            writer.start_file(name, opts).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
        for archive in [tar, zip] {
            assert_eq!(apply_bundle(&archive, &root), Err("Update refused: unsafe symlink."));
            assert_eq!(fs::read(root.join("starsync-rs")).unwrap(), b"old-app");
            assert!(!root.join(STAGING_DIR).exists());
        }
    }

    #[test]
    fn swap_failure_rolls_back_everything() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        fake_root(&root);
        let tar = tarball(
            &[
                ("starsync-x/starsync-rs", b"new-app", 0o755),
                ("starsync-x/starsync-server", b"new-server", 0o755),
                ("starsync-x/share/doc/note.txt", b"new-note", 0o644),
            ],
            None,
        );
        let archive = dir.path().join("u.tar.gz");
        fs::write(&archive, gzip(&tar)).unwrap();
        for step in ["aside:starsync-rs", "in:starsync-rs", "in:starsync-server", "in:share"] {
            let mut hook = |at: &str| -> Result<()> {
                if at == step {
                    Err("injected")
                } else {
                    Ok(())
                }
            };
            assert!(apply_bundle_with_hook(&archive, &root, Some(&mut hook)).is_err());
            assert_eq!(fs::read(root.join("starsync-rs")).unwrap(), b"old-app");
            assert_eq!(fs::read(root.join("starsync-server")).unwrap(), b"old-server");
            assert_eq!(fs::read(root.join("share/doc/note.txt")).unwrap(), b"old-note");
            assert!(!root.join(STAGING_DIR).exists());
            assert!(!root.join(BACKUP_DIR).exists());
        }
    }

    #[test]
    fn zip_bundle_archive_extracts_modes_and_swaps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        fake_root(&root);
        let zip_path = dir.path().join("update.zip");
        {
            let file = fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            for (name, data, mode) in [
                ("starsync-0.2.0/starsync-rs", &b"new-app"[..], 0o755),
                ("starsync-0.2.0/starsync-server", &b"new-server"[..], 0o755),
                ("starsync-0.2.0/update.sh", &b"new-update"[..], 0o755),
                ("starsync-0.2.0/share/doc/note.txt", &b"zip-note"[..], 0o644),
            ] {
                let options = zip::write::SimpleFileOptions::default().unix_permissions(mode);
                writer.start_file(name, options).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        apply_bundle(&zip_path, &root).unwrap();
        assert_eq!(fs::read(root.join("starsync-rs")).unwrap(), b"new-app");
        assert_eq!(fs::read(root.join("starsync-server")).unwrap(), b"new-server");
        assert_eq!(fs::read(root.join("update.sh")).unwrap(), b"new-update");
        assert_eq!(fs::read(root.join("share/doc/note.txt")).unwrap(), b"zip-note");
        assert!(!root.join(STAGING_DIR).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(root.join("starsync-rs")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[test]
    fn cleanup_sweeps_leftovers_and_old_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        fake_root(&root);
        fs::create_dir_all(root.join(STAGING_DIR).join("x")).unwrap();
        fs::create_dir_all(root.join(BACKUP_DIR)).unwrap();
        fs::write(root.join(DOWNLOAD_FILE), b"partial").unwrap();
        fs::write(root.join("share/doc/thing.dll.old"), b"o").unwrap();
        fs::write(root.join("starsync-server.old.42"), b"o").unwrap();
        cleanup_update_leftovers(&root);
        assert!(!root.join(STAGING_DIR).exists());
        assert!(!root.join(BACKUP_DIR).exists());
        assert!(!root.join(DOWNLOAD_FILE).exists());
        assert!(!root.join("share/doc/thing.dll.old").exists());
        assert!(!root.join("starsync-server.old.42").exists());
        assert_eq!(fs::read(root.join("starsync-rs")).unwrap(), b"old-app");
    }

    #[test]
    fn find_install_root_requires_packaged_layout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pkg");
        fs::create_dir_all(&root).unwrap();
        let exe = root.join(app_binary_name());
        fs::write(&exe, b"x").unwrap();
        assert!(find_install_root(&exe).is_none());
        fs::write(root.join(server_binary_name()), b"s").unwrap();
        assert_eq!(find_install_root(&exe), Some(root));
        let stray = dir.path().join("stray-binary");
        assert!(find_install_root(&stray).is_none());
    }

    #[test]
    fn bundle_download_and_apply_verifies_and_runs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        fake_root(&root);
        let tar = tarball(
            &[
                ("starsync-x/starsync-rs", b"new-app", 0o755),
                ("starsync-x/starsync-server", b"new-server", 0o755),
            ],
            None,
        );
        let bytes = gzip(&tar);
        let mut release = fixture().1;
        release.bundle = Some(super::super::feed::Bundle {
            actions_id: None,
            url: "https://example.org/bundle.tar.gz".into(),
            bytes: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(&bytes)),
        });
        let exe = root.join("starsync-rs");
        let download = |_url: &str, dest: &Path, expected: u64, sha: &str, progress: &mut dyn FnMut(u8)| -> Result<()> {
            fs::write(dest, &bytes).unwrap();
            let got = fs::read(dest).unwrap();
            if got.len() as u64 != expected || format!("{:x}", Sha256::digest(&got)) != sha {
                return Err(BAD);
            }
            progress(100);
            Ok(())
        };
        let mut last = 0;
        let mut say = |_: &str| {};
        let installed = download_and_apply_with(
            &release,
            &root,
            &exe,
            &mut |p| last = p,
            &mut say,
            &download,
        )
        .unwrap();
        assert!(installed.bundle);
        assert_eq!(last, 100);
        assert_eq!(fs::read(&exe).unwrap(), b"new-app");
        assert_eq!(fs::read(root.join("starsync-server")).unwrap(), b"new-server");
        assert!(!root.join(DOWNLOAD_FILE).exists());
        assert!(!root.join(STAGING_DIR).exists());
    }
}
