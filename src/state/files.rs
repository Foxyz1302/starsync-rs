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

use std::collections::HashMap;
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
    /// the grouped library when anything changed.
    pub(crate) fn poll_files(&mut self) -> bool {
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
        s.poll_files();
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
