//! Schedule tab. Fetches run off the UI thread; replacing the board
//! drops its receivers, so an old account's late reply cannot land.

mod anilist;
pub(crate) mod animeflow;
mod data;
mod jellyfin_match;
mod prefs;
mod store;
#[cfg(test)]
pub(crate) mod tests;
pub mod view;

use crate::state::{PlayerMode, SettingsSection, ShellTab, State};
use anilist::{ANILIST, Airing};
use animeflow::{AccountInfo, FlowCache, FlowClient, FlowError, jellyfin_account_for};
use chrono::{DateTime, Datelike, Days, Local, NaiveDate, TimeZone, Utc};
use data::{
    Entry, EpisodeWatch, LoadRequest, Me, Request, Result, ScheduleCaches, SearchHit, Snapshot,
    StatusKind,
};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{self, Receiver},
    },
    time::Duration,
};

pub const COLUMN_WIDTH: f32 = 252.0;
pub const COLUMN_GAP: f32 = 12.0;
pub const COLUMN_PITCH: f32 = COLUMN_WIDTH + COLUMN_GAP;
pub const BOARD_PAD_LEFT: f32 = 20.0;
pub const REFRESH_SECS: f64 = 60.0;
pub const NICHE_BELOW: u64 = 5000;
pub const BOARD_COLUMNS: usize = 28;
pub const BOARD_PAD_X: f32 = 20.0;
pub const BOARD_PAD_TOP: f32 = 4.0;
pub const BOARD_PAD_BOTTOM: f32 = 16.0;
pub(super) const CARD_PAD_X: f32 = 8.0;
pub(super) const CARD_WIDTH: f32 = COLUMN_WIDTH - CARD_PAD_X * 2.0;
pub(super) const CARD_COL_GAP: f32 = COLUMN_GAP;
pub(super) const CARD_GAP_NORMAL: f32 = 10.0;
pub(super) const CARD_GAP_COMPACT: f32 = 6.0;
pub(super) const CARD_H_NORMAL: f32 = 136.0;
pub(super) const CARD_H_ACTION: f32 = 180.0;
pub(super) const CARD_H_COMPACT: f32 = 60.0;
pub(super) const DAY_HEADER_H: f32 = 35.5;
pub(super) const DAY_BODY_PAD_BOTTOM: f32 = 10.0;
pub(super) const WRAP_FALLBACK_VIEWPORT_H: f32 = 600.0;

pub(super) fn board_content_width() -> f32 {
    BOARD_PAD_X * 2.0
        + BOARD_COLUMNS as f32 * COLUMN_WIDTH
        + (BOARD_COLUMNS.saturating_sub(1)) as f32 * COLUMN_GAP
}

pub(super) fn board_max_offset(viewport_w: f32) -> f32 {
    (board_content_width() - viewport_w).max(0.0)
}

pub(super) fn card_height(compact: bool, has_action: bool) -> f32 {
    if compact {
        CARD_H_COMPACT
    } else if has_action {
        CARD_H_ACTION
    } else {
        CARD_H_NORMAL
    }
}

pub(super) fn card_gap(compact: bool) -> f32 {
    if compact {
        CARD_GAP_COMPACT
    } else {
        CARD_GAP_NORMAL
    }
}

/// Usable height for a wrapped day's card columns: the board viewport
/// minus board vertical padding, the day header and the body's bottom
/// padding. Keeps at least one full-height card available on tiny
/// viewports.
pub(super) fn wrap_avail_h(viewport_h: f32) -> f32 {
    (viewport_h - BOARD_PAD_TOP - BOARD_PAD_BOTTOM - DAY_HEADER_H - DAY_BODY_PAD_BOTTOM)
        .max(CARD_H_ACTION)
}

/// Greedy column-major packing of card heights into wrapped day columns.
/// Fills the first column top-to-bottom, then starts the next column to
/// the right. Returns item indices per column.
pub(super) fn wrap_columns(heights: &[f32], gap: f32, avail_h: f32) -> Vec<Vec<usize>> {
    if heights.is_empty() {
        return Vec::new();
    }
    let mut cols: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut used = 0.0f32;
    for (i, &h) in heights.iter().enumerate() {
        let next = if cur.is_empty() { h } else { used + gap + h };
        if !cur.is_empty() && next > avail_h + 0.01 {
            cols.push(std::mem::take(&mut cur));
            used = 0.0;
        }
        if !cur.is_empty() {
            used += gap;
        }
        used += h;
        cur.push(i);
    }
    if !cur.is_empty() {
        cols.push(cur);
    }
    cols
}

#[cfg(test)]
pub(super) fn wrap_day_columns(heights: &[f32], compact: bool, avail_h: f32) -> usize {
    if heights.is_empty() {
        return 1;
    }
    wrap_columns(heights, card_gap(compact), avail_h).len().max(1)
}

/// Width of a wrapped day block with `cols` card columns; one column is
/// the Flutter day-column width (252 pt), every extra column adds a
/// 236 pt card column plus a 12 pt inner gap.
pub(super) fn wrap_day_width(cols: usize) -> f32 {
    let cols = cols.max(1);
    CARD_PAD_X * 2.0 + CARD_WIDTH * cols as f32 + CARD_COL_GAP * (cols - 1) as f32
}

/// A single day can be much wider than the board. Keep one packed column
/// on either side so dragging inside the day does not mount every card.
fn wrap_card_columns(day_x: f32, count: usize, cell: [f32; 4]) -> Range<usize> {
    if cell[2] <= 0.0 {
        return 0..count.min(2);
    }
    let pitch = CARD_WIDTH + CARD_COL_GAP;
    let left = cell[0] - (BOARD_PAD_X + day_x + CARD_PAD_X);
    let start = (left / pitch).floor() as usize;
    let end = ((left + cell[2]) / pitch).ceil() as usize;
    start.saturating_sub(1).min(count)..end.saturating_add(1).min(count)
}

pub(super) fn day_column_key(day: NaiveDate) -> String {
    format!("day-{}-{}-{}", day.year(), day.month(), day.day())
}

pub(super) fn day_head_key(day: NaiveDate) -> String {
    format!("day-head-{}-{}-{}", day.year(), day.month(), day.day())
}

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

/// Preserve the server order for the request sheet, but index active rows
/// once per response so each visible card needs only a few lookups.
struct RequestList {
    rows: Vec<Request>,
    series: HashSet<String>,
    seasons: HashSet<(i64, i64)>,
    episodes: HashSet<(i64, i64, i64)>,
}

impl RequestList {
    fn new(rows: Vec<Request>) -> Self {
        let mut series = HashSet::new();
        let mut seasons = HashSet::new();
        let mut episodes = HashSet::new();
        for r in rows.iter().filter(|r| r.active()) {
            match (r.kind.as_str(), r.series_id, r.season, r.episode) {
                ("series", ..) => { series.insert(r.title.clone()); }
                ("season", Some(id), Some(season), _) => { seasons.insert((id, season)); }
                ("episode", Some(id), Some(season), Some(ep)) => {
                    episodes.insert((id, season, ep));
                }
                _ => {}
            }
        }
        Self { rows, series, seasons, episodes }
    }

    fn matches(&self, e: &Entry) -> bool {
        if !e.tracked {
            return self.series.contains(&e.airing.title)
                || self.series.contains(&e.airing.title_romaji);
        }
        let Some(id) = e.series_id else { return false };
        let season = e.season.unwrap_or(1);
        self.seasons.contains(&(id, season))
            || self.episodes.contains(&(id, season, e.jellyfin_episode.unwrap_or(e.airing.episode)))
    }
}

pub struct Chooser {
    pub key: String,
    pub title: String,
    pub hits: Vec<SearchHit>,
}

pub struct Menu {
    pub index: usize,
    pub x: f32,
    pub y: f32,
}

pub struct ResolveJob {
    key: String,
    mode: ActionMode,
    rx: Receiver<std::result::Result<starsync_core::JellyfinRef, data::ResolveError>>,
}

pub(super) type KeptReader =
    Arc<dyn Fn(&std::path::Path, &str) -> Option<store::KeptSchedule> + Send + Sync>;

#[derive(Default)]
pub struct FlowCardState {
    pub address: String,
    pub loading: bool,
    pub result: Option<std::result::Result<Me, FlowError>>,
    generation: u64,
    load: Option<Receiver<(u64, std::result::Result<Me, FlowError>)>>,
}

#[derive(PartialEq)]
struct WrapKey {
    day: NaiveDate,
    available: f32,
    compact: bool,
    filter: Filter,
    niche: bool,
}

struct WrappedDay {
    key: WrapKey,
    columns: Vec<Vec<usize>>,
}

pub struct Board {
    /// Displayed window start (`snapshot.from` when one is shown).
    pub(super) start: NaiveDate,
    /// Current local window start requested from AniList.
    window_start: NaiveDate,
    snapshot: Option<Snapshot>,
    day_rows: OnceLock<HashMap<NaiveDate, Vec<usize>>>,
    wrapped: std::cell::RefCell<HashMap<usize, Arc<WrappedDay>>>,
    load: Option<Receiver<Result<Snapshot>>>,
    kept_load: Option<(String, Receiver<Option<store::KeptSchedule>>)>,
    pub(super) cache_dir: Option<PathBuf>,
    pub(super) anilist_url: Option<String>,
    pub(super) kept_reader: Option<KeptReader>,
    next: f64,
    force: bool,
    flow_address: String,
    account_snapshot: Option<Arc<ScheduleAccounts>>,
    configured: bool,
    initialized: bool,
    kept_checked: bool,
    pub(super) kept_at: Option<DateTime<Local>>,
    pub(super) kept_failed: bool,
    pub compact: bool,
    pub niche: bool,
    pub wrap: bool,
    pub(super) board_h: f32,
    // One slot per column, tagged with the date so a window shift cannot
    // reuse another day's vertical offset.
    day_scroll: Arc<Mutex<[Option<(NaiveDate, f32, f32)>; BOARD_COLUMNS]>>,
    prefs_loaded: bool,
    prefs_path: Option<PathBuf>,
    pub filter: Filter,
    filter_picked: bool,
    requested: HashSet<String>,
    request: Option<(String, String, Receiver<Result<()>>)>,
    resolve: Option<ResolveJob>,
    series_search:
        Option<(String, String, Receiver<Result<(Option<SearchHit>, Vec<SearchHit>)>>)>,
    series_request: Option<(String, String, Receiver<Result<()>>)>,
    requests_load: Option<Receiver<Result<RequestList>>>,
    requests_dirty: bool,
    requests: Option<RequestList>,
    pub(super) requests_error: Option<String>,
    pub(super) req_busy: HashSet<i64>,
    decide: Option<(i64, bool, String, Receiver<Result<()>>)>,
    busy: HashSet<String>,
    pub sheet: bool,
    sheet_built: bool,
    was_visible: bool,
    pub chooser: Option<Chooser>,
    pub menu: Option<Menu>,
    jumped: bool,
    pending_jump: bool,
    posters: HashSet<String>,
    pub demo: bool,
    caches: Arc<ScheduleCaches>,
    pub(super) flow_card: FlowCardState,
}

impl Default for Board {
    fn default() -> Self {
        let day = Local::now().date_naive();
        let start = data::window(day);
        Self {
            start,
            window_start: start,
            snapshot: None,
            day_rows: OnceLock::new(),
            wrapped: Default::default(),
            load: None,
            kept_load: None,
            cache_dir: None,
            anilist_url: None,
            kept_reader: None,
            next: 0.,
            force: false,
            flow_address: String::new(),
            account_snapshot: None,
            configured: false,
            initialized: false,
            kept_checked: false,
            kept_at: None,
            kept_failed: false,
            compact: false,
            niche: false,
            wrap: false,
            board_h: 0.0,
            day_scroll: Arc::new(Mutex::new([None; BOARD_COLUMNS])),
            prefs_loaded: false,
            prefs_path: None,
            filter: Filter::All,
            filter_picked: false,
            requested: HashSet::new(),
            request: None,
            resolve: None,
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
            was_visible: false,
            chooser: None,
            menu: None,
            jumped: false,
            pending_jump: false,
            posters: HashSet::new(),
            demo: false,
            caches: Arc::new(ScheduleCaches::default()),
            flow_card: FlowCardState::default(),
        }
    }
}

impl Board {
    fn replace_snapshot(&mut self, snapshot: Option<Snapshot>) {
        self.day_rows.take();
        self.wrapped.get_mut().clear();
        self.snapshot = snapshot;
    }

    /// Build once per snapshot. Keep original indices for card actions
    /// and apply filters at read time so toggles need no invalidation.
    fn day_entries(&self, day: NaiveDate) -> impl Iterator<Item = (usize, &Entry)> {
        let entries = self.snapshot.as_ref().map_or(&[][..], |s| s.entries.as_slice());
        let days = self.day_rows.get_or_init(|| {
            let mut days = HashMap::<_, Vec<usize>>::new();
            for (i, entry) in entries.iter().enumerate() {
                days.entry(entry.airing.local_day()).or_default().push(i);
            }
            days
        });
        days.get(&day).into_iter().flatten().filter_map(move |&i| {
            let e = entries.get(i)?;
            self.visible(e).then_some((i, e))
        })
    }

    fn poster_entries(&self, index: usize, cards: Range<usize>) -> impl Iterator<Item = &Entry> {
        let day = self.start + Days::new(index as u64);
        let (top, bottom) = if self.wrap {
            (0.0, f32::INFINITY)
        } else {
            let slot = self.day_scroll.lock().unwrap_or_else(|e| e.into_inner())[index];
            let (offset, height) = match slot {
                Some((date, y, h)) if date == day && h > 0.0 => (y.max(0.0), h),
                _ => (0.0, wrap_avail_h(if self.board_h > 0.0 {
                    self.board_h
                } else { WRAP_FALLBACK_VIEWPORT_H })),
            };
            let extra = card_height(self.compact, true) + card_gap(self.compact);
            (offset - extra, offset + height + extra)
        };
        self.day_entries(day).skip(cards.start).take(cards.len()).scan(0.0, move |y, (_, entry)| {
            if *y > bottom { return None; }
            let end = *y + self.entry_height(entry);
            *y = end + card_gap(self.compact);
            Some((end >= top).then_some(entry))
        }).flatten()
    }

    // Requested and disabled buttons occupy the same space as enabled
    // ones. Only the actual card needs to inspect the request list.
    fn card_action(&self, e: &Entry) -> CardAction {
        if matches!(e.kind, StatusKind::Available | StatusKind::InLibrary) {
            CardAction::Play
        } else if e.tracked {
            if e.kind == StatusKind::Unmonitored { CardAction::Request } else { CardAction::None }
        } else if self.snapshot.as_ref().is_some_and(|s| s.me.is_some()) && !e.on_jellyfin() {
            CardAction::RequestSeries
        } else {
            CardAction::None
        }
    }

    fn entry_height(&self, e: &Entry) -> f32 {
        card_height(self.compact, self.card_action(e) != CardAction::None)
    }

    pub fn visible(&self, e: &Entry) -> bool {
        match self.filter {
            Filter::Jellyfin => e.tracked || e.on_jellyfin(),
            Filter::All => {
                self.niche || e.tracked || e.on_jellyfin() || e.airing.popularity >= NICHE_BELOW
            }
        }
    }

    fn request_rows(&self) -> &[Request] {
        self.requests.as_ref().map_or(&[], |list| &list.rows)
    }

    pub fn is_requested(&self, e: &Entry) -> bool {
        (!self.requested.is_empty() && self.requested.contains(&e.request_key()))
            || self.requests.as_ref().is_some_and(|list| list.matches(e))
    }

    fn refresh(&mut self) {
        if self.load.is_none() {
            self.next = 0.;
            self.force = true;
        }
    }
}

fn schedule_cache_dir() -> PathBuf {
    use crate::platform::paths;
    paths::cache_dir(paths::current(), paths::env()).join("schedule")
}

fn worker_job<T: Send + 'static>(
    wake: Option<rune::Waker>,
    job: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (tx, rx) = mpsc::channel();
    let notify = wake.clone();
    let spawn = std::thread::Builder::new()
        .name("starsync-schedule".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            match result {
                Ok(value) => { let _ = tx.send(value); }
                Err(_) => drop(tx),
            }
            if let Some(wake) = notify {
                wake();
            }
        });
    if spawn.is_err() && let Some(wake) = wake {
        wake();
    }
    rx
}

fn ready<T>(rx: &Receiver<Result<T>>) -> Option<Result<T>> {
    match rx.try_recv() {
        Ok(v) => Some(v),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err("Schedule worker stopped".into())),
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

/// Wrapped mode keeps the single horizontal board; each day block has
/// its own width (one 252 pt column, or several card columns when the
/// day overflows the board height). Return the day indices intersecting
/// the horizontal viewport plus one column of overscan, walking the
/// cumulative day widths.
fn wrap_visible_columns(s: &State, cell: [f32; 4]) -> Range<usize> {
    if cell[2] <= 0.0 {
        return 0..0;
    }
    let overscan = COLUMN_WIDTH;
    let view_left = cell[0] - overscan;
    let view_right = cell[0] + cell[2] + overscan;
    let mut x = BOARD_PAD_X;
    let mut start = BOARD_COLUMNS;
    let mut end = 0;
    for i in 0..BOARD_COLUMNS {
        let right = x + s.schedule_wrap_day_width(i);
        if right >= view_left && x <= view_right {
            start = start.min(i);
            end = end.max(i + 1);
        }
        x = right + COLUMN_GAP;
        if x > view_right {
            break;
        }
    }
    if start == BOARD_COLUMNS { 0..0 } else { start..end }
}

fn today_index(start: NaiveDate) -> i64 {
    (Local::now().date_naive() - start).num_days().clamp(0, 27)
}

#[derive(Default)]
struct ScheduleAccounts {
    revision: Option<Arc<()>>,
    list: Vec<AccountInfo>,
    default_server: Option<String>,
}

#[derive(Clone)]
struct SchedEnv {
    accounts: Arc<ScheduleAccounts>,
    address: String,
    explicit: Option<String>,
    caches: Arc<ScheduleCaches>,
}

impl SchedEnv {
    fn base(&self) -> String {
        self.address.trim().trim_end_matches('/').to_owned()
    }

    fn configured(&self) -> bool {
        !self.base().is_empty()
    }

    fn flow_client(&self) -> FlowClient {
        FlowClient::from_accounts(
            &self.address,
            &self.accounts.list,
            self.explicit.as_deref(),
            Arc::clone(&self.caches.flow),
        )
    }

    fn flow_token(&self) -> Option<String> {
        let base = self.base();
        self.caches
            .flow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_token_for(&base)
    }

    fn key(&self) -> String {
        let base = self.base();
        let token = self.flow_token();
        let account = jellyfin_account_for(
            &self.accounts.list,
            token.as_deref(),
            &base,
            self.accounts.default_server.as_deref(),
        );
        store::schedule_key_for(
            &base,
            account.map(|a| a.server_id.as_str()),
            account.map(|a| a.user_id.as_str()),
        )
    }


}

impl State {
    fn schedule_prefs_load(&mut self) -> bool {
        let b = &mut self.schedule;
        if b.prefs_loaded {
            return false;
        }
        b.prefs_loaded = true;
        if b.demo {
            return false;
        }
        let path = b.prefs_path.clone().unwrap_or_else(prefs::default_path);
        let loaded = prefs::load(&path);
        b.prefs_path = Some(path);
        if b.wrap != loaded.wrap {
            b.wrap = loaded.wrap;
            return true;
        }
        false
    }

    pub(crate) fn schedule_toggle_wrap(&mut self, tx: &mut rune::Tx) {
        let _ = self.schedule_prefs_load();
        self.schedule.wrap = !self.schedule.wrap;
        tx.stop_scroll("schedule-board");
        if let Some(path) = self.schedule.prefs_path.clone() {
            prefs::save(
                &path,
                prefs::SchedulePrefs {
                    wrap: self.schedule.wrap,
                },
            );
        }
        let x = self.schedule_today_x();
        tx.scroll_to_instant("schedule-board", x, 0.0);
        if self
            .schedule
            .snapshot
            .as_ref()
            .is_some_and(|s| !s.entries.is_empty())
        {
            self.schedule.pending_jump = true;
        }
    }

    fn schedule_flow_address(&self) -> String {
        if let Ok(address) = std::env::var("STARSYNC_ANIMEFLOW_URL")
            && !address.trim().is_empty()
        {
            return address;
        }
        self.settings.anime_flow_address.clone()
    }

    fn schedule_explicit_server(&self) -> Option<String> {
        std::env::var("STARSYNC_ANIMEFLOW_SERVER_ID")
            .ok()
            .filter(|v| !v.trim().is_empty())
    }

    fn schedule_accounts(&self) -> Arc<ScheduleAccounts> {
        let cached = self.schedule.account_snapshot.as_ref();
        let Some(store) = &self.jellyfin_accounts else {
            return cached.filter(|c| c.revision.is_none()).cloned().unwrap_or_default();
        };
        let store = store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(snapshot) = cached
            && snapshot.revision.as_ref().is_some_and(|r| Arc::ptr_eq(r, store.account_revision()))
        {
            return snapshot.clone();
        }
        let client_info = store.client_info();
        let list = store.accounts().iter().map(|a| AccountInfo {
            server_id: a.server_id.clone(),
            server_name: a.server_name.clone(),
            urls: a.urls.clone(),
            user_id: a.user_id.clone(),
            user_name: a.user_name.clone(),
            token: a.token.clone(),
            expired: a.expired,
            client_info: client_info.clone(),
        }).collect();
        Arc::new(ScheduleAccounts {
            revision: Some(store.account_revision().clone()),
            list,
            default_server: store.default_account().map(|a| a.server_id.clone()),
        })
    }

    pub(crate) fn file_flow(&self) -> Option<(u64, FlowClient)> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let env = self.schedule_env();
        if !env.configured() { return None; }
        let client = env.flow_client();
        if !client.has_home_account() && env.flow_token().is_none() { return None; }
        let mut hash = DefaultHasher::new();
        (env.key(), env.explicit).hash(&mut hash);
        for a in &env.accounts.list {
            (&a.server_id, &a.user_id, &a.token, &a.urls).hash(&mut hash);
        }
        Some((hash.finish(), client))
    }

    fn schedule_env(&self) -> SchedEnv {
        SchedEnv {
            accounts: self.schedule_accounts(),
            address: self.schedule_flow_address(),
            explicit: self.schedule_explicit_server(),
            caches: Arc::clone(&self.schedule.caches),
        }
    }

    fn mark_account_expired(&mut self, server_id: &str) {
        if let Some(store) = &self.jellyfin_accounts {
            store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .mark_expired(server_id);
        }
    }

    pub(crate) fn schedule_today_x(&self) -> f32 {
        self.schedule_day_x(today_index(self.schedule.start) as usize)
    }

    fn schedule_day_x(&self, idx: usize) -> f32 {
        let mut x = 0.0;
        for i in 0..idx {
            let w = if self.schedule.wrap {
                self.schedule_wrap_day_width(i)
            } else {
                COLUMN_WIDTH
            };
            x += w + COLUMN_GAP;
        }
        x
    }

    pub(super) fn wrap_viewport_h(&self) -> f32 {
        if self.schedule.board_h > 0.0 {
            self.schedule.board_h
        } else {
            WRAP_FALLBACK_VIEWPORT_H
        }
    }

    // Scrolling, virtual row sizing and painting share the same packing.
    // Retain only the latest geometry per board slot, including empty days.
    fn wrapped_day(&self, index: usize) -> Arc<WrappedDay> {
        let b = &self.schedule;
        let key = WrapKey {
            day: b.start + Days::new(index as u64),
            available: wrap_avail_h(self.wrap_viewport_h()),
            compact: b.compact,
            filter: b.filter,
            niche: b.niche,
        };
        if let Some(layout) = b.wrapped.borrow().get(&index).filter(|l| l.key == key) {
            return layout.clone();
        }
        let heights: Vec<_> = b.day_entries(key.day).map(|(_, e)| b.entry_height(e)).collect();
        let columns = wrap_columns(&heights, card_gap(key.compact), key.available);
        let layout = Arc::new(WrappedDay { key, columns });
        b.wrapped.borrow_mut().insert(index, layout.clone());
        layout
    }

    fn schedule_poster_entries(&self, index: usize, cell: [f32; 4]) -> impl Iterator<Item = &Entry> {
        let cards = if self.schedule.wrap {
            let layout = self.wrapped_day(index);
            let range = wrap_card_columns(self.schedule_day_x(index), layout.columns.len(), cell);
            // Greedy packing preserves filtered day order. Use the first
            // and last visible positions without flattening every column.
            let columns = &layout.columns[range];
            match (columns.first().and_then(|c| c.first()), columns.last().and_then(|c| c.last())) {
                (Some(&first), Some(&last)) => first..last + 1,
                _ => 0..0,
            }
        } else {
            0..usize::MAX
        };
        self.schedule.poster_entries(index, cards)
    }

    pub(super) fn schedule_wrap_day_width(&self, day_index: usize) -> f32 {
        wrap_day_width(self.wrapped_day(day_index).columns.len())
    }

    pub(super) fn schedule_board_content_width(&self) -> f32 {
        if !self.schedule.wrap {
            return board_content_width();
        }
        let mut width = BOARD_PAD_X * 2.0
            + BOARD_COLUMNS.saturating_sub(1) as f32 * COLUMN_GAP;
        for i in 0..BOARD_COLUMNS {
            width += self.schedule_wrap_day_width(i);
        }
        width
    }

    pub(super) fn schedule_max_offset(&self, viewport_w: f32) -> f32 {
        (self.schedule_board_content_width() - viewport_w).max(0.0)
    }

    pub(crate) fn schedule_action_for(&self, e: &Entry) -> (CardAction, Option<&'static str>) {
        let b = &self.schedule;
        let kind = b.card_action(e);
        if kind == CardAction::Play {
            let alone = self.sync.as_ref().is_none_or(|side| side.coord.is_alone());
            let kind = if alone { CardAction::Play } else { CardAction::PutUp };
            let hint = if e.jellyfin_series_id.is_none() {
                Some("Not linked to a Jellyfin series yet")
            } else {
                None
            };
            return (kind, hint);
        }
        let me = b.snapshot.as_ref().and_then(|s| s.me.as_ref());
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

    fn schedule_show_snapshot(
        &mut self,
        snap: Snapshot,
        kept_at: Option<DateTime<Local>>,
        tx: &mut rune::Tx,
    ) {
        let from = snap.from;
        let nonempty = !snap.entries.is_empty();
        let followed = snap.me.is_some() || snap.entries.iter().any(Entry::on_jellyfin);
        let old_from = self.schedule.snapshot.as_ref().map(|s| s.from);
        let keep_urls: HashSet<String> = snap
            .entries
            .iter()
            .filter_map(|e| e.airing.cover.clone())
            .collect();
        let jumped_before = self.schedule.jumped;
        {
            let b = &mut self.schedule;
            b.menu = None; // Its row index belongs to the outgoing snapshot.
            b.replace_snapshot(Some(snap));
            b.start = from;
            b.kept_at = kept_at;
            b.kept_failed = false;
            if !b.filter_picked {
                b.filter = if followed {
                    Filter::Jellyfin
                } else {
                    Filter::All
                };
            }
            b.posters.retain(|u| keep_urls.contains(u));
        }
        if !jumped_before && nonempty {
            self.schedule.jumped = true;
            self.schedule.pending_jump = true;
        } else if let Some(old_from) = old_from {
            let shift = (from - old_from).num_days();
            if shift != 0 && !self.schedule.wrap {
                let cell = self.scroll_cell("schedule-board");
                let mut vals = *cell.lock().unwrap_or_else(|e| e.into_inner());
                if vals[2] > 0.0 {
                    let max = board_max_offset(vals[2]);
                    let x = (vals[0] - shift as f32 * COLUMN_PITCH).clamp(0.0, max);
                    tx.stop_scroll("schedule-board");
                    tx.scroll_to_instant("schedule-board", x, 0.0);
                    vals[0] = x;
                    *cell.lock().unwrap_or_else(|e| e.into_inner()) = vals;
                }
            }
        }
    }

    fn poll_schedule_jump(&mut self, tx: &mut rune::Tx) -> bool {
        let vals = {
            let cell = self.scroll_cell("schedule-board");
            *cell.lock().unwrap_or_else(|e| e.into_inner())
        };
        if !self.schedule.pending_jump {
            return false;
        }
        let has_entries = self
            .schedule
            .snapshot
            .as_ref()
            .is_some_and(|s| !s.entries.is_empty());
        if !has_entries {
            self.schedule.pending_jump = false;
            return false;
        }
        if vals[2] > 0.0 {
            let x = self.schedule_today_x();
            tx.stop_scroll("schedule-board");
            tx.scroll_to_instant("schedule-board", x, 0.0);
            tx.wake_after(Duration::from_millis(16));
            self.schedule.pending_jump = false;
        } else {
            tx.wake_after(Duration::from_millis(16));
        }
        false
    }

    fn schedule_start_flow_card(&mut self) {
        let address = self.schedule.flow_card.address.clone();
        if address.is_empty() {
            self.schedule.flow_card.loading = false;
            return;
        }
        let accounts = self.schedule_accounts();
        let generation = self.schedule.flow_card.generation;
        let wake = self.waker.clone();
        let rx = worker_job(wake, move || {
            let cache = Arc::new(Mutex::new(FlowCache::default()));
            let client = FlowClient::from_accounts(&address, &accounts.list, None, cache);
            (generation, client.me(false))
        });
        self.schedule.flow_card.load = Some(rx);
        self.schedule.flow_card.loading = true;
    }

    pub(crate) fn schedule_flow_card_recheck(&mut self) {
        let fc = &mut self.schedule.flow_card;
        fc.generation += 1;
        fc.result = None;
        fc.loading = true;
        fc.load = None;
        self.schedule_start_flow_card();
    }

    fn poll_flow_card(&mut self) -> bool {
        let visible = self.tab == ShellTab::Settings
            && self.settings_section == SettingsSection::Library;
        let address = self.settings.anime_flow_address.trim().to_owned();
        let mut changed = false;
        if address.is_empty() {
            let fc = &mut self.schedule.flow_card;
            if !fc.address.is_empty()
                || fc.result.is_some()
                || fc.loading
                || fc.load.is_some()
            {
                fc.address.clear();
                fc.loading = false;
                fc.result = None;
                fc.load = None;
                fc.generation += 1;
                changed = true;
            }
            return changed;
        }
        if self.schedule.flow_card.address != address {
            let fc = &mut self.schedule.flow_card;
            fc.address = address.clone();
            fc.loading = false;
            fc.result = None;
            fc.load = None;
            fc.generation += 1;
            changed = true;
        }
        if !visible {
            let fc = &mut self.schedule.flow_card;
            if fc.result.is_some() || fc.loading || fc.load.is_some() {
                fc.result = None;
                fc.loading = false;
                fc.load = None;
                fc.generation += 1;
                changed = true;
            }
            return changed;
        }
        let ready = self
            .schedule
            .flow_card
            .load
            .as_ref()
            .and_then(|rx| match rx.try_recv() {
                Ok(v) => Some(v),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some((
                    u64::MAX,
                    Err(FlowError::new(
                        0,
                        animeflow::FlowErrorCode::Network,
                        "AnimeFlow is unreachable",
                    )),
                )),
            });
        if let Some((generation, result)) = ready {
            let fc = &mut self.schedule.flow_card;
            fc.load = None;
            if generation == fc.generation {
                fc.loading = false;
                fc.result = Some(result);
                changed = true;
            }
        }
        if self.schedule.flow_card.result.is_none() && !self.schedule.flow_card.loading {
            self.schedule_start_flow_card();
            changed = true;
        }
        changed
    }

    pub(crate) fn poll_schedule(&mut self, now: f64, tx: &mut rune::Tx) -> bool {
        let mut changed = self.poll_flow_card();
        if self.tab != ShellTab::Schedule {
            self.schedule.was_visible = false;
            return changed;
        }
        if self.player_mode() == PlayerMode::Full {
            return changed;
        }
        if self.schedule_prefs_load() {
            changed = true;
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
            return self.poll_schedule_jump(tx) || changed;
        }
        let Some(wake) = self.waker.clone() else {
            return changed;
        };
        let mut env = self.schedule_env();
        let address = env.address.trim().to_owned();
        let configured = env.configured();
        // Compare account contents only on a revision change. Validation
        // can refresh display names without changing the schedule owner.
        let previous = self.schedule.account_snapshot.replace(env.accounts.clone());
        let accounts_changed = previous.as_ref().is_some_and(|old| {
            !Arc::ptr_eq(old, &env.accounts) && (
                old.default_server != env.accounts.default_server
                || old.list.len() != env.accounts.list.len()
                || old.list.iter().zip(&env.accounts.list).any(|(a, b)| {
                    a.server_id != b.server_id || a.user_id != b.user_id
                        || a.urls != b.urls || a.token != b.token
                })
            )
        }) || (previous.is_none() && !env.accounts.list.is_empty());
        if accounts_changed {
            // Series visibility and episode progress belong to the signed-in
            // user. Leave outstanding workers writing into the old caches.
            self.schedule.caches = Arc::new(ScheduleCaches {
                anilist: Arc::clone(&env.caches.anilist),
                ..Default::default()
            });
            env.caches = Arc::clone(&self.schedule.caches);
        }
        let key = env.key();
        let window_start = data::window(today);
        let mut toasts: Vec<String> = Vec::new();
        {
            let b = &mut self.schedule;
            if !b.initialized
                || b.flow_address != address
                || accounts_changed
                || b.configured != configured
            {
                b.initialized = true;
                b.kept_checked = false;
                b.kept_load = None;
                b.flow_address = address.clone();
                b.configured = configured;
                b.window_start = window_start;
                b.start = window_start;
                b.replace_snapshot(None);
                b.load = None;
                b.next = 0.0;
                b.force = false;
                b.kept_at = None;
                b.kept_failed = false;
                b.requests = None;
                b.requests_error = None;
                b.requests_load = None;
                b.requests_dirty = false;
                b.series_search = None;
                b.series_request = None;
                b.decide = None;
                b.request = None;
                b.resolve = None;
                b.busy.clear();
                b.requested.clear();
                b.req_busy.clear();
                b.jumped = false;
                b.pending_jump = false;
                b.posters.clear();
                b.chooser = None;
                b.menu = None;
                b.filter_picked = false;
                b.filter = Filter::All;
                changed = true;
            }
            if b.window_start != window_start {
                b.window_start = window_start;
                b.next = 0.0;
                changed = true;
            }
        }
        let kept_ready = self
            .schedule
            .kept_load
            .as_ref()
            .and_then(|(saved_key, rx)| match rx.try_recv() {
                Ok(kept) => Some((saved_key.clone(), kept)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some((saved_key.clone(), None)),
            });
        if let Some((saved_key, kept)) = kept_ready {
            self.schedule.kept_load = None;
            if saved_key == key
                && self.schedule.snapshot.is_none()
                && let Some(kept) = kept
            {
                self.schedule_show_snapshot(kept.snapshot, Some(kept.saved_at), tx);
                changed = true;
            }
        }
        if !self.schedule.kept_checked {
            self.schedule.kept_checked = true;
            if self.schedule.snapshot.is_none() {
                let dir = self
                    .schedule
                    .cache_dir
                    .clone()
                    .unwrap_or_else(schedule_cache_dir);
                let read_key = key.clone();
                let reader = self.schedule.kept_reader.clone();
                let rx = worker_job(Some(wake.clone()), move || match reader {
                    Some(read) => read(&dir, &read_key),
                    None => store::read_kept(&dir, &read_key),
                });
                self.schedule.kept_load = Some((key.clone(), rx));
                changed = true;
            }
        }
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
        let resolve_done = self.schedule.resolve.as_ref().and_then(|j| {
            match j.rx.try_recv() {
                Ok(r) => Some((j.key.clone(), j.mode, r)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some((
                    j.key.clone(),
                    j.mode,
                    Err(data::ResolveError {
                        message: "Schedule worker stopped. Try again.".into(),
                        expired_server: None,
                    }),
                )),
            }
        });
        if let Some((key, mode, result)) = resolve_done {
            self.schedule.resolve = None;
            self.schedule.busy.remove(&key);
            match result {
                Ok(item) => match mode {
                    ActionMode::PlayOrPutUp => {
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
                    ActionMode::Queue | ActionMode::PlayNext => {
                        if let Err(e) = self.add_jellyfin_to_queue_at(
                            &item,
                            mode == ActionMode::PlayNext,
                            now,
                        ) {
                            self.show_toast_at(now, e);
                        }
                    }
                    ActionMode::Request => {}
                },
                Err(e) => {
                    if let Some(sid) = e.expired_server {
                        self.mark_account_expired(&sid);
                    }
                    self.show_toast_at(now, e.message);
                }
            }
            changed = true;
        }
        if let Some((key, title, result)) = self.schedule.request.as_ref().and_then(|(k, t, rx)| {
            Some((k.clone(), t.clone(), ready(rx)?))
        }) {
            self.schedule.request = None;
            self.schedule.busy.remove(&key);
            match result {
                Ok(()) => {
                    self.schedule.requested.insert(key);
                    self.schedule.requests_dirty = true;
                    toasts.push(title);
                }
                Err(e) => {
                    if e == "Already requested" {
                        self.schedule.requested.insert(key);
                    }
                    toasts.push(e);
                }
            }
            changed = true;
        }
        if let Some((key, title, result)) = self
            .schedule
            .series_search
            .as_ref()
            .and_then(|(i, t, rx)| Some((i.clone(), t.clone(), ready(rx)?)))
        {
            self.schedule.series_search = None;
            match result {
                Ok((Some(hit), _)) => {
                    let wake2 = wake.clone();
                    self.schedule.busy.insert(key.clone());
                    let anidb = hit.anidb_id;
                    let toast = format!("Requested {}", hit.title);
                    let env2 = env.clone();
                    self.schedule.series_request = Some((
                        key,
                        toast,
                        worker_job(Some(wake2), move || {
                            let client = env2.flow_client();
                            client
                                .request_series(anidb)
                                .map(|_| ())
                                .map_err(|e| e.friendly())
                        }),
                    ));
                }
                Ok((None, hits)) => {
                    self.schedule.busy.remove(&key);
                    self.schedule.chooser = Some(Chooser {
                        key,
                        title,
                        hits,
                    });
                }
                Err(e) => {
                    self.schedule.busy.remove(&key);
                    toasts.push(e);
                }
            }
            changed = true;
        }
        if let Some((key, toast, result)) = self
            .schedule
            .series_request
            .as_ref()
            .and_then(|(k, t, rx)| Some((k.clone(), t.clone(), ready(rx)?)))
        {
            self.schedule.series_request = None;
            self.schedule.busy.remove(&key);
            match result {
                Ok(()) => {
                    self.schedule.requested.insert(key);
                    self.schedule.requests_dirty = true;
                    toasts.push(toast);
                }
                Err(e) => {
                    if e == "Already requested" {
                        self.schedule.requested.insert(key);
                    }
                    toasts.push(e);
                }
            }
            changed = true;
        }
        if let Some((id, approve, title, result)) = self
            .schedule
            .decide
            .as_ref()
            .and_then(|(id, ap, t, rx)| Some((*id, *ap, t.clone(), ready(rx)?)))
        {
            self.schedule.decide = None;
            self.schedule.req_busy.remove(&id);
            match result {
                Ok(()) => toasts.push(if approve {
                    format!("Retrying {title}")
                } else {
                    format!("Declined {title}")
                }),
                Err(e) => toasts.push(e),
            }
            self.schedule.requests_dirty = true;
            changed = true;
        }
        if let Some(result) = self
            .schedule
            .requests_load
            .as_ref()
            .and_then(ready)
        {
            self.schedule.requests_load = None;
            match result {
                Ok(list) => {
                    self.schedule.requests = Some(list);
                    self.schedule.requests_error = None;
                }
                Err(e) => self.schedule.requests_error = Some(e),
            }
            changed = true;
        }
        if let Some(result) = self.schedule.load.as_ref().and_then(ready) {
            self.schedule.load = None;
            self.schedule.next = now + REFRESH_SECS;
            let snap = match result {
                Ok(snap) => snap,
                Err(e) => Snapshot {
                    from: self.schedule.window_start,
                    to: self.schedule.window_start + Days::new(28),
                    entries: Vec::new(),
                    ani_list_error: Some(e),
                    ani_list_stale_since: None,
                    anime_flow_error: None,
                    anime_flow_exception: None,
                    me: None,
                },
            };
            if self.schedule.kept_at.is_some()
                && snap.ani_list_error.is_some()
                && snap.entries.is_empty()
            {
                self.schedule.kept_failed = true;
            } else {
                let has_me = snap.me.is_some();
                self.schedule_show_snapshot(snap, None, tx);
                let b = &mut self.schedule;
                b.requests_dirty = has_me;
                if !has_me {
                    b.requests = None;
                    b.requests_error = None;
                    b.requests_load = None;
                }
            }
            changed = true;
        }
        if self.schedule.requests_dirty {
            self.schedule.requests_dirty = false;
            let me = self
                .schedule
                .snapshot
                .as_ref()
                .and_then(|s| s.me.clone());
            if configured && me.is_some() {
                let wake2 = wake.clone();
                let all = me.as_ref().is_some_and(Me::can_manage);
                let env2 = env.clone();
                self.schedule.requests_load = Some(worker_job(Some(wake2), move || {
                    let client = env2.flow_client();
                    client.requests(all).map(RequestList::new).map_err(|e| e.friendly())
                }));
                changed = true;
            } else {
                self.schedule.requests = None;
                self.schedule.requests_error = None;
            }
        }
        if self.schedule.load.is_none() && now >= self.schedule.next {
            let start = self.schedule.window_start;
            let force = std::mem::take(&mut self.schedule.force);
            let wall = Utc::now();
            let req = LoadRequest {
                start,
                now: wall,
                now_secs: wall.timestamp() as f64,
                cache_dir: Some(
                    self.schedule
                        .cache_dir
                        .clone()
                        .unwrap_or_else(schedule_cache_dir),
                ),
                anilist_url: self
                    .schedule
                    .anilist_url
                    .clone()
                    .unwrap_or_else(|| ANILIST.to_owned()),
                accounts: env.accounts.list.clone(),
                default_server_id: env.accounts.default_server.clone(),
                flow_address: env.address.clone(),
                flow_explicit_server: env.explicit.clone(),
                force,
                keep: true,
                caches: Arc::clone(&env.caches),
                delay_anilist: None,
                delay_flow: None,
            };
            let wake2 = wake.clone();
            self.schedule.load = Some(worker_job(Some(wake2), move || data::load_deferred(req)));
            changed = true;
        }
        for msg in toasts {
            self.show_toast_at(now, msg);
            changed = true;
        }
        if self.poll_schedule_jump(tx) {
            changed = true;
        }
        if let (Some(_), Some(service)) =
            (&self.schedule.snapshot, &self.jellyfin_service)
        {
            let cell = {
                let c = self.scroll_cell("schedule-board");
                *c.lock().unwrap_or_else(|e| e.into_inner())
            };
            let cols = if self.schedule.wrap {
                wrap_visible_columns(self, cell)
            } else {
                visible_columns(cell, BOARD_COLUMNS)
            };
            let now_ms = crate::sync::now_ms();
            let poster_box = if self.schedule.compact {
                crate::state::library::ImageBox::new(view::COMPACT_POSTER_W, view::COMPACT_POSTER_H)
            } else {
                crate::state::library::ImageBox::new(view::NORMAL_POSTER_W, view::NORMAL_POSTER_H)
            };
            let mut wanted: Vec<String> = Vec::new();
            let slots = 6usize.saturating_sub(self.image_inflight.len());
            for e in cols.flat_map(|i| self.schedule_poster_entries(i, cell)) {
                if wanted.len() == slots { break; }
                let Some(url) = &e.airing.cover else { continue };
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
                if (self.schedule.posters.contains(url) && !self.image_failed_at.contains_key(url))
                    || wanted.contains(url)
                {
                    continue;
                }
                wanted.push(url.clone());
            }
            let b = &mut self.schedule;
            for url in wanted {
                if self.image_failed_at.contains_key(&url) {
                    b.posters.remove(&url);
                }
                if !b.posters.insert(url.clone()) {
                    continue;
                }
                self.jf_image_gen += 1;
                self.image_inflight
                    .insert(self.jf_image_gen, (url.clone(), poster_box));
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
            ActionMode::PlayOrPutUp | ActionMode::Queue | ActionMode::PlayNext => {
                let busy_key = format!("play:{key}");
                if self.schedule.demo {
                    match mode {
                        ActionMode::PlayOrPutUp => {
                            if entry.jellyfin_series_id.is_some() {
                                self.show_toast_at(now, "Demo: playing episode");
                            } else {
                                self.show_toast_at(now, "This episode is not on Jellyfin yet");
                            }
                        }
                        _ => self.show_toast_at(now, "Demo: added to Up next"),
                    }
                    return;
                }
                let (_, hint) = self.schedule_action_for(&entry);
                if hint.is_some() {
                    return;
                }
                let Some(wake) = self.waker.clone() else { return };
                let b = &mut self.schedule;
                if b.resolve.is_some() || b.busy.contains(&busy_key) {
                    return;
                }
                b.busy.insert(busy_key.clone());
                let env = self.schedule_env();
                let flow_token = env.flow_token();
                let base = env.base();
                let rx = worker_job(Some(wake), move || {
                    let flow = env.flow_client();
                    data::resolve_jellyfin_episode(
                        &env.accounts.list,
                        env.accounts.default_server.as_deref(),
                        &base,
                        flow_token.as_deref(),
                        Some(&flow),
                        &entry,
                    )
                });
                self.schedule.resolve = Some(ResolveJob {
                    key: busy_key,
                    mode,
                    rx,
                });
                return;
            }
            ActionMode::Request => {
                let kind = self.schedule_action_for(&entry).0;
                if kind == CardAction::RequestSeries {
                    if self.schedule.demo {
                        self.schedule.requested.insert(key);
                        self.show_toast_at(now, format!("Requested {}", entry.airing.title));
                        return;
                    }
                    let Some(wake) = self.waker.clone() else { return };
                    let b = &mut self.schedule;
                    if b.busy.contains(&key) || b.series_search.is_some()
                        || b.series_request.is_some() || b.chooser.is_some()
                    {
                        return;
                    }
                    b.busy.insert(key.clone());
                    let env = self.schedule_env();
                    let airing = entry.airing.clone();
                    let rx = worker_job(Some(wake), move || {
                        let client = env.flow_client();
                        data::find_on_anidb(&client, &airing).map_err(|e| e.friendly())
                    });
                    self.schedule.series_search =
                        Some((key, entry.airing.title.clone(), rx));
                } else if kind == CardAction::Request {
                    if self.schedule.demo {
                        self.schedule.requested.insert(key);
                        self.show_toast_at(
                            now,
                            format!("Requested {}, episode {}", entry.airing.title, entry.airing.episode),
                        );
                        return;
                    }
                    let Some(wake) = self.waker.clone() else { return };
                    let b = &mut self.schedule;
                    if b.request.is_some()
                        || b.busy.contains(&key)
                        || b.requested.contains(&key)
                    {
                        return;
                    }
                    let Some(series_id) = entry.series_id else {
                        return;
                    };
                    b.busy.insert(key.clone());
                    let toast = format!(
                        "Requested {}, episode {}",
                        entry.airing.title, entry.airing.episode
                    );
                    let env = self.schedule_env();
                    let entry2 = entry.clone();
                    let rx = worker_job(Some(wake), move || {
                        let client = env.flow_client();
                        let (season, episode) = data::flow_numbering(Some(&client), &entry2)
                            .map_err(|e| e.friendly())?;
                        client
                            .request_episode(series_id, season, episode)
                            .map(|_| ())
                            .map_err(|e| e.friendly())
                    });
                    self.schedule.request = Some((key, toast, rx));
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
            let title = self.schedule.request_rows().iter()
                .find(|r| r.id == id)
                .map(|r| r.title.clone())
                .unwrap_or_default();
            self.schedule.requests = self.schedule.requests.take().map(|list| {
                let mut rows = list.rows;
                for r in rows.iter_mut().filter(|r| r.id == id) {
                    r.status = if approve { "approved" } else { "rejected" }.into();
                }
                RequestList::new(rows)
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
        let Some(wake) = self.waker.clone() else { return };
        let b = &mut self.schedule;
        if b.req_busy.contains(&id) || b.decide.is_some() {
            return;
        }
        let title = b
            .request_rows()
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.title.clone())
            .unwrap_or_default();
        b.req_busy.insert(id);
        let env = self.schedule_env();
        let rx = worker_job(Some(wake), move || {
            let client = env.flow_client();
            let result = if approve {
                client.approve(id)
            } else {
                client.reject(id, None)
            };
            result.map(|_| ()).map_err(|e| e.friendly())
        });
        self.schedule.decide = Some((id, approve, title, rx));
    }

    pub(crate) fn schedule_choose_hit(&mut self, anidb_id: i64, title: String) {
        if self.schedule.series_request.is_some() {
            return;
        }
        let Some(chooser) = self.schedule.chooser.take() else {
            return;
        };
        let key = chooser.key;
        if self.schedule.demo {
            self.schedule.requested.insert(key);
            return;
        }
        let Some(wake) = self.waker.clone() else { return };
        self.schedule.busy.insert(key.clone());
        let toast = format!("Requested {title}");
        let env = self.schedule_env();
        let rx = worker_job(Some(wake), move || {
            let client = env.flow_client();
            client
                .request_series(anidb_id)
                .map(|_| ())
                .map_err(|e| e.friendly())
        });
        self.schedule.series_request = Some((key, toast, rx));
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

pub fn demo(s: &mut State) {
    s.tab = ShellTab::Schedule;
    let mut b = Board::default();
    let today = Local::now().date_naive();
    let start = data::window(today);
    b.start = start;
    b.window_start = start;
    let mut entries = Vec::new();
    let mut push = |title: &str,
                    ep: i64,
                    time: DateTime<Local>,
                    kind: StatusKind,
                    tracked: bool,
                    jf: Option<&str>,
                    progress: Option<f64>,
                    reason: Option<&str>,
                    color: &str| {
        let id = entries.len() as i64 + 1;
        let entry = Entry {
            airing: Airing {
                anilist_id: id,
                title: title.to_owned(),
                title_romaji: format!("{title} Romaji"),
                title_native: String::new(),
                synonyms: Vec::new(),
                id_mal: None,
                episode: ep,
                time: time.with_timezone(&Utc),
                cover: None,
                banner: None,
                color: Some(color.to_owned()),
                popularity: 20_000 + id as u64,
            },
            kind,
            progress,
            reason: reason.map(str::to_owned),
            last_searched: if kind == StatusKind::Missing {
                Some((Local::now() - chrono::Duration::minutes(12 * id)).with_timezone(&Utc))
            } else {
                None
            },
            tracked,
            series_id: if tracked { Some(id) } else { None },
            season: Some(1),
            jellyfin_episode: Some(ep),
            jellyfin_series_id: jf.map(str::to_owned),
            jellyfin_server_id: None,
            number_guessed: false,
            watch: None,
        };
        entries.push(entry);
    };
    let now = Local::now();
    push(
        "The Midnight Observatory",
        7,
        demo_time(today, 9, 30),
        StatusKind::Available,
        true,
        Some("demo-1"),
        None,
        None,
        "#3f51b5",
    );
    push(
        "Letters from the Sea",
        3,
        demo_time(today, 11, 15),
        StatusKind::Downloading,
        true,
        Some("demo-2"),
        Some(0.65),
        None,
        "#00897b",
    );
    push(
        "Salt and Stardust",
        12,
        demo_time(today, 14, 5),
        StatusKind::Missing,
        true,
        Some("demo-3"),
        None,
        None,
        "#8e24aa",
    );
    push(
        "Blue Harbour",
        4,
        demo_time(today, 15, 25),
        StatusKind::Missing,
        true,
        Some("demo-4"),
        None,
        None,
        "#5c6bc0",
    );
    push(
        "The Last Violin",
        1,
        now + chrono::Duration::minutes(128),
        StatusKind::Upcoming,
        true,
        Some("demo-5"),
        None,
        None,
        "#ef6c00",
    );
    let tomorrow = today + Days::new(1);
    push(
        "Moonlit Station",
        2,
        demo_time(tomorrow, 10, 0),
        StatusKind::Unmonitored,
        true,
        Some("demo-6"),
        None,
        None,
        "#6d4c41",
    );
    push(
        "City of Clouds",
        1,
        demo_time(tomorrow, 12, 30),
        StatusKind::NotTracked,
        false,
        None,
        None,
        None,
        "#3949ab",
    );
    push(
        "Paper Wings",
        5,
        demo_time(tomorrow, 16, 0),
        StatusKind::Failed,
        true,
        Some("demo-8"),
        None,
        Some("no release"),
        "#c62828",
    );
    let day2 = today + Days::new(2);
    push(
        "October Train",
        9,
        demo_time(day2, 9, 0),
        StatusKind::InLibrary,
        false,
        Some("demo-9"),
        None,
        None,
        "#2e7d32",
    );
    push(
        "Summer Garden",
        6,
        demo_time(day2, 13, 45),
        StatusKind::NotOnJellyfin,
        false,
        Some("demo-10"),
        None,
        None,
        "#ad1457",
    );
    push(
        "The Lighthouse",
        2,
        demo_time(day2, 18, 20),
        StatusKind::Available,
        true,
        Some("demo-11"),
        None,
        None,
        "#00695c",
    );
    push(
        "Silver Rain",
        1,
        demo_time(day2, 21, 0),
        StatusKind::NotTracked,
        false,
        None,
        None,
        None,
        "#4527a0",
    );
    entries[0].watch = Some(EpisodeWatch::new(true, 0.0));
    entries[8].watch = Some(EpisodeWatch::new(false, 0.4));
    entries[10].watch = Some(EpisodeWatch::new(true, 0.0));
    entries[2].reason = Some("2 release(s) found, rejected: low quality".into());
    let me = Me {
        user_id: "u1".into(),
        name: "Foxy".into(),
        scopes: vec!["view".into(), "request".into(), "manage".into()],
    };
    b.replace_snapshot(Some(Snapshot {
        from: start,
        to: start + Days::new(28),
        entries,
        ani_list_error: None,
        ani_list_stale_since: None,
        anime_flow_error: None,
        anime_flow_exception: None,
        me: Some(me),
    }));
    b.filter = Filter::Jellyfin;
    b.requests = Some(RequestList::new(vec![
        Request {
            id: 1,
            kind: "episode".into(),
            status: "failed".into(),
            title: "Moonlit Station".into(),
            anidb_id: None,
            series_id: Some(6),
            season: Some(1),
            episode: Some(2),
            reason: Some("no release".into()),
            created_at: None,
            updated_at: None,
            user_id: None,
            user_name: Some("Alice".into()),
        },
        Request {
            id: 2,
            kind: "season".into(),
            status: "searching".into(),
            title: "Blue Harbour".into(),
            anidb_id: None,
            series_id: Some(4),
            season: Some(2),
            episode: None,
            reason: None,
            created_at: None,
            updated_at: None,
            user_id: None,
            user_name: Some("Bob".into()),
        },
    ]));
    b.demo = true;
    b.configured = true;
    s.schedule = b;
}

fn demo_time(day: NaiveDate, hour: u32, minute: u32) -> DateTime<Local> {
    Local
        .from_local_datetime(
            &day.and_hms_opt(hour, minute, 0)
                .expect("valid demo time"),
        )
        .earliest()
        .unwrap_or_else(Local::now)
}
