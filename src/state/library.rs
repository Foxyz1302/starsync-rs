//! Library state: Jellyfin home/search/details browsing, the Link
//! tab's open path, and the Files folder store list.
//!
//! Format/merge helpers are ports of Dart `jellyfin/format.dart`
//! and `jellyfin/home_rows.dart` (Continue merge without the
//! dismissed map — continue-dismissal is a settings affordance).
//! The worker transport is `JellyfinService`'s browse jobs; tests
//! inject answers through [`LibraryFake`] instead.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use rune::{Image, ImageCache, TextEdit, Tx};
use starsync_core::jellyfin::{ItemKind, UserData as JfUserData};
use starsync_core::{ImageType, JellyfinItem, JellyfinRef};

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

/// Synchronous fake browse answers (tests + `--snap` seeding):
/// every request lands immediately from these fields.
#[derive(Debug, Clone, Default)]
pub(crate) struct LibraryFake {
    pub home: HomeData,
    pub search: Vec<JellyfinItem>,
    pub details: DetailsData,
    pub episodes: Vec<JellyfinItem>,
}

impl Default for HomeData {
    fn default() -> Self {
        Self { views: Vec::new(), resume: Vec::new(), next_up: Vec::new(), latest: Vec::new() }
    }
}

impl Default for DetailsData {
    fn default() -> Self {
        Self { item: JellyfinItem::default(), seasons: Vec::new(), next: None }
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

/// The Continue row merge (home_rows.dart mergeContinue, minus the
/// dismissed map): one card per series, most recently played first;
/// series untouched >60 days drop out unless nothing else is left.
pub(crate) fn merge_continue(
    resume: &[JellyfinItem],
    next_up: &[JellyfinItem],
    recently_played: &[JellyfinItem],
    now_ms: i64,
) -> Vec<JellyfinItem> {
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
        cards.push((item, later(resumed_at, done), i));
    }
    cards.sort_by(|a, b| match (a.1, b.1) {
        (None, None) => a.2.cmp(&b.2),
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(x), Some(y)) => y.cmp(&x).then(a.2.cmp(&b.2)),
    });
    let fresh: Vec<JellyfinItem> = cards
        .iter()
        .filter(|c| c.1.is_some_and(|at| now_ms - at <= CONTINUE_MAX_AGE_MS))
        .map(|c| c.0.clone())
        .collect();
    if !fresh.is_empty() {
        return fresh;
    }
    cards.into_iter().map(|c| c.0).collect()
}

const RERELEASE_AGE_MS: i64 = 30 * 24 * 3600 * 1000;

fn is_re_release(item: &JellyfinItem) -> bool {
    match (item.premiere_date_ms, item.date_created_ms) {
        (Some(aired), Some(added)) => added - aired > RERELEASE_AGE_MS,
        _ => false,
    }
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
/// latestCards, re-releases hidden).
pub(crate) fn latest_cards(items: &[JellyfinItem]) -> Vec<LatestCard> {
    let mut groups: HashMap<String, Vec<JellyfinItem>> = HashMap::new();
    let mut out: Vec<String> = Vec::new(); // series id = group, "" prefix item index marker
    let mut singles: HashMap<usize, JellyfinItem> = HashMap::new();
    for (idx, item) in items.iter().filter(|i| !is_re_release(i)).enumerate() {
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

/// Queue one card's poster URL if unseen/uncached/not in flight.
fn consider_url(
    snap: &AccountSnap,
    item: &JellyfinItem,
    thumb: bool,
    seen: &mut HashSet<String>,
    images: &HashMap<String, Image>,
    inflight: &HashMap<u64, String>,
    wanted: &mut Vec<(String, i64)>,
) {
    let ref_ = if thumb {
        item.own_image(ImageType::Thumb, 0)
            .or_else(|| item.image(ImageType::Thumb))
            .or_else(|| item.image(ImageType::Backdrop))
            .or_else(|| item.image(ImageType::Primary))
    } else {
        item.image(ImageType::Primary)
    };
    if let Some(ref_) = ref_ {
        let client = JellyfinClient::with_auth(&snap.base_url, snap.client_info.clone(), None, None, std::time::Duration::from_secs(5));
        let url = client.image_url(&ref_, Some(480), None, 90);
        if seen.insert(url.clone()) && !images.contains_key(&url) && !inflight.values().any(|u| *u == url) {
            wanted.push((url, if thumb { 480 } else { 360 }));
        }
    }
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
pub(crate) const ROW_HEADLINE_H: f32 = 22.0;
pub(crate) const ROW_BLOCK_GAP: f32 = 4.0;
pub(crate) const ROW_SPACER_H: f32 = 16.0;
/// Title+subtitle block under a card picture (pt5 + 13pt + gap1 +
/// 12pt lines, rounded up).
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
/// (`[offset_x, offset_y, viewport_w, viewport_h]`) plus one card
/// of overscan each side. Unknown width → everything.
pub(crate) fn visible_card_range(count: usize, card_w: f32, cell: [f32; 4]) -> (usize, usize) {
    if count == 0 || cell[2] <= 0.0 || card_w <= 0.0 {
        return (0, count);
    }
    let pitch = card_w + CARD_GAP;
    let x0 = cell[0];
    let x1 = x0 + cell[2];
    let start = (((x0 - pitch) / pitch).floor() as i64).clamp(0, count as i64) as usize;
    let end = (((x1 + pitch) / pitch).ceil() as i64).clamp(0, count as i64) as usize;
    (start, end.max(start))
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

    /// Server selector press: cycle to the next linked account
    /// (the dropdown menu is Dart's AppSelect; cycling is the
    /// interim keyboard-free equivalent — flagged). With no
    /// account it goes to Settings (the sign-in shortcut).
    pub(crate) fn cycle_library_account(&mut self) {
        let ids: Vec<String> = match &self.jellyfin_accounts {
            Some(store) => lock_store(store).accounts().iter().map(|a| a.server_id.clone()).collect(),
            None => Vec::new(),
        };
        if ids.is_empty() {
            self.select_tab(crate::state::ShellTab::Settings);
            return;
        }
        let current = self.library_account_id().unwrap_or_default();
        let next = ids
            .iter()
            .find(|id| **id != current)
            .cloned()
            .unwrap_or_else(|| ids[0].clone());
        self.library_account = Some(next);
        self.home = None;
        self.home_server = None;
        self.home_error = None;
        self.search_results.clear();
        self.library_search_term = None;
    }

    pub(crate) fn refresh_library(&mut self) {
        self.home = None;
        self.home_server = None;
        self.home_error = None;
        self.home_loading = false;
    }

    pub(crate) fn submit_library_search(&mut self) {
        let term = self.library_search.text.trim().to_owned();
        if term.is_empty() {
            self.clear_library_search();
            return;
        }
        self.library_search_term = Some(term);
        if let Some(fake) = &self.library_fake {
            self.search_results = fake.search.clone();
            self.search_loading = false;
            return;
        }
        self.search_loading = true;
        self.jf_search_gen += 1;
        let generation = self.jf_search_gen;
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.selected_snap()) {
            service.start_search(generation, snap, self.library_search_term.as_deref().unwrap_or(""));
        } else {
            self.search_loading = false;
        }
    }

    pub(crate) fn clear_library_search(&mut self) {
        self.library_search = TextEdit::new("");
        self.library_search_term = None;
        self.search_results.clear();
        self.search_loading = false;
    }

    /// A card press: open the details panel for [item_id] on
    /// [server_id] (fetches the full item + seasons/next).
    pub(crate) fn open_details(&mut self, server_id: &str, item_id: &str) {
        if let Some(fake) = &self.library_fake {
            let data = fake.details.clone();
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

    /// The details banner image URL (backdrop → thumb → episode
    /// primary → primary, details_panel.dart:251-254).
    pub(crate) fn details_banner_url(&self) -> Option<String> {
        let d = self.details.as_ref()?;
        let snap = self.account_snap(&d.server_id)?;
        let shown = &d.item;
        let ref_ = shown.image(ImageType::Backdrop)
            .or_else(|| shown.image(ImageType::Thumb))
            .or_else(|| if shown.kind() == ItemKind::Episode { shown.own_image(ImageType::Primary, 0) } else { None })
            .or_else(|| shown.image(ImageType::Primary))?;
        let client = JellyfinClient::with_auth(&snap.base_url, snap.client_info.clone(), None, None, std::time::Duration::from_secs(5));
        Some(client.image_url(&ref_, Some(800), None, 90))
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
        pool.into_iter().find(|i| i.id == item_id).cloned()
    }

    fn apply_details_data(&mut self, server_id: &str, data: DetailsData, fake_episodes: Vec<JellyfinItem>) {
        let DetailsData { item, seasons, next } = data;
        let season_id = pick_season(&seasons, next.as_ref());
        let loading = season_id.is_some() && fake_episodes.is_empty() && self.library_fake.is_none();
        let series_id = if item.kind() == ItemKind::Series {
            Some(item.id.clone())
        } else {
            item.series_id.clone()
        };
        self.details = Some(DetailsState {
            server_id: server_id.to_owned(),
            item,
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

    /// Episode row press (Dart `_tapEpisode`): click picks the
    /// episode, a second click within the double-click window
    /// puts it up. [now] is `Tx::clock` seconds.
    pub(crate) fn tap_episode(&mut self, episode_id: &str, now: f64) {
        let again = self
            .details
            .as_ref()
            .and_then(|d| d.last_tap.as_ref())
            .is_some_and(|(id, at)| id == episode_id && now - *at <= 0.35);
        if let Some(d) = &mut self.details {
            d.target_id = Some(episode_id.to_owned());
            d.last_tap = if again { None } else { Some((episode_id.to_owned(), now)) };
        }
        if again {
            self.play_episode(episode_id);
        }
    }

    /// The episode Play puts up (series): picked target, else
    /// next-up, else first unwatched, else first (details_panel).
    pub(crate) fn details_target(&self) -> Option<JellyfinItem> {
        let d = self.details.as_ref()?;
        if d.item.kind() == ItemKind::Series {
            if let Some(tid) = &d.target_id {
                if let Some(e) = d.episodes.iter().find(|e| &e.id == tid) {
                    return Some(e.clone());
                }
            }
            if let Some(next) = &d.next {
                if let Some(e) = d.episodes.iter().find(|e| e.id == next.id) {
                    return Some(e.clone());
                }
                return Some(next.clone());
            }
            d.episodes.iter().find(|e| !e.user_data.played).cloned().or_else(|| d.episodes.first().cloned())
        } else if d.item.kind() == ItemKind::Episode {
            if let Some(tid) = &d.target_id {
                if let Some(e) = d.episodes.iter().find(|e| &e.id == tid) {
                    return Some(e.clone());
                }
            }
            Some(d.item.clone())
        } else {
            is_playable(&d.item).then(|| d.item.clone())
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
        let Some(item) = self
            .details
            .as_ref()
            .and_then(|d| d.episodes.iter().find(|e| e.id == episode_id).cloned())
        else {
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
        if self.sync.is_none() {
            if let Some(d) = &mut self.details {
                d.error = Some("Connect to a server first — then Play puts this up for everyone there.".to_owned());
            }
            return;
        }
        let ref_ = JellyfinRef::from_item(item, &server_id);
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.swap_jellyfin(&ref_, None);
            self.send_msgs(msgs);
        }
        // Send-side art (Dart `_sendArt` jellyfin branch).
        if let Some((poster, banner)) = self.jellyfin_art_urls(&server_id, item) {
            if poster.is_some() || banner.is_some() {
                self.note_pending_art(crate::state::art::ArtKind::Urls { poster, banner });
            }
        }
        self.media_opened = true;
        self.details = None;
    }

    /// Mark played/unplayed on the panel subject (a show's marks
    /// are the whole show's; an episode's its own — details_panel).
    /// Applied locally at once (Dart `marked`), reported off-thread.
    pub(crate) fn mark_details(&mut self, played: bool) {
        let Some(subject_id) = self.details.as_ref().map(|d| {
            if d.item.kind() == ItemKind::Series {
                d.item.id.clone()
            } else if d.item.kind() == ItemKind::Episode {
                d.target_id.clone().unwrap_or_else(|| d.item.id.clone())
            } else {
                d.item.id.clone()
            }
        }) else {
            return;
        };
        let server_id = self.details.as_ref().map(|d| d.server_id.clone()).unwrap_or_default();
        self.apply_played_local(&subject_id, &JfUserData { played, ..Default::default() });
        self.jf_marks.push((subject_id.clone(), played));
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) {
            service.start_mark(snap, &subject_id, played);
        }
    }

    fn apply_played_local(&mut self, item_id: &str, user_data: &JfUserData) {
        let mut set = |item: &mut JellyfinItem| {
            if item.id == item_id {
                item.user_data = user_data.clone();
            }
        };
        if let Some(home) = &mut self.home {
            home.resume.iter_mut().for_each(&mut set);
            home.next_up.iter_mut().for_each(&mut set);
            for (_, _, items) in &mut home.latest {
                items.iter_mut().for_each(&mut set);
            }
        }
        self.search_results.iter_mut().for_each(&mut set);
        if let Some(d) = &mut self.details {
            set(&mut d.item);
            d.seasons.iter_mut().for_each(&mut set);
            d.episodes.iter_mut().for_each(&mut set);
            if let Some(n) = &mut d.next {
                set(n);
            }
        }
    }

    // -- Link tab -----------------------------------------------------

    /// Open the Link tab's URL through the existing swap paths
    /// (Jellyfin-link ref / through-me probe / direct), remembering
    /// it as a recent. Without a session there is nowhere to put
    /// it up (flagged: no local-only play in this slice).
    pub(crate) fn open_link_from_library(&mut self) {
        let url = self.link_text.text.trim().to_owned();
        if url.is_empty() {
            return;
        }
        let title = url
            .split(['?', '#'])
            .next()
            .unwrap_or(&url)
            .rsplit('/')
            .next()
            .filter(|t| !t.is_empty())
            .unwrap_or(&url)
            .to_owned();
        self.settings.add_recent_link(&url, &title);
        if self.sync.is_none() {
            self.link_note = Some("Connect to a server first — then Open puts this up for everyone there.".to_owned());
            return;
        }
        self.link_note = None;
        self.swap_url_text = TextEdit::new(&url);
        self.media_opened = true;
        self.submit_swap();
    }

    pub(crate) fn reopen_recent_link(&mut self, index: usize) {
        let Some(link) = self.settings.recent_links.get(index).cloned() else { return };
        self.link_text = TextEdit::new(&link.url);
        self.open_link_from_library();
    }

    pub(crate) fn add_folder_path(&mut self, path: &str) {
        // Dart `_addFolder`: store it, then open (and scan) its place.
        self.add_files_folder(path);
    }

    // -- polling -------------------------------------------------------

    /// Per-frame library work: home load/kick, browse/search/
    /// details/marks/image landings, poster requests. Returns true
    /// on any visible change.
    pub(crate) fn poll_library(&mut self, _now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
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
        if browsing {
            changed |= self.ensure_home();
        }
        if let Some(service) = self.jellyfin_service.clone() {
            for event in service.poll_browse() {
                changed |= self.apply_browse_event(event);
            }
            for (item_id, played, result) in service.poll_marks() {
                if let Ok(user_data) = result {
                    self.apply_played_local(&item_id, &user_data);
                    self.jf_marks.push((item_id, played));
                    changed = true;
                }
            }
            let scale = tx.scale();
            for (generation, result) in service.poll_images() {
                let Some(url) = self.image_inflight.remove(&generation) else { continue };
                if let Ok(bytes) = result {
                    if let Some(cache) = &self.image_cache {
                        let image = cache.load_scaled(bytes, 320.0, scale);
                        self.insert_image(url, image);
                        changed = true;
                    }
                }
            }
        }
        if browsing || self.details.is_some() {
            changed |= self.request_posters();
        }
        // Files scans land here too (the Files tab's share of the
        // per-frame library work).
        changed |= self.poll_files(tx.scale());
        changed
    }

    fn ensure_home(&mut self) -> bool {
        let server_id = match self.library_account_id() {
            Some(id) => id,
            None => {
                if let Some(fake) = &self.library_fake {
                    if self.home.is_none() {
                        self.home = Some(fake.home.clone());
                        self.home_server = Some(String::new());
                        return true;
                    }
                }
                return false;
            }
        };
        if self.home_server.as_deref() == Some(server_id.as_str()) || self.home_loading {
            return false;
        }
        if let Some(fake) = &self.library_fake {
            self.home = Some(fake.home.clone());
            self.home_server = Some(server_id);
            self.home_error = None;
            return true;
        }
        let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(&server_id)) else {
            return false;
        };
        self.jf_home_gen += 1;
        let generation = self.jf_home_gen;
        self.home_loading = true;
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
                match result {
                    Ok(data) => {
                        self.home = Some(data);
                        self.home_error = None;
                    }
                    Err(e) => {
                        if e.is_unauthorized() {
                            if let (Some(store), Some(sid)) = (&self.jellyfin_accounts, self.home_server.clone()) {
                                lock_store(store).mark_expired(&sid);
                            }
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
                    Ok(items) => self.search_results = items,
                    Err(e) => {
                        self.search_results.clear();
                        self.home_error = Some(short_error(&e.message));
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
        }
    }

    /// Bounded poster cache insert (cap 128 entries, FIFO evict).
    pub(crate) fn insert_image(&mut self, url: String, image: Image) {
        const CAP: usize = 128;
        if !self.images.contains_key(&url) {
            self.image_order.push_back(url.clone());
            while self.image_order.len() > CAP {
                if let Some(old) = self.image_order.pop_front() {
                    self.images.remove(&old);
                }
            }
        }
        self.images.insert(url, image);
    }

    /// The decoded poster for [url], if landed and usable.
    pub(crate) fn poster(&self, url: &str) -> Option<&Image> {
        self.images.get(url).filter(|img| img.is_ready() && img.error().is_none())
    }

    /// The shared scroll tracker cell for [key] (see the
    /// `library_scroll` field): `on_scroll_offset` closures write
    /// `[offset_x, offset_y, viewport_w, viewport_h]` into it.
    pub(crate) fn scroll_cell(&self, key: &str) -> Arc<std::sync::Mutex<[f32; 4]>> {
        let mut map = self.library_scroll.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(key.to_owned())
            .or_insert_with(|| Arc::new(std::sync::Mutex::new([0.0; 4])))
            .clone()
    }

    pub(crate) fn scroll_values(&self, key: &str) -> [f32; 4] {
        *self.scroll_cell(key).lock().unwrap_or_else(|e| e.into_inner())
    }

    fn request_posters(&mut self) -> bool {
        let Some(service) = self.jellyfin_service.clone() else { return false };
        if self.library_fake.is_some() {
            return false;
        }
        let server_id = self.details.as_ref().map(|d| d.server_id.clone()).unwrap_or_else(|| self.home_server.clone().unwrap_or_default());
        let Some(snap) = self.account_snap(&server_id) else { return false };
        let mut wanted: Vec<(String, i64)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        if let Some(home) = &self.home {
            // Visible-range fetching (the owner finding: posters
            // loaded past the visible area): only row blocks
            // intersecting the page viewport (+overscan) queue
            // fetches, and within a block only cards intersecting
            // its horizontal viewport (+one card). Ranges come
            // from the tracked scroll cells; unknown (first
            // layout) falls back to everything, in row order.
            let page = self.scroll_values("");
            let (view_y, view_h) = (page[1], page[3]);
            let mut y = 0.0f32;
            let cont = self.continue_items();
            if !cont.is_empty() {
                let total = row_block_total_h(true);
                if block_intersects(y, total, view_y, view_h) {
                    let (s, e) = visible_card_range(cont.len(), 260.0, self.scroll_values("row-continue-cards"));
                    for item in cont[s..e].iter() {
                        consider_url(&snap, item, true, &mut seen, &self.images, &self.image_inflight, &mut wanted);
                    }
                }
                y += total;
            }
            for (view_id, _, items) in home.latest.iter().take(3) {
                let cards_list = latest_cards(items);
                if cards_list.is_empty() {
                    continue;
                }
                let thumb = home.views.iter().find(|v| &v.id == view_id).is_some_and(|v| v.collection_type.as_deref() == Some("homevideos"));
                let total = row_block_total_h(thumb);
                if block_intersects(y, total, view_y, view_h) {
                    let w = if thumb { 260.0 } else { 150.0 };
                    let key = format!("row-latest-{view_id}-cards");
                    let (s, e) = visible_card_range(cards_list.len(), w, self.scroll_values(&key));
                    for card in &cards_list[s..e] {
                        consider_url(&snap, &card.display, thumb, &mut seen, &self.images, &self.image_inflight, &mut wanted);
                    }
                }
                y += total;
            }
        }
        if let Some(d) = &self.details {
            consider_url(&snap, &d.item, true, &mut seen, &self.images, &self.image_inflight, &mut wanted);
            if let Some(url) = self.details_banner_url() {
                if seen.insert(url.clone()) && !self.images.contains_key(&url) && !self.image_inflight.values().any(|u| *u == url) {
                    wanted.push((url, 800));
                }
            }
            for e in d.episodes.iter().take(12) {
                consider_url(&snap, e, true, &mut seen, &self.images, &self.image_inflight, &mut wanted);
            }
        }
        let mut changed = false;
        for (url, _) in wanted {
            if self.image_inflight.len() >= 6 {
                break;
            }
            self.jf_image_gen += 1;
            let generation = self.jf_image_gen;
            self.image_inflight.insert(generation, url.clone());
            service.start_image(generation, &url);
            changed = true;
        }
        changed
    }

    /// Image URL for a card/banner ref on [server_id] (the view's
    /// cache key; requests happen in `request_posters`).
    pub(crate) fn card_image_url(&self, server_id: &str, item: &JellyfinItem, thumb: bool) -> Option<String> {
        let snap = self.account_snap(server_id)?;
        let ref_ = if thumb {
            item.own_image(ImageType::Thumb, 0)
                .or_else(|| item.image(ImageType::Thumb))
                .or_else(|| item.image(ImageType::Backdrop))
                .or_else(|| item.image(ImageType::Primary))
        } else {
            item.image(ImageType::Primary)
        }?;
        let client = JellyfinClient::with_auth(&snap.base_url, snap.client_info.clone(), None, None, std::time::Duration::from_secs(5));
        Some(client.image_url(&ref_, Some(480), None, 90))
    }

    /// Continue row items (merged) for the current home data.
    pub(crate) fn continue_items(&self) -> Vec<JellyfinItem> {
        let Some(home) = &self.home else { return Vec::new() };
        let now_ms = crate::sync::now_ms();
        merge_continue(&home.resume, &home.next_up, &[], now_ms)
    }
}

/// Dart's season choice (details_panel.dart:213-217): the target's
/// season, else the first unwatched season, else the first.
fn pick_season(seasons: &[JellyfinItem], next: Option<&JellyfinItem>) -> Option<String> {
    if let Some(next) = next {
        if let Some(season_id) = &next.season_id {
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
pub(crate) type ImageMap = HashMap<String, Image>;
pub(crate) type ImageOrder = VecDeque<String>;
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

    let mut view = item("view1", "Shows", "CollectionFolder");
    view.collection_type = Some("tvshows".to_owned());
    let mut movies_view = item("view2", "Movies", "CollectionFolder");
    movies_view.collection_type = Some("movies".to_owned());

    LibraryFake {
        home: HomeData {
            views: vec![view, movies_view],
            resume: vec![ep.clone()],
            next_up: vec![],
            latest: vec![
                ("view1".to_owned(), "Shows".to_owned(), vec![ep.clone(), series.clone()]),
                ("view2".to_owned(), "Movies".to_owned(), vec![movie]),
            ],
        },
        details: DetailsData { item: series, seasons: vec![season], next: Some(ep.clone()) },
        episodes: vec![ep, ep2],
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
        let cell = s.scroll_cell("row-continue-cards");
        *cell.lock().unwrap() = [10.0, 20.0, 300.0, 400.0];
        assert_eq!(s.scroll_values("row-continue-cards"), [10.0, 20.0, 300.0, 400.0]);
        assert_eq!(s.scroll_values(""), [0.0; 4], "page cell untouched");
    }
}
