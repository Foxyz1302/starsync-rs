//! Folder scan for the Files source: the videos under a folder
//! (grouped later by core's `groupLocal`), sidecar subtitles paired
//! by stem, everything else counted and hidden. A port of Dart
//! `apps/desktop/lib/src/files/scanner.dart` (152 lines): the walk
//! is synchronous I/O, run on a worker thread by the caller.
//!
//! Rules mirrored from Dart:
//! - Symlinks are not followed (a symlink — to a folder or a file —
//!   is skipped entirely); hidden (dot) files and folders are
//!   skipped (not counted); unreadable subfolders are left out; a
//!   missing folder is an empty scan; never throws.
//! - At most [`MAX_SCANNED_FILES`] files are looked at, then the
//!   scan stops and says so (`truncated`).
//! - Sample/trailer videos under 300 MiB next to the real thing are
//!   hidden; other files are hidden too, with up to 6 example names
//!   kept for "and N other files" hints. Subtitles are not hidden.
//! - Video extensions are core's `VIDEO_EXTENSIONS`
//!   (mkv/mp4/webm/avi/mov/m4v/ts/m2ts/wmv/flv — Dart
//!   `local_library.dart:12-14`).

use std::collections::HashMap;
use std::path::Path;

use starsync_core::library::{FileKind, LocalFile, kind_of};

/// Files looked at per scan; past this the result is truncated
/// (Dart `maxScannedFiles`).
pub const MAX_SCANNED_FILES: usize = 20_000;

/// Samples and trailers under this size are hidden next to the real
/// thing (Dart `_sampleMaxBytes` = 300 << 20).
const SAMPLE_MAX_BYTES: u64 = 300 << 20;

/// One folder's scan result (Dart `FolderScan`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FolderScan {
    pub videos: Vec<LocalFile>,
    /// Non-video files and samples (subtitles and dot-entries not counted).
    pub hidden_count: usize,
    /// Up to 6 of the hidden file names.
    pub hidden_examples: Vec<String>,
    /// Video path -> subtitle files next to it with the same base
    /// name (`Ep 01.mkv` -> `Ep 01.srt`, `Ep 01.en.ass`).
    pub subtitles: HashMap<String, Vec<String>>,
    pub(crate) subtitle_count: Option<usize>,
    /// Stopped after the file limit.
    pub truncated: bool,
    /// The folder itself could not be opened (missing/unreadable):
    /// the Files page's "Folder not found" state without a view-time
    /// stat.
    pub root_missing: bool,
}

impl FolderScan {
    pub fn empty() -> Self {
        Self::default()
    }
    pub fn subtitle_file_count(&self) -> usize {
        // Scans are immutable once published. Synthetic scans may omit the total.
        self.subtitle_count.unwrap_or_else(|| Self::count_subtitles(&self.subtitles))
    }
    fn count_subtitles(subtitles: &HashMap<String, Vec<String>>) -> usize {
        let mut seen = std::collections::HashSet::new();
        for list in subtitles.values() {
            seen.extend(list.iter());
        }
        seen.len()
    }
}

/// Scans [dir] recursively (Dart `scanFolderSync`); blocks, so call
/// it from a worker thread. Never fails: a missing/unreadable
/// folder is an empty scan.
pub fn scan_folder_sync(dir: &str) -> FolderScan {
    scan_folder_sync_capped(dir, MAX_SCANNED_FILES)
}

/// [`scan_folder_sync`] with an explicit file cap (tests).
pub fn scan_folder_sync_capped(dir: &str, max_files: usize) -> FolderScan {
    let mut videos: Vec<LocalFile> = Vec::new();
    let mut subs: Vec<String> = Vec::new();
    let mut examples: Vec<String> = Vec::new();
    let mut hidden = 0usize;
    let mut seen = 0usize;
    let mut truncated = false;
    let root = Path::new(dir).to_path_buf();
    let mut root_missing = false;
    let mut pending: Vec<std::path::PathBuf> = vec![root.clone()];
    'walk: while let Some(current) = pending.pop() {
        let entries = match std::fs::read_dir(&current) {
            Ok(rd) => rd,
            Err(_) => {
                if current == root {
                    root_missing = true;
                }
                continue;
            }
        };
        let mut paths: Vec<std::path::PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.starts_with('.') {
                continue;
            }
            // followLinks: false — symlinks are neither followed
            // into nor counted as files.
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                pending.push(path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            seen += 1;
            if seen > max_files {
                truncated = true;
                break 'walk;
            }
            let path_text = path.to_string_lossy().into_owned();
            let kind = kind_of(&name);
            if kind == FileKind::Subtitle {
                subs.push(path_text);
                continue;
            }
            let size = if kind == FileKind::Video { meta.len() } else { 0 };
            let modified_ms = filetime_ms(&meta);
            let lower = name.to_lowercase();
            let sample = kind == FileKind::Video
                && (lower.contains("sample") || lower.contains("trailer"))
                && size < SAMPLE_MAX_BYTES;
            if kind != FileKind::Video || sample {
                hidden += 1;
                if examples.len() < 6 {
                    examples.push(name);
                }
                continue;
            }
            videos.push(LocalFile::new(path_text, size, modified_ms));
        }
    }
    let subtitles = sidecars(&videos, &subs);
    FolderScan {
        videos,
        hidden_count: hidden,
        hidden_examples: examples,
        subtitle_count: Some(FolderScan::count_subtitles(&subtitles)),
        subtitles,
        truncated,
        root_missing,
    }
}

fn filetime_ms(meta: &std::fs::Metadata) -> i64 {
    match meta.modified() {
        Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_millis() as i64,
            Err(e) => -(e.duration().as_millis() as i64),
        },
        Err(_) => 0,
    }
}

/// Subtitles in the same folder whose name is the video's base name,
/// optionally followed by `.lang` / `.forced` style suffixes
/// (Dart `_sidecars`).
fn sidecars(videos: &[LocalFile], subs: &[String]) -> HashMap<String, Vec<String>> {
    let mut by_stem: HashMap<String, Vec<String>> = HashMap::new();
    for s in subs {
        let stem = strip_extension(s);
        by_stem.entry(stem.clone()).or_default().push(s.clone());
        // `Ep 01.en.ass`, `Ep 01.en.forced.ass`: also index shorter stems.
        let mut shorter = stem;
        for _ in 0..2 {
            let Some(dot) = shorter.rfind('.') else { break };
            let sep = shorter.rfind(['/', '\\']).map(|i| i as i64).unwrap_or(-1);
            if (dot as i64) <= sep + 1 {
                break;
            }
            let suffix = &shorter[dot + 1..];
            // Language / flag tags only (en, eng, pt-BR, forced, sdh):
            // a suffix with digits is part of the name.
            if !is_lang_suffix(suffix) {
                break;
            }
            shorter = shorter[..dot].to_owned();
            by_stem.entry(shorter.clone()).or_default().push(s.clone());
        }
    }
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for v in videos {
        if let Some(list) = by_stem.get(&strip_extension(&v.path)) {
            let mut sorted: Vec<String> = list.iter().cloned().collect::<std::collections::HashSet<_>>().into_iter().collect();
            sorted.sort();
            out.insert(v.path.clone(), sorted);
        }
    }
    out
}

fn is_lang_suffix(suffix: &str) -> bool {
    // ^[A-Za-z]{2,8}(-[A-Za-z]{2,4})?$
    let (main, rest) = match suffix.split_once('-') {
        Some((a, b)) => (a, Some(b)),
        None => (suffix, None),
    };
    if !(2..=8).contains(&main.len()) || !main.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    match rest {
        None => true,
        Some(r) => (2..=4).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_alphabetic()),
    }
}

fn strip_extension(path: &str) -> String {
    let dot = path.rfind('.');
    let sep = path.rfind(['/', '\\']).map(|i| i as i64).unwrap_or(-1);
    match dot {
        Some(d) if (d as i64) > sep + 1 => path[..d].to_owned(),
        _ => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "starsync-scan-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(root: &Path, rel: &str, size: usize) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0u8; size]).unwrap();
    }

    // files_scanner_test.dart: classifies, skips hidden and samples,
    // pairs sidecar subtitles (symlinks skipped per Dart policy).
    #[test]
    fn classifies_skips_hidden_and_samples_pairs_subtitles() {
        let root = temp_root("main");
        touch(&root, "Show/[Grp] Show - 01 [1080p].mkv", 10);
        touch(&root, "Show/[Grp] Show - 01 [1080p].ass", 10);
        touch(&root, "Show/[Grp] Show - 02 [1080p].mkv", 10);
        touch(&root, "Show/[Grp] Show - 02 [1080p].en.srt", 10);
        touch(&root, "Show/[Grp] Show - 02 [1080p].en.forced.srt", 10);
        touch(&root, "Show/unrelated.srt", 10);
        touch(&root, "Show/sample-show.mkv", 10);
        touch(&root, "Show/info.nfo", 10);
        touch(&root, "Show/cover.jpg", 10);
        touch(&root, "Movie.2020.1080p.BluRay.mp4", 10);
        touch(&root, "Movie.2020.1080p.BluRay.nfo", 10);
        touch(&root, ".hidden.mkv", 10);
        touch(&root, ".cache/inside.mkv", 10);
        touch(&root, "deep/a/b/c/clip.webm", 10);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("Show"), root.join("link-to-show")).ok();
            std::os::unix::fs::symlink(
                root.join("Movie.2020.1080p.BluRay.mp4"),
                root.join("link.mkv"),
            )
            .ok();
        }

        let scan = scan_folder_sync(&root.to_string_lossy());
        let mut names: Vec<&str> = scan.videos.iter().map(|v| v.name()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "Movie.2020.1080p.BluRay.mp4",
                "[Grp] Show - 01 [1080p].mkv",
                "[Grp] Show - 02 [1080p].mkv",
                "clip.webm",
            ]
        );
        assert_eq!(scan.subtitle_count, Some(3));
        assert_eq!(scan.subtitle_file_count(), 3);
        assert_eq!(scan.hidden_count, 4, "sample, nfo, jpg, nfo");
        assert_eq!(scan.hidden_examples.len(), 4);
        assert!(scan.hidden_examples.iter().any(|n| n == "sample-show.mkv"));
        assert!(!scan.truncated);
        let p = |rel: &str| root.join(rel).to_string_lossy().into_owned();
        assert_eq!(
            scan.subtitles.get(&p("Show/[Grp] Show - 01 [1080p].mkv")).cloned(),
            Some(vec![p("Show/[Grp] Show - 01 [1080p].ass")])
        );
        assert_eq!(
            scan.subtitles.get(&p("Show/[Grp] Show - 02 [1080p].mkv")).cloned(),
            Some(vec![
                p("Show/[Grp] Show - 02 [1080p].en.forced.srt"),
                p("Show/[Grp] Show - 02 [1080p].en.srt"),
            ])
        );
        assert!(!scan.subtitles.contains_key(&p("Movie.2020.1080p.BluRay.mp4")));
        let ep = scan
            .videos
            .iter()
            .find(|v| v.name().contains("- 02"))
            .expect("ep2");
        assert_eq!(ep.size, 10);
        assert_eq!(
            starsync_core::library::read_local_file(ep, &[]).episode,
            Some(2)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_lang_suffixes_pair_a_subtitle() {
        let root = temp_root("lang");
        touch(&root, "Show.mkv", 10);
        touch(&root, "Show.pt-BR.srt", 10);
        touch(&root, "Show.S01E01.srt", 10);
        let scan = scan_folder_sync(&root.to_string_lossy());
        assert_eq!(
            scan.subtitles.get(&root.join("Show.mkv").to_string_lossy().into_owned()),
            Some(&vec![root.join("Show.pt-BR.srt").to_string_lossy().into_owned()])
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stops_after_the_file_limit_and_missing_folder_is_empty() {
        let root = temp_root("cap");
        for i in 0..30 {
            touch(&root, &format!("f{i}.mkv"), 0);
        }
        let scan = scan_folder_sync_capped(&root.to_string_lossy(), 12);
        assert!(scan.truncated);
        assert_eq!(scan.videos.len(), 12);
        let missing = scan_folder_sync(&root.join("nope").to_string_lossy());
        assert!(missing.videos.is_empty());
        assert!(!missing.truncated);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hidden_examples_stop_at_six() {
        let root = temp_root("examples");
        for i in 0..9 {
            touch(&root, &format!("note{i}.txt"), 0);
        }
        let scan = scan_folder_sync(&root.to_string_lossy());
        assert_eq!(scan.hidden_count, 9);
        assert_eq!(scan.hidden_examples.len(), 6);
        let _ = std::fs::remove_dir_all(&root);
    }
}
