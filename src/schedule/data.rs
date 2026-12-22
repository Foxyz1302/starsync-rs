//! Schedule data (`schedule_model.dart`): AniList airings merged with
//! AnimeFlow statuses and the app's own Jellyfin matches. Pure matching
//! plus the worker entry [`load`]; kept-snapshot storage lives in
//! `store.rs`.

use chrono::{DateTime, Datelike, Days, Local, NaiveDate, TimeZone, Utc};
use starsync_core::JellyfinRef;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use super::{
    anilist::{Airing, AniListCache, AniListClient, ANILIST},
    animeflow::{
        Episode, EpisodeStatus, LibraryItem, ScheduleItem, Series, jellyfin_account_for,
    },
    jellyfin_match::{
        confirm_on_jellyfin, direct_series_keys, jellyfin_episodes_key, match_direct,
        needs_jellyfin_lookup, same_air_day, DirectMatch, JellyfinEpisodeRef,
        JellyfinSeriesInfo, JellyfinSeriesMatcher, SeriesIndex,
    },
    store,
};

pub use super::animeflow::{
    AccountInfo, FlowCache, FlowClient, FlowError, FlowErrorCode, Me, Request, SearchHit,
};
pub use super::jellyfin_match::EpisodeWatch;

pub type Result<T> = std::result::Result<T, String>;

pub const LIMIT_BODY: u64 = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusKind {
    Available,
    Downloading,
    Upcoming,
    Missing,
    Failed,
    Unmonitored,
    NotTracked,
    InLibrary,
    NotOnJellyfin,
    Aired,
}

impl StatusKind {
    /// Dart `ScheduleStatus.name` (the kept-store wire spelling).
    pub fn as_name(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Downloading => "downloading",
            Self::Upcoming => "upcoming",
            Self::Missing => "missing",
            Self::Failed => "failed",
            Self::Unmonitored => "unmonitored",
            Self::NotTracked => "notTracked",
            Self::InLibrary => "inLibrary",
            Self::NotOnJellyfin => "notOnJellyfin",
            Self::Aired => "aired",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Some(match s {
            "available" => Self::Available,
            "downloading" => Self::Downloading,
            "upcoming" => Self::Upcoming,
            "missing" => Self::Missing,
            "failed" => Self::Failed,
            "unmonitored" => Self::Unmonitored,
            "notTracked" => Self::NotTracked,
            "inLibrary" => Self::InLibrary,
            "notOnJellyfin" => Self::NotOnJellyfin,
            "aired" => Self::Aired,
            _ => return None,
        })
    }
}

/// One airing with what AnimeFlow and Jellyfin know about it
/// (Dart `ScheduleEntry`).
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub airing: Airing,
    pub kind: StatusKind,
    /// 0..1 while downloading.
    pub progress: Option<f64>,
    /// Why it failed, or (missing) why the releases found were rejected.
    pub reason: Option<String>,
    /// AnimeFlow's last search for it (missing).
    pub last_searched: Option<DateTime<Utc>>,
    /// AnimeFlow tracks the series.
    pub tracked: bool,
    /// AnimeFlow's series id (requests).
    pub series_id: Option<i64>,
    /// The AnimeFlow season of the matched episode (requests); untracked
    /// on Jellyfin: the TVDB season of the AniList entry.
    pub season: Option<i64>,
    /// The TVDB episode number in `season`.
    pub jellyfin_episode: Option<i64>,
    /// Play target once available.
    pub jellyfin_series_id: Option<String>,
    /// The linked server [jellyfin_series_id] is on; null: the account
    /// AnimeFlow uses (else the default one).
    pub jellyfin_server_id: Option<String>,
    /// [season] and [jellyfin_episode] are a guess (not anchored).
    pub number_guessed: bool,
    /// This user's progress on the Jellyfin episode.
    pub watch: Option<EpisodeWatch>,
}

impl Entry {
    pub fn on_jellyfin(&self) -> bool {
        self.jellyfin_series_id.is_some()
    }

    pub fn jellyfin_key(&self) -> Option<String> {
        self.jellyfin_series_id
            .as_deref()
            .map(|id| jellyfin_episodes_key(self.jellyfin_server_id.as_deref(), id))
    }

    /// Dart `_key`: tracked episodes by AniList id + episode, untracked
    /// series by AniList id.
    pub fn request_key(&self) -> String {
        if self.tracked {
            format!("{}#{}", self.airing.anilist_id, self.airing.episode)
        } else {
            format!("series:{}", self.airing.anilist_id)
        }
    }

    pub fn copy_with(
        &self,
        kind: Option<StatusKind>,
        watch: Option<EpisodeWatch>,
    ) -> Self {
        let mut out = self.clone();
        if let Some(kind) = kind {
            out.kind = kind;
        }
        if let Some(watch) = watch {
            out.watch = Some(watch);
        }
        out
    }
}

/// Without AnimeFlow (and no Jellyfin match): future airings are
/// upcoming, past ones aired.
pub fn untracked_entry(a: Airing, now: DateTime<Utc>) -> Entry {
    Entry {
        kind: if a.time > now {
            StatusKind::Upcoming
        } else {
            StatusKind::Aired
        },
        airing: a,
        progress: None,
        reason: None,
        last_searched: None,
        tracked: false,
        series_id: None,
        season: None,
        jellyfin_episode: None,
        jellyfin_series_id: None,
        jellyfin_server_id: None,
        number_guessed: false,
        watch: None,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub from: NaiveDate,
    pub to: NaiveDate,
    /// Sorted by air time.
    pub entries: Vec<Entry>,
    /// AniList failed and nothing was cached.
    pub ani_list_error: Option<String>,
    /// AniList failed; entries come from the cache fetched then.
    pub ani_list_stale_since: Option<DateTime<Local>>,
    /// AnimeFlow is unreachable or refuses an account on its own domain.
    pub anime_flow_error: Option<String>,
    pub anime_flow_exception: Option<FlowError>,
    /// Who we are on AnimeFlow (null when it failed or is not offered).
    pub me: Option<Me>,
}

impl Snapshot {
    pub fn has_anime_flow(&self) -> bool {
        self.me.is_some()
    }
}

#[derive(Default)]
pub struct EpisodeMemo {
    entries: HashMap<(String, String), (f64, Vec<JellyfinEpisodeRef>)>,
}

impl EpisodeMemo {
    const TTL: f64 = 180.0;

    fn get(&self, server_id: &str, series_id: &str, now: f64) -> Option<Vec<JellyfinEpisodeRef>> {
        let (at, eps) = self
            .entries
            .get(&(server_id.to_owned(), series_id.to_owned()))?;
        (now - *at < Self::TTL).then(|| eps.clone())
    }

    fn put(
        &mut self,
        server_id: &str,
        series_id: &str,
        now: f64,
        eps: Vec<JellyfinEpisodeRef>,
    ) {
        self.entries
            .insert((server_id.to_owned(), series_id.to_owned()), (now, eps));
    }
}

pub struct ScheduleCaches {
    pub anilist: Arc<Mutex<AniListCache>>,
    pub series: Mutex<SeriesIndex>,
    pub episodes: Mutex<EpisodeMemo>,
    pub flow: Arc<Mutex<FlowCache>>,
}

impl Default for ScheduleCaches {
    fn default() -> Self {
        Self {
            anilist: Arc::new(Mutex::new(AniListCache::default())),
            series: Mutex::new(SeriesIndex::default()),
            episodes: Mutex::new(EpisodeMemo::default()),
            flow: Arc::new(Mutex::new(FlowCache::default())),
        }
    }
}

pub const REFRESH_SECS: f64 = 60.0;

pub fn window(today: NaiveDate) -> NaiveDate {
    today - Days::new(7 + today.weekday().num_days_from_monday() as u64)
}

pub fn default_window(now: DateTime<Local>) -> (NaiveDate, NaiveDate) {
    let today = now.date_naive();
    let from = window(today);
    (from, from + Days::new(28))
}

fn local_midnight(day: NaiveDate) -> Option<DateTime<Local>> {
    (0..24).find_map(|hour| {
        Local
            .from_local_datetime(&day.and_hms_opt(hour, 0, 0)?)
            .earliest()
    })
}

pub struct LoadRequest {
    pub start: NaiveDate,
    pub now: DateTime<Utc>,
    pub now_secs: f64,
    pub cache_dir: Option<PathBuf>,
    pub anilist_url: String,
    pub accounts: Vec<AccountInfo>,
    pub default_server_id: Option<String>,
    pub flow_address: String,
    pub flow_explicit_server: Option<String>,
    pub force: bool,
    pub keep: bool,
    pub caches: Arc<ScheduleCaches>,
    pub delay_anilist: Option<Arc<dyn Fn(Duration) + Send + Sync>>,
    pub delay_flow: Option<Arc<dyn Fn(Duration) + Send + Sync>>,
}

impl LoadRequest {
    pub fn new(start: NaiveDate, caches: Arc<ScheduleCaches>) -> Self {
        let now = Utc::now();
        Self {
            start,
            now,
            now_secs: now.timestamp() as f64,
            cache_dir: None,
            anilist_url: ANILIST.to_owned(),
            accounts: Vec::new(),
            default_server_id: None,
            flow_address: String::new(),
            flow_explicit_server: None,
            force: false,
            keep: true,
            caches,
            delay_anilist: None,
            delay_flow: None,
        }
    }
}

const JELLYFIN_LOOKUP_THREADS: usize = 6;
const JELLYFIN_SERIES_THREADS: usize = 4;

fn run_parallel<T, R, F>(items: Vec<T>, limit: usize, f: F) -> Vec<R>
where
    T: Send,
    R: Send,
    F: Fn(T) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let total = items.len();
    let queue = Mutex::new(items.into_iter().enumerate().collect::<VecDeque<_>>());
    let results = Mutex::new((0..total).map(|_| None).collect::<Vec<Option<R>>>());
    let workers = limit.max(1).min(total);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let next = {
                    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                    q.pop_front()
                };
                let Some((index, item)) = next else { break };
                let value = f(item);
                results.lock().unwrap_or_else(|e| e.into_inner())[index] = Some(value);
            });
        }
    });
    results
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .flatten()
        .collect()
}

struct FlowLoad {
    me: Option<Me>,
    scheduled: Vec<ScheduleItem>,
    tracked_series: Vec<Series>,
    library_series: Vec<LibraryItem>,
    error: Option<FlowError>,
    off: bool,
    token: Option<String>,
}

impl FlowLoad {
    fn empty(off: bool) -> Self {
        Self {
            me: None,
            scheduled: Vec::new(),
            tracked_series: Vec::new(),
            library_series: Vec::new(),
            error: None,
            off,
            token: None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn load_flow(
    address: String,
    accounts: Vec<AccountInfo>,
    explicit_server: Option<String>,
    force: bool,
    now_secs: f64,
    from_dt: DateTime<Utc>,
    to_dt: DateTime<Utc>,
    delay: Arc<dyn Fn(Duration) + Send + Sync>,
    caches: Arc<ScheduleCaches>,
) -> FlowLoad {
    let mut out = FlowLoad::empty(true);
    let base = address.trim().trim_end_matches('/');
    if base.is_empty() {
        return out;
    }
    let client = FlowClient::from_accounts(
        &address,
        &accounts,
        explicit_server.as_deref(),
        Arc::clone(&caches.flow),
    )
    .with_clock(Arc::new(move || now_secs), delay);
    if force {
        client.clear_cache();
    }
    let me = match client.me(false) {
        Ok(me) => me,
        Err(err) => {
            let off = not_ours(&client, &err);
            out.off = off;
            if !off {
                out.error = Some(err);
            }
            out.token = client.current_token();
            return out;
        }
    };
    let (sched, series, library) = std::thread::scope(|scope| {
        let sched = scope.spawn(|| client.schedule(from_dt, to_dt));
        let series = scope.spawn(|| client.series());
        let library = scope.spawn(|| client.library());
        let failed = || FlowError::new(0, FlowErrorCode::Unknown, "AnimeFlow worker failed");
        (
            sched.join().unwrap_or_else(|_| Err(failed())),
            series.join().unwrap_or_else(|_| Err(failed())),
            library.join().unwrap_or_else(|_| Ok(Vec::new())),
        )
    });
    match (sched, series) {
        (Ok(window), Ok(series)) => {
            out.scheduled = window.items;
            out.tracked_series = series;
            out.library_series = library.unwrap_or_default();
            out.me = Some(me);
        }
        (Err(err), _) => {
            out.off = false;
            out.error = Some(err);
        }
        (Ok(_), Err(err)) => {
            out.off = false;
            out.error = Some(err);
        }
    }
    out.token = client.current_token();
    out
}

fn walk_series_servers(
    ids: &[String],
    accounts: &[AccountInfo],
) -> Vec<(String, Option<Vec<JellyfinSeriesInfo>>)> {
    let jobs: Vec<(String, Option<AccountInfo>)> = ids
        .iter()
        .map(|id| {
            let account = accounts.iter().find(|a| &a.server_id == id).cloned();
            (id.clone(), account)
        })
        .collect();
    run_parallel(jobs, JELLYFIN_SERIES_THREADS, |(id, account)| {
        let result = account.and_then(|account| {
            if account.base_url().is_empty() {
                return None;
            }
            let client = crate::jellyfin::client::JellyfinClient::with_auth(
                account.base_url(),
                account.client_info.clone(),
                Some(account.token.clone()),
                Some(account.user_id.clone()),
                Duration::from_secs(10),
            );
            let items = client.all_series().ok()?;
            Some(
                items
                    .iter()
                    .map(|i| JellyfinSeriesInfo::from_item(&id, i))
                    .collect(),
            )
        });
        (id, result)
    })
}

fn load_series_index(
    servers: Vec<String>,
    accounts: Vec<AccountInfo>,
    force: bool,
    now_secs: f64,
    caches: Arc<ScheduleCaches>,
) -> Vec<JellyfinSeriesInfo> {
    let (wait_ids, refresh_ids) = {
        let index = caches.series.lock().unwrap_or_else(|e| e.into_inner());
        index.due_split(&servers, now_secs, force)
    };
    if !wait_ids.is_empty() {
        let results = walk_series_servers(&wait_ids, &accounts);
        let mut index = caches.series.lock().unwrap_or_else(|e| e.into_inner());
        for (id, result) in results {
            index.record(&id, now_secs, result);
        }
    }
    if !refresh_ids.is_empty() {
        let bg_accounts = accounts.clone();
        let bg_caches = Arc::clone(&caches);
        let _ = std::thread::Builder::new()
            .name("starsync-schedule-series".into())
            .spawn(move || {
                let results = walk_series_servers(&refresh_ids, &bg_accounts);
                let mut index = bg_caches.series.lock().unwrap_or_else(|e| e.into_inner());
                for (id, result) in results {
                    index.record(&id, now_secs, result);
                }
            });
    }
    let index = caches.series.lock().unwrap_or_else(|e| e.into_inner());
    index.combined(&servers)
}

struct KeepMeta {
    dir: PathBuf,
    key: String,
    saved_at: DateTime<Local>,
}

pub fn load(req: LoadRequest) -> Result<Snapshot> {
    let (snap, keep) = load_core(req)?;
    if let Some(keep) = keep {
        store::write_kept(&keep.dir, &keep.key, &snap, keep.saved_at);
    }
    Ok(snap)
}

pub fn load_deferred(req: LoadRequest) -> Result<Snapshot> {
    let (snap, keep) = load_core(req)?;
    if let Some(keep) = keep {
        let snapshot = snap.clone();
        let _ = std::thread::Builder::new()
            .name("starsync-schedule-keep".into())
            .spawn(move || {
                store::write_kept(&keep.dir, &keep.key, &snapshot, keep.saved_at);
            });
    }
    Ok(snap)
}

fn load_core(req: LoadRequest) -> Result<(Snapshot, Option<KeepMeta>)> {
    let caches = Arc::clone(&req.caches);
    if req.force {
        // Refresh watch progress for both direct and AnimeFlow matches.
        // Keep memoizing within this load and subsequent automatic polls.
        caches.episodes.lock().unwrap_or_else(|e| e.into_inner()).entries.clear();
    }
    let start = req.start;
    let end = start + Days::new(28);
    let from_dt = local_midnight(start).ok_or("Could not load AniList. Try refreshing.")?;
    let to_dt = local_midnight(end).ok_or("Could not load AniList. Try refreshing.")?;
    let from_secs = from_dt.timestamp();
    let to_secs = to_dt.timestamp();
    let now_secs = req.now_secs;
    let anilist_clock = Arc::new(move || now_secs);
    let anilist = AniListClient::new(
        req.anilist_url.clone(),
        req.cache_dir.clone(),
        Arc::clone(&caches.anilist),
    )
    .with_clock(
        anilist_clock,
        req.delay_anilist
            .clone()
            .unwrap_or_else(|| Arc::new(|d| std::thread::sleep(d))),
    );
    let address = req.flow_address.trim().to_owned();
    let base = address.trim_end_matches('/').to_owned();
    let configured = !base.is_empty();
    let preferred_token = if configured {
        caches
            .flow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_token_for(&base)
    } else {
        None
    };
    let preferred = jellyfin_account_for(
        &req.accounts,
        preferred_token.as_deref(),
        &base,
        req.default_server_id.as_deref(),
    );
    let mut servers: Vec<String> = Vec::new();
    if let Some(first) = preferred {
        servers.push(first.server_id.clone());
    }
    for a in &req.accounts {
        if !servers.contains(&a.server_id) {
            servers.push(a.server_id.clone());
        }
    }
    let flow_handle = if configured {
        let flow_address = address.clone();
        let accounts = req.accounts.clone();
        let explicit = req.flow_explicit_server.clone();
        let force = req.force;
        let delay = req
            .delay_flow
            .clone()
            .unwrap_or_else(|| Arc::new(|d| std::thread::sleep(d)));
        let flow_caches = Arc::clone(&caches);
        let from_utc = from_dt.with_timezone(&Utc);
        let to_utc = to_dt.with_timezone(&Utc);
        std::thread::Builder::new()
            .name("starsync-schedule-flow".into())
            .spawn(move || {
                load_flow(
                    flow_address,
                    accounts,
                    explicit,
                    force,
                    now_secs,
                    from_utc,
                    to_utc,
                    delay,
                    flow_caches,
                )
            })
            .ok()
    } else {
        None
    };
    let series_handle = {
        let accounts = req.accounts.clone();
        let series_servers = servers.clone();
        let caches2 = Arc::clone(&caches);
        let force = req.force;
        std::thread::Builder::new()
            .name("starsync-schedule-series".into())
            .spawn(move || {
                load_series_index(series_servers, accounts, force, now_secs, caches2)
            })
            .ok()
    };
    let ani = match anilist.schedule(from_secs, to_secs, req.force) {
        Ok(ani) => ani,
        Err(err) => {
            return Ok((
                Snapshot {
                    from: start,
                    to: end,
                    entries: Vec::new(),
                    ani_list_error: Some(err.message),
                    ani_list_stale_since: None,
                    anime_flow_error: None,
                    anime_flow_exception: None,
                    me: None,
                },
                None,
            ));
        }
    };
    let mut flow = flow_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_else(|| {
            if configured {
                let mut f = FlowLoad::empty(false);
                f.error = Some(FlowError::new(
                    0,
                    FlowErrorCode::Unknown,
                    "AnimeFlow worker failed",
                ));
                f
            } else {
                FlowLoad::empty(true)
            }
        });
    let series_list = series_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let mut airings = ani.airings;
    airings.retain(|a| {
        let t = a.time.timestamp();
        (from_secs..to_secs).contains(&t)
    });
    airings.sort_by_key(|a| a.time);
    let mut seen = HashSet::new();
    airings.retain(|a| seen.insert((a.anilist_id, a.episode, a.time.timestamp())));

    let flow_me = flow.me.take();
    let anime_flow = flow_me.is_some();
    let flow_off = flow.off;
    let flow_error = flow.error.take();
    let scheduled = std::mem::take(&mut flow.scheduled);
    let tracked_series = std::mem::take(&mut flow.tracked_series);
    let library_series = std::mem::take(&mut flow.library_series);
    let flow_token = flow.token.take();

    let matcher = if series_list.is_empty() {
        None
    } else {
        Some(JellyfinSeriesMatcher::new(series_list))
    };

    let direct = if let Some(matcher) = &matcher {
        let keys = direct_series_keys(&airings, matcher, req.now);
        let jobs: Vec<((String, String), Option<AccountInfo>)> = keys
            .into_iter()
            .map(|(server, id)| {
                let account = req
                    .accounts
                    .iter()
                    .find(|a| a.server_id == server)
                    .cloned();
                ((server, id), account)
            })
            .collect();
        let results = run_parallel(jobs, JELLYFIN_LOOKUP_THREADS, |((server, id), account)| {
            let eps = account.and_then(|a| look_up_episodes(&a, &caches, &id, now_secs));
            ((server, id), eps)
        });
        let mut found: HashMap<(String, String), Vec<JellyfinEpisodeRef>> = HashMap::new();
        for (key, eps) in results {
            if let Some(eps) = eps {
                found.insert(key, eps);
            }
        }
        let mut lookup = |server: &str, id: &str| {
            found
                .get(&(server.to_owned(), id.to_owned()))
                .cloned()
        };
        match_direct(&airings, matcher, &mut lookup, req.now)
    } else {
        HashMap::new()
    };

    let mut entries = match_schedule(
        airings,
        &scheduled,
        &tracked_series,
        &library_series,
        &direct,
        anime_flow,
        req.now,
    );

    let mut keys: Vec<(String, Option<String>, String)> = Vec::new();
    for e in &entries {
        if !needs_jellyfin_lookup(e) {
            continue;
        }
        let Some(series_id) = e.jellyfin_series_id.clone() else {
            continue;
        };
        let key = jellyfin_episodes_key(e.jellyfin_server_id.as_deref(), &series_id);
        if keys.iter().all(|(k, _, _)| k != &key) {
            keys.push((key, e.jellyfin_server_id.clone(), series_id));
        }
    }
    let lookups: Vec<(String, AccountInfo, String)> = keys
        .into_iter()
        .filter_map(|(key, server_id, series_id)| {
            let account = account_for(
                &req.accounts,
                server_id.as_deref(),
                flow_token.as_deref(),
                &base,
                req.default_server_id.as_deref(),
            )?;
            Some((key, account.clone(), series_id))
        })
        .collect();
    let results = run_parallel(
        lookups,
        JELLYFIN_LOOKUP_THREADS,
        |(key, account, series_id)| {
            let eps = look_up_episodes(&account, &caches, &series_id, now_secs);
            (key, eps)
        },
    );
    let mut found: HashMap<String, Vec<JellyfinEpisodeRef>> = HashMap::new();
    for (key, eps) in results {
        if let Some(eps) = eps {
            found.insert(key, eps);
        }
    }
    entries = confirm_on_jellyfin(entries, &found);

    let stale_since = ani
        .stale_since
        .and_then(|secs| Local.timestamp_opt(secs as i64, 0).single());
    let anime_flow_error = if flow_error.is_none() || flow_off {
        None
    } else {
        flow_error.as_ref().map(FlowError::snapshot_text)
    };
    let anime_flow_exception = if flow_off { None } else { flow_error };
    let snap = Snapshot {
        from: start,
        to: end,
        entries,
        ani_list_error: None,
        ani_list_stale_since: stale_since,
        anime_flow_error,
        anime_flow_exception,
        me: flow_me,
    };
    let keep = if snap.ani_list_stale_since.is_none()
        && (snap.anime_flow_error.is_none() || flow_off)
        && req.keep
        && let Some(dir) = &req.cache_dir
    {
        let token = caches
            .flow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_token_for(&base);
        let account = jellyfin_account_for(
            &req.accounts,
            token.as_deref(),
            &base,
            req.default_server_id.as_deref(),
        );
        let key = store::schedule_key_for(
            &base,
            account.map(|a| a.server_id.as_str()),
            account.map(|a| a.user_id.as_str()),
        );
        let saved_at = Local
            .timestamp_opt(req.now_secs as i64, 0)
            .single()
            .unwrap_or_else(Local::now);
        Some(KeepMeta {
            dir: dir.clone(),
            key,
            saved_at,
        })
    } else {
        None
    };
    Ok((snap, keep))
}

fn not_ours(client: &FlowClient, err: &FlowError) -> bool {
    if err.code == FlowErrorCode::MissingToken {
        return true;
    }
    if err.code != FlowErrorCode::BadToken {
        return false;
    }
    !client.has_home_account()
}

fn look_up_episodes(
    account: &AccountInfo,
    caches: &ScheduleCaches,
    series_id: &str,
    now_secs: f64,
) -> Option<Vec<JellyfinEpisodeRef>> {
    if let Some(hit) = caches
        .episodes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&account.server_id, series_id, now_secs)
    {
        return Some(hit);
    }
    if account.base_url().is_empty() {
        return None;
    }
    let client = crate::jellyfin::client::JellyfinClient::with_auth(
        account.base_url(),
        account.client_info.clone(),
        Some(account.token.clone()),
        Some(account.user_id.clone()),
        Duration::from_secs(10),
    );
    let items = client.episodes(series_id, None, false).ok()?;
    let eps: Vec<JellyfinEpisodeRef> = items
        .iter()
        .filter_map(|item| {
            let season = item.parent_index_number?;
            let episode = item.index_number?;
            Some(JellyfinEpisodeRef {
                season,
                episode,
                premiere: item
                    .premiere_date_ms
                    .and_then(DateTime::<Utc>::from_timestamp_millis),
                watch: watch_of(item),
            })
        })
        .collect();
    caches
        .episodes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(&account.server_id, series_id, now_secs, eps.clone());
    Some(eps)
}

pub fn watch_of(item: &starsync_core::JellyfinItem) -> EpisodeWatch {
    if item.user_data.played {
        return EpisodeWatch::new(true, 0.0);
    }
    let run = item.run_time_ticks.unwrap_or(0);
    let pos = item.user_data.playback_position_ticks;
    let progress = if run <= 0 || pos <= 0 {
        0.0
    } else {
        (pos as f64 / run as f64).clamp(0.0, 1.0)
    };
    EpisodeWatch::new(false, progress)
}

pub fn account_for<'a>(
    accounts: &'a [AccountInfo],
    server_id: Option<&str>,
    flow_token: Option<&str>,
    base: &str,
    default_server_id: Option<&str>,
) -> Option<&'a AccountInfo> {
    if let Some(sid) = server_id {
        return accounts.iter().find(|a| a.server_id == sid);
    }
    jellyfin_account_for(accounts, flow_token, base, default_server_id)
}

#[allow(clippy::too_many_arguments)]
pub fn match_schedule(
    airings: Vec<Airing>,
    schedule: &[ScheduleItem],
    series: &[Series],
    library: &[LibraryItem],
    direct: &HashMap<i64, DirectMatch>,
    anime_flow: bool,
    now: DateTime<Utc>,
) -> Vec<Entry> {
    let mut lib: HashMap<i64, (String, i64, i64)> = HashMap::new();
    for item in library {
        if item.jellyfin_series_id.is_empty() {
            continue;
        }
        for r in &item.anilist_map {
            lib.entry(r.anilist_id).or_insert((
                item.jellyfin_series_id.clone(),
                r.season,
                r.offset,
            ));
        }
        for (season, id) in &item.anilist_ids {
            lib.entry(*id).or_insert((
                item.jellyfin_series_id.clone(),
                *season,
                0,
            ));
        }
    }
    struct SeriesRef {
        series_id: i64,
        jellyfin_series_id: Option<String>,
    }
    let mut refs: HashMap<i64, SeriesRef> = HashMap::new();
    for s in series {
        if let Some(id) = s.anilist_id {
            refs.entry(id).or_insert(SeriesRef {
                series_id: s.series_id,
                jellyfin_series_id: s.jellyfin_series_id.clone(),
            });
        }
    }
    let mut by_ani: HashMap<String, &ScheduleItem> = HashMap::new();
    let mut by_ep: HashMap<String, &ScheduleItem> = HashMap::new();
    let mut by_abs: HashMap<String, &ScheduleItem> = HashMap::new();
    let mut by_day: HashMap<String, &ScheduleItem> = HashMap::new();
    let mut numbered: HashSet<i64> = HashSet::new();
    for it in schedule {
        let e = &it.episode;
        let Some(id) = e.anilist_id else { continue };
        refs.entry(id).or_insert(SeriesRef {
            series_id: it.series_id,
            jellyfin_series_id: it.jellyfin_series_id.clone(),
        });
        if let Some(ae) = e.anilist_episode {
            numbered.insert(id);
            by_ani
                .entry(format!("{id}#{ae}"))
                .or_insert(it);
        }
        by_ep.entry(format!("{id}#{}", e.episode)).or_insert(it);
        if let Some(abs) = e.absolute {
            by_abs.entry(format!("{id}#{abs}")).or_insert(it);
        }
        if let Some(air) = e.air_date {
            let d = super::jellyfin_match::jst_day(air.with_timezone(&Utc));
            by_day
                .entry(format!("{id}@{}", day_key(d)))
                .or_insert(it);
        }
    }
    let jf = |flow: Option<String>,
              id: i64,
              own: Option<&DirectMatch>|
     -> (Option<String>, Option<String>) {
        let id_owned = id;
        if flow.is_some() || lib.contains_key(&id_owned) {
            let out = flow.or_else(|| lib.get(&id_owned).map(|x| x.0.clone()));
            (out, None)
        } else if let Some(own) = own {
            (Some(own.series().id.clone()), Some(own.series().server_id.clone()))
        } else {
            (None, None)
        }
    };
    airings
        .into_iter()
        .map(|a| {
            let id = a.anilist_id;
            let rf = refs.get(&id);
            let it = if numbered.contains(&id) {
                by_ani.get(&format!("{id}#{}", a.episode)).copied()
            } else {
                by_ep
                    .get(&format!("{id}#{}", a.episode))
                    .copied()
                    .or_else(|| by_abs.get(&format!("{id}#{}", a.episode)).copied())
                    .or_else(|| {
                        air_days(a.time)
                            .into_iter()
                            .find_map(|d| by_day.get(&format!("{id}@{}", day_key(d))).copied())
                    })
            };
            let own = direct.get(&id);
            if let Some(it) = it {
                let e = &it.episode;
                let flow_jf = it
                    .jellyfin_series_id
                    .clone()
                    .or_else(|| rf.and_then(|r| r.jellyfin_series_id.clone()));
                let (jf_id, jf_server) = jf(flow_jf, id, own);
                return Entry {
                    kind: match e.status {
                        EpisodeStatus::Available => StatusKind::Available,
                        EpisodeStatus::Downloading => StatusKind::Downloading,
                        EpisodeStatus::Upcoming => StatusKind::Upcoming,
                        EpisodeStatus::Missing => StatusKind::Missing,
                        EpisodeStatus::Failed => StatusKind::Failed,
                        EpisodeStatus::Unmonitored => StatusKind::Unmonitored,
                    },
                    progress: if e.status == EpisodeStatus::Downloading {
                        e.progress
                    } else {
                        None
                    },
                    reason: if matches!(e.status, EpisodeStatus::Failed | EpisodeStatus::Missing) {
                        e.reason.clone()
                    } else {
                        None
                    },
                    last_searched: e.last_searched_at.map(|t| t.with_timezone(&Utc)),
                    tracked: true,
                    series_id: Some(it.series_id),
                    season: Some(e.season),
                    jellyfin_episode: Some(e.episode),
                    jellyfin_series_id: jf_id,
                    jellyfin_server_id: jf_server,
                    number_guessed: false,
                    watch: None,
                    airing: a,
                };
            }
            if let Some(rf) = rf {
                let flow_jf = rf.jellyfin_series_id.clone();
                let (jf_id, jf_server) = jf(flow_jf, id, own);
                return Entry {
                    kind: if a.time > now {
                        StatusKind::Upcoming
                    } else {
                        StatusKind::Missing
                    },
                    progress: None,
                    reason: None,
                    last_searched: None,
                    tracked: true,
                    series_id: Some(rf.series_id),
                    season: None,
                    jellyfin_episode: None,
                    jellyfin_series_id: jf_id,
                    jellyfin_server_id: jf_server,
                    number_guessed: false,
                    watch: None,
                    airing: a,
                };
            }
            if let Some(on_jf) = lib.get(&id) {
                return Entry {
                    kind: if a.time > now {
                        StatusKind::Upcoming
                    } else {
                        StatusKind::InLibrary
                    },
                    progress: None,
                    reason: None,
                    last_searched: None,
                    tracked: false,
                    series_id: None,
                    season: Some(on_jf.1),
                    jellyfin_episode: Some(a.episode + on_jf.2),
                    jellyfin_series_id: Some(on_jf.0.clone()),
                    jellyfin_server_id: None,
                    number_guessed: false,
                    watch: None,
                    airing: a,
                };
            }
            if let Some(own) = own {
                let p = own.placement.as_ref();
                let (jf_id, jf_server) = jf(None, id, Some(own));
                return Entry {
                    kind: if a.time > now {
                        StatusKind::Upcoming
                    } else {
                        StatusKind::InLibrary
                    },
                    progress: None,
                    reason: None,
                    last_searched: None,
                    tracked: false,
                    series_id: None,
                    season: p.map(|p| p.season),
                    jellyfin_episode: p.map(|p| a.episode + p.offset),
                    jellyfin_series_id: jf_id,
                    jellyfin_server_id: jf_server,
                    number_guessed: p.is_some_and(|p| !p.anchored),
                    watch: None,
                    airing: a,
                };
            }
            if anime_flow {
                Entry {
                    kind: StatusKind::NotTracked,
                    progress: None,
                    reason: None,
                    last_searched: None,
                    tracked: false,
                    series_id: None,
                    season: None,
                    jellyfin_episode: None,
                    jellyfin_series_id: None,
                    jellyfin_server_id: None,
                    number_guessed: false,
                    watch: None,
                    airing: a,
                }
            } else {
                untracked_entry(a, now)
            }
        })
        .collect()
}

fn day_key(d: NaiveDate) -> String {
    format!("{}-{}-{}", d.year(), d.month(), d.day())
}

/// The Japan days whose air date fits a broadcast at [airing_at]: its own
/// and, for a late-night slot (before 05:00 JST), the evening before.
fn air_days(airing_at: DateTime<Utc>) -> Vec<NaiveDate> {
    use chrono::Timelike;
    let j = airing_at + chrono::Duration::hours(9);
    let d = j.date_naive();
    let mut out = vec![d];
    if j.hour() < 5
        && let Some(prev) = d.pred_opt()
    {
        out.push(prev);
    }
    out
}

/// Use explicit AniList numbering before legacy TVDB, absolute or date hints.
pub fn flow_episode_for(
    client: &FlowClient,
    entry: &Entry,
) -> std::result::Result<Option<Episode>, FlowError> {
    let Some(series_id) = entry.series_id else {
        return Ok(None);
    };
    let detail = client.series_detail(series_id)?;
    let a = &entry.airing;
    let mut mapped = detail.episodes.iter().filter(|x| {
        x.anilist_id == Some(a.anilist_id) && x.anilist_episode.is_some()
    }).peekable();
    // As in match_schedule, a missing mapping in a numbered cour must
    // not pick another episode just because its TVDB number coincides.
    if mapped.peek().is_some() {
        return Ok(mapped.find(|x| x.anilist_episode == Some(a.episode)).cloned());
    }
    let mut mine = detail.episodes.iter().filter(|x| {
        x.anilist_id.is_none() || x.anilist_id == Some(a.anilist_id)
    });
    Ok(mine.clone()
        .find(|x| x.anilist_id == Some(a.anilist_id)
            && entry.season.is_none_or(|season| season == x.season)
            && x.episode == entry.jellyfin_episode.unwrap_or(a.episode))
        .or_else(|| mine.clone().find(|x| x.absolute == Some(a.episode)))
        .or_else(|| mine.find(|x| {
            x.air_date.is_some_and(|d| same_air_day(d.with_timezone(&Utc), a.time))
        }))
        .cloned())
}

/// The (season, episode) AnimeFlow uses for [e]; falls back to the matched
/// season and AniList's number when the detail has nothing. Unauthorized
/// and forbidden errors rethrow, others fall back.
pub fn flow_numbering(
    client: Option<&FlowClient>,
    entry: &Entry,
) -> std::result::Result<(i64, i64), FlowError> {
    if let Some(client) = client {
        match flow_episode_for(client, entry) {
            Ok(Some(ep)) => return Ok((ep.season, ep.episode)),
            Ok(None) => {}
            Err(err) if err.is_unauthorized() || err.is_forbidden() => return Err(err),
            Err(_) => {}
        }
    }
    Ok((
        entry.season.unwrap_or(1),
        entry
            .jellyfin_episode
            .unwrap_or(entry.airing.episode),
    ))
}

#[derive(Debug)]
pub struct ResolveError {
    pub message: String,
    pub expired_server: Option<String>,
}

pub fn resolve_jellyfin_episode(
    accounts: &[AccountInfo],
    default_server_id: Option<&str>,
    flow_base: &str,
    flow_token: Option<&str>,
    flow_client: Option<&FlowClient>,
    entry: &Entry,
) -> std::result::Result<JellyfinRef, ResolveError> {
    let Some(series_id) = entry.jellyfin_series_id.as_deref() else {
        return Err(ResolveError {
            message: "This series is not on Jellyfin yet".into(),
            expired_server: None,
        });
    };
    let account = account_for(
        accounts,
        entry.jellyfin_server_id.as_deref(),
        flow_token,
        flow_base,
        default_server_id,
    )
    .ok_or_else(|| ResolveError {
        message: "Link the Jellyfin server first (Settings)".into(),
        expired_server: None,
    })?;
    let (season, episode) = flow_numbering(flow_client, entry).map_err(|e| ResolveError {
        message: e.friendly(),
        expired_server: None,
    })?;
    if account.base_url().is_empty() {
        return Err(ResolveError {
            message: "Link the Jellyfin server first (Settings)".into(),
            expired_server: None,
        });
    }
    let client = crate::jellyfin::client::JellyfinClient::with_auth(
        account.base_url(),
        account.client_info.clone(),
        Some(account.token.clone()),
        Some(account.user_id.clone()),
        Duration::from_secs(10),
    );
    let eps = match client.episodes(series_id, None, false) {
        Ok(eps) => eps,
        Err(err) => {
            return Err(ResolveError {
                message: format!("Jellyfin: {}", err.message),
                expired_server: err.is_unauthorized().then(|| account.server_id.clone()),
            });
        }
    };
    let a = &entry.airing;
    let by_number = eps
        .iter()
        .find(|x| {
            x.parent_index_number == Some(season) && x.index_number == Some(episode)
        })
        .cloned();
    let item = by_number.or_else(|| {
        let mut same_day = eps.iter().filter(|x| {
            x.premiere_date_ms
                .and_then(DateTime::<Utc>::from_timestamp_millis)
                .is_some_and(|p| same_air_day(p, a.time))
        });
        let first = same_day.next()?;
        same_day.next().is_none().then(|| first.clone())
    });
    let item = item.or_else(|| {
        let mut numbered = eps
            .iter()
            .filter(|x| x.index_number == Some(a.episode));
        let first = numbered.next()?;
        numbered.next().is_none().then(|| first.clone())
    });
    let Some(item) = item else {
        return Err(ResolveError {
            message: format!(
                "Episode {} of {} is not on Jellyfin yet",
                a.episode, a.title
            ),
            expired_server: None,
        });
    };
    Ok(JellyfinRef::from_item(&item, &account.server_id))
}

/// `find_on_anidb`: search English then romaji by title; a hit with the
/// same AniList id wins, else every distinct hit found.
pub fn find_on_anidb(
    client: &FlowClient,
    a: &Airing,
) -> std::result::Result<(Option<SearchHit>, Vec<SearchHit>), FlowError> {
    let mut hits: Vec<SearchHit> = Vec::new();
    let mut queries = vec![a.title.clone()];
    if !a.title_romaji.is_empty() && a.title_romaji != a.title {
        queries.push(a.title_romaji.clone());
    }
    for query in queries {
        let found = client.search(&query)?;
        if let Some(hit) = found
            .iter()
            .find(|h| h.anilist_id == Some(a.anilist_id))
            .cloned()
        {
            return Ok((Some(hit), found));
        }
        for hit in found {
            if hits.iter().all(|h| h.anidb_id != hit.anidb_id) {
                hits.push(hit);
            }
        }
    }
    Ok((None, hits))
}

/// `_now()` helper for tests.
pub fn utc_now() -> DateTime<Utc> {
    Utc::now()
}

pub fn request_new() -> Request {
    Request {
        id: 0,
        kind: "series".into(),
        status: "pending".into(),
        title: String::new(),
        anidb_id: None,
        series_id: None,
        season: None,
        episode: None,
        reason: None,
        created_at: None,
        updated_at: None,
        user_id: None,
        user_name: None,
    }
}
