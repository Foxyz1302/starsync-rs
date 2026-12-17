//! Cache complete translations only. The key includes dialogue and timing,
//! so edits on Bilibili invalidate the entry, even for the same video ID.
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub(super) fn path(dir: &Path, source: &str, model: &str) -> PathBuf {
    let hash = Sha256::new()
        .chain_update(b"bili-zh-en-v1\0")
        .chain_update(model)
        .chain_update([0])
        .chain_update(source)
        .finalize();
    dir.join(format!("{hash:x}.srt"))
}
const MAX: u64 = 8 * 1024 * 1024;

pub(super) fn load(path: &Path, source: &str) -> Option<String> {
    let mut out = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX + 1)
        .read_to_string(&mut out)
        .ok()?;
    if out.len() as u64 > MAX || !super::translate::matches_source(source, &out) {
        return None;
    }
    Some(out)
}

pub(super) fn save(path: &Path, text: &str) -> std::io::Result<()> {
    if text.len() as u64 > MAX {
        return Ok(());
    }
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(text.as_bytes())?;
    tmp.persist(path)?;
    Ok(())
}
