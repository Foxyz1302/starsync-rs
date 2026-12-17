use super::{LibrarySource, State};
use crate::files::anilist::{self, Entry, Match, Matches, Target};
use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

type Reply = Result<Vec<Entry>, &'static str>;
#[derive(Default)]
pub(crate) struct Identification {
    file: Option<PathBuf>,
    pub matches: Matches,
    pub editing: String,
    pub query: rune::TextEdit,
    pub results: Vec<Entry>,
    pub message: String,
    pub pending: VecDeque<Target>,
    active: Option<(Target, Receiver<Reply>)>,
    next: Option<Instant>,
    art: Vec<Receiver<(String, Option<Vec<u8>>)>>,
    wanted: VecDeque<String>,
    seen: HashSet<String>,
    reviewed: HashSet<String>,
}
impl Identification {
    pub fn load(&mut self, dir: Option<&Path>) {
        if let Some(dir) = dir {
            let file = dir.join("file-anilist.json");
            self.matches = anilist::load(&file);
            self.file = Some(file);
        }
    }
    pub fn busy(&self) -> bool {
        self.active.is_some() || !self.pending.is_empty()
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
    pub fn change(&mut self, key: &str, value: Option<Match>) {
        let mut updated = self.matches.clone();
        if let Some(value) = value {
            updated.insert(key.into(), value);
        } else {
            updated.remove(key);
        }
        if let Some(file) = &self.file {
            if anilist::save(file, &updated).is_err() {
                self.message = "Could not save AniList matches".into();
                return;
            }
        }
        self.matches = updated;
        self.editing.clear();
        self.results.clear();
        self.queue_art(key);
    }
    pub fn queue_art(&mut self, key: &str) {
        if let Some(m) = self.matches.get(key) {
            for url in [&m.entry.cover, &m.entry.banner].into_iter().flatten() {
                if self.seen.insert(url.clone()) {
                    self.wanted.push_back(url.clone())
                }
            }
        }
    }
    fn apply(&mut self, target: Target, reply: Reply) {
        match reply {
            Ok(entries) => {
                self.reviewed.insert(target.key.clone());
                let (entries, best) = anilist::rank(&target, entries);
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
    lib.shows
        .iter()
        .flat_map(|s| {
            s.seasons
                .iter()
                .filter_map(|season| season.episodes.first())
        })
        .chain(lib.movies.iter())
        .filter_map(Target::for_file)
}
impl State {
    /// Either the saved matches or the first scan can arrive first.
    pub fn queue_library_art(&mut self) {
        if self.identification.matches.is_empty() {
            return;
        }
        if let Some(lib) = self.files_libs.get(&self.files_place.key()) {
            for target in library_targets(lib) {
                self.identification.queue_art(&target.key);
            }
        }
    }

    // The shared decoded-image cache evicts old entries. Revisit the disk
    // cache when opening details, including after a failed first request.
    pub fn refresh_file_art(&mut self, key: &str) {
        let i = &mut self.identification;
        if let Some(m) = i.matches.get(key) {
            for url in [&m.entry.cover, &m.entry.banner].into_iter().flatten() {
                if !self.images.contains_key(url) && !i.wanted.contains(url) {
                    i.seen.remove(url);
                }
            }
        }
        i.queue_art(key);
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
    pub fn poll_identification(&mut self, tx: &mut rune::Tx) -> bool {
        let Some(wake) = self.waker.clone() else {
            return false;
        };
        let mut changed = false;
        let i = &mut self.identification;
        if let Some((_, rx)) = &i.active {
            let reply = match rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(_) => Some(Err("Lookup stopped")),
            };
            if let Some(reply) = reply {
                let (target, _) = i.active.take().unwrap();
                i.apply(target, reply);
                changed = true;
            }
        }
        if i.active.is_none() && !i.pending.is_empty() {
            let wait = i
                .next
                .map(|t| t.saturating_duration_since(Instant::now()))
                .unwrap_or_default();
            if wait.is_zero() {
                let target = i.pending.pop_front().unwrap();
                let title = if i.editing == target.key {
                    i.query.text.trim().to_owned()
                } else {
                    target.query()
                };
                let (send, rx) = mpsc::channel();
                let w = wake.clone();
                std::thread::spawn(move || {
                    let _ = send.send(anilist::search(anilist::ENDPOINT, &title));
                    w();
                });
                i.active = Some((target, rx));
                i.next = Some(Instant::now() + Duration::from_millis(2200));
            } else {
                tx.wake_after(wait)
            }
        }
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
                std::thread::spawn(move || {
                    use crate::platform::paths;
                    let dir = paths::cache_dir(paths::current(), paths::env()).join("anilist");
                    let bytes = anilist::artwork(&url, &dir);
                    let _ = send.send((url, bytes));
                    w();
                });
            }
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::library::{LocalFile, read_local_file};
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
