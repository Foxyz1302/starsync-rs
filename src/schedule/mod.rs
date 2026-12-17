//! Schedule tab. Fetches run off the UI thread. Replacing the board
//! drops its receivers, so an old account's late reply cannot land.
mod data;
#[cfg(test)]
mod tests;
pub mod view;
use crate::state::{PlayerMode, ShellTab, State};
use chrono::{Days, Local, NaiveDate, TimeZone};
use data::{Entry, Flow, Me, Request, Result, SearchHit, Snapshot, StatusKind};
use std::{
    collections::HashSet,
    ops::Range,
    sync::mpsc::{self, Receiver},
    time::Duration,
};

pub const COLUMN_WIDTH: f32 = 252.0;
pub const COLUMN_GAP: f32 = 12.0;
pub const COLUMN_PITCH: f32 = COLUMN_WIDTH + COLUMN_GAP;
pub const BOARD_PAD_LEFT: f32 = 20.0;
pub const REFRESH_SECS: f64 = 60.0;
pub const NICHE_BELOW: u64 = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    Jellyfin,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardAction {
    None,
    PutUp,
    Play,
    Request,
    RequestSeries,
    Requested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionMode {
    PlayOrPutUp,
    Queue,
    PlayNext,
    Request,
}

pub struct Chooser {
    pub index: usize,
    pub title: String,
    pub hits: Vec<SearchHit>,
}

pub struct Menu {
    pub index: usize,
    pub x: f32,
    pub y: f32,
}

pub struct Board {
    pub(super) start: NaiveDate,
    flow: Option<Flow>,
    pub(super) snapshot: Option<Snapshot>,
    load: Option<Receiver<Result<Snapshot>>>,
    next: f64,
    force: bool,
    pub(super) error: Option<String>,
    pub compact: bool,
    pub niche: bool,
    pub filter: Filter,
    filter_picked: bool,
    requested: HashSet<String>,
    request: Option<(String, String, Receiver<Result<()>>)>,
    series_search:
        Option<(usize, String, Receiver<Result<(Option<SearchHit>, Vec<SearchHit>)>>)>,
    series_request: Option<(String, String, Receiver<Result<()>>)>,
    requests_load: Option<Receiver<Result<Vec<Request>>>>,
    requests_dirty: bool,
    pub(super) requests: Option<Vec<Request>>,
    pub(super) requests_error: Option<String>,
    pub(super) req_busy: HashSet<i64>,
    decide: Option<(i64, bool, String, Receiver<Result<()>>)>,
    busy: HashSet<String>,
    pub sheet: bool,
    sheet_built: bool,
    pub(super) configured: bool,
    was_visible: bool,
    pub chooser: Option<Chooser>,
    pub menu: Option<Menu>,
    jumped: bool,
    pending_jump: bool,
    posters: HashSet<String>,
    pub demo: bool,
}

impl Default for Board {
    fn default() -> Self {
        let day = Local::now().date_naive();
        Self {
            start: data::window(day),
            flow: None,
            snapshot: None,
            load: None,
            next: 0.,
            force: false,
            error: None,
            compact: false,
            niche: false,
            filter: Filter::All,
            filter_picked: false,
            requested: HashSet::new(),
            request: None,
            series_search: None,
            series_request: None,
            requests_load: None,
            requests_dirty: false,
            requests: None,
            requests_error: None,
            req_busy: HashSet::new(),
            decide: None,
            busy: HashSet::new(),
            sheet: false,
            sheet_built: false,
            configured: false,
            was_visible: false,
            chooser: None,
            menu: None,
            jumped: false,
            pending_jump: false,
            posters: HashSet::new(),
            demo: false,
        }
    }
}

impl Board {
    pub fn visible(&self, e: &Entry) -> bool {
        match self.filter {
            Filter::Jellyfin => e.tracked || e.on_jellyfin(),
            Filter::All => {
                self.niche || e.tracked || e.on_jellyfin() || e.popularity >= NICHE_BELOW
            }
        }
    }

    pub fn is_requested(&self, e: &Entry) -> bool {
        if self.requested.contains(&e.request_key()) {
            return true;
        }
        for r in self.requests.iter().flatten() {
            if !r.active() {
                continue;
            }
            if e.tracked {
                if r.kind == "episode" && r.series_id == e.series_id && r.episode == Some(e.episode)
                {
                    return true;
                }
                if r.kind == "season" && r.series_id == e.series_id && r.season == e.season {
                    return true;
                }
            } else if r.kind == "series" && (r.title == e.title || r.title == e.romaji) {
                return true;
            }
        }
        false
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
                if !self.filter_picked {
                    self.filter = if snapshot.me.is_some()
                        || snapshot.entries.iter().any(Entry::on_jellyfin)
                    {
                        Filter::Jellyfin
                    } else {
                        Filter::All
                    };
                }
                self.error = snapshot.notice.clone();
                let keep: HashSet<String> = snapshot
                    .entries
                    .iter()
                    .filter_map(|e| e.cover.clone())
                    .collect();
                self.posters.retain(|u| keep.contains(u));
                self.requests_dirty = snapshot.me.is_some();
                if !self.jumped && !snapshot.entries.is_empty() {
                    self.jumped = true;
                    self.pending_jump = true;
                }
                self.snapshot = Some(snapshot);
            }
            Err(err) => self.error = Some(err.to_owned()),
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

/// Horizontal day-columns intersecting the tracked board viewport, plus
/// one column of overscan on either side.
pub(super) fn visible_columns(cell: [f32; 4], count: usize) -> Range<usize> {
    if count == 0 || cell[2] <= 0.0 {
        return 0..0;
    }
    let x0 = cell[0];
    let x1 = cell[0] + cell[2];
    let start = ((x0 - BOARD_PAD_LEFT - COLUMN_WIDTH) / COLUMN_PITCH)
        .floor()
        .max(0.0) as usize;
    let end = (((x1 - BOARD_PAD_LEFT) / COLUMN_PITCH).ceil().max(0.0) as usize + 1)
        .clamp(0, count);
    let start = start.min(count);
    start.min(end)..end.max(start.min(end))
}

fn today_index(start: NaiveDate) -> i64 {
    (Local::now().date_naive() - start).num_days().clamp(0, 27)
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

    fn anime_flow_configured(&self) -> bool {
        std::env::var("STARSYNC_ANIMEFLOW_URL")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
            || !self.settings.anime_flow_address.trim().is_empty()
    }

    pub(crate) fn schedule_today_x(&self) -> f32 {
        today_index(self.schedule.start) as f32 * COLUMN_PITCH
    }

    pub(crate) fn schedule_action_for(&self, e: &Entry) -> (CardAction, Option<&'static str>) {
        let b = &self.schedule;
        let alone = self.sync.as_ref().is_none_or(|side| side.coord.is_alone());
        if e.play.is_some()
            || matches!(
                e.kind,
                Some(StatusKind::Available | StatusKind::InLibrary)
            )
        {
            let action = if alone { CardAction::Play } else { CardAction::PutUp };
            let hint = if e.play.is_none() && e.jellyfin_series_id.is_none() {
                Some("Not linked to a Jellyfin series yet")
            } else if e.play.is_none() {
                Some("Not linked to a Jellyfin series yet")
            } else {
                None
            };
            return (action, hint);
        }
        let me = b.snapshot.as_ref().and_then(|s| s.me.as_ref());
        let kind = if e.tracked {
            if e.kind == Some(StatusKind::Unmonitored) || e.request.is_some() {
                CardAction::Request
            } else {
                CardAction::None
            }
        } else if me.is_some() && !e.on_jellyfin() {
            CardAction::RequestSeries
        } else {
            CardAction::None
        };
        if kind == CardAction::None {
            return (kind, None);
        }
        if b.is_requested(e) {
            return (CardAction::Requested, None);
        }
        if !me.is_some_and(Me::can_request) {
            return (
                kind,
                Some("Requests need the owner to allow them for you on AnimeFlow"),
            );
        }
        (kind, None)
    }

    fn poll_schedule_jump(&mut self, _today: NaiveDate, tx: &mut rune::Tx) -> bool {
        let vals = {
            let cell = self.scroll_cell("schedule-board");
            *cell.lock().unwrap_or_else(|e| e.into_inner())
        };
        let b = &mut self.schedule;
        if !b.pending_jump {
            return false;
        }
        let has_entries = b
            .snapshot
            .as_ref()
            .is_some_and(|s| !s.entries.is_empty());
        if !has_entries {
            b.pending_jump = false;
            return false;
        }
        if vals[2] > 0.0 {
            let x = today_index(b.start) as f32 * COLUMN_PITCH;
            tx.scroll_to_instant("schedule-board", x, 0.0);
            // One follow-up poll so covers of the newly visible columns
            // are queued without waiting for the next refresh.
            tx.wake_after(Duration::from_millis(16));
            b.pending_jump = false;
        } else {
            tx.wake_after(Duration::from_millis(16));
        }
        false
    }

    pub(crate) fn poll_schedule(&mut self, now: f64, tx: &mut rune::Tx) -> bool {
        if self.tab != ShellTab::Schedule {
            self.schedule.was_visible = false;
            return false;
        }
        if self.player_mode() == PlayerMode::Full {
            return false;
        }
        let today = Local::now().date_naive();
        if self.schedule.demo {
            if !self.schedule.was_visible {
                self.schedule.was_visible = true;
                if self
                    .schedule
                    .snapshot
                    .as_ref()
                    .is_some_and(|s| !s.entries.is_empty())
                {
                    self.schedule.pending_jump = true;
                }
            }
            if self.schedule.start != data::window(today) {
                self.schedule.start = data::window(today);
                self.schedule.pending_jump = true;
            }
            return self.poll_schedule_jump(today, tx);
        }
        let Some(wake) = self.waker.clone() else {
            return false;
        };
        if !self.schedule.was_visible {
            self.schedule.was_visible = true;
            if self
                .schedule
                .snapshot
                .as_ref()
                .is_some_and(|s| !s.entries.is_empty())
            {
                self.schedule.pending_jump = true;
            }
        }
        let flow = self.schedule_flow();
        let configured = self.anime_flow_configured();
        let mut changed = false;
        let mut toasts: Vec<String> = Vec::new();
        {
            let b = &mut self.schedule;
            let start = data::window(today);
            if b.start != start || b.flow != flow || b.configured != configured {
                b.start = start;
                b.flow = flow;
                b.configured = configured;
                b.snapshot = None;
                b.load = None;
                b.error = None;
                b.next = 0.0;
                b.force = false;
                b.requests = None;
                b.requests_error = None;
                b.requests_load = None;
                b.requests_dirty = false;
                b.series_search = None;
                b.series_request = None;
                b.decide = None;
                b.jumped = false;
                b.pending_jump = false;
                b.posters.clear();
                b.chooser = None;
                b.menu = None;
                changed = true;
            }
            if let Some(result) = b.load.as_ref().and_then(ready) {
                b.load = None;
                b.next = now + REFRESH_SECS;
                b.apply(result);
                changed = true;
            }
            if let Some((key, title, result)) = b
                .request
                .as_ref()
                .and_then(|(k, t, rx)| Some((k.clone(), t.clone(), ready(rx)?)))
            {
                b.request = None;
                b.busy.remove(&key);
                match result {
                    Ok(()) => {
                        b.requested.insert(key);
                        b.requests_dirty = true;
                        toasts.push(title);
                    }
                    Err(e) => {
                        if e == "Already requested" {
                            b.requested.insert(key);
                        }
                        toasts.push(e.to_owned());
                    }
                }
                changed = true;
            }
            if let Some((index, title, result)) = b
                .series_search
                .as_ref()
                .and_then(|(i, t, rx)| Some((*i, t.clone(), ready(rx)?)))
            {
                b.series_search = None;
                let key = b
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.entries.get(index))
                    .map(Entry::request_key)
                    .unwrap_or_default();
                match result {
                    Ok((Some(hit), _)) => {
                        if let Some(flow) = b.flow.clone() {
                            let wake2 = wake.clone();
                            b.busy.insert(key.clone());
                            let anidb = hit.anidb_id;
                            let toast = format!("Requested {}", hit.title);
                            b.series_request = Some((
                                key,
                                toast,
                                worker(wake2, move || flow.request_series(anidb)),
                            ));
                        }
                    }
                    Ok((None, hits)) => {
                        b.busy.remove(&key);
                        b.chooser = Some(Chooser {
                            index,
                            title,
                            hits,
                        });
                    }
                    Err(e) => {
                        b.busy.remove(&key);
                        toasts.push(e.to_owned());
                    }
                }
                changed = true;
            }
            if let Some((key, toast, result)) = b
                .series_request
                .as_ref()
                .and_then(|(k, t, rx)| Some((k.clone(), t.clone(), ready(rx)?)))
            {
                b.series_request = None;
                b.busy.remove(&key);
                match result {
                    Ok(()) => {
                        b.requested.insert(key);
                        b.requests_dirty = true;
                        toasts.push(toast);
                    }
                    Err(e) => {
                        if e == "Already requested" {
                            b.requested.insert(key);
                        }
                        toasts.push(e.to_owned());
                    }
                }
                changed = true;
            }
            if let Some((id, approve, title, result)) = b
                .decide
                .as_ref()
                .and_then(|(id, ap, t, rx)| Some((*id, *ap, t.clone(), ready(rx)?)))
            {
                b.decide = None;
                b.req_busy.remove(&id);
                match result {
                    Ok(()) => toasts.push(if approve {
                        format!("Retrying {title}")
                    } else {
                        format!("Declined {title}")
                    }),
                    Err(e) => toasts.push(e.to_owned()),
                }
                b.requests_dirty = true;
                changed = true;
            }
            if let Some(result) = b.requests_load.as_ref().and_then(ready) {
                b.requests_load = None;
                match result {
                    Ok(list) => {
                        b.requests = Some(list);
                        b.requests_error = None;
                    }
                    Err(e) => b.requests_error = Some(e.to_owned()),
                }
                changed = true;
            }
            if b.requests_dirty {
                b.requests_dirty = false;
                if let (Some(flow), Some(me)) =
                    (b.flow.clone(), b.snapshot.as_ref().and_then(|s| s.me.clone()))
                {
                    let wake2 = wake.clone();
                    let all = me.can_manage();
                    b.requests_load = Some(worker(wake2, move || flow.requests(all)));
                    changed = true;
                } else {
                    b.requests = None;
                    b.requests_error = None;
                }
            }
            if b.load.is_none() && now >= b.next {
                let start = b.start;
                let flow = b.flow.clone();
                let force = std::mem::take(&mut b.force);
                let wake2 = wake.clone();
                b.load = Some(worker(wake2, move || {
                    use crate::platform::paths;
                    let cache = paths::cache_dir(paths::current(), paths::env()).join("schedule");
                    data::load(start, &cache, data::ANILIST, flow.as_ref(), force)
                }));
                changed = true;
            }
        }
        for msg in toasts {
            self.show_toast_at(now, msg);
            changed = true;
        }
        // Pending today jump: wait until the board viewport reports a size.
        if self.poll_schedule_jump(today, tx) {
            changed = true;
        }
        // Posters for visible day columns only; never re-queue in flight,
        // cached, or backed-off covers.
        if let (Some(snapshot), Some(service)) =
            (&self.schedule.snapshot, &self.jellyfin_service)
        {
            let cell = {
                let c = self.scroll_cell("schedule-board");
                *c.lock().unwrap_or_else(|e| e.into_inner())
            };
            let cols = visible_columns(cell, 28);
            let now_ms = crate::sync::now_ms();
            let width = if self.schedule.compact {
                view::COMPACT_POSTER_W
            } else {
                view::NORMAL_POSTER_W
            };
            let mut wanted: Vec<String> = Vec::new();
            for e in &snapshot.entries {
                if !self.schedule.visible(e) {
                    continue;
                }
                let idx = (e.time.date_naive() - self.schedule.start).num_days();
                if !cols.contains(&(idx.max(0) as usize)) {
                    continue;
                }
                let Some(url) = &e.cover else { continue };
                if self.images.contains_key(url)
                    || self.image_inflight.values().any(|(u, _)| u == url)
                {
                    continue;
                }
                if crate::state::library::image_backoff_active(
                    &self.image_failed_at,
                    url,
                    now_ms,
                ) {
                    continue;
                }
                wanted.push(url.clone());
            }
            let b = &mut self.schedule;
            for url in wanted {
                if self.image_inflight.len() >= 6 {
                    break;
                }
                if self.images.contains_key(&url)
                    || self.image_inflight.values().any(|(u, _)| u == &url)
                {
                    continue;
                }
                if crate::state::library::image_backoff_active(
                    &self.image_failed_at,
                    &url,
                    now_ms,
                ) {
                    continue;
                }
                // One retry per backoff window, not every poll.
                if self.image_failed_at.contains_key(&url) {
                    b.posters.remove(&url);
                }
                if !b.posters.insert(url.clone()) {
                    continue;
                }
                self.jf_image_gen += 1;
                self.image_inflight
                    .insert(self.jf_image_gen, (url.clone(), width));
                service.start_image(self.jf_image_gen, &url);
            }
        }
        if self.schedule.load.is_none() && self.schedule.next > 0.0 {
            tx.wake_after(Duration::from_secs_f64(
                (self.schedule.next - now).clamp(0.1, 60.0),
            ));
        }
        changed
    }

    pub(crate) fn schedule_action(&mut self, index: usize, mode: ActionMode, now: f64) {
        if !self.schedule.demo && self.schedule_flow() != self.schedule.flow {
            return;
        }
        let Some(entry) = self
            .schedule
            .snapshot
            .as_ref()
            .and_then(|s| s.entries.get(index))
            .cloned()
        else {
            return;
        };
        let key = entry.request_key();
        match mode {
            ActionMode::PlayOrPutUp => {
                if let Some(item) = entry.play.clone() {
                    if let Some(sync) =
                        self.sync.as_mut().filter(|s| s.conn.state().online())
                    {
                        let frames = sync.coord.swap_jellyfin(&item, None);
                        self.send_msgs(frames);
                        self.media_opened = true;
                        self.expand_player();
                    } else {
                        self.open_join_popover();
                    }
                }
            }
            ActionMode::Queue | ActionMode::PlayNext => {
                if let Some(item) = entry.play.clone() {
                    if self.schedule.demo {
                        self.show_toast_at(now, "Demo: added to Up next");
                        return;
                    }
                    if let Err(e) =
                        self.add_jellyfin_to_queue_at(&item, mode == ActionMode::PlayNext, now)
                    {
                        self.show_toast_at(now, e);
                    }
                } else {
                    self.show_toast_at(now, "This episode is not on Jellyfin yet");
                }
            }
            ActionMode::Request => {
                let kind = self.schedule_action_for(&entry).0;
                if kind == CardAction::RequestSeries {
                    if self.schedule.demo {
                        self.schedule.requested.insert(key);
                        self.show_toast_at(now, format!("Requested {}", entry.title));
                        return;
                    }
                    let Some(flow) = self.schedule.flow.clone() else { return };
                    let Some(wake) = self.waker.clone() else { return };
                    let b = &mut self.schedule;
                    if b.busy.contains(&key) || b.series_search.is_some() {
                        return;
                    }
                    b.busy.insert(key);
                    let (title, romaji, id) =
                        (entry.title.clone(), entry.romaji.clone(), entry.id);
                    let index2 = index;
                    b.series_search = Some((
                        index2,
                        title.clone(),
                        worker(wake, move || flow.find_series(&title, &romaji, id)),
                    ));
                } else if kind == CardAction::Request {
                    if self.schedule.demo {
                        self.schedule.requested.insert(key);
                        self.show_toast_at(
                            now,
                            format!("Requested {}, episode {}", entry.title, entry.episode),
                        );
                        return;
                    }
                    let Some((payload, flow, wake)) = entry.request.and_then(|k| {
                        Some((k, self.schedule.flow.clone()?, self.waker.clone()?))
                    }) else {
                        return;
                    };
                    let b = &mut self.schedule;
                    if b.request.is_some()
                        || b.busy.contains(&key)
                        || b.requested.contains(&key)
                    {
                        return;
                    }
                    b.busy.insert(key.clone());
                    let toast = format!(
                        "Requested {}, episode {}",
                        entry.title, entry.episode
                    );
                    b.request = Some((key, toast, worker(wake, move || flow.request(payload))));
                }
            }
        }
    }

    pub(crate) fn schedule_toggle_requests(&mut self) {
        let me = self.schedule.snapshot.as_ref().and_then(|s| s.me.as_ref());
        if me.is_none() {
            return;
        }
        let b = &mut self.schedule;
        b.sheet = !b.sheet;
        if b.sheet {
            b.sheet_built = true;
            if b.requests.is_none() && b.requests_error.is_none() && !b.demo {
                b.requests_dirty = true;
            }
        }
    }

    pub(crate) fn schedule_decide_request(&mut self, id: i64, approve: bool, now: f64) {
        if self.schedule.demo {
            let title = self
                .schedule
                .requests
                .iter()
                .flatten()
                .find(|r| r.id == id)
                .map(|r| r.title.clone())
                .unwrap_or_default();
            self.schedule.requests = self.schedule.requests.take().map(|list| {
                list.into_iter()
                    .map(|mut r| {
                        if r.id == id {
                            r.status = if approve { "approved" } else { "rejected" }.into();
                        }
                        r
                    })
                    .collect()
            });
            self.show_toast_at(
                now,
                if approve {
                    format!("Retrying {title}")
                } else {
                    format!("Declined {title}")
                },
            );
            return;
        }
        let Some(flow) = self.schedule.flow.clone() else {
            return;
        };
        let Some(wake) = self.waker.clone() else { return };
        let b = &mut self.schedule;
        if b.req_busy.contains(&id) || b.decide.is_some() {
            return;
        }
        let title = b
            .requests
            .iter()
            .flatten()
            .find(|r| r.id == id)
            .map(|r| r.title.clone())
            .unwrap_or_default();
        b.req_busy.insert(id);
        b.decide = Some((
            id,
            approve,
            title,
            worker(wake, move || flow.decide(id, approve)),
        ));
    }

    pub(crate) fn schedule_choose_hit(&mut self, anidb_id: i64, title: String) {
        let Some(chooser) = self.schedule.chooser.take() else {
            return;
        };
        let key = self
            .schedule
            .snapshot
            .as_ref()
            .and_then(|s| s.entries.get(chooser.index))
            .map(Entry::request_key)
            .unwrap_or_default();
        if self.schedule.demo {
            self.schedule.requested.insert(key);
            return;
        }
        let Some(flow) = self.schedule.flow.clone() else {
            return;
        };
        let Some(wake) = self.waker.clone() else { return };
        let b = &mut self.schedule;
        b.busy.insert(key.clone());
        let toast = format!("Requested {title}");
        b.series_request = Some((
            key,
            toast,
            worker(wake, move || flow.request_series(anidb_id)),
        ));
    }

    pub(crate) fn schedule_dismiss_chooser(&mut self) {
        self.schedule.chooser = None;
    }

    pub(crate) fn schedule_open_menu(&mut self, index: usize, x: f32, y: f32) {
        self.schedule.menu = Some(Menu { index, x, y });
    }

    pub(crate) fn schedule_close_menu(&mut self) {
        self.schedule.menu = None;
    }
}

fn demo_time(day: NaiveDate, hour: u32, minute: u32) -> chrono::DateTime<Local> {
    Local
        .from_local_datetime(
            &day.and_hms_opt(hour, minute, 0)
                .expect("valid demo time"),
        )
        .earliest()
        .unwrap_or_else(Local::now)
}

pub fn demo(s: &mut State) {
    s.tab = ShellTab::Schedule;
    let mut b = Board::default();
    let today = Local::now().date_naive();
    b.start = data::window(today);
    let default_play = || Some(Default::default());
    let mut entries = vec![];
    let mut push = |title: &str,
                    ep: i64,
                    time: chrono::DateTime<Local>,
                    kind: Option<StatusKind>,
                    status: Option<&str>,
                    tracked: bool,
                    play: Option<starsync_core::JellyfinRef>,
                    request: Option<[i64; 3]>,
                    color: &str| {
        let id = entries.len() as i64 + 1;
        let romaji = format!("{title} Romaji");
        let entry = Entry {
            id,
            episode: ep,
            title: title.to_owned(),
            romaji,
            time,
            cover: None,
            color: Some(color.to_owned()),
            popularity: 20_000 + id as u64,
            tracked,
            status: status.map(str::to_owned),
            kind,
            progress: if kind == Some(StatusKind::Downloading) {
                Some(0.65)
            } else {
                None
            },
            reason: if kind == Some(StatusKind::Failed) {
                Some("no release".into())
            } else if kind == Some(StatusKind::Missing) && ep == 4 {
                Some("2 release(s) found, rejected: low quality".into())
            } else {
                None
            },
            last_searched: if kind == Some(StatusKind::Missing) {
                Some(Local::now() - chrono::Duration::minutes(12 * id))
            } else {
                None
            },
            play,
            watched: false,
            watch_progress: 0.0,
            jellyfin_series_id: None,
            series_id: None,
            season: Some(1),
            request,
        };
        entries.push(entry);
    };
    let now = Local::now();
    push(
        "The Midnight Observatory",
        7,
        demo_time(today, 9, 30),
        Some(StatusKind::Available),
        Some("On Jellyfin"),
        true,
        default_play(),
        None,
        "#3f51b5",
    );
    push(
        "Letters from the Sea",
        3,
        demo_time(today, 11, 15),
        Some(StatusKind::Downloading),
        Some("Downloading 65%"),
        true,
        None,
        None,
        "#00897b",
    );
    push(
        "Salt and Stardust",
        12,
        demo_time(today, 14, 5),
        Some(StatusKind::Missing),
        Some("Waiting for release"),
        true,
        None,
        None,
        "#8e24aa",
    );
    push(
        "Blue Harbour",
        4,
        demo_time(today, 15, 25),
        Some(StatusKind::Missing),
        Some("Waiting for release"),
        true,
        None,
        None,
        "#5c6bc0",
    );
    push(
        "The Last Violin",
        1,
        now + chrono::Duration::minutes(128),
        Some(StatusKind::Upcoming),
        None,
        true,
        None,
        None,
        "#ef6c00",
    );
    let tomorrow = today + Days::new(1);
    push(
        "Moonlit Station",
        2,
        demo_time(tomorrow, 10, 0),
        Some(StatusKind::Unmonitored),
        Some("Not monitored"),
        true,
        None,
        Some([6, 1, 2]),
        "#6d4c41",
    );
    push(
        "City of Clouds",
        1,
        demo_time(tomorrow, 12, 30),
        Some(StatusKind::NotTracked),
        None,
        false,
        None,
        None,
        "#3949ab",
    );
    push(
        "Paper Wings",
        5,
        demo_time(tomorrow, 16, 0),
        Some(StatusKind::Failed),
        Some("Failed"),
        true,
        None,
        None,
        "#c62828",
    );
    let day2 = today + Days::new(2);
    push(
        "October Train",
        9,
        demo_time(day2, 9, 0),
        Some(StatusKind::InLibrary),
        Some("On Jellyfin"),
        false,
        default_play(),
        None,
        "#2e7d32",
    );
    push(
        "Summer Garden",
        6,
        demo_time(day2, 13, 45),
        Some(StatusKind::NotOnJellyfin),
        Some("Not on Jellyfin yet"),
        false,
        None,
        None,
        "#ad1457",
    );
    push(
        "The Lighthouse",
        2,
        demo_time(day2, 18, 20),
        Some(StatusKind::Available),
        Some("On Jellyfin"),
        true,
        default_play(),
        None,
        "#00695c",
    );
    push(
        "Silver Rain",
        1,
        demo_time(day2, 21, 0),
        Some(StatusKind::NotTracked),
        None,
        false,
        None,
        None,
        "#4527a0",
    );
    // Per-card demo detail.
    entries[0].watched = true;
    entries[0].jellyfin_series_id = Some("demo-1".into());
    entries[0].series_id = Some(1);
    entries[0].watch_progress = 0.0;
    entries[1].jellyfin_series_id = Some("demo-2".into());
    entries[1].series_id = Some(2);
    entries[2].jellyfin_series_id = Some("demo-3".into());
    entries[2].series_id = Some(3);
    entries[3].jellyfin_series_id = Some("demo-4".into());
    entries[3].series_id = Some(4);
    entries[4].jellyfin_series_id = Some("demo-5".into());
    entries[4].series_id = Some(5);
    entries[5].jellyfin_series_id = Some("demo-6".into());
    entries[5].series_id = Some(6);
    entries[7].jellyfin_series_id = Some("demo-8".into());
    entries[7].series_id = Some(8);
    entries[8].jellyfin_series_id = Some("demo-9".into());
    entries[8].watch_progress = 0.4;
    entries[9].jellyfin_series_id = Some("demo-10".into());
    entries[10].watched = true;
    entries[10].jellyfin_series_id = Some("demo-11".into());
    entries[10].series_id = Some(11);
    let me = Me {
        user_id: "u1".into(),
        name: "Foxy".into(),
        scopes: vec!["view".into(), "request".into(), "manage".into()],
    };
    b.apply(Ok(Snapshot {
        entries,
        notice: None,
        flow: true,
        configured: true,
        me: Some(me),
        stale_since: None,
    }));
    b.requests = Some(vec![
        Request {
            id: 1,
            kind: "episode".into(),
            status: "failed".into(),
            title: "Moonlit Station".into(),
            series_id: Some(6),
            season: Some(1),
            episode: Some(2),
            reason: Some("no release".into()),
            user_name: Some("Alice".into()),
        },
        Request {
            id: 2,
            kind: "season".into(),
            status: "searching".into(),
            title: "Blue Harbour".into(),
            series_id: Some(4),
            season: Some(2),
            episode: None,
            reason: None,
            user_name: Some("Bob".into()),
        },
    ]);
    b.demo = true;
    s.schedule = b;
}
