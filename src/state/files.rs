//! Files-state: the place the Files page shows (Library / Recent /
//! a folder — Dart `files_page.dart`'s `_open`), folder scans in
//! flight and their session cache, the grouped library per place,
//! and the last-played lookup the show cards/page use. Thumbnail
//! requests and local-only playback extend this file in the same
//! slice; the scan/store seams below are what they build on.
//!
//! Scans run on a worker thread per folder (Dart runs the walk in
//! an isolate); a superseded scan's late landing is dropped by
//! generation. Dart scans a folder when first needed and on
//! Rescan, keeping the result for the app session — so does this:
//! entering the Files tab starts scans for folders not yet scanned
//! (plus an explicit Rescan), it does not rescan every visit.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};

use starsync_core::library::{LocalEpisode, LocalKind, LocalLibrary, LocalShow, group_local};

use crate::files::scanner::{FolderScan, scan_folder_sync_capped, MAX_SCANNED_FILES};
use crate::state::{LibrarySource, ShellTab, State};

/// The place that shows every watched folder together (Dart
/// `libraryPlace`).
pub const LIBRARY_PLACE_KEY: &str = "\u{0}library";

/// Where the Files page is: the whole library, Recent, or one folder
/// (Dart `files_page.dart`: null = Recent, `libraryPlace`, or a dir).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum FilesPlace {
    #[default]
    Library,
    Recent,
    Folder(String),
}

impl FilesPlace {
    pub(crate) fn key(&self) -> String {
        match self {
            FilesPlace::Library => LIBRARY_PLACE_KEY.to_owned(),
            FilesPlace::Recent => String::new(),
            FilesPlace::Folder(dir) => dir.clone(),
        }
    }
}

/// One finished scan landing from a worker thread: (generation, folder, scan).
pub(crate) type ScanLanding = (u64, String, FolderScan);

/// A landed poster frame for a file (disk cache entry + duration;
/// the decoded image rides the shared poster cache under
/// `thumb:<path>`).
#[derive(Debug, Clone)]
pub(crate) struct ThumbEntry {
    pub key: String,
    pub jpg_path: PathBuf,
    pub duration_ms: i64,
}

impl State {
    // -- place -------------------------------------------------------

    pub(crate) fn select_files_place(&mut self, place: FilesPlace) {
        self.files_place = place;
        self.files_show_hidden = false;
        self.files_lib_dirty = true;
        self.ensure_files_scans();
    }

    /// The folders [place] needs scanned (Dart `_foldersOf`).
    pub(crate) fn files_folders_of(&self, place: &FilesPlace) -> Vec<String> {
        match place {
            FilesPlace::Recent => Vec::new(),
            FilesPlace::Library => self.settings.folders.clone(),
            FilesPlace::Folder(dir) => vec![dir.clone()],
        }
    }

    /// The show open in the current place, if any (per-place map,
    /// Dart `_openShows`).
    pub(crate) fn files_open_show_key(&self) -> Option<&str> {
        self.files_open_shows.get(&self.files_place.key()).map(|s| s.as_str())
    }

    pub(crate) fn open_files_show(&mut self, show_key: &str) {
        self.files_open_shows
            .insert(self.files_place.key(), show_key.to_owned());
    }

    pub(crate) fn close_files_show(&mut self) {
        self.files_open_shows.remove(&self.files_place.key());
    }

    // -- scanning ----------------------------------------------------

    /// Start scans for the current place's unscanned folders
    /// (Dart `_scanFor`). No-op off the Files tab.
    pub(crate) fn ensure_files_scans(&mut self) {
        if self.tab != ShellTab::Library || self.library_source != LibrarySource::Files {
            return;
        }
        let folders = self.files_folders_of(&self.files_place.clone());
        for folder in folders {
            if !self.files_scans.contains_key(&folder)
                && !self.files_scan_inflight.contains_key(&folder)
            {
                self.start_files_scan(&folder, false);
            }
        }
    }

    /// Rescan the current place's folders (the Rescan button);
    /// in-flight scans for them are superseded by generation.
    pub(crate) fn rescan_files_place(&mut self) {
        let folders = self.files_folders_of(&self.files_place.clone());
        for folder in folders {
            self.start_files_scan(&folder, true);
        }
        self.files_lib_dirty = true;
    }

    fn start_files_scan(&mut self, folder: &str, _rescan: bool) {
        // Test seam: synchronous fake scans, no thread.
        if let Some(fake) = &self.files_scan_fake {
            let found = lock_fake_scan(fake).get(folder).cloned();
            match found {
                Some(scan) => {
                    self.files_scans.insert(folder.to_owned(), scan);
                    self.files_lib_dirty = true;
                }
                None => {
                    self.files_scans.insert(folder.to_owned(), FolderScan::empty());
                    self.files_lib_dirty = true;
                }
            }
            return;
        }
        self.files_scan_gen += 1;
        let generation = self.files_scan_gen;
        self.files_scan_inflight.insert(folder.to_owned(), generation);
        if self.files_scan_rx.is_none() {
            let (tx, rx) = mpsc::channel::<ScanLanding>();
            self.files_scan_tx = Some(tx);
            self.files_scan_rx = Some(rx);
        }
        let Some(tx) = self.files_scan_tx.clone() else { return };
        let folder_owned = folder.to_owned();
        let waker = self
            .waker
            .clone()
            .unwrap_or_else(|| std::sync::Arc::new(|| {}) as rune::Waker);
        std::thread::spawn(move || {
            let scan = scan_folder_sync_capped(&folder_owned, MAX_SCANNED_FILES);
            let _ = tx.send((generation, folder_owned, scan));
            waker();
        });
    }

    /// Drain finished scans (called from `poll_library` each frame):
    /// land current-generation results, drop stale ones, rebuild
    /// the grouped library when anything changed, then service
    /// thumbnails for the place's tiles.
    pub(crate) fn poll_files(&mut self, scale: f32) -> bool {
        let mut changed = false;
        self.ensure_files_scans();
        if let Some(rx) = &self.files_scan_rx {
            let mut landings: Vec<ScanLanding> = Vec::new();
            while let Ok(item) = rx.try_recv() {
                landings.push(item);
            }
            for (generation, folder, scan) in landings {
                if self.files_scan_inflight.get(&folder) == Some(&generation) {
                    self.files_scan_inflight.remove(&folder);
                    self.files_scans.insert(folder, scan);
                    self.files_lib_dirty = true;
                    changed = true;
                }
                // else: superseded or folder removed — dropped.
            }
        }
        if self.files_lib_dirty {
            self.rebuild_files_library();
            // A new library view supersedes queued thumbnail work
            // (Dart's cancelled-tile rule, at rescan granularity).
            if let Some(svc) = &self.thumb_service {
                svc.bump_generation();
            }
            changed = true;
        }
        self.request_thumbs();
        changed |= self.poll_thumbs(scale);
        changed
    }

    // -- thumbnails --------------------------------------------------

    pub(crate) fn thumb_for(&self, path: &str) -> Option<&ThumbEntry> {
        self.thumbs.get(path)
    }

    /// The decoded poster image for [path], if landed and usable.
    pub(crate) fn thumb_image(&self, path: &str) -> Option<&rune::Image> {
        self.poster(&format!("thumb:{path}"))
    }

    pub(crate) fn thumb_duration_ms(&self, path: &str) -> Option<i64> {
        self.thumbs.get(path).map(|t| t.duration_ms)
    }

    /// Queue posters for the current place's tiles: each show's
    /// first-episode frame and each standalone movie/other video
    /// (Dart's card frames), plus every file of the open show
    /// (its episode rows) and the file-details subject.
    /// Approximation of Dart's lazy per-tile requests (see report).
    fn request_thumbs(&mut self) {
        if self.thumb_service.is_none() {
            return;
        }
        let Some(lib) = self.files_library().cloned() else { return };
        let mut wanted: Vec<(String, u64, i64)> = Vec::new();
        let mut add = |e: &LocalEpisode, wanted: &mut Vec<(String, u64, i64)>| {
            wanted.push((e.file.path.clone(), e.file.size, e.file.modified_ms));
        };
        for show in &lib.shows {
            if let Some(first) = show.episodes().first() {
                add(first, &mut wanted);
            }
        }
        for m in &lib.movies {
            add(m, &mut wanted);
        }
        for o in &lib.other {
            add(o, &mut wanted);
        }
        if let Some(key) = self.files_open_show_key() {
            if let Some(show) = lib.show(key) {
                for e in show.files() {
                    add(e, &mut wanted);
                }
            }
        }
        if let Some(open) = &self.file_details_path_cache {
            if let Some(e) = lib.by_path(open) {
                add(e, &mut wanted);
            }
        }
        let Some(svc) = &self.thumb_service else { return };
        let generation = svc.generation();
        for (path, size, modified_ms) in wanted {
            if self.thumbs_inflight.contains(&path) {
                continue;
            }
            let key = crate::files::thumbnails::thumbnail_key(&path, size, modified_ms);
            let fresh = self
                .thumbs
                .get(&path)
                .is_some_and(|t| t.key == key && self.images.contains_key(&format!("thumb:{path}")));
            if fresh {
                continue;
            }
            self.thumbs.remove(&path);
            self.thumbs_inflight.insert(path.clone());
            svc.request(&path, size, modified_ms, generation);
        }
    }

    fn poll_thumbs(&mut self, scale: f32) -> bool {
        let Some(svc) = &self.thumb_service else { return false };
        let outcomes = svc.poll_results();
        if outcomes.is_empty() {
            return false;
        }
        let current = svc.generation();
        let mut changed = false;
        for outcome in outcomes {
            self.thumbs_inflight.remove(&outcome.path);
            if outcome.generation != current {
                continue; // superseded by a rescan/rebuild
            }
            let Some(result) = outcome.result else { continue };
            let path = outcome.path.clone();
            if let Some(cache) = &self.image_cache {
                let image = cache.load_scaled(result.bytes.clone(), 480.0, scale);
                self.insert_image(format!("thumb:{path}"), image);
            }
            self.thumbs.insert(
                path,
                ThumbEntry {
                    key: result.key,
                    jpg_path: result.jpg_path,
                    duration_ms: result.duration_ms,
                },
            );
            changed = true;
        }
        changed
    }

    /// The grouped library of the current place, built once per set
    /// of scans (Dart `_libraryOf` + `_Library`): scans kept for the
    /// session, grouped with the place's folders as roots. A folder
    /// place with no scan yet has no library (the spinner shows).
    fn rebuild_files_library(&mut self) {
        self.files_lib_dirty = false;
        self.files_libs.clear();
        let place = self.files_place.clone();
        if place == FilesPlace::Recent {
            return;
        }
        let folders = self.files_folders_of(&place);
        let scans: Vec<FolderScan> = folders
            .iter()
            .filter_map(|f| self.files_scans.get(f).cloned())
            .collect();
        if place != FilesPlace::Library && scans.is_empty() {
            return;
        }
        let videos: Vec<starsync_core::library::LocalFile> =
            scans.iter().flat_map(|s| s.videos.iter().cloned()).collect();
        let lib = group_local(&videos, &folders);
        self.files_libs.insert(place.key(), lib);
    }

    /// The current place's grouped library, if built (see
    /// `rebuild_files_library`).
    pub(crate) fn files_library(&self) -> Option<&LocalLibrary> {
        self.files_libs.get(&self.files_place.key())
    }

    /// The library of [place] (the show page's back context reads the
    /// place it was opened from, which is always the current one).
    pub(crate) fn files_library_for(&self, place: &FilesPlace) -> Option<&LocalLibrary> {
        self.files_libs.get(&place.key())
    }

    /// Totals over [place]'s scans (Dart `_Library`'s getters).
    pub(crate) fn files_totals(&self, place: &FilesPlace) -> (usize, usize, usize, bool) {
        let folders = self.files_folders_of(place);
        let (mut videos, mut hidden, mut subs, mut truncated) = (0, 0, 0, false);
        for f in &folders {
            if let Some(scan) = self.files_scans.get(f) {
                videos += scan.videos.len();
                hidden += scan.hidden_count;
                subs += scan.subtitle_file_count();
                truncated |= scan.truncated;
            }
        }
        (videos, hidden, subs, truncated)
    }

    /// "scanning…", "N videos", or None before the first scan
    /// (Dart `_folderStatus`).
    pub(crate) fn files_folder_status(&self, dir: &str) -> Option<String> {
        if self.files_scan_inflight.contains_key(dir) {
            return Some("scanning…".to_owned());
        }
        self.files_scans.get(dir).map(|scan| {
            let n = scan.videos.len();
            format!("{n} {}", if n == 1 { "video" } else { "videos" })
        })
    }

    /// "scanning…", "N shows", or None (Dart `_libraryStatus`).
    pub(crate) fn files_library_status(&self) -> Option<String> {
        let folders = &self.settings.folders;
        if folders.iter().any(|f| self.files_scan_inflight.contains_key(f)) {
            return Some("scanning…".to_owned());
        }
        if folders.is_empty() || folders.iter().any(|f| !self.files_scans.contains_key(f)) {
            return None;
        }
        let n = self
            .files_library_for(&FilesPlace::Library)
            .map(|lib| lib.shows.len())
            .unwrap_or(0);
        Some(format!("{n} {}", if n == 1 { "show" } else { "shows" }))
    }

    pub(crate) fn files_scanning(&self) -> bool {
        self.files_folders_of(&self.files_place.clone())
            .iter()
            .any(|f| self.files_scan_inflight.contains_key(f))
    }

    // -- folders ------------------------------------------------------

    /// Add a folder (the dialog landed): store it, open its place,
    /// scan it (Dart `_addFolder`).
    pub(crate) fn add_files_folder(&mut self, dir: &str) {
        self.settings.add_folder(dir);
        self.select_files_place(FilesPlace::Folder(dir.to_owned()));
    }

    /// Remove a folder: store, session scan and inflight go with it;
    /// its place falls back to the Library (Dart `_removeFolder`).
    pub(crate) fn remove_files_folder(&mut self, dir: &str) {
        self.settings.remove_folder_path(dir);
        self.files_scans.remove(dir);
        self.files_scan_inflight.remove(dir);
        if self.files_place == FilesPlace::Folder(dir.to_owned()) {
            self.files_place = FilesPlace::Library;
            self.files_open_shows.remove(dir);
        }
        self.files_lib_dirty = true;
    }

    // -- watch-driven lookups ----------------------------------------

    /// The last episode of [show] played here: the newest watch-history
    /// entry marked played whose file is an episode of the show, else
    /// the last one opened (Recent), by episode key (Dart
    /// `_FilesPageState._lastPlayed`).
    pub(crate) fn files_last_played(&self, library: &LocalLibrary, show: &LocalShow) -> Option<String> {
        for (key, entry) in self.watch_store.entries_newest_first() {
            if !entry.played {
                continue;
            }
            let Some(path) = key.strip_prefix("file:") else { continue };
            if let Some(e) = library.by_path(path) {
                if e.show_key == show.key && e.kind == LocalKind::Episode {
                    return Some(e.key());
                }
            }
        }
        for p in &self.settings.recent_files {
            if let Some(e) = library.by_path(p) {
                if e.show_key == show.key && e.kind == LocalKind::Episode {
                    return Some(e.key());
                }
            }
        }
        None
    }

    /// The episode of [library] at [path], if it knows one (the
    /// Recent row's title source, minus the L2 match: Dart's
    /// `matcher.episodeAt`).
    pub(crate) fn files_episode_at<'a>(library: &'a LocalLibrary, path: &str) -> Option<&'a LocalEpisode> {
        library.by_path(path)
    }
}

fn lock_fake_scan(
    fake: &Arc<Mutex<HashMap<String, FolderScan>>>,
) -> std::sync::MutexGuard<'_, HashMap<String, FolderScan>> {
    fake.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::thumbnails::{GrabbedPoster, ThumbGrabber};

    struct OneFrameGrabber;
    impl ThumbGrabber for OneFrameGrabber {
        fn grab(&mut self, _path: &str) -> Option<GrabbedPoster> {
            let rgb = image::RgbImage::from_pixel(32, 24, image::Rgb([10, 200, 10]));
            let mut out: Vec<u8> = Vec::new();
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
                std::io::Cursor::new(&mut out),
                85,
            );
            encoder
                .encode(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .ok()?;
            Some(GrabbedPoster {
                jpeg: out,
                duration_ms: 90_000,
            })
        }
    }

    #[test]
    fn thumbs_requested_for_tiles_and_landed_with_duration() {
        let dir = std::env::temp_dir().join(format!(
            "starsync-state-thumbs-{}",
            std::process::id()
        ));
        let mut s = State::default();
        s.library_source = LibrarySource::Files;
        s.settings.folders = vec!["/lib".to_owned()];
        let mut fake = HashMap::new();
        fake.insert(
            "/lib".to_owned(),
            FolderScan {
                videos: vec![starsync_core::library::LocalFile::new(
                    "/lib/[Grp] Show - 01.mkv",
                    10,
                    7,
                )],
                ..FolderScan::default()
            },
        );
        s.files_scan_fake = Some(Arc::new(Mutex::new(fake)));
        let waker: rune::Waker = Arc::new(|| {});
        s.thumb_service = Some(crate::files::ThumbService::new(
            dir.clone(),
            Box::new(OneFrameGrabber),
            waker,
        ));
        // Drive polls (real worker thread) until the poster lands.
        let mut landed = false;
        for _ in 0..200 {
            s.poll_files(1.0);
            if s.thumb_for("/lib/[Grp] Show - 01.mkv").is_some() {
                landed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(landed, "poster landed");
        assert_eq!(
            s.thumb_duration_ms("/lib/[Grp] Show - 01.mkv"),
            Some(90_000)
        );
        // Dekeyed by path; the library rebuilt from the fake scan.
        assert!(s.files_library().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scan_with(names: &[&str]) -> FolderScan {
        FolderScan {
            videos: names
                .iter()
                .map(|n| starsync_core::library::LocalFile::new(*n, 10, 0))
                .collect(),
            ..FolderScan::default()
        }
    }

    #[test]
    fn stale_scan_landing_is_dropped_fresh_one_lands() {
        let mut s = State::default();
        s.library_source = LibrarySource::Files;
        let (tx, rx) = mpsc::channel::<ScanLanding>();
        s.files_scan_tx = Some(tx.clone());
        s.files_scan_rx = Some(rx);
        s.settings.folders = vec!["/lib".to_owned()];
        s.files_scan_inflight.insert("/lib".to_owned(), 7);
        // Generation 6 landing: superseded, dropped.
        tx.send((6, "/lib".to_owned(), scan_with(&["/lib/old.mkv"]))).unwrap();
        // Generation 7 landing: current, lands.
        tx.send((7, "/lib".to_owned(), scan_with(&["/lib/new.mkv"]))).unwrap();
        s.poll_files(1.0);
        let scan = s.files_scans.get("/lib").expect("landed");
        assert_eq!(scan.videos[0].path, "/lib/new.mkv");
        assert!(s.files_scan_inflight.is_empty());
        assert!(s.files_library().is_some(), "library rebuilt from landed scan");
    }

    #[test]
    fn last_played_prefers_played_history_then_recent() {
        let mut s = State::default();
        let files: Vec<starsync_core::library::LocalFile> = [1, 2, 3]
            .iter()
            .map(|n| {
                starsync_core::library::LocalFile::new(
                    format!("/lib/Show - {n:02}.mkv"),
                    10,
                    0,
                )
            })
            .collect();
        let lib = group_local(&files, &["/lib".to_owned()]);
        let show = lib.show("show").expect("show").clone();
        // Recent says ep3, history says ep2 played (newer): history wins.
        s.settings.recent_files = vec!["/lib/Show - 03.mkv".to_owned()];
        s.watch_store.set_played("/lib/Show - 02.mkv", true, "Show", 100);
        assert_eq!(
            s.files_last_played(&lib, &show).as_deref(),
            Some("show|s|e2")
        );
        // No played history: recent order decides.
        s.watch_store.set_played("/lib/Show - 02.mkv", false, "Show", 200);
        assert_eq!(
            s.files_last_played(&lib, &show).as_deref(),
            Some("show|s|e3")
        );
        // Next after the history pick.
        let next = show.next_after(Some("show|s|e2")).expect("next");
        assert_eq!(next.episode.episode, Some(3));
    }
}
