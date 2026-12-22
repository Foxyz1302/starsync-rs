//! Resolve an episode without changing its pinned show or TVDB numbering.
use super::*;
use crate::schedule::animeflow::{AniListRun, FlowClient};

#[derive(Default)]
pub(super) struct Episodes {
    pub(super) entries: BTreeMap<u64, Entry>,
    lookup: Option<(u64, Receiver<Option<Entry>>)>,
    attempted: BTreeMap<u64, Instant>,
    scan_after: Option<Instant>,
    flow_key: Option<u64>,
    flow: Index,
    loading: Option<Receiver<Option<Index>>>,
    retry: Option<Instant>,
}

type Index = BTreeMap<u64, std::sync::Arc<Mapping>>;
struct Mapping {
    runs: Vec<AniListRun>,
    tvdb: Option<i64>,
}

fn load_flow(client: FlowClient) -> Option<Index> {
    let library = client.library().ok()?;
    let series = client.series().unwrap_or_default();
    let mut index = Index::new();
    for item in library {
        let matched = series
            .iter()
            .find(|s| Some(s.series_id) == item.series_id)
            .or_else(|| {
                series.iter().find(|s| {
                    !item.jellyfin_series_id.is_empty()
                        && s.jellyfin_series_id.as_deref() == Some(item.jellyfin_series_id.as_str())
                })
            });
        let mut runs = item.anilist_map;
        runs.retain(|r| r.anilist_id > 0 && r.first_episode > 0);
        for (&season, &id) in &item.anilist_ids {
            if id > 0
                && !runs
                    .iter()
                    .any(|r| r.season == season && r.first_episode == 1)
            {
                runs.push(AniListRun {
                    season,
                    anilist_id: id,
                    first_episode: 1,
                    offset: 0,
                });
            }
        }
        let map = std::sync::Arc::new(Mapping {
            runs,
            tvdb: matched.and_then(|s| s.tvdb_id).filter(|n| *n > 0),
        });
        for id in map
            .runs
            .iter()
            .map(|r| r.anilist_id)
            .chain(item.anilist_ids.values().copied())
            .filter(|id| *id > 0)
        {
            index.entry(id as u64).or_insert_with(|| map.clone());
        }
    }
    Some(index)
}

pub(crate) struct EpisodeTarget {
    pub id: u64,
    pub number: Option<i32>,
    pub tvdb: Option<i64>,
    missing: Option<u64>,
}

impl Identification {
    pub(crate) fn episode_target(&self, e: &LocalEpisode) -> Option<EpisodeTarget> {
        let m = self.effective_match(e)?;
        let map = self.episodes.flow.get(&m.entry.id);
        let mut t = EpisodeTarget {
            id: m.entry.id,
            number: None,
            tvdb: map.and_then(|m| m.tvdb),
            missing: None,
        };
        if e.kind != LocalKind::Episode {
            return Some(t);
        }
        let Some(mut n) = e
            .episode
            .and_then(|n| n.checked_add(m.offset))
            .filter(|n| *n > 0)
        else {
            return Some(t);
        };
        if let (Some(season), Some(map)) = (e.season, map)
            && let Some(run) = map
                .runs
                .iter()
                .filter(|r| r.season == i64::from(season) && r.first_episode <= i64::from(n))
                .max_by_key(|r| r.first_episode)
            && let Some(ep) = i64::from(n)
                .checked_sub(run.offset)
                .and_then(|ep| i32::try_from(ep).ok())
                .filter(|ep| *ep > 0)
        {
            t.id = run.anilist_id as u64;
            t.number = Some(ep);
            if t.id != m.entry.id && !self.episodes.entries.contains_key(&t.id) {
                t.missing = Some(t.id);
            }
            return Some(t);
        }
        let mut visited = [0; 30];
        for hop in 0..30 {
            visited[hop] = t.id;
            let entry = self.episodes.entries.get(&t.id).unwrap_or(m.entry);
            let Some(count) = entry
                .episodes
                .and_then(|n| i32::try_from(n).ok())
                .filter(|c| *c > 0 && n > *c)
            else {
                break;
            };
            let Some(next) = entry.sequel else {
                if !entry.relations_loaded {
                    t.missing = Some(t.id);
                }
                break;
            };
            if visited[..=hop].contains(&next) {
                break;
            }
            n -= count;
            t.id = next;
            if !self.episodes.entries.contains_key(&next) {
                t.missing = Some(next);
                break;
            }
        }
        t.number = Some(n);
        Some(t)
    }

    pub(crate) fn episode_title(&self, e: &LocalEpisode) -> Option<&str> {
        let target = self.episode_target(e)?;
        let entry = self.episodes.entries.get(&target.id).or_else(|| {
            self.effective_match(e)
                .map(|m| m.entry)
                .filter(|entry| entry.id == target.id)
        })?;
        entry.titles.get(&target.number?).map(String::as_str)
    }
}

fn worker<T: Send + 'static>(
    wake: rune::Waker,
    f: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (send, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(f());
        wake();
    });
    rx
}

impl Identification {
    fn receive_episodes(&mut self) -> bool {
        let mut changed = false;
        let data = &mut self.episodes;
        if let Some(rx) = &data.loading
            && let Ok(result) = rx.try_recv()
        {
            data.loading = None;
            data.retry =
                Some(Instant::now() + Duration::from_secs(if result.is_some() { 600 } else { 60 }));
            if let Some(index) = result {
                data.flow = index;
                changed = true;
            }
        }
        if let Some((id, rx)) = &data.lookup
            && let Ok(result) = rx.try_recv()
        {
            let id = *id;
            data.lookup = None;
            if let Some(entry) = result {
                data.entries.insert(id, entry);
                data.attempted.remove(&id);
                self.persist();
                changed = true;
            }
        }
        changed
    }

    fn refresh_flow(&mut self, flow: Option<(u64, FlowClient)>, wake: rune::Waker) -> bool {
        let data = &mut self.episodes;
        let key = flow.as_ref().map(|(k, _)| *k);
        let changed = key != data.flow_key;
        if changed {
            data.flow_key = key;
            data.loading = None;
            data.retry = None;
            data.flow.clear();
        }
        if let Some((_, client)) = flow
            && data.loading.is_none()
            && data.retry.is_none_or(|t| Instant::now() >= t)
        {
            data.loading = Some(worker(wake, move || load_flow(client)));
        }
        changed
    }

    fn lookup_episode(&mut self, id: u64, endpoint: String, wake: rune::Waker) {
        self.episodes
            .attempted
            .insert(id, Instant::now() + Duration::from_secs(120));
        self.episodes.lookup = Some((id, worker(wake, move || anilist::by_id(&endpoint, id).ok())));
        self.next = Some(Instant::now() + Duration::from_millis(2200));
    }
}

impl State {
    pub(super) fn poll_episodes(&mut self, tx: &mut rune::Tx, wake: rune::Waker) -> bool {
        // Idle views can poll every frame. Only rescan the visible season
        // periodically, but always process worker completions immediately.
        let data = &mut self.identification.episodes;
        if data.loading.is_none() && data.lookup.is_none() {
            if self.library_source != LibrarySource::Files
                || (self.file_details_path.is_none() && self.files_open_shows.is_empty())
            {
                data.scan_after = None;
                return false;
            }
            if let Some(wait) = data
                .scan_after
                .and_then(|at| at.checked_duration_since(Instant::now()))
            {
                tx.wake_after(wait);
                return false;
            }
            data.scan_after = Some(Instant::now() + Duration::from_secs(2));
        }
        let flow = self.file_flow();
        self.drive_episodes(flow, anilist::ENDPOINT, wake, |wait| tx.wake_after(wait))
    }

    fn drive_episodes(
        &mut self,
        flow: Option<(u64, FlowClient)>,
        endpoint: &str,
        wake: rune::Waker,
        wait_for: impl FnOnce(Duration),
    ) -> bool {
        let mut changed = self.identification.receive_episodes();
        if self.tab != crate::state::ShellTab::Library
            || self.library_source != LibrarySource::Files
            || self.player_mode() == crate::state::PlayerMode::Full
        {
            return changed;
        }
        let key = self.files_place.key();
        let Some(lib) = self.files_libs.get(&key) else {
            return changed;
        };
        let show = self
            .files_open_shows
            .get(&key)
            .and_then(|key| lib.show(key));
        let detail = self
            .file_details_path
            .as_deref()
            .and_then(|path| lib.by_path(path));
        if show.is_none() && detail.is_none() {
            return changed;
        }

        let i = &mut self.identification;
        changed |= i.refresh_flow(flow, wake.clone());
        if i.busy() || i.episodes.loading.is_some() || i.episodes.lookup.is_some() {
            return changed;
        }
        if let Some(wait) = i
            .next
            .and_then(|t| t.checked_duration_since(Instant::now()))
        {
            wait_for(wait);
            return changed;
        }
        let episodes = detail.into_iter().chain(
            show.into_iter()
                .flat_map(|s| &s.seasons)
                .flat_map(|s| &s.episodes),
        );
        if let Some(id) = episodes
            .filter_map(|e| i.episode_target(e)?.missing)
            .find(|id| {
                i.episodes
                    .attempted
                    .get(id)
                    .is_none_or(|t| Instant::now() >= *t)
            })
        {
            i.lookup_episode(id, endpoint.to_owned(), wake);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::Arc;

    #[test]
    fn scanned_file_to_queue_via_sequels_and_flow() {
        run_library(false);
    }

    #[test]
    #[ignore = "contacts AniList for Sword Art Online Alicization and its sequels"]
    fn live_anilist_sequels_to_queue() {
        run_library(true);
    }

    fn run_library(live: bool) {
        let (url, _server) = crate::schedule::tests::fixture(|path, body| match path {
            "/api/app/v1/library" => json!({"items":[{"series_id":7,"anilist_ids":{"3":100182},
                "anilist_map":[{"season":3,"first_episode":25,"offset":24,"anilist_id":108759},
                {"season":3,"first_episode":38,"offset":37,"anilist_id":500}]}]}),
            "/api/app/v1/series" => json!({"items":[{"series_id":7,"tvdb_id":259640}]}),
            "/" => {
                let query: Value = serde_json::from_str(body).unwrap();
                assert!(!body.contains(".mkv"));
                let id = query["variables"]["id"].as_u64().unwrap_or(100182);
                let (count, next) = match id {
                    100182 => (24, 108759),
                    108759 => (12, 114308),
                    114308 => (11, 100182),
                    500 => (6, 0),
                    _ => panic!("unexpected {id}"),
                };
                json!({"data":{"Page":{"media":[{"id":id,"format":"TV","episodes":count,"title":{"english":"Blue"},
                    "relations":{"edges":[{"relationType":"SEQUEL","node":{"id":next,"format":"TV","type":"ANIME","isAdult":false}}]},
                    "streamingEpisodes":[{"title":format!("Episode 2 - Part {id}")}]}]}}})
            }
            _ => panic!("unexpected {path}"),
        });
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let path = format!("{root}/Blue S03E38.mkv");
        std::fs::write(&path, b"clip").unwrap();
        let scan = crate::files::scanner::scan_folder_sync(root);
        let lib = starsync_core::library::group_local(&scan.videos, &[root.into()]);
        let e = lib.by_path(&path).unwrap().clone();
        assert_eq!((e.season, e.episode), (Some(3), Some(38)));
        let mut s = State::default();
        s.tab = crate::state::ShellTab::Library;
        s.library_source = LibrarySource::Files;
        s.files_libs.insert(s.files_place.key(), lib);
        s.file_details_path = Some(path.clone());
        s.identification.load(Some(dir.path()));
        if !live {
            let target = Target::for_file(&e).unwrap();
            let (hits, best) = anilist::search_season(&url, &target, || {}).unwrap();
            assert_eq!(hits[best.unwrap()].id, 114308);
        }
        s.identification.pin_show(
            &e.show_key,
            if live {
                anilist::by_id(anilist::ENDPOINT, 100182).unwrap()
            } else {
                anilist::search(&url, "Blue").unwrap().remove(0)
            },
        );
        let drive = |s: &mut State, use_flow: bool, endpoint: &str| {
            for _ in 0..500 {
                s.identification.next = None;
                let flow = use_flow.then(|| {
                    (
                        1,
                        FlowClient::with_token(
                            format!("{url}/api/app/v1"),
                            "fixture",
                            Default::default(),
                        ),
                    )
                });
                s.drive_episodes(flow, endpoint, Arc::new(|| {}), |_| {});
                let data = &s.identification.episodes;
                if data.lookup.is_none() && data.loading.is_none() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("episode lookup timed out");
        };
        let wire = |s: &State| s.build_file_item(&path).unwrap().0.media.ref_.unwrap();
        drive(&mut s, false, if live { anilist::ENDPOINT } else { &url });
        assert!(s.identification.episodes.entries.contains_key(&114308));
        assert_eq!(wire(&s)["anilistEp"], 2);
        assert_eq!(wire(&s)["anilistId"], 114308);
        crate::state::settings::flush_persist_worker();
        s.identification = Identification::default();
        s.identification.load(Some(dir.path()));
        if !live {
            assert_eq!(s.identification.episode_title(&e), Some("Part 114308"));
        }
        assert_eq!(wire(&s)["anilistEp"], 2);
        if !live {
            // The last fixture entry points back to the first.
            let mut beyond = e.clone();
            beyond.episode = Some(60);
            assert_eq!(s.identification.episode_target(&beyond).unwrap().id, 114308);
        }
        s.identification.set_season_offset(&e.show_key, e.season, 1);
        drive(&mut s, true, &url);
        assert_eq!(s.identification.episode_title(&e), Some("Part 500"));
        let r = wire(&s);
        assert_eq!(r["anilistId"], 500);
        assert_eq!(r["anilistEp"], 2);
        assert_eq!(r["tvdbId"], 259640);
        assert_eq!(r["ep"], 39);
        let immediate = s.matched_file_ref(&path).unwrap();
        assert_eq!(immediate["anilistEp"], 2);
        assert_eq!(immediate["anilistId"], 500);
        assert!(!immediate.to_string().contains(root));
        drive(&mut s, false, &url);
        assert!(wire(&s).get("tvdbId").is_none());
        assert_eq!(wire(&s)["anilistId"], 114308);
    }
}
