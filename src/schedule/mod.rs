//! Schedule tab. Fetches run off the UI thread. Replacing the board
//! drops its receivers, so an old account's late reply cannot land.
mod data;
#[cfg(test)]
mod tests;
pub mod view;
use crate::state::{PlayerMode, ShellTab, State};
use chrono::{Days, Local, NaiveDate};
use data::{Entry, Flow, Result, Snapshot};
use std::{
    collections::HashSet,
    sync::mpsc::{self, Receiver},
    time::Duration,
};

pub struct Board {
    start: NaiveDate,
    day: NaiveDate,
    flow: Option<Flow>,
    snapshot: Option<Snapshot>,
    load: Option<Receiver<Result<Snapshot>>>,
    next: f64,
    force: bool,
    error: Option<&'static str>,
    compact: bool,
    niche: bool,
    tracked: bool,
    requested: HashSet<[i64; 3]>,
    request: Option<([i64; 3], Receiver<Result<()>>)>,
    posters: HashSet<String>,
    demo: bool,
}

impl Default for Board {
    fn default() -> Self {
        let day = Local::now().date_naive();
        Self {
            start: data::window(day),
            day,
            flow: None,
            snapshot: None,
            load: None,
            next: 0.,
            force: false,
            error: None,
            compact: false,
            niche: false,
            tracked: false,
            requested: HashSet::new(),
            request: None,
            posters: HashSet::new(),
            demo: false,
        }
    }
}

impl Board {
    fn visible(&self, e: &Entry) -> bool {
        if self.tracked {
            e.tracked
        } else {
            self.niche || e.tracked || e.popularity >= 5000
        }
    }
    fn shift(&mut self, delta: i64) {
        self.day = (self.day + chrono::Duration::days(delta))
            .clamp(self.start, self.start + Days::new(27));
        self.posters.clear();
    }
    fn refresh(&mut self) {
        if self.load.is_none() {
            self.next = 0.;
            self.force = true;
        }
    }
    fn apply(&mut self, result: Result<Snapshot>) {
        match result {
            Ok(snapshot) => {
                if self.snapshot.is_none() {
                    self.tracked = snapshot.flow;
                }
                if !snapshot.flow {
                    self.tracked = false;
                }
                self.error = snapshot.notice;
                self.snapshot = Some(snapshot);
                self.posters.clear();
            }
            Err(err) => self.error = Some(err),
        }
    }
}

fn worker<T: Send + 'static>(
    wake: rune::Waker,
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Receiver<Result<T>> {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("starsync-schedule".into())
        .spawn(move || {
            if tx.send(job()).is_ok() {
                wake();
            }
        });
    rx
}

fn ready<T>(rx: &Receiver<Result<T>>) -> Option<Result<T>> {
    match rx.try_recv() {
        Ok(v) => Some(v),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(_) => Some(Err("Schedule worker stopped. Try again.")),
    }
}

impl State {
    fn schedule_flow(&self) -> Option<Flow> {
        let id = self.library_account_id()?;
        let account = self.account_snap(&id)?;
        if self
            .jellyfin_accounts
            .as_ref()?
            .lock()
            .ok()?
            .account(&id)?
            .expired
        {
            return None;
        }
        if let Ok(address) = std::env::var("STARSYNC_ANIMEFLOW_URL") {
            let explicit = std::env::var("STARSYNC_ANIMEFLOW_SERVER_ID").ok().as_ref() == Some(&id);
            Flow::paired(&address, account, explicit)
        } else {
            Flow::paired(&self.settings.anime_flow_address, account, false)
        }
    }

    pub(crate) fn poll_schedule(&mut self, now: f64, tx: &mut rune::Tx) -> bool {
        if self.tab != ShellTab::Schedule
            || self.player_mode() == PlayerMode::Full
            || self.schedule.demo
        {
            return false;
        }
        let Some(wake) = self.waker.clone() else {
            return false;
        };
        let flow = self.schedule_flow();
        let today = Local::now().date_naive();
        let b = &mut self.schedule;
        let mut changed = false;
        if b.start != data::window(today) || b.flow != flow {
            *b = Board {
                flow,
                ..Board::default()
            };
            changed = true;
        }
        if let Some(result) = b.load.as_ref().and_then(ready) {
            b.load = None;
            b.next = now + 60.;
            b.apply(result);
            changed = true;
        }
        if let Some((key, result)) = b
            .request
            .as_ref()
            .and_then(|(k, rx)| Some((*k, ready(rx)?)))
        {
            b.request = None;
            let message = match result {
                Ok(()) => {
                    b.requested.insert(key);
                    "Episode requested"
                }
                Err(e) => e,
            };
            self.show_toast_at(now, message);
            return true;
        }
        if b.load.is_none() && now >= b.next {
            let start = b.start;
            let flow = b.flow.clone();
            let force = std::mem::take(&mut b.force);
            b.load = Some(worker(wake, move || {
                use crate::platform::paths;
                let cache = paths::cache_dir(paths::current(), paths::env()).join("schedule");
                data::load(start, &cache, data::ANILIST, flow.as_ref(), force)
            }));
            changed = true;
        }
        if b.load.is_none() {
            tx.wake_after(Duration::from_secs_f64((b.next - now).clamp(0.1, 60.)));
        }
        if !b.compact {
            if let (Some(snapshot), Some(service)) = (&b.snapshot, &self.jellyfin_service) {
                for e in &snapshot.entries {
                    if self.image_inflight.len() >= 6 {
                        break;
                    }
                    let day = e.time.date_naive();
                    if day < b.day || day >= b.day + Days::new(7) || !b.visible(e) {
                        continue;
                    }
                    let Some(url) = &e.cover else {
                        continue;
                    };
                    if self.images.contains_key(url)
                        || self.image_inflight.values().any(|(u, _)| u == url)
                        || !b.posters.insert(url.clone())
                    {
                        continue;
                    }
                    self.jf_image_gen += 1;
                    // Poster box is 62pt (schedule/view.rs card).
                    self.image_inflight
                        .insert(self.jf_image_gen, (url.clone(), 62.0));
                    service.start_image(self.jf_image_gen, url);
                }
            }
        }
        changed
    }

    fn schedule_action(&mut self, index: usize, queue: bool, now: f64) {
        if !self.schedule.demo && self.schedule_flow() != self.schedule.flow {
            return;
        }
        let Some(entry) = self
            .schedule
            .snapshot
            .as_ref()
            .and_then(|s| s.entries.get(index))
        else {
            return;
        };
        if let Some(item) = entry.play.clone() {
            if queue {
                if let Err(e) = self.add_jellyfin_to_queue(&item, now) {
                    self.show_toast_at(now, e);
                }
            } else if let Some(sync) = self.sync.as_mut().filter(|s| s.conn.state().online()) {
                let frames = sync.coord.swap_jellyfin(&item, None);
                self.send_msgs(frames);
                self.media_opened = true;
                self.expand_player();
            } else {
                self.open_join_popover();
            }
        } else if let (Some(key), Some(flow), Some(wake)) = (
            entry.request,
            self.schedule.flow.clone(),
            self.waker.clone(),
        ) {
            if self.schedule.request.is_none() && !self.schedule.requested.contains(&key) {
                self.schedule.request = Some((key, worker(wake, move || flow.request(key))));
            }
        }
    }
}

pub fn demo(s: &mut State) {
    s.tab = ShellTab::Schedule;
    let mut b = Board::default();
    b.demo = true;
    let mut entries = vec![];
    for (i, title) in [
        "The Midnight Observatory",
        "Letters from the Sea",
        "Salt and Stardust",
        "Blue Harbour",
        "The Last Violin",
        "Moonlit Station",
        "City of Clouds",
        "Paper Wings",
        "October Train",
        "Summer Garden",
        "The Lighthouse",
        "Silver Rain",
    ]
    .iter()
    .enumerate()
    {
        let time = (b.day + Days::new((i / 3) as u64))
            .and_hms_opt(12 + (i % 3) as u32 * 4, 30, 0)
            .unwrap()
            .and_local_timezone(Local)
            .earliest()
            .unwrap();
        entries.push(Entry {
            id: i as i64,
            episode: 2 + i as i64,
            title: title.to_string(),
            time,
            cover: None,
            popularity: 10000,
            tracked: true,
            status: Some(["On Jellyfin", "Downloading 65%", "Not monitored"][i % 3].into()),
            play: (i % 3 == 0).then(Default::default),
            watched: false,
            request: (i % 3 == 2).then_some([1, 1, i as i64]),
        });
    }
    b.apply(Ok(Snapshot {
        entries,
        notice: None,
        flow: true,
    }));
    s.schedule = b;
}
