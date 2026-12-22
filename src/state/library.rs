//! Library state: Jellyfin home/search/details browsing, the Link
//! tab's open path, and the Files folder store list.
//!
//! Format/merge helpers are ports of Dart `jellyfin/format.dart`
//! and `jellyfin/home_rows.dart` (Continue merge without the
//! dismissed map — continue-dismissal is a settings affordance).
//! The worker transport is `JellyfinService`'s browse jobs; tests
//! inject answers through [`LibraryFake`] instead.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use rune::{Image, ImageCache, TextEdit, Tx};
use starsync_core::jellyfin::{ItemKind, UserData as JfUserData};
use starsync_core::{ImageRef, ImageType, JellyfinItem};

use crate::jellyfin::client::JellyfinClient;
use crate::jellyfin::{AccountSnap, BrowseEvent, DetailsData, HomeData};
use crate::state::{State, parse_address};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LibrarySource {
    #[default]
    Jellyfin,
    Link,
    Files,
}

/// The details panel's loaded data (Dart `JellyfinDetailsPanel`'s
/// `_Data` + episode list + selection).
#[derive(Debug, Clone)]
pub(crate) struct DetailsState {
    pub server_id: String,
    pub item: JellyfinItem,
    /// The series item when an episode is selected/opened (Dart
    /// `_Data.series`; details_panel.dart:88-109).
    pub series: Option<JellyfinItem>,
    pub seasons: Vec<JellyfinItem>,
    pub episodes: Vec<JellyfinItem>,
    pub next: Option<JellyfinItem>,
    pub target_id: Option<String>,
    pub season_id: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
    /// Last episode tap (double-click-to-play window, Dart
    /// `doubleClickTime`): (episode id, `Tx::clock` seconds).
    pub last_tap: Option<(String, f64)>,
}

/// What the Link field's URL turned out to be (Dart `LinkPreview`,
/// library_link.dart:126-145): the preview card + the recent kept
/// after putting it up.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LinkPreviewState {
    pub title: String,
    pub subtitle: String,
    pub thumb: Option<String>,
    /// Why this computer cannot open it (plain words); null when it
    /// looks playable. Gates Put it up ("anyway" overrides).
    pub problem: Option<String>,
}

/// Synchronous fake browse answers (tests + `--snap` seeding):
/// every request lands immediately from these fields.
#[derive(Debug, Clone, Default)]
pub(crate) struct LibraryFake {
    pub home: HomeData,
    pub search: Vec<JellyfinItem>,
    pub details: DetailsData,
    pub episodes: Vec<JellyfinItem>,
    /// Browse-page pool: the fake server's items for the folder
    /// being browsed (shape/sort/filter/paging applied locally by
    /// [`fake_browse_page`], mirroring the server's `items`).
    pub browse: Vec<JellyfinItem>,
    /// Series-page episodes per season id (empty = use `episodes`).
    pub series_episodes: HashMap<String, Vec<JellyfinItem>>,
}

impl Default for HomeData {
    fn default() -> Self {
        Self {
            views: Vec::new(),
            resume: Vec::new(),
            next_up: Vec::new(),
            recently_played: Vec::new(),
            latest: Vec::new(),
            series_created: HashMap::new(),
            series_remaining: HashMap::new(),
            season_remaining: HashMap::new(),
        }
    }
}

impl Default for DetailsData {
    fn default() -> Self {
        Self { item: JellyfinItem::default(), series: None, seasons: Vec::new(), next: None }
    }
}

// ---------------------------------------------------------------------
// Dart format.dart / home_rows.dart ports (pure)

/// "1 h 42 min", "24 min", "45 s" (format.dart formatRuntime).
pub(crate) fn format_runtime_secs(secs: f64) -> String {
    let total = secs.max(0.0) as i64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    if h > 0 {
        if m == 0 { format!("{h} h") } else { format!("{h} h {m} min") }
    } else if total / 60 > 0 {
        format!("{} min", total / 60)
    } else {
        format!("{total} s")
    }
}

/// "12 min left" for a resumable item, else None (timeLeft).
pub(crate) fn time_left(item: &JellyfinItem) -> Option<String> {
    let run = item.run_time_ticks?;
    if run <= 0 || !item.user_data.is_resumable() {
        return None;
    }
    let left_ticks = run - item.user_data.playback_position_ticks;
    let left_secs = left_ticks as f64 / 10_000_000.0;
    if left_secs < 60.0 {
        Some("almost done".to_owned())
    } else {
        Some(format!("{} left", format_runtime_secs(left_secs)))
    }
}

pub(crate) fn is_playable(item: &JellyfinItem) -> bool {
    match item.kind() {
        ItemKind::Series | ItemKind::Season => false,
        ItemKind::Movie | ItemKind::Episode | ItemKind::Video => true,
        _ => !item.is_folder && item.media_type.as_deref() == Some("Video"),
    }
}

pub(crate) fn is_selectable(item: &JellyfinItem) -> bool {
    is_playable(item) || item.kind() == ItemKind::Series
}

/// Watched share of a resumable item, 0..=1 (progressOf).
pub(crate) fn progress_of(item: &JellyfinItem) -> f64 {
    let run = item.run_time_ticks.unwrap_or(0);
    let pos = item.user_data.playback_position_ticks;
    if run <= 0 || pos <= 0 {
        return 0.0;
    }
    (pos as f64 / run as f64).clamp(0.0, 1.0)
}

/// Line under a card title (format.dart cardSubtitle).
pub(crate) fn card_subtitle(item: &JellyfinItem, with_series: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    match item.kind() {
        ItemKind::Episode => {
            if with_series {
                if let Some(series) = &item.series_name {
                    parts.push(series.clone());
                }
            }
            parts.push(item.episode_label().or_else(|| item.season_name.clone()).unwrap_or_else(|| "Episode".to_owned()));
        }
        ItemKind::Series => {
            if let Some(year) = item.production_year {
                parts.push(year.to_string());
            }
            if let Some(eps) = item.recursive_item_count.filter(|n| *n > 0) {
                parts.push(format!("{eps} eps"));
            } else if let Some(seasons) = item.child_count.filter(|n| *n > 0) {
                parts.push(if seasons == 1 { "1 season".to_owned() } else { format!("{seasons} seasons") });
            }
        }
        ItemKind::Season => {
            if let Some(n) = item.child_count.or(item.recursive_item_count) {
                parts.push(format!("{n} eps"));
            }
        }
        _ => {
            if let Some(year) = item.production_year {
                parts.push(year.to_string());
            }
        }
    }
    if let Some(left) = time_left(item) {
        parts.push(left);
    } else if is_playable(item) {
        if let Some(runtime) = item.run_time_secs() {
            parts.push(format_runtime_secs(runtime));
        }
    }
    parts.join(" · ")
}

/// Title on a card: episodes in mixed rows show the series (cardTitle).
pub(crate) fn card_title(item: &JellyfinItem, series_first: bool) -> String {
    if series_first && item.kind() == ItemKind::Episode {
        if let Some(series) = &item.series_name {
            return series.clone();
        }
    }
    item.name.clone()
}

fn continue_key(item: &JellyfinItem) -> String {
    item.series_id.clone().unwrap_or_else(|| item.id.clone())
}

const CONTINUE_MAX_AGE_MS: i64 = 60 * 24 * 3600 * 1000;

/// Derived rows belong to one response. Any in-place user-data edit
/// invalidates both the poster request and rendered versions together.
pub(crate) struct CachedHome {
    data: HomeData,
    latest_rows: [OnceLock<Vec<Vec<LatestCard>>>; 2],
    continuing: OnceLock<ContinueRow>,
    pub(crate) poster_scan: PosterScan,
}

impl From<HomeData> for CachedHome {
    fn from(data: HomeData) -> Self {
        Self { data, latest_rows: Default::default(), continuing: OnceLock::new(), poster_scan: Default::default() }
    }
}

impl std::ops::Deref for CachedHome {
    type Target = HomeData;
    fn deref(&self) -> &HomeData {
        &self.data
    }
}

impl std::ops::DerefMut for CachedHome {
    fn deref_mut(&mut self) -> &mut HomeData {
        self.latest_rows = Default::default();
        self.continuing.take();
        self.poster_scan.invalidate();
        &mut self.data
    }
}

/// Gate the home-only poll. The clock is a fallback for failed URL
/// backoff and the Continue age cutoff, never a new wakeup.
#[derive(Default)]
pub(crate) struct PosterScan {
    pub(crate) moved: Arc<std::sync::atomic::AtomicBool>,
    last: Cell<Option<(f64, f32, bool)>>,
}

impl PosterScan {
    fn invalidate(&self) {
        self.last.set(None);
    }

    fn due(&self, now: f64, scale: f32, hide: bool) -> bool {
        if !self.moved.swap(false, std::sync::atomic::Ordering::Relaxed)
            && self.last.get().is_some_and(|(at, s, h)| {
                s == scale && h == hide && (0.0..1.0).contains(&(now - at))
            })
        {
            return false;
        }
        self.last.set(Some((now, scale, hide)));
        true
    }
}

#[test]
fn idle_home_poster_scans_resume_on_scroll_and_invalidation() {
    let scan = PosterScan::default();
    assert!(scan.due(0., 1., false));
    for i in 1..60 { assert!(!scan.due(i as f64 / 60., 1., false)); }
    assert!(scan.due(1., 1., false));
    scan.moved.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(scan.due(1., 1., false));
    assert!(scan.due(1., 2., false));
    assert!(scan.due(1., 2., true));
    scan.invalidate();
    assert!(scan.due(1., 2., true));
}

impl CachedHome {
    pub(crate) fn latest_rows(&self, hide: bool) -> &[Vec<LatestCard>] {
        self.latest_rows[usize::from(hide)].get_or_init(|| {
            self.latest.iter().map(|(_, _, items)| {
                latest_cards(items, hide, &self.series_created)
            }).collect()
        })
    }
}

struct ContinueRow {
    items: Vec<JellyfinItem>,
    played: Vec<Option<i64>>,
}

impl ContinueRow {
    fn visible(&self, now_ms: i64) -> &[JellyfinItem] {
        // Timestamps are newest first. Recheck the age boundary even if
        // the same screen remains open across the 60-day cutoff.
        let oldest = now_ms.saturating_sub(CONTINUE_MAX_AGE_MS);
        let count = self.played.partition_point(|at| at.is_some_and(|t| t >= oldest));
        if count == 0 { &self.items } else { &self.items[..count] }
    }
}

/// The Continue row merge (home_rows.dart mergeContinue): one card
/// per series, most recently played first; series untouched >60 days
/// drop out unless nothing else is left; a [dismissed] series
/// (continueKey -> dismissed-at epoch ms) stays out until played
/// again after that moment.
fn continue_row(
    resume: &[JellyfinItem],
    next_up: &[JellyfinItem],
    recently_played: &[JellyfinItem],
    dismissed: &HashMap<String, i64>,
) -> ContinueRow {
    let later = |a: Option<i64>, b: Option<i64>| -> Option<i64> {
        match (a, b) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (Some(x), None) => Some(x),
            (None, y) => y,
        }
    };
    let mut finished: HashMap<String, i64> = HashMap::new();
    for p in recently_played {
        if let Some(at) = p.user_data.last_played_date_ms {
            let k = continue_key(p);
            finished.insert(k.clone(), later(finished.get(&k).copied(), Some(at)).unwrap_or(at));
        }
    }
    let mut resume_by: HashMap<String, JellyfinItem> = HashMap::new();
    let mut next_by: HashMap<String, JellyfinItem> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for r in resume {
        let k = continue_key(r);
        let had = resume_by.get(&k);
        if had.is_none() {
            order.push(k.clone());
        }
        let at = r.user_data.last_played_date_ms;
        let better = match had {
            None => true,
            Some(old) => at.is_some_and(|a| old.user_data.last_played_date_ms.is_none_or(|o| a > o)),
        };
        if better {
            resume_by.insert(k, r.clone());
        }
    }
    for n in next_up {
        let k = continue_key(n);
        if next_by.contains_key(&k) {
            continue;
        }
        next_by.insert(k.clone(), n.clone());
        if !resume_by.contains_key(&k) {
            order.push(k);
        }
    }
    let mut cards: Vec<(JellyfinItem, Option<i64>, usize)> = Vec::new();
    for (i, k) in order.iter().enumerate() {
        let r = resume_by.get(k);
        let n = next_by.get(k);
        let done = finished.get(k).copied();
        let resumed_at = r.and_then(|x| x.user_data.last_played_date_ms);
        let item = match (r, n) {
            (Some(r), Some(_n)) => {
                if resumed_at.is_some_and(|at| done.is_none_or(|d| at >= d)) { r.clone() } else { next_by[k].clone() }
            }
            (Some(r), None) => r.clone(),
            (None, Some(n)) => n.clone(),
            (None, None) => continue,
        };
        let at = later(resumed_at, done);
        // Dismissed: hidden until played again after the dismissal
        // (home_rows.dart:72-73 — at == hiddenAt still hides).
        if let Some(hidden_at) = dismissed.get(k) {
            if at.is_none_or(|a| a <= *hidden_at) {
                continue;
            }
        }
        cards.push((item, at, i));
    }
    cards.sort_by(|a, b| match (a.1, b.1) {
        (None, None) => a.2.cmp(&b.2),
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(x), Some(y)) => y.cmp(&x).then(a.2.cmp(&b.2)),
    });
    let (items, played) = cards.into_iter().map(|(item, at, _)| (item, at)).unzip();
    ContinueRow { items, played }
}

#[cfg(test)]
fn merge_continue(
    resume: &[JellyfinItem],
    next_up: &[JellyfinItem],
    recently_played: &[JellyfinItem],
    dismissed: &HashMap<String, i64>,
    now_ms: i64,
) -> Vec<JellyfinItem> {
    continue_row(resume, next_up, recently_played, dismissed).visible(now_ms).to_vec()
}

const RERELEASE_AGE_MS: i64 = 30 * 24 * 3600 * 1000;

/// An old episode added long after its series entered the library:
/// a late-added season/episode, not a freshly imported show (Dart
/// home_rows.dart only compared `DateCreated` to `PremiereDate`, which
/// hid every old show imported for the first time — Kenichi bug).
/// Non-episodes have no reliable re-add signal in Jellyfin metadata:
/// an old movie added now is a new library addition, not a re-release.
fn is_re_release(item: &JellyfinItem, series_created: &HashMap<String, i64>) -> bool {
    if item.kind() != ItemKind::Episode {
        return false;
    }
    let (Some(aired), Some(added)) = (item.premiere_date_ms, item.date_created_ms) else {
        return false;
    };
    if added - aired <= RERELEASE_AGE_MS {
        return false;
    }
    let Some(series_id) = &item.series_id else {
        return false;
    };
    let Some(&series_added) = series_created.get(series_id) else {
        return false;
    };
    added - series_added > RERELEASE_AGE_MS
}

/// A series item for [episode] (home_rows.dart seriesOf).
pub(crate) fn series_of(episode: &JellyfinItem) -> JellyfinItem {
    let mut item = JellyfinItem::default();
    item.id = episode.series_id.clone().unwrap_or_default();
    item.name = episode.series_name.clone().unwrap_or_else(|| episode.name.clone());
    item.item_type = "Series".to_owned();
    item.is_folder = true;
    if let Some(tag) = &episode.series_primary_image_tag {
        item.image_tags.insert(ImageType::Primary.api_name().to_owned(), tag.clone());
    }
    item.parent_backdrop_item_id = episode.parent_backdrop_item_id.clone();
    item.parent_backdrop_image_tags = episode.parent_backdrop_image_tags.clone();
    item
}

/// One "Latest in X" card (home_rows.dart LatestCard).
#[derive(Debug, Clone)]
pub(crate) struct LatestCard {
    pub item: JellyfinItem,
    pub display: JellyfinItem,
    pub subtitle: String,
}

/// "Latest in X" cards: episodes group one-per-series (home_rows.dart
/// latestCards); with [hide_re_releases] late-added old episodes are
/// left out first (the Settings toggle, home_page.dart:169-170).
/// [series_created] maps series id -> when the series entered the
/// library (Jellyfin series `DateCreated`); missing entries keep the
/// episode visible (conservative fallback).
pub(crate) fn latest_cards(
    items: &[JellyfinItem],
    hide_re_releases: bool,
    series_created: &HashMap<String, i64>,
) -> Vec<LatestCard> {
    let mut groups: HashMap<String, Vec<JellyfinItem>> = HashMap::new();
    let mut out: Vec<String> = Vec::new(); // series id = group, "" prefix item index marker
    let mut singles: HashMap<usize, JellyfinItem> = HashMap::new();
    for (idx, item) in items
        .iter()
        .filter(|i| !hide_re_releases || !is_re_release(i, series_created))
        .enumerate()
    {
        if item.kind() == ItemKind::Episode {
            if let Some(sid) = &item.series_id {
                let g = groups.entry(sid.clone()).or_default();
                if g.is_empty() {
                    out.push(format!("g:{sid}"));
                }
                g.push(item.clone());
                continue;
            }
        }
        out.push(format!("i:{idx}"));
        singles.insert(idx, item.clone());
    }
    let mut cards = Vec::new();
    for entry in &out {
        if let Some(rest) = entry.strip_prefix("g:") {
            let eps = &groups[rest];
            let series = series_of(&eps[0]);
            if eps.len() == 1 {
                let e = &eps[0];
                cards.push(LatestCard {
                    item: e.clone(),
                    display: series,
                    subtitle: e.episode_label().unwrap_or_else(|| e.name.clone()),
                });
            } else {
                cards.push(LatestCard {
                    item: series.clone(),
                    display: series,
                    subtitle: format!("{} new", eps.len()),
                });
            }
        } else if let Some(idx) = entry.strip_prefix("i:") {
            let o = singles[&idx.parse::<usize>().unwrap()].clone();
            let subtitle = if o.kind() == ItemKind::Series && o.child_count.unwrap_or(0) > 1 {
                format!("{} new", o.child_count.unwrap_or(0))
            } else {
                card_subtitle(&o, false)
            };
            cards.push(LatestCard { item: o.clone(), display: o, subtitle });
        }
    }
    cards
}

// ---------------------------------------------------------------------
// Browse pages (Dart library_page.dart + browse_scope.dart routes)

/// The browse page's sort (library_page.dart `LibrarySort`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LibrarySort {
    Name,
    Added,
    Premiere,
    Rating,
    Random,
}

impl LibrarySort {
    pub(crate) const ALL: [LibrarySort; 5] =
        [LibrarySort::Name, LibrarySort::Added, LibrarySort::Premiere, LibrarySort::Rating, LibrarySort::Random];

    pub(crate) fn label(self) -> &'static str {
        match self {
            LibrarySort::Name => "Name",
            LibrarySort::Added => "Date added",
            LibrarySort::Premiere => "Release date",
            LibrarySort::Rating => "Rating",
            LibrarySort::Random => "Random",
        }
    }

    pub(crate) fn api_name(self) -> &'static str {
        match self {
            LibrarySort::Name => starsync_core::jellyfin::sort_by::SORT_NAME,
            LibrarySort::Added => starsync_core::jellyfin::sort_by::DATE_CREATED,
            LibrarySort::Premiere => starsync_core::jellyfin::sort_by::PREMIERE_DATE,
            LibrarySort::Rating => starsync_core::jellyfin::sort_by::COMMUNITY_RATING,
            LibrarySort::Random => starsync_core::jellyfin::sort_by::RANDOM,
        }
    }

    /// Natural direction: newest / best first (library_page.dart:12-16).
    pub(crate) fn natural_descending(self) -> bool {
        !matches!(self, LibrarySort::Name | LibrarySort::Random)
    }

    /// Dart route names (`'added'` from Show all; null = by name).
    pub(crate) fn from_route_name(name: Option<&str>) -> LibrarySort {
        match name {
            Some("added") => LibrarySort::Added,
            Some("premiere") => LibrarySort::Premiere,
            Some("rating") => LibrarySort::Rating,
            Some("random") => LibrarySort::Random,
            _ => LibrarySort::Name,
        }
    }
}

/// Item types and recursion for a library (library_page.dart
/// `libraryShape`): movie/show/boxset libraries list flat; anything
/// else is browsed folder by folder.
pub(crate) fn library_shape(folder: &JellyfinItem) -> (Vec<String>, bool) {
    match folder.collection_type.as_deref() {
        Some("movies") => (vec![starsync_core::jellyfin::item_type::MOVIE.to_owned()], true),
        Some("tvshows") => (vec![starsync_core::jellyfin::item_type::SERIES.to_owned()], true),
        Some("boxsets") => (vec![starsync_core::jellyfin::item_type::BOX_SET.to_owned()], true),
        _ => (Vec::new(), false),
    }
}

/// One library page's load state (library_page.dart's state fields).
#[derive(Debug, Clone)]
pub(crate) struct BrowsePageState {
    pub folder: JellyfinItem,
    replacing: bool,
    pub sort: LibrarySort,
    pub descending: bool,
    pub unplayed: bool,
    pub favorites: bool,
    pub items: Vec<JellyfinItem>,
    pub total: Option<i64>,
    pub loading: bool,
    pub error: Option<String>,
    /// Generation of the in-flight (or last) page request.
    pub generation: u64,
}

impl BrowsePageState {
    pub(crate) fn new(folder: JellyfinItem, sort: LibrarySort) -> Self {
        Self {
            folder,
            replacing: false,
            sort,
            descending: sort.natural_descending(),
            unplayed: false,
            favorites: false,
            items: Vec::new(),
            total: None,
            loading: false,
            error: None,
            generation: 0,
        }
    }

    /// Dart route key (`lib:<id>[:<sortName>]`, browse_scope.dart:39).
    fn key(&self) -> String {
        match self.sort {
            LibrarySort::Name => format!("lib:{}", self.folder.id),
            s => {
                let name = match s {
                    LibrarySort::Added => "added",
                    LibrarySort::Premiere => "premiere",
                    LibrarySort::Rating => "rating",
                    LibrarySort::Random => "random",
                    LibrarySort::Name => unreachable!(),
                };
                format!("lib:{}:{name}", self.folder.id)
            }
        }
    }
}

/// One series page's load state (Dart `JellyfinSeriesPage` state:
/// series + seasons + next, season pick, episodes of that season).
#[derive(Debug, Clone)]
pub(crate) struct SeriesPageState {
    pub server_id: String,
    pub series: JellyfinItem,
    /// The season asked for on open (from a season card or an
    /// episode), or the current pick.
    pub season_id: Option<String>,
    pub seasons: Vec<JellyfinItem>,
    pub next: Option<JellyfinItem>,
    pub episodes: Vec<JellyfinItem>,
    /// Season the current `episodes` list belongs to (Some while a
    /// request is in flight too).
    pub episodes_season: Option<String>,
    pub loading: bool,
    pub episodes_loading: bool,
    pub error: Option<String>,
    pub episodes_error: Option<String>,
    pub generation: u64,
    pub episodes_generation: u64,
    pub overview_more: bool,
}

impl SeriesPageState {
    pub(crate) fn new(server_id: String, series: JellyfinItem, season_id: Option<String>) -> Self {
        Self {
            server_id,
            series,
            season_id,
            seasons: Vec::new(),
            next: None,
            episodes: Vec::new(),
            episodes_season: None,
            loading: true,
            episodes_loading: true,
            error: None,
            episodes_error: None,
            generation: 0,
            episodes_generation: 0,
            overview_more: false,
        }
    }

    /// Dart route key (`series:<id>`, browse_scope.dart:50).
    pub(crate) fn key(&self) -> String {
        format!("series:{}", self.series.id)
    }
}

/// One level of the library browser's back stack (browse_scope.dart).
#[derive(Debug, Clone)]
pub(crate) enum BrowseRoute {
    Home,
    Library(BrowsePageState),
    Series(SeriesPageState),
}

impl BrowseRoute {
    pub(crate) fn key(&self) -> String {
        match self {
            BrowseRoute::Home => "home".to_owned(),
            BrowseRoute::Library(page) => page.key(),
            BrowseRoute::Series(page) => page.key(),
        }
    }

    pub(crate) fn label(&self) -> String {
        match self {
            BrowseRoute::Home => "Home".to_owned(),
            BrowseRoute::Library(page) => page.folder.name.clone(),
            BrowseRoute::Series(page) => page.series.name.clone(),
        }
    }
}

pub(crate) const LIBRARY_PAGE_SIZE: i64 = 100;

/// The server query for one browse page (library_page.dart `_query`).
pub(crate) fn browse_query(page: &BrowsePageState, start_index: i64) -> starsync_core::ItemQuery {
    let (types, recursive) = library_shape(&page.folder);
    let mut sort_by: Vec<String> = Vec::new();
    // Folders first when browsing a folder tree by name.
    if !recursive && page.sort == LibrarySort::Name {
        sort_by.push("IsFolder".to_owned());
    }
    sort_by.push(page.sort.api_name().to_owned());
    if page.sort != LibrarySort::Name {
        sort_by.push(starsync_core::jellyfin::sort_by::SORT_NAME.to_owned());
    }
    let mut filters = Vec::new();
    if page.unplayed {
        filters.push(starsync_core::jellyfin::filter::IS_UNPLAYED.to_owned());
    }
    if page.favorites {
        filters.push(starsync_core::jellyfin::filter::IS_FAVORITE.to_owned());
    }
    starsync_core::ItemQuery {
        parent_id: Some(page.folder.id.clone()),
        include_item_types: types,
        recursive,
        sort_by,
        descending: page.descending,
        filters,
        start_index,
        limit: Some(LIBRARY_PAGE_SIZE),
        ..starsync_core::ItemQuery::default()
    }
}

/// The fake server's answer for a browse page (tests + `--snap`):
/// shape filter, Unwatched/Favorites, the sort, then the page slice.
/// Folder-tree parentage is the real server's job (items carry no
/// parent id here), so the folder shape returns the pool as-is
/// (folders-first by name); `IsUnplayed` on a series means
/// "not fully played" server-side — the fake reads the item's own
/// played flag. Both are fake-only simplifications.
pub(crate) fn fake_browse_page(
    pool: &[JellyfinItem],
    page: &BrowsePageState,
    start_index: i64,
    limit: i64,
) -> starsync_core::ItemPage {
    let (types, _recursive) = library_shape(&page.folder);
    let mut items: Vec<JellyfinItem> = pool
        .iter()
        .filter(|i| types.is_empty() || types.iter().any(|t| t == &i.item_type))
        .filter(|i| !page.unplayed || !i.user_data.played)
        .filter(|i| !page.favorites || i.user_data.is_favorite)
        .cloned()
        .collect();
    let folders_first = types.is_empty() && page.sort == LibrarySort::Name;
    let name_key = |i: &JellyfinItem| i.name.to_lowercase();
    match page.sort {
        LibrarySort::Name => items.sort_by(|a, b| {
            let fa = folders_first && a.is_folder;
            let fb = folders_first && b.is_folder;
            fb.cmp(&fa).then_with(|| name_key(a).cmp(&name_key(b)))
        }),
        LibrarySort::Added => items.sort_by_key(|i| i.date_created_ms.unwrap_or(i64::MIN)),
        LibrarySort::Premiere => items.sort_by_key(|i| i.premiere_date_ms.unwrap_or(i64::MIN)),
        LibrarySort::Rating => {
            items.sort_by(|a, b| a.community_rating.unwrap_or(-1.0).partial_cmp(&b.community_rating.unwrap_or(-1.0)).unwrap_or(std::cmp::Ordering::Equal))
        }
        LibrarySort::Random => {
            // Stable per item (hash of id) so paging slices one order.
            let h = |i: &JellyfinItem| {
                let mut x: u64 = 0xcbf2_9ce4_8422_2325;
                for b in i.id.bytes() {
                    x ^= b as u64;
                    x = x.wrapping_mul(0x100_0000_01b3);
                }
                x
            };
            items.sort_by_key(h);
        }
    }
    if page.descending && page.sort != LibrarySort::Random {
        items.reverse();
    }
    let total = items.len() as i64;
    let start = (start_index.max(0) as usize).min(items.len());
    let end = (start + (limit.max(0) as usize)).min(items.len());
    starsync_core::ItemPage { items: items[start..end].to_vec(), total_record_count: total, start_index }
}

/// Dart's server-side scale steps (`images.dart:6-13`): nearby sizes
/// share one URL/cache entry instead of per-pixel variants.
pub(crate) const IMAGE_WIDTH_STEPS: [i64; 9] = [160, 240, 320, 480, 640, 960, 1280, 1920, 2560];

/// Next step at or above `physical_width` = display box × dpr (last
/// step for anything larger).
pub(crate) fn image_width_step(physical_width: f32) -> i64 {
    for step in IMAGE_WIDTH_STEPS {
        if step as f32 >= physical_width {
            return step;
        }
    }
    *IMAGE_WIDTH_STEPS.last().unwrap()
}

/// Quality on every Jellyfin image URL (Dart `JellyfinImage`: 85;
/// our old code sent 90 — images.dart:46).
pub(crate) const IMAGE_QUALITY: i64 = 85;

/// Display box (logical points) an image is drawn into with
/// `SurfaceFit::Fill`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ImageBox {
    pub width: f32,
    pub height: f32,
}

impl ImageBox {
    pub(crate) const fn new(width: f32, height: f32) -> Self {
        Self { width, height }
    }
}

/// Library card picture boxes (`cards.dart`: 2:3 poster, 16:9 thumb).
pub(crate) const POSTER_CARD_BOX: ImageBox = ImageBox::new(150.0, 225.0);
pub(crate) const THUMB_CARD_BOX: ImageBox = ImageBox::new(260.0, 146.0);

/// Decode fetched image [bytes] for its display [box_] at device
/// [scale] using `ImageCache::load_resized` (`SurfaceFit::Fill`):
/// Rune's linear-light area resampler picks exact physical-box
/// dimensions (bounded by the source, never upscaled) and the
/// `pixels_fit(Fill)` draw maps texels 1:1 instead of bilinearly
/// minifying a square step decode. The fetched source stays at the
/// Flutter-parity URL width step (`images.dart` `cacheWidth: step`).
pub(crate) fn load_image_scaled(
    cache: &rune::ImageCache,
    bytes: impl Into<Arc<[u8]>>,
    box_: ImageBox,
    scale: f32,
) -> Image {
    cache.load_resized(
        bytes,
        [box_.width.max(1.0), box_.height.max(1.0)],
        scale.max(0.01),
        rune::SurfaceFit::Fill,
    )
}

/// First failure retry delay; subsequent retries back off
/// exponentially (10 s, 40 s, 160 s) and stop after
/// [`IMAGE_MAX_ATTEMPTS`] failed fetches. Explicit Refresh clears the
/// negative cache.
pub(crate) const IMAGE_RETRY_MS: i64 = 10_000;
/// Failed fetch attempts before a URL stops being retried.
pub(crate) const IMAGE_MAX_ATTEMPTS: u32 = 4;
/// Decoded poster cache cap (matches Dart's ImageCache order of
/// magnitude; the old 128 slots were shared with local thumbnails and
/// thrashed on normal libraries).
const IMAGE_CACHE_CAP: usize = 512;
/// Raw downloaded poster bytes cache: re-decode locally when the
/// decoded entry was evicted instead of fetching the URL again.
pub(crate) const IMAGE_BYTES_CAP: usize = 512;
pub(crate) const IMAGE_BYTES_MAX: usize = 32 << 20;

/// Reads from a mounted card advance recency. Prefetch and in-flight
/// checks only probe membership, so an off-screen scan cannot displace
/// the cards being drawn. Hits take one lookup and no allocation. Only
/// eviction scans the bounded set (at most 513 entries).
pub(crate) struct PosterCache<T> {
    entries: HashMap<String, (T, Cell<u64>)>,
    clock: Cell<u64>,
}

impl<T> Default for PosterCache<T> {
    fn default() -> Self {
        Self { entries: HashMap::new(), clock: Cell::new(0) }
    }
}

impl<T> PosterCache<T> {
    fn tick(&self) -> u64 {
        let next = self.clock.get().wrapping_add(1);
        self.clock.set(next);
        next
    }

    pub(crate) fn contains_key(&self, url: &str) -> bool {
        self.entries.contains_key(url)
    }

    fn get(&self, url: &str) -> Option<&T> {
        let (value, stamp) = self.entries.get(url)?;
        stamp.set(self.tick());
        Some(value)
    }

    fn insert(&mut self, url: String, value: T) -> Option<T> {
        let stamp = Cell::new(self.tick());
        self.entries.insert(url, (value, stamp)).map(|(old, _)| old)
    }

    fn remove(&mut self, url: &str) -> Option<T> {
        self.entries.remove(url).map(|(old, _)| old)
    }

    fn evict_oldest(&mut self) -> T {
        let (url, _) = self.entries.iter().min_by_key(|(_, (_, stamp))| stamp.get())
            .expect("evict only from a full cache");
        self.remove(&url.clone()).expect("oldest poster exists")
    }
}

/// Share the compressed allocation with Rune and queue artwork workers.
/// Only the entries still in this cache count towards the byte limit.
#[derive(Default)]
pub(crate) struct PosterBytes {
    cache: PosterCache<Arc<[u8]>>,
    total: usize,
}

impl PosterBytes {
    pub(crate) fn get(&self, url: &str) -> Option<&Arc<[u8]>> {
        self.cache.get(url)
    }

    fn insert(&mut self, url: String, bytes: Arc<[u8]>) {
        if bytes.len() > IMAGE_BYTES_MAX {
            // A single uncacheable download must not flush the entire cache.
            if let Some(old) = self.cache.remove(&url) {
                self.total -= old.len();
            }
            return;
        }
        self.total += bytes.len();
        if let Some(old) = self.cache.insert(url, bytes) {
            self.total -= old.len();
        }
        while self.cache.entries.len() > IMAGE_BYTES_CAP || self.total > IMAGE_BYTES_MAX {
            self.total -= self.cache.evict_oldest().len();
        }
    }
}

/// One failed image fetch's retry bookkeeping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageFailure {
    pub attempts: u32,
    pub retry_at_ms: i64,
}

pub(crate) fn image_retry_delay_ms(attempts: u32) -> i64 {
    let factor = 4i64.saturating_pow(attempts.saturating_sub(1).min(8));
    IMAGE_RETRY_MS.saturating_mul(factor)
}

fn image_status_is_permanent(status: Option<u16>) -> bool {
    matches!(status, Some(s) if (400..500).contains(&s) && s != 408 && s != 429)
}

/// Record one failed fetch: permanent 4xx stop at once (except
/// timeout/rate-limit), other errors back off exponentially and stop
/// after [`IMAGE_MAX_ATTEMPTS`].
pub(crate) fn record_image_failure(
    failed: &mut HashMap<String, ImageFailure>,
    url: String,
    now_ms: i64,
    status: Option<u16>,
) {
    let attempts = failed
        .get(&url)
        .map(|f| f.attempts)
        .unwrap_or(0)
        .saturating_add(1)
        .min(IMAGE_MAX_ATTEMPTS);
    let attempts = if image_status_is_permanent(status) {
        IMAGE_MAX_ATTEMPTS
    } else {
        attempts
    };
    let retry_at_ms = if attempts >= IMAGE_MAX_ATTEMPTS {
        i64::MAX
    } else {
        now_ms.saturating_add(image_retry_delay_ms(attempts))
    };
    failed.insert(url, ImageFailure {
        attempts,
        retry_at_ms,
    });
}

/// Dart `cardImage` (cards.dart:32-42): posters use the primary
/// (episode -> series primary via `item.image`), thumbs prefer the
/// item's own wide screenshot/primary else thumb/backdrop/primary.
pub(crate) fn card_image_ref(item: &JellyfinItem, thumb: bool) -> Option<ImageRef> {
    if !thumb {
        return item.image(ImageType::Primary);
    }
    let own = item.own_image(ImageType::Primary, 0);
    let primary_is_wide = item.primary_image_aspect_ratio.unwrap_or(0.0) > 1.2
        || matches!(item.kind(), ItemKind::Episode | ItemKind::Video);
    if own.is_some() && primary_is_wide {
        return own;
    }
    item.image(ImageType::Thumb)
        .or_else(|| item.image(ImageType::Backdrop))
        .or_else(|| item.image(ImageType::Primary))
}

/// Dart SeriesPage `EpisodeTile` image chain (series_page.dart:430-435):
/// own primary, else thumb, else backdrop.
pub(crate) fn episode_tile_image_ref(item: &JellyfinItem) -> Option<ImageRef> {
    item.own_image(ImageType::Primary, 0)
        .or_else(|| item.image(ImageType::Thumb))
        .or_else(|| item.image(ImageType::Backdrop))
}

/// Dart details-panel episode row chain (details_panel.dart:448-451):
/// own primary, else thumb.
pub(crate) fn details_episode_image_ref(item: &JellyfinItem) -> Option<ImageRef> {
    item.own_image(ImageType::Primary, 0)
        .or_else(|| item.image(ImageType::Thumb))
}

/// Dart details banner chain (details_panel.dart:251-254):
/// backdrop -> thumb -> (episode: own primary) -> primary.
pub(crate) fn details_banner_ref(shown: &JellyfinItem, opened: &JellyfinItem) -> Option<ImageRef> {
    shown
        .image(ImageType::Backdrop)
        .or_else(|| shown.image(ImageType::Thumb))
        .or_else(|| if opened.kind() == ItemKind::Episode { opened.own_image(ImageType::Primary, 0) } else { None })
        .or_else(|| shown.image(ImageType::Primary))
}

/// Queue one image ref at a render [box_] (points) if unseen,
/// uncached, not in flight and not in failure backoff.
#[allow(clippy::too_many_arguments)]
fn consider_ref(
    base_url: &str,
    ref_: Option<ImageRef>,
    box_: ImageBox,
    scale: f32,
    seen: &mut HashSet<String>,
    images: &ImageMap,
    inflight: &HashMap<u64, (String, ImageBox)>,
    failed: &HashMap<String, ImageFailure>,
    now_ms: i64,
    wanted: &mut Vec<(String, ImageBox)>,
) {
    let Some(ref_) = ref_ else { return };
    let step = image_width_step(box_.width * scale);
    let url = JellyfinClient::image_url_at(base_url, &ref_, Some(step), None, IMAGE_QUALITY);
    if images.contains_key(&url) || inflight.values().any(|(u, _)| u == &url) {
        return;
    }
    if image_backoff_active(failed, &url, now_ms) || !seen.insert(url.clone()) {
        return;
    }
    wanted.push((url, box_));
}

/// Episode rows vary in height. Rune reports the rows near each scroll
/// viewport, so image work stays bounded even on very long seasons.
#[derive(Default)]
pub(crate) struct EpisodeViewport {
    visible: HashMap<String, usize>,
}

impl EpisodeViewport {
    pub(crate) fn update(&mut self, id: &str, index: usize, visible: bool) {
        if visible {
            self.visible.insert(id.to_owned(), index);
        } else {
            self.visible.remove(id);
        }
    }

    pub(crate) fn items<'a>(&'a self, episodes: &'a [JellyfinItem]) -> impl Iterator<Item = &'a JellyfinItem> {
        self.visible.iter().filter_map(move |(id, &index)| {
            // A refresh can reorder a mounted row without a new intersection.
            episodes.get(index).filter(|e| &e.id == id)
                .or_else(|| episodes.iter().find(|e| &e.id == id))
        })
    }
}

/// Series-page header backdrop box height at content width [content_w]
/// (`view/library.rs` header geometry).
pub(crate) fn series_backdrop_height(content_w: f32) -> f32 {
    (content_w * 0.28).clamp(220.0, 380.0)
}

/// Whether a failed image URL is still out of the queue (bounded
/// backoff active or attempts exhausted).
pub(crate) fn image_backoff_active(failed: &HashMap<String, ImageFailure>, url: &str, now_ms: i64) -> bool {
    failed
        .get(url)
        .is_some_and(|f| f.attempts >= IMAGE_MAX_ATTEMPTS || now_ms < f.retry_at_ms)
}

// -- library virtualization ranges ---------------------------------------
//
// The home rows' geometry, mirroring `view/library.rs` (headline
// line, gap 4, card picture + text block, spacer 16; card gap 12).
// Estimates carry a deliberate overscan (one row block vertically,
// one card horizontally) so font-metric drift cannot unmount a
// half-visible row. An unknown viewport (0 — before first layout)
// reports everything visible: the first frame mounts/fetches all,
// then the tracked ranges take over.

pub(crate) const CARD_GAP: f32 = 12.0;
/// Horizontal gutter of every Library body (left and right).
pub(crate) const LIBRARY_PAD_X: f32 = 20.0;
pub(crate) const LIBRARY_PAD_BOTTOM: f32 = 32.0;
/// Floating glass bar geometry (see `view::library_bar`): a centred
/// capsule capped at [LIBRARY_BAR_MAX_W] inside the pane gutters. A
/// wide Jellyfin pane puts source/chips and server/search/refresh on
/// one compact row; narrower panes (including chat-open) stack them
/// into two compact rows. Link/Files show the source segment alone in
/// a shrink-wrapped pill. Content scroll areas get the matching top
/// inset so the first row is clear at rest and scrolls beneath glass.
pub(crate) const BAR_TOP_MARGIN: f32 = 12.0;
pub(crate) const BAR_CONTENT_GAP: f32 = 12.0;
pub(crate) const LIBRARY_BAR_MAX_W: f32 = 1100.0;
pub(crate) const LIBRARY_BAR_SINGLE_ROW_MIN_PANE: f32 = 1160.0;
pub(crate) const LIBRARY_BAR_RADIUS: f32 = 20.0;
pub(crate) const LIBRARY_BAR_PAD_X: f32 = 10.0;
pub(crate) const LIBRARY_BAR_PAD_Y: f32 = 8.0;
pub(crate) const LIBRARY_BAR_ROW_GAP: f32 = 6.0;
pub(crate) const LIBRARY_BAR_ROW_H: f32 = 40.0;
pub(crate) const LIBRARY_BAR_SEARCH_H: f32 = 36.0;
pub(crate) const LIBRARY_BAR_SINGLE_H: f32 = LIBRARY_BAR_PAD_Y * 2.0 + LIBRARY_BAR_ROW_H;
pub(crate) const LIBRARY_BAR_STACKED_H: f32 =
    LIBRARY_BAR_PAD_Y * 2.0 + LIBRARY_BAR_ROW_H + LIBRARY_BAR_ROW_GAP + LIBRARY_BAR_SEARCH_H;
pub(crate) const LIBRARY_BAR_SIMPLE_H: f32 = LIBRARY_BAR_SINGLE_H;

pub(crate) fn library_bar_single_row(pane_w: f32) -> bool {
    pane_w >= LIBRARY_BAR_SINGLE_ROW_MIN_PANE
}

pub(crate) fn library_bar_width(pane_w: f32) -> f32 {
    (pane_w - 2.0 * LIBRARY_PAD_X).max(1.0).min(LIBRARY_BAR_MAX_W)
}

pub(crate) fn library_bar_height(pane_w: f32) -> f32 {
    if library_bar_single_row(pane_w) { LIBRARY_BAR_SINGLE_H } else { LIBRARY_BAR_STACKED_H }
}

pub(crate) fn jellyfin_top_inset(pane_w: f32) -> f32 {
    BAR_TOP_MARGIN + library_bar_height(pane_w) + BAR_CONTENT_GAP
}

pub(crate) fn simple_top_inset() -> f32 {
    BAR_TOP_MARGIN + LIBRARY_BAR_SIMPLE_H + BAR_CONTENT_GAP
}

/// Title row above a home section. Fixed height so the rendered rows
/// and the virtualization math share one exact block height.
pub(crate) const ROW_HEADLINE_H: f32 = 26.0;
pub(crate) const ROW_BLOCK_GAP: f32 = 4.0;
pub(crate) const ROW_SPACER_H: f32 = 16.0;
/// Title+subtitle block under a card picture (pt5 + 13pt + gap1 +
/// 12pt lines, rounded up). Cards take this full height so grid and
/// row geometry match `card_block_h` exactly.
pub(crate) const CARD_TEXT_H: f32 = 40.0;
/// Vertical overscan past the viewport edges (one poster block).
pub(crate) const V_OVERSCAN: f32 = 360.0;

pub(crate) fn card_block_h(thumb: bool) -> f32 {
    (if thumb { 146.0 } else { 225.0 }) + CARD_TEXT_H
}

/// Total height of one home row block (headline + cards + spacer,
/// internal gaps included).
pub(crate) fn row_block_total_h(thumb: bool) -> f32 {
    ROW_HEADLINE_H + ROW_BLOCK_GAP + card_block_h(thumb) + ROW_BLOCK_GAP + ROW_SPACER_H
}

/// Distance between consecutive home row block tops (the rows
/// column's own gap after a block's trailing spacer).
pub(crate) fn row_block_stride_h(thumb: bool) -> f32 {
    row_block_total_h(thumb) + ROW_BLOCK_GAP
}

/// Limit the initial mount too, before the first viewport report.
pub(crate) fn grid_rows(count: usize, pitch: f32, offset: f32, height: f32) -> std::ops::Range<usize> {
    let height = if height > 0.0 { height } else { 900.0 };
    let start = ((offset - V_OVERSCAN) / pitch).floor() as usize;
    let end = ((offset + height + V_OVERSCAN) / pitch).ceil() as usize;
    start.min(count)..end.min(count)
}

/// Whether the row block at [block_y] intersects the page viewport
/// `[view_y, view_y+view_h]` plus overscan. Unknown viewport
/// (`view_h <= 0`) → visible.
pub(crate) fn block_intersects(block_y: f32, block_h: f32, view_y: f32, view_h: f32) -> bool {
    if view_h <= 0.0 {
        return true;
    }
    block_y < view_y + view_h + V_OVERSCAN && block_y + block_h > view_y - V_OVERSCAN
}

/// Visible card index range `[start, end)` in a horizontal row:
/// cards intersecting the row viewport `[x, x+w]` from [cell]
/// (`[offset_x, offset_y, viewport_w, viewport_h]`) plus two cards
/// of overscan each side so fast wheel/drag/fling scrolling keeps
/// cards mounted ahead of the viewport. Unknown width → everything.
pub(crate) fn visible_card_range(count: usize, card_w: f32, cell: [f32; 4]) -> (usize, usize) {
    if count == 0 || cell[2] <= 0.0 || card_w <= 0.0 {
        return (0, count);
    }
    let pitch = card_w + CARD_GAP;
    let x0 = cell[0];
    let x1 = x0 + cell[2];
    let start = (((x0 - 2.0 * pitch) / pitch).floor() as i64).clamp(0, count as i64) as usize;
    let end = (((x1 + 2.0 * pitch) / pitch).ceil() as i64).clamp(0, count as i64) as usize;
    (start, end.max(start))
}

/// Encode a browse route stack as JSON (Dart `encodeBrowseStack`,
/// browse_scope.dart:56-100): only ids, names and the fields pages
/// start from; each page loads the full item itself.
pub(crate) fn encode_browse_stack(stack: &[BrowseRoute]) -> serde_json::Value {
    use serde_json::{Map, Value};
    fn item_json(item: &JellyfinItem) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("id".into(), Value::String(item.id.clone()));
        m.insert("name".into(), Value::String(item.name.clone()));
        m.insert("type".into(), Value::String(item.item_type.clone()));
        if item.is_folder {
            m.insert("isFolder".into(), Value::Bool(true));
        }
        if let Some(v) = &item.collection_type {
            m.insert("collectionType".into(), Value::String(v.clone()));
        }
        if let Some(v) = &item.series_id {
            m.insert("seriesId".into(), Value::String(v.clone()));
        }
        if let Some(v) = &item.series_name {
            m.insert("seriesName".into(), Value::String(v.clone()));
        }
        if let Some(v) = &item.season_id {
            m.insert("seasonId".into(), Value::String(v.clone()));
        }
        if let Some(v) = item.index_number {
            m.insert("indexNumber".into(), Value::from(v));
        }
        if let Some(v) = item.parent_index_number {
            m.insert("parentIndexNumber".into(), Value::from(v));
        }
        m
    }
    let list: Vec<Value> = stack
        .iter()
        .map(|route| match route {
            BrowseRoute::Home => {
                let mut m = Map::new();
                m.insert("r".into(), Value::String("home".into()));
                Value::Object(m)
            }
            BrowseRoute::Library(page) => {
                let mut m = item_json(&page.folder);
                m.insert("r".into(), Value::String("lib".into()));
                if page.sort != LibrarySort::Name {
                    let name = match page.sort {
                        LibrarySort::Added => "added",
                        LibrarySort::Premiere => "premiere",
                        LibrarySort::Rating => "rating",
                        LibrarySort::Random => "random",
                        LibrarySort::Name => "name",
                    };
                    m.insert("sort".into(), Value::String(name.into()));
                }
                Value::Object(m)
            }
            BrowseRoute::Series(page) => {
                let mut m = item_json(&page.series);
                m.insert("r".into(), Value::String("series".into()));
                if let Some(season) = &page.season_id {
                    m.insert("seasonId".into(), Value::String(season.clone()));
                }
                Value::Object(m)
            }
        })
        .collect();
    serde_json::Value::Array(list)
}

fn decode_item_json(e: &serde_json::Map<String, serde_json::Value>, is_series_route: bool) -> Option<JellyfinItem> {
    let s = |k: &str| -> Option<String> {
        e.get(k).and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(str::to_owned)
    };
    let id = s("id")?;
    let mut item = JellyfinItem::default();
    item.id = id;
    item.name = s("name").unwrap_or_default();
    item.item_type = s("type").unwrap_or_default();
    item.is_folder = e.get("isFolder").and_then(|v| v.as_bool()).unwrap_or(false);
    item.collection_type = s("collectionType");
    item.series_id = s("seriesId");
    item.series_name = s("seriesName");
    if !is_series_route {
        item.season_id = s("seasonId");
    }
    item.index_number = e.get("indexNumber").and_then(|v| v.as_i64());
    item.parent_index_number = e.get("parentIndexNumber").and_then(|v| v.as_i64());
    Some(item)
}

/// Inverse of [`encode_browse_stack`] (Dart `decodeBrowseStack`,
/// browse_scope.dart:71-87): always starts with Home; unknown routes
/// and duplicates are skipped; null when [raw] is not an array.
pub(crate) fn decode_browse_stack(raw: &serde_json::Value) -> Option<Vec<BrowseRoute>> {
    let list = raw.as_array()?;
    let mut out = vec![BrowseRoute::Home];
    for entry in list {
        let Some(e) = entry.as_object() else { return None };
        let route_kind = e.get("r").and_then(|v| v.as_str()).unwrap_or("");
        let route = match route_kind {
            "lib" => decode_item_json(e, false).map(|item| {
                let sort = LibrarySort::from_route_name(e.get("sort").and_then(|v| v.as_str()));
                BrowseRoute::Library(BrowsePageState::new(item, sort))
            }),
            "series" => decode_item_json(e, true).map(|item| {
                let season = e
                    .get("seasonId")
                    .and_then(|v| v.as_str())
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned);
                BrowseRoute::Series(SeriesPageState::new(String::new(), item, season))
            }),
            _ => None,
        };
        if let Some(route) = route {
            if out.iter().all(|r| r.key() != route.key()) {
                out.push(route);
            }
        }
    }
    Some(out)
}

impl State {
    /// Save the current server's route stack (Dart `_remember`,
    /// browse_scope.dart:207-210).
    pub(crate) fn remember_browse_location(&mut self) {
        let Some(server) = self.library_account_id() else { return };
        let encoded = encode_browse_stack(&self.browse_stack);
        if let Some(store) = &self.jellyfin_accounts {
            lock_store(store).save_browse_location(&server, encoded);
        }
    }

    /// Restore the current server's saved location (Dart `_restored`,
    /// browse_scope.dart:203-205): saved stack else Home. Called at
    /// startup and on server switch.
    pub(crate) fn restore_browse_location(&mut self) {
        let Some(server) = self.library_account_id() else {
            self.browse_stack = vec![BrowseRoute::Home];
            return;
        };
        let saved = self
            .jellyfin_accounts
            .as_ref()
            .and_then(|store| lock_store(store).browse_location(&server).cloned());
        let stack = saved
            .as_ref()
            .and_then(decode_browse_stack)
            .unwrap_or_else(|| vec![BrowseRoute::Home]);
        self.browse_stack = stack;
        if let Some(BrowseRoute::Series(page)) = self.browse_stack.last_mut() {
            page.server_id = server;
            page.loading = true;
        }
        if self.series_page().is_some() {
            self.load_series_top();
        }
    }

    /// Reconnect an expired account from the library status banner
    /// (Dart `showReconnectDialog` → JellyfinSignInPanel).
    pub(crate) fn reconnect_library_account(&mut self) {
        if let Some(server) = self.library_account_id() {
            self.open_jf_reconnect(&server);
        }
    }
}

// ---------------------------------------------------------------------
// State

impl State {
    /// The account the Library browses: the selector's pick, else
    /// the store default (None = no linked account).
    pub(crate) fn library_account_id(&self) -> Option<String> {
        if let Some(id) = &self.library_account {
            return Some(id.clone());
        }
        self.jellyfin_accounts.as_ref().and_then(|store| {
            lock_store(store).default_account().map(|a| a.server_id.clone())
        })
    }

    /// Read only public image routing and the banner flag in one lock.
    /// Details can belong to a different server from the selected library.
    fn poster_source(&self) -> Option<(String, bool)> {
        let server_id = self.details.as_ref().map(|d| d.server_id.as_str())
            .or(self.home_server.as_deref()).unwrap_or_default();
        let store = lock_store(self.jellyfin_accounts.as_ref()?);
        let source = store.account(server_id)?;
        let selected = match self.library_account.as_deref() {
            Some(id) if id == server_id => Some(source),
            Some(id) => store.account(id),
            None => store.default_account(),
        };
        let banner = selected.is_some_and(|a| a.expired)
            || (self.library_offline_error.is_some() && (selected.is_some() || self.library_account.is_some()));
        Some((source.base_url().to_owned(), banner))
    }

    /// A worker snapshot of account [server_id] (token rides along;
    /// never logged).
    pub(crate) fn account_snap(&self, server_id: &str) -> Option<AccountSnap> {
        let store = self.jellyfin_accounts.as_ref()?;
        let store = lock_store(store);
        let account = store.account(server_id)?;
        Some(AccountSnap {
            server_id: account.server_id.clone(),
            base_url: account.base_url().to_owned(),
            token: account.token.clone(),
            user_id: account.user_id.clone(),
            client_info: store.client_info(),
        })
    }

    fn selected_snap(&self) -> Option<AccountSnap> {
        let id = self.library_account_id()?;
        self.account_snap(&id)
    }

    /// Server switcher menu pick (Dart `BrowseController.switchServer`,
    /// browse_scope.dart:211-217): switch the browsed server, restore
    /// its saved stack, and clear the search (browser `_moved` clears
    /// search on any server/stack move).
    pub(crate) fn switch_library_account(&mut self, server_id: &str) {
        let exists = self
            .jellyfin_accounts
            .as_ref()
            .is_some_and(|store| lock_store(store).account(server_id).is_some());
        if !exists || self.library_account_id().as_deref() == Some(server_id) {
            return;
        }
        self.library_account = Some(server_id.to_owned());
        self.home = None;
        self.home_server = None;
        self.home_error = None;
        self.home_loading = false;
        self.library_offline_error = None;
        self.search_results.clear();
        self.search_error = None;
        self.search_loading = false;
        self.library_search_term = None;
        self.library_search = TextEdit::new("");
        self.library_search_debounce = None;
        self.library_search_typed = String::new();
        self.details_action_busy = None;
        self.details_action_error = None;
        self.details_action_retry = None;
        self.details_mark_pending = None;
        self.restore_browse_location();
    }

    /// "Manage servers…" in the server switcher: open Settings →
    /// Library & accounts (Dart `_openSettings(SettingsSection.library)`).
    pub(crate) fn open_manage_servers(&mut self) {
        self.settings_section = crate::state::SettingsSection::Library;
        self.select_tab(crate::state::ShellTab::Settings);
    }

    /// Refresh button (Dart browser.dart:349-353): drop the server's
    /// whole browse memo and rebuild Home, the open library stack,
    /// Search and the details panel (old pages reload in place).
    pub(crate) fn refresh_library(&mut self) {
        let server_id = self
            .home_server
            .clone()
            .or_else(|| self.details.as_ref().map(|d| d.server_id.clone()))
            .or_else(|| self.library_account_id());
        if let (Some(service), Some(id)) = (&self.jellyfin_service, &server_id) {
            service.invalidate_cache(id);
        }
        // Explicit refresh retries failed images (the negative cache
        // is session state, not a permanent ban); cached posters and
        // raw bytes stay so successful images are not refetched.
        self.image_failed_at.clear();
        self.jf_home_gen += 1;
        self.home = None;
        self.home_server = None;
        self.home_error = None;
        self.home_loading = false;
        for route in &mut self.browse_stack {
            match route {
                BrowseRoute::Library(page) => {
                    page.items.clear();
                    page.total = None;
                    page.error = None;
                    page.loading = false;
                }
                BrowseRoute::Series(page) => {
                    page.seasons.clear();
                    page.episodes.clear();
                    page.next = None;
                    page.error = None;
                    page.episodes_error = None;
                    page.loading = true;
                    page.episodes_loading = true;
                    page.episodes_season = None;
                }
                BrowseRoute::Home => {}
            }
        }
        if self.series_page().is_some() {
            self.load_series_top();
        }
        if let Some(term) = self.library_search_term.clone() {
            self.start_library_search(&term);
        } else {
            self.search_results.clear();
        }
        if let Some((server, item_id)) = self
            .details
            .as_ref()
            .map(|d| (d.server_id.clone(), d.item.id.clone()))
        {
            if let Some(d) = &mut self.details {
                d.error = None;
                d.loading = true;
            }
            self.jf_details_gen += 1;
            let generation = self.jf_details_gen;
            if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server)) {
                service.start_details(generation, snap, &item_id);
            }
        }
    }

    // -- browse stack (browse_scope.dart) ------------------------------

    /// The library page on top of the stack, if any.
    pub(crate) fn browse_page(&self) -> Option<&BrowsePageState> {
        match self.browse_stack.last() {
            Some(BrowseRoute::Library(page)) => Some(page),
            _ => None,
        }
    }

    fn browse_page_mut(&mut self) -> Option<&mut BrowsePageState> {
        match self.browse_stack.last_mut() {
            Some(BrowseRoute::Library(page)) => Some(page),
            _ => None,
        }
    }

    /// The series page on top of the stack, if any.
    pub(crate) fn series_page(&self) -> Option<&SeriesPageState> {
        match self.browse_stack.last() {
            Some(BrowseRoute::Series(page)) => Some(page),
            _ => None,
        }
    }

    fn series_page_mut(&mut self) -> Option<&mut SeriesPageState> {
        match self.browse_stack.last_mut() {
            Some(BrowseRoute::Series(page)) => Some(page),
            _ => None,
        }
    }

    /// The item id selected in the library (details panel): Dart
    /// `selectedItemId` (browse_scope.dart; used by the series page's
    /// episode tiles and next-button check).
    pub(crate) fn selected_item_id(&self) -> Option<&str> {
        self.details.as_ref().map(|d| d.item.id.as_str())
    }

    /// Open a series page (Dart `controller.open(SeriesRoute(...))`);
    /// a season card or an episode's "open show" passes its season.
    pub(crate) fn push_series(&mut self, server_id: &str, series: JellyfinItem, season_id: Option<String>) {
        let page = SeriesPageState::new(server_id.to_owned(), series, season_id);
        if self.browse_stack.last().is_some_and(|r| r.key() == page.key()) {
            return;
        }
        self.browse_stack.push(BrowseRoute::Series(page));
        self.remember_browse_location();
        self.load_series_top();
    }

    /// Open the show page from the details panel (`Open the show
    /// page`, item_actions.dart:200-218): a series' own page, an
    /// episode's page on its season, a season's page on that season.
    pub(crate) fn open_show_from_details(&mut self) {
        let Some(d) = &self.details else { return };
        let server_id = d.server_id.clone();
        let Some(subject) = self.details_subject() else { return };
        let (series, season_id) = match subject.kind() {
            ItemKind::Series => (subject.clone(), None),
            ItemKind::Season => {
                let series = d.series.clone().unwrap_or_else(|| {
                    let mut stub = subject.clone();
                    stub.id = subject.series_id.clone().unwrap_or_default();
                    stub.item_type = "Series".to_owned();
                    stub
                });
                (series, Some(subject.id.clone()))
            }
            ItemKind::Episode => {
                let series = d.series.clone().unwrap_or_else(|| {
                    let mut stub = JellyfinItem::default();
                    stub.id = subject.series_id.clone().unwrap_or_default();
                    stub.name = subject.series_name.clone().unwrap_or_default();
                    stub.item_type = "Series".to_owned();
                    stub.is_folder = true;
                    stub
                });
                (series, subject.season_id.clone())
            }
            _ => return,
        };
        self.push_series(&server_id, series, season_id);
    }

    /// Load (or reload) the series on top: `_SeriesData` (item +
    /// seasons + next-up) from the memo; fake answers land at once.
    pub(crate) fn load_series_top(&mut self) {
        let Some(page) = self.series_page().cloned() else { return };
        let server_id = page.server_id.clone();
        if let Some(fake) = &self.library_fake {
            let seasons = fake.details.seasons.clone();
            let next = fake.details.next.clone();
            let season_id = resolve_series_season(page.season_id.as_deref(), &seasons, next.as_ref());
            let episodes = if let Some(season) = &season_id {
                fake.series_episodes.get(season).cloned().unwrap_or_else(|| fake.episodes.clone())
            } else {
                Vec::new()
            };
            if let Some(p) = self.series_page_mut() {
                p.loading = false;
                p.error = None;
                p.seasons = seasons;
                p.next = next;
                p.season_id = season_id;
                p.episodes = episodes;
                p.episodes_loading = false;
                p.episodes_error = None;
                p.episodes_season = p.season_id.clone();
            }
            return;
        }
        self.jf_series_gen += 1;
        let generation = self.jf_series_gen;
        if let Some(p) = self.series_page_mut() {
            p.generation = generation;
            p.loading = true;
            p.error = None;
        }
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) {
            service.start_series(generation, snap, &page.series.id);
        } else if let Some(p) = self.series_page_mut() {
            p.loading = false;
            p.episodes_loading = false;
        }
    }

    fn apply_series_event(&mut self, generation: u64, result: Result<DetailsData, String>) -> bool {
        let Some(page) = self.series_page() else { return false };
        if page.generation != generation {
            return false;
        }
        match result {
            Ok(data) => {
                let DetailsData { item, seasons, next, .. } = data;
                let season_id = resolve_series_season(page.season_id.as_deref(), &seasons, next.as_ref());
                if let Some(p) = self.series_page_mut() {
                    p.loading = false;
                    p.error = None;
                    p.series = item;
                    p.seasons = seasons;
                    p.next = next;
                    p.season_id = season_id;
                }
                self.ensure_series_episodes();
                true
            }
            Err(e) => {
                if let Some(p) = self.series_page_mut() {
                    p.loading = false;
                    p.error = Some(e);
                }
                true
            }
        }
    }

    /// Start loading the selected season's episodes when the current
    /// list is not for that season yet (Dart `_EpisodeList` per
    /// season key, memoized under `episodes:<series>:<season>`).
    fn ensure_series_episodes(&mut self) {
        self.request_series_episodes(false);
    }

    fn request_series_episodes(&mut self, refresh: bool) {
        let Some(page) = self.series_page().cloned() else { return };
        let Some(season_id) = page.season_id.clone() else {
            if let Some(p) = self.series_page_mut() {
                p.episodes.clear();
                p.episodes_loading = false;
                p.episodes_season = None;
            }
            return;
        };
        if !refresh && page.episodes_season.as_deref() == Some(season_id.as_str())
            && (page.episodes_loading || !page.episodes.is_empty() || page.episodes_error.is_none())
        {
            return;
        }
        let server_id = page.server_id.clone();
        let series_id = page.series.id.clone();
        if let Some(fake) = &self.library_fake {
            let episodes = fake.series_episodes.get(&season_id).cloned().unwrap_or_else(|| fake.episodes.clone());
            if let Some(p) = self.series_page_mut() {
                p.episodes = episodes;
                p.episodes_loading = false;
                p.episodes_error = None;
                p.episodes_season = Some(season_id);
            }
            return;
        }
        self.jf_series_episodes_gen += 1;
        let generation = self.jf_series_episodes_gen;
        if let Some(p) = self.series_page_mut() {
            p.episodes_generation = generation;
            if p.episodes_season.as_deref() != Some(&season_id) { p.episodes.clear(); }
            p.episodes_loading = true;
            p.episodes_error = None;
            p.episodes_season = Some(season_id.clone());
        }
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) {
            service.start_series_episodes(generation, snap, &series_id, &season_id);
        } else if let Some(p) = self.series_page_mut() {
            p.episodes_loading = false;
        }
    }

    fn apply_series_episodes_event(&mut self, generation: u64, result: Result<Vec<JellyfinItem>, String>) -> bool {
        let Some(page) = self.series_page() else { return false };
        if page.episodes_generation != generation {
            return false;
        }
        match result {
            Ok(items) => {
                if let Some(p) = self.series_page_mut() {
                    p.episodes = items;
                    p.episodes_loading = false;
                    p.episodes_error = None;
                }
            }
            Err(e) => {
                if let Some(p) = self.series_page_mut() {
                    p.episodes_loading = false;
                    p.episodes_error = Some(e);
                }
            }
        }
        true
    }

    /// Season chip press (Dart `_seasonId = s.id`).
    pub(crate) fn select_series_season(&mut self, season_id: &str) {
        let Some(page) = self.series_page() else { return };
        if page.season_id.as_deref() == Some(season_id) {
            return;
        }
        if let Some(p) = self.series_page_mut() {
            p.season_id = Some(season_id.to_owned());
            p.episodes_season = None;
        }
        self.series_last_tap = None;
        self.ensure_series_episodes();
    }

    /// The episodes list Retry (Dart LoadError onRetry).
    pub(crate) fn retry_series_page(&mut self) {
        if let Some(p) = self.series_page_mut() {
            p.error = None;
            p.loading = true;
        }
        self.load_series_top();
    }

    pub(crate) fn retry_series_episodes(&mut self) {
        if let Some(p) = self.series_page_mut() {
            p.episodes_error = None;
            p.episodes_season = None;
        }
        self.ensure_series_episodes();
    }

    /// Toggle the series overview's 3-line clamp (Dart `_more`).
    pub(crate) fn toggle_series_overview(&mut self) {
        if let Some(p) = self.series_page_mut() {
            p.overview_more = !p.overview_more;
        }
    }

    /// Series-page `Next` button: selects the next episode in the
    /// details panel (`scope.onSelect(next)`, series_page.dart:247).
    pub(crate) fn select_series_next(&mut self) {
        let Some(page) = self.series_page() else { return };
        let Some(next) = page.next.clone() else { return };
        let server_id = page.server_id.clone();
        self.open_details(&server_id, &next.id);
    }

    /// Series-page episode tile tap (Dart `EpisodeTile._tap`,
    /// series_page.dart:369-379): first click selects the episode in
    /// the details panel; a second click on the same episode within
    /// 350 ms puts it up.
    pub(crate) fn series_episode_tap(&mut self, episode_id: &str, now: f64) {
        let Some(page) = self.series_page().cloned() else { return };
        let server_id = page.server_id.clone();
        let again = self
            .series_last_tap
            .as_ref()
            .is_some_and(|(id, at)| id == episode_id && now - *at < 0.35);
        self.series_last_tap = if again { None } else { Some((episode_id.to_owned(), now)) };
        if again {
            let item = page.episodes.iter().find(|e| e.id == episode_id).cloned();
            if let Some(item) = item {
                self.play_item_ref_on(&server_id, &item);
            }
        } else {
            self.open_details(&server_id, episode_id);
        }
    }

    /// The next episode of the series page (Dart `playableFor` for a
    /// series: next-up, else first unwatched, else first).
    pub(crate) fn series_playable(&self) -> Option<JellyfinItem> {
        let page = self.series_page()?;
        if let Some(next) = &page.next {
            return Some(
                page.episodes.iter().find(|e| e.id == next.id).cloned().unwrap_or_else(|| next.clone()),
            );
        }
        page.episodes
            .iter()
            .find(|e| !e.user_data.played)
            .cloned()
            .or_else(|| page.episodes.first().cloned())
    }

    pub(crate) fn series_in_continue(&self) -> bool {
        let Some(page) = self.series_page() else { return false };
        let key = continue_key(&page.series);
        self.continue_items().iter().any(|i| continue_key(i) == key)
    }

    /// Series header Mark watched/unwatched (subject = show).
    pub(crate) fn series_mark(&mut self, played: bool) {
        let Some(page) = self.series_page().cloned() else { return };
        let server_id = page.server_id.clone();
        if let Some(service) = &self.jellyfin_service {
            service.invalidate_cache(&server_id);
        }
        let mut data = page.series.user_data.clone();
        data.played = played;
        data.play_count = if played { 1 } else { 0 };
        data.playback_position_ticks = 0;
        data.unplayed_item_count = if played { Some(0) } else { data.unplayed_item_count };
        self.apply_played_local(&page.series.id, &data);
        if let Some(p) = self.series_page_mut() {
            p.series.user_data = data.clone();
            for season in &mut p.seasons {
                season.user_data.played = played;
                season.user_data.unplayed_item_count = if played { Some(0) } else { season.user_data.unplayed_item_count };
                season.user_data.play_count = if played { 1 } else { 0 };
            }
            for ep in &mut p.episodes {
                ep.user_data.played = played;
                ep.user_data.play_count = if played { ep.user_data.play_count.max(1) } else { 0 };
                ep.user_data.playback_position_ticks = 0;
            }
        }
        self.jf_marks.push((page.series.id.clone(), played));
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) {
            service.start_mark(snap, &page.series.id, played);
        }
    }

    /// Season chip's Mark watched/unwatched (subject = season).
    pub(crate) fn series_mark_season(&mut self, season_id: &str, played: bool) {
        let Some(page) = self.series_page().cloned() else { return };
        let server_id = page.server_id.clone();
        let Some(season) = page.seasons.iter().find(|s| s.id == season_id).cloned() else { return };
        if let Some(service) = &self.jellyfin_service {
            service.invalidate_cache(&server_id);
        }
        let mut data = season.user_data.clone();
        data.played = played;
        data.play_count = if played { 1 } else { 0 };
        data.playback_position_ticks = 0;
        data.unplayed_item_count = if played { Some(0) } else { None };
        self.apply_played_local(season_id, &data);
        if let Some(p) = self.series_page_mut() {
            if let Some(s) = p.seasons.iter_mut().find(|s| s.id == season_id) {
                s.user_data = data;
            }
            p.episodes.iter_mut().for_each(|ep| {
                ep.user_data.played = played;
                ep.user_data.play_count = if played { ep.user_data.play_count.max(1) } else { 0 };
                ep.user_data.playback_position_ticks = 0;
            });
        }
        self.jf_marks.push((season_id.to_owned(), played));
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) {
            service.start_mark(snap, season_id, played);
        }
    }

    /// Series header Add to queue: queues the playable episode
    /// (`playableFor` resolution). Returns an error text.
    pub(crate) fn series_add_to_queue(&mut self, now: f64) -> Result<(), String> {
        let Some(page) = self.series_page().cloned() else { return Ok(()) };
        let Some(item) = self.series_playable() else {
            return Err("nothing to play in there".to_owned());
        };
        self.queue_browsed_item(&page.server_id, &item, false, now)
    }

    /// Series header Remove from Continue (browse_scope.dart
    /// `removeFromContinue` on the show: dismiss its continue key and
    /// clear every resumable episode's position).
    pub(crate) fn series_remove_from_continue(&mut self) {
        let Some(page) = self.series_page().cloned() else { return };
        let server_id = page.server_id.clone();
        let key = continue_key(&page.series);
        let now_ms = crate::sync::now_ms();
        if let Some(store) = &self.jellyfin_accounts {
            lock_store(store).dismiss_continue(&server_id, &key, now_ms);
        }
        let mut resumable: Vec<String> = Vec::new();
        if let Some(home) = &self.home {
            for r in &home.resume {
                if continue_key(r) == key && r.user_data.is_resumable() {
                    resumable.push(r.id.clone());
                }
            }
        }
        for ep in &page.episodes {
            if ep.user_data.is_resumable() && !resumable.contains(&ep.id) {
                resumable.push(ep.id.clone());
            }
        }
        for id in &resumable {
            self.jf_cleared_resume.push(id.clone());
            if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) {
                let report = starsync_core::PlaybackReport { item_id: id.clone(), ..Default::default() };
                service.enqueue_report(snap, crate::jellyfin::progress::ReportKind::ClearResume, report);
            }
        }
        let mut clear = |item: &mut JellyfinItem| {
            if resumable.contains(&item.id) {
                item.user_data.playback_position_ticks = 0;
            }
        };
        if let Some(home) = &mut self.home {
            home.resume.iter_mut().for_each(&mut clear);
            home.next_up.iter_mut().for_each(&mut clear);
            for (_, _, items) in &mut home.latest {
                items.iter_mut().for_each(&mut clear);
            }
        }
        if let Some(p) = self.series_page_mut() {
            p.episodes.iter_mut().for_each(&mut clear);
            if let Some(next) = &mut p.next {
                clear(next);
            }
        }
        if let Some(d) = &mut self.details {
            clear(&mut d.item);
            if let Some(n) = &mut d.next {
                clear(n);
            }
            d.episodes.iter_mut().for_each(&mut clear);
        }
    }

    /// Home, then [route] (browse_scope.dart `openTop`: library chips).
    pub(crate) fn open_top_library(&mut self, folder: JellyfinItem, sort_name: Option<&str>) {
        let sort = LibrarySort::from_route_name(sort_name);
        self.browse_stack = vec![BrowseRoute::Home, BrowseRoute::Library(BrowsePageState::new(folder, sort))];
        self.remember_browse_location();
    }

    /// Push a library page unless it is already on top (`open`).
    pub(crate) fn push_library(&mut self, folder: JellyfinItem, sort_name: Option<&str>) {
        let sort = LibrarySort::from_route_name(sort_name);
        let page = BrowsePageState::new(folder, sort);
        if self.browse_stack.last().is_some_and(|r| r.key() == page.key()) {
            return;
        }
        self.browse_stack.push(BrowseRoute::Library(page));
        self.remember_browse_location();
    }

    pub(crate) fn browse_back(&mut self) -> bool {
        if self.browse_stack.len() <= 1 {
            return false;
        }
        self.browse_stack.pop();
        self.after_stack_move();
        true
    }

    pub(crate) fn browse_pop_to(&mut self, index: usize) {
        if index < self.browse_stack.len() {
            self.browse_stack.truncate(index + 1);
            self.after_stack_move();
        }
    }

    /// A pop landed on a page: reload a series page that has no data
    /// yet (restored or invalidated); remember the new location.
    fn after_stack_move(&mut self) {
        let server = self.library_account_id().unwrap_or_default();
        let mut needs_load = false;
        if let Some(BrowseRoute::Series(page)) = self.browse_stack.last_mut() {
            page.server_id = server;
            needs_load = page.seasons.is_empty() && !page.loading;
            if needs_load {
                page.loading = true;
            }
        }
        if needs_load {
            self.load_series_top();
        }
        self.remember_browse_location();
    }

    /// Return the Library tab to its main page (pressing the active
    /// Library tab): root Home rows, details panel closed, search
    /// cleared, and any Files show / file-details panel closed.
    pub(crate) fn reset_library_home(&mut self) {
        self.clear_library_search();
        self.close_details();
        self.close_file_details();
        self.close_files_show();
        self.series_last_tap = None;
        if self.browse_stack.len() > 1 {
            self.browse_pop_to(0);
        }
    }

    /// Click/Enter on a card (browse_scope.dart `activate`): playable
    /// items and series select (details panel); a season opens its
    /// series' page — the details panel on the series here, its
    /// seasons/episodes being the series page's body; libraries and
    /// folders open as browse pages.
    pub(crate) fn activate_card_item(&mut self, server_id: &str, item: &JellyfinItem) {
        if is_selectable(item) {
            self.open_details(server_id, &item.id);
            return;
        }
        if item.kind() == ItemKind::Season {
            // Dart `activate`: a season opens its series page on that
            // season (browse_scope.dart:449-455).
            let mut series = JellyfinItem::default();
            series.id = item.series_id.clone().unwrap_or_else(|| item.id.clone());
            series.name = item.series_name.clone().unwrap_or_else(|| item.name.clone());
            series.item_type = "Series".to_owned();
            series.is_folder = true;
            self.push_series(server_id, series, Some(item.id.clone()));
            return;
        }
        if item.is_folder || matches!(item.kind(), ItemKind::Folder | ItemKind::CollectionFolder) {
            self.push_library(item.clone(), None);
            return;
        }
        self.open_details(server_id, &item.id);
    }

    /// Restart the top page's paging from page 0 (sort/filter change).
    fn browse_reload(&mut self) {
        if let Some(page) = self.browse_page_mut() {
            page.items.clear();
            page.total = None;
            page.error = None;
            page.loading = false;
        }
        self.load_browse_page();
    }

    pub(crate) fn set_browse_sort(&mut self, sort: LibrarySort) {
        if let Some(page) = self.browse_page_mut() {
            page.sort = sort;
            page.descending = sort.natural_descending();
        } else {
            return;
        }
        self.browse_reload();
    }

    /// The sort menu's stand-in (Dart's MenuAnchor popup has no pin
    /// equivalent on Linux — `popup_menu` is a no-op here): press
    /// cycles Name → Date added → Release date → Rating → Random.
    pub(crate) fn cycle_browse_sort(&mut self) {
        let next = match self.browse_page().map(|p| p.sort) {
            Some(s) => {
                let idx = LibrarySort::ALL.iter().position(|x| *x == s).unwrap_or(0);
                LibrarySort::ALL[(idx + 1) % LibrarySort::ALL.len()]
            }
            None => return,
        };
        self.set_browse_sort(next);
    }

    /// Direction toggle; Random reshuffles (reloads) instead
    /// (library_page.dart:212-228).
    pub(crate) fn toggle_browse_direction(&mut self) {
        if let Some(page) = self.browse_page_mut() {
            if page.sort != LibrarySort::Random {
                page.descending = !page.descending;
            }
        } else {
            return;
        }
        self.browse_reload();
    }

    pub(crate) fn set_browse_unplayed(&mut self, on: bool) {
        if let Some(page) = self.browse_page_mut() {
            page.unplayed = on;
        } else {
            return;
        }
        self.browse_reload();
    }

    pub(crate) fn set_browse_favorites(&mut self, on: bool) {
        if let Some(page) = self.browse_page_mut() {
            page.favorites = on;
        } else {
            return;
        }
        self.browse_reload();
    }

    /// Load the next page of the top browse page (fake or worker).
    fn load_browse_page(&mut self) {
        self.request_browse_page(false);
    }

    fn request_browse_page(&mut self, replacing: bool) {
        let Some(page) = self.browse_page() else { return };
        if page.loading {
            return;
        }
        let start = if replacing { 0 } else { page.items.len() as i64 };
        let mut query = browse_query(page, start);
        let limit = if replacing { (page.items.len() as i64).max(LIBRARY_PAGE_SIZE) } else { LIBRARY_PAGE_SIZE };
        query.limit = Some(limit);
        let fake_result = self.library_fake.as_ref().map(|fake| {
            fake_browse_page(&fake.browse, page, start, limit)
        });
        self.jf_browse_gen += 1;
        let generation = self.jf_browse_gen;
        if let Some(page) = self.browse_page_mut() {
            page.loading = true;
            page.replacing = replacing;
            page.error = None;
            page.generation = generation;
        }
        if let Some(result) = fake_result {
            self.apply_browse_page(generation, Ok(result));
            return;
        }
        let server_id = self
            .home_server
            .clone()
            .or_else(|| self.library_account_id())
            .unwrap_or_default();
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) {
            service.start_browse_library(generation, snap, query);
        } else if let Some(page) = self.browse_page_mut() {
            page.loading = false;
        }
    }

    /// Append one landed page to the top browse page (generation
    /// guard; Dart `_loadMore`'s total rule: an empty page before the
    /// advertised end means the library shrank).
    fn apply_browse_page(&mut self, generation: u64, result: Result<starsync_core::ItemPage, String>) {
        let Some(page) = self.browse_page_mut() else { return };
        if page.generation != generation {
            return;
        }
        page.loading = false;
        match result {
            Ok(result) => {
                let empty = result.items.is_empty();
                if page.replacing { page.items.clear(); }
                page.items.extend(result.items);
                page.total = Some(if empty { page.items.len() as i64 } else { result.total_record_count });
            }
            Err(e) => {
                page.error = Some(e);
            }
        }
    }

    /// The error row's Retry (Dart LoadError): load the page again.
    pub(crate) fn retry_browse_page(&mut self) {
        if let Some(page) = self.browse_page_mut() {
            page.error = None;
            page.loading = false;
        }
        self.load_browse_page();
    }

    /// Per-poll browse work: first page on open, next page when the
    /// tracked scroll viewport nears the loaded edge (Dart builds a
    /// cell at `items.length - 40` to trigger the fetch).
    pub(crate) fn poll_browse_page(&mut self) -> bool {
        let Some(page) = self.browse_page() else { return false };
        if page.loading || page.error.is_some() {
            return false;
        }
        if page.items.is_empty() && page.total.is_none() {
            self.load_browse_page();
            return true;
        }
        let total = page.total.unwrap_or(0);
        if total > 0 && page.items.len() as i64 >= total {
            return false;
        }
        let thumb = page.folder.collection_type.as_deref() == Some("homevideos");
        let cell = self.scroll_values(&format!("browse:{}", page.folder.id));
        if cell[3] <= 0.0 {
            return false;
        }
        let min_w = if thumb { 260.0 } else { 150.0 };
        let cols = (((cell[2] + CARD_GAP) / (min_w + CARD_GAP)).floor() as i64).max(1) as usize;
        let rows = page.items.len().div_ceil(cols.max(1));
        let pitch = card_block_h(thumb) + CARD_GAP;
        let content_h = rows as f32 * card_block_h(thumb)
            + rows.saturating_sub(1) as f32 * CARD_GAP;
        let bottom = cell[1] + cell[3];
        if bottom >= content_h - 2.0 * pitch {
            self.load_browse_page();
            return true;
        }
        false
    }

    pub(crate) fn submit_library_search(&mut self) {
        let term = self.library_search.text.trim().to_owned();
        self.library_search_typed = term.clone();
        self.library_search_debounce = None;
        if term.is_empty() {
            self.clear_library_search();
            return;
        }
        self.library_search_term = Some(term.clone());
        self.start_library_search(&term);
    }

    /// The 300 ms debounce / type-ahead work (Dart browser.dart
    /// `_onSearchChanged`): any edit of the search field re-arms the
    /// timer; when it fires the term becomes the query and results
    /// refresh. Called from `poll_library` with the frame clock.
    fn poll_library_search_debounce(&mut self, now: f64, tx: &mut Tx) -> bool {
        let typed = self.library_search.text.trim().to_owned();
        let mut changed = false;
        if typed != self.library_search_typed {
            self.library_search_typed = typed.clone();
            self.library_search_debounce = Some(now + 0.3);
            self.search_error = None;
            changed = true;
        }
        let Some(deadline) = self.library_search_debounce else {
            return changed;
        };
        if now < deadline {
            tx.wake_after(std::time::Duration::from_secs_f64((deadline - now).max(0.0)));
            return changed;
        }
        self.library_search_debounce = None;
        let term = typed.clone();
        if term.is_empty() {
            if self.library_search_term.is_some() || self.search_error.is_some() || self.search_loading {
                self.library_search_term = None;
                self.search_results.clear();
                self.search_error = None;
                self.search_loading = false;
                changed = true;
            }
        } else if self.library_search_term.as_deref() != Some(term.as_str())
            || self.search_error.is_some()
        {
            self.library_search_term = Some(term.clone());
            self.start_library_search(&term);
            changed = true;
        }
        changed
    }

    fn start_library_search(&mut self, term: &str) {
        self.search_error = None;
        if let Some(fake) = &self.library_fake {
            self.search_results = fake.search.clone();
            self.search_loading = false;
            return;
        }
        self.search_loading = true;
        self.search_results.clear();
        self.jf_search_gen += 1;
        let generation = self.jf_search_gen;
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.selected_snap()) {
            service.start_search(generation, snap, term);
        } else {
            self.search_loading = false;
        }
    }

    /// LoadError's Retry (browse_scope.dart:438-440): run the
    /// current term's search again.
    pub(crate) fn retry_library_search(&mut self) {
        let Some(term) = self.library_search_term.clone() else { return };
        self.start_library_search(&term);
    }

    pub(crate) fn clear_library_search(&mut self) {
        self.library_search = TextEdit::new("");
        self.library_search_typed.clear();
        self.library_search_debounce = None;
        self.library_search_term = None;
        self.search_results.clear();
        self.search_loading = false;
        self.search_error = None;
        self.jf_search_gen += 1;
    }

    /// Retry a failed details load (LoadError's Retry): fetch the
    /// open item again on its server.
    pub(crate) fn retry_details_load(&mut self) {
        let Some(d) = &self.details else { return };
        let server_id = d.server_id.clone();
        let item_id = d.item.id.clone();
        self.open_details(&server_id, &item_id);
    }

    /// A card press: open the details panel for [item_id] on
    /// [server_id] (fetches the full item + seasons/next).
    pub(crate) fn open_details(&mut self, server_id: &str, item_id: &str) {
        self.details_action_busy = None;
        self.details_action_error = None;
        self.details_action_retry = None;
        self.details_mark_pending = None;
        if let Some(fake) = &self.library_fake {
            // Opening an episode item loads its series too (Dart
            // details_panel `_load`: item + item:<seriesId> + seasons
            // + next): the panel is the series panel with the episode
            // targeted.
            let data = if let Some(ep) = fake.episodes.iter().find(|e| e.id == item_id)
                .or_else(|| fake.series_episodes.values().flatten().find(|e| e.id == item_id)) {
                DetailsData {
                    item: ep.clone(),
                    series: Some(fake.details.item.clone()),
                    seasons: fake.details.seasons.clone(),
                    next: fake.details.next.clone(),
                }
            } else {
                fake.details.clone()
            };
            self.apply_details_data(server_id, data, fake.episodes.clone());
            return;
        }
        let item = self
            .find_browsed_item(item_id)
            .unwrap_or_else(|| JellyfinItem { id: item_id.to_owned(), ..JellyfinItem::default() });
        self.jf_details_gen += 1;
        let generation = self.jf_details_gen;
        self.details = Some(DetailsState {
            server_id: server_id.to_owned(),
            item,
            series: None,
            seasons: Vec::new(),
            episodes: Vec::new(),
            next: None,
            target_id: None,
            season_id: None,
            loading: true,
            error: None,
            last_tap: None,
        });
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(server_id)) {
            service.start_details(generation, snap, item_id);
        }
    }

    pub(crate) fn close_details(&mut self) {
        self.details = None;
        self.details_action_busy = None;
        self.details_action_error = None;
        self.details_action_retry = None;
        self.details_mark_pending = None;
    }

    /// Settings' recents: fill the join fields from a recent and
    /// open the popover (no dial — the popover's Join decides).
    pub(crate) fn open_join_with_recent(&mut self, index: usize) {
        let Some(recent) = self.settings.recents.get(index).cloned() else { return };
        if let Some((host, port)) = parse_address(&recent.address) {
            self.join_address = TextEdit::new(&host);
            self.join_port = TextEdit::new(port.to_string());
        }
        self.join_password = TextEdit::new(&recent.password);
        self.join_open = true;
    }

    /// Width step URL for [ref_] on [server_id] at render width
    /// [width_pt] (Dart `JellyfinImage` width step × dpr, quality 85).
    pub(crate) fn image_url_for(
        &self,
        server_id: &str,
        ref_: &ImageRef,
        width_pt: f32,
    ) -> Option<String> {
        let step = image_width_step(width_pt * self.render_scale.max(0.01));
        let base_url = lock_store(self.jellyfin_accounts.as_ref()?).account(server_id)?.base_url().to_owned();
        Some(JellyfinClient::image_url_for(&base_url, ref_, Some(step), None, IMAGE_QUALITY))
    }

    /// The details banner image URL (details_panel.dart:251-254, box
    /// width 400: backdrop → thumb → episode primary → primary).
    pub(crate) fn details_banner_url(&self) -> Option<String> {
        let d = self.details.as_ref()?;
        let shown = d.series.as_ref().unwrap_or(&d.item);
        let ref_ = details_banner_ref(shown, &d.item)?;
        self.image_url_for(&d.server_id, &ref_, 400.0)
    }

    fn find_browsed_item(&self, item_id: &str) -> Option<JellyfinItem> {
        let mut pool: Vec<&JellyfinItem> = Vec::new();
        if let Some(home) = &self.home {
            pool.extend(home.resume.iter());
            pool.extend(home.next_up.iter());
            for (_, _, items) in &home.latest {
                pool.extend(items.iter());
            }
        }
        pool.extend(self.search_results.iter());
        for route in &self.browse_stack {
            if let BrowseRoute::Library(page) = route {
                pool.extend(page.items.iter());
            }
        }
        pool.into_iter().find(|i| i.id == item_id).cloned()
    }

    fn apply_details_data(&mut self, server_id: &str, data: DetailsData, fake_episodes: Vec<JellyfinItem>) {
        let DetailsData { item, series, seasons, next } = data;
        let series = match item.kind() {
            ItemKind::Series => Some(item.clone()),
            ItemKind::Episode => series,
            _ => None,
        };
        // Dart `_body`: the opened episode is the preferred target and
        // its season wins the pick (details_panel.dart:210-217).
        let preferred = (item.kind() == ItemKind::Episode).then_some(&item);
        let season_id = pick_season(&seasons, next.as_ref(), preferred);
        let loading = season_id.is_some() && fake_episodes.is_empty() && self.library_fake.is_none();
        let series_id = if item.kind() == ItemKind::Series {
            Some(item.id.clone())
        } else {
            item.series_id.clone()
        };
        self.details = Some(DetailsState {
            server_id: server_id.to_owned(),
            item,
            series,
            seasons,
            episodes: fake_episodes,
            next,
            target_id: None,
            season_id: season_id.clone(),
            loading,
            error: None,
            last_tap: None,
        });
        if let (Some(season_id), Some(series_id)) = (season_id, series_id) {
            self.start_episodes(&series_id, &season_id);
        }
    }

    fn start_episodes(&mut self, series_id: &str, season_id: &str) {
        if let Some(fake) = &self.library_fake {
            if let Some(d) = &mut self.details {
                d.episodes = fake.episodes.clone();
                d.loading = false;
                d.season_id = Some(season_id.to_owned());
            }
            return;
        }
        self.jf_episodes_gen += 1;
        let generation = self.jf_episodes_gen;
        let server_id = self.details.as_ref().map(|d| d.server_id.clone()).unwrap_or_default();
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) {
            service.start_episodes(generation, snap, series_id, season_id);
        }
    }

    /// Season picker press.
    pub(crate) fn select_season(&mut self, season_id: &str) {
        let series_id = {
            let Some(d) = &mut self.details else { return };
            d.season_id = Some(season_id.to_owned());
            d.target_id = None;
            d.episodes.clear();
            d.loading = true;
            if d.item.kind() == ItemKind::Series { Some(d.item.id.clone()) } else { d.item.series_id.clone() }
        };
        if let Some(series_id) = series_id {
            self.start_episodes(&series_id, season_id);
        }
    }

    /// Episode row press (Dart `_tapEpisode`, details_panel.dart:157-164):
    /// a click only picks the row as the panel target (Play label and
    /// actions switch to it, the series list stays); a second click on
    /// the same episode within 350 ms puts it up. [now] is `Tx::clock`
    /// seconds. The old invented episode page is gone: the row stays
    /// mounted, so no fresh-down release guard is needed anymore.
    pub(crate) fn tap_episode(&mut self, episode_id: &str, now: f64) {
        self.diag(&format!("episode tap {episode_id}"));
        let again = self.details.as_ref().is_some_and(|d| {
            d.last_tap
                .as_ref()
                .is_some_and(|(id, at)| id == episode_id && now - *at < 0.35)
        });
        if let Some(d) = &mut self.details {
            d.target_id = Some(episode_id.to_owned());
            d.last_tap = if again { None } else { Some((episode_id.to_owned(), now)) };
        }
        if again {
            self.play_episode(episode_id);
        }
    }

    /// Right-click on an episode row: it becomes the panel target
    /// before its menu opens (Dart `_episodeMenu`, details_panel.dart:151-155).
    pub(crate) fn target_episode(&mut self, episode_id: &str) {
        if let Some(d) = &mut self.details {
            d.target_id = Some(episode_id.to_owned());
        }
    }

    /// The episode Play puts up (Dart details_panel `_body` target
    /// choice, :210-236): picked target, else the opened episode, else
    /// next-up, else first unwatched, else first.
    pub(crate) fn details_target(&self) -> Option<JellyfinItem> {
        let d = self.details.as_ref()?;
        let find = |id: &str| -> Option<JellyfinItem> {
            d.episodes.iter().find(|e| e.id == id).cloned()
                .or_else(|| (d.item.id == id).then(|| d.item.clone()))
                .or_else(|| d.next.as_ref().filter(|n| n.id == id).cloned())
        };
        if d.series.is_some() {
            if let Some(tid) = &d.target_id {
                if let Some(e) = find(tid) {
                    return Some(e);
                }
            }
            if d.item.kind() == ItemKind::Episode {
                if let Some(e) = find(&d.item.id) {
                    return Some(e);
                }
            }
            if let Some(next) = &d.next {
                if let Some(e) = find(&next.id) {
                    return Some(e);
                }
                return Some(next.clone());
            }
            return d
                .episodes
                .iter()
                .find(|e| !e.user_data.played)
                .cloned()
                .or_else(|| d.episodes.first().cloned());
        }
        if d.item.kind() == ItemKind::Episode {
            if let Some(tid) = &d.target_id {
                if let Some(e) = find(tid) {
                    return Some(e);
                }
            }
            return Some(d.item.clone());
        }
        is_playable(&d.item).then(|| d.item.clone())
    }

    /// The item whose actions the panel shows (Dart `subject`,
    /// details_panel.dart:268-274): a series' own (show-wide marks),
    /// an opened episode's targeted episode, else the item itself.
    pub(crate) fn details_subject(&self) -> Option<JellyfinItem> {
        let d = self.details.as_ref()?;
        match d.item.kind() {
            ItemKind::Series => Some(d.series.clone().unwrap_or_else(|| d.item.clone())),
            ItemKind::Episode => Some(self.details_target().unwrap_or_else(|| d.item.clone())),
            _ => Some(d.item.clone()),
        }
    }

    /// The item the panel shows (Dart `shown = d.series ?? d.item`).
    pub(crate) fn details_shown(&self) -> Option<&JellyfinItem> {
        let d = self.details.as_ref()?;
        Some(d.series.as_ref().unwrap_or(&d.item))
    }

    /// The show page an item belongs to (item_actions.dart `showIdOf`):
    /// a series' own, a season's or episode's series; none otherwise.
    pub(crate) fn show_id_of(item: &JellyfinItem) -> Option<String> {
        match item.kind() {
            ItemKind::Series => Some(item.id.clone()),
            ItemKind::Season | ItemKind::Episode => item.series_id.clone(),
            _ => None,
        }
    }

    /// The details subject's show id (for `Open the show page`).
    pub(crate) fn details_show_id(&self) -> Option<String> {
        let subject = self.details_subject()?;
        Self::show_id_of(&subject)
    }

    /// Whether the details subject's show page is open (`onShowPage`,
    /// item_actions.dart:151-155).
    pub(crate) fn details_on_show_page(&self) -> bool {
        let Some(show) = self.details_show_id() else { return false };
        let Some(d) = &self.details else { return false };
        if self.library_account_id().as_deref() != Some(d.server_id.as_str()) {
            return false;
        }
        self.series_page().is_some_and(|page| page.series.id == show)
    }

    /// The item Play / Add to queue act on (Dart `to = playable ?? subject`),
    /// target episode for a series panel, item for a movie.
    pub(crate) fn details_action_target(&self) -> Option<JellyfinItem> {
        let d = self.details.as_ref()?;
        if d.series.is_some() {
            self.details_target()
        } else if is_playable(&d.item) {
            Some(d.item.clone())
        } else {
            self.details_subject()
        }
    }

    /// Play from the details panel: swap the playable/target item
    /// up through the existing Jellyfin ref path (own account
    /// direct / relayed ref — the sink resolves). Without a sync
    /// session there is nowhere to put it up (no embedded server);
    /// the panel says so in plain words.
    pub(crate) fn play_details(&mut self) {
        let Some(target) = self.details_target() else { return };
        self.play_item_ref(&target);
    }

    pub(crate) fn play_episode(&mut self, episode_id: &str) {
        let Some(item) = self.details.as_ref().and_then(|d| {
            d.episodes.iter().find(|e| e.id == episode_id).cloned().or_else(|| {
                (d.item.id == episode_id || d.next.as_ref().is_some_and(|n| n.id == episode_id))
                    .then(|| {
                        if d.item.id == episode_id {
                            d.item.clone()
                        } else {
                            d.next.clone().unwrap()
                        }
                    })
            })
        }) else {
            return;
        };
        self.play_item_ref(&item);
    }

    fn play_item_ref(&mut self, item: &JellyfinItem) {
        let server_id = self
            .details
            .as_ref()
            .map(|d| d.server_id.clone())
            .or_else(|| self.library_account_id())
            .unwrap_or_default();
        self.play_item_ref_on(&server_id, item);
    }

    pub(crate) fn play_item_ref_on(&mut self, server_id: &str, item: &JellyfinItem) {
        if self.sync.is_none() {
            if let Some(d) = &mut self.details {
                d.error = Some("Connect to a server first — then Play puts this up for everyone there.".to_owned());
            }
            return;
        }
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.play_library_item(server_id, item, crate::sync::now_ms());
            self.send_msgs(msgs);
        }
        // Send-side art (Dart `_sendArt` jellyfin branch).
        if let Some((poster, banner)) = self.jellyfin_art_urls(server_id, item) {
            if poster.is_some() || banner.is_some() {
                self.note_pending_art(crate::state::art::ArtKind::Urls { poster, banner });
            }
        }
        self.media_opened = true;
        self.details = None;
    }

    /// Run one details-panel action with per-action busy state, error
    /// line and Retry (Dart details_panel `_run` + our Retry button).
    pub(crate) fn run_details_action(
        &mut self,
        server_id: &str,
        item: &JellyfinItem,
        action: crate::state::menu::JellyfinAction,
        now: f64,
        tx: &mut Tx,
    ) {
        use crate::state::menu::JellyfinAction;
        if self.details_action_busy.is_some() {
            return;
        }
        let waits = !matches!(
            action,
            JellyfinAction::CopyTitle | JellyfinAction::OpenInJellyfin | JellyfinAction::OpenShow
        );
        if waits {
            self.details_action_busy = Some(action);
            self.details_action_error = None;
            self.details_action_retry = None;
        }
        let mut error: Option<String> = None;
        match action {
            JellyfinAction::PutUp => {
                if self.sync.is_none() {
                    error = Some(
                        "Connect to a server first — then Play puts this up for everyone there."
                            .to_owned(),
                    );
                } else {
                    self.play_item_ref_on(server_id, item);
                }
            }
            JellyfinAction::AddToQueue | JellyfinAction::PlayNext => {
                let next = action == JellyfinAction::PlayNext;
                if let Err(e) = self.queue_browsed_item(server_id, item, next, now) {
                    error = Some(e);
                }
            }
            JellyfinAction::MarkWatched | JellyfinAction::MarkUnwatched => {
                let played = action == JellyfinAction::MarkWatched;
                if item.kind() == ItemKind::Series {
                    self.confirm_show_mark = Some(crate::state::menu::ShowMarkConfirm {
                        server_id: server_id.to_owned(),
                        item: item.clone(),
                        played,
                    });
                } else {
                    self.details_mark_pending = Some((item.clone(), HashMap::new()));
                    self.mark_item(server_id, item, played);
                }
            }
            JellyfinAction::RemoveFromContinue => {
                self.remove_from_continue_item(server_id, item);
            }
            JellyfinAction::OpenShow => {
                self.open_show_item(server_id, item);
            }
            JellyfinAction::CopyTitle => {
                let text = crate::state::menu::jellyfin_copy_title(item);
                self.pasteboard.copy_text(tx, text, Box::new(|s: &mut State, res, tx| {
                    if res.is_ok() {
                        s.show_toast_at(tx.clock(), "Title copied");
                    }
                }));
            }
            JellyfinAction::OpenInJellyfin => {
                if let Some(snap) = self.account_snap(server_id) {
                    let url = starsync_core::jellyfin::jellyfin_web_url(&snap.base_url, &item.id, Some(server_id));
                    self.open_url_external(&url);
                } else {
                    error = Some("that Jellyfin server is not linked any more".to_owned());
                }
            }
        }
        if let Some(e) = error {
            self.details_action_error = Some(e);
            self.details_action_retry = Some((action, item.clone()));
        }
        // Asynchronous marks keep the busy flag until `poll_marks`
        // answers (or stay busy for a series' confirm dialog only
        // while the modal is up; nothing awaits behind it).
        let mark_waiting = matches!(action, JellyfinAction::MarkWatched | JellyfinAction::MarkUnwatched)
            && item.kind() != ItemKind::Series
            && self.jellyfin_service.is_some()
            && self.account_snap(server_id).is_some()
            && self.details_action_error.is_none();
        if waits && !mark_waiting {
            self.details_action_busy = None;
        }
        if matches!(action, JellyfinAction::MarkWatched | JellyfinAction::MarkUnwatched)
            && !mark_waiting
        {
            self.details_mark_pending = None;
        }
    }

    /// Retry the last failed details action.
    pub(crate) fn retry_details_action(&mut self, tx: &mut Tx) {
        let Some((action, item)) = self.details_action_retry.take() else { return };
        let Some(d) = &self.details else { return };
        let server_id = d.server_id.clone();
        let now = tx.clock();
        self.run_details_action(&server_id, &item, action, now, tx);
    }

    /// Land one mark result (from `poll_marks` or tests): optimistic
    /// local mark on success, rollback + error + Retry for the open
    /// details panel on failure.
    pub(crate) fn apply_mark_result(
        &mut self,
        item_id: &str,
        played: bool,
        result: Result<JfUserData, crate::jellyfin::client::JellyfinError>,
    ) -> bool {
        match result {
            Ok(user_data) => {
                self.apply_played_local(item_id, &user_data);
                if let Some((pending, _)) = &self.details_mark_pending {
                    if pending.id == item_id {
                        self.details_mark_pending = None;
                        self.details_action_busy = None;
                        self.details_action_error = None;
                        self.details_action_retry = None;
                    }
                }
                true
            }
            Err(e) => {
                let mut changed = false;
                let is_pending = self
                    .details_mark_pending
                    .as_ref()
                    .is_some_and(|(pending, _)| pending.id == item_id);
                if is_pending {
                    let (item, prev) = self.details_mark_pending.take().unwrap();
                    if self
                        .jf_marks
                        .last()
                        .is_some_and(|(id, mark)| id == item_id && *mark == played)
                    {
                        self.jf_marks.pop();
                    }
                    self.visit_loaded_items(|candidate| {
                        if let Some(data) = prev.get(&candidate.id) {
                            candidate.user_data = data.clone();
                        }
                    });
                    let message = if e.is_unauthorized() {
                        "Jellyfin sign-in expired".to_owned()
                    } else {
                        short_error(&e.message)
                    };
                    let action = if played {
                        crate::state::menu::JellyfinAction::MarkWatched
                    } else {
                        crate::state::menu::JellyfinAction::MarkUnwatched
                    };
                    self.details_action_error = Some(message);
                    self.details_action_retry = Some((action, item));
                    self.details_action_busy = None;
                    changed = true;
                } else {
                    self.show_toast_at(self.ui_clock, short_error(&e.message));
                    changed = true;
                }
                changed
            }
        }
    }

    /// Mark played/unplayed on the panel subject (Dart `subject`: a
    /// show's marks are the whole show's, an opened episode's its
    /// own — details_panel.dart:268-274). Applied locally at once
    /// (Dart `marked`), reported off-thread; cached lists invalidate.
    pub(crate) fn mark_details(&mut self, played: bool) {
        let Some(subject) = self.details_subject() else { return };
        let subject_id = subject.id.clone();
        let server_id = self.details.as_ref().map(|d| d.server_id.clone()).unwrap_or_default();
        if let Some(service) = &self.jellyfin_service {
            service.invalidate_cache(&server_id);
        }
        let data = JfUserData { played, play_count: if played { 1 } else { 0 }, ..subject.user_data.clone() };
        self.apply_played_local(&subject_id, &data);
        // A show's mark covers its seasons/episodes locally too (Dart
        // `marked` applies item/season/series ids; lists reload after).
        if let Some(d) = &mut self.details {
            if d.item.kind() == ItemKind::Series || d.series.as_ref().is_some_and(|s| s.id == subject_id) {
                for season in &mut d.seasons {
                    season.user_data.played = played;
                    season.user_data.unplayed_item_count = if played { Some(0) } else { season.user_data.unplayed_item_count };
                }
                for ep in &mut d.episodes {
                    if ep.series_id.as_deref() == Some(subject_id.as_str()) || d.item.kind() == ItemKind::Series {
                        ep.user_data.played = played;
                        ep.user_data.play_count = if played { ep.user_data.play_count.max(1) } else { 0 };
                        ep.user_data.playback_position_ticks = 0;
                    }
                }
                if let Some(series) = &mut d.series {
                    if series.id == subject_id {
                        series.user_data.played = played;
                        series.user_data.unplayed_item_count = if played { Some(0) } else { None };
                        series.user_data.play_count = if played { 1 } else { 0 };
                    }
                }
                if d.item.kind() == ItemKind::Series && d.item.id == subject_id {
                    d.item.user_data.played = played;
                    d.item.user_data.unplayed_item_count = if played { Some(0) } else { None };
                }
            }
        }
        self.jf_marks.push((subject_id.clone(), played));
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) {
            service.start_mark(snap, &subject_id, played);
        }
    }

    pub(crate) fn apply_played_local(&mut self, item_id: &str, user_data: &JfUserData) {
        self.visit_loaded_items(|item| {
            if item.id == item_id {
                item.user_data = user_data.clone();
            }
        });
    }

    // -- Link tab -----------------------------------------------------

    /// The URL's host without `www.` (Dart `_host`,
    /// library_link.dart:243).
    pub(crate) fn link_host(url: &str) -> String {
        let host = url
            .split("://")
            .nth(1)
            .unwrap_or(url)
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .split('@')
            .last()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("");
        host.strip_prefix("www.").unwrap_or(host).to_owned()
    }

    /// What a probed link is for the preview card (Dart
    /// `previewLink`, library_link.dart:256-287): a Jellyfin link
    /// needs no probe; a media file shows its name + host; a page
    /// shows yt-dlp's title/uploader/duration/thumb; an unopenable
    /// link carries its problem in plain words.
    pub(crate) fn link_preview_from_outcome(
        url: &str,
        outcome: &crate::media::ProbeOutcome,
    ) -> Option<LinkPreviewState> {
        let trimmed = url.trim();
        let rest = trimmed.split("://").nth(1)?;
        if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) || rest.is_empty() {
            return None;
        }
        let host = Self::link_host(trimmed);
        if host.is_empty() {
            return None;
        }
        if starsync_core::parse_jellyfin_link(trimmed).is_some() {
            return Some(LinkPreviewState {
                title: host.clone(),
                subtitle: format!("{host} · Jellyfin"),
                thumb: None,
                problem: None,
            });
        }
        let label = super::link_swap_name(trimmed);
        match outcome {
            crate::media::ProbeOutcome::Failed(text) => Some(LinkPreviewState {
                title: label,
                subtitle: format!("{host} · {text}"),
                thumb: None,
                problem: Some(text.clone()),
            }),
            crate::media::ProbeOutcome::Probed(link) => {
                if !link.is_page {
                    return Some(LinkPreviewState {
                        title: label,
                        subtitle: host,
                        thumb: None,
                        problem: None,
                    });
                }
                if link.tracks.is_empty() {
                    let title = if link.title.is_empty() { host.clone() } else { link.title.clone() };
                    let title = if starsync_core::has_media_extension(trimmed) { label } else { title };
                    return Some(LinkPreviewState {
                        subtitle: format!("{host} · Not a video"),
                        title,
                        thumb: None,
                        problem: Some("Not a video".to_owned()),
                    });
                }
                let mut parts = vec![host];
                if !link.uploader.is_empty() {
                    parts.push(link.uploader.clone());
                }
                if let Some(d) = link.duration.filter(|d| *d > 0.0) {
                    parts.push(starsync_core::clock_text(d));
                }
                Some(LinkPreviewState {
                    title: if link.title.is_empty() { parts[0].clone() } else { link.title.clone() },
                    subtitle: parts.join(" · "),
                    thumb: link.thumbnail.clone(),
                    problem: None,
                })
            }
        }
    }

    /// What [url] was found to be before: the kept preview, else
    /// what its Recent card showed, else a Jellyfin link's
    /// no-probe preview (Dart `_known` + `previewLink`'s JF branch).
    /// Returns the preview and when it was found (epoch ms).
    pub(crate) fn known_link_preview(&self, url: &str) -> Option<(LinkPreviewState, i64)> {
        if let Some(p) = self.settings.link_preview(url) {
            return Some((
                LinkPreviewState {
                    title: p.title.clone(),
                    subtitle: p.subtitle.clone(),
                    thumb: p.thumb.clone(),
                    problem: None,
                },
                p.at_ms,
            ));
        }
        if let Some(recent) = self.settings.recent_links.iter().find(|l| l.url == url) {
            return Some((
                LinkPreviewState {
                    title: recent.title.clone(),
                    subtitle: recent.subtitle.clone().unwrap_or_else(|| Self::link_host(url)),
                    thumb: recent.thumb.clone(),
                    problem: None,
                },
                recent.at_ms,
            ));
        }
        if starsync_core::parse_jellyfin_link(url).is_some() {
            let host = Self::link_host(url);
            return Some((
                LinkPreviewState {
                    title: host.clone(),
                    subtitle: format!("{host} · Jellyfin"),
                    thumb: None,
                    problem: None,
                },
                crate::sync::now_ms(),
            ));
        }
        None
    }

    /// Create the preview resolver once (windowed `setup` calls
    /// this; tests inject a fake by setting the field directly, so
    /// no test ever spawns a real yt-dlp probe).
    pub(crate) fn ensure_preview_opener(&mut self) {
        if self.preview_opener.is_some() {
            return;
        }
        let waker = self.waker.clone().unwrap_or_else(|| std::sync::Arc::new(|| {}) as rune::Waker);
        let mut opener: Box<dyn crate::media::MediaOpener> =
            Box::new(crate::media::YtDlpResolver::new(waker));
        let (file, browser) = Self::resolver_cookies(self.cookie_source().as_ref());
        opener.set_cookies(file, browser);
        self.preview_opener = Some(opener);
    }

    fn cancel_link_preview(&mut self) {
        if self.link_preview_inflight {
            self.link_preview_inflight = false;
            if let Some(opener) = &mut self.preview_opener {
                opener.cancel_preview();
            }
        }
    }

    /// Link-field preview work (Dart `_typed`/`_preview`/`_refresh`):
    /// a kept preview shows at once (a stale one refreshes behind
    /// it); a new URL probes after the 350 ms debounce.
    pub(crate) fn poll_link_preview(&mut self, now: f64) -> bool {
        let mut changed = false;
        let url = self.link_text.text.trim().to_owned();
        if url != self.link_preview_seen_url {
            self.link_preview_seen_url = url.clone();
            self.link_preview_changed_at = now;
            self.link_preview_url = url.clone();
            self.cancel_link_preview();
            self.link_note = None;
            self.link_can_force = false;
            self.link_busy = false;
            self.link_open_pending = None;
            self.link_queue_pending = false;
            match self.known_link_preview(&url) {
                Some((preview, at)) => {
                    self.link_preview_at_ms = at;
                    self.link_preview = Some(preview);
                    self.link_preview_loading = false;
                }
                None => {
                    self.link_preview = None;
                    self.link_preview_at_ms = 0;
                    self.link_preview_loading = !url.is_empty();
                }
            }
            changed = true;
        }
        // This opener belongs only to the preview. Drain stale answers
        // even after clearing the field, without forwarding them to swaps.
        if let Some(opener) = &mut self.preview_opener {
            let outcomes = opener.poll_probes();
            for (generation, outcome) in outcomes {
                if !self.link_preview_inflight || generation != self.link_preview_seq {
                    continue;
                }
                self.link_preview_inflight = false;
                self.link_preview_loading = false;
                changed = true;
                let fresh = url == self.link_preview_url;
                if fresh {
                    if let Some(preview) = Self::link_preview_from_outcome(&url, &outcome) {
                        let keep_old = matches!(outcome, crate::media::ProbeOutcome::Failed(_))
                            && self.link_preview.is_some()
                            && self.link_preview_at_ms > 0
                            && crate::sync::now_ms() - self.link_preview_at_ms
                                > crate::state::settings::LINK_PREVIEW_FRESH_MS;
                        if !keep_old {
                            let at_ms = crate::sync::now_ms();
                            self.link_preview_at_ms = at_ms;
                            if preview.problem.is_none() {
                                self.settings.put_link_preview(
                                    &url,
                                    crate::state::settings::StoredLinkPreview {
                                        title: preview.title.clone(),
                                        subtitle: preview.subtitle.clone(),
                                        thumb: preview.thumb.clone(),
                                        at_ms,
                                    },
                                );
                            } else {
                                self.settings.forget_link_preview(&url);
                            }
                            self.link_preview = Some(preview);
                        }
                    }
                }
                // An Open pressed while the preview was still being
                // probed continues here once it answers (Dart `_go`
                // awaits previewLink before putting up).
                if self.link_open_pending.as_deref() == Some(url.as_str()) {
                    let pending = self.link_open_pending.take();
                    let _ = pending;
                    let problem = self.link_preview.as_ref().and_then(|p| p.problem.clone());
                    if let Some(problem) = problem {
                        self.link_note = Some(problem.clone());
                        self.link_can_force = true;
                        self.link_busy = false;
                        if !self.link_page_visible() {
                            self.show_toast_at(now, problem);
                        }
                    } else {
                        self.link_busy = false;
                        self.submit_library_link_open(&url);
                    }
                    changed = true;
                }
            }
        }
        // Debounce, then probe (or refresh a stale kept preview).
        if !url.is_empty()
            && !self.link_preview_inflight
            && url == self.link_preview_seen_url
            && now - self.link_preview_changed_at >= 0.35
        {
            let needs_probe = match &self.link_preview {
                None => starsync_core::parse_jellyfin_link(&url).is_none(),
                Some(_) => {
                    self.link_preview_at_ms > 0
                        && crate::sync::now_ms() - self.link_preview_at_ms
                            > crate::state::settings::LINK_PREVIEW_FRESH_MS
                }
            };
            if needs_probe && self.preview_opener.is_none() {
                // No resolver here (tests without an injected
                // opener): the card keeps its fallback texts.
                self.link_preview_loading = false;
            }
            if needs_probe && self.preview_opener.is_some() {
                self.link_preview_seq += 1;
                let generation = self.link_preview_seq;
                self.link_preview_inflight = true;
                self.link_preview_loading = self.link_preview.is_none();
                if let Some(opener) = &mut self.preview_opener {
                    opener.start_preview(&url, generation);
                }
                changed = true;
            }
        }
        changed
    }

    /// Remember a just-put-up link as a Recent with what it showed
    /// (Dart `recentLinkFor`): the current preview when it matches,
    /// else the kept preview, else the URL's tail as title.
    pub(crate) fn remember_put_up_link(&mut self, url: &str) {
        let url = url.trim();
        if url.is_empty() {
            return;
        }
        let (title, thumb, subtitle) = if self.link_preview_url == url {
            match &self.link_preview {
                Some(p) => (
                    p.title.clone(),
                    p.thumb.clone(),
                    if p.problem.is_none() { Some(p.subtitle.clone()) } else { None },
                ),
                None => (super::link_swap_name(url), None, None),
            }
        } else if let Some((p, _)) = self.known_link_preview(url) {
            (p.title, p.thumb, Some(p.subtitle))
        } else {
            (super::link_swap_name(url), None, None)
        };
        self.settings
            .add_recent_link(url, &title, thumb, subtitle, crate::sync::now_ms());
    }

    /// Request preview / recent link thumbnails through the shared
    /// image pool (Dart `Image.network` on the Link page; the port's
    /// `_Thumb` previously read only the cache so they stayed
    /// placeholders forever). Called from `poll_library`.
    fn request_link_images(&mut self) -> bool {
        if self.tab != crate::state::ShellTab::Library
            || self.library_source != LibrarySource::Link
            || self.player_mode() == crate::state::PlayerMode::Full
        {
            return false;
        }
        let Some(service) = self.jellyfin_service.clone() else { return false };
        let scale = self.render_scale.max(0.01);
        let now_ms = crate::sync::now_ms();
        let mut wanted: Vec<(String, ImageBox)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let consider_url = |url: &str,
                            box_: ImageBox,
                            seen: &mut HashSet<String>,
                            images: &ImageMap,
                            inflight: &HashMap<u64, (String, ImageBox)>,
                            failed: &HashMap<String, ImageFailure>,
                            now_ms: i64,
                            wanted: &mut Vec<(String, ImageBox)>| {
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return;
            }
            if !seen.insert(url.to_owned()) {
                return;
            }
            if images.contains_key(url) || inflight.values().any(|(u, _)| u == url) {
                return;
            }
            if image_backoff_active(failed, url, now_ms) {
                return;
            }
            wanted.push((url.to_owned(), box_));
        };
        let current = self.link_text.text.trim();
        if !current.is_empty() && current == self.link_preview_url {
            if let Some(thumb) = self.link_preview.as_ref().and_then(|p| p.thumb.as_deref()) {
                consider_url(
                    thumb, ImageBox::new(160.0, 90.0), &mut seen, &self.images, &self.image_inflight,
                    &self.image_failed_at, now_ms, &mut wanted,
                );
            }
        }
        for link in &self.settings.recent_links {
            if let Some(thumb) = link.thumb.as_deref() {
                consider_url(
                    thumb, ImageBox::new(240.0, 135.0), &mut seen, &self.images, &self.image_inflight,
                    &self.image_failed_at, now_ms, &mut wanted,
                );
            }
        }
        let mut changed = false;
        for (url, box_) in wanted {
            if let Some(bytes) = self.image_bytes.get(&url).cloned() {
                if let Some(cache) = &self.image_cache {
                    let image = load_image_scaled(cache, bytes, box_, scale);
                    self.insert_image(url, image);
                    changed = true;
                }
                continue;
            }
            if self.image_inflight.len() >= 12 {
                break;
            }
            self.jf_image_gen += 1;
            let generation = self.jf_image_gen;
            self.image_inflight.insert(generation, (url.clone(), box_));
            service.start_image(generation, &url);
            changed = true;
        }
        changed
    }

    /// Open the Link tab's URL through the existing swap paths
    /// (Jellyfin-link ref / through-me probe / direct, by the
    /// picker mode). A preview problem refuses it first (Dart
    /// `_go`): "Put it up anyway" is offered instead.
    pub(crate) fn open_link_from_library(&mut self) {
        let now = self.ui_clock;
        self.open_link_from_library_at(now);
    }

    pub(crate) fn open_link_from_library_at(&mut self, now: f64) {
        self.open_link_inner(false, now);
    }

    /// "Put it up anyway": the probe's problem does not stop this.
    pub(crate) fn open_link_from_library_anyway(&mut self) {
        let now = self.ui_clock;
        self.open_link_inner(true, now);
    }

    /// Put up [url] now (preview decided): busy until the swap/probe
    /// answer lands, error kept in `link_note` (Dart `_go`).
    fn submit_library_link_open(&mut self, url: &str) {
        if self.sync.is_none() {
            self.link_note = Some(
                "Connect to a server first — then Open puts this up for everyone there.".to_owned(),
            );
            self.link_busy = false;
            return;
        }
        self.link_busy = true;
        self.swap_url_text = TextEdit::new(url);
        self.media_opened = true;
        self.probe_from_library = true;
        self.submit_swap();
        // Alone/direct sends the swap synchronously and remembers the
        // recent: no probe answer will arrive to clear busy.
        if self.probe_url.is_none() && self.jf_link_pending.is_none() {
            self.link_busy = false;
            self.probe_from_library = false;
        }
    }

    fn open_link_inner(&mut self, anyway: bool, now: f64) {
        if self.link_busy {
            return;
        }
        let url = self.link_text.text.trim().to_owned();
        if url.is_empty() {
            return;
        }
        self.link_note = None;
        self.link_can_force = false;
        if !anyway {
            let have_preview = self.link_preview_url == url && self.link_preview.is_some();
            if have_preview {
                if let Some(problem) = self.link_preview.as_ref().and_then(|p| p.problem.clone()) {
                    self.link_note = Some(problem);
                    self.link_can_force = true;
                    return;
                }
            } else if self.sync.is_some()
                && starsync_core::parse_jellyfin_link(&url).is_none()
                && self.preview_opener.is_some()
            {
                // Preview not known yet: wait for the probe while the
                // Open button shows busy, then decide (Dart `_go`).
                // A recent-link click can replace the text and request
                // Open before the next preview poll observes the edit.
                if self.link_preview_url != url {
                    self.cancel_link_preview();
                    self.link_preview = None;
                    self.link_preview_at_ms = 0;
                }
                self.link_busy = true;
                self.link_open_pending = Some(url.clone());
                self.link_preview_seen_url = url.clone();
                self.link_preview_url = url.clone();
                self.link_preview_changed_at = now - 1.0;
                if !self.link_preview_inflight {
                    self.link_preview_seq += 1;
                    let generation = self.link_preview_seq;
                    self.link_preview_inflight = true;
                    self.link_preview_loading = true;
                    if let Some(opener) = &mut self.preview_opener {
                        opener.start_preview(&url, generation);
                    }
                }
                return;
            }
        }
        if self.sync.is_none() {
            self.link_note = Some(
                "Connect to a server first — then Open puts this up for everyone there.".to_owned(),
            );
            return;
        }
        self.submit_library_link_open(&url);
    }

    /// Preview card's Retry: probe [url] again from scratch, clearing
    /// a problem preview (the Open button keeps working throughout).
    pub(crate) fn retry_link_preview(&mut self, now: f64) {
        let url = self.link_text.text.trim().to_owned();
        if url.is_empty() || starsync_core::parse_jellyfin_link(&url).is_some() {
            return;
        }
        self.link_note = None;
        self.link_can_force = false;
        self.link_preview = None;
        self.link_preview_at_ms = 0;
        self.link_preview_inflight = false;
        self.link_preview_url = url.clone();
        self.link_preview_seen_url = url.clone();
        self.link_preview_loading = true;
        self.link_preview_changed_at = now - 1.0;
        if self.preview_opener.is_some() && !self.link_preview_inflight {
            self.link_preview_seq += 1;
            let generation = self.link_preview_seq;
            self.link_preview_inflight = true;
            if let Some(opener) = &mut self.preview_opener {
                opener.start_preview(&url, generation);
            }
        }
    }

    /// A Recent card tap fills the field (Dart `_RecentGrid.onPick`:
    /// the preview shows, then Play/Put it up acts).
    pub(crate) fn reopen_recent_link(&mut self, index: usize) {
        let Some(link) = self.settings.recent_links.get(index).cloned() else { return };
        self.link_text = TextEdit::new(&link.url);
    }

    /// The recent-link context menu's Put it up: fill, then open.
    pub(crate) fn put_up_recent_link(&mut self, index: usize) {
        let Some(link) = self.settings.recent_links.get(index).cloned() else { return };
        self.link_text = TextEdit::new(&link.url);
        self.link_preview_seen_url = String::new();
        self.open_link_from_library();
    }

    /// The recent-link menu's Add to queue / Play next (the chosen
    /// mode, Dart `_linkMenu` queue/next).
    pub(crate) fn queue_recent_link(&mut self, index: usize, next: bool, now: f64) {
        let Some(link) = self.settings.recent_links.get(index).cloned() else { return };
        match self.add_link_to_queue_mode(&link.url, next, now, self.link_relay) {
            Ok(()) => {
                self.link_note = None;
                if self.queue_adding() {
                    self.link_busy = true;
                    self.link_queue_pending = true;
                }
            }
            Err(e) => self.link_note = Some(e),
        }
    }

    /// The Link tab's Add to queue (the field's URL, chosen mode).
    pub(crate) fn queue_link_from_library(&mut self, next: bool, now: f64) {
        if self.link_busy {
            return;
        }
        let url = self.link_text.text.trim().to_owned();
        if url.is_empty() {
            return;
        }
        match self.add_link_to_queue_mode(&url, next, now, self.link_relay) {
            Ok(()) => {
                self.link_note = None;
                if self.queue_adding() {
                    self.link_busy = true;
                    self.link_queue_pending = true;
                }
            }
            Err(e) => self.link_note = Some(e),
        }
    }

    pub(crate) fn add_folder_path(&mut self, path: &str) {
        // Dart `_addFolder`: store it, then open (and scan) its place.
        self.add_files_folder(path);
    }

    // -- polling -------------------------------------------------------

    pub(crate) fn watching(&self, server: &str, item: &str) -> Option<bool> {
        self.sync.as_ref()?.jellyfin.as_ref()?.watching(server, item)
    }

    pub(crate) fn watching_progress(&self, item: &JellyfinItem) -> f64 {
        let runtime = item.run_time_secs().filter(|d| *d > 0.).unwrap_or(self.duration);
        if runtime > 0. { (self.position / runtime).clamp(0., 1.) } else { 0. }
    }

    pub(crate) fn continue_subtitle(&self, item: &JellyfinItem) -> String {
        let mut line = card_subtitle(item, false);
        if item.kind() == ItemKind::Episode {
            let count = item.season_id.as_ref()
                .and_then(|id| self.home.as_ref()?.season_remaining.get(id).copied())
                .or_else(|| item.series_id.as_ref()
                    .and_then(|id| self.home.as_ref()?.series_remaining.get(id).copied()))
                .unwrap_or(0);
            let after = count.saturating_sub(i64::from(!item.user_data.played)).max(0);
            if after > 0 {
                if !line.is_empty() { line.push_str(" · "); }
                line.push_str(&format!("+ {after} more"));
            }
        }
        line
    }

    pub(crate) fn apply_library_stop(&mut self, stop: crate::sync::session_sink::LibraryStop) {
        if let Some(service) = &self.jellyfin_service { service.invalidate_cache(&stop.server); }
        if self.home_server.as_deref() != Some(stop.server.as_str()) { return; }
        // A home response requested before Stopped must not undo the verdict.
        self.jf_home_gen += 1;
        self.home_loading = false;
        self.library_dirty = true;
        let now = crate::sync::now_ms();
        let mut updated = None;
        let mut completed_series = None;
        let mut completed_season = None;
        self.visit_loaded_items(|item| {
            if item.id == stop.item {
                if !item.user_data.played && stop.ticks.is_none() {
                    completed_series = item.series_id.clone();
                    completed_season = item.season_id.clone();
                }
                item.user_data.played = stop.ticks.is_none();
                item.user_data.playback_position_ticks = stop.ticks.unwrap_or(0);
                item.user_data.last_played_date_ms = Some(now);
                updated = Some(item.clone());
            }
        });
        if let Some(home) = &mut self.home {
            if let Some(count) = completed_series.and_then(|id| home.series_remaining.get_mut(&id)) {
                *count = count.saturating_sub(1).max(0);
            }
            if let Some(count) = completed_season.and_then(|id| home.season_remaining.get_mut(&id)) {
                *count = count.saturating_sub(1).max(0);
            }
            home.resume.retain(|i| i.id != stop.item);
            home.next_up.retain(|i| i.id != stop.item);
            if let Some(item) = updated {
                if stop.ticks.is_some() {
                    home.resume.insert(0, item);
                } else {
                    home.recently_played.retain(|i| i.id != stop.item);
                    home.recently_played.insert(0, item);
                    home.recently_played.truncate(150);
                }
            }
        }
    }

    fn revalidate_library(&mut self, now: f64) -> bool {
        if self.home_loading { return false; }
        let Some(id) = self.home_server.clone() else { return false };
        self.library_refresh_at = now + 180.;
        self.library_dirty = false;
        if let Some(service) = &self.jellyfin_service { service.invalidate_cache(&id); }
        // Keep all mounted rows until their generation-matched replacement lands.
        if !self.ensure_home(true) { return false; }
        if self.browse_page().is_some_and(|p| !p.loading && !p.items.is_empty()) {
            self.request_browse_page(true);
        } else if self.series_page().is_some_and(|p| !p.loading && !p.episodes_loading) {
            self.load_series_top();
            self.request_series_episodes(true);
        }
        true
    }

    /// Per-frame library work: home load/kick, browse/search/
    /// details/marks/image landings, poster requests. Returns true
    /// on any visible change.
    pub(crate) fn poll_library(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        changed |= self.poll_library_search_debounce(now, tx);
        // A broadcast media arriving opens the player body (sticky
        // until Leave — see player_open).
        if !self.media_opened
            && self
                .sync
                .as_ref()
                .is_some_and(|side| side.conn.state().online() || side.conn.state().retrying())
            && self.sync.as_ref().is_some_and(|side| side.coord.media_name().is_some())
        {
            self.media_opened = true;
            changed = true;
        }
        let browsing = self.tab == crate::state::ShellTab::Library
            && self.library_source == LibrarySource::Jellyfin
            && self.player_mode() != crate::state::PlayerMode::Full;
        let stops = self.sync.as_mut().and_then(|side| side.jellyfin.as_mut())
            .map(|jf| jf.take_stops()).unwrap_or_default();
        for stop in stops {
            self.apply_library_stop(stop);
            changed = true;
        }
        if browsing && !self.library_visible && self.home_server.is_some() {
            if self.library_refresh_at == 0. {
                // A restored snapshot is being displayed for the first time.
                // Keep any offline warning and its explicit Retry action.
                self.library_refresh_at = now + 180.;
            } else {
                self.library_dirty = true;
            }
        }
        self.library_visible = browsing;
        if browsing {
            if self.home_server.is_some() && (self.library_dirty || now >= self.library_refresh_at) {
                changed |= self.revalidate_library(now);
            } else if self.ensure_home(false) {
                self.library_dirty = false;
                self.library_refresh_at = now + 180.;
                changed = true;
            }
            if self.home_server.is_some() && self.library_refresh_at > now {
                tx.wake_after(std::time::Duration::from_secs_f64(self.library_refresh_at - now));
            }
            changed |= self.poll_browse_page();
        }
        if let Some(service) = self.jellyfin_service.clone() {
            for event in service.poll_browse() {
                changed |= self.apply_browse_event(event);
            }
            for (item_id, played, result) in service.poll_marks() {
                changed |= self.apply_mark_result(&item_id, played, result);
                if let Some(id) = self
                    .details
                    .as_ref()
                    .map(|d| d.server_id.clone())
                    .or_else(|| self.home_server.clone())
                {
                    service.invalidate_cache(&id);
                }
            }
            let scale = tx.scale();
            for (generation, result) in service.poll_images() {
                // Even failed images release a request slot.
                if let Some(home) = &self.home { home.poster_scan.invalidate(); }
                changed |= self.apply_image_result(generation, result, scale);
            }
        }
        let home_only = browsing && self.details.is_none() && self.library_search_term.is_none()
            && matches!(self.browse_stack.last(), Some(BrowseRoute::Home) | None);
        if !home_only || changed {
            if let Some(home) = &self.home { home.poster_scan.invalidate(); }
        }
        if (browsing || self.details.is_some()) && (!home_only || self.home.as_ref().is_none_or(|h| {
            h.poster_scan.due(now, self.render_scale, self.settings.hide_re_releases)
        })) {
            if self.request_posters() {
                // The per-pass decode budget may have left local work.
                if let Some(home) = &self.home { home.poster_scan.invalidate(); }
                changed = true;
            }
        }
        changed |= self.request_link_images();
        // Files scans land here too (the Files tab's share of the
        // per-frame library work).
        changed |= self.poll_files(tx.scale());
        if let Some(due) = self.thumb_wake_at {
            let wait = (due - now).max(0.0);
            tx.wake_after(std::time::Duration::from_secs_f64(wait));
        }
        self.want_visible_files_titles();
        changed |= self.poll_identification(tx);
        changed
    }

    fn ensure_home(&mut self, refresh: bool) -> bool {
        // Borrow the selected/default id on steady-state polls. Only a
        // change of server or an explicit refresh needs an owned copy.
        let store = self.jellyfin_accounts.as_ref().filter(|_| self.library_account.is_none())
            .map(|store| lock_store(store));
        let selected = self.library_account.as_deref().or_else(|| {
            store.as_ref()?.default_account().map(|a| a.server_id.as_str())
        });
        let server_id = match selected {
            Some(id) if self.home_loading || (!refresh && self.home_server.as_deref() == Some(id)) => return false,
            Some(id) => id.to_owned(),
            None => {
                if let Some(fake) = &self.library_fake {
                    if self.home.is_none() {
                        self.home = Some(fake.home.clone().into());
                        self.home_server = Some(String::new());
                        self.library_offline_error = None;
                        return true;
                    }
                }
                return false;
            }
        };
        drop(store);
        if let Some(fake) = &self.library_fake {
            self.home = Some(fake.home.clone().into());
            self.home_server = Some(server_id);
            self.home_error = None;
            self.library_offline_error = None;
            return true;
        }
        let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) else {
            return false;
        };
        self.jf_home_gen += 1;
        let generation = self.jf_home_gen;
        self.home_loading = true;
        if let Some(home) = &mut self.home {
            home.continuing.take();
            home.poster_scan.invalidate();
        }
        self.home_server = Some(server_id);
        service.start_browse_home(generation, snap);
        true
    }

    fn apply_browse_event(&mut self, event: BrowseEvent) -> bool {
        match event {
            BrowseEvent::Home { generation, result } => {
                if generation != self.jf_home_gen {
                    return false;
                }
                self.home_loading = false;
                self.library_refresh_at = self.ui_clock + 180.;
                match result {
                    Ok(data) => {
                        self.home = Some(data.into());
                        self.home_error = None;
                        self.library_offline_error = None;
                    }
                    Err(e) => {
                        if e.is_unauthorized() {
                            if let (Some(store), Some(sid)) = (&self.jellyfin_accounts, self.home_server.clone()) {
                                lock_store(store).mark_expired(&sid);
                            }
                        } else {
                            self.library_offline_error = Some(short_error(&e.message));
                        }
                        self.home_error = Some(short_error(&e.message));
                    }
                }
                true
            }
            BrowseEvent::Search { generation, result } => {
                if generation != self.jf_search_gen {
                    return false;
                }
                self.search_loading = false;
                match result {
                    Ok(items) => {
                        self.search_results = items;
                        self.search_error = None;
                        self.library_offline_error = None;
                    }
                    Err(e) => {
                        self.search_results.clear();
                        let message = if e.is_unauthorized() {
                            if let (Some(store), Some(sid)) = (&self.jellyfin_accounts, self.library_account_id()) {
                                lock_store(store).mark_expired(&sid);
                            }
                            "Sign-in expired".to_owned()
                        } else {
                            self.library_offline_error = Some(short_error(&e.message));
                            short_error(&e.message)
                        };
                        self.search_error = Some(message);
                    }
                }
                true
            }
            BrowseEvent::Details { generation, result } => {
                if generation != self.jf_details_gen {
                    return false;
                }
                match result {
                    Ok(data) => {
                        let server_id = self.details.as_ref().map(|d| d.server_id.clone()).unwrap_or_default();
                        self.apply_details_data(&server_id, data, Vec::new());
                    }
                    Err(e) => {
                        if let Some(d) = &mut self.details {
                            d.loading = false;
                            d.error = Some(short_error(&e.message));
                        }
                    }
                }
                true
            }
            BrowseEvent::Library { generation, result } => {
                let mapped = result.map_err(|e| short_error(&e.message));
                self.apply_browse_page(generation, mapped);
                true
            }
            BrowseEvent::Adjacent { generation, result } => {
                self.apply_adjacent_event(generation, result)
            }
            BrowseEvent::Episodes { generation, result } => {
                if generation != self.jf_episodes_gen {
                    return false;
                }
                match result {
                    Ok(items) => {
                        if let Some(d) = &mut self.details {
                            d.episodes = items;
                            d.loading = false;
                        }
                    }
                    Err(e) => {
                        if let Some(d) = &mut self.details {
                            d.loading = false;
                            d.error = Some(short_error(&e.message));
                        }
                    }
                }
                true
            }
            BrowseEvent::Series { generation, result } => {
                let mapped = result.map_err(|e| short_error(&e.message));
                self.apply_series_event(generation, mapped)
            }
            BrowseEvent::SeriesEpisodes { generation, result } => {
                let mapped = result.map_err(|e| short_error(&e.message));
                self.apply_series_episodes_event(generation, mapped)
            }
            BrowseEvent::Playable { generation, result } => {
                let mapped = result.map_err(|e| short_error(&e.message));
                self.apply_playable_event(generation, mapped)
            }
        }
    }

    pub(crate) fn insert_image(&mut self, url: String, image: Image) {
        self.note_image_shown(&image);
        self.images.insert(url, image);
        if self.images.entries.len() > IMAGE_CACHE_CAP {
            self.images.evict_oldest();
        }
    }

    /// Record a landed image result: cache raw bytes (so a later
    /// decode eviction is local), decode into `images`, or record a
    /// bounded-backoff failure.
    pub(crate) fn apply_image_result(
        &mut self,
        generation: u64,
        result: Result<Vec<u8>, crate::jellyfin::client::JellyfinError>,
        scale: f32,
    ) -> bool {
        let Some((url, box_)) = self.image_inflight.remove(&generation) else {
            return false;
        };
        match result {
            Ok(bytes) => {
                self.clear_image_failure(&url);
                let bytes: Arc<[u8]> = bytes.into();
                self.image_bytes.insert(url.clone(), Arc::clone(&bytes));
                if let Some(cache) = &self.image_cache {
                    let image = load_image_scaled(cache, bytes, box_, scale);
                    self.insert_image(url, image);
                    true
                } else {
                    false
                }
            }
            Err(error) => {
                let now_ms = crate::sync::now_ms();
                self.record_image_failed(url, now_ms, error.status);
                false
            }
        }
    }

    pub(crate) fn record_image_failed(&mut self, url: String, now_ms: i64, status: Option<u16>) {
        record_image_failure(&mut self.image_failed_at, url, now_ms, status);
    }

    pub(crate) fn clear_image_failure(&mut self, url: &str) {
        self.image_failed_at.remove(url);
    }

    /// The decoded poster for [url], if landed and usable.
    pub(crate) fn poster(&self, url: &str) -> Option<&Image> {
        let image = self.images.get(url)?;
        // Keep the local re-decode source hot while the decode is in use.
        let _ = self.image_bytes.get(url);
        (image.is_ready() && image.error().is_none()).then_some(image)
    }

    /// The shared scroll tracker cell for [key] (see the
    /// `library_scroll` field): `on_scroll_offset` closures write
    /// `[offset_x, offset_y, viewport_w, viewport_h]` into it.
    pub(crate) fn scroll_cell(&self, key: &str) -> Arc<std::sync::Mutex<[f32; 4]>> {
        let mut map = self.library_scroll.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cell) = map.get(key) {
            return cell.clone();
        }
        let cell = Arc::new(std::sync::Mutex::new([0.0; 4]));
        map.insert(key.to_owned(), cell.clone());
        cell
    }

    pub(crate) fn scroll_values(&self, key: &str) -> [f32; 4] {
        let cell = self.library_scroll.lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned();
        cell.map_or([0.0; 4], |cell| *cell.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Stop every tracked scroll viewport's coast before a tab/source
    /// switch unmounts it (Rune owns the momentum itself).
    pub(crate) fn stop_library_scrolls(&self, tx: &mut rune::Tx) {
        let keys: Vec<String> = {
            let map = self.library_scroll.lock().unwrap_or_else(|e| e.into_inner());
            map.keys().cloned().collect()
        };
        for key in keys {
            tx.stop_scroll(key);
        }
    }

    fn request_posters(&mut self) -> bool {
        let Some(service) = self.jellyfin_service.clone() else { return false };
        if self.library_fake.is_some() {
            return false;
        }
        let Some((base_url, banner)) = self.poster_source() else { return false };
        let base_url = JellyfinClient::image_base(&base_url);
        let scale = self.render_scale.max(0.01);
        let now_ms = crate::sync::now_ms();
        let mut wanted: Vec<(String, ImageBox)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let searching = self.library_search_term.is_some();
        if !searching && matches!(self.browse_stack.last(), Some(BrowseRoute::Home) | None)
            && let Some(home) = &self.home
        {
            // Visible-range fetching: only row blocks intersecting the
            // page viewport (+overscan) queue fetches, and within a
            // block only cards intersecting its horizontal viewport
            // (+overscan), like Dart's lazily built MediaRow children.
            let page = self.scroll_values("");
            let (view_y, view_h) = (page[1], page[3]);
            let pane_w = if page[2] > 0.0 {
                page[2] + 2.0 * LIBRARY_PAD_X
            } else {
                LIBRARY_BAR_SINGLE_ROW_MIN_PANE
            };
            let mut y = if banner { 0.0 } else { jellyfin_top_inset(pane_w) };
            let cont = self.continue_items();
            if !cont.is_empty() {
                let total = row_block_total_h(true);
                if block_intersects(y, total, view_y, view_h) {
                    let (s, e) = visible_card_range(cont.len(), 260.0, self.scroll_values("row-continue-cards"));
                    for item in cont[s..e].iter() {
                        consider_ref(
                            &base_url, card_image_ref(item, true), THUMB_CARD_BOX, scale,
                            &mut seen, &self.images, &self.image_inflight, &self.image_failed_at, now_ms, &mut wanted,
                        );
                    }
                }
                y += row_block_stride_h(true);
            }
            for ((view_id, _, _), cards_list) in home.latest.iter().zip(home.latest_rows(self.settings.hide_re_releases)) {
                if cards_list.is_empty() {
                    continue;
                }
                let thumb = home.views.iter().find(|v| &v.id == view_id).is_some_and(|v| v.collection_type.as_deref() == Some("homevideos"));
                let total = row_block_total_h(thumb);
                if block_intersects(y, total, view_y, view_h) {
                    let card_box = if thumb { THUMB_CARD_BOX } else { POSTER_CARD_BOX };
                    let key = format!("row-latest-{view_id}-cards");
                    let (s, e) = visible_card_range(cards_list.len(), card_box.width, self.scroll_values(&key));
                    for card in &cards_list[s..e] {
                        consider_ref(
                            &base_url, card_image_ref(&card.display, thumb), card_box, scale,
                            &mut seen, &self.images, &self.image_inflight, &self.image_failed_at, now_ms, &mut wanted,
                        );
                    }
                }
                y += row_block_stride_h(thumb);
            }
        }
        if let Some(d) = &self.details {
            // Details banner (shown = series ?? item, 400×180 box).
            let shown = d.series.as_ref().unwrap_or(&d.item);
            consider_ref(
                &base_url, details_banner_ref(shown, &d.item), ImageBox::new(400.0, 180.0), scale,
                &mut seen, &self.images, &self.image_inflight, &self.image_failed_at, now_ms, &mut wanted,
            );
            for e in self.details_thumbs.items(&d.episodes) {
                consider_ref(
                    &base_url, details_episode_image_ref(e), ImageBox::new(64.0, 36.0), scale,
                    &mut seen, &self.images, &self.image_inflight, &self.image_failed_at, now_ms, &mut wanted,
                );
            }
        }
        // Browse-page posters: rows intersecting the browse viewport
        // (+overscan), like the home rows above.
        if !searching && let Some(page) = self.browse_page() {
            let thumb = page.folder.collection_type.as_deref() == Some("homevideos");
            let cell = self.scroll_values(&format!("browse:{}", page.folder.id));
            let card_box = if thumb { THUMB_CARD_BOX } else { POSTER_CARD_BOX };
            let min_w = card_box.width;
            let cols = if cell[2] > 0.0 {
                (((cell[2] + CARD_GAP) / (min_w + CARD_GAP)).floor() as i64).max(1) as usize
            } else {
                4
            };
            let pitch = card_block_h(thumb) + CARD_GAP;
            let rows = grid_rows(page.items.len().div_ceil(cols), pitch, cell[1], cell[3]);
            let end = (rows.end * cols).min(page.items.len());
            for item in &page.items[(rows.start * cols).min(end)..end] {
                consider_ref(
                    &base_url, card_image_ref(item, thumb), card_box, scale,
                    &mut seen, &self.images, &self.image_inflight, &self.image_failed_at, now_ms, &mut wanted,
                );
            }
        }
        // Series page: header backdrop (full page width), logo
        // 320x72, and the season's episode tiles (176×99).
        if !searching && let Some(page) = self.series_page() {
            let width = series_content_width(self, &page.series.id);
            let shown = &page.series;
            consider_ref(
                &base_url,
                shown
                    .image(ImageType::Backdrop)
                    .or_else(|| shown.image(ImageType::Thumb))
                    .or_else(|| shown.image(ImageType::Primary)),
                ImageBox::new(width, series_backdrop_height(width)),
                scale,
                &mut seen,
                &self.images,
                &self.image_inflight,
                &self.image_failed_at,
                now_ms,
                &mut wanted,
            );
            consider_ref(
                &base_url,
                shown.image(ImageType::Logo),
                ImageBox::new(320.0, 72.0),
                scale,
                &mut seen,
                &self.images,
                &self.image_inflight,
                &self.image_failed_at,
                now_ms,
                &mut wanted,
            );
            for ep in self.series_thumbs.items(&page.episodes) {
                consider_ref(
                    &base_url,
                    episode_tile_image_ref(ep),
                    ImageBox::new(176.0, 99.0),
                    scale,
                    &mut seen,
                    &self.images,
                    &self.image_inflight,
                    &self.image_failed_at,
                    now_ms,
                    &mut wanted,
                );
            }
        }
        // Search results (grouped sections: shows/movies/other are
        // 150×225 poster cards, episodes 260×146 thumb cards).
        if searching {
            for item in &self.search_results {
                let thumb = item.kind() == ItemKind::Episode;
                consider_ref(
                    &base_url,
                    card_image_ref(item, thumb),
                    if thumb { THUMB_CARD_BOX } else { POSTER_CARD_BOX },
                    scale,
                    &mut seen,
                    &self.images,
                    &self.image_inflight,
                    &self.image_failed_at,
                    now_ms,
                    &mut wanted,
                );
            }
        }
        let mut changed = false;
        // Cached bytes still consume decode and upload capacity.
        let mut decodes = 0;
        for (url, box_) in wanted {
            if decodes >= 12 {
                break;
            }
            if let Some(bytes) = self.image_bytes.get(&url).cloned() {
                let decoded = self.image_cache.as_ref().map(|cache| load_image_scaled(cache, bytes, box_, scale));
                if let Some(image) = decoded {
                    self.insert_image(url, image);
                    decodes += 1;
                    changed = true;
                }
                continue;
            }
            if self.image_inflight.len() >= 12 {
                break;
            }
            self.jf_image_gen += 1;
            let generation = self.jf_image_gen;
            self.image_inflight.insert(generation, (url.clone(), box_));
            service.start_image(generation, &url);
            changed = true;
        }
        changed
    }

    /// Image URL for a card ref on [server_id] (the view's cache key;
    /// requests happen in `request_posters`): Dart `cardImage` and the
    /// card's own box width (150 poster / 260 thumb).
    pub(crate) fn card_image_url(&self, server_id: &str, item: &JellyfinItem, thumb: bool) -> Option<String> {
        let ref_ = card_image_ref(item, thumb)?;
        self.image_url_for(server_id, &ref_, if thumb { 260.0 } else { 150.0 })
    }

    /// Episode-tile thumbnail URL at a box width (series page 176 pt,
    /// details rows 64 pt; Dart `episodeTile` chain).
    pub(crate) fn episode_image_url(&self, server_id: &str, item: &JellyfinItem, width_pt: f32) -> Option<String> {
        let ref_ = episode_tile_image_ref(item)?;
        self.image_url_for(server_id, &ref_, width_pt)
    }

    /// Details-row episode thumbnail URL (own primary else thumb).
    pub(crate) fn details_episode_image_url(&self, server_id: &str, item: &JellyfinItem) -> Option<String> {
        let ref_ = details_episode_image_ref(item)?;
        self.image_url_for(server_id, &ref_, 64.0)
    }

    /// Series-page header backdrop URL at the page content width.
    pub(crate) fn series_backdrop_url(&self, server_id: &str, series: &JellyfinItem) -> Option<String> {
        let ref_ = series
            .image(ImageType::Backdrop)
            .or_else(|| series.image(ImageType::Thumb))
            .or_else(|| series.image(ImageType::Primary))?;
        let width = series_content_width(self, &series.id);
        self.image_url_for(server_id, &ref_, width)
    }

    /// Series-page logo URL (320x72 box).
    pub(crate) fn series_logo_url(&self, server_id: &str, series: &JellyfinItem) -> Option<String> {
        let ref_ = series.image(ImageType::Logo)?;
        self.image_url_for(server_id, &ref_, 320.0)
    }

    /// Series-page episode tile image (176 pt box, Dart chain).
    pub(crate) fn episode_tile_url(&self, server_id: &str, episode: &JellyfinItem) -> Option<String> {
        let ref_ = episode_tile_image_ref(episode)?;
        self.image_url_for(server_id, &ref_, 176.0)
    }

    /// Continue row items (merged) for the current home data,
    /// with the server's dismissed map applied (home_page.dart:118-124).
    pub(crate) fn continue_items(&self) -> &[JellyfinItem] {
        let Some(home) = &self.home else { return &[] };
        let row = home.continuing.get_or_init(|| {
            let dismissed = match (&self.jellyfin_accounts, &self.home_server) {
                (Some(store), Some(server)) => lock_store(store).continue_dismissed(server),
                _ => HashMap::new(),
            };
            continue_row(&home.resume, &home.next_up, &home.recently_played, &dismissed)
        });
        row.visible(crate::sync::now_ms())
    }

    /// The details subject's Continue key (its show's, else its own).
    fn details_subject_key(&self, item: &JellyfinItem) -> String {
        continue_key(item)
    }

    /// Whether the details subject is in the Continue row or has a
    /// resume point (item_actions.dart `inContinue`): the Remove
    /// from Continue button's visibility rule.
    pub(crate) fn details_in_continue(&self) -> bool {
        let Some(subject) = self.details_subject() else { return false };
        if is_playable(&subject) && subject.user_data.is_resumable() {
            return true;
        }
        let key = self.details_subject_key(&subject);
        self.continue_items().iter().any(|i| continue_key(i) == key)
    }

    /// Remove from Continue (browse_scope.dart `removeFromContinue`):
    /// dismiss the subject's series on this server (persisted), clear
    /// the resume position of its resumable items — its own, or the
    /// resume list's for that series — off-thread, and clear them
    /// locally so the row updates at once. The clear-resume call is
    /// recorded in `jf_cleared_resume` (the test seam) and enqueued
    /// through the report path (`ReportKind::ClearResume` →
    /// `client.clear_resume_position`).
    pub(crate) fn remove_from_continue_details(&mut self) {
        let Some(d) = &self.details else { return };
        let Some(subject) = self.details_subject() else { return };
        let server_id = d.server_id.clone();
        let key = continue_key(&subject);
        let now_ms = crate::sync::now_ms();
        if let Some(store) = &self.jellyfin_accounts {
            lock_store(store).dismiss_continue(&server_id, &key, now_ms);
        }
        let mut resumable: Vec<String> = Vec::new();
        if subject.user_data.is_resumable() {
            resumable.push(subject.id.clone());
        } else if let Some(home) = &self.home {
            for r in &home.resume {
                if continue_key(r) == key && r.user_data.is_resumable() {
                    resumable.push(r.id.clone());
                }
            }
        }
        for id in &resumable {
            self.jf_cleared_resume.push(id.clone());
            if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) {
                let report = starsync_core::PlaybackReport {
                    item_id: id.clone(),
                    ..Default::default()
                };
                service.enqueue_report(snap, crate::jellyfin::progress::ReportKind::ClearResume, report);
            }
        }
        // Locally at once: the resume points are gone (Dart reloads
        // the lists; the dismissed map hides the series either way).
        let mut clear = |item: &mut JellyfinItem| {
            if resumable.contains(&item.id) {
                item.user_data.playback_position_ticks = 0;
            }
        };
        if let Some(home) = &mut self.home {
            home.resume.iter_mut().for_each(&mut clear);
            home.next_up.iter_mut().for_each(&mut clear);
            for (_, _, items) in &mut home.latest {
                items.iter_mut().for_each(&mut clear);
            }
        }
        if let Some(d) = &mut self.details {
            clear(&mut d.item);
            if let Some(n) = &mut d.next {
                clear(n);
            }
            d.episodes.iter_mut().for_each(&mut clear);
        }
    }
}

/// Dart `_defaultSeason` (series_page.dart:52-59): the requested
/// season when valid, else the next episode's season, else the first
/// with something unwatched, else the first.
fn resolve_series_season(requested: Option<&str>, seasons: &[JellyfinItem], next: Option<&JellyfinItem>) -> Option<String> {
    if let Some(id) = requested {
        if seasons.iter().any(|s| s.id == id) {
            return Some(id.to_owned());
        }
    }
    if let Some(season_id) = next.and_then(|n| n.season_id.as_deref()) {
        if seasons.iter().any(|s| s.id == season_id) {
            return Some(season_id.to_owned());
        }
    }
    seasons
        .iter()
        .find(|s| !s.user_data.played)
        .or_else(|| seasons.first())
        .map(|s| s.id.clone())
}

/// The series page's content width for image width steps: the
/// tracked series viewport width once laid out, else 1000 pt.
pub(crate) fn series_content_width(s: &State, series_id: &str) -> f32 {
    let cell = s.scroll_values(&format!("series:{series_id}"));
    if cell[2] > 0.0 {
        (cell[2] - 2.0 * LIBRARY_PAD_X).max(1.0)
    } else {
        1000.0
    }
}

/// Dart's season choice (details_panel.dart:213-217): the target's
/// season, else the first unwatched season, else the first.
fn pick_season(
    seasons: &[JellyfinItem],
    next: Option<&JellyfinItem>,
    preferred: Option<&JellyfinItem>,
) -> Option<String> {
    for candidate in preferred.into_iter().chain(next.into_iter()) {
        if let Some(season_id) = &candidate.season_id {
            if seasons.iter().any(|s| &s.id == season_id) {
                return Some(season_id.clone());
            }
        }
    }
    seasons
        .iter()
        .find(|s| !s.user_data.played)
        .or_else(|| seasons.first())
        .map(|s| s.id.clone())
}

fn lock_store(store: &std::sync::Mutex<crate::jellyfin::AccountsStore>) -> std::sync::MutexGuard<'_, crate::jellyfin::AccountsStore> {
    store.lock().unwrap_or_else(|e| e.into_inner())
}

fn short_error(message: &str) -> String {
    let stripped = message.strip_prefix("JellyfinException: ").unwrap_or(message);
    if stripped.chars().count() > 160 {
        let cut: String = stripped.chars().take(160).collect();
        format!("{cut}…")
    } else {
        stripped.to_owned()
    }
}

/// Re-exported for the view layer (poster cache presence checks).
pub(crate) type ImageMap = PosterCache<Image>;
pub(crate) fn new_image_cache() -> ImageCache {
    ImageCache::new(std::sync::Arc::new(|| {}))
}

pub(crate) fn fake_library(home: HomeData) -> Arc<LibraryFake> {
    Arc::new(LibraryFake { home, ..LibraryFake::default() })
}

/// Demo seed for headless `--scene` snaps ONLY (AppSpec scenes in
/// main.rs): plausible-looking items so populated-library surfaces
/// can be compared against the Flutter reference without a server.
/// Never wired into any release path.
pub(crate) fn demo_fake_library() -> LibraryFake {
    let ticks = |mins: i64| mins * 60 * 10_000_000;
    let mut item = |id: &str, name: &str, ty: &str| {
        let mut it = JellyfinItem::default();
        it.id = id.to_owned();
        it.name = name.to_owned();
        it.item_type = ty.to_owned();
        it
    };
    let mut ep = item("ep1", "The Crossing", "Episode");
    ep.series_id = Some("series1".to_owned());
    ep.series_name = Some("Star Show".to_owned());
    ep.season_id = Some("season2".to_owned());
    ep.parent_index_number = Some(2);
    ep.index_number = Some(9);
    ep.run_time_ticks = Some(ticks(24));
    ep.user_data = JfUserData { playback_position_ticks: ticks(12), ..JfUserData::default() };
    ep.overview = Some("The ninth crossing: fog, a delayed ferry, and a letter that arrives too late.".to_owned());
    ep.genres = vec!["Drama".to_owned(), "Sci-Fi".to_owned()];
    ep.premiere_date_ms = Some(1_733_011_200_000);
    ep.official_rating = Some("TV-14".to_owned());
    ep.community_rating = Some(8.4);
    ep.media_sources = vec![starsync_core::MediaSource {
        container: Some("mkv".to_owned()),
        size: Some(2_147_483_648),
        media_streams: vec![
            starsync_core::MediaStream { stream_type: starsync_core::StreamType::Video, codec: Some("hevc".to_owned()), ..Default::default() },
            starsync_core::MediaStream { stream_type: starsync_core::StreamType::Audio, display_title: Some("Japanese · E-AC3".to_owned()), ..Default::default() },
            starsync_core::MediaStream { stream_type: starsync_core::StreamType::Subtitle, display_title: Some("English".to_owned()), ..Default::default() },
        ],
        ..Default::default()
    }];

    let mut ep2 = ep.clone();
    ep2.id = "ep2".to_owned();
    ep2.name = "The Return".to_owned();
    ep2.index_number = Some(10);
    ep2.user_data = JfUserData { played: true, ..JfUserData::default() };

    let mut series = item("series1", "Star Show", "Series");
    series.production_year = Some(2024);
    series.child_count = Some(2);
    series.recursive_item_count = Some(21);
    series.overview = Some("A crew charting the quiet routes between stars, one crossing at a time.".to_owned());

    let mut season = item("season2", "Season 2", "Season");
    season.child_count = Some(12);

    let mut movie = item("movie1", "A Film", "Movie");
    movie.production_year = Some(2023);
    movie.run_time_ticks = Some(ticks(105));
    movie.overview = Some("Two strangers share the last train home.".to_owned());

    let continue_episode = |id: &str, series_id: &str, title: &str, season: i64, ep_num: i64, mins: i64, pos_mins: i64| {
        let mut it = item(id, title, "Episode");
        it.series_id = Some(series_id.to_owned());
        it.series_name = Some(title.to_owned());
        it.season_id = Some(format!("{series_id}-s{season}"));
        it.parent_index_number = Some(season);
        it.index_number = Some(ep_num);
        it.run_time_ticks = Some(ticks(mins));
        it.user_data = JfUserData { playback_position_ticks: ticks(pos_mins), ..JfUserData::default() };
        it
    };
    let continue_videos = vec![
        ep.clone(),
        continue_episode("cont1", "show-cont1", "Makina-san's a Love Bot?!", 1, 8, 24, 13),
        continue_episode("cont2", "show-cont2", "Monogatari", 2, 9, 24, 0),
        continue_episode("cont3", "show-cont3", "Sword Art Online", 4, 18, 23, 0),
        continue_episode("cont4", "show-cont4", "Nia Liston: The Radiant Princess", 1, 11, 24, 0),
    ];

    let home_video = |id: &str, name: &str, year: i64, mins: i64| {
        let mut it = item(id, name, "Movie");
        it.production_year = Some(year);
        it.run_time_ticks = Some(ticks(mins));
        it
    };
    let home_videos = vec![
        home_video("hv1", "After Humanity Vanished: Big Fat Fish", 2026, 116),
        home_video("hv2", "Weekend at the Lake", 2025, 48),
        home_video("hv3", "Snow Day", 2024, 61),
        home_video("hv4", "City Lights", 2025, 35),
        home_video("hv5", "Garden Tour", 2024, 22),
    ];
    let movies = vec![
        movie,
        home_video("movie2", "The Quiet Ferry", 2024, 101),
        home_video("movie3", "Paper Lanterns", 2022, 94),
        home_video("movie4", "Northern Line", 2025, 112),
        home_video("movie5", "Small Hours", 2023, 88),
        home_video("movie6", "Last Stop", 2021, 120),
    ];

    let mut view = item("view1", "Shows", "CollectionFolder");
    view.collection_type = Some("tvshows".to_owned());
    let mut movies_view = item("view2", "Movies", "CollectionFolder");
    movies_view.collection_type = Some("movies".to_owned());
    let mut home_view = item("view0", "Home Videos and Photos", "CollectionFolder");
    home_view.collection_type = Some("homevideos".to_owned());

    LibraryFake {
        home: HomeData {
            views: vec![home_view, movies_view, view],
            resume: continue_videos,
            next_up: vec![],
            recently_played: vec![ep.clone()],
            latest: vec![
                ("view0".to_owned(), "Home Videos and Photos".to_owned(), home_videos),
                ("view2".to_owned(), "Movies".to_owned(), movies),
                ("view1".to_owned(), "Shows".to_owned(), vec![ep.clone(), series.clone()]),
            ],
            series_created: HashMap::new(),
            series_remaining: HashMap::new(),
            season_remaining: HashMap::new(),
        },
        details: DetailsData { item: series.clone(), series: None, seasons: vec![season], next: Some(ep.clone()) },
        episodes: vec![ep, ep2],
        browse: vec![series, item("series2", "Moon Harbor", "Series"), item("series3", "Paper Kings", "Series")],
        ..LibraryFake::default()
    }
}

#[cfg(test)]
mod virtualization_tests {
    use super::*;

    #[test]
    fn visible_card_range_covers_viewport_plus_overscan() {
        // 10 poster cards (150 wide, pitch 162), viewport 500 wide at x=0:
        // cards 0..4 intersect [0,500], plus one overscan card -> 0..5.
        let (s, e) = visible_card_range(10, 150.0, [0.0, 0.0, 500.0, 600.0]);
        assert_eq!(s, 0);
        assert!(e >= 4 && e <= 6, "end near viewport edge + overscan: {e}");
        // Scrolled to x=810 (card 5): range follows, start backs up
        // by the overscan card, never underflows before 0.
        let (s2, e2) = visible_card_range(10, 150.0, [810.0, 0.0, 500.0, 600.0]);
        assert!(s2 >= 3 && s2 <= 5, "start near offset card: {s2}");
        assert_eq!(e2, 10, "end clamps at count");
        // Unknown viewport (first layout) mounts everything.
        assert_eq!(visible_card_range(10, 150.0, [0.0; 4]), (0, 10));
        assert_eq!(visible_card_range(0, 150.0, [0.0, 0.0, 500.0, 0.0]), (0, 0));
        // Range is always well-formed.
        for x in [0.0, 100.0, 1000.0, 5000.0] {
            let (a, b) = visible_card_range(7, 260.0, [x, 0.0, 400.0, 300.0]);
            assert!(a <= b && b <= 7, "well-formed at x={x}: {a}..{b}");
        }
    }

    #[test]
    fn block_intersects_with_overscan_and_unknown_viewport() {
        // Viewport [600, 600+500], overscan 360: a block at y=0 h=240
        // ends at 240 < 600-360=240 -> just outside (strict).
        assert!(!block_intersects(0.0, 240.0, 600.0, 500.0));
        assert!(block_intersects(0.0, 241.0, 600.0, 500.0));
        // Block starting just below the viewport + overscan.
        assert!(!block_intersects(600.0 + 500.0 + 360.0, 100.0, 600.0, 500.0));
        assert!(block_intersects(600.0 + 500.0 + 359.0, 100.0, 600.0, 500.0));
        // Unknown viewport height -> visible (first frame mounts all).
        assert!(block_intersects(99999.0, 100.0, 0.0, 0.0));
        assert!(block_intersects(0.0, row_block_total_h(true), 0.0, 500.0));
    }

    #[test]
    fn scroll_cells_are_per_key_and_start_zeroed() {
        let s = State::default();
        assert_eq!(s.scroll_values(""), [0.0; 4]);
        assert!(s.library_scroll.lock().unwrap().is_empty(), "polling must not register missing viewports");
        let cell = s.scroll_cell("row-continue-cards");
        *cell.lock().unwrap() = [10.0, 20.0, 300.0, 400.0];
        assert_eq!(s.scroll_values("row-continue-cards"), [10.0, 20.0, 300.0, 400.0]);
        assert_eq!(s.scroll_values(""), [0.0; 4], "page cell untouched");
    }
}

#[cfg(test)]
mod browse_tests {
    use super::*;

    fn item(id: &str, name: &str, ty: &str) -> JellyfinItem {
        let mut it = JellyfinItem::default();
        it.id = id.to_owned();
        it.name = name.to_owned();
        it.item_type = ty.to_owned();
        it
    }

    fn folder(id: &str, name: &str, collection: &str) -> JellyfinItem {
        let mut it = item(id, name, "CollectionFolder");
        it.collection_type = Some(collection.to_owned());
        it.is_folder = true;
        it
    }

    #[test]
    fn library_shape_and_query_match_dart() {
        // library_page.dart libraryShape + _query.
        let movies = folder("v1", "Movies", "movies");
        let (types, rec) = library_shape(&movies);
        assert_eq!(types, vec!["Movie"]);
        assert!(rec);
        let tv = folder("v2", "Shows", "tvshows");
        assert_eq!(library_shape(&tv), (vec!["Series".to_owned()], true));
        let boxsets = folder("v3", "Boxes", "boxsets");
        assert_eq!(library_shape(&boxsets), (vec!["BoxSet".to_owned()], true));
        let home = folder("v4", "Home", "homevideos");
        assert_eq!(library_shape(&home), (Vec::<String>::new(), false));

        // Folder tree by name: IsFolder first, then SortName.
        let mut page = BrowsePageState::new(home.clone(), LibrarySort::Name);
        let q = browse_query(&page, 0);
        assert_eq!(q.parent_id.as_deref(), Some("v4"));
        assert_eq!(q.sort_by, vec!["IsFolder", "SortName"]);
        assert!(!q.recursive && !q.descending);
        assert_eq!((q.start_index, q.limit), (0, Some(100)));

        // Recursive library, newest first + secondary name sort,
        // filters, paging offset.
        page.folder = movies.clone();
        page.sort = LibrarySort::Added;
        page.descending = true;
        page.unplayed = true;
        page.favorites = true;
        let q = browse_query(&page, 100);
        assert_eq!(q.sort_by, vec!["DateCreated", "SortName"]);
        assert_eq!(q.filters, vec!["IsUnplayed", "IsFavorite"]);
        assert!(q.recursive && q.descending);
        assert_eq!(q.start_index, 100);
    }

    #[test]
    fn fake_browse_pages_sort_filter_and_slice() {
        let movies = folder("v1", "Movies", "movies");
        let mut older = item("m2", "Beta", "Movie");
        older.date_created_ms = Some(100);
        let mut newer = item("m1", "Alpha", "Movie");
        newer.date_created_ms = Some(200);
        newer.user_data.is_favorite = true;
        let mut watched = item("m3", "Gamma", "Movie");
        watched.date_created_ms = Some(300);
        watched.user_data.played = true;
        let series = item("s1", "Show", "Series");
        let pool = vec![older, newer, watched, series];

        // Name asc (shape keeps Movies only).
        let page = BrowsePageState::new(movies.clone(), LibrarySort::Name);
        let got = fake_browse_page(&pool, &page, 0, 100);
        assert_eq!(got.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["m1", "m2", "m3"]);
        assert_eq!(got.total_record_count, 3);

        // Date added desc (natural) flips to newest first.
        let mut page = BrowsePageState::new(movies.clone(), LibrarySort::Added);
        page.descending = true;
        let got = fake_browse_page(&pool, &page, 0, 100);
        assert_eq!(got.items[0].id, "m3");

        // Unwatched + Favorites filters, then a 1-item page slice.
        page.unplayed = true;
        page.favorites = true;
        let got = fake_browse_page(&pool, &page, 0, 100);
        assert_eq!(got.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["m1"]);
        page.favorites = false;
        let got = fake_browse_page(&pool, &page, 1, 1);
        assert_eq!(got.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["m2"]);
        assert_eq!(got.start_index, 1);
        assert_eq!(got.total_record_count, 2, "total counts the filtered set");

        // Random is stable across pages (same order every slice).
        let page = BrowsePageState::new(movies.clone(), LibrarySort::Random);
        let a = fake_browse_page(&pool, &page, 0, 2);
        let b = fake_browse_page(&pool, &page, 2, 2);
        let c = fake_browse_page(&pool, &page, 0, 100);
        let joined: Vec<_> = a.items.iter().chain(b.items.iter()).map(|i| i.id.clone()).collect();
        assert_eq!(joined, c.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>());
    }

    #[test]
    fn browse_stack_open_back_and_fake_paging() {
        let movies = folder("v1", "Movies", "movies");
        let mut pool: Vec<JellyfinItem> = Vec::new();
        for n in 0..150 {
            pool.push(item(&format!("m{n}"), &format!("Film {n:03}"), "Movie"));
        }
        let mut s = State::default();
        s.library_fake = Some(Arc::new(LibraryFake { browse: pool, ..LibraryFake::default() }));
        s.open_top_library(movies.clone(), Some("added"));
        let page = s.browse_page().expect("library page on top");
        assert_eq!(page.sort, LibrarySort::Added);
        assert!(page.descending, "added opens newest-first (Show all)");

        // First poll loads page 0 (100 items, total from the page).
        assert!(s.poll_browse_page());
        let page = s.browse_page().unwrap();
        assert_eq!(page.items.len(), 100);
        assert_eq!(page.total, Some(150));

        // Near-bottom viewport loads page 1.
        let cell = s.scroll_cell("browse:v1");
        *cell.lock().unwrap() = [0.0, 100_000.0, 800.0, 600.0];
        assert!(s.poll_browse_page());
        assert_eq!(s.browse_page().unwrap().items.len(), 150);

        // At the end: no more loads.
        assert!(!s.poll_browse_page());

        // Back pops to Home; a second back refuses.
        assert!(s.browse_back());
        assert!(s.browse_page().is_none());
        assert!(!s.browse_back());

        // Push dedupes the same route; pop_to truncates.
        s.push_library(movies.clone(), None);
        s.push_library(movies.clone(), None);
        assert_eq!(s.browse_stack.len(), 2, "same library not pushed twice");
        s.push_library(folder("v9", "Nested", "homevideos"), None);
        assert_eq!(s.browse_stack.len(), 3);
        s.browse_pop_to(0);
        assert_eq!(s.browse_stack.len(), 1);
        assert_eq!(s.browse_stack[0].label(), "Home");
    }

    #[test]
    fn sort_cycle_and_direction_reload_from_page_zero() {
        let mut s = State::default();
        s.library_fake = Some(Arc::new(LibraryFake {
            browse: vec![item("m1", "B", "Movie"), item("m2", "A", "Movie")],
            ..LibraryFake::default()
        }));
        s.open_top_library(folder("v1", "Movies", "movies"), None);
        assert!(s.poll_browse_page());
        assert_eq!(s.browse_page().unwrap().items[0].name, "A", "by name");
        s.cycle_browse_sort();
        let page = s.browse_page().unwrap();
        assert_eq!(page.sort, LibrarySort::Added);
        assert_eq!(page.items.len(), 2, "reloaded");
        s.toggle_browse_direction();
        assert!(!s.browse_page().unwrap().descending);
        // Random: direction toggle reshuffles (reloads) instead.
        s.set_browse_sort(LibrarySort::Random);
        assert!(!s.browse_page().unwrap().descending);
        s.toggle_browse_direction();
        assert!(!s.browse_page().unwrap().descending, "random has no direction");
        assert_eq!(s.browse_page().unwrap().items.len(), 2);
    }
}

#[cfg(test)]
mod continue_tests {
    use super::*;
    use starsync_core::UserData as CoreUserData;

    fn ep(id: &str, series: &str, last_played_ms: i64) -> JellyfinItem {
        let mut it = JellyfinItem::default();
        it.id = id.to_owned();
        it.name = format!("Ep {id}");
        it.item_type = "Episode".to_owned();
        it.series_id = Some(series.to_owned());
        it.user_data = CoreUserData { last_played_date_ms: Some(last_played_ms), ..CoreUserData::default() };
        it
    }

    const NOW: i64 = 10_000_000_000;

    #[test]
    fn continue_count_tracks_unplayed_episodes_only_when_known() {
        let mut s = State::default();
        let mut item = ep("e", "show", NOW);
        let mut home = HomeData::default();
        assert!(!s.continue_subtitle(&item).contains("+ "));
        home.season_remaining.insert("season".into(), 5);
        home.series_remaining.insert("show".into(), 8);
        item.season_id = Some("season".into());
        s.home = Some(home.into());
        assert!(s.continue_subtitle(&item).ends_with("+ 4 more"));
        item.user_data.played = true;
        assert!(s.continue_subtitle(&item).ends_with("+ 5 more"));
        s.home.as_mut().unwrap().season_remaining.insert("season".into(), 1);
        item.user_data.played = false;
        assert!(!s.continue_subtitle(&item).contains("+ "), "zero left says nothing");
        item.season_id = None;
        item.user_data.played = false;
        assert!(s.continue_subtitle(&item).ends_with("+ 7 more"));
        item.item_type = "Movie".into();
        assert!(!s.continue_subtitle(&item).contains("+ "));
    }

    #[test]
    fn stopped_episode_reconciles_resume_and_rejects_old_home() {
        use crate::sync::session_sink::LibraryStop;
        let mut s = State::default();
        let mut home = HomeData::default();
        let first = ep("one", "show", NOW);
        home.resume.push(first.clone());
        home.next_up.push(ep("two", "show", NOW));
        home.latest.push(("tv".into(), "TV".into(), vec![first]));
        s.home = Some(home.clone().into());
        s.home_server = Some("srv".into());
        let stop = |server: &str, ticks| LibraryStop { server: server.into(), item: "one".into(), ticks };
        s.apply_library_stop(stop("other", None));
        assert_eq!(s.home.as_ref().unwrap().resume.len(), 1);
        s.apply_library_stop(stop("srv", Some(123)));
        assert_eq!(s.home.as_ref().unwrap().resume[0].user_data.playback_position_ticks, 123);
        let generation = s.jf_home_gen;
        s.home_loading = true;
        s.apply_library_stop(stop("srv", None));
        assert!(!s.apply_browse_event(BrowseEvent::Home { generation, result: Ok(home) }));
        assert!(s.home.as_ref().unwrap().resume.is_empty());
        assert!(s.home.as_ref().unwrap().latest[0].2[0].user_data.played);
        assert_eq!(s.continue_items()[0].id, "two");
        assert!(s.library_dirty && !s.home_loading);
    }

    #[test]
    fn recently_played_picks_next_up_and_orders() {
        // home_rows.dart: the resume point was the last thing played
        // in the series → its card; a later finish → the next-up card.
        let resume = ep("e1", "show1", 100);
        let next = ep("e2", "show1", 0);
        let finished = ep("e1", "show1", 200);
        let out = merge_continue(&[resume.clone()], &[next.clone()], &[finished], &HashMap::new(), NOW);
        assert_eq!(out[0].id, "e2", "finished after the resume point → next up");

        let out = merge_continue(&[resume], &[next], &[], &HashMap::new(), NOW);
        assert_eq!(out[0].id, "e1", "no later finish → the resume item");
    }

    #[test]
    fn dismissed_hides_until_played_after() {
        let resume = ep("e1", "show1", 100);
        let mut dismissed = HashMap::new();
        dismissed.insert("show1".to_owned(), 150);
        let out = merge_continue(&[resume.clone()], &[], &[], &dismissed, NOW);
        assert!(out.is_empty(), "played before the dismissal → hidden");
        // at == dismissed still hides (Dart !isAfter).
        dismissed.insert("show1".to_owned(), 100);
        assert!(merge_continue(&[resume.clone()], &[], &[], &dismissed, NOW).is_empty());
        // Played again after → shown.
        dismissed.insert("show1".to_owned(), 50);
        let out = merge_continue(&[resume], &[], &[], &dismissed, NOW);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn stale_series_drop_out_unless_nothing_fresh() {
        let old = ep("e1", "show1", 0);
        let fresh = ep("e2", "show2", NOW - 1000);
        let mut old_fresh = fresh.clone();
        old_fresh.user_data.last_played_date_ms = Some(0);
        // Both stale: the row keeps them (nothing fresher exists).
        let out = merge_continue(&[old.clone(), old_fresh], &[], &[], &HashMap::new(), NOW);
        assert_eq!(out.len(), 2);
        // One fresh: only it survives.
        let out = merge_continue(&[old, fresh], &[], &[], &HashMap::new(), NOW);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "e2");
    }

    #[test]
    fn cached_rows_follow_age_boundaries_and_home_edits() {
        let fresh = ep("e2", "show2", NOW);
        let old = ep("e1", "show1", NOW - CONTINUE_MAX_AGE_MS - 1);
        let row = continue_row(&[old, fresh.clone()], &[], &[], &HashMap::new());
        assert_eq!(row.visible(NOW + CONTINUE_MAX_AGE_MS).len(), 1);
        assert_eq!(row.visible(NOW + CONTINUE_MAX_AGE_MS + 1).len(), 2);

        let mut home = CachedHome::from(HomeData {
            latest: vec![("lib".into(), "TV".into(), vec![fresh])],
            ..Default::default()
        });
        let first = home.latest_rows(false).as_ptr();
        assert_eq!(home.latest_rows(false).as_ptr(), first);
        assert_eq!(home.latest_rows(true)[0].len(), 1);
        home.latest[0].2.clear();
        assert!(home.latest_rows(false)[0].is_empty());
        assert!(home.latest_rows(true)[0].is_empty());
    }

    #[test]
    fn remove_from_continue_dismisses_and_clears_resume() {
        use starsync_core::UserData as UD;
        let mut resume_ep = ep("e1", "show1", 100);
        resume_ep.user_data = UD { playback_position_ticks: 42, last_played_date_ms: Some(100), ..UD::default() };
        let mut series = JellyfinItem::default();
        series.id = "show1".to_owned();
        series.name = "Show 1".to_owned();
        series.item_type = "Series".to_owned();
        let mut fake = LibraryFake::default();
        fake.home = HomeData {
            views: vec![],
            resume: vec![resume_ep.clone()],
            next_up: vec![],
            recently_played: vec![],
            latest: vec![],
            series_created: HashMap::new(),
            series_remaining: HashMap::new(),
            season_remaining: HashMap::new(),
        };
        fake.details = DetailsData { item: series, series: None, seasons: vec![], next: Some(resume_ep) };
        let mut s = State::default();
        s.jellyfin_accounts = Some(Arc::new(std::sync::Mutex::new(crate::jellyfin::AccountsStore::ephemeral())));
        s.library_fake = Some(Arc::new(fake));
        s.home_server = Some("srv1".to_owned());
        s.open_details("srv1", "show1");
        s.home = s.library_fake.as_ref().map(|f| f.home.clone().into());
        assert!(s.details_in_continue(), "the show is in Continue");
        assert_eq!(s.continue_items().len(), 1);

        s.remove_from_continue_details();
        assert_eq!(s.jf_cleared_resume, vec!["e1".to_owned()], "resume cleared via the report path");
        let store = s.jellyfin_accounts.as_ref().unwrap().lock().unwrap();
        assert_eq!(store.continue_dismissed("srv1")["show1"] > 0, true, "dismissal persisted");
        drop(store);
        assert!(s.continue_items().is_empty(), "row no longer shows the show");
        assert!(!s.details.as_ref().unwrap().next.as_ref().unwrap().user_data.is_resumable());
    }
}

#[cfg(test)]
mod latest_tests {
    use super::*;

    const DAY_MS: i64 = 24 * 3600 * 1000;
    const NOW: i64 = 1_767_225_600_000;

    fn episode(id: &str, series: &str, aired: i64, added: i64) -> JellyfinItem {
        let mut ep = JellyfinItem::default();
        ep.id = id.to_owned();
        ep.name = id.to_owned();
        ep.item_type = "Episode".to_owned();
        ep.series_id = Some(series.to_owned());
        ep.series_name = Some(format!("Show {series}"));
        ep.season_id = Some(format!("{series}-s1"));
        ep.parent_index_number = Some(1);
        ep.index_number = Some(1);
        ep.premiere_date_ms = Some(aired);
        ep.date_created_ms = Some(added);
        ep
    }

    fn movie(id: &str, aired: i64, added: i64) -> JellyfinItem {
        let mut m = JellyfinItem::default();
        m.id = id.to_owned();
        m.name = "Old Film".to_owned();
        m.item_type = "Movie".to_owned();
        m.premiere_date_ms = Some(aired);
        m.date_created_ms = Some(added);
        m
    }

    #[test]
    fn freshly_imported_old_show_is_not_hidden() {
        // Kenichi: an old show (aired 2006) imported now as a whole
        // series: its series DateCreated is right next to the episode's.
        let mut series_created = HashMap::new();
        series_created.insert("kenichi".to_owned(), NOW - 2_000);
        let ep = episode("k1", "kenichi", NOW - 7000 * DAY_MS, NOW);
        let cards = latest_cards(&[ep], true, &series_created);
        assert_eq!(cards.len(), 1, "fresh whole-show import stays visible");
        assert_eq!(cards[0].item.id, "k1");
        assert_eq!(cards[0].display.name, "Show kenichi");
        assert_eq!(cards[0].subtitle, "S1E1");
        // A series created after its episode (clock skew/metadata
        // refresh) is also not a late re-release.
        let mut later_series = HashMap::new();
        later_series.insert("kenichi".to_owned(), NOW + 5_000);
        let cards = latest_cards(&[episode("k1", "kenichi", NOW - 7000 * DAY_MS, NOW)], true, &later_series);
        assert_eq!(cards.len(), 1);
    }

    #[test]
    fn late_episode_of_established_show_is_hidden() {
        let mut series_created = HashMap::new();
        series_created.insert("old".to_owned(), NOW - 1000 * DAY_MS);
        let late = episode("late1", "old", NOW - 3000 * DAY_MS, NOW);
        assert!(latest_cards(std::slice::from_ref(&late), true, &series_created).is_empty());
        assert_eq!(latest_cards(&[late.clone()], false, &series_created).len(), 1);
        // Missing series date: conservative fallback keeps it visible.
        assert_eq!(latest_cards(std::slice::from_ref(&late), true, &HashMap::new()).len(), 1);

        // A current episode of an established show is news, not a
        // re-release (aired close to added), even though the series is old.
        let current = episode("cur1", "old", NOW - 2 * DAY_MS, NOW);
        assert!(!is_re_release(&current, &series_created));
        assert_eq!(latest_cards(&[current.clone()], true, &series_created).len(), 1);

        // An old episode added close to the series' own import was part
        // of that import, not late-added later.
        let series_added = NOW - 1000 * DAY_MS;
        let early = episode("early1", "old", series_added - 3000 * DAY_MS, series_added + 10 * DAY_MS);
        assert!(!is_re_release(&early, &series_created));

        // Same established series with a late old episode plus a new
        // one: only the late episode drops out of the group.
        let mixed = [late, current];
        let cards = latest_cards(&mixed, true, &series_created);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].item.id, "cur1");
        assert_eq!(cards[0].subtitle, "S1E1");
    }

    #[test]
    fn mixed_row_filters_only_late_episodes_and_keeps_order_grouping_subtitles() {
        let mut series_created = HashMap::new();
        series_created.insert("new".to_owned(), NOW - 3 * DAY_MS);
        series_created.insert("old".to_owned(), NOW - 1000 * DAY_MS);
        series_created.insert("b".to_owned(), NOW - 2_000);
        let late = episode("late1", "old", NOW - 3000 * DAY_MS, NOW);
        let mut a1 = episode("a1", "new", NOW - 8 * DAY_MS, NOW - 2 * DAY_MS);
        a1.index_number = Some(1);
        let mut a2 = episode("a2", "new", NOW - 1 * DAY_MS, NOW - 1 * DAY_MS);
        a2.index_number = Some(2);
        let old_movie = movie("m", NOW - 5000 * DAY_MS, NOW);
        let b1 = episode("b1", "b", NOW - 4000 * DAY_MS, NOW);

        let items = [late, a2, old_movie, a1, b1];
        let cards = latest_cards(&items, true, &series_created);
        assert_eq!(
            cards.iter().map(|c| c.display.name.as_str()).collect::<Vec<_>>(),
            vec!["Show new", "Old Film", "Show b"],
            "late re-release left out; order preserved; movie kept"
        );
        assert_eq!(cards[0].item.id, "new");
        assert_eq!(cards[0].subtitle, "2 new");
        assert_eq!(cards[1].item.id, "m");
        assert_eq!(cards[2].item.id, "b1");
        assert_eq!(cards[2].subtitle, "S1E1");

        let all = latest_cards(&items, false, &series_created);
        assert_eq!(
            all.iter().map(|c| c.display.name.as_str()).collect::<Vec<_>>(),
            vec!["Show old", "Show new", "Old Film", "Show b"]
        );
    }

    #[test]
    fn movies_and_other_non_episodes_are_never_re_releases() {
        let old_movie = movie("m", NOW - 5000 * DAY_MS, NOW);
        let empty = HashMap::new();
        assert!(!is_re_release(&old_movie, &empty));
        assert_eq!(latest_cards(&[old_movie], true, &empty).len(), 1);

        // A server-grouped series item keeps its "N new" subtitle.
        let mut grouped = JellyfinItem::default();
        grouped.id = "s".to_owned();
        grouped.name = "Grouped".to_owned();
        grouped.item_type = "Series".to_owned();
        grouped.is_folder = true;
        grouped.child_count = Some(4);
        grouped.premiere_date_ms = Some(NOW - 5000 * DAY_MS);
        grouped.date_created_ms = Some(NOW);
        assert!(!is_re_release(&grouped, &empty));
        let cards = latest_cards(std::slice::from_ref(&grouped), true, &empty);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].subtitle, "4 new");
    }

    #[test]
    fn rerelease_thresholds_are_strict_30_days_on_both_axes() {
        let mut series_created = HashMap::new();
        let series_added = NOW - 200 * DAY_MS;
        series_created.insert("s".to_owned(), series_added);

        let added_exact = series_added + 30 * DAY_MS;
        let aired_exact = added_exact - 30 * DAY_MS;
        assert!(!is_re_release(&episode("e1", "s", aired_exact, added_exact), &series_created));

        let added_late = series_added + 30 * DAY_MS + 1;
        let aired_late = added_late - 30 * DAY_MS - 1;
        assert!(is_re_release(&episode("e2", "s", aired_late, added_late), &series_created));

        // Only one axis overdue is not enough.
        let aired_only = episode(
            "e3",
            "s",
            series_added + 5 * DAY_MS - 40 * DAY_MS,
            series_added + 5 * DAY_MS,
        );
        assert!(aired_only.date_created_ms.unwrap() - aired_only.premiere_date_ms.unwrap() > 30 * DAY_MS);
        assert!(!is_re_release(&aired_only, &series_created));
        let series_only = episode("e4", "s", added_late - 10 * DAY_MS, added_late);
        assert!(!is_re_release(&series_only, &series_created));
    }
}

#[cfg(test)]
mod image_pipeline_tests {
    use super::*;

    #[test]
    fn width_step_matches_dart_steps() {
        // images.dart:6-13: next step >= physical width, last beyond.
        for (w, want) in [
            (0.0, 160),
            (150.0, 160),
            (160.0, 160),
            (160.1, 240),
            (300.0, 320),
            (520.0, 640),
            (800.0, 960),
            (1921.0, 2560),
            (9000.0, 2560),
        ] {
            assert_eq!(image_width_step(w), want, "width {w}");
        }
        assert_eq!(IMAGE_QUALITY, 85);
    }

    #[test]
    fn card_urls_use_box_x_dpr_width_steps_and_quality() {
        let mut s = State::default();
        let mut store = crate::jellyfin::AccountsStore::ephemeral();
        store.upsert(crate::jellyfin::JellyfinAccount {
            server_id: "srv1".to_owned(),
            server_name: "S".to_owned(),
            server_version: String::new(),
            urls: vec!["http://jf.example:8096".to_owned()],
            user_id: "u".to_owned(),
            user_name: "me".to_owned(),
            user_image_tag: None,
            token: "T".to_owned(),
            expired: false,
        });
        s.jellyfin_accounts = Some(Arc::new(std::sync::Mutex::new(store)));
        s.render_scale = 2.0;
        let mut item = JellyfinItem::default();
        item.id = "i1".to_owned();
        item.item_type = "Movie".to_owned();
        item.image_tags.insert("Primary".to_owned(), "tag1".to_owned());
        let poster = s.card_image_url("srv1", &item, false).unwrap();
        assert!(poster.contains("maxWidth=320"), "150pt*2=300 -> 320: {poster}");
        assert!(poster.contains("quality=85"), "{poster}");
        let thumb = s.card_image_url("srv1", &item, true).unwrap();
        assert!(thumb.contains("maxWidth=640"), "260pt*2=520 -> 640: {thumb}");
        let ep = s.details_episode_image_url("srv1", &item).unwrap();
        assert!(ep.contains("maxWidth=160"), "64pt*2=128 -> 160: {ep}");
        // Scale 1: poster 150 -> 160.
        s.render_scale = 1.0;
        let poster1 = s.card_image_url("srv1", &item, false).unwrap();
        assert!(poster1.contains("maxWidth=160"), "{poster1}");
    }

    fn pipeline_state(scale: f32) -> State {
        let mut s = State::default();
        let mut store = crate::jellyfin::AccountsStore::ephemeral();
        store.upsert(crate::jellyfin::JellyfinAccount {
            server_id: "srv1".to_owned(),
            server_name: "S".to_owned(),
            server_version: String::new(),
            urls: vec!["http://jf.example:8096".to_owned()],
            user_id: "u".to_owned(),
            user_name: "me".to_owned(),
            user_image_tag: None,
            token: "T".to_owned(),
            expired: false,
        });
        s.jellyfin_accounts = Some(Arc::new(std::sync::Mutex::new(store)));
        s.render_scale = scale;
        s.image_cache = Some(new_image_cache());
        s
    }

    fn max_width_of(url: &str) -> i64 {
        url.split("maxWidth=")
            .nth(1)
            .and_then(|s| s.split('&').next())
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("maxWidth in {url}"))
    }

    fn solid_png(w: u32, h: u32) -> Vec<u8> {
        use image::ImageEncoder as _;
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([40, 90, 140, 255]));
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
            .expect("png encodes");
        out
    }

    #[test]
    fn every_jellyfin_image_url_requests_at_least_the_physical_box_width() {
        let mut series = JellyfinItem::default();
        series.id = "series1".to_owned();
        series.name = "Star Show".to_owned();
        series.item_type = "Series".to_owned();
        series.primary_image_aspect_ratio = Some(2.0 / 3.0);
        series.image_tags.insert("Primary".to_owned(), "p".to_owned());
        series.image_tags.insert("Thumb".to_owned(), "t".to_owned());
        series.image_tags.insert("Logo".to_owned(), "l".to_owned());
        series.backdrop_image_tags.push("b".to_owned());
        let mut ep = JellyfinItem::default();
        ep.id = "ep1".to_owned();
        ep.item_type = "Episode".to_owned();
        ep.image_tags.insert("Primary".to_owned(), "ep".to_owned());
        for scale in [1.0f32, 1.5, 2.0] {
            let s = pipeline_state(scale);
            let check = |what: &str, box_w: f32, url: String| {
                let physical = (box_w * scale).ceil() as i64;
                let want = physical.min(*IMAGE_WIDTH_STEPS.last().unwrap());
                let got = max_width_of(&url);
                assert!(got >= want, "{what}@{scale}: maxWidth {got} < physical box {physical}: {url}");
                assert_eq!(got, image_width_step(box_w * scale), "{what}@{scale}: step for {box_w}pt: {url}");
            };
            check("poster card", 150.0, s.card_image_url("srv1", &series, false).unwrap());
            check("thumb card", 260.0, s.card_image_url("srv1", &series, true).unwrap());
            check("episode tile", 176.0, s.episode_tile_url("srv1", &ep).unwrap());
            check("details episode", 64.0, s.details_episode_image_url("srv1", &ep).unwrap());
            check("series logo", 320.0, s.series_logo_url("srv1", &series).unwrap());
            // Series backdrop: tracked scroll viewport 1240 -> content 1200.
            {
                let cell = s.scroll_cell("series:series1");
                *cell.lock().unwrap() = [0.0, 0.0, 1240.0, 0.0];
            }
            let content_w = series_content_width(&s, "series1");
            assert!((content_w - 1200.0).abs() < 0.01, "content width {content_w}");
            check("series backdrop", content_w, s.series_backdrop_url("srv1", &series).unwrap());
        }
    }

    #[test]
    fn requested_urls_match_the_view_lookup_and_cover_the_physical_box() {
        let mut series = JellyfinItem::default();
        series.id = "series1".to_owned();
        series.name = "Star Show".to_owned();
        series.item_type = "Series".to_owned();
        series.primary_image_aspect_ratio = Some(2.0 / 3.0);
        series.image_tags.insert("Primary".to_owned(), "p".to_owned());
        series.image_tags.insert("Thumb".to_owned(), "t".to_owned());
        series.image_tags.insert("Logo".to_owned(), "l".to_owned());
        series.backdrop_image_tags.push("b".to_owned());
        let mut ep = JellyfinItem::default();
        ep.id = "ep1".to_owned();
        ep.item_type = "Episode".to_owned();
        ep.image_tags.insert("Primary".to_owned(), "ep".to_owned());
        for scale in [1.0f32, 1.5, 2.0] {
            let mut s = pipeline_state(scale);
            {
                let cell = s.scroll_cell("series:series1");
                *cell.lock().unwrap() = [0.0, 0.0, 1240.0, 0.0];
            }
            let backdrop_w = series_content_width(&s, "series1");
            let cases: Vec<(&str, ImageBox, ImageRef, String)> = vec![
                ("poster card", POSTER_CARD_BOX, card_image_ref(&series, false).unwrap(), s.card_image_url("srv1", &series, false).unwrap()),
                ("thumb card", THUMB_CARD_BOX, card_image_ref(&series, true).unwrap(), s.card_image_url("srv1", &series, true).unwrap()),
                ("episode tile", ImageBox::new(176.0, 99.0), episode_tile_image_ref(&ep).unwrap(), s.episode_tile_url("srv1", &ep).unwrap()),
                ("details episode", ImageBox::new(64.0, 36.0), details_episode_image_ref(&ep).unwrap(), s.details_episode_image_url("srv1", &ep).unwrap()),
                ("series logo", ImageBox::new(320.0, 72.0), series.image(ImageType::Logo).unwrap(), s.series_logo_url("srv1", &series).unwrap()),
                ("series backdrop", ImageBox::new(backdrop_w, series_backdrop_height(backdrop_w)), series.image(ImageType::Backdrop).unwrap(), s.series_backdrop_url("srv1", &series).unwrap()),
            ];
            for (what, box_, ref_, view_url) in cases {
                let mut seen = HashSet::new();
                let mut wanted = Vec::new();
                consider_ref(
                    "http://jf.example:8096", Some(ref_), box_, scale,
                    &mut seen, &s.images, &s.image_inflight, &s.image_failed_at, 0, &mut wanted,
                );
                assert_eq!(wanted.len(), 1, "{what}@{scale}: queued once");
                let (url, decode_box) = &wanted[0];
                assert_eq!(url, &view_url, "{what}@{scale}: request URL matches view lookup");
                assert_eq!(*decode_box, box_, "{what}@{scale}: decode box preserved");
                assert!(url.contains("quality=85"), "{what}@{scale}: quality 85: {url}");
                let physical = (box_.width * scale).ceil() as i64;
                let want = physical.min(*IMAGE_WIDTH_STEPS.last().unwrap());
                assert!(max_width_of(url) >= want, "{what}@{scale}: maxWidth below physical box");
            }
            s.details = Some(DetailsState {
                server_id: "srv1".to_owned(),
                item: series.clone(),
                series: None,
                seasons: vec![],
                episodes: vec![],
                next: None,
                target_id: None,
                season_id: None,
                loading: false,
                error: None,
                last_tap: None,
            });
            let banner_url = s.details_banner_url().unwrap();
            let banner_ref = details_banner_ref(&series, &series).unwrap();
            let mut seen = HashSet::new();
            let mut wanted = Vec::new();
            consider_ref(
                "http://jf.example:8096", Some(banner_ref), ImageBox::new(400.0, 180.0), scale,
                &mut seen, &s.images, &s.image_inflight, &s.image_failed_at, 0, &mut wanted,
            );
            assert_eq!(wanted.len(), 1);
            assert_eq!(wanted[0].0, banner_url, "details banner@{scale}: request URL matches view lookup");
            assert_eq!(wanted[0].1, ImageBox::new(400.0, 180.0));
            let want = ((400.0 * scale).ceil() as i64).min(*IMAGE_WIDTH_STEPS.last().unwrap());
            assert!(max_width_of(&banner_url) >= want, "details banner@{scale}: maxWidth below physical box");
        }
    }

    #[test]
    fn decoded_images_cover_their_physical_box_at_1_1_5_and_2x() {
        // (label, box width pt, box height pt, image aspect w/h)
        let cases: [(&str, f32, f32, f32); 8] = [
            ("poster card", 150.0, 225.0, 2.0 / 3.0),
            ("thumb card", 260.0, 146.0, 16.0 / 9.0),
            ("episode tile", 176.0, 99.0, 16.0 / 9.0),
            ("details episode", 64.0, 36.0, 16.0 / 9.0),
            ("details banner", 400.0, 180.0, 16.0 / 9.0),
            ("series logo", 320.0, 72.0, 4.0),
            ("series backdrop", 1200.0, 336.0, 16.0 / 9.0),
            ("series backdrop portrait primary", 600.0, 220.0, 2.0 / 3.0),
        ];
        for scale in [1.0f32, 1.5, 2.0] {
            for &(label, box_w, box_h, aspect) in &cases {
                let step = image_width_step(box_w * scale);
                let src_w = step as u32;
                let src_h = ((step as f32 / aspect).round() as u32).max(1);
                let bytes = solid_png(src_w, src_h);
                let url = format!("http://jf.example/img/{label}/{scale}");
                let mut s = State::default();
                s.render_scale = scale;
                s.image_cache = Some(new_image_cache());
                s.image_inflight.insert(1, (url.clone(), ImageBox::new(box_w, box_h)));
                assert!(s.apply_image_result(1, Ok(bytes), scale), "{label}@{scale}: applied");
                let img = s.images.get(&url).expect("decoded insert");
                let [w, h] = img.wait().expect("image decodes");
                let need_w = (box_w * scale).ceil() as u32;
                let need_h = (box_h * scale).ceil() as u32;
                assert!(
                    w >= need_w && h >= need_h,
                    "{label}@{scale}: decoded {w}x{h} < physical box {need_w}x{need_h}"
                );
                // `load_resized(Fill)` covers the physical box without
                // upscaling, so the `pixels_fit(Fill)` draw lands at
                // 1:1 texels-per-device-pixel (one axis at the box edge).
                let cover = (need_w as f32 / w as f32).max(need_h as f32 / h as f32);
                assert!(
                    cover <= 1.001,
                    "{label}@{scale}: decoded {w}x{h} drawn {cover:.3}x into {need_w}x{need_h}, not 1:1"
                );
                // Bounded memory: never larger than the fetched source,
                // and no square step×1.5 oversize beyond the cover box.
                assert!(
                    w <= src_w && h <= src_h,
                    "{label}@{scale}: decode {w}x{h} exceeds source {src_w}x{src_h}"
                );
            }
        }
    }

    #[test]
    fn card_images_decode_to_exact_physical_box_not_oversized_step_texture() {
        // 1x: poster step 160 source 160×240 -> exact 150×225 box (not
        // 160×240); thumb step 320 source 320×180 -> exact 260×146 box
        // (not 320×180). 2x: 300×450 / 520×292, shrinking the decode
        // below the old `load_scaled(step×1.5)` texture.
        let cases: [(&str, ImageBox, f32, [u32; 2], [u32; 2]); 2] = [
            ("poster", POSTER_CARD_BOX, 2.0 / 3.0, [150, 225], [300, 450]),
            ("thumb", THUMB_CARD_BOX, 16.0 / 9.0, [260, 146], [520, 293]),
        ];
        for (label, box_, aspect, want_1x, want_2x) in cases {
            for (scale, want) in [(1.0f32, want_1x), (2.0f32, want_2x)] {
                let step = image_width_step(box_.width * scale);
                let src_w = step as u32;
                let src_h = ((step as f32 / aspect).round() as u32).max(1);
                let bytes = solid_png(src_w, src_h);
                let cache = new_image_cache();
                let img = load_image_scaled(&cache, bytes, box_, scale);
                assert_eq!(
                    img.wait().expect("image decodes"),
                    want,
                    "{label}@{scale}: exact physical box decode"
                );
                let decoded = want[0] as usize * want[1] as usize;
                let source = src_w as usize * src_h as usize;
                assert!(decoded < source, "{label}@{scale}: exact box shrinks the source texture");
            }
        }
    }

    #[test]
    fn failed_image_backoff_skips_until_ttl_then_retries() {
        let mut failed = HashMap::new();
        let t0 = 1_000_000i64;
        record_image_failure(&mut failed, "http://img/a".to_owned(), t0, Some(500));
        assert!(image_backoff_active(&failed, "http://img/a", t0));
        assert!(image_backoff_active(&failed, "http://img/a", t0 + IMAGE_RETRY_MS - 1));
        assert!(!image_backoff_active(&failed, "http://img/a", t0 + IMAGE_RETRY_MS));
        assert!(!image_backoff_active(&failed, "http://img/other", t0));
    }

    #[test]
    fn failed_image_retries_are_bounded_with_exponential_backoff() {
        let mut failed = HashMap::new();
        let url = "http://img/flaky".to_owned();
        let t0 = 1_000_000i64;
        // Attempt 1 fails at t0: due after 10 s.
        record_image_failure(&mut failed, url.clone(), t0, Some(503));
        assert_eq!(failed[&url].attempts, 1);
        assert!(image_backoff_active(&failed, &url, t0 + IMAGE_RETRY_MS - 1));
        assert!(!image_backoff_active(&failed, &url, t0 + IMAGE_RETRY_MS));
        // Attempt 2 fails at t1: backoff x4 (40 s).
        let t1 = t0 + IMAGE_RETRY_MS;
        record_image_failure(&mut failed, url.clone(), t1, None);
        assert_eq!(failed[&url].attempts, 2);
        assert!(image_backoff_active(&failed, &url, t1 + 40_000 - 1));
        assert!(!image_backoff_active(&failed, &url, t1 + 40_000));
        // Attempt 3 fails at t2: backoff x4 again (160 s).
        let t2 = t1 + 40_000;
        record_image_failure(&mut failed, url.clone(), t2, Some(503));
        assert_eq!(failed[&url].attempts, 3);
        assert!(image_backoff_active(&failed, &url, t2 + 160_000 - 1));
        assert!(!image_backoff_active(&failed, &url, t2 + 160_000));
        // Attempt 4 fails: exhausted, never retried even an hour later.
        let t3 = t2 + 160_000;
        record_image_failure(&mut failed, url.clone(), t3, Some(503));
        assert_eq!(failed[&url].attempts, IMAGE_MAX_ATTEMPTS);
        assert!(image_backoff_active(&failed, &url, t3));
        assert!(image_backoff_active(&failed, &url, t3 + 3_600_000));
        // Permanent 4xx stops after the very first failure.
        let mut permanent = HashMap::new();
        let gone = "http://img/gone".to_owned();
        record_image_failure(&mut permanent, gone.clone(), t0, Some(404));
        assert_eq!(permanent[&gone].attempts, IMAGE_MAX_ATTEMPTS);
        assert!(image_backoff_active(&permanent, &gone, t0 + 10 * 24 * 3600 * 1000));
        // 408/429 are transient, not permanent.
        let mut transient = HashMap::new();
        record_image_failure(&mut transient, gone.clone(), t0, Some(429));
        assert_eq!(transient[&gone].attempts, 1);
        assert!(!image_backoff_active(&transient, &gone, t0 + IMAGE_RETRY_MS));
    }

    use std::io::{BufRead, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    struct ImageStub {
        addr: std::net::SocketAddr,
        image_hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl ImageStub {
        fn start(image_status: u16) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let image_hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let hits = Arc::clone(&image_hits);
            let stop_thread = Arc::clone(&stop);
            // Tiny valid JPEG so decode works if the engine reaches it.
            let rgb = image::RgbImage::from_pixel(8, 8, image::Rgb([200, 10, 10]));
            let mut jpeg: Vec<u8> = Vec::new();
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
                std::io::Cursor::new(&mut jpeg),
                85,
            );
            encoder
                .encode(rgb.as_raw(), rgb.width(), rgb.height(), image::ExtendedColorType::Rgb8)
                .unwrap();
            let join = std::thread::spawn(move || {
                while !stop_thread.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut line = String::new();
                            let _ = reader.read_line(&mut line);
                            loop {
                                let mut h = String::new();
                                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                                    break;
                                }
                            }
                            let target = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                            let path = target.split('?').next().unwrap_or("");
                            let (status, content_type, body): (u16, &str, Vec<u8>) =
                                if path.contains("/Images/") {
                                    hits.fetch_add(1, Ordering::SeqCst);
                                    if image_status == 200 {
                                        (200, "image/jpeg", jpeg.clone())
                                    } else {
                                        (image_status, "text/plain", b"nope".to_vec())
                                    }
                                } else if path.ends_with("/Items/m1") {
                                    (200, "application/json", b"{\"Id\":\"m1\",\"Name\":\"m1\",\"Type\":\"Movie\"}".to_vec())
                                } else {
                                    (200, "application/json", b"{\"Items\":[],\"TotalRecordCount\":0,\"StartIndex\":0}".to_vec())
                                };
                            let reason = if status == 200 { "OK" } else { "Error" };
                            let head = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(&body);
                            let _ = stream.flush();
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                image_hits,
                stop,
                join: Some(join),
            }
        }

        fn stop(mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn test_item(id: &str, tag: &str) -> JellyfinItem {
        let mut item = JellyfinItem::default();
        item.id = id.to_owned();
        item.name = id.to_owned();
        item.item_type = "Movie".to_owned();
        item.image_tags.insert("Primary".to_owned(), tag.to_owned());
        item
    }

    fn test_home(items: Vec<JellyfinItem>) -> HomeData {
        HomeData {
            views: vec![],
            resume: vec![],
            next_up: vec![],
            recently_played: vec![],
            latest: vec![("lib1".to_owned(), "Movies".to_owned(), items)],
            series_created: HashMap::new(),
            series_remaining: HashMap::new(),
            season_remaining: HashMap::new(),
        }
    }

    fn test_state(base_url: &str, home: HomeData) -> (State, crate::jellyfin::JellyfinService) {
        let mut s = State::default();
        let mut store = crate::jellyfin::AccountsStore::ephemeral();
        store.upsert(crate::jellyfin::JellyfinAccount {
            server_id: "srv1".to_owned(),
            server_name: "S".to_owned(),
            server_version: String::new(),
            urls: vec![base_url.to_owned()],
            user_id: "u".to_owned(),
            user_name: "me".to_owned(),
            user_image_tag: None,
            token: "T".to_owned(),
            expired: false,
        });
        s.jellyfin_accounts = Some(Arc::new(std::sync::Mutex::new(store)));
        let service = crate::jellyfin::JellyfinService::new(Arc::new(|| {}));
        s.jellyfin_service = Some(service.clone());
        s.home = Some(home.into());
        s.home_server = Some("srv1".to_owned());
        s.render_scale = 1.0;
        (s, service)
    }

    #[test]
    fn poster_poll_observes_account_expiry_validation_and_default_changes() {
        let (mut s, _service) = test_state("http://old", test_home(Vec::new()));
        assert_eq!(s.poster_source(), Some(("http://old".to_owned(), false)));
        let store = s.jellyfin_accounts.as_ref().unwrap().clone();
        lock_store(&store).mark_expired("srv1");
        assert_eq!(s.poster_source(), Some(("http://old".to_owned(), true)));
        lock_store(&store).apply_validated("srv1", "http://new", None, None);
        assert_eq!(s.poster_source(), Some(("http://new".to_owned(), false)));
        assert!(!s.ensure_home(false));
        let mut other = lock_store(&store).account("srv1").unwrap().clone();
        other.server_id = "srv2".to_owned();
        other.expired = true;
        lock_store(&store).upsert(other);
        lock_store(&store).set_default("srv2");
        assert_eq!(s.poster_source(), Some(("http://new".to_owned(), true)));
        s.library_account = Some("srv1".to_owned());
        assert_eq!(s.poster_source(), Some(("http://new".to_owned(), false)));
        assert!(!s.ensure_home(false));
    }

    #[test]
    fn revalidation_keeps_home_and_ignores_out_of_order_replies() {
        let (mut s, _service) = test_state("http://127.0.0.1:1", test_home(Vec::new()));
        assert!(s.revalidate_library(10.));
        assert!(s.home_loading && s.home.is_some());
        let generation = s.jf_home_gen;
        assert!(!s.revalidate_library(11.));
        assert_eq!(s.jf_home_gen, generation);
        assert!(!s.apply_browse_event(BrowseEvent::Home {
            generation: generation - 1, result: Ok(HomeData::default()),
        }));
        assert_eq!(s.home.as_ref().unwrap().latest.len(), 1);
        s.ui_clock = 12.;
        assert!(s.apply_browse_event(BrowseEvent::Home {
            generation, result: Ok(HomeData::default()),
        }));
        assert!(s.home.as_ref().unwrap().latest.is_empty());
        assert_eq!(s.library_refresh_at, 192.);
    }

    fn pump_images(s: &mut State, service: &crate::jellyfin::JellyfinService) {
        for (generation, result) in service.poll_images() {
            s.apply_image_result(generation, result, 1.0);
        }
    }

    fn wait_image_landed(s: &mut State, service: &crate::jellyfin::JellyfinService, url: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            pump_images(s, service);
            if s.images.contains_key(url) && s.image_inflight.is_empty() {
                return;
            }
            assert!(Instant::now() < deadline, "image landed: {url}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_failure_recorded(s: &mut State, service: &crate::jellyfin::JellyfinService, url: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            pump_images(s, service);
            if s.image_failed_at.contains_key(url) && s.image_inflight.is_empty() {
                return;
            }
            assert!(Instant::now() < deadline, "failure recorded: {url}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn poster_bytes_share_allocations_and_track_replacements_and_evictions() {
        let mut cache = PosterBytes::default();
        let bytes: Arc<[u8]> = vec![0; 65536].into();
        cache.insert("0".into(), vec![1].into());
        for n in 0..IMAGE_BYTES_CAP {
            cache.insert(n.to_string(), bytes.clone());
        }
        assert_eq!(cache.total, IMAGE_BYTES_MAX);
        assert!(Arc::ptr_eq(cache.get("0").unwrap(), &bytes));
        cache.insert("1".into(), vec![2; 65537].into());
        // Reading 0 and replacing 1 protect both from byte pressure.
        assert!(cache.get("2").is_none());
        assert_eq!(cache.total, IMAGE_BYTES_MAX - 65535);
        cache.insert("another".into(), vec![3].into());
        cache.insert("last".into(), vec![4].into());
        assert!(cache.get("3").is_none());
        assert_eq!(cache.get("1").unwrap().len(), 65537);
        assert_eq!(cache.total, (IMAGE_BYTES_CAP - 2) * bytes.len() + 3);
    }

    #[test]
    fn poster_display_retains_decoded_and_compressed_entries_across_prefetch() {
        let mut s = State::default();
        let cache = new_image_cache();
        let bytes: Arc<[u8]> = solid_png(8, 8).into();
        let image = load_image_scaled(&cache, bytes.clone(), ImageBox::new(8.0, 8.0), 1.0);
        image.wait().unwrap();
        for n in 0..IMAGE_CACHE_CAP {
            s.image_bytes.insert(n.to_string(), bytes.clone());
            s.insert_image(n.to_string(), image.clone());
        }
        assert!(s.poster("0").is_some());
        assert!(s.images.contains_key("1"), "prefetch probe");
        s.image_bytes.insert("new".into(), bytes);
        s.insert_image("new".into(), image);
        assert!(s.poster("0").is_some());
        assert!(s.image_bytes.get("0").is_some());
        assert!(!s.images.contains_key("1"));
        assert!(s.image_bytes.get("1").is_none());
        assert_eq!(s.images.entries.len(), IMAGE_CACHE_CAP);
        assert_eq!(s.image_bytes.cache.entries.len(), IMAGE_BYTES_CAP);
    }

    #[test]
    fn landed_images_survive_navigation_tabs_refresh_and_decode_eviction() {
        let stub = ImageStub::start(200);
        let item = test_item("m1", "tag1");
        let home = test_home(vec![item.clone()]);
        let base = format!("http://{}", stub.addr);
        let (mut s, service) = test_state(&base, home.clone());
        let poster_url = s.card_image_url("srv1", &item, false).unwrap();
        assert!(poster_url.contains("maxWidth=160"), "{poster_url}");
        assert!(s.request_posters());
        wait_image_landed(&mut s, &service, &poster_url);
        assert_eq!(stub.image_hits.load(Ordering::SeqCst), 1, "poster fetched once");
        assert!(s.image_bytes.get(&poster_url).is_some());

        // Open details for the same item: one banner URL (new width
        // step) is requested once; closing/reopening it refetches nothing.
        s.details = Some(DetailsState {
            server_id: "srv1".to_owned(),
            item: item.clone(),
            series: None,
            seasons: vec![],
            episodes: vec![],
            next: None,
            target_id: None,
            season_id: None,
            loading: false,
            error: None,
            last_tap: None,
        });
        let banner_url = s.details_banner_url().unwrap();
        assert!(banner_url.contains("maxWidth=480"), "{banner_url}");
        assert!(s.request_posters());
        wait_image_landed(&mut s, &service, &banner_url);
        assert_eq!(stub.image_hits.load(Ordering::SeqCst), 2, "banner fetched once");

        s.details = None;
        assert!(!s.request_posters(), "home poster cached");
        s.details = Some(DetailsState {
            server_id: "srv1".to_owned(),
            item: item.clone(),
            series: None,
            seasons: vec![],
            episodes: vec![],
            next: None,
            target_id: None,
            season_id: None,
            loading: false,
            error: None,
            last_tap: None,
        });
        assert!(!s.request_posters(), "reopened details banner cached");
        assert_eq!(stub.image_hits.load(Ordering::SeqCst), 2);

        // Tab switches and library-source switches keep the cache.
        s.select_tab(crate::state::ShellTab::Schedule);
        assert!(!s.request_posters());
        s.select_tab(crate::state::ShellTab::Library);
        s.library_source = LibrarySource::Files;
        assert!(!s.request_posters());
        s.library_source = LibrarySource::Link;
        assert!(!s.request_posters());
        s.library_source = LibrarySource::Jellyfin;
        assert!(!s.request_posters());
        assert_eq!(stub.image_hits.load(Ordering::SeqCst), 2, "tab/source switches refetched nothing");

        // Refresh drops the browse memo/reloads details but keeps
        // landed images: neither poster nor banner is fetched again.
        s.refresh_library();
        s.home = Some(home.into());
        s.home_server = Some("srv1".to_owned());
        let _ = s.request_posters();
        assert_eq!(
            stub.image_hits.load(Ordering::SeqCst),
            2,
            "refresh did not refetch successful images"
        );

        // Simulate the decoded cache evicting the poster while raw
        // bytes remain: request_posters re-decodes locally, no HTTP.
        s.images.remove(&poster_url);
        assert!(s.request_posters(), "evicted decode rebuilt from cached bytes");
        assert!(s.images.contains_key(&poster_url));
        std::thread::sleep(Duration::from_millis(20));
        pump_images(&mut s, &service);
        assert_eq!(
            stub.image_hits.load(Ordering::SeqCst),
            2,
            "decode eviction did not refetch over HTTP"
        );

        drop(s);
        drop(service);
        stub.stop();
    }

    #[test]
    fn failed_image_is_not_retried_every_poll_or_forever() {
        let stub = ImageStub::start(404);
        let item = test_item("missing", "tag1");
        let home = test_home(vec![item]);
        let base = format!("http://{}", stub.addr);
        let (mut s, service) = test_state(&base, home);
        let url = s.card_image_url("srv1", &test_item("missing", "tag1"), false).unwrap();
        assert!(s.request_posters());
        wait_failure_recorded(&mut s, &service, &url);
        assert_eq!(stub.image_hits.load(Ordering::SeqCst), 1, "one attempt");
        // A permanent 404 is not re-enqueued on repeated polls.
        for _ in 0..20 {
            assert!(!s.request_posters(), "permanent failure stays suppressed");
            pump_images(&mut s, &service);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(stub.image_hits.load(Ordering::SeqCst), 1, "no repeated wave");
        assert!(s.image_inflight.is_empty());
        // Explicit refresh clears the negative cache: one more bounded
        // try, then suppressed again.
        let item = test_item("missing", "tag1");
        let home = test_home(vec![item]);
        s.refresh_library();
        s.home = Some(home.into());
        s.home_server = Some("srv1".to_owned());
        assert!(s.request_posters(), "refresh retried the failed URL once");
        wait_failure_recorded(&mut s, &service, &url);
        assert_eq!(stub.image_hits.load(Ordering::SeqCst), 2);
        for _ in 0..5 {
            assert!(!s.request_posters());
        }
        assert_eq!(stub.image_hits.load(Ordering::SeqCst), 2);
        drop(s);
        drop(service);
        stub.stop();
    }

    #[test]
    fn transient_image_failure_respects_backoff_between_attempts() {
        let stub = ImageStub::start(503);
        let item = test_item("flaky", "tag1");
        let home = test_home(vec![item.clone()]);
        let base = format!("http://{}", stub.addr);
        let (mut s, service) = test_state(&base, home);
        let url = s.card_image_url("srv1", &item, false).unwrap();
        assert!(s.request_posters());
        wait_failure_recorded(&mut s, &service, &url);
        assert_eq!(stub.image_hits.load(Ordering::SeqCst), 1);
        // Inside the 10 s backoff repeated polls enqueue nothing.
        for _ in 0..10 {
            assert!(!s.request_posters());
            pump_images(&mut s, &service);
        }
        assert_eq!(stub.image_hits.load(Ordering::SeqCst), 1, "no retry hot-loop during backoff");
        let failure = s.image_failed_at.get(&url).copied().expect("failure recorded");
        assert_eq!(failure.attempts, 1);
        assert!(failure.retry_at_ms > crate::sync::now_ms());
        drop(s);
        drop(service);
        stub.stop();
    }
}
