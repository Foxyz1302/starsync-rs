//! Anchored context menus (Dart `showAppMenu` sites: Jellyfin cards,
//! episode rows, seasons, details ⋮, Files tiles/rows/recent/show
//! cards, queue rows, chat messages), the show-mark confirmation
//! dialog, and the shared item action semantics from Dart
//! `jellyfin/item_actions.dart`.

use rune::Tx;
use starsync_core::jellyfin::jellyfin_web_url;
use starsync_core::{ItemKind, JellyfinItem, QueueHow, QueueItem};

use crate::view::icons::glyphs;
use crate::state::{State, lock};

#[derive(Clone)]
pub(crate) struct ContextMenu {
    /// Window-point anchor (pointer press or the button's press).
    pub x: f32,
    pub y: f32,
    pub kind: MenuKind,
}

#[derive(Clone)]
pub(crate) enum MenuKind {
    Jellyfin {
        server_id: String,
        item: JellyfinItem,
        /// Opened from the details panel's ⋮/season ⋮: actions ride
        /// the panel's busy/error/Retry path (Dart `_run`).
        details: bool,
    },
    Files {
        /// Empty: only "Open the show page" (a fully watched show card).
        path: Option<String>,
        what: Option<String>,
        show_page_key: Option<String>,
    },
    Queue {
        item: QueueItem,
        link: Option<String>,
        page: Option<String>,
    },
    Chat {
        text: String,
        link: Option<String>,
    },
    /// Jellyfin server switcher dropdown (Dart browser.dart
    /// `_ServerSwitcher`): linked servers with status/check, plus
    /// "Manage servers…" opening Settings → Library & accounts.
    Servers,
    /// "Wrong show?" folder scope dropdown (Dart WrongShowDialog's
    /// DropdownButton): "For this show everywhere" or one folder.
    WrongShowFolders,
    NowPlaying {
        title: String,
        link: Option<String>,
        page: Option<String>,
    },
    /// Look & Feel → Theme dropdown: System / Light / Dark.
    Theme,
}

#[derive(Clone)]
pub(crate) struct ShowMarkConfirm {
    pub server_id: String,
    pub item: JellyfinItem,
    pub played: bool,
}

/// Dart `JellyfinAction` (item_actions.dart:17-27); `key()` is the
/// enum name used by Dart's `ValueKey('jf-action-${v.action.name}')`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JellyfinAction {
    PutUp,
    AddToQueue,
    PlayNext,
    MarkWatched,
    MarkUnwatched,
    RemoveFromContinue,
    OpenShow,
    CopyTitle,
    OpenInJellyfin,
}

impl JellyfinAction {
    pub(crate) fn key(self) -> &'static str {
        match self {
            JellyfinAction::PutUp => "putUp",
            JellyfinAction::AddToQueue => "addToQueue",
            JellyfinAction::PlayNext => "playNext",
            JellyfinAction::MarkWatched => "markWatched",
            JellyfinAction::MarkUnwatched => "markUnwatched",
            JellyfinAction::RemoveFromContinue => "removeFromContinue",
            JellyfinAction::OpenShow => "openShow",
            JellyfinAction::CopyTitle => "copyTitle",
            JellyfinAction::OpenInJellyfin => "openInJellyfin",
        }
    }
}

pub(crate) struct JellyfinMenuEntry {
    pub action: JellyfinAction,
    pub label: String,
    pub glyph: &'static str,
}

/// First http(s) link in [text] (Dart `firstLinkIn`, chat_panel.dart,
/// case-insensitive scheme, stopped by whitespace, `<` or `>`).
pub(crate) fn first_link_in(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for prefix in ["http://", "https://"] {
        if let Some(start) = lower.find(prefix) {
            let rest = &text[start..];
            let end = rest
                .char_indices()
                .find(|(_, c)| c.is_whitespace() || *c == '<' || *c == '>')
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            if end > prefix.len() {
                return Some(rest[..end].to_owned());
            }
        }
    }
    None
}

/// Dart `jellyfinCopyTitle` (browse_scope.dart:361-366):
/// `Show · Name` for an episode with its series, else the name.
pub(crate) fn jellyfin_copy_title(item: &JellyfinItem) -> String {
    match (item.kind(), item.series_name.as_deref()) {
        (ItemKind::Episode, Some(series)) if !series.is_empty() => format!("{series} · {}", item.name),
        _ => item.name.clone(),
    }
}

/// Dart `JellyfinActionText.mark`: "Mark watched", "Mark season
/// watched", "Mark show watched" (item_actions.dart:42-49).
pub(crate) fn mark_label(item: &JellyfinItem, played: bool) -> String {
    let what = match item.kind() {
        ItemKind::Series => "show ",
        ItemKind::Season => "season ",
        _ => "",
    };
    format!("Mark {what}{}", if played { "watched" } else { "unwatched" })
}

fn is_playable(item: &JellyfinItem) -> bool {
    crate::state::library::is_playable(item)
}

impl State {
    pub(crate) fn open_context_menu(&mut self, x: f32, y: f32, kind: MenuKind) {
        self.context_menu = Some(ContextMenu { x, y, kind });
    }

    pub(crate) fn close_context_menu(&mut self) {
        self.context_menu = None;
    }

    pub(crate) fn open_jellyfin_menu_at(&mut self, x: f32, y: f32, server_id: &str, item: JellyfinItem) {
        self.open_context_menu(
            x,
            y,
            MenuKind::Jellyfin { server_id: server_id.to_owned(), item, details: false },
        );
    }

    pub(crate) fn open_menu_at_last_anchor(&mut self, kind: MenuKind) {
        let (x, y) = self.menu_anchor;
        self.open_context_menu(x, y, kind);
    }

    /// `Continue` key membership for any item (item_actions.dart:147-148):
    /// playable+resumable, or its show/self in the Continue row.
    pub(crate) fn item_in_continue(&self, item: &JellyfinItem) -> bool {
        if is_playable(item) && item.user_data.is_resumable() {
            return true;
        }
        let key = item.series_id.clone().unwrap_or_else(|| item.id.clone());
        self.continue_items().iter().any(|i| {
            i.series_id.clone().unwrap_or_else(|| i.id.clone()) == key
        })
    }

    fn item_on_show_page(&self, server_id: &str, item: &JellyfinItem) -> bool {
        let Some(show) = Self::show_id_of(item) else { return false };
        let current = self.library_account_id().unwrap_or_default();
        if current != server_id && !server_id.is_empty() {
            return false;
        }
        self.series_page().is_some_and(|page| page.series.id == show)
    }

    /// The action list for [item] in menu order (item_actions.dart:69-111).
    pub(crate) fn jellyfin_actions_for(&self, server_id: &str, item: &JellyfinItem) -> Vec<JellyfinMenuEntry> {
        let kind = item.kind();
        let playable = is_playable(item) || kind == ItemKind::Series;
        let marks = playable || kind == ItemKind::Season;
        let played = item.user_data.played;
        let queue = self.sync.is_some();
        let alone = self.sync.as_ref().map(|side| side.coord.member_count() <= 1).unwrap_or(true);
        let mut out = Vec::new();
        if playable {
            out.push(JellyfinMenuEntry {
                action: JellyfinAction::PutUp,
                label: if alone { "Play".to_owned() } else { "Put it up".to_owned() },
                glyph: glyphs::PLAY,
            });
            if queue {
                out.push(JellyfinMenuEntry {
                    action: JellyfinAction::AddToQueue,
                    label: "Add to queue".to_owned(),
                    glyph: glyphs::LIST_PLUS,
                });
                out.push(JellyfinMenuEntry {
                    action: JellyfinAction::PlayNext,
                    label: "Play next".to_owned(),
                    glyph: glyphs::SKIP_FORWARD,
                });
            }
        }
        if marks {
            if played {
                out.push(JellyfinMenuEntry {
                    action: JellyfinAction::MarkUnwatched,
                    label: mark_label(item, false),
                    glyph: glyphs::CHECK,
                });
            } else {
                out.push(JellyfinMenuEntry {
                    action: JellyfinAction::MarkWatched,
                    label: mark_label(item, true),
                    glyph: glyphs::CHECK,
                });
            }
        }
        if playable && self.item_in_continue(item) {
            out.push(JellyfinMenuEntry {
                action: JellyfinAction::RemoveFromContinue,
                label: "Remove from Continue".to_owned(),
                glyph: glyphs::CIRCLE_MINUS,
            });
        }
        if Self::show_id_of(item).is_some() && !self.item_on_show_page(server_id, item) {
            out.push(JellyfinMenuEntry {
                action: JellyfinAction::OpenShow,
                label: "Open the show page".to_owned(),
                glyph: glyphs::TV,
            });
        }
        out.push(JellyfinMenuEntry {
            action: JellyfinAction::CopyTitle,
            label: "Copy title".to_owned(),
            glyph: glyphs::COPY,
        });
        out.push(JellyfinMenuEntry {
            action: JellyfinAction::OpenInJellyfin,
            label: "Open in Jellyfin".to_owned(),
            glyph: glyphs::EXTERNAL_LINK,
        });
        out
    }

    /// Resolve what putting up / queueing [item] plays (`playableFor`,
    /// details_panel.dart:19-26): sync from loaded state when possible.
    fn resolve_playable_sync(&self, server_id: &str, item: &JellyfinItem) -> Option<JellyfinItem> {
        if is_playable(item) {
            return Some(item.clone());
        }
        if item.kind() != ItemKind::Series {
            return None;
        }
        if let Some(d) = &self.details {
            if d.server_id == server_id
                && (d.item.id == item.id
                    || d.series.as_ref().is_some_and(|s| s.id == item.id))
            {
                if let Some(target) = self.details_target() {
                    return Some(target);
                }
            }
        }
        if let Some(page) = self.series_page() {
            if page.server_id == server_id && page.series.id == item.id {
                if let Some(target) = self.series_playable() {
                    return Some(target);
                }
            }
        }
        if let Some(fake) = &self.library_fake {
            let next = fake.details.next.clone();
            if let Some(next) = next {
                return Some(next);
            }
            return fake.episodes.iter().find(|e| !e.user_data.played).cloned().or_else(|| fake.episodes.first().cloned());
        }
        None
    }

    /// Put [item] up (card double-click, menu Put up, etc): plays the
    /// item itself or for a series resolves its next episode; an
    /// unresolved series asks the worker (Dart `playableFor`).
    pub(crate) fn put_up_item(&mut self, server_id: &str, item: &JellyfinItem, now: f64) {
        self.resolve_action(server_id, item, JellyfinAction::PutUp, now);
    }

    fn resolve_action(&mut self, server: &str, item: &JellyfinItem, action: JellyfinAction, now: f64) {
        if action == JellyfinAction::PutUp {
            self.jf_playable.retain(|_, (_, pending)| *pending != JellyfinAction::PutUp);
        }
        if let Some(target) = self.resolve_playable_sync(server, item).filter(is_playable) {
            self.apply_playable_action(server, &target, action, now);
        } else if item.kind() == ItemKind::Series && self.library_fake.is_none()
            && let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(server))
        {
            if self.jf_playable.len() >= starsync_core::constants::MAX_QUEUE_ITEMS as usize {
                self.show_toast_at(now, "Too many pending items");
                return;
            }
            self.jf_playable_gen += 1;
            self.jf_playable.insert(self.jf_playable_gen, (server.to_owned(), action));
            service.start_resolve_playable(self.jf_playable_gen, snap, &item.id);
        } else {
            self.show_toast_at(now, "nothing to play in there");
        }
    }

    fn apply_playable_action(&mut self, server: &str, item: &JellyfinItem, action: JellyfinAction, now: f64) {
        if action == JellyfinAction::PutUp {
            self.play_item_ref_on(server, item);
        } else if let Err(e) = self.queue_browsed_item(server, item, action == JellyfinAction::PlayNext, now) {
            self.show_toast_at(now, e);
        }
    }

    /// Card single tap (Dart `MediaCard._tap`, cards.dart:90-100): a
    /// selectable card's second tap within 350 ms puts it up; otherwise
    /// activate (select/open).
    pub(crate) fn tap_card_item(&mut self, server_id: &str, item: &JellyfinItem, now: f64) {
        let again = self
            .card_last_tap
            .as_ref()
            .is_some_and(|(id, at)| id == &item.id && now - *at < 0.35);
        let selectable = crate::state::library::is_selectable(item);
        if again && selectable {
            self.card_last_tap = None;
            self.put_up_item(server_id, item, now);
            return;
        }
        self.card_last_tap = Some((item.id.clone(), now));
        self.activate_card_item(server_id, item);
    }

    /// Run one Jellyfin item action for the menu, details buttons or
    /// the show-mark confirmation (item_actions.dart:166-198).
    pub(crate) fn run_jellyfin_action(
        &mut self,
        server_id: &str,
        item: &JellyfinItem,
        action: JellyfinAction,
        now: f64,
        tx: &mut Tx,
    ) {
        if action != JellyfinAction::OpenShow {
            self.context_menu = None;
        }
        match action {
            JellyfinAction::PutUp => self.put_up_item(server_id, item, now),
            JellyfinAction::AddToQueue | JellyfinAction::PlayNext => {
                self.resolve_action(server_id, item, action, now);
            }
            JellyfinAction::MarkWatched | JellyfinAction::MarkUnwatched => {
                let played = action == JellyfinAction::MarkWatched;
                if item.kind() == ItemKind::Series {
                    self.confirm_show_mark = Some(ShowMarkConfirm {
                        server_id: server_id.to_owned(),
                        item: item.clone(),
                        played,
                    });
                } else {
                    self.mark_item(server_id, item, played);
                }
            }
            JellyfinAction::RemoveFromContinue => self.remove_from_continue_item(server_id, item),
            JellyfinAction::OpenShow => self.open_show_item(server_id, item),
            JellyfinAction::CopyTitle => {
                let text = jellyfin_copy_title(item);
                self.pasteboard.copy_text(tx, text, Box::new(|s: &mut State, res, tx| {
                    if res.is_ok() {
                        s.show_toast_at(tx.clock(), "Title copied");
                    }
                }));
            }
            JellyfinAction::OpenInJellyfin => {
                if let Some(snap) = self.account_snap(server_id) {
                    let url = jellyfin_web_url(&snap.base_url, &item.id, Some(server_id));
                    self.open_url_external(&url);
                } else {
                    self.show_toast_at(now, "that Jellyfin server is not linked any more");
                }
            }
        }
    }

    pub(crate) fn confirm_show_mark_ok(&mut self, now: f64) {
        let Some(confirm) = self.confirm_show_mark.take() else { return };
        self.mark_item(&confirm.server_id, &confirm.item, confirm.played);
        let _ = now;
    }

    pub(crate) fn confirm_show_mark_cancel(&mut self) {
        self.confirm_show_mark = None;
    }

    /// Mark [item] played/unwatched on [server]: local immediate
    /// update (family propagation for shows/seasons), cache
    /// invalidation, off-thread report (Dart `setPlayed`).
    pub(crate) fn mark_item(&mut self, server_id: &str, item: &JellyfinItem, played: bool) {
        if let Some(service) = &self.jellyfin_service {
            service.invalidate_cache(server_id);
        }
        self.apply_mark_family(item, played);
        self.jf_marks.push((item.id.clone(), played));
        if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(server_id)) {
            service.start_mark(snap, &item.id, played);
        }
    }

    /// Local propagation of a mark to its children in every loaded
    /// list (Dart `marked` applies item/season/series ids; lists then
    /// reload from the server).
    fn apply_mark_family(&mut self, item: &JellyfinItem, played: bool) {
        let mut pending = self.details_mark_pending.take();
        self.visit_loaded_items(|candidate| {
            let child = match item.kind() {
                ItemKind::Series => candidate.series_id.as_deref() == Some(&item.id),
                ItemKind::Season => candidate.season_id.as_deref() == Some(&item.id),
                _ => false,
            };
            if candidate.id != item.id && !child {
                return;
            }
            if let Some((subject, previous)) = &mut pending && subject.id == item.id {
                previous.entry(candidate.id.clone()).or_insert_with(|| candidate.user_data.clone());
            }
            candidate.user_data.played = played;
            candidate.user_data.play_count = if played { candidate.user_data.play_count.max(1) } else { 0 };
            candidate.user_data.playback_position_ticks = 0;
            if matches!(candidate.kind(), ItemKind::Series | ItemKind::Season) {
                candidate.user_data.unplayed_item_count = if played { Some(0) } else { None };
            }
        });
        self.details_mark_pending = pending;
    }

    pub(super) fn visit_loaded_items(&mut self, mut apply: impl FnMut(&mut JellyfinItem)) {
        if let Some(home) = &mut self.home {
            home.resume.iter_mut().for_each(&mut apply);
            home.next_up.iter_mut().for_each(&mut apply);
            for (_, _, items) in &mut home.latest {
                items.iter_mut().for_each(&mut apply);
            }
        }
        self.search_results.iter_mut().for_each(&mut apply);
        for route in &mut self.browse_stack {
            match route {
                crate::state::library::BrowseRoute::Library(page) => page.items.iter_mut().for_each(&mut apply),
                crate::state::library::BrowseRoute::Series(page) => {
                    apply(&mut page.series);
                    page.seasons.iter_mut().for_each(&mut apply);
                    page.episodes.iter_mut().for_each(&mut apply);
                    if let Some(next) = &mut page.next {
                        apply(next);
                    }
                }
                _ => {}
            }
        }
        if let Some(d) = &mut self.details {
            apply(&mut d.item);
            if let Some(series) = &mut d.series {
                apply(series);
            }
            d.seasons.iter_mut().for_each(&mut apply);
            d.episodes.iter_mut().for_each(&mut apply);
            if let Some(next) = &mut d.next {
                apply(next);
            }
        }
    }

    /// Remove [item] from Continue (browse_scope.dart:320-338): dismiss
    /// its show key, clear every resumable item's position, refresh
    /// local state.
    pub(crate) fn remove_from_continue_item(&mut self, server_id: &str, item: &JellyfinItem) {
        let key = item.series_id.clone().unwrap_or_else(|| item.id.clone());
        let now_ms = crate::sync::now_ms();
        if let Some(store) = &self.jellyfin_accounts {
            lock(store).dismiss_continue(server_id, &key, now_ms);
        }
        let mut resumable: Vec<String> = Vec::new();
        if item.user_data.is_resumable() {
            resumable.push(item.id.clone());
        }
        if let Some(home) = &self.home {
            for r in &home.resume {
                let rk = r.series_id.clone().unwrap_or_else(|| r.id.clone());
                if rk == key && r.user_data.is_resumable() && !resumable.contains(&r.id) {
                    resumable.push(r.id.clone());
                }
            }
        }
        for id in &resumable {
            self.jf_cleared_resume.push(id.clone());
            if let (Some(service), Some(snap)) = (self.jellyfin_service.clone(), self.account_snap(server_id)) {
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
        if let Some(d) = &mut self.details {
            clear(&mut d.item);
            if let Some(n) = &mut d.next {
                clear(n);
            }
            d.episodes.iter_mut().for_each(&mut clear);
        }
        for route in &mut self.browse_stack {
            if let crate::state::library::BrowseRoute::Series(page) = route {
                page.episodes.iter_mut().for_each(&mut clear);
                if let Some(n) = &mut page.next {
                    clear(n);
                }
            }
        }
    }

    /// Open [item]'s show page (`openShow`, item_actions.dart:202-218):
    /// a season on that season, an episode on its season.
    pub(crate) fn open_show_item(&mut self, server_id: &str, item: &JellyfinItem) {
        let (series, season_id) = match item.kind() {
            ItemKind::Series => (item.clone(), None),
            ItemKind::Season => {
                let mut stub = JellyfinItem::default();
                stub.id = item.series_id.clone().unwrap_or_default();
                stub.name = item.series_name.clone().unwrap_or_else(|| item.name.clone());
                stub.item_type = "Series".to_owned();
                stub.is_folder = true;
                (stub, Some(item.id.clone()))
            }
            ItemKind::Episode => {
                let mut stub = JellyfinItem::default();
                stub.id = item.series_id.clone().unwrap_or_default();
                stub.name = item.series_name.clone().unwrap_or_default();
                stub.item_type = "Series".to_owned();
                stub.is_folder = true;
                (stub, item.season_id.clone())
            }
            _ => return,
        };
        if self.library_account_id().as_deref() != Some(server_id) {
            self.library_account = Some(server_id.to_owned());
            self.home = None;
            self.home_server = None;
            self.browse_stack = vec![crate::state::library::BrowseRoute::Home];
        }
        self.context_menu = None;
        self.push_series(server_id, series, season_id);
    }

    // -- Files menu ----------------------------------------------------

    pub(crate) fn open_files_menu_at(
        &mut self,
        x: f32,
        y: f32,
        path: Option<String>,
        what: Option<String>,
        show_page_key: Option<String>,
    ) {
        self.open_context_menu(x, y, MenuKind::Files { path, what, show_page_key });
    }

    pub(crate) fn run_files_menu_action(&mut self, path: &str, action: &str, show_page_key: Option<&str>, now: f64) {
        self.context_menu = None;
        match action {
            "play" => self.play_file_path(path),
            "add-queue" | "play-next" => {
                let next = action == "play-next";
                if let Err(e) = self.add_file_to_queue(path, next, now) {
                    self.files_error = Some(e);
                }
            }
            "open-show" => {
                if let Some(key) = show_page_key {
                    self.open_files_show(key);
                }
            }
            _ => {}
        }
    }

    // -- Queue menu ----------------------------------------------------

    pub(crate) fn open_queue_menu_at(&mut self, x: f32, y: f32, item: QueueItem) {
        let link = match item.how {
            QueueHow::Direct => item.media.url.clone(),
            // Through-me links need the adder's local pick map; that
            // map lives in the queue-controller port (not wired here):
            // flag in the slice report rather than guessing.
            _ => None,
        };
        let page = item.media.jellyfin.as_ref().and_then(|ref_| {
            let snap = self.account_snap(&ref_.server_id)?;
            Some(jellyfin_web_url(&snap.base_url, &ref_.item_id, Some(&ref_.server_id)))
        });
        self.open_context_menu(x, y, MenuKind::Queue { item, link, page });
    }

    pub(crate) fn run_queue_menu_action(
        &mut self,
        item: &QueueItem,
        link: Option<&str>,
        page: Option<&str>,
        action: &str,
        now: f64,
        tx: &mut Tx,
    ) {
        self.context_menu = None;
        match action {
            "play" => self.play_queue_item(&item.id),
            "remove" => self.remove_queue_item(&item.id),
            "copy-title" => {
                let text = item.title.clone();
                self.pasteboard.copy_text(tx, text, Box::new(|s: &mut State, res, tx| {
                    if res.is_ok() {
                        s.show_toast_at(tx.clock(), "Title copied");
                    }
                }));
            }
            "copy-link" => {
                if let Some(link) = link {
                    self.pasteboard.copy_text(tx, link.to_owned(), Box::new(|s: &mut State, res, tx| {
                        if res.is_ok() {
                            s.show_toast_at(tx.clock(), "Link copied");
                        }
                    }));
                }
            }
            "open" => {
                if let Some(link) = link {
                    self.open_url_external(link);
                }
            }
            "jellyfin" => {
                if let Some(page) = page {
                    self.open_url_external(page);
                }
            }
            _ => {}
        }
        let _ = now;
    }

    // -- Chat menu -----------------------------------------------------

    pub(crate) fn open_chat_menu_at(&mut self, x: f32, y: f32, text: String) {
        let link = first_link_in(&text);
        self.open_context_menu(x, y, MenuKind::Chat { text, link });
    }

    pub(crate) fn run_chat_menu_action(&mut self, text: &str, link: Option<&str>, action: &str, tx: &mut Tx) {
        self.context_menu = None;
        match action {
            "copy-message" => {
                let text = text.to_owned();
                self.pasteboard.copy_text(tx, text, Box::new(|s: &mut State, res, tx| {
                    if res.is_ok() {
                        s.show_toast_at(tx.clock(), "Message copied");
                    }
                }));
            }
            "copy-link" => {
                if let Some(link) = link {
                    self.pasteboard.copy_text(tx, link.to_owned(), Box::new(|s: &mut State, res, tx| {
                        if res.is_ok() {
                            s.show_toast_at(tx.clock(), "Link copied");
                        }
                    }));
                }
            }
            "open" => {
                if let Some(link) = link {
                    self.open_url_external(link);
                }
            }
            _ => {}
        }
    }


    // -- Now-playing title menu -----------------------------------------

    /// Right-click on the now-playing title (Dart `nowPlayingMenu`,
    /// now_playing_title.dart:188-210): Copy title; with a link known
    /// Copy link + Open in browser; with a Jellyfin page known Open in
    /// Jellyfin.
    pub(crate) fn open_now_playing_menu_at(&mut self, x: f32, y: f32) {
        let Some(now) = self.now_playing() else { return };
        let title = match &now.episode {
            Some(ep) if !ep.is_empty() => format!("{} · {ep}", now.title),
            _ => now.title,
        };
        let link = self
            .current_link()
            .filter(|l| l.starts_with("http://") || l.starts_with("https://"));
        let ref_ = self
            .sync
            .as_ref()
            .and_then(|side| side.coord.last_state())
            .and_then(|st| st.media.as_ref())
            .and_then(|m| m.jellyfin.clone());
        let page = ref_.and_then(|r| {
            if r.server_id.is_empty() || r.item_id.is_empty() {
                return None;
            }
            let snap = self.account_snap(&r.server_id)?;
            Some(jellyfin_web_url(&snap.base_url, &r.item_id, Some(&r.server_id)))
        });
        self.open_context_menu(x, y, MenuKind::NowPlaying { title, link, page });
    }

    pub(crate) fn run_now_playing_menu_action(
        &mut self,
        title: &str,
        link: Option<&str>,
        page: Option<&str>,
        action: &str,
        tx: &mut Tx,
    ) {
        self.context_menu = None;
        match action {
            "copy-title" => {
                let text = title.to_owned();
                self.pasteboard.copy_text(tx, text, Box::new(|s: &mut State, res, tx| {
                    if res.is_ok() {
                        s.show_toast_at(tx.clock(), "Title copied");
                    }
                }));
            }
            "copy-link" => {
                if let Some(link) = link {
                    self.pasteboard.copy_text(tx, link.to_owned(), Box::new(|s: &mut State, res, tx| {
                        if res.is_ok() {
                            s.show_toast_at(tx.clock(), "Link copied");
                        }
                    }));
                }
            }
            "open" => {
                if let Some(link) = link {
                    self.open_url_external(link);
                }
            }
            "jellyfin" => {
                if let Some(page) = page {
                    self.open_url_external(page);
                }
            }
            _ => {}
        }
    }

    /// Resolve only the action that requested this episode in the current room.
    pub(crate) fn apply_playable_event(&mut self, generation: u64, result: Result<Option<JellyfinItem>, String>) -> bool {
        let Some((server, action)) = self.jf_playable.remove(&generation) else {
            return false;
        };
        match result {
            Ok(Some(item)) if is_playable(&item) => self.apply_playable_action(&server, &item, action, self.ui_clock),
            Ok(_) => self.show_toast_at(self.ui_clock, "nothing to play in there"),
            Err(e) => self.show_toast_at(self.ui_clock, e),
        }
        true
    }
}
