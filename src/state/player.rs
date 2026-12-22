//! The Minimal player's model (q6): now-playing text, chapter/skip
//! marks over the sampled chapters+segments, the status pill's
//! words, adjacent-episode fetch state, track picks, prev/next
//! episode actions, reload/screenshot/copy-link, and the player
//! toggles (sharp video, remaining time). Pure-ish helpers are
//! unit-tested here; the view only renders.

use rune::Tx;
use starsync_core::link_probe::has_media_extension;
use starsync_core::{
    Media, Presence, SkipKind, SkipOffer, chapter_step_target, chapters_from_starts,
    ending_range, opening_range, parse_release_name, skip_offer_at,
};

use crate::state::{State, file_name_of, lock};

/// UpNextButton in queue_ui.dart. Give the pointer time to cross the
/// gap between chip and preview. The card never takes keyboard focus.
#[derive(Default)]
pub(crate) struct QueuePreview {
    pub(crate) visible: bool,
    pub(crate) readiness: Option<super::preload::Readiness>,
    toggle_at: Option<f64>,
}

impl State {
    pub(crate) fn hover_up_next(&mut self, inside: bool, tx: &mut Tx) {
        self.queue_preview.toggle_at = None;
        if inside != self.queue_preview.visible && !self.queue_panel_open {
            let delay = if inside { 0.6 } else { 0.2 };
            self.queue_preview.toggle_at = Some(tx.clock() + delay);
            tx.wake_after(std::time::Duration::from_secs_f64(delay));
        }
    }

    pub(crate) fn poll_queue_preview(&mut self, now: f64, tx: &mut Tx) -> bool {
        let was = self.queue_preview.visible;
        if !was && self.queue_preview.toggle_at.is_none() {
            return false;
        }
        let head = self.sync.as_ref().and_then(|side| side.coord.last_state())
            .and_then(|r| r.queue.first());
        if self.player_mode() != super::PlayerMode::Full || self.any_overlay_open()
            || self.shot.is_some() || head.is_none()
        {
            self.queue_preview = Default::default();
            return was;
        }
        let preview = &mut self.queue_preview;
        if let Some(at) = preview.toggle_at {
            if now >= at {
                preview.visible = !was;
                preview.toggle_at = None;
            } else {
                tx.wake_after(std::time::Duration::from_secs_f64(at - now));
            }
        }
        let old = preview.readiness;
        if preview.visible {
            preview.readiness = head.and_then(|item| self.preload.readiness(&item.id));
        }
        was != preview.visible || old != preview.readiness
    }
}

/// What the player shows about the current media (Dart
/// `NowPlaying`, now_playing.dart): a title, an episode line, and
/// art by content hash (`state.media.art`, fetched from `/i/`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NowPlaying {
    pub title: String,
    pub episode: Option<String>,
    /// Portrait cover hash ('' = none).
    pub poster_hash: String,
    /// Wide banner hash ('' = none).
    pub banner_hash: String,
    /// A web video: its art is its thumbnail (same picture as
    /// cover and banner), shown wide.
    pub thumbnail: bool,
}

impl NowPlaying {
    fn new(title: String, episode: Option<String>, poster_hash: String, banner_hash: String, thumbnail: bool) -> Self {
        Self { title, episode, poster_hash, banner_hash, thumbnail }
    }
}

fn strip_extension(name: &str) -> String {
    // Dart `_ext`: a trailing `.` + 2-4 alphanumerics containing a letter.
    if let Some(dot) = name.rfind('.') {
        let ext = &name[dot + 1..];
        if (2..=4).contains(&ext.len())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
            && ext.chars().any(|c| c.is_ascii_alphabetic())
        {
            return name[..dot].to_owned();
        }
    }
    name.to_owned()
}

/// Dart `jellyfinTitle` (now_playing_info.dart:73-84): the subtitle
/// "Series · S1E6" gives the series and "S1 E6 · Name".
fn jellyfin_title(name: &str, subtitle: Option<&str>) -> (String, Option<String>) {
    let sub = subtitle.unwrap_or("").trim();
    let is_year = sub.len() == 4
        && sub.bytes().all(|b| b.is_ascii_digit())
        && (sub.starts_with("19") || sub.starts_with("20"));
    if sub.is_empty() || is_year {
        return (name.to_owned(), None);
    }
    // The label is after the last separator.
    let cut = [" · ", " - "]
        .iter()
        .filter_map(|sep| sub.rfind(sep).map(|at| (at, sep.len())))
        .max_by_key(|(at, _)| *at);
    let label = match cut {
        Some((at, len)) => sub[at + len..].trim(),
        None => sub,
    };
    let episode_label = parse_episode_label(label);
    let series = match (&episode_label, cut) {
        (Some(_), Some((at, _))) => sub[..at].trim().to_owned(),
        (Some(_), None) => String::new(),
        (None, _) => sub.to_owned(),
    };
    if series.is_empty() {
        return (name.to_owned(), episode_label);
    }
    let episode = [episode_label, (!name.is_empty()).then(|| name.to_owned())]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    (series, (!episode.is_empty()).then_some(episode))
}

/// "S1E6" / "S01 E02" anywhere in [label] -> "S1 E6" (the
/// `_episodeLabel` regex, matched by hand).
fn parse_episode_label(label: &str) -> Option<String> {
    let chars: Vec<char> = label.chars().collect();
    let digits = |mut i: usize, max: usize| -> Option<(i32, usize)> {
        let start = i;
        let mut value: i32 = 0;
        while i < chars.len() && chars[i].is_ascii_digit() && i - start < max {
            value = value * 10 + chars[i].to_digit(10).unwrap() as i32;
            i += 1;
        }
        (i > start).then_some((value, i))
    };
    for at in 0..chars.len() {
        if !matches!(chars[at], 's' | 'S') {
            continue;
        }
        let Some((season, mut i)) = digits(at + 1, 3) else { continue };
        if i < chars.len() && chars[i] == ' ' {
            i += 1;
        }
        if i >= chars.len() || !matches!(chars[i], 'e' | 'E') {
            continue;
        }
        let Some((episode, _)) = digits(i + 1, 4) else { continue };
        return Some(format!("S{season} E{episode}"));
    }
    None
}

/// Files and links (`fileTitle`, now_playing_info.dart:89-100).
fn file_title(name: &str) -> (String, Option<String>) {
    let parsed = parse_release_name(name);
    let series = parsed.series.trim().to_owned();
    if series.is_empty() {
        return (strip_extension(name), None);
    }
    let episode = if let Some(ep) = parsed.episode {
        Some(match parsed.season {
            Some(season) => format!("S{season} E{ep}"),
            None => format!("E{ep}"),
        })
    } else {
        parsed.extra.clone()
    };
    (series, episode)
}

/// Dart `nowPlayingOf` (now_playing_info.dart:15-36).
pub(crate) fn now_playing_of(media: &Media) -> Option<NowPlaying> {
    let name = media.name.clone();
    // A web video: its name as-is, no episode guessing.
    let art_poster = media
        .art
        .as_ref()
        .and_then(|a| a.get("poster"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let art_banner = media
        .art
        .as_ref()
        .and_then(|a| a.get("banner"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let web = if !art_poster.is_empty() || !art_banner.is_empty() {
        !art_poster.is_empty() && art_poster == art_banner
    } else if media.jellyfin.is_some() {
        false
    } else {
        is_web_video(media)
    };
    if web {
        return Some(NowPlaying::new(name, None, art_poster.to_owned(), art_banner.to_owned(), true));
    }
    if let Some(ref_) = &media.jellyfin {
        let title = if ref_.title.is_empty() { name.clone() } else { ref_.title.clone() };
        let (title, episode) = jellyfin_title(&title, ref_.subtitle.as_deref());
        return Some(NowPlaying::new(title, episode, art_poster.to_owned(), art_banner.to_owned(), false));
    }
    if let Some(what) = media_ref_title(media) {
        return Some(NowPlaying::new(what.0, what.1, art_poster.to_owned(), art_banner.to_owned(), false));
    }
    let (title, episode) = file_title(&name);
    Some(NowPlaying::new(title, episode, art_poster.to_owned(), art_banner.to_owned(), false))
}

fn is_web_video(media: &Media) -> bool {
    if let Some(url) = media.url.as_deref().filter(|u| !u.is_empty()) {
        let web = url.starts_with("http://") || url.starts_with("https://");
        return web && !has_media_extension(url);
    }
    !media.name.is_empty()
        && media.relay.is_some()
        && !extension_like(&media.name)
}

fn extension_like(name: &str) -> bool {
    // Dart `_ext.hasMatch(name)`: the name ends in a short extension.
    strip_extension(name).len() != name.len()
}

/// `media.ref`'s title/episode line when the blob names a known
/// kind with a title (Dart `refTitle`, now_playing_info.dart:49-50).
fn media_ref_title(media: &Media) -> Option<(String, Option<String>)> {
    let map = media.ref_.as_ref()?.as_object()?;
    let kind = map.get("kind")?.as_str()?;
    if !matches!(kind, "episode" | "movie" | "extra") {
        return None;
    }
    let title_raw = map.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let title = starsync_core::clean_queue_text(title_raw);
    if title.is_empty() {
        return None;
    }
    let num = |key: &str| {
        map.get(key)
            .and_then(|v| v.as_f64())
            .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0)
            .map(|n| n as i64)
    };
    let episode = if kind == "episode" {
        match (num("season"), num("ep")) {
            (Some(season), Some(ep)) => Some(format!("S{season} E{ep}")),
            _ => num("absolute")
                .or_else(|| num("ep"))
                .or_else(|| num("anilistEp"))
                .map(|n| format!("E{n}")),
        }
    } else if kind == "extra" {
        file_title(&media.name).1
    } else {
        None
    };
    Some((title, episode))
}

/// "Bob", "Bob and Mika", "Bob, Mika and Cleo", "Bob, Mika and 3 more"
/// (Dart `nameList`, status.dart:174-178).
pub(crate) fn name_list(names: &[String]) -> String {
    match names.len() {
        0 => String::new(),
        1 => names[0].clone(),
        2 | 3 => format!("{} and {}", names[..names.len() - 1].join(", "), names[names.len() - 1]),
        _ => format!("{}, {} and {} more", names[0], names[1], names.len() - 2),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusAction {
    Cancel,
    Retry,
    Reload,
    Back,
    Join,
}

pub(crate) struct PlayerStatus {
    pub text: String,
    pub detail: Option<String>,
    pub action: Option<StatusAction>,
    pub waiting: bool,
}

impl PlayerStatus {
    fn new(text: impl Into<String>, action: Option<StatusAction>) -> Self {
        Self { text: text.into(), detail: None, action, waiting: false }
    }
}

impl State {
    /// What plays now, as the Minimal chrome shows it.
    pub(crate) fn now_playing(&self) -> Option<NowPlaying> {
        if let Some(local) = &self.local_play {
            let (title, episode) = file_title(&file_name_of(&local.path));
            let title = if title.is_empty() { local.title.clone() } else { title };
            // Local-only playback has no server art hashes; the
            // cover falls back to the file's cached thumbnail.
            return Some(NowPlaying::new(title, episode, String::new(), String::new(), false));
        }
        let state = self.sync.as_ref()?.coord.last_state()?;
        let media = state.media.as_ref()?;
        now_playing_of(media)
    }

    /// The sampled chapters with ends filled (`chaptersFromStarts`).
    pub(crate) fn marked_chapters(&self) -> Vec<starsync_core::MarkedChapter> {
        let starts: Vec<(String, f64)> = self
            .chapters
            .iter()
            .map(|c| (c.title.clone(), c.time))
            .collect();
        chapters_from_starts(&starts, self.effective_duration())
    }

    /// What plays is a live stream (`media.live`; Dart's `live`
    /// computed, session_coordinator.dart:250).
    pub(crate) fn is_live(&self) -> bool {
        self.sync.as_ref().is_some_and(|side| side.coord.is_live())
    }

    /// A live stream watched behind live (Go live shows): playing
    /// behind by at least `atLiveSecs` (Dart `behindLive`,
    /// controls_model.dart:86).
    pub(crate) fn behind_live(&self) -> bool {
        self.is_live() && starsync_core::behind_live(self.live_behind_cached)
    }

    /// Refresh the live facts the view reads (Dart's `liveBehind`
    /// computed follows the 1 s live clock while held; here the
    /// poll stamps them on the server clock each frame).
    pub(crate) fn poll_live(&mut self, now_ms: i64) {
        match &self.sync {
            Some(side) => {
                self.live_behind_cached = side.coord.live_behind(now_ms);
                self.live_top_cached = side.coord.live_top(now_ms);
                self.live_seek_now_cached = side.coord.live_seek_now(now_ms);
                self.live_back_at_live_cached = side.coord.live_back_at_live(now_ms);
            }
            None => {
                self.live_behind_cached = 0.0;
                self.live_top_cached = None;
                self.live_seek_now_cached = None;
                self.live_back_at_live_cached = false;
            }
        }
    }

    /// The live stream's seek bar now (Dart `liveBar`,
    /// session_coordinator.dart:310-322): null unless every member
    /// can rewind it (`state.liveFrom > 0`, not finished) and this
    /// player's stream start is known. Follows a seek of this member
    /// at once (its target), else the sampled position.
    pub(crate) fn live_bar(&self) -> Option<starsync_core::LiveBar> {
        let side = self.sync.as_ref()?;
        let state = side.coord.last_state()?;
        if !state.media.as_ref().is_some_and(|m| m.live)
            || state.transport == "finished"
            || state.live_from <= 0.0
        {
            return None;
        }
        let start = side.coord.live_stream_start()?;
        let top = self.live_top_cached?;
        let own = self
            .live_seek_now_cached
            .unwrap_or(self.position + start);
        Some(starsync_core::LiveBar::of(
            state.live_from,
            top,
            own,
            start,
            &self.cached_ranges,
        ))
    }

    /// The skip pill's offer at the played position (`skipOfferAt`,
    /// gated as Dart's `skipOffer` computed: nothing while finished,
    /// without a duration, or live).
    pub(crate) fn skip_offer(&self) -> Option<SkipOffer> {
        let duration = self.duration;
        if duration <= 0.0 {
            return None;
        }
        if let Some(side) = &self.sync {
            let state = side.coord.last_state()?;
            if state.transport == "finished" {
                return None;
            }
            if state.media.as_ref().is_some_and(|m| m.live) {
                return None;
            }
        }
        let chapters = self.marked_chapters();
        let opening = opening_range(&self.segments, &chapters);
        let ending = ending_range(&self.segments, &chapters);
        skip_offer_at(
            self.display_position(),
            duration,
            opening.as_ref(),
            ending.as_ref(),
            !chapters.is_empty(),
        )
    }

    /// PgUp/PgDn chapter stepping through the seek path (Dart
    /// `stepChapter`): the local preview moves at once, the group
    /// seek commits debounced (our UserSeekGate, as arrows do).
    pub(crate) fn step_chapter(&mut self, delta: i32, scale: f32) {
        // Live: no chapters (Dart hides the buttons and the seek
        // behind them; `_userSeek` returns on live).
        if self.is_live() {
            return;
        }
        let chapters = self.marked_chapters();
        if let Some(target) = chapter_step_target(&chapters, self.display_position(), delta) {
            self.user_seek_to(target, scale);
        }
    }

    /// The skip pill's press (Dart `skip`): OP/ED seek to the range
    /// end, the fixed one skips 1:30 from here.
    pub(crate) fn apply_skip_offer(&mut self, offer: SkipOffer, scale: f32) {
        match offer.kind {
            SkipKind::Fixed => self.skip_forward_90(scale),
            SkipKind::Opening => self.seek_with_notice(offer.target, scale, super::seek_notice::Kind::Opening),
            SkipKind::Ending => self.seek_with_notice(offer.target, scale, super::seek_notice::Kind::Ending),
        }
    }

    /// Refresh the countdown seconds from the last state (the
    /// server's `advance`, on the server clock — Dart
    /// `_syncCountdown`'s 1 s timer). `now_ms` is local epoch.
    pub(crate) fn refresh_countdown(&mut self, now_ms: i64) {
        let Some(side) = &self.sync else {
            self.countdown_secs = None;
            return;
        };
        let Some(state) = side.coord.last_state() else {
            self.countdown_secs = None;
            return;
        };
        let head_id = state.queue.first().map(|q| q.id.clone());
        let ended = state.transport == "finished";
        let counting = !ended
            && state
                .advance
                .as_ref()
                .is_some_and(|a| Some(a.id.as_str()) == head_id.as_deref());
        if (!ended && !counting) || head_id.is_none() || state.media.is_none() {
            self.countdown_secs = None;
            return;
        }
        self.countdown_secs = match &state.advance {
            Some(a) if Some(a.id.as_str()) == head_id.as_deref() => {
                let server_now = side.coord.server_now_ms(now_ms);
                Some(starsync_core::whats_next::advance_seconds_left(a, server_now))
            }
            _ => Some(-1), // ended, no countdown running: the card shows no seconds
        };
    }

    /// The advance countdown's item (the queue head while the
    /// countdown/ended card is up), for the end card.
    pub(crate) fn countdown_head(&self) -> Option<starsync_core::QueueItem> {
        if self.countdown_secs.is_none() {
            return None;
        }
        self.sync
            .as_ref()?
            .coord
            .last_state()?
            .queue
            .first()
            .cloned()
    }

    /// Update the start card's per-media started latch (Dart
    /// `StartBanner`: until the server plays, or position past 1 s).
    pub(crate) fn poll_start_card(&mut self) {
        let (media_id, started_now) = if let Some(local) = &self.local_play {
            let _ = local;
            (None, self.position >= 1.0 || !self.paused)
        } else if let Some(side) = &self.sync {
            match side.coord.last_state() {
                Some(state) if state.media.is_some() => (
                    Some(state.media_id),
                    state.transport == "playing" || state.position >= 1.0,
                ),
                _ => (None, false),
            }
        } else {
            (None, false)
        };
        if media_id != self.start_media_id {
            self.start_media_id = media_id;
            self.start_started = false;
            // Do not cover an already playing room on a late join.
            self.start_art_until = if started_now { 0.0 } else { self.ui_clock + 2.5 };
        }
        if started_now && !self.start_started {
            if media_id.is_some() && self.ui_clock < self.start_art_until
                && self.now_playing().is_some_and(|now| {
                    [now.poster_hash, now.banner_hash].iter()
                        .any(|hash| !hash.is_empty() && self.art_image(hash).is_none())
                })
            {
                return;
            }
            self.start_started = true;
        }
    }

    /// Whether the start card shows (before playback starts here).
    pub(crate) fn start_card_showing(&self) -> bool {
        !self.start_started && self.now_playing().is_some()
    }

    /// Track the skip pill's announce window (PillGate: a new offer
    /// — OP or the 1:30 fallback, not ED — shows for 5 s even with
    /// the controls down).
    pub(crate) fn poll_skip_announce(&mut self, now: f64) -> bool {
        let before = (self.skip_announce_active, self.next_prompt_seen, self.next_prompt_until);
        let kind = self.skip_offer().map(|o| o.kind);
        if kind != self.skip_kind_seen {
            self.skip_kind_seen = kind;
            if matches!(kind, Some(SkipKind::Opening | SkipKind::Fixed)) {
                self.skip_announce_until = now + 5.0;
            }
        }
        self.skip_announce_active = now < self.skip_announce_until;
        let offered = self.next_episode_prompt().map(|(id, _)| id);
        if offered != self.next_prompt_seen {
            self.next_prompt_seen = offered;
            self.next_prompt_until = if offered.is_some() { now + 5. } else { 0. };
        } else if now >= self.next_prompt_until {
            self.next_prompt_until = 0.;
        }
        before != (self.skip_announce_active, self.next_prompt_seen, self.next_prompt_until)
    }

    /// A timed shortcut only for the episode we will actually play.
    /// Manual picks take priority, even when behind an automatic row.
    pub(crate) fn next_episode_prompt(&self) -> Option<(i64, &starsync_core::JellyfinItem)> {
        let room = self.sync.as_ref()?.coord.last_state()?;
        let media = room.media.as_ref()?;
        let current = media.jellyfin.as_ref()?;
        if self.jf_adjacent_for != Some(room.media_id) || self.self_is_out()
            || media.live || room.transport == "finished" || self.duration <= 0.
        {
            return None;
        }
        let next = self.jf_adjacent.as_ref()?.1.as_ref()?;
        if room.queue.iter().any(|q| !q.auto || q.for_media != room.media_id
            || q.media.jellyfin.as_ref().is_none_or(|r| {
                r.server_id != current.server_id || r.item_id != next.id
            }))
        {
            return None;
        }
        let start = ending_range(&self.segments, &self.marked_chapters())
            .map(|range| range.start)
            .filter(|start| *start > 0. && *start < self.duration)
            .unwrap_or_else(|| (self.duration - 120.).max(0.));
        (self.position >= start).then_some((room.media_id, next))
    }

    /// Whether the skip pill is up: controls shown, or announcing.
    pub(crate) fn skip_pill_showing(&self) -> bool {
        self.skip_offer().is_some() && (self.transport_visible || self.skip_announce_active)
    }

    /// The jellyfin adjacent fetch for the playing item (Dart
    /// `_findEpisodes` + `_loadSegments` at open): starts one job
    /// per media id when this install plays it with its own
    /// account, and clears stale neighbourhood state on media change.
    pub(crate) fn poll_jf_adjacent(&mut self) -> bool {
        let current = self.sync.as_ref().and_then(|side| side.coord.last_state())
            .and_then(|room| Some((room.media_id, room.media.as_ref()?.jellyfin.as_ref()?)));
        let linked = current.and_then(|(id, r)| {
            let accounts = lock(self.jellyfin_accounts.as_ref()?);
            let account = accounts.account(&r.server_id).filter(|a| !a.expired)?;
            Some((id, (r.server_id.clone(), r.item_id.clone(), account.user_id.clone())))
        });
        if linked.is_none() && self.jf_adjacent_owner.is_none() { return false; }
        if self.jf_adjacent_for == linked.as_ref().map(|(id, _)| *id)
            && self.jf_adjacent_owner.as_ref() == linked.as_ref().map(|(_, owner)| owner)
        {
            return false;
        }
        // Ignore a late result even if a different room reuses the media ID.
        if self.jf_adjacent_owner.take().is_some() {
            self.jf_adjacent_gen += 1;
            self.jf_adjacent_for = None;
            self.jf_adjacent = None;
            self.jf_further.clear();
            self.segments.clear();
        }
        let Some((media_id, owner)) = linked else { return true };
        let Some(snap) = self.account_snap(&owner.0) else { return false };
        let Some(service) = self.jellyfin_service.clone() else { return false };
        self.jf_adjacent_gen += 1;
        let generation = self.jf_adjacent_gen;
        self.jf_adjacent_for = Some(media_id);
        service.start_adjacent(generation, snap, &owner.1);
        self.jf_adjacent_owner = Some(owner);
        true
    }

    /// Local suggestions never reserve queue slots until someone adds one.
    pub(crate) fn continuation_choices(&self) -> Vec<(&str, &starsync_core::JellyfinItem)> {
        let Some(side) = &self.sync else { return vec![] };
        let Some(room) = side.coord.last_state() else { return vec![] };
        let Some(current) = room.media.as_ref().and_then(|m| m.jellyfin.as_ref()) else { return vec![] };
        if self.jf_adjacent_for != Some(room.media_id) || side.coord.continuation_hidden(room.media_id)
            || !self.jf_adjacent_owner.as_ref().is_some_and(|(server, item, _)|
                server == &current.server_id && item == &current.item_id)
        {
            return vec![];
        }
        let next = self.jf_adjacent.as_ref().and_then(|(_, next)| next.as_ref());
        next.into_iter().chain(&self.jf_further)
            .filter(|ep| !room.queue.iter().any(|q| q.media.jellyfin.as_ref()
                .is_some_and(|r| r.server_id == current.server_id && r.item_id == ep.id)))
            .map(|ep| (current.server_id.as_str(), ep))
            .collect()
    }

    /// Land a finished adjacent fetch (BrowseEvent::Adjacent).
    pub(crate) fn apply_adjacent_event(
        &mut self,
        generation: u64,
        result: Result<crate::jellyfin::AdjacentData, crate::jellyfin::client::JellyfinError>,
    ) -> bool {
        if generation != self.jf_adjacent_gen {
            return false;
        }
        match result {
            Ok(data) => {
                self.segments = data.segments;
                self.jf_further = data.further;
                self.jf_adjacent = Some((data.previous, data.next));
            }
            Err(_) => {
                self.jf_adjacent = Some((None, None));
            }
        }
        true
    }

    /// The previous episode's label (Dart `previousLabel`).
    pub(crate) fn previous_label(&self) -> Option<String> {
        if let Some((Some(prev), _)) = &self.jf_adjacent {
            return Some(episode_label(prev));
        }
        if let Some(local) = &self.local_play {
            return self.previous_path_cached(&local.path).map(|p| file_name_of(&p));
        }
        None
    }

    /// What plays next's label (Dart `nextLabel`: Up next's first
    /// item, else the next episode).
    pub(crate) fn next_label(&self) -> Option<(String, bool)> {
        if let Some(side) = &self.sync {
            if let Some(state) = side.coord.last_state() {
                if let Some(head) = state.queue.first() {
                    return Some((head.title.clone(), true));
                }
            }
        }
        if let Some((_, Some(next))) = &self.jf_adjacent {
            return Some((episode_label(next), false));
        }
        if let Some(local) = &self.local_play {
            if let Some(p) = self.resolve_next_path_cached(&local.path) {
                return Some((file_name_of(&p), false));
            }
        }
        None
    }

    /// The next button (Dart `next()`): Up next's head now, else
    /// the next episode. False when neither.
    pub(crate) fn play_next(&mut self) -> bool {
        if self.sync.is_some() {
            let has_head = self
                .sync
                .as_ref()
                .and_then(|side| side.coord.last_state())
                .is_some_and(|s| !s.queue.is_empty());
            if has_head {
                let now = crate::sync::now_ms();
                if let Some(side) = &mut self.sync {
                    let msgs = side.coord.queue_skip(now);
                    self.send_msgs(msgs);
                }
                return true;
            }
        }
        if let Some((_, Some(next))) = self.jf_adjacent.clone() {
            return self.play_jellyfin_item(&next);
        }
        if self.local_play.is_some() {
            let before = self.local_play.as_ref().map(|l| l.path.clone());
            self.play_next_episode();
            return self.local_play.as_ref().is_some_and(|l| Some(&l.path) != before.as_ref());
        }
        false
    }

    /// The previous button (Dart `previous()`).
    pub(crate) fn play_previous(&mut self) -> bool {
        if let Some((Some(prev), _)) = self.jf_adjacent.clone() {
            return self.play_jellyfin_item(&prev);
        }
        if let Some(local) = &self.local_play {
            let Some(path) = self.previous_path_cached(&local.path) else {
                return false;
            };
            self.play_file_path(&path);
            return true;
        }
        false
    }

    fn play_jellyfin_item(&mut self, item: &starsync_core::JellyfinItem) -> bool {
        let Some(server_id) = self
            .sync
            .as_ref()
            .and_then(|side| side.coord.last_state())
            .and_then(|s| s.media.as_ref())
            .and_then(|m| m.jellyfin.as_ref())
            .map(|r| r.server_id.clone())
        else {
            return false;
        };
        let ref_ = starsync_core::JellyfinRef::from_item(item, &server_id);
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.swap_jellyfin(&ref_, None);
            self.send_msgs(msgs);
            if let Some((poster, banner)) = self.jellyfin_art_urls(&server_id, item) {
                if poster.is_some() || banner.is_some() {
                    self.note_pending_art(crate::state::art::ArtKind::Urls { poster, banner });
                }
            }
            true
        } else {
            false
        }
    }

    /// The link Copy link hands out (Dart `currentLink`).
    pub(crate) fn current_link(&self) -> Option<String> {
        if let Some(local) = &self.local_play {
            return Some(local.path.clone());
        }
        let side = self.sync.as_ref()?;
        if let Some(own) = side.coord.own_passed_link() {
            return Some(own);
        }
        let url = side.coord.last_state()?.media.as_ref()?.url.clone()?;
        (url.starts_with("http://") || url.starts_with("https://")).then_some(url)
    }

    /// Copy the current link (Dart ⋯ "Copy link": "Link copied").
    pub(crate) fn copy_link_now(&mut self, tx: &mut Tx) {
        let Some(link) = self.current_link() else {
            return;
        };
        self.pasteboard.copy_text(
            tx,
            link,
            Box::new(|s: &mut State, res, tx| {
                let text = if res.is_ok() {
                    "Link copied"
                } else {
                    "Couldn't copy the link"
                };
                s.show_toast_at(tx.clock(), text);
            }),
        );
    }

    /// A room source may need new credentials or a fresh signed URL,
    /// including when the previous attempt never created an mpv session.
    pub(crate) fn reload_current(&mut self) {
        self.error = None;
        if let Some(side) = &mut self.sync {
            side.coord.request_reload();
        } else if let Some(session) = &mut self.session {
            session.reload();
        }
        self.chapters.clear();
        self.tracks.clear();
    }

    /// Pick a track in the player (Dart `selectTrack`): apply to
    /// mpv, remember the choice per series and overall
    /// (session_coordinator.dart:2012-2026: the series key is the
    /// own-account item's series, when there is one).
    pub(crate) fn pick_track(&mut self, kind: mpv_session::TrackKind, id: Option<i64>) {
        if kind == mpv_session::TrackKind::Sub {
            if let Some(session) = self.session.as_ref() {
                self.room_captions.picked_subtitle(session, id);
            }
            if let Some(bili) = &mut self.page_request.bili {
                if !self.session.as_ref().is_some_and(|s| bili.picking_translation(s, id)) {
                    bili.cancel();
                }
            }
        }
        let ready = match &mut self.session {
            Some(session) => {
                session.select_track(kind, id);
                session.tracks_ready()
            }
            None => false,
        };
        if self.session.is_some() && !ready {
            // The menu raced demux: stash beside any open-time
            // pick so `apply_pending_track` re-applies this user
            // choice once the list settles (it would otherwise be
            // dropped by mpv for naming a not-yet-demuxed id).
            let (mut aid, mut sid, mut off) = self.pending_track_pick.unwrap_or((None, None, false));
            match kind {
                mpv_session::TrackKind::Audio => aid = id,
                mpv_session::TrackKind::Sub => {
                    sid = id;
                    off = id.is_none();
                }
                _ => {}
            }
            self.pending_track_pick = Some((aid, sid, off));
        }
        self.tracks = self
            .session
            .as_ref()
            .map(|s| s.tracks())
            .unwrap_or_else(|| self.tracks.clone());
        if let Some(store) = &self.jellyfin_prefs {
            let series_id = self
                .sync
                .as_ref()
                .and_then(|side| side.jellyfin.as_ref())
                .and_then(|pb| pb.series_id().map(str::to_owned));
            let choice = crate::jellyfin::TrackChoice::of_mpv(&self.tracks);
            lock(store).save(choice, series_id.as_deref());
        }
    }

    /// Re-apply a pending open-time track pick once the list has
    /// settled (the `waitForTracks` gate; called from the sampler).
    pub(crate) fn apply_pending_track(&mut self) -> bool {
        let Some((aid, sid, off)) = self.pending_track_pick else {
            return false;
        };
        let Some(session) = &mut self.session else {
            return false;
        };
        if !session.tracks_ready() {
            return false;
        }
        if let Some(aid) = aid {
            session.set_audio_track(aid);
        }
        if off {
            session.set_subtitle_track(None);
        } else if let Some(sid) = sid {
            session.set_subtitle_track(Some(sid));
        }
        self.pending_track_pick = None;
        true
    }

    /// Sharp video toggle (Dart `ScreenResSetting`): persisted,
    /// applied to the live session's render cap.
    pub(crate) fn set_screen_res_video(&mut self, on: bool) {
        let (auto, remaining) = (self.settings.auto_advance, self.settings.time_remaining);
        self.settings.set_player_toggles(auto, on, remaining);
        if let Some(session) = &mut self.session {
            session.set_render_cap(!on);
        }
    }

    /// The timeline clock toggle (elapsed <-> remaining), persisted.
    pub(crate) fn toggle_time_remaining(&mut self) {
        let (auto, sharp) = (self.settings.auto_advance, self.settings.screen_res_video);
        let remaining = !self.settings.time_remaining;
        self.settings.set_player_toggles(auto, sharp, remaining);
    }

    /// Forget per-source presentation state after the last watch sample.
    /// Volume, picture settings and saved track preferences stay local.
    pub(super) fn reset_playback_surface(&mut self) {
        self.local_opening.cancel();
        self.local_meter_deadline = None;
        self.toasts.clear_seeks();
        self.close_player_overlays();
        self.space_cancel();
        self.quick_chat_open = false;
        self.radial = None;
        self.shot_preview = None;
        self.shot = None;
        self.mini_dragging = false;
        self.mini_pos = None;
        self.mini_snap_from = None;
        self.scrub_pos = None;
        self.scrub_last_seek = None;
        self.live_scrub = None;
        self.timeline_hover = None;
        self.volume_flash_at = None;
        self.pending_track_pick = None;
        self.tracks.clear();
        self.chapters.clear();
        self.cached_ranges = Default::default();
        self.position = 0.0;
        self.duration = 0.0;
        self.buffered = 0.0;
        self.last_sample = 0.0;
        self.paused = false;
        self.hwdec.clear();
        self.ao.clear();
        self.error = None;
    }

    pub(crate) fn close_queue_panel(&mut self) {
        self.queue_panel_open = false;
        self.queue_add_typing = false;
        self.queue_drop = None;
    }

    /// Close every Minimal overlay menu/panel.
    pub(crate) fn close_player_overlays(&mut self) {
        self.queue_preview = Default::default();
        self.more_menu_open = false;
        self.track_menu = None;
        self.chapters_menu_open = false;
        self.player_panel_open = false;
        self.close_queue_panel();
    }

    /// Close the modal player menus/popovers only (the settings panel
    /// stays, as Dart's panel is not a route).
    pub(crate) fn close_player_menus(&mut self) {
        self.more_menu_open = false;
        self.track_menu = None;
        self.chapters_menu_open = false;
        self.close_queue_panel();
    }

    pub(crate) fn any_overlay_open(&self) -> bool {
        self.more_menu_open
            || self.track_menu.is_some()
            || self.chapters_menu_open
            || self.player_panel_open
            || self.queue_panel_open
    }

    /// Player menus/popovers that take the keys like Dart's popup
    /// routes (`session_player.dart:368-374`): the ⋯ menu, track and
    /// chapter menus, and the Up next panel (its KeyboardClaim). The
    /// player settings panel is NOT here: it stays open inside the
    /// player and the player keys stay live, as in Dart.
    pub(crate) fn player_menus_open(&self) -> bool {
        self.more_menu_open
            || self.track_menu.is_some()
            || self.chapters_menu_open
            || self.queue_panel_open
    }

    /// The status pill's line (Dart `statusOf`'s `_line`, ported
    /// subset; status.dart:253-391): the main text, and the muted
    /// second line Dart shows under it (only the paused live detail
    /// is modeled; other details stay dropped as before this slice).
    /// `None`: playing, nothing to say.
    /// Whether this member sits out (Dart `selfOutNow`): presence
    /// exactly Out (AFK keeps the status pill instead).
    pub(crate) fn self_is_out(&self) -> bool {
        self.sync
            .as_ref()
            .is_some_and(|side| side.coord.own_presence() == starsync_core::Presence::Out)
    }

    pub(crate) fn status_line(&self) -> Option<String> {
        self.player_status().map(|status| status.text)
    }

    #[cfg(test)]
    pub(crate) fn status_text_detail(&self) -> Option<(String, Option<String>)> {
        self.player_status().map(|status| (status.text, status.detail))
    }

    pub(crate) fn run_status_action(&mut self, action: StatusAction) {
        use StatusAction::*;
        if self.player_status().and_then(|p| p.action) != Some(action) { return; }
        match action {
            Cancel => {
                self.teardown_current_session();
                self.place = super::Place::None;
                if self.has_own_server_home() { self.go_home(); }
                super::refresh_status(self);
            }
            Retry => self.retry_connect(),
            Reload => self.reload_current(),
            Back => self.person_back_self(),
            Join => self.join_self(),
        }
    }

    pub(crate) fn player_status(&self) -> Option<PlayerStatus> {
        use crate::sync::ConnState;
        use StatusAction::*;
        let fault = |error: &str| PlayerStatus::new(format!("Can't play this: {error}"), Some(Reload));
        let Some(side) = self.sync.as_ref() else {
            return self.error.as_deref().map(fault);
        };
        match side.conn.state() {
            ConnState::Lost | ConnState::Reconnecting { .. } =>
                return Some(PlayerStatus::new("Reconnecting…", Some(Cancel))),
            ConnState::Refused { message, .. } =>
                return Some(PlayerStatus::new(message.clone(), Some(Retry))),
            ConnState::Replaced =>
                return Some(PlayerStatus::new("Starsync was opened in another window", Some(Retry))),
            ConnState::Unstable => return Some(PlayerStatus::new("Connection unstable…", None)),
            ConnState::Connecting => return Some(PlayerStatus::new("Connecting…", None)),
            _ => {}
        }
        let state = side.coord.last_state()?;
        let media = state.media.as_ref()?;
        let self_id = side.coord.own_member_id();
        let me = state.members.iter().find(|m| m.id == self_id && !self_id.is_empty());
        match me.map(|m| m.presence_parsed()) {
            Some(Presence::Out) => return Some(PlayerStatus::new("You're out", Some(Join))),
            Some(Presence::Afk) => return Some(PlayerStatus::new("You're AFK", Some(Back))),
            _ => {}
        }
        if let Some(error) = self.page_request.fault.as_deref().or(self.error.as_deref()) {
            return Some(fault(error));
        }
        // Live (status.dart:285-292): a seek loading the stream
        // there, back at live after a pause nobody could rewind,
        // and nothing to say before the first report sets the live
        // point.
        let live = media.live && state.transport != "finished";
        if live {
            if side.coord.live_loading() {
                return Some(PlayerStatus::new("Loading the stream there…".to_owned(), None));
            }
            if self.live_back_at_live_cached {
                return Some(PlayerStatus::new("This stream can't rewind: back at live".to_owned(), None));
            }
            if state.transport == "held" && state.position <= 0.0 {
                return None;
            }
        }
        // The relay: what everyone reads comes through the server
        // (skipped when this viewer plays Jellyfin with its own
        // account — the relay's troubles are not its own).
        let own_plan = media.jellyfin.as_ref().is_some_and(|r| {
            self.jellyfin_accounts.as_ref().is_some_and(|store| {
                lock(store)
                    .account(&r.server_id)
                    .is_some_and(|a| !a.expired)
            })
        });
        if !own_plan {
            if let Some(relay) = &media.relay {
                let held_for_source = state
                    .hold
                    .as_ref()
                    .is_some_and(|h| h.source && state.transport == "held");
                if held_for_source {
                    let name = relay_source_name(state, relay, self_id);
                    return Some(PlayerStatus::new(format!("Waiting for {name}"), None));
                }
                if !relay.source.is_empty() && relay.source != self_id {
                    if relay.fetch && !relay.live {
                        return Some(PlayerStatus::new("The server is getting the video…".to_owned(), None));
                    }
                    let source_member = state.members.iter().find(|m| m.id == relay.source);
                    match source_member {
                        None => {
                            let name = relay_source_name(state, relay, self_id);
                            return Some(PlayerStatus::new(format!("{name} left — playing what the server has"), None));
                        }
                        Some(m) if relay.source_gone || m.gone() => {
                            return Some(PlayerStatus::new(
                                format!(
                                    "{}'s connection dropped — playing what the server has",
                                    m.name
                                ),
                                None,
                            ));
                        }
                        _ => {}
                    }
                    if !relay.fetch && !relay.live {
                        let who = source_member
                            .map(|m| m.name.clone())
                            .filter(|n| !n.is_empty())
                            .unwrap_or_else(|| "the member who put it up".to_owned());
                        return Some(PlayerStatus::new(format!("Waiting for {who} to pass the video on"), None));
                    }
                }
            }
        }
        if state.transport == "playing" {
            return None;
        }
        if state.transport == "finished" {
            return Some(PlayerStatus::new("Finished · seek back or pick the next video".to_owned(), None));
        }
        let by_id = |id: &str| state.members.iter().find(|m| m.id == id);
        let hold = state.hold.as_ref();
        let wants = state.wants_play();
        // BRB: the group waits until they are back.
        let brb_ids: Vec<&String> = hold.map(|h| h.brb.iter().collect()).unwrap_or_default();
        if !brb_ids.is_empty() {
            let self_brb = brb_ids.iter().any(|id| **id == self_id);
            let mut names: Vec<String> = Vec::new();
            if self_brb {
                names.push("you".to_owned());
            }
            for id in &brb_ids {
                if **id != self_id {
                    names.push(
                        by_id(id)
                            .map(|m| m.name.clone())
                            .filter(|n| !n.is_empty())
                            .unwrap_or_else(|| id.to_string()),
                    );
                }
            }
            let joined = name_list(&names);
            let text = if wants {
                    format!("Waiting for {joined}")
                } else {
                    format!("Paused · waiting for {joined}")
                };
            return Some(PlayerStatus {
                waiting: true,
                ..PlayerStatus::new(text, self_brb.then_some(Back))
            });
        }
        // The group wants to play and waits for a video.
        let video_ids: Vec<&String> = hold.map(|h| h.video.iter().collect()).unwrap_or_default();
        if wants && !video_ids.is_empty() {
            if video_ids.iter().any(|id| **id == self_id) {
                return Some(PlayerStatus::new("Loading the video…".to_owned(), None));
            }
            let names: Vec<String> = video_ids
                .iter()
                .map(|id| {
                    by_id(id)
                        .map(|m| m.name.clone())
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| id.to_string())
                })
                .collect();
            return Some(PlayerStatus::new(format!("Waiting for {}", name_list(&names)), None));
        }
        // Members whose player cannot open it.
        let failed: Vec<&starsync_core::Member> = state
            .members
            .iter()
            .filter(|m| {
                m.error.as_deref().is_some_and(|e| !e.is_empty())
                    && !m.gone()
                    && !m.presence_parsed().is_out()
                    && m.id != self_id
            })
            .collect();
        if let Some(first) = failed.first() {
            let who: Vec<String> = failed.iter().map(|m| m.name.clone()).collect();
            return Some(PlayerStatus::new(
                format!(
                    "{} can't play this: {}",
                    name_list(&who),
                    first.error.as_deref().unwrap_or_default()
                ),
                None,
            ));
        }
        if !wants {
            let text = match side.coord.paused_by() {
                Some(by) if by == self_id => "Paused by you".to_owned(),
                Some(by) => match by_id(by) {
                    Some(m) if !m.name.is_empty() => format!("Paused by {}", m.name),
                    _ => "Paused".to_owned(),
                },
                None => "Paused".to_owned(),
            };
            // A live stream that cannot be rewound goes on at live
            // (status.dart:386-387).
            let detail = (live && state.live_from <= 0.0)
                .then(|| "This stream can't rewind: play goes back to live".to_owned());
            return Some(PlayerStatus { detail, ..PlayerStatus::new(text, None) });
        }
        None
    }
}

fn relay_source_name(
    state: &starsync_core::StateBroadcast,
    relay: &starsync_core::MediaRelay,
    _self_id: &str,
) -> String {
    state
        .members
        .iter()
        .find(|m| m.id == relay.source)
        .map(|m| m.name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "the member passing it on".to_owned())
}

/// "S1 E6" / the item name (Dart `EpisodeLink.label`'s shape for the
/// prev/next buttons and NEXT chip).
pub(crate) fn episode_label(item: &starsync_core::JellyfinItem) -> String {
    match (item.parent_index_number, item.index_number) {
        (Some(season), Some(ep)) => format!("S{season} E{ep}"),
        (_, Some(ep)) => format!("E{ep}"),
        _ => item.name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::{JellyfinRef, MediaRelay};

    fn media(name: &str) -> Media {
        Media { name: name.to_owned(), ..Media::default() }
    }

    #[test]
    fn now_playing_file_and_jellyfin_titles() {
        let now = now_playing_of(&media("[Grp] My Show - 07 [1080p].mkv")).unwrap();
        assert_eq!(now.title, "My Show");
        assert_eq!(now.episode.as_deref(), Some("E7"));

        let mut m = media("EpName");
        m.jellyfin = Some(JellyfinRef {
            server_id: "S".to_owned(),
            item_id: "I".to_owned(),
            title: "The Episode".to_owned(),
            subtitle: Some("My Show · S2E4".to_owned()),
            ..JellyfinRef::default()
        });
        let now = now_playing_of(&m).unwrap();
        assert_eq!(now.title, "My Show");
        assert_eq!(now.episode.as_deref(), Some("S2 E4 · The Episode"));

        // A movie: year subtitle, no episode line.
        m.jellyfin.as_mut().unwrap().subtitle = Some("2023".to_owned());
        m.jellyfin.as_mut().unwrap().title = "The Film".to_owned();
        let now = now_playing_of(&m).unwrap();
        assert_eq!(now.title, "The Film");
        assert_eq!(now.episode, None);

        // A plain link name with no release parse: extension stripped.
        let now = now_playing_of(&media("somefile.mp4")).unwrap();
        assert_eq!(now.title, "somefile");
    }

    #[test]
    fn now_playing_ref_blob() {
        let mut m = media("[Grp] Whatever - 03.mkv");
        m.ref_ = Some(serde_json::json!({
            "kind": "episode", "title": "Proper Show", "season": 3, "ep": 13
        }));
        let now = now_playing_of(&m).unwrap();
        assert_eq!(now.title, "Proper Show");
        assert_eq!(now.episode.as_deref(), Some("S3 E13"));
        // Unknown kind: falls back to the file name's own parse.
        m.ref_ = Some(serde_json::json!({"kind": "weird", "title": "X"}));
        let now = now_playing_of(&media("[Grp] Whatever - 03.mkv")).unwrap();
        assert_eq!(now.episode.as_deref(), Some("E3"));
        let _ = now_playing_of(&m);
        let _ = relay_noop();
    }

    fn relay_noop() -> MediaRelay {
        MediaRelay::default()
    }

    #[test]
    fn name_list_mirrors_dart() {
        assert_eq!(name_list(&[]), "");
        assert_eq!(name_list(&["Bob".into()]), "Bob");
        assert_eq!(name_list(&["Bob".into(), "Mika".into()]), "Bob and Mika");
        assert_eq!(
            name_list(&["Bob".into(), "Mika".into(), "Cleo".into()]),
            "Bob, Mika and Cleo"
        );
        assert_eq!(
            name_list(&["Bob".into(), "Mika".into(), "Cleo".into(), "Dan".into(), "Eve".into()]),
            "Bob, Mika and 3 more"
        );
    }
}
