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

use starsync_core::library::{
    LocalEpisode, LocalFile, LocalKind, LocalLibrary, LocalShow, group_local, next_after_path,
    parse_release_name,
};
use starsync_core::watch_session::WatchSession;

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

/// A remembered poster result for a file (disk cache entry + duration
/// + decoded image; the decoded image lives on the entry so the small
/// shared poster cache evicting it never re-requests the thumbnail).
/// Failed/remembered-broken files are entries with `failed = true` and
/// no image, so the poll loop does not re-enqueue them forever.
#[derive(Debug, Clone)]
pub(crate) struct ThumbEntry {
    pub version: (u64, i64),
    pub duration_ms: i64,
    pub image: Option<rune::Image>,
    pub failed: bool,
}

/// Cached metadata for a Recent row (presence and size), filled off
/// the UI thread so the view never stats.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RecentMeta {
    pub exists: bool,
    pub size: u64,
}

pub(crate) mod recent_meta {
    pub(crate) use super::RecentMeta;
}

fn stat_recent(path: &str) -> RecentMeta {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => RecentMeta { exists: true, size: meta.len() },
        _ => RecentMeta { exists: false, size: 0 },
    }
}

/// One local-only playback (no room): the file, its watch session
/// (core `WatchSession`, fed from the poll sampler), and the
/// resume seek still owed once the duration is known.
pub(crate) struct LocalPlay {
    pub path: String,
    pub title: String,
    pub watch: WatchSession,
    /// Runtime seconds as last seen (0 while unknown).
    pub runtime: f64,
    /// Resume point to seek to when the duration lands.
    pub resume_pending: Option<f64>,
    /// Checkpointed at the end already (seeking back re-arms).
    pub at_end: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum VisibleCard {
    Show(usize),
    Movie(usize),
}

pub(crate) struct GroupedFiles {
    cards: HashMap<String, VisibleCard>,
    library: LocalLibrary,
    metadata: HashMap<String, (u64, i64)>,
}

pub(crate) fn group_scans(scans: &[Arc<FolderScan>], folders: &[String]) -> GroupedFiles {
    let videos: Vec<_> = scans.iter().flat_map(|scan| scan.videos.iter().cloned()).collect();
    let metadata = videos.iter().map(|f| (f.path.clone(), (f.size, f.modified_ms))).collect();
    let library = group_local(&videos, folders);
    let mut cards = HashMap::new();
    for (i, show) in library.shows().iter().enumerate() {
        cards.insert(format!("show:{}", show.key), VisibleCard::Show(i));
    }
    for (i, movie) in library.movies().iter().enumerate() {
        cards.insert(format!("movie:{}", movie.path()), VisibleCard::Movie(i));
    }
    GroupedFiles { library, metadata, cards }
}

impl State {
    // -- place -------------------------------------------------------

    pub(crate) fn select_files_place(&mut self, place: FilesPlace) {
        let same = self.files_place == place;
        self.files_place = place;
        self.files_show_hidden = false;
        if !same {
            self.files_lib_dirty = true;
        }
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
        self.files_season_pick = None;
        let show = self.files_library().and_then(|lib| lib.show(show_key)).cloned();
        let mut entries = Vec::new();
        if let Some(show) = &show {
            if let Some(m) = self.identification.show_match(show) {
                entries.push(m.entry.clone());
            }
            for season in &show.seasons {
                if let Some(first) = season.episodes.first() {
                    if let Some(m) = self.identification.effective_match(first) {
                        entries.push(m.entry.clone());
                    }
                }
            }
        }
        for entry in entries {
            self.refresh_entry_art(&entry);
        }
        if let Some(show) = &show {
            if self.waker.is_some() || self.identification.search_override.is_some() {
                self.identification.want_show(show);
            }
        }
        let keys: Vec<_> = self.files_library().and_then(|lib| lib.show(show_key))
            .into_iter().flat_map(|show| &show.seasons)
            .filter_map(|season| crate::files::anilist::Target::for_file(season.episodes.first()?))
            .map(|target| target.key).collect();
        for key in keys {
            self.refresh_file_art(&key);
        }
    }

    pub(crate) fn close_files_show(&mut self) {
        self.files_open_shows.remove(&self.files_place.key());
        self.files_season_pick = None;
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
        self.files_recent_meta.clear();
        self.files_recent_meta_inflight.clear();
        self.files_recent_meta_rx = None;
        // Explicit rescan forgets remembered-broken files (Dart
        // `ThumbCache.forget`) so they get one fresh try; successful
        // thumbs stay cached by path+size+mtime.
        self.thumbs.retain(|_, entry| !entry.failed);
        self.files_lib_dirty = true;
    }

    fn start_files_scan(&mut self, folder: &str, _rescan: bool) {
        // Test seam: synchronous fake scans, no thread.
        if let Some(fake) = &self.files_scan_fake {
            let found = lock_fake_scan(fake).get(folder).cloned();
            match found {
                Some(scan) => {
                    self.files_scans.insert(folder.to_owned(), Arc::new(scan));
                    self.files_lib_dirty = true;
                }
                None => {
                    self.files_scans.insert(folder.to_owned(), Arc::new(FolderScan::empty()));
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
        // Starting spinner (Dart `_starting`): clear once the open had
        // a moment to land or failed.
        if let Some(starting) = self.files_starting.clone() {
            let landed = self.now_playing_file.as_deref() == Some(starting.as_str())
                || self.local_play.as_ref().is_some_and(|lp| lp.path == starting);
            if self.files_error.is_some() || (landed && self.ui_clock - self.files_starting_at >= 0.05) {
                self.files_starting = None;
                changed = true;
            }
        }
        changed |= self.poll_recent_meta();
        self.process_pending_local_open(scale);
        if let Some(result) = self.local_opening.poll() {
            self.finish_local_open(result);
            changed = true;
        }
        self.ensure_files_scans();
        if let Some(rx) = &self.files_scan_rx {
            let mut landings: Vec<ScanLanding> = Vec::new();
            while let Ok(item) = rx.try_recv() {
                landings.push(item);
            }
            for (generation, folder, scan) in landings {
                if self.files_scan_inflight.get(&folder) == Some(&generation) {
                    self.files_scan_inflight.remove(&folder);
                    self.files_scans.insert(folder, Arc::new(scan));
                    self.files_lib_dirty = true;
                    changed = true;
                }
                // else: superseded or folder removed — dropped.
            }
        }
        // Only one grouping job at a time. While it runs, dirty records
        // *any* change of place or scan. Never install a superseded result.
        if let Some(rx) = &self.files_grouping {
            match rx.try_recv() {
                Ok(grouped) => {
                    self.files_grouping = None;
                    if !self.files_lib_dirty {
                        self.install_files_library(grouped);
                    }
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.files_grouping = None;
                    self.files_error = Some("Could not group files".into());
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.files_lib_dirty && self.files_grouping.is_none() {
            self.rebuild_files_library();
            // A new library view supersedes queued thumbnail work
            // (Dart's cancelled-tile rule, at rescan granularity);
            // clear the in-flight markers too so stale outcomes
            // cannot drop a newer request's marker.
            if let Some(svc) = &self.thumb_service {
                svc.bump_generation();
                self.thumbs_inflight.clear();
            }
            changed = true;
        }
        self.request_thumbs();
        changed |= self.poll_thumbs(scale);
        changed
    }

    // -- recent metadata (async, no view-time stat) ------------------

    fn poll_recent_meta(&mut self) -> bool {
        let mut changed = false;
        if let Some(rx) = &self.files_recent_meta_rx {
            let mut landed = Vec::new();
            while let Ok(item) = rx.try_recv() {
                landed.push(item);
            }
            for (path, meta) in landed {
                self.files_recent_meta_inflight.remove(&path);
                if self.files_recent_meta.get(&path).copied() != Some(meta) {
                    self.files_recent_meta.insert(path, meta);
                    changed = true;
                }
            }
        }
        if self.tab != ShellTab::Library
            || self.library_source != LibrarySource::Files
            || self.files_place != FilesPlace::Recent
        {
            return changed;
        }
        // A recent list is small. One batch replaces a thread per path,
        // and a rescan drops the old receiver before accepting new stats.
        if !self.files_recent_meta_inflight.is_empty() {
            return changed;
        }
        let paths: Vec<_> = self.settings.recent_files.iter()
            .filter(|p| !self.files_recent_meta.contains_key(*p)).cloned().collect();
        if paths.is_empty() { return changed; }
        let Some(wake) = self.waker.clone() else {
            for path in paths {
                let meta = stat_recent(&path);
                self.files_recent_meta.insert(path, meta);
            }
            return true;
        };
        let (tx, rx) = mpsc::channel();
        self.files_recent_meta_inflight.extend(paths.iter().cloned());
        self.files_recent_meta_rx = Some(rx);
        std::thread::spawn(move || {
            for path in paths {
                let meta = stat_recent(&path);
                if tx.send((path, meta)).is_err() { break; }
                wake();
            }
        });
        changed
    }

    /// Cached metadata for a Recent row; absent means "not known yet,
    /// assume present" (no view-time stat).
    pub(crate) fn files_recent_meta(&self, path: &str) -> RecentMeta {
        self.files_recent_meta
            .get(path)
            .copied()
            .unwrap_or(RecentMeta { exists: true, size: 0 })
    }

    /// The folder is missing/unreadable, from the scan result (no
    /// view-time stat).
    pub(crate) fn files_folder_missing(&self, dir: &str) -> bool {
        self.files_scans.get(dir).is_some_and(|scan| scan.root_missing)
    }

    // -- thumbnails --------------------------------------------------

    pub(crate) fn thumb_for(&self, path: &str) -> Option<&ThumbEntry> {
        self.thumbs.get(path).filter(|entry| !entry.failed)
    }

    /// The decoded poster image for [path], if landed and usable.
    pub(crate) fn thumb_image(&self, path: &str) -> Option<&rune::Image> {
        self.thumbs
            .get(path)
            .and_then(|entry| entry.image.as_ref())
            .filter(|img| img.is_ready() && img.error().is_none())
    }

    pub(crate) fn thumb_duration_ms(&self, path: &str) -> Option<i64> {
        self.thumbs
            .get(path)
            .filter(|entry| !entry.failed)
            .map(|entry| entry.duration_ms)
    }

    fn touch_thumb(&mut self, path: &str) {
        self.thumb_order.retain(|p| p != path);
        self.thumb_order.push_back(path.to_owned());
    }

    /// Keep lightweight duration and version data after releasing both
    /// image representations. The visible working set may exceed the
    /// budget temporarily. Evict it only after tiles leave the viewport.
    fn trim_thumbs(&mut self) {
        const MAX_RESIDENT: usize = 160;
        const MAX_BYTES: usize = 96 << 20;
        let cost = |path: &String| {
            let [w, h] = self.thumbs.get(path).and_then(|t| t.image.as_ref())
                .and_then(|image| image.size()).unwrap_or([480, 270]);
            self.thumb_bytes.get(path).map_or(0, Vec::len)
                + w as usize * h as usize * 4
        };
        let mut bytes: usize = self.thumb_order.iter().map(cost).sum();
        if self.thumb_order.len() <= MAX_RESIDENT && bytes <= MAX_BYTES {
            return;
        }
        let pending = self.pending_art.as_ref().map(|a| &a.kind);
        let mut remaining = self.thumb_order.len();
        let mut victims = Vec::new();
        for p in &self.thumb_order {
            if remaining <= MAX_RESIDENT && bytes <= MAX_BYTES {
                break;
            }
            if self.thumb_visible.contains(p)
                || self.now_playing_file.as_ref() == Some(p)
                || self.file_details_path.as_ref() == Some(p)
                || matches!(pending, Some(super::art::ArtKind::FilePath(path)) if path == p)
            {
                continue;
            }
            bytes = bytes.saturating_sub(cost(p));
            remaining -= 1;
            victims.push(p.clone());
        }
        for path in victims {
            self.thumb_bytes.remove(&path);
            if let Some(t) = self.thumbs.get_mut(&path) {
                t.image = None;
            }
        }
        self.thumb_order.retain(|p| self.thumb_bytes.contains_key(p));
    }

    pub(super) fn ensure_thumb_service(&mut self) {
        if self.thumb_service.is_none() && let Some(start) = self.thumb_factory.take() {
            self.thumb_service = Some(start());
        }
    }

    /// Viewport observer callback (tile became visible): start the
    /// 120 ms on-screen timer. The first report marks observer mode
    /// and drops any provisional entries.
    pub(crate) fn thumb_shown(&mut self, path: &str, now: f64, pos: f32) {
        if !self.thumb_observer_seen {
            self.thumb_observer_seen = true;
            self.thumb_visible.clear();
            self.thumb_visible_at.clear();
            self.thumb_visible_pos.clear();
        }
        if self.thumb_bytes.contains_key(path) {
            self.touch_thumb(path);
        }
        self.thumb_visible.insert(path.to_owned());
        self.thumb_visible_at.entry(path.to_owned()).or_insert(now);
        self.thumb_visible_pos.insert(path.to_owned(), pos);
    }

    /// Viewport observer callback (tile left the screen): cancel a
    /// queued/in-flight request for it (not remembered as failure).
    pub(crate) fn thumb_hidden(&mut self, path: &str) {
        self.thumb_visible.remove(path);
        self.thumb_visible_at.remove(path);
        self.thumb_visible_pos.remove(path);
        self.trim_thumbs();
        if self.thumbs_inflight.contains(path) && !self.needs_art_thumb(path) {
            if let Some(svc) = &self.thumb_service {
                svc.cancel(path);
            }
        }
    }

    fn thumb_current(&self, path: &str, version: (u64, i64), observed: bool) -> bool {
        self.thumbs.get(path).is_some_and(|t| {
            t.version == version && (t.failed || !observed || self.thumb_bytes.contains_key(path))
        })
    }

    /// Queue posters for the current place's tiles: each show's
    /// first-episode frame and each standalone movie/other video
    /// (Dart's card frames), every file of the open show, recent rows
    /// and the file-details subject. In view mode only tiles reported
    /// visible request, after Dart's 120 ms on-screen delay, in screen
    /// order; headless state tests without a view keep the eager
    /// behavior.
    fn request_thumbs(&mut self) {
        if self.thumb_service.is_none() && self.thumb_factory.is_none() {
            return;
        }
        let now = self.ui_clock;
        self.thumb_wake_at = None;
        // The Files page is the only thing that renders local thumbs;
        // don't keep queueing/refreshing them from other tabs or when
        // the full player hides the shell. Cancel what was in flight.
        if self.tab != ShellTab::Library
            || self.library_source != LibrarySource::Files
            || self.player_mode() == crate::state::PlayerMode::Full
        {
            if !self.thumb_visible.is_empty() {
                self.thumb_visible.clear();
                self.thumb_visible_at.clear();
                self.thumb_visible_pos.clear();
                self.trim_thumbs();
            }
            if let Some(svc) = &self.thumb_service {
                for path in &self.thumbs_inflight {
                    if !self.needs_art_thumb(path) {
                        svc.cancel(path);
                    }
                }
            }
            return;
        }
        let observer_mode = self.thumb_observer_seen;
        let mut candidates = Vec::new();
        if observer_mode {
            // The observer set is already unique. Look up only visible tiles,
            // before hashing cache keys or traversing any show/episode lists.
            for path in &self.thumb_visible {
                if let Some(&(size, modified)) = self.files_metadata.get(path) {
                    if self.thumbs_inflight.contains(path)
                        || self.thumb_current(path, (size, modified), true)
                    {
                        continue;
                    }
                    candidates.push((path.clone(), size, modified));
                }
            }
        } else if self.waker.is_none() {
            // Headless state tests have no intersection observer.
            let Some(lib) = self.files_library() else { return };
            let mut seen = std::collections::HashSet::new();
            let mut push = |e: &LocalEpisode| {
                if seen.insert(e.path().to_owned()) {
                    candidates.push((e.path().to_owned(), e.file.size, e.file.modified_ms));
                }
            };
            if let Some(open) = &self.file_details_path {
                if let Some(e) = lib.by_path(open) { push(e); }
            }
            if let Some(key) = self.files_open_show_key() {
                if let Some(show) = lib.show(key) {
                    for e in show.files() { push(e); }
                }
            } else {
                for show in lib.shows() {
                    if let Some(first) = show.seasons.iter().find_map(|season| season.episodes.first()) {
                        push(first);
                    }
                }
                for e in lib.movies().iter().chain(lib.other()) { push(e); }
            }
        } else {
            return;
        }
        let mut wanted = Vec::new();
        for (path, size, modified_ms) in candidates {
            if !observer_mode && (self.thumbs_inflight.contains(&path)
                || self.thumb_current(&path, (size, modified_ms), false))
            {
                continue;
            }
            if observer_mode {
                let shown_at = self.thumb_visible_at.get(&path).copied().unwrap_or(now);
                let due = shown_at + 0.12;
                if now < due {
                    self.thumb_wake_at = Some(self.thumb_wake_at.map_or(due, |x| x.min(due)));
                    continue;
                }
            }
            wanted.push((path, size, modified_ms));
        }
        if wanted.is_empty() {
            return;
        }
        self.ensure_thumb_service();
        if observer_mode {
            wanted.sort_by(|a, b| {
                let pa = self.thumb_visible_pos.get(&a.0).copied().unwrap_or(f32::MAX);
                let pb = self.thumb_visible_pos.get(&b.0).copied().unwrap_or(f32::MAX);
                pa.total_cmp(&pb).then_with(|| a.0.cmp(&b.0))
            });
        }
        let Some(svc) = &self.thumb_service else { return };
        let generation = svc.generation();
        for (path, size, modified_ms) in wanted {
            if self.thumbs.get(&path).is_some_and(|t| t.version != (size, modified_ms)) {
                self.thumbs.remove(&path);
            }
            if self.thumb_bytes.remove(&path).is_some() {
                self.thumb_order.retain(|p| p != &path);
            }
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
            if outcome.generation != current {
                continue; // superseded by a rescan/rebuild
            }
            self.thumbs_inflight.remove(&outcome.path);
            let path = outcome.path;
            if outcome.cancelled {
                changed = true;
                continue;
            }
            match outcome.result {
                Some(result) => {
                    let image = self.image_cache.as_ref().map(|cache| {
                        cache.load_scaled(result.bytes.clone(), 480.0, scale)
                    });
                    if let Some(image) = &image {
                        self.note_image_shown(image);
                    }
                    // Raw jpeg bytes kept for the file-art send path
                    // (state/art.rs FilePath), same lifecycle as `thumbs`.
                    self.touch_thumb(&path);
                    self.thumb_bytes.insert(path.clone(), result.bytes);
                    self.thumbs.insert(
                        path,
                        ThumbEntry {
                            version: outcome.version,
                            duration_ms: result.duration_ms,
                            image,
                            failed: false,
                        },
                    );
                    changed = true;
                }
                None => {
                    self.thumb_bytes.remove(&path);
                    self.thumb_order.retain(|p| p != &path);
                    self.thumbs.insert(
                        path,
                        ThumbEntry {
                            version: outcome.version,
                            duration_ms: 0,
                            image: None,
                            failed: true,
                        },
                    );
                }
            }
        }
        self.trim_thumbs();
        changed
    }

    /// The grouped library of the current place, built once per set
    /// of scans (Dart `_libraryOf` + `_Library`): scans kept for the
    /// session, grouped with the place's folders as roots. A folder
    /// place with no scan yet has no library (the spinner shows).
    fn rebuild_files_library(&mut self) {
        self.files_lib_dirty = false;
        let old = std::mem::take(&mut self.files_libs);
        let old_metadata = std::mem::take(&mut self.files_metadata);
        let old_cards = std::mem::take(&mut self.files_card_index);
        let place = &self.files_place;
        if *place == FilesPlace::Recent {
            return;
        }
        let folders = self.files_folders_of(place);
        let scans: Vec<_> = folders.iter()
            .filter_map(|f| self.files_scans.get(f).cloned()).collect();
        if *place != FilesPlace::Library && scans.is_empty() {
            return;
        }
        // Tiny sets are cheaper to group inline. Share immutable scans with
        // the worker so the UI never duplicates a scan's sidecar map.
        if scans.iter().map(|s| s.videos.len()).sum::<usize>() < 256 {
            self.install_files_library(group_scans(&scans, &folders));
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.files_grouping = Some(rx);
        let wake = self.waker.clone();
        std::thread::spawn(move || {
            drop((old, old_metadata, old_cards));
            let grouped = group_scans(&scans, &folders);
            if tx.send(grouped).is_ok() {
                if let Some(wake) = wake { wake(); }
            }
        });
    }

    pub(crate) fn install_files_library(&mut self, grouped: GroupedFiles) {
        self.files_metadata = grouped.metadata;
        self.files_card_index = grouped.cards;
        self.files_libs.insert(self.files_place.key(), grouped.library);
        self.queue_library_art();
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
        let folders: &[String] = match place {
            FilesPlace::Recent => &[],
            FilesPlace::Library => &self.settings.folders,
            FilesPlace::Folder(dir) => std::slice::from_ref(dir),
        };
        let (mut videos, mut hidden, mut subs, mut truncated) = (0, 0, 0, false);
        for f in folders {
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
            .map(|lib| lib.shows().len())
            .unwrap_or(0);
        Some(format!("{n} {}", if n == 1 { "show" } else { "shows" }))
    }

    pub(crate) fn files_scanning(&self) -> bool {
        if self.files_grouping.is_some() { return true; }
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
        // Inspect every release, including alternate copies of the same episode.
        let newest = show.seasons.iter()
            .flat_map(|season| &season.episodes)
            .filter_map(|episode| {
                let entry = self.watch_store.entry_for_path(episode.path())?;
                entry.played.then_some((entry.at_ms, episode))
            })
            .max_by_key(|(at, _)| *at);
        if let Some((_, episode)) = newest {
            return Some(episode.key());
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


    // -- file details + play ------------------------------------------

    /// Open the file details panel for [path] (tile/row press).
    pub(crate) fn open_file_details(&mut self, path: &str) {
        self.file_details_path = Some(path.to_owned());
        let episode = self.file_details_episode(path);
        if let Some(target) = crate::files::anilist::Target::for_file(&episode) {
            self.refresh_file_art(&target.key);
        }
        if let Some(m) = self.identification.effective_match(&episode) {
            let entry = m.entry.clone();
            self.refresh_entry_art(&entry);
        }
    }

    pub(crate) fn close_file_details(&mut self) {
        self.file_details_path = None;
    }

    /// The episode the details panel shows, from any cached place
    /// library, else read from the name alone (Dart's Recent-row
    /// fallback: `matcher.episodeAt(path) ?? readLocalFile(...)`).
    pub(crate) fn file_details_episode(&self, path: &str) -> LocalEpisode {
        for lib in self.files_libs.values() {
            if let Some(e) = lib.by_path(path) {
                return e.clone();
            }
        }
        starsync_core::library::read_local_file(
            &LocalFile::new(path, 0, 0),
            &[],
        )
    }

    /// Play [path]: connected — the relay swap path, exactly like
    /// the session's Open-file button (`swap_file_path`); no room —
    /// local-only playback (direct mpv open, local transport, the
    /// watch store resumes and records). A successful put-up is
    /// remembered in Recent either way (Dart `_play`).
    pub(crate) fn play_file_path(&mut self, path: &str) {
        if !std::path::Path::new(path).is_file() {
            self.files_error = Some(format!("File not found: {path}"));
            return;
        }
        self.files_error = None;
        self.files_starting = Some(path.to_owned());
        self.files_starting_at = self.ui_clock;
        self.settings.add_recent_file(path);
        if self.sync.is_some() {
            if self.local_play.is_some() {
                self.local_opening.cancel();
                self.checkpoint_local();
                self.local_play = None;
                self.pending_local_open = None;
                self.local_clip_mode = false;
                self.preload.retire_player(&mut self.session);
            }
            self.now_playing_file = Some(path.to_owned());
            self.swap_file_path(std::path::Path::new(path));
            self.file_details_path = None;
        } else {
            self.start_local_play(path);
        }
    }

    /// Mark [path] watched/unwatched in the watch store (the
    /// details panel's Mark button).
    pub(crate) fn mark_file_watched(&mut self, path: &str, played: bool) {
        let title = self.file_details_episode(path).title;
        self.watch_store
            .set_played(path, played, &title, crate::sync::now_ms());
    }

    // -- local-only playback ------------------------------------------

    /// Start (or switch) local-only playback of [path]: checkpoint
    /// the outgoing watch, open the player body, and queue the mpv
    /// open for the next poll (which has the render scale).
    fn start_local_play(&mut self, path: &str) {
        if self.local_play.is_some() {
            self.checkpoint_local();
        }
        self.reset_playback_surface();
        let entry = self.watch_store.entry_for_path(path).cloned();
        let (played_before, resume_before) = match &entry {
            Some(e) => (e.played, e.resume_at),
            None => (false, 0.0),
        };
        let title = self
            .files_libs
            .values()
            .find_map(|lib| lib.by_path(path).map(|e| e.title.clone()))
            .unwrap_or_else(|| {
                let parsed = parse_release_name(&crate::state::file_name_of(path));
                if parsed.series.is_empty() {
                    crate::state::file_name_of(path)
                } else {
                    parsed.series
                }
            });
        self.local_play = Some(LocalPlay {
            path: path.to_owned(),
            title,
            watch: WatchSession::with_options(played_before, resume_before, 10.0),
            runtime: 0.0,
            resume_pending: if played_before || resume_before <= 0.0 {
                None
            } else {
                Some(resume_before)
            },
            at_end: false,
        });
        self.preload.retire_player(&mut self.session);
        self.now_playing_file = None;
        self.local_clip_mode = true;
        self.pending_local_open = Some(path.to_owned());
        super::refresh_status(self);
        self.file_details_path = None;
    }

    /// Process a queued local open (called from `poll_files` with
    /// the current render scale): open mpv exported like the sink's
    /// real backend does. The `local_open_fake` seam records the
    /// open instead (tests).
    fn process_pending_local_open(&mut self, scale: f32) {
        let Some(path) = self.pending_local_open.take() else { return };
        if let Some(next) = self.resolve_next_path_cached(&path) {
            if !self.thumbs.contains_key(&next) {
                self.request_file_thumb(&next);
            }
        }
        self.toasts.clear_seeks();
        if let Some(fake) = &self.local_open_fake {
            fake.lock().unwrap_or_else(|e| e.into_inner()).push(path);
            return;
        }
        let waker = self
            .waker
            .clone()
            .unwrap_or_else(|| std::sync::Arc::new(|| {}) as rune::Waker);
        let target = (
            (self.video_size.0 * scale).round().max(0.0) as u32,
            (self.video_size.1 * scale).round().max(0.0) as u32,
        );
        // Raw destination: the session fits its render size itself.
        let options = mpv_session::SessionOptions {
            audio: self.audio_flag,
            fixed_export: true,
            ..Default::default()
        };
        self.preload.retire_player(&mut self.session);
        self.stage_local_open(path, target, waker, options);
    }

    pub(crate) fn stage_local_open(
        &mut self,
        path: String,
        target: (u32, u32),
        waker: rune::Waker,
        mut options: mpv_session::SessionOptions,
    ) {
        // Never let a cancelled open play sound before the UI adopts it.
        options.start_paused = true;
        if let Err(error) = self.local_opening.start(waker.clone(), move || {
            mpv_session::Session::open_exported(path, Vec::new(), target, waker, options)
        }) {
            self.finish_local_open(Err(error));
        }
    }

    fn finish_local_open(&mut self, result: Result<mpv_session::Session, String>) {
        match result {
            Ok(mut session) => {
                self.shader_open_problem = super::configure_video(&mut session, &self.settings);
                session.set_volume(self.volume);
                session.set_muted(self.muted);
                session.set_rate(self.rate);
                if !self.paused {
                    session.play();
                }
                self.local_meter_deadline = Some(self.ui_clock + 0.25);
                self.session = Some(session);
            }
            Err(error) => {
                self.local_clip_mode = false;
                if self.local_play.take().is_some() {
                    self.files_error = Some(error.clone());
                } else if self.has_own_server_home() {
                    // A failed standalone startup clip no longer blocks home.
                    self.go_home();
                }
                self.error = Some(error);
                super::refresh_status(self);
            }
        }
    }

    /// Feed one poll sample to the local watch (connected playback
    /// uses the room watch or the Jellyfin reporter). Checkpoints
    /// once when the end is reached.
    pub(crate) fn local_watch_sample(&mut self, position: f64, duration: f64, playing: bool) {
        let mut reached_end = false;
        if let Some(lp) = &mut self.local_play {
            if duration > 0.0 {
                lp.runtime = lp.runtime.max(duration);
            }
            lp.watch
                .sample(position, playing, true, crate::sync::now_ms());
            if lp.runtime > 0.0 {
                if position >= lp.runtime - 0.5 && !lp.at_end {
                    lp.at_end = true;
                    reached_end = true;
                } else if position < lp.runtime - 5.0 {
                    lp.at_end = false;
                }
            }
        }
        // Apply a pending resume seek once the duration is known.
        let resume = self
            .local_play
            .as_ref()
            .and_then(|lp| lp.resume_pending)
            .filter(|_| duration > 0.0);
        if let Some(at) = resume {
            if let Some(session) = &self.session {
                session.seek(at);
            }
            if let Some(lp) = &mut self.local_play {
                lp.resume_pending = None;
            }
        }
        if reached_end {
            self.checkpoint_local();
        }
    }

    /// Record the local watch as it stands (pause/stop/close —
    /// Dart `WatchTracker.checkpoint`).
    pub(crate) fn checkpoint_local(&mut self) {
        if self.local_opening.pending() { return; }
        let Some(lp) = &self.local_play else { return };
        let runtime = if lp.runtime > 0.0 { lp.runtime } else { self.duration };
        let ending = starsync_core::ending_range(&[], &self.marked_chapters());
        let verdict = lp.watch.verdict(runtime, ending.map(|range| range.start));
        self.watch_store
            .record_verdict(&lp.path, &verdict, &lp.title, crate::sync::now_ms());
    }

    /// Leave local playback: checkpoint, drop the session, back to
    /// the Files library.
    pub(crate) fn leave_local_playback(&mut self) {
        self.checkpoint_local();
        self.reset_playback_surface();
        self.preload.retire_player(&mut self.session);
        self.local_play = None;
        self.pending_local_open = None;
        self.local_clip_mode = false;
        self.tab = ShellTab::Library;
        self.library_source = LibrarySource::Files;
    }

    // -- next episode ---------------------------------------------------

    /// The path of the episode after [path], from the cached place
    /// libraries only (the view's button enablement; no I/O).
    pub(crate) fn resolve_next_path_cached(&self, path: &str) -> Option<String> {
        self.files_libs.values().find_map(|lib| lib.next_episode_path(path)).map(str::to_owned)
    }

    /// The path of the episode before [path] in its show's distinct
    /// episode order (the Minimal player's previous button,
    /// local-only; cached libraries only, no I/O).
    pub(crate) fn previous_path_cached(&self, path: &str) -> Option<String> {
        self.files_libs.values().find_map(|lib| lib.previous_episode_path(path)).map(str::to_owned)
    }

    /// The next episode of [path]: from the grouped library when it
    /// has seen the file this run, else from the file's own folder
    /// scanned now (Dart `LocalNextFinder`: the folder itself is a
    /// hint, `groupLocal` rooted at its parent).
    pub(crate) fn resolve_next_path_full(&self, path: &str) -> Option<String> {
        self.resolve_next_full(path).map(|n| n.episode.path().to_owned())
    }

    /// The next episode of [path] with its skipped-numbers gap
    /// (the queue continuation's note; Dart `LocalNextFinder`).
    pub(crate) fn resolve_next_full(&self, path: &str) -> Option<starsync_core::LocalNext> {
        for lib in self.files_libs.values() {
            if let Some(next) = next_after_path(lib, path) {
                return Some(next);
            }
        }
        Self::scan_next_episode(path)
    }

    pub(super) fn scan_next_episode(path: &str) -> Option<starsync_core::LocalNext> {
        let dir = std::path::Path::new(path).parent()?.to_path_buf();
        let scan = crate::files::scanner::scan_folder_sync(&dir.to_string_lossy());
        let parent = dir
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let lib = group_local(&scan.videos, &[parent]);
        next_after_path(&lib, path)
    }

    /// "Next episode" from the player: in a room the next
    /// file goes up through the swap path; local-only it just plays.
    pub(crate) fn play_next_episode(&mut self) {
        let current = self
            .local_play
            .as_ref()
            .map(|lp| lp.path.clone())
            .or_else(|| self.file_details_path.clone());
        let Some(current) = current else { return };
        match self.resolve_next_path_full(&current) {
            Some(next) => {
                if self.local_play.is_some() && self.sync.is_none() {
                    self.settings.add_recent_file(&next);
                    self.start_local_play(&next);
                } else {
                    self.play_file_path(&next);
                }
            }
            None => {
                self.files_error = Some("No next episode in your folders".to_owned());
            }
        }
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
            jpeg_frame(10, 200, 10)
        }
    }

    struct CountingGrabber {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        frame: bool,
    }
    impl ThumbGrabber for CountingGrabber {
        fn grab(&mut self, _path: &str) -> Option<GrabbedPoster> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.frame.then(|| jpeg_frame(10, 200, 10)).flatten()
        }
    }

    fn jpeg_frame(r: u8, g: u8, b: u8) -> Option<GrabbedPoster> {
        let rgb = image::RgbImage::from_pixel(32, 24, image::Rgb([r, g, b]));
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

    fn temp_thumb_cache(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "starsync-state-thumbs-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn files_state(
        dir: std::path::PathBuf,
        scan: FolderScan,
        grabber: Box<dyn ThumbGrabber>,
    ) -> State {
        let mut s = State::default();
        s.library_source = LibrarySource::Files;
        s.settings.folders = vec!["/lib".to_owned()];
        let mut fake = HashMap::new();
        fake.insert("/lib".to_owned(), scan);
        s.files_scan_fake = Some(Arc::new(Mutex::new(fake)));
        let waker: rune::Waker = Arc::new(|| {});
        s.thumb_service = Some(crate::files::ThumbService::new(
            dir,
            grabber,
            waker,
        ));
        s
    }

    fn scan_of(paths: &[&str]) -> FolderScan {
        FolderScan {
            videos: paths
                .iter()
                .map(|p| starsync_core::library::LocalFile::new(*p, 10, 7))
                .collect(),
            ..FolderScan::default()
        }
    }

    #[test]
    fn thumbnail_workers_wait_for_a_due_tile_or_known_room_art_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = "/lib/Blue - 01.mkv";
        let make_state = || {
            let mut s = State::default();
            let cache = dir.path().to_owned();
            let (tx, rx) = std::sync::mpsc::channel();
            s.thumb_factory = Some(Box::new(move || {
                let wake = Arc::new(move || { let _ = tx.send(()); });
                crate::files::ThumbService::new(cache, Box::new(OneFrameGrabber), wake)
            }));
            s.files_metadata.insert(path.to_owned(), (10, 7));
            (s, rx)
        };
        let (mut s, ready) = make_state();
        s.tab = ShellTab::Library;
        s.library_source = LibrarySource::Files;
        s.request_thumbs();
        assert!(s.thumb_service.is_none());
        s.thumb_shown(path, 1.0, 0.0);
        s.ui_clock = 1.05;
        s.request_thumbs();
        assert!(s.thumb_service.is_none());
        s.ui_clock = 1.13;
        s.request_thumbs();
        assert!(s.thumb_factory.is_none());
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 1);
        s.request_file_thumb(path);
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 1);

        ready.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        let (mut art, ready) = make_state();
        art.request_file_thumb("unknown");
        assert!(art.thumb_service.is_none());
        art.request_file_thumb(path);
        assert_eq!(art.thumb_service.as_ref().unwrap().request_count(), 1);
        ready.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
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
        // The decoded image may trail the outcome (async ImageCache
        // decode); give it a bounded real-time window.
        let mut decoded = false;
        for _ in 0..200 {
            s.poll_files(1.0);
            if s.thumb_image("/lib/[Grp] Show - 01.mkv").is_some() {
                decoded = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(decoded, "poster image decoded and ready");
        assert_eq!(
            s.thumb_duration_ms("/lib/[Grp] Show - 01.mkv"),
            Some(90_000)
        );
        // Dekeyed by path; the library rebuilt from the fake scan.
        assert!(s.files_library().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_thumb_is_remembered_without_rerequesting_forever() {
        let dir = temp_thumb_cache("failed");
        let path = "/lib/Broken - 01.mkv";
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut s = files_state(
            dir.clone(),
            scan_of(&[path]),
            Box::new(CountingGrabber {
                calls: Arc::clone(&calls),
                frame: false,
            }),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !s.thumbs.get(path).is_some_and(|t| t.failed) {
            s.poll_files(1.0);
            assert!(std::time::Instant::now() < deadline, "remembered failure landed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let svc = s.thumb_service.as_ref().unwrap();
        assert_eq!(svc.request_count(), 1, "one job for the file");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "one grab");
        assert!(s.thumb_for(path).is_none(), "failed thumb has no entry for UI");
        assert_eq!(s.thumb_duration_ms(path), None);
        // Further polls must not re-enqueue the remembered failure.
        for _ in 0..20 {
            s.poll_files(1.0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(
            s.thumb_service.as_ref().unwrap().request_count(),
            1,
            "no repeated requests for a remembered failure"
        );
        assert!(s.thumbs_inflight.is_empty());
        // Reopening with a fresh state/service reads the remembered
        // failure from disk once and does not grab again either.
        let calls2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut reopened = files_state(
            dir.clone(),
            scan_of(&[path]),
            Box::new(CountingGrabber {
                calls: Arc::clone(&calls2),
                frame: false,
            }),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !reopened.thumbs.get(path).is_some_and(|t| t.failed) {
            reopened.poll_files(1.0);
            assert!(std::time::Instant::now() < deadline, "reopen failure landed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(reopened.thumb_service.as_ref().unwrap().request_count(), 1);
        assert_eq!(calls2.load(std::sync::atomic::Ordering::SeqCst), 0, "disk failure remembered, no re-grab");
        for _ in 0..5 {
            reopened.poll_files(1.0);
        }
        assert_eq!(reopened.thumb_service.as_ref().unwrap().request_count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_thumb_persists_reopen_and_rescan_without_regenerating() {
        let dir = temp_thumb_cache("reopen");
        let path = "/lib/Show - 01.mkv";
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut s = files_state(
            dir.clone(),
            scan_of(&[path]),
            Box::new(CountingGrabber {
                calls: Arc::clone(&calls),
                frame: true,
            }),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while s.thumb_image(path).is_none() {
            s.poll_files(1.0);
            assert!(std::time::Instant::now() < deadline, "poster landed and decoded");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 1);
        // Explicit rescan of an unchanged file keeps the cached thumb.
        s.files_lib_dirty = true;
        s.poll_files(1.0);
        for _ in 0..5 {
            s.poll_files(1.0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 1, "rescan reuses unchanged thumb");
        // Reopen: new state/service over the same disk cache.
        let calls2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut reopened = files_state(
            dir.clone(),
            scan_of(&[path]),
            Box::new(CountingGrabber {
                calls: Arc::clone(&calls2),
                frame: true,
            }),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while reopened.thumb_image(path).is_none() {
            reopened.poll_files(1.0);
            assert!(std::time::Instant::now() < deadline, "reopened poster decoded");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            calls2.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "reopen reads the disk cache without grabbing"
        );
        assert_eq!(reopened.thumb_service.as_ref().unwrap().request_count(), 1);
        assert_eq!(reopened.thumb_duration_ms(path), Some(90_000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evicted_thumbnail_keeps_duration_and_reloads_only_when_visible() {
        let dir = tempfile::tempdir().unwrap();
        let path = "/lib/Film (2023).mkv";
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut s = files_state(
            dir.path().to_owned(),
            scan_of(&[path]),
            Box::new(CountingGrabber { calls: calls.clone(), frame: true }),
        );
        let wait = |s: &mut State| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while s.thumb_image(path).is_none() {
                s.poll_files(1.0);
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        wait(&mut s);
        s.thumb_shown("visible", 0.0, 0.0);
        s.note_pending_art(super::super::art::ArtKind::FilePath("pending".into()));
        for p in ["visible", "pending"].into_iter().map(String::from).chain((0..200).map(|i| i.to_string())) {
            s.touch_thumb(&p);
            s.thumb_bytes.insert(p, vec![1]);
        }
        s.trim_thumbs();
        assert_eq!(s.thumb_bytes.len(), 160);
        assert!(s.thumb_bytes.contains_key("visible") && s.thumb_bytes.contains_key("pending"));
        assert!(!s.thumb_bytes.contains_key(path));
        assert!(s.thumb_image(path).is_none());
        assert_eq!(s.thumb_duration_ms(path), Some(90_000));
        s.poll_files(1.0);
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 1);
        s.thumb_shown(path, 0.0, 0.0);
        s.ui_clock = 1.0;
        wait(&mut s);
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 2);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn many_thumbs_do_not_loop_after_shared_image_cache_eviction() {
        let dir = temp_thumb_cache("many");
        let names: Vec<String> = (0..130)
            .map(|i| format!("/lib/Show {i:03} - 01.mkv"))
            .collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut s = files_state(
            dir.clone(),
            scan_of(&refs),
            Box::new(CountingGrabber {
                calls: Arc::clone(&calls),
                frame: true,
            }),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            s.poll_files(1.0);
            let known = s.thumbs.values().filter(|t| !t.failed).count();
            if known == names.len() && names.iter().all(|p| s.thumb_image(p).is_some()) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "all {} thumbs landed and decoded (have {known})",
                names.len()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), names.len());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), names.len());
        // Old code re-requested evicted thumb images every poll; the
        // per-entry image keeps them and no loop may appear.
        for _ in 0..10 {
            s.poll_files(1.0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(
            s.thumb_service.as_ref().unwrap().request_count(),
            names.len(),
            "no repeated requests after 130 > old 128 cache cap"
        );
        assert!(names.iter().all(|p| s.thumb_image(p).is_some()), "all thumbs stay decoded");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poster_version_check_tracks_eviction_failures_and_file_changes() {
        let mut s = State::default();
        let path = "/lib/show.mkv";
        s.thumbs.insert(path.into(), ThumbEntry {
            version: (100, 7), duration_ms: 0, image: None, failed: false,
        });
        assert!(!s.thumb_current(path, (100, 7), true));
        s.thumb_bytes.insert(path.into(), vec![1]);
        assert!(s.thumb_current(path, (100, 7), true));
        assert!(!s.thumb_current(path, (101, 7), true));
        s.thumb_bytes.clear();
        s.thumbs.get_mut(path).unwrap().failed = true;
        assert!(s.thumb_current(path, (100, 7), true));
        assert!(!s.thumb_current(path, (100, 8), true));
    }

    #[test]
    fn room_cover_request_survives_hidden_files_tab() {
        let dir = temp_thumb_cache("room-cover");
        let path = "/lib/Show - 01.mkv";
        let mut s = files_state(dir.clone(), scan_of(&[path]), Box::new(OneFrameGrabber));
        s.select_tab(ShellTab::Schedule);
        s.files_metadata.insert(path.into(), (10, 7));
        s.note_pending_art(crate::state::art::ArtKind::FilePath(path.into()));
        s.request_file_thumb(path);
        s.thumb_hidden(path);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while !s.thumb_bytes.contains_key(path) {
            s.request_thumbs();
            s.poll_thumbs(1.);
            assert!(std::time::Instant::now() < deadline, "cover request cancelled");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn thumbs_are_not_requested_off_the_files_tab() {
        let dir = temp_thumb_cache("offtab");
        let path = "/lib/Show - 01.mkv";
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut s = files_state(
            dir.clone(),
            scan_of(&[path]),
            Box::new(CountingGrabber {
                calls: Arc::clone(&calls),
                frame: true,
            }),
        );
        s.select_tab(ShellTab::Schedule);
        for _ in 0..10 {
            s.poll_files(1.0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 0, "off-tab starts no thumb work");
        assert!(s.thumbs_inflight.is_empty());
        s.select_tab(ShellTab::Library);
        s.poll_files(1.0);
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 1, "Files tab requests once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rescan_retries_a_remembered_failure_once() {
        let dir = temp_thumb_cache("rescanfail");
        let path = "/lib/Broken - 01.mkv";
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut s = files_state(
            dir.clone(),
            scan_of(&[path]),
            Box::new(CountingGrabber {
                calls: Arc::clone(&calls),
                frame: false,
            }),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !s.thumbs.get(path).is_some_and(|t| t.failed) {
            s.poll_files(1.0);
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 1);
        s.rescan_files_place();
        for _ in 0..5 {
            s.poll_files(1.0);
            if s.thumbs.get(path).is_some_and(|t| t.failed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 2, "explicit rescan retries once");
        for _ in 0..5 {
            s.poll_files(1.0);
        }
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 2, "then remembered again");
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
    fn visible_tile_delay_120ms_and_no_request_while_hidden() {
        let dir = temp_thumb_cache("delay");
        let path = "/lib/Show - 01.mkv";
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut s = files_state(
            dir.clone(),
            scan_of(&[path]),
            Box::new(CountingGrabber { calls: Arc::clone(&calls), frame: true }),
        );
        s.thumb_shown(path, 0.0, 0.0);
        s.ui_clock = 0.0;
        s.poll_files(1.0);
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 0, "holds during 120 ms");
        assert!(s.thumb_wake_at.is_some(), "wake scheduled for the deadline");
        // Gone before the delay expires: cancelled, never requested.
        s.thumb_hidden(path);
        s.ui_clock = 0.2;
        s.poll_files(1.0);
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 0, "hidden tile requests nothing");
        // Back on screen: timer restarts from the new appearance.
        s.thumb_shown(path, 0.2, 0.0);
        s.ui_clock = 0.25;
        s.poll_files(1.0);
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 0, "restarted delay");
        s.ui_clock = 0.32;
        s.poll_files(1.0);
        assert_eq!(s.thumb_service.as_ref().unwrap().request_count(), 1, "request after 120 ms on screen");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_grouping_yields_and_displaced_results_do_not_replace_the_new_place() {
        let mut s = State::default();
        s.settings.folders = vec!["/lib".into()];
        let videos = (0..512).map(|i| LocalFile::new(format!("/lib/movie{i}.mkv"), 10, 7)).collect();
        s.files_scans.insert("/lib".into(), Arc::new(FolderScan { videos, ..Default::default() }));
        s.poll_files(1.0);
        assert!(s.files_grouping.is_some() && s.files_scanning());
        s.select_files_place(FilesPlace::Recent);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while s.files_grouping.is_some() {
            s.poll_files(1.0);
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(s.files_libs.is_empty() && s.files_metadata.is_empty());
        s.select_files_place(FilesPlace::Library);
        s.poll_files(1.0);
        while s.files_grouping.is_some() {
            s.poll_files(1.0);
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(s.files_metadata.len(), 512);
        let lib = s.files_library().unwrap();
        assert_eq!(s.files_card_index.len(), lib.shows().len() + lib.movies().len());
        assert!(s.files_library().is_some());
    }

    #[test]
    fn recent_stats_share_one_batch_and_rescan_discards_old_results() {
        let mut s = State::default();
        s.tab = ShellTab::Library;
        s.library_source = LibrarySource::Files;
        s.files_place = FilesPlace::Recent;
        let root = tempfile::tempdir().unwrap();
        s.settings.recent_files = (0..3).map(|i| root.path().join(i.to_string())
            .to_string_lossy().into_owned()).collect();
        let (tx, rx) = mpsc::channel();
        s.waker = Some(Arc::new(move || { let _ = tx.send(std::thread::current().id()); }));
        s.poll_recent_meta();
        let thread = rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        for _ in 0..2 {
            assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap(), thread);
        }
        s.rescan_files_place();
        assert!(s.files_recent_meta_rx.is_none());
        assert!(s.files_recent_meta_inflight.is_empty());
        s.waker = None;
        std::fs::write(&s.settings.recent_files[0], b"demo").unwrap();
        assert!(s.poll_recent_meta());
        assert_eq!(s.files_recent_meta(&s.settings.recent_files[0]).size, 4);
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
    fn cold_local_open_keeps_user_seek_and_discards_failed_open_on_replacement_or_leave() {
        for action in ["error", "swap", "leave"] {
            let mut s = State::default();
            s.start_local_play("first.mkv");
            s.pending_local_open = None;
            let (wake, ready) = std::sync::mpsc::channel();
            s.local_opening.start(Arc::new(move || wake.send(()).unwrap()), || {
                Err("test failure".into())
            }).unwrap();
            ready.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            s.scrub_to(12., 1.);
            assert_eq!(s.local_play.as_ref().unwrap().resume_pending, Some(12.));
            s.local_open_fake = Some(Default::default());
            match action {
                "swap" => s.start_local_play("second.mkv"),
                "leave" => s.leave_local_playback(),
                _ => {}
            }
            s.poll_files(1.);
            assert_eq!(s.files_error.as_deref(), (action == "error").then_some("test failure"));
            assert_eq!(s.local_clip_mode, action == "swap");
            assert!(!s.local_opening.pending());
        }
    }

    #[test]
    fn offline_credits_need_watch_time_and_do_not_leak_to_the_next_file() {
        let mut s = State::default();
        for (name, seconds, marked, played) in [
            ("peek.mkv", 10, true, false),
            ("episode.mkv", 50, true, true),
            ("unmarked.mkv", 50, false, false),
        ] {
            s.start_local_play(name);
            assert!(s.chapters.is_empty());
            if marked {
                s.chapters.push(mpv_session::Chapter { title: "ED".into(), time: 60. });
            }
            s.duration = 100.;
            let lp = s.local_play.as_mut().unwrap();
            lp.runtime = 100.;
            for i in 0..=seconds {
                lp.watch.sample((61 - seconds + i) as f64, true, true, i * 1000);
            }
            s.checkpoint_local();
            assert_eq!(s.watch_store.is_played(name), played, "{name}");
        }
    }

    #[test]
    fn next_fallback_scans_the_files_own_folder() {
        // Dart queue_logic_test LocalNextFinder: no library has seen
        // the file — scan its folder, group with the folder as hint.
        let dir = std::env::temp_dir().join(format!(
            "starsync-next-fallback-{}",
            std::process::id()
        ));
        let ep = |n: i32| {
            let p = dir.join(format!("[Judas] Bleach - {n:03}.mkv"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&p, b"x").unwrap();
            p.to_string_lossy().into_owned()
        };
        let (p63, p65, p108) = (ep(63), ep(65), ep(108));
        let [p64] = [ep(64)];
        let s = State::default();
        assert_eq!(s.resolve_next_path_full(&p64).as_deref(), Some(p65.as_str()));
        assert_eq!(s.resolve_next_path_full(&p63).as_deref(), Some(p64.as_str()));
        assert_eq!(s.resolve_next_path_full(&p65).as_deref(), Some(p108.as_str()));
        assert!(s.resolve_next_path_full(&p108).is_none(), "last: nothing continues it");
        assert!(s.resolve_next_path_full(&dir.join("notes.mkv").to_string_lossy()).is_none());
        let _ = std::fs::remove_dir_all(&dir);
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
        // Older episodes, missing files and newer unplayed entries do not win.
        s.watch_store.set_played("/lib/Show - 01.mkv", true, "Show", 50);
        s.watch_store.set_played("/lib/Show - 04.mkv", true, "Show", 150);
        s.watch_store.set_played("/lib/Show - 03.mkv", false, "Show", 160);
        assert_eq!(s.files_last_played(&lib, &show).as_deref(), Some("show|s|e2"));
        s.watch_store.set_played("/lib/Show - 01.mkv", false, "Show", 180);
        // No played history: recent order decides.
        s.watch_store.set_played("/lib/Show - 02.mkv", false, "Show", 200);
        assert_eq!(
            s.files_last_played(&lib, &show).as_deref(),
            Some("show|s|e3")
        );
        // Next after the history pick.
        let next = show.next_after(Some("show|s|e2")).expect("next");
        assert_eq!(next.episode.episode, Some(3));

        s.files_libs.insert("library".to_owned(), lib);
        let second = "/lib/Show - 02.mkv";
        assert_eq!(s.previous_path_cached(second).as_deref(), Some("/lib/Show - 01.mkv"));
        assert_eq!(s.resolve_next_path_cached(second).as_deref(), Some("/lib/Show - 03.mkv"));
        assert!(s.previous_path_cached("/lib/Show - 01.mkv").is_none());
    }
}
