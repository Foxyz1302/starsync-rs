mod episodes;
use super::{LibrarySource, State};
use crate::files::anilist::{self, Corrections, Entry, Match, Matches, Target};
use starsync_core::library::{LocalEpisode, LocalKind, LocalShow, match_key, normalize_series};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc::{self, Receiver}},
    time::{Duration, Instant},
};

type RankedReply = Result<anilist::Ranked, &'static str>;
type Reply = Result<Vec<Entry>, &'static str>;

type LookupJob = Box<dyn FnOnce() + Send>;

/// Lazily created on the first lookup. The scheduler limits outstanding
/// requests to one lookup and two downloads. Separate queues keep the
/// AniList rate-limit sleep from holding up cover downloads.
#[derive(Default)]
struct LookupWorkers(Option<mpsc::Sender<LookupJob>>);

impl LookupWorkers {
    fn submit(&mut self, count: usize, job: impl FnOnce() + Send + 'static) {
        let queue = self.0.get_or_insert_with(|| {
            let (tx, rx) = mpsc::channel::<LookupJob>();
            let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
            for _ in 0..count {
                let rx = rx.clone();
                std::thread::spawn(move || loop {
                    let task = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok(task) = task else { break };
                    task();
                });
            }
            tx
        });
        if queue.send(Box::new(job)).is_err() {
            self.0 = None;
        }
    }
}

/// What a pin covers (Dart `PinScope`): the whole show or one folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PinScope {
    Show,
    Folder,
}

/// The effective match of one file: a folder pin, else a show pin,
/// else the manual/auto match row (Dart `ShowMatcher.seasonMatch`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct MatchRef<'a> {
    pub entry: &'a Entry,
    pub offset: i32,
    pub pinned: Option<PinScope>,
    pub pin_folder: Option<&'a str>,
}

/// "Wrong show?" dialog state (Dart `WrongShowDialog`).
pub(crate) struct WrongShowState {
    pub show_key: String,
    pub show_title: String,
    pub folders: Vec<String>,
    pub query: rune::TextEdit,
    /// Null: the whole show; else one of its folders.
    pub folder: Option<String>,
    pub results: Vec<Entry>,
    pub searching: bool,
    pub error: Option<String>,
}

/// One season row of "Episode numbers…" (Dart `_fields`).
pub(crate) struct EpisodeNumberRow {
    pub season: Option<i32>,
    pub title: String,
    pub first_file_episode: i32,
    pub field: rune::TextEdit,
}

/// "Episode numbers…" dialog state.
pub(crate) struct EpisodeNumbersState {
    pub show_key: String,
    pub show_title: String,
    pub rows: Vec<EpisodeNumberRow>,
}

/// Keep one pending snapshot per profile and let the existing settings
/// worker drain it. Never hold this lock during serialization or I/O.
#[derive(Clone, Default)]
pub(super) struct PendingCorrections(Arc<Mutex<CorrectionWrites>>);

#[derive(Default)]
struct CorrectionWrites {
    next: Option<(Corrections, mpsc::Sender<bool>)>,
    // Last durable matches while a change is outstanding. A failed save
    // rolls back optimistic match edits, including any coalesced edits.
    rollback: Option<Matches>,
}

impl PendingCorrections {
    pub(super) fn write_latest(self, path: PathBuf) {
        let next = self.0.lock().unwrap_or_else(|e| e.into_inner()).next.take();
        let Some((mut data, done)) = next else { return };
        let mut saved = anilist::save_corrections(&path, &data).is_ok();
        // Downloaded detail rows are disposable. Never let them crowd
        // out user corrections in the size-limited matcher store.
        if !saved && !data.entries.is_empty() {
            data.entries.clear();
            saved = anilist::save_corrections(&path, &data).is_ok();
        }
        if saved {
            let mut writes = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if writes.rollback.is_some() {
                writes.rollback = Some(data.matches);
            }
        }
        let _ = done.send(saved);
    }
}

#[derive(Default)]
pub(crate) struct Identification {
    episodes: episodes::Episodes,
    file: Option<PathBuf>,
    pending_save: PendingCorrections,
    save_result: Option<Receiver<bool>>,
    pub matches: Matches,
    pub show_pins: BTreeMap<String, Entry>,
    pub folder_pins: BTreeMap<String, Entry>,
    /// Season offsets keyed `offset:<showKey>|<season|''>` (Dart
    /// `ShowMatcher.setOffset`).
    pub offsets: BTreeMap<String, i32>,
    pub editing: String,
    pub query: rune::TextEdit,
    pub results: Vec<Entry>,
    pub message: String,
    pub pending: VecDeque<Target>,
    active: Option<(Target, Receiver<RankedReply>)>,
    lookups: LookupWorkers,
    downloads: LookupWorkers,
    next: Option<Instant>,
    pub wrong_show: Option<WrongShowState>,
    pub episode_numbers: Option<EpisodeNumbersState>,
    dialog_seq: u64,
    dialog_active: Option<(u64, Receiver<Reply>)>,
    /// Test seam: synchronous AniList search answers (dialog and auto
    /// lookups) without a network thread.
    pub search_override: Option<Vec<Entry>>,
    art: Vec<Receiver<(String, Option<Vec<u8>>)>>,
    wanted: VecDeque<String>,
    seen: HashSet<String>,
    reviewed: HashSet<String>,
}

fn offset_key(show_key: &str, season: Option<i32>) -> String {
    format!(
        "offset:{show_key}|{}",
        season.map(|n| n.to_string()).unwrap_or_default()
    )
}

fn my_query(title: &str) -> String {
    let mut out = String::new();
    let mut in_sep = false;
    for ch in title.chars() {
        if ch == '.' || ch == '_' {
            if !in_sep {
                out.push(' ');
                in_sep = true;
            }
        } else {
            out.push(ch);
            in_sep = false;
        }
    }
    out.trim().to_owned()
}

impl Identification {
    pub fn load(&mut self, dir: Option<&Path>) {
        if let Some(dir) = dir {
            let file = dir.join("file-anilist.json");
            let store = anilist::load_corrections(&file);
            self.episodes.entries = store.entries;
            self.matches = store.matches;
            self.show_pins = store.show_pins;
            self.folder_pins = store.folder_pins;
            self.offsets = store.offsets;
            self.file = Some(file);
        }
    }

    pub fn busy(&self) -> bool {
        self.active.is_some() || !self.pending.is_empty()
    }

    fn persist(&mut self) {
        let Some(file) = &self.file else { return };
        let data = Corrections {
            entries: self.episodes.entries.clone(),
            matches: self.matches.clone(),
            show_pins: self.show_pins.clone(),
            folder_pins: self.folder_pins.clone(),
            offsets: self.offsets.clone(),
        };
        let (done, result) = mpsc::channel();
        self.save_result = Some(result);
        let old = self.pending_save.0.lock().unwrap_or_else(|e| e.into_inner())
            .next.replace((data, done));
        if old.is_none() {
            super::settings::persist_corrections(file.clone(), self.pending_save.clone());
        }
    }

    fn poll_save(&mut self) -> bool {
        let Some(result) = &self.save_result else { return false };
        let saved = match result.try_recv() {
            Ok(saved) => saved,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => false,
        };
        self.save_result = None;
        let previous = self.pending_save.0.lock().unwrap_or_else(|e| e.into_inner()).rollback.take();
        if !saved {
            if let Some(previous) = previous {
                self.matches = previous;
            }
            self.message = "Could not save AniList matches".into();
        }
        !saved
    }

    pub fn edit(&mut self, target: &Target) {
        self.query = rune::TextEdit::new(target.query());
        self.editing = target.key.clone();
        self.results.clear();
        self.message.clear();
    }

    pub fn lookup(&mut self, target: Target) {
        if self.busy() || self.query.text.trim().is_empty() {
            return;
        }
        self.message.clear();
        self.results.clear();
        self.pending.push_back(target);
    }

    /// Current stored offset of one season (the explicit offset map,
    /// else the match row's legacy offset for the season's first
    /// file).
    pub fn season_offset(&self, show_key: &str, season: Option<i32>) -> i32 {
        if let Some(v) = self.offsets.get(&offset_key(show_key, season)) {
            return *v;
        }
        0
    }

    #[cfg(test)]
    pub fn set_season_offset(&mut self, show_key: &str, season: Option<i32>, offset: i32) {
        self.update_season_offset(show_key, season, offset);
        self.persist();
    }

    fn update_season_offset(&mut self, show_key: &str, season: Option<i32>, offset: i32) {
        let key = offset_key(show_key, season);
        if offset == 0 {
            self.offsets.remove(&key);
        } else {
            self.offsets.insert(key, offset);
        }
        let prefix = format!(
            "{show_key}|{}|",
            season.map(|n| n.to_string()).unwrap_or_default()
        );
        for (k, m) in self.matches.range_mut(prefix.clone()..) {
            if !k.starts_with(&prefix) {
                break;
            }
            m.offset = offset;
        }
    }

    /// Inline ± offset control: updates the season offset and the
    /// match row (kept in step for the existing inline UI/tests).
    pub fn adjust_offset(&mut self, e: &LocalEpisode, step: i32) {
        let Some(target) = Target::for_file(e) else { return };
        let current = self
            .effective_match(e)
            .map(|m| m.offset)
            .unwrap_or(0);
        let next = current.saturating_add(step).clamp(-10000, 10000);
        let key = offset_key(&target.show_key, e.season);
        if next == 0 {
            self.offsets.remove(&key);
        } else {
            self.offsets.insert(key, next);
        }
        if let Some(m) = self.matches.get_mut(&target.key) {
            m.offset = next;
        }
        self.persist();
    }

    /// Nearest folder pin at or above [folder] (Dart `folderPin`).
    pub fn folder_pin(&self, folder: &str) -> Option<(&str, &Entry)> {
        let mut f = folder.to_owned();
        while !f.is_empty() {
            if let Some((key, entry)) = self.folder_pins.get_key_value(&f) {
                return Some((key.as_str(), entry));
            }
            let Some(cut) = f.rfind(['/', '\\']) else { break };
            if cut == 0 {
                break;
            }
            f.truncate(cut);
        }
        None
    }

    /// Effective match for [e] (Dart `seasonMatch`): folder pin wins,
    /// else show pin, else the match row; extras use their season key.
    pub fn effective_match<'a>(&'a self, e: &LocalEpisode) -> Option<MatchRef<'a>> {
        if e.kind == LocalKind::Other {
            return None;
        }
        if let Some((folder, entry)) = self.folder_pin(e.folder()) {
            let offset = self.season_offset(&e.show_key, e.season);
            return Some(MatchRef {
                entry,
                offset,
                pinned: Some(PinScope::Folder),
                pin_folder: Some(folder),
            });
        }
        if let Some(entry) = self.show_pins.get(&e.show_key) {
            let offset = self.season_offset(&e.show_key, e.season);
            return Some(MatchRef {
                entry,
                offset,
                pinned: Some(PinScope::Show),
                pin_folder: None,
            });
        }
        let key = if e.kind == LocalKind::Extra {
            match_key(&e.show_key, e.season, e.season_name.as_deref())
        } else {
            Target::for_file(e)?.key
        };
        let m = self.matches.get(&key)?;
        let explicit = self.offsets.get(&offset_key(&e.show_key, e.season)).copied();
        Some(MatchRef {
            entry: &m.entry,
            offset: explicit.unwrap_or(m.offset),
            pinned: None,
            pin_folder: None,
        })
    }

    /// The offset used for [e]'s displayed episode number (effective
    /// match offset, else the season's stored offset).
    pub fn offset_of(&self, e: &LocalEpisode) -> i32 {
        if let Some(m) = self.effective_match(e) {
            return m.offset;
        }
        if let Some(v) = self.offsets.get(&offset_key(&e.show_key, e.season)) {
            return *v;
        }
        if let Some(target) = Target::for_file(e) {
            if let Some(m) = self.matches.get(&target.key) {
                return m.offset;
            }
        }
        0
    }

    /// Show-level effective match: first season's episode, else a
    /// movie, else an extra (Dart `showMatch`).
    pub fn show_match<'a>(&'a self, show: &LocalShow) -> Option<MatchRef<'a>> {
        for e in show
            .seasons
            .iter()
            .filter_map(|s| s.episodes.first())
            .chain(show.movies.iter())
            .chain(show.extras.iter())
        {
            if let Some(m) = self.effective_match(e) {
                return Some(m);
            }
        }
        None
    }

    pub fn is_show_busy(&self, show_key: &str) -> bool {
        self.active
            .as_ref()
            .is_some_and(|(t, _)| t.show_key == show_key)
            || self.pending.iter().any(|t| t.show_key == show_key)
    }

    pub fn queue_art(&mut self, key: &str) {
        if let Some(m) = self.matches.get(key).cloned() {
            self.queue_entry_art(&m.entry);
        }
    }

    /// Resolve the exact mapped season, including a traversed sequel.
    pub(crate) fn art_entry(&self, id: u64) -> Option<&Entry> {
        self.episodes.entries.get(&id).into_iter()
            .chain(self.folder_pins.values())
            .chain(self.show_pins.values())
            .chain(self.matches.values().map(|m| &m.entry))
            .find(|e| e.id == id && (e.cover.is_some() || e.banner.is_some()))
    }

    pub fn queue_entry_art(&mut self, entry: &Entry) {
        for url in [&entry.cover, &entry.banner].into_iter().flatten() {
            if self.seen.insert(url.clone()) {
                self.wanted.push_back(url.clone());
            }
        }
    }

    pub fn queue_cover_art(&mut self, entry: &Entry) {
        if let Some(url) = &entry.cover {
            if self.seen.insert(url.clone()) {
                self.wanted.push_back(url.clone());
            }
        }
    }

    pub fn change(&mut self, key: &str, value: Option<Match>) {
        if self.file.is_some() {
            let mut writes = self.pending_save.0.lock().unwrap_or_else(|e| e.into_inner());
            writes.rollback.get_or_insert_with(|| self.matches.clone());
        }
        if let Some(value) = value {
            self.matches.insert(key.into(), value);
        } else {
            self.matches.remove(key);
        }
        self.persist();
        self.editing.clear();
        self.results.clear();
        self.queue_art(key);
    }

    // -- pins (Wrong show?) --------------------------------------------

    /// Pin [show_key] everywhere (Dart `pinShow`).
    pub fn pin_show(&mut self, show_key: &str, entry: Entry) {
        self.queue_entry_art(&entry);
        self.show_pins.insert(show_key.to_owned(), entry);
        self.persist();
    }

    /// Pin every video in [folder] (and below) (Dart `pinFolder`).
    pub fn pin_folder(&mut self, folder: &str, entry: Entry) {
        self.queue_entry_art(&entry);
        self.folder_pins.insert(folder.to_owned(), entry);
        self.persist();
    }

    pub fn unpin_show(&mut self, show_key: &str) {
        self.show_pins.remove(show_key);
        self.persist();
    }

    pub fn unpin_folder(&mut self, folder: &str) {
        self.folder_pins.remove(folder);
        self.persist();
    }

    /// Folder pins covering this show's folders (Dart `folderPins`:
    /// a folder in `show.folders` whose own path carries the pin).
    pub fn show_folder_pins(&self, folders: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for f in folders {
            if let Some((pinned, _)) = self.folder_pin(f) {
                if pinned == f.as_str() && !out.iter().any(|p| p == pinned) {
                    out.push(pinned.to_owned());
                }
            }
        }
        out
    }

    pub fn open_wrong_show(&mut self, show: &LocalShow, wake: Option<rune::Waker>) {
        let query = my_query(&show.title);
        self.wrong_show = Some(WrongShowState {
            show_key: show.key.clone(),
            show_title: show.title.clone(),
            folders: show.folders.clone(),
            query: rune::TextEdit::new(&query),
            folder: None,
            results: Vec::new(),
            searching: false,
            error: None,
        });
        self.start_wrong_show_search(wake);
    }

    pub fn close_wrong_show(&mut self) {
        self.wrong_show = None;
        self.dialog_seq += 1;
        self.dialog_active = None;
    }

    pub fn close_dialogs(&mut self) {
        self.close_wrong_show();
        self.episode_numbers = None;
    }

    pub fn start_wrong_show_search(&mut self, wake: Option<rune::Waker>) {
        let Some(dialog) = &mut self.wrong_show else { return };
        let query = dialog.query.text.trim().to_owned();
        dialog.searching = true;
        dialog.error = None;
        if query.is_empty() {
            dialog.searching = false;
            dialog.results.clear();
            return;
        }
        self.dialog_seq += 1;
        let generation = self.dialog_seq;
        if let Some(entries) = &self.search_override {
            let entries = entries.clone();
            if let Some(d) = &mut self.wrong_show {
                d.results = entries;
                d.searching = false;
                d.error = None;
            }
            self.dialog_active = None;
            let results = self.wrong_show.as_ref().map(|d| d.results.clone()).unwrap_or_default();
            for e in &results {
                self.queue_cover_art(e);
            }
            return;
        }
        let Some(wake) = wake else {
            if let Some(d) = &mut self.wrong_show {
                d.searching = false;
                d.error = Some("AniList unavailable. Try again later.".to_owned());
            }
            return;
        };
        let (send, rx) = mpsc::channel();
        self.dialog_active = Some((generation, rx));
        std::thread::spawn(move || {
            let _ = send.send(anilist::search(anilist::ENDPOINT, &query));
            wake();
        });
    }

    fn poll_dialog_search(&mut self) -> bool {
        let Some((generation, rx)) = &self.dialog_active else { return false };
        let reply = match rx.try_recv() {
            Ok(r) => Some(r),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(Err("Lookup stopped")),
        };
        let Some(reply) = reply else { return false };
        let generation_id = *generation;
        self.dialog_active = None;
        if generation_id != self.dialog_seq {
            return false;
        }
        let mut results = Vec::new();
        match reply {
            Ok(entries) => {
                if let Some(d) = &mut self.wrong_show {
                    d.searching = false;
                    d.results = entries;
                    d.error = None;
                    results = d.results.clone();
                }
            }
            Err(e) => {
                if let Some(d) = &mut self.wrong_show {
                    d.searching = false;
                    d.error = Some(format!("AniList did not answer ({e})"));
                }
            }
        }
        for e in &results {
            self.queue_cover_art(e);
        }
        true
    }

    /// Pick a hit in "Wrong show?": pin the chosen folder when one is
    /// selected, else the whole show (Dart `_pin`), then close.
    pub fn choose_wrong_show_entry(&mut self, entry: Entry) {
        let Some(dialog) = &self.wrong_show else { return };
        let show_key = dialog.show_key.clone();
        let folder = dialog.folder.clone();
        self.wrong_show = None;
        self.dialog_seq += 1;
        self.dialog_active = None;
        match folder {
            Some(folder) => self.pin_folder(&folder, entry),
            None => self.pin_show(&show_key, entry),
        }
    }

    pub fn set_wrong_show_folder(&mut self, folder: Option<String>) {
        if let Some(d) = &mut self.wrong_show {
            d.folder = folder;
        }
    }

    // -- Episode numbers… ----------------------------------------------

    pub fn open_episode_numbers(&mut self, show: &LocalShow) {
        let rows = show
            .seasons
            .iter()
            .filter_map(|season| {
                let first = season.distinct().into_iter().next()?;
                let episode = first.episode?;
                let offset = self
                    .effective_match(first)
                    .map(|m| m.offset)
                    .unwrap_or_else(|| self.season_offset(&show.key, season.number));
                Some(EpisodeNumberRow {
                    season: season.number,
                    title: season.title(),
                    first_file_episode: episode,
                    field: rune::TextEdit::new(&(episode + offset).to_string()),
                })
            })
            .collect();
        self.episode_numbers = Some(EpisodeNumbersState {
            show_key: show.key.clone(),
            show_title: show.title.clone(),
            rows,
        });
    }

    pub fn close_episode_numbers(&mut self) {
        self.episode_numbers = None;
    }

    /// Save "Episode numbers…": each season's wanted first episode
    /// minus the first file's own number becomes that season's offset
    /// (Dart `_save`).
    pub fn save_episode_numbers(&mut self) {
        let Some(dialog) = self.episode_numbers.take() else { return };
        let mut edited = false;
        for row in &dialog.rows {
            let want = row.field.text.trim().parse::<i32>().ok();
            if let Some(want) = want.filter(|n| *n > 0) {
                self.update_season_offset(&dialog.show_key, row.season, want - row.first_file_episode);
                edited = true;
            }
        }
        if edited {
            self.persist();
        }
    }

    // -- auto matching (Dart ShowMatcher.want / wantMovie) --------------

    fn target_wanted(&self, key: &str) -> bool {
        self.active.as_ref().is_some_and(|(t, _)| t.key == key)
            || self.pending.iter().any(|t| t.key == key)
            || self.reviewed.contains(key)
    }

    pub fn want_show(&mut self, show: &LocalShow) {
        let mut seen = HashSet::new();
        let mut entries: Vec<&LocalEpisode> = Vec::new();
        for season in &show.seasons {
            if let Some(e) = season.episodes.first() {
                entries.push(e);
            }
        }
        for m in &show.movies {
            entries.push(m);
        }
        if show.seasons.is_empty() {
            entries.extend(show.extras.iter().take(1));
        }
        for e in entries {
            let Some(mut target) = Target::for_file(e) else { continue };
            if !seen.insert(target.key.clone()) {
                continue;
            }
            if self.effective_match(e).is_some() {
                continue;
            }
            if self.target_wanted(&target.key) {
                continue;
            }
            if e.kind != LocalKind::Movie {
                target.title = show.title.clone();
            }
            self.pending.push_back(target);
        }
    }

    pub fn want_movie(&mut self, movie: &LocalEpisode) {
        if movie.kind != LocalKind::Movie {
            return;
        }
        let Some(target) = Target::for_file(movie) else { return };
        if self.effective_match(movie).is_some() || self.target_wanted(&target.key) {
            return;
        }
        self.pending.push_back(target);
    }

    fn apply(&mut self, target: Target, reply: Reply) {
        let ranked = reply.map(|entries| anilist::rank(&target, entries));
        self.apply_ranked(target, ranked);
    }

    fn apply_ranked(&mut self, target: Target, reply: RankedReply) {
        match reply {
            Ok((entries, best)) => {
                self.reviewed.insert(target.key.clone());
                if let Some(index) = best.filter(|_| !self.matches.contains_key(&target.key)) {
                    self.change(
                        &target.key,
                        Some(Match {
                            entry: entries[index].clone(),
                            offset: 0,
                        }),
                    );
                } else if self.editing == target.key {
                    self.message = if entries.is_empty() {
                        "No matches. Try another title."
                    } else {
                        "Choose a match"
                    }
                    .into();
                    self.results = entries;
                }
            }
            Err(msg) => {
                self.message = msg.into();
                self.pending.clear();
            }
        }
    }
}

fn library_targets(
    lib: &starsync_core::library::LocalLibrary,
) -> impl Iterator<Item = Target> + '_ {
    lib.shows()
        .iter()
        .flat_map(|s| {
            s.seasons
                .iter()
                .filter_map(|season| season.episodes.first())
        })
        .chain(lib.movies().iter())
        .filter_map(Target::for_file)
}


impl State {
    /// Either the saved matches or the first scan can arrive first.
    pub fn queue_library_art(&mut self) {
        if self.identification.matches.is_empty()
            && self.identification.show_pins.is_empty()
            && self.identification.folder_pins.is_empty()
        {
            return;
        }
        if let Some(lib) = self.files_libs.get(&self.files_place.key()) {
            for target in library_targets(lib) {
                self.identification.queue_art(&target.key);
            }
            for show in lib.shows() {
                if let Some(m) = self.identification.show_match(show) {
                    let entry = m.entry.clone();
                    self.identification.queue_entry_art(&entry);
                }
            }
            for movie in lib.movies() {
                if let Some(m) = self.identification.effective_match(movie) {
                    let entry = m.entry.clone();
                    self.identification.queue_entry_art(&entry);
                }
            }
        }
    }

    // The shared decoded-image cache evicts old entries. Revisit the disk
    // cache when opening details, including after a failed first request.
    pub fn refresh_file_art(&mut self, key: &str) {
        let entries: Vec<Entry> = {
            let i = &self.identification;
            let mut out = Vec::new();
            if let Some(m) = i.matches.get(key) {
                out.push(m.entry.clone());
            }
            out
        };
        for entry in entries {
            self.refresh_entry_art(&entry);
        }
        self.identification.queue_art(key);
    }

    pub fn refresh_entry_art(&mut self, entry: &Entry) {
        for url in [&entry.cover, &entry.banner].into_iter().flatten() {
            if !self.images.contains_key(url) && !self.identification.wanted.contains(url) {
                self.identification.seen.remove(url);
            }
        }
        self.identification.queue_entry_art(entry);
    }

    pub fn open_wrong_show_dialog(&mut self, show: &LocalShow) {
        let wake = self.waker.clone();
        self.identification.open_wrong_show(show, wake);
    }

    pub fn search_wrong_show(&mut self) {
        let wake = self.waker.clone();
        self.identification.start_wrong_show_search(wake);
    }

    pub fn open_episode_numbers_dialog(&mut self, show: &LocalShow) {
        self.identification.open_episode_numbers(show);
    }

    pub fn match_library(&mut self) {
        let Some(lib) = self.files_library() else {
            return;
        };
        let mut seen = HashSet::new();
        let targets = library_targets(lib)
            .filter(|t| {
                !self.identification.matches.contains_key(&t.key)
                    && !self.identification.reviewed.contains(&t.key)
                    && seen.insert(t.key.clone())
            })
            .take(25)
            .collect::<VecDeque<_>>();
        let i = &mut self.identification;
        i.editing.clear();
        i.results.clear();
        i.message = if targets.is_empty() {
            "No new titles. Open a show or movie to search again."
        } else {
            "Review uncertain matches on each show or movie"
        }
        .into();
        i.pending = targets;
    }

    /// Lazy auto matching like Dart `ShowMatcher.want`/`wantMovie`:
    /// only cards/shows on screen ask (Files library cards and the
    /// open show page), never every folder up front.
    pub fn want_visible_files_titles(&mut self) {
        if self.tab != crate::state::ShellTab::Library
            || self.library_source != LibrarySource::Files
            || self.player_mode() == crate::state::PlayerMode::Full
        {
            return;
        }
        if self.waker.is_none() && self.identification.search_override.is_none() {
            return;
        }
        if self.files_place == super::FilesPlace::Recent {
            return;
        }
        use super::files::VisibleCard;
        let key = self.files_place.key();
        let Some(lib) = self.files_libs.get(&key) else { return };
        if let Some(show_key) = self.files_open_shows.get(&key) {
            if let Some(show) = lib.show(show_key) {
                self.identification.want_show(show);
            }
            return;
        }
        if self.thumb_observer_seen {
            // Preserve library order without visiting off-screen cards on every poll.
            let mut cards: Vec<_> = self.files_visible_cards.iter()
                .filter_map(|tag| self.files_card_index.get(tag).copied()).collect();
            cards.sort_unstable();
            for card in cards {
                match card {
                    VisibleCard::Show(i) => self.identification.want_show(&lib.shows()[i]),
                    VisibleCard::Movie(i) => self.identification.want_movie(&lib.movies()[i]),
                }
            }
        } else if self.waker.is_none() {
            for show in lib.shows() {
                self.identification.want_show(show);
            }
            for movie in lib.movies() {
                self.identification.want_movie(movie);
            }
        }
    }

    pub fn poll_identification(&mut self, tx: &mut rune::Tx) -> bool {
        let save_failed = self.identification.poll_save();
        if self.identification.save_result.is_some() {
            tx.wake_after(Duration::from_millis(50));
        }
        let Some(wake) = self.waker.clone() else {
            let mut changed = self.identification.poll_dialog_search() | save_failed;
            if self.identification.search_override.is_some()
                && self.identification.active.is_none()
                && !self.identification.pending.is_empty()
            {
                changed |= self.drain_override_lookups();
            }
            return changed;
        };
        let mut changed = self.poll_episodes(tx, wake.clone()) | save_failed;
        let i = &mut self.identification;
        if let Some((_, rx)) = &i.active {
            let reply = match rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(_) => Some(Err("Lookup stopped")),
            };
            if let Some(reply) = reply {
                let (target, _) = i.active.take().unwrap();
                i.apply_ranked(target, reply);
                changed = true;
            }
        }
        if i.search_override.is_some() && i.active.is_none() && !i.pending.is_empty() {
            // Synchronous test seam handled below (needs &mut State).
            let _ = &i;
            changed |= self.drain_override_lookups();
        } else if i.active.is_none() && !i.pending.is_empty() {
            let wait = i
                .next
                .map(|t| t.saturating_duration_since(Instant::now()))
                .unwrap_or_default();
            if wait.is_zero() {
                let target = i.pending.pop_front().unwrap();
                let manual = (i.editing == target.key).then(|| i.query.text.trim().to_owned());
                let (send, rx) = mpsc::channel();
                let w = wake.clone();
                let lookup = target.clone();
                i.lookups.submit(1, move || {
                    let result = if let Some(title) = manual {
                        anilist::search(anilist::ENDPOINT, &title)
                            .map(|entries| anilist::rank(&lookup, entries))
                    } else {
                        anilist::search_season(anilist::ENDPOINT, &lookup, || {
                            std::thread::sleep(Duration::from_millis(2200))
                        })
                    };
                    let _ = send.send(result);
                    w();
                });
                i.active = Some((target, rx));
                i.next = Some(Instant::now() + Duration::from_millis(2200));
            } else {
                tx.wake_after(wait)
            }
        }
        // Dialog search thread (Wrong show?).
        changed |= self.identification.poll_dialog_search();
        let i = &mut self.identification;
        let mut images = vec![];
        i.art.retain(|rx| match rx.try_recv() {
            Ok((url, Some(bytes))) => {
                images.push((url, bytes));
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
            _ => false,
        });
        if self.library_source == LibrarySource::Files {
            while i.art.len() < 2 {
                let Some(url) = i.wanted.pop_front() else {
                    break;
                };
                let w = wake.clone();
                let (send, rx) = mpsc::channel();
                i.art.push(rx);
                let dir = self.anilist_cache.clone();
                i.downloads.submit(2, move || {
                    let bytes = anilist::artwork(&url, &dir);
                    let _ = send.send((url, bytes));
                    w();
                });
            }
        }
        // Release the worker threads between batches and when leaving Files.
        if i.active.is_none() && i.pending.is_empty() {
            i.lookups.0 = None;
        }
        if i.art.is_empty() {
            i.downloads.0 = None;
        }
        for (url, bytes) in images {
            if let Some(cache) = &self.image_cache {
                let width = if url.contains("/banner/") { 960. } else { 320. };
                let image = cache.load_scaled(bytes, width, tx.scale());
                self.insert_image(url, image);
                changed = true;
            }
        }
        changed
    }

    fn drain_override_lookups(&mut self) -> bool {
        let mut changed = false;
        let Some(entries) = self.identification.search_override.clone() else {
            return false;
        };
        while self.identification.active.is_none() {
            let Some(target) = self.identification.pending.pop_front() else { break };
            self.identification.apply(target, Ok(entries.clone()));
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::library::{LocalFile, read_local_file};
    #[test]
    fn anilist_persistence_keeps_latest_offsets_and_rolls_back_failed_edits() {
        let dir = tempfile::tempdir().unwrap();
        let mut i = Identification::default();
        i.load(Some(dir.path()));
        let entry = Entry::parse(&serde_json::json!({
            "title": {"english": "Blue"}, "id": 7, "format": "TV"
        })).unwrap();
        i.change("blue|1|1", Some(Match { entry, offset: 0 }));
        for offset in 1..=40 {
            i.set_season_offset("blue", Some(1), offset);
        }
        crate::state::settings::flush_persist_worker();
        assert!(!i.poll_save());
        let saved = anilist::load_corrections(i.file.as_ref().unwrap());
        assert_eq!(saved.matches["blue|1|1"].offset, 40);
        assert_eq!(saved.offsets["offset:blue|1"], 40);

        // The current file cannot also be a directory.
        i.file = Some(i.file.as_ref().unwrap().join("unwritable"));
        i.change("blue|1|1", None);
        crate::state::settings::flush_persist_worker();
        assert!(i.poll_save());
        assert!(i.message.contains("Could not save"));
        assert_eq!(i.matches["blue|1|1"].offset, 40);
    }

    #[test]
    fn anilist_matches_loaded_after_scan_queue_both_images_once() {
        let mut s = State::default();
        crate::scene_files_demo(&mut s);
        let target = library_targets(s.files_library().unwrap()).next().unwrap();
        let entry = Entry::parse(&serde_json::json!({
            "title":{"english":"Demo"},"id":7,"format":"TV",
            "coverImage":{"large":"https://s4.anilist.co/file/cover.png"},
            "bannerImage":"https://s4.anilist.co/file/banner.png"
        }))
        .unwrap();
        s.identification
            .matches
            .insert(target.key, Match { entry, offset: 0 });
        s.queue_library_art();
        s.queue_library_art();
        assert_eq!(s.identification.wanted.len(), 2);
    }

    #[test]
    fn successive_lookups_reuse_a_worker() {
        let mut jobs = LookupWorkers::default();
        let (tx, rx) = mpsc::channel();
        for _ in 0..3 {
            let tx = tx.clone();
            jobs.submit(1, move || tx.send(std::thread::current().id()).unwrap());
        }
        let first = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        for _ in 0..2 {
            assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), first);
        }
    }

    #[test]
    fn anilist_never_replaces_a_pin_or_guesses_between_remakes() {
        let file = read_local_file(&LocalFile::new("/demo/Blue - 01.mkv", 1, 0), &[]);
        let target = Target::for_file(&file).unwrap();
        let mut i = Identification::default();
        let entry = |id| {
            Entry::parse(&serde_json::json!({"title":{"english":"Blue"},"id":id,"format":"TV"}))
                .unwrap()
        };
        i.edit(&target);
        i.apply(target.clone(), Ok(vec![entry(2), entry(3)]));
        assert!(i.matches.is_empty());
        assert_eq!(i.results.len(), 2);
        i.change(
            &target.key,
            Some(Match {
                entry: entry(3),
                offset: 2,
            }),
        );
        i.apply(target.clone(), Ok(vec![entry(2)]));
        i.apply(target.clone(), Err("offline"));
        assert_eq!(i.matches[&target.key].entry.id, 3);
        assert_eq!(i.matches[&target.key].offset, 2);
    }
}
