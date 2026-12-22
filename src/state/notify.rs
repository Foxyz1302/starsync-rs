//! The notifier policy (Dart `session/notifier.dart` +
//! `app_events.dart` + `notice_prefs.dart`): one way news reaches
//! the user. An event becomes a toast on the stacked card column
//! (`state::toasts`, Dart `PartyToasts`), a
//! sound (through `State::play_sfx`'s own gates), a system
//! notification while the window is in the background (rune-notify
//! at the pin rev; paced/merged like Dart's `SystemNotePacer`), and
//! an activity-log line (the coordinator's notices). Window
//! attention (taskbar urgency/flash) goes through the pin's
//! `WindowHandle::request_attention` (`platform::attention`); nudge
//! notifications also carry rune-notify's `TimeSensitive` urgency.

use starsync_core::{
    ChatNotice, ChatPopups, FeedMessage, Presence, WindowActivity, format_clock,
};

use crate::state::State;

/// A system-notification click landed off-thread (0 none, 1 focus,
/// 2 focus + open chat) plus the notification server's activation
/// token (Linux) when it sent one. Set by the rune-notify click
/// callback, drained by `State::poll_notification_clicks`.
pub(crate) static NOTIFICATION_CLICK: std::sync::Mutex<(u8, Option<String>)> =
    std::sync::Mutex::new((0, None));

pub(crate) fn note_notification_click(chat: bool, activation_token: Option<String>) {
    let mut slot = NOTIFICATION_CLICK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *slot = (if chat { 2 } else { 1 }, activation_token);
}

/// What a notice is about (Dart `NoticeCategory`, notifier.dart:55-102).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeCategory {
    /// Chat messages.
    Chat,
    /// Someone poked this member.
    Nudge,
    /// The media starts playing for the first time ("starting now").
    Start,
    /// Up next and the video changing (adds, skips, swaps).
    UpNext,
    /// Joins, leaves, lost signal and returns.
    People,
    /// The rest of what the party does (ready, seeks, pauses, someone
    /// sat out, renames): the activity log and a few sounds.
    Party,
    /// Something keeps the watch from going smoothly.
    Problem,
    /// About this member itself (set out or waited for, AFK, its
    /// connection, another window took over).
    SelfKind,
    /// The app's own notices (copied, errors): never filtered.
    App,
}

impl NoticeCategory {
    /// What reaches you while you are out or the window is in the
    /// background (D1): chat, nudges, "starting now" and Up next,
    /// plus joins and leaves when `people_wait` is on.
    pub(crate) fn reaches_away(&self, people: bool) -> bool {
        match self {
            NoticeCategory::Chat
            | NoticeCategory::Nudge
            | NoticeCategory::Start
            | NoticeCategory::UpNext
            | NoticeCategory::SelfKind
            | NoticeCategory::App => true,
            NoticeCategory::People => people,
            NoticeCategory::Party | NoticeCategory::Problem => false,
        }
    }

    /// May go out as a system notification while the window is in
    /// the background (Dart `system`, notifier.dart:99-101).
    pub(crate) fn system(&self) -> bool {
        matches!(
            self,
            NoticeCategory::Chat
                | NoticeCategory::Nudge
                | NoticeCategory::Start
                | NoticeCategory::UpNext
                | NoticeCategory::People
        )
    }

    /// The Dart enum name (system-note tags, notifier.dart:450).
    pub(crate) fn wire_name(&self) -> &'static str {
        match self {
            NoticeCategory::Chat => "chat",
            NoticeCategory::Nudge => "nudge",
            NoticeCategory::Start => "start",
            NoticeCategory::UpNext => "upNext",
            NoticeCategory::People => "people",
            NoticeCategory::Party => "party",
            NoticeCategory::Problem => "problem",
            NoticeCategory::SelfKind => "self",
            NoticeCategory::App => "app",
        }
    }

    /// Social: nothing of it plays or pops up while you watch alone (D9).
    pub(crate) fn social(&self) -> bool {
        matches!(
            self,
            NoticeCategory::Chat
                | NoticeCategory::Start
                | NoticeCategory::People
                | NoticeCategory::Party
        )
    }
}

/// The session as the policy sees it, plus the window and choices
/// (Dart `NoticeContext`, notifier.dart:111-130).
#[derive(Debug, Clone, Copy)]
pub(crate) struct NoticeContext {
    pub self_presence: Option<Presence>,
    pub alone: bool,
    pub window: WindowActivity,
    pub playing: bool,
    pub chat_popups: ChatPopups,
    /// Joins/leaves also reach you while away (Settings, off default).
    pub people: bool,
    /// The chat panel is open: chat is read there, not in pop-ups.
    pub chat_open: bool,
}

impl NoticeContext {
    /// Out or AFK: only what reaches someone away shows.
    pub(crate) fn away(&self) -> bool {
        self.self_presence.is_some_and(|p| p.is_out())
    }
}

/// A notification outside the window (Dart `SystemNote`,
/// notifier.dart:132-168). A click opens the chat when
/// [payload_chat] (Dart `payloadChat`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SystemNote {
    pub title: String,
    pub body: String,
    pub tag: String,
    pub payload_chat: bool,
    /// The whole notice in one line (the toast's text), for a
    /// note merged with others; the body when empty.
    pub line: String,
    /// Nudge urgency (rune-notify TimeSensitive).
    pub urgent: bool,
}

impl SystemNote {
    /// At most this many lines in a merged note (Dart
    /// `mergedLines`); the last says how many more.
    pub const MERGED_LINES: usize = 5;

    /// [notes] as one (Dart `SystemNote.merge`): a single note as
    /// itself; several under their shared title (else "Starsync",
    /// lines as the whole notice), a line each, oldest first.
    pub(crate) fn merge(notes: &[SystemNote]) -> SystemNote {
        if notes.len() == 1 {
            return notes[0].clone();
        }
        let shared_title = if notes.iter().all(|n| n.title == notes[0].title) {
            Some(notes[0].title.clone())
        } else {
            None
        };
        let lines: Vec<String> = notes
            .iter()
            .map(|n| {
                if shared_title.is_some() || n.line.is_empty() {
                    n.body.clone()
                } else {
                    n.line.clone()
                }
            })
            .collect();
        let shown: Vec<String> = if lines.len() <= Self::MERGED_LINES {
            lines.clone()
        } else {
            let mut shown = lines[..Self::MERGED_LINES - 1].to_vec();
            shown.push(format!("+{} more", lines.len() - Self::MERGED_LINES + 1));
            shown
        };
        SystemNote {
            title: shared_title.unwrap_or_else(|| "Starsync".to_owned()),
            body: shown.join("\n"),
            tag: String::new(),
            payload_chat: notes.iter().any(|n| n.payload_chat),
            line: String::new(),
            urgent: notes.iter().any(|n| n.urgent),
        }
    }
}

/// Paces system notifications (Dart `SystemNotePacer`,
/// notifier.dart:170-205): the first after a quiet spell goes out
/// at once; what comes within the gap waits and goes out merged
/// when the gap ends (a later note with the same tag replaces a
/// waiting one). Back in front, waiting notes drop.
#[derive(Debug, Clone)]
pub(crate) struct SystemNotePacer {
    pub gap_secs: f64,
    last_sent: Option<f64>,
    waiting: Vec<SystemNote>,
}

impl Default for SystemNotePacer {
    fn default() -> Self {
        Self { gap_secs: 4.0, last_sent: None, waiting: Vec::new() }
    }
}

impl SystemNotePacer {
    /// Offer a note at [now]: `Some` when it goes out at once.
    pub(crate) fn add(&mut self, note: SystemNote, now: f64) -> Option<SystemNote> {
        if self.last_sent.is_none_or(|at| now - at >= self.gap_secs) && self.waiting.is_empty() {
            self.last_sent = Some(now);
            return Some(note);
        }
        if !note.tag.is_empty() {
            self.waiting.retain(|w| w.tag != note.tag);
        }
        self.waiting.push(note);
        None
    }

    /// The merged waiting burst once the gap ends, if any.
    pub(crate) fn poll(&mut self, now: f64) -> Option<SystemNote> {
        let at = self.last_sent?;
        if now - at < self.gap_secs || self.waiting.is_empty() {
            return None;
        }
        self.last_sent = Some(now);
        let notes = std::mem::take(&mut self.waiting);
        Some(SystemNote::merge(&notes))
    }

    /// Drop what waits (the window came back); the gap still runs.
    pub(crate) fn drop_waiting(&mut self) {
        self.waiting.clear();
    }

    pub(crate) fn waiting_count(&self) -> usize {
        self.waiting.len()
    }
}

/// What one event does (Dart `Notice`, notifier.dart:210-263).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Notice {
    pub category: NoticeCategory,
    pub toast: Option<String>,
    pub actor: Option<String>,
    /// The actor's member id when the event carried one (feed/chat);
    /// '' when only a name is known (nudge, member errors). The toast
    /// view resolves the sender's avatar by id first, then by name.
    pub actor_id: String,
    pub chat: bool,
    pub thumb: String,
    pub own: bool,
    pub sound: Option<&'static str>,
    pub attention: bool,
    /// The system notification to pace out (background only).
    pub system: Option<SystemNote>,
    /// The feed line it goes into the activity log as (the
    /// coordinator already appended it; carried for parity).
    pub log: Option<FeedMessage>,
    /// How long the toast stays; `None`: the usual 5 s.
    pub life_secs: Option<f64>,
}

impl Default for Notice {
    fn default() -> Self {
        Self {
            category: NoticeCategory::App,
            toast: None,
            actor: None,
            actor_id: String::new(),
            chat: false,
            thumb: String::new(),
            own: false,
            sound: None,
            attention: false,
            system: None,
            log: None,
            life_secs: None,
        }
    }
}

impl Notice {
    fn with(mut self, toast: bool, sound: bool, own: bool) -> Self {
        if !toast {
            self.toast = None;
            self.actor = None;
            self.chat = false;
            self.thumb = String::new();
        }
        if self.actor.is_none() {
            self.actor_id = String::new();
        }
        if !sound {
            self.sound = None;
        }
        self.own = own;
        self
    }
}

/// Everything that may become a toast/sound/attention/log line
/// (Dart `AppEvent`). The coordinator queues feed/chat/nudge/refused
/// events; the app adds PlaybackStarted (status transitions) and
/// MemberCantPlay (player errors) from its polls, and ActionFailed/
/// Copied from its own paths.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum NoticeEvent {
    Feed {
        feed: FeedMessage,
        /// Picture hash of the Up next item a `queue-add` added.
        queue_thumb: String,
    },
    Chat(ChatNotice),
    Nudged(String),
    MemberCantPlay {
        name: String,
        error: String,
    },
    PlaybackStarted(String),
    ActionFailed(String),
    Copied(String),
    /// The server refused something (`err`); Dart sentence-cases it.
    ServerRefused(String),
}

fn title_of(target: &str) -> &str {
    if target.is_empty() { "the video" } else { target }
}

fn is_self(self_id: &str, id: &str) -> bool {
    !self_id.is_empty() && self_id == id
}

/// The event alone: its category, toast, sound and log line (Dart
/// `_plain`, notifier.dart:268-399; feed typing per
/// `FeedEvent.of`, app_events.dart:30-62). `own`/`at_you` are
/// derived here exactly as Dart derives them.
fn plain(event: &NoticeEvent, self_id: &str) -> (Notice, bool) {
    match event {
        NoticeEvent::Feed { feed, queue_thumb } => {
            let own = is_self(self_id, feed.actor_id.as_deref().unwrap_or(""));
            let at_you = is_self(self_id, feed.target_id.as_deref().unwrap_or(""))
                && !own;
            let target = feed.target.as_deref().unwrap_or("");
            let mut n = Notice {
                log: Some(feed.clone()),
                // Cases that name an actor keep the feed's id; the
                // rest drop it in `with` (no actor, no avatar).
                actor_id: feed.actor_id.clone().unwrap_or_default(),
                ..Notice::default()
            };
            match feed.action.as_str() {
                "join" => {
                    n.category = NoticeCategory::People;
                    n.toast = Some(format!("{} joined", feed.actor));
                    n.actor = Some(feed.actor.clone());
                    n.sound = Some("join");
                }
                "leave" => {
                    n.category = NoticeCategory::People;
                    n.toast = Some(format!("{} left", feed.actor));
                    n.actor = Some(feed.actor.clone());
                    n.sound = Some("leave");
                }
                "gone" => {
                    n.category = NoticeCategory::People;
                    n.toast = Some(format!("{} lost connection", feed.actor));
                    n.actor = Some(feed.actor.clone());
                }
                "return" => {
                    n.category = NoticeCategory::People;
                    n.toast = Some(match feed.missed {
                        Some(missed) if missed > 0 => {
                            format!("{} is back (missed {})", feed.actor, format_clock(missed as f64))
                        }
                        _ => format!("{} is back", feed.actor),
                    });
                    n.actor = Some(feed.actor.clone());
                }
                "swap" if feed.reason == "restore" => {
                    n.category = NoticeCategory::UpNext;
                    n.toast = Some(format!("{} put back what was playing", feed.actor));
                    n.actor = Some(feed.actor.clone());
                }
                "swap" => {
                    n.category = NoticeCategory::UpNext;
                    n.toast = Some(format!("{} changed media", feed.actor));
                    n.actor = Some(feed.actor.clone());
                    n.sound = Some("swap");
                }
                "queue-add" => {
                    n.category = NoticeCategory::UpNext;
                    n.toast = Some(format!(
                        "{} added {} to Up next",
                        feed.actor,
                        title_of(target)
                    ));
                    n.actor = Some(feed.actor.clone());
                    n.thumb = queue_thumb.clone();
                }
                "queue-skip" => {
                    n.category = NoticeCategory::UpNext;
                    let what = if target.is_empty() { "an item" } else { target };
                    n.toast = Some(if feed.reason.is_empty() {
                        format!("Skipped {what}")
                    } else {
                        format!("Skipped {what}: {}", feed.reason)
                    });
                }
                "queue-remove" => {
                    n.category = NoticeCategory::UpNext;
                }
                "chat" => {
                    // The feed form of a chat line (reason carries
                    // the text). The live path normally lands as a
                    // Chat event (the dup feed line is textless);
                    // mirror Dart either way.
                    n.category = NoticeCategory::Chat;
                    n.toast = Some(format!("{}: {}", feed.actor, feed.reason));
                    n.actor = Some(feed.actor.clone());
                    n.chat = true;
                    n.sound = Some("chat");
                }
                "afk" | "out" => {
                    let auto_self = own
                        && feed.target_id.as_deref().unwrap_or("").is_empty()
                        && (feed.action == "afk" || feed.reason == "minimised");
                    n.category = NoticeCategory::SelfKind;
                    if at_you {
                        n.toast = Some(format!("{} set you out", feed.actor));
                        n.actor = Some(feed.actor.clone());
                        n.sound = Some("kick");
                    } else if auto_self {
                        n.toast = Some(if feed.action == "afk" {
                            "You're AFK; any key or the mouse brings you back".to_owned()
                        } else {
                            "You're out (minimised); Space brings you back".to_owned()
                        });
                        n.sound = Some("warn");
                    } else {
                        // Someone else out: the catch-all below.
                        n.category = NoticeCategory::Party;
                    }
                }
                "brb" if at_you => {
                    n.category = NoticeCategory::SelfKind;
                    n.toast = Some(format!(
                        "{} is waiting for you; Space when you're back",
                        feed.actor
                    ));
                    n.actor = Some(feed.actor.clone());
                    n.sound = Some("kick");
                }
                "brb" => {
                    n.category = NoticeCategory::Party;
                    n.sound = Some("unready");
                }
                "back" => {
                    n.category = NoticeCategory::Party;
                    n.sound = Some("ready");
                }
                "continue" if at_you => {
                    n.category = NoticeCategory::SelfKind;
                    n.toast = Some(format!("{} went on without you", feed.actor));
                    n.actor = Some(feed.actor.clone());
                    n.sound = Some("kick");
                }
                "continue" => {
                    n.category = NoticeCategory::Party;
                    n.sound = Some("forceReady");
                }
                "fetch-fail" => {
                    n.category = NoticeCategory::Problem;
                }
                _ => {
                    // play/pause/resume/seek/finished/in/rename/
                    // avatar/queue-advance-cancel/unknown: the
                    // activity log only (Dart's FeedEvent catch-all).
                    n.category = NoticeCategory::Party;
                }
            }
            (n, own)
        }
        NoticeEvent::Chat(chat) => {
            let own = is_self(self_id, &chat.from_id);
            let mut n = Notice {
                category: NoticeCategory::Chat,
                toast: Some(format!("{}: {}", chat.from, chat.text)),
                actor: Some(chat.from.clone()),
                actor_id: chat.from_id.clone(),
                chat: true,
                sound: Some("chat"),
                ..Notice::default()
            };
            n.own = own;
            (n, own)
        }
        NoticeEvent::Nudged(name) => (
            Notice {
                category: NoticeCategory::Nudge,
                toast: Some(format!(
                    "{} nudged you",
                    if name.is_empty() { "Someone" } else { name }
                )),
                actor: (!name.is_empty()).then(|| name.clone()),
                sound: Some("nudge"),
                attention: true,
                ..Notice::default()
            },
            false,
        ),
        NoticeEvent::PlaybackStarted(title) => (
            Notice {
                category: NoticeCategory::Start,
                toast: Some(if title.is_empty() {
                    "Starting now".to_owned()
                } else {
                    format!("Starting now: {title}")
                }),
                ..Notice::default()
            },
            false,
        ),
        NoticeEvent::MemberCantPlay { name, error } => (
            Notice {
                category: NoticeCategory::Problem,
                toast: Some(format!("{name} can't play this: {error}")),
                actor: Some(name.clone()),
                ..Notice::default()
            },
            false,
        ),
        NoticeEvent::ServerRefused(text) => (
            Notice {
                category: NoticeCategory::SelfKind,
                toast: Some(text.clone()),
                ..Notice::default()
            },
            false,
        ),
        NoticeEvent::ActionFailed(text) | NoticeEvent::Copied(text) => (
            Notice {
                category: NoticeCategory::App,
                toast: Some(text.clone()),
                ..Notice::default()
            },
            false,
        ),
    }
}

/// The policy (Dart `noticeFor`, notifier.dart:417-455), minus the
/// system-notification branch (no sink wired yet).
pub(crate) fn notice_for(event: &NoticeEvent, ctx: &NoticeContext, self_id: &str) -> Notice {
    if let NoticeEvent::Feed { feed, .. } = event {
        if feed.replayed {
            let (n, _) = plain(event, self_id);
            return Notice { category: n.category, log: n.log, ..Notice::default() };
        }
    }
    let (n, own) = plain(event, self_id);
    let cat = n.category;
    let mut toast = n.toast.is_some();
    let mut sound = n.sound.is_some();
    if own && (cat == NoticeCategory::People || cat == NoticeCategory::UpNext) {
        toast = false;
        sound = false;
    }
    if own && cat == NoticeCategory::Chat {
        sound = false;
    }
    if ctx.alone && cat.social() {
        toast = false;
        sound = false;
    }
    if ctx.away() && !cat.reaches_away(ctx.people) {
        toast = false;
        sound = false;
    }
    if cat == NoticeCategory::Start && !ctx.away() && !ctx.window.background() {
        toast = false;
    }
    if cat == NoticeCategory::Chat && !ctx.chat_popups.shows(ctx.playing) {
        toast = false;
    }
    // The open chat shows it already; the sound still plays.
    if cat == NoticeCategory::Chat && ctx.chat_open && !ctx.window.background() {
        toast = false;
    }
    // The background branch (notifier.dart:441-455): what reaches
    // you there also goes out as a system notification.
    let mut n = n;
    if toast && !own && ctx.window.background() && cat.system() && cat.reaches_away(ctx.people) {
        if let Some(text) = n.toast.clone() {
            let actor = n.actor.clone();
            let body = match &actor {
                Some(actor) if text.starts_with(actor.as_str()) => {
                    // Dart: strip one leading ": " (or " ") (notifier.dart:445).
                    let rest = &text[actor.len()..];
                    rest.strip_prefix(": ")
                        .or_else(|| rest.strip_prefix(' '))
                        .unwrap_or(rest)
                        .to_owned()
                }
                _ => text.clone(),
            };
            n.system = Some(SystemNote {
                title: actor.unwrap_or_else(|| "Starsync".to_owned()),
                body: if n.actor.is_none() { text.clone() } else { body },
                tag: if cat == NoticeCategory::Chat { String::new() } else { cat.wire_name().to_owned() },
                payload_chat: cat == NoticeCategory::Chat,
                line: text,
                urgent: cat == NoticeCategory::Nudge,
            });
        }
    }
    n.with(toast, sound, own)
}

impl State {
    /// The notifier's context from the live session (Dart
    /// `Notifier.context` + `notifier.session`).
    pub(crate) fn notice_context(&self) -> NoticeContext {
        let (self_presence, alone, playing) = match &self.sync {
            Some(side) => {
                let own = side.coord.own_member_id().to_owned();
                let presence = side.coord.last_state().and_then(|state| {
                    state
                        .members
                        .iter()
                        .find(|m| m.id == own && !own.is_empty())
                        .map(|me| me.presence_parsed())
                });
                (
                    presence,
                    side.coord.is_alone(),
                    side.coord.transport() == Some("playing"),
                )
            }
            None => (None, false, false),
        };
        NoticeContext {
            self_presence,
            alone,
            window: self.window_activity,
            playing,
            chat_popups: self.settings.chat_popups,
            people: self.settings.notify_people,
            chat_open: self.chat_open,
        }
    }

    /// One event through the policy: toast, sound, and (in the
    /// background) a paced system notification. Returns true when
    /// a toast or flying line went up.
    pub(crate) fn handle_notice(&mut self, event: &NoticeEvent, now: f64) -> bool {
        let self_id = self
            .sync
            .as_ref()
            .map(|side| side.coord.own_member_id().to_owned())
            .unwrap_or_default();
        let ctx = self.notice_context();
        let n = notice_for(event, &ctx, &self_id);
        let mut showed = false;
        if let Some(text) = &n.toast {
            let life = n.life_secs.unwrap_or(5.0);
            if !self.fly_notice(&n, event, text, now) {
                self.toasts.show_notice(
                    text.clone(),
                    n.actor.clone(),
                    n.actor_id.clone(),
                    n.chat,
                    n.thumb.clone(),
                    life,
                    now,
                );
            }
            showed = true;
        }
        if let Some(kind) = n.sound {
            self.play_sfx(kind);
        }
        if n.attention {
            crate::platform::attention::request(ctx.window);
        }
        if let Some(note) = n.system.clone() {
            if let Some(send) = self.system_pacer.add(note, now) {
                self.post_system_note(send);
            }
        }
        showed
    }

    /// Post one system notification through rune-notify (Dart
    /// `DesktopNotifications.show`): same-tag notes replace.
    /// Test builds record only (diag line) — never post for real.
    pub(crate) fn post_system_note(&mut self, note: SystemNote) {
        self.diag(&format!("system notification: {} — {}", note.title, note.body.replace('\n', " / ")));
        #[cfg(not(test))]
        {
            let id = if note.tag.is_empty() {
                let seq = self.system_seq;
                self.system_seq += 1;
                format!("starsync-{seq}")
            } else {
                format!("starsync-{}", note.tag)
            };
            let mut notification = rune_notify::Notification::new(id, note.title.clone()).body(note.body.clone());
            if note.payload_chat {
                notification = notification.info("payload", "chat");
            }
            if note.urgent {
                notification = notification.urgency(rune_notify::Urgency::TimeSensitive);
            }
            let _ = rune_notify::post(&notification);
        }
        #[cfg(test)]
        {
            let _ = &note;
        }
    }

    /// Pacer + window-foreground drop (Dart `Notifier.window`
    /// setter): back in front, waiting notes drop (their toasts
    /// show it); a burst whose gap ended goes out merged.
    pub(crate) fn poll_system_notes(&mut self, now: f64) -> bool {
        let background = self.window_activity.background();
        if self.window_was_background && !background {
            self.system_pacer.drop_waiting();
        }
        self.window_was_background = background;
        match self.system_pacer.poll(now) {
            Some(send) => {
                self.post_system_note(send);
                true
            }
            None => false,
        }
    }

    /// A clicked system notification (landed off-thread): bring
    /// the window up; a chat payload opens the chat (Dart
    /// `Notifier._clicked` → focusWindow (+ chat)).
    pub(crate) fn poll_notification_clicks(&mut self, tx: &mut rune::Tx) -> bool {
        let (pending, activation) = {
            let mut slot = NOTIFICATION_CLICK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *slot, (0, None))
        };
        if pending == 0 {
            return false;
        }
        self.diag("system notification clicked");
        // Linux: present with the notification server's activation token
        // (Wayland can't take focus without one); without a handle (tests,
        // headless) this falls back to `Tx::focus_window`.
        crate::platform::window::present_window(activation.as_deref().unwrap_or(""), tx);
        if pending == 2 && self.sync.is_some() && !self.chat_open {
            self.chat_open = true;
        }
        true
    }

    /// Status detectors feeding the notifier from each poll (Dart
    /// `_toastMemberErrors` once per new error, and `StatusWatch`'s
    /// held→playing PlaybackStarted once per media). Runs only in
    /// a session; cost is a members scan per poll (rooms are small).
    pub(crate) fn poll_notice_detectors(&mut self, now: f64) -> bool {
        let Some(side) = &self.sync else { return false };
        let Some(state) = side.coord.room_snapshot() else {
            return false;
        };
        let own = side.coord.own_member_id().to_owned();
        let mut events: Vec<NoticeEvent> = Vec::new();
        // MemberCantPlay once per new (member, error).
        let mut errors: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for m in &state.members {
            if let Some(error) = m.error.as_deref().filter(|e| !e.is_empty()) {
                errors.insert(m.id.clone(), error.to_owned());
                if m.id != own && self.notice_member_errors.get(&m.id).map(String::as_str) != Some(error) {
                    events.push(NoticeEvent::MemberCantPlay {
                        name: m.name.clone(),
                        error: error.to_owned(),
                    });
                }
            }
        }
        self.notice_member_errors = errors;
        // PlaybackStarted: held seen, then playing, once per media.
        if state.media.is_some() {
            if state.transport == "held" && !self.notice_seen_held.contains(&state.media_id) {
                self.notice_seen_held.push(state.media_id);
            }
            if state.transport == "playing"
                && self.notice_seen_held.contains(&state.media_id)
                && !self.notice_started.contains(&state.media_id)
            {
                self.notice_started.push(state.media_id);
                let title = self
                    .now_playing()
                    .map(|np| {
                        [Some(np.title.as_str()), np.episode.as_deref()]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(" · ")
                    })
                    .unwrap_or_default();
                events.push(NoticeEvent::PlaybackStarted(title));
            }
        }
        let mut changed = self.detect_seek(&state, &own, now);
        for event in &events {
            changed |= self.handle_notice(event, now);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::{ChatPopups, Presence};

    fn ctx() -> NoticeContext {
        NoticeContext {
            self_presence: Some(Presence::In),
            alone: false,
            window: WindowActivity::Focused,
            playing: false,
            chat_popups: ChatPopups::All,
            people: false,
            chat_open: false,
        }
    }

    fn feed(action: &str, actor: &str) -> NoticeEvent {
        NoticeEvent::Feed {
            feed: FeedMessage {
                actor: actor.to_owned(),
                actor_id: Some("m2".to_owned()),
                action: action.to_owned(),
                ..FeedMessage::default()
            },
            queue_thumb: String::new(),
        }
    }

    fn feed_full(action: &str, actor_id: &str, target_id: &str, reason: &str, target: &str) -> NoticeEvent {
        NoticeEvent::Feed {
            feed: FeedMessage {
                actor: "Bob".to_owned(),
                actor_id: Some(actor_id.to_owned()),
                target_id: Some(target_id.to_owned()),
                target: Some(target.to_owned()),
                reason: reason.to_owned(),
                action: action.to_owned(),
                ..FeedMessage::default()
            },
            queue_thumb: "thumb1".to_owned(),
        }
    }

    const ME: &str = "m1";

    fn bg_ctx() -> NoticeContext {
        NoticeContext { window: WindowActivity::Unfocused, ..ctx() }
    }

    fn chat_event(from_id: &str, from: &str, text: &str) -> NoticeEvent {
        NoticeEvent::Chat(starsync_core::ChatNotice {
            text: text.to_owned(),
            from: from.to_owned(),
            from_id: from_id.to_owned(),
            ..Default::default()
        })
    }

    #[test]
    fn system_notes_gate_on_background_category_and_prefs() {
        // Background chat from Bob: system note, actor as title,
        // body stripped of the "Bob: " prefix, chat payload.
        let n = notice_for(&chat_event("m2", "Bob", "hi there"), &bg_ctx(), ME);
        let note = n.system.expect("background chat goes out as a system note");
        assert_eq!(note.title, "Bob");
        assert_eq!(note.body, "hi there");
        assert_eq!(note.line, "Bob: hi there");
        assert!(note.payload_chat);
        assert_eq!(note.tag, "");
        assert!(!note.urgent);
        // Focused window: no system note.
        let n = notice_for(&chat_event("m2", "Bob", "hi"), &ctx(), ME);
        assert!(n.system.is_none(), "focused: toast only");
        // Own chat never goes out (Dart `!own`).
        let n = notice_for(&chat_event(ME, "Me", "hi"), &bg_ctx(), ME);
        assert!(n.system.is_none(), "own chat stays in-app");
        // People (join) in background: only with the people pref.
        let n = notice_for(&feed("join", "Bob"), &bg_ctx(), ME);
        assert!(n.system.is_none(), "joins need the people pref (notifyPeople off)");
        let mut people_ctx = bg_ctx();
        people_ctx.people = true;
        let n = notice_for(&feed("join", "Bob"), &people_ctx, ME);
        let note = n.system.expect("join goes out when notifyPeople is on");
        assert_eq!(note.tag, "people");
        assert_eq!(note.title, "Bob");
        assert_eq!(note.body, "joined");
        // Nudge: urgent (TimeSensitive at the sink).
        let n = notice_for(&NoticeEvent::Nudged("Bob".to_owned()), &bg_ctx(), ME);
        let note = n.system.expect("background nudge goes out");
        assert!(note.urgent, "nudge is time-sensitive");
        assert_eq!(note.tag, "nudge");
    }

    #[test]
    fn system_note_pacer_spaces_and_merges() {
        let note = |title: &str, body: &str, tag: &str| SystemNote {
            title: title.to_owned(),
            body: body.to_owned(),
            tag: tag.to_owned(),
            payload_chat: false,
            line: format!("{title}: {body}"),
            urgent: false,
        };
        let mut pacer = SystemNotePacer::default();
        // First after a quiet spell: immediate.
        let sent = pacer.add(note("Bob", "one", ""), 0.0).expect("first goes at once");
        assert_eq!(sent.body, "one");
        // Within the gap: waits; poll before the gap ends: nothing.
        assert!(pacer.add(note("Bob", "two", ""), 1.0).is_none());
        assert!(pacer.add(note("Cid", "three", ""), 2.0).is_none());
        assert!(pacer.poll(3.9).is_none());
        // Gap ended: merged under "Starsync" (titles differ), lines
        // are the whole notices.
        let merged = pacer.poll(4.0).expect("burst goes out merged");
        assert_eq!(merged.title, "Starsync");
        assert_eq!(merged.body, "Bob: two\nCid: three");
        // Same tag replaces a waiting note.
        let mut p2 = SystemNotePacer::default();
        assert!(p2.add(note("Bob", "a", "people"), 10.0).is_some());
        assert!(p2.add(note("Bob", "b", "people"), 11.0).is_none());
        assert!(p2.add(note("Bob", "c ✓", "people"), 12.0).is_none());
        assert_eq!(p2.waiting_count(), 1, "same-tag note replaced");
        let merged = p2.poll(14.0).expect("replacement goes out");
        assert_eq!(merged.body, "c ✓");
        // Merge caps lines at five (last says +N more).
        let many: Vec<SystemNote> = (0..7).map(|i| note("Bob", &format!("m{i}"), "")).collect();
        let merged = SystemNote::merge(&many);
        assert_eq!(merged.title, "Bob");
        assert_eq!(merged.body, "m0\nm1\nm2\nm3\n+3 more");
    }

    #[test]
    fn plain_feed_mapping_toasts_and_sounds() {
        let c = ctx();
        let cases: Vec<(NoticeEvent, Option<&str>, Option<&str>)> = vec![
            (feed("join", "Bob"), Some("Bob joined"), Some("join")),
            (feed("leave", "Bob"), Some("Bob left"), Some("leave")),
            (feed("gone", "Bob"), Some("Bob lost connection"), None),
            (feed("return", "Bob"), Some("Bob is back"), None),
            (feed("swap", "Bob"), Some("Bob changed media"), Some("swap")),
            (feed("brb", "Bob"), None, Some("unready")),
            (feed("back", "Bob"), None, Some("ready")),
            (feed("continue", "Bob"), None, Some("forceReady")),
            (feed("queue-remove", "Bob"), None, None),
            (feed("fetch-fail", "Bob"), None, None),
            (feed("play", "Bob"), None, None),
            (feed("pause", "Bob"), None, None),
            (feed("resume", "Bob"), None, None),
            (feed("seek", "Bob"), None, None),
            (feed("finished", "Bob"), None, None),
            (feed("in", "Bob"), None, None),
            (feed("rename", "Bob"), None, None),
            (feed("advance-cancel", "Bob"), None, None),
            (feed("whatever-next", "Bob"), None, None),
        ];
        for (event, toast, sound) in cases {
            let n = notice_for(&event, &c, ME);
            assert_eq!(n.toast.as_deref(), toast, "{event:?}");
            assert_eq!(n.sound, sound, "{event:?}");
            assert!(n.log.is_some(), "every feed line is logged: {event:?}");
        }
        // queue-add / queue-skip carry the target (and skip reason).
        let n = notice_for(&feed_full("queue-add", "m2", "", "", "Ep 07"), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Bob added Ep 07 to Up next"));
        assert_eq!(n.thumb, "thumb1");
        let n = notice_for(&feed_full("queue-skip", "m2", "", "gone", "Ep 07"), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Skipped Ep 07: gone"));
        let n = notice_for(&feed_full("queue-skip", "m2", "", "", ""), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Skipped an item"));
        // swap restore: news, no sound.
        let n = notice_for(&feed_full("swap", "m2", "", "restore", ""), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Bob put back what was playing"));
        assert_eq!(n.sound, None);
    }

    #[test]
    fn returned_missed_count_uses_the_video_clock() {
        let mut event = feed("return", "Bob");
        if let NoticeEvent::Feed { feed, .. } = &mut event {
            feed.missed = Some(754);
        }
        let n = notice_for(&event, &ctx(), ME);
        assert_eq!(n.toast.as_deref(), Some("Bob is back (missed 12:34)"));
    }

    #[test]
    fn at_you_and_auto_self_wording() {
        let c = ctx();
        // Set out by someone else: toast + kick.
        let n = notice_for(&feed_full("out", "m2", "m1", "", ""), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Bob set you out"));
        assert_eq!(n.sound, Some("kick"));
        assert_eq!(n.category, NoticeCategory::SelfKind);
        // Generic out (someone else): log only.
        let n = notice_for(&feed_full("out", "m2", "m3", "", ""), &c, ME);
        assert_eq!(n.toast, None);
        assert_eq!(n.sound, None);
        // Auto-self AFK / minimised-out: the bring-back hints + warn.
        let n = notice_for(&feed_full("afk", "m1", "", "", ""), &c, ME);
        assert_eq!(
            n.toast.as_deref(),
            Some("You're AFK; any key or the mouse brings you back")
        );
        assert_eq!(n.sound, Some("warn"));
        let n = notice_for(&feed_full("out", "m1", "", "minimised", ""), &c, ME);
        assert_eq!(
            n.toast.as_deref(),
            Some("You're out (minimised); Space brings you back")
        );
        // BRB set on you / continued without you.
        let n = notice_for(&feed_full("brb", "m2", "m1", "", ""), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Bob is waiting for you; Space when you're back"));
        assert_eq!(n.sound, Some("kick"));
        let n = notice_for(&feed_full("continue", "m2", "m1", "", ""), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Bob went on without you"));
        assert_eq!(n.sound, Some("kick"));
    }

    #[test]
    fn own_actions_are_quiet_except_own_chat_toast() {
        let c = ctx();
        // Own join / queue-add: logged, no pop-up or sound.
        let n = notice_for(&feed_full("join", "m1", "", "", ""), &c, ME);
        assert_eq!((n.toast.as_deref(), n.sound), (None, None));
        assert!(n.log.is_some());
        let n = notice_for(&feed_full("queue-add", "m1", "", "", "Ep"), &c, ME);
        assert_eq!((n.toast.as_deref(), n.sound), (None, None));
        // Own chat: pops up silently.
        let chat = NoticeEvent::Chat(ChatNotice {
            text: "mine".to_owned(),
            from: "Me".to_owned(),
            from_id: "m1".to_owned(),
            ..ChatNotice::default()
        });
        let n = notice_for(&chat, &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Me: mine"));
        assert_eq!(n.sound, None);
    }

    #[test]
    fn alone_suppresses_social_but_not_app() {
        let mut c = ctx();
        c.alone = true;
        let n = notice_for(&feed("join", "Bob"), &c, ME);
        assert_eq!((n.toast.as_deref(), n.sound), (None, None));
        let n = notice_for(&NoticeEvent::ActionFailed("nope".to_owned()), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("nope"));
        // Up next is not social (Dart `social`): still shows alone.
        let n = notice_for(&feed_full("queue-add", "m2", "", "", "Ep"), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Bob added Ep to Up next"));
    }

    #[test]
    fn away_only_what_reaches_you() {
        let mut c = ctx();
        c.self_presence = Some(Presence::Out);
        // People blocked unless chosen.
        assert_eq!(notice_for(&feed("join", "Bob"), &c, ME).toast, None);
        c.people = true;
        assert_eq!(notice_for(&feed("join", "Bob"), &c, ME).toast.as_deref(), Some("Bob joined"));
        c.people = false;
        // Party (BRB of another) fully quiet while away.
        let n = notice_for(&feed("brb", "Bob"), &c, ME);
        assert_eq!((n.toast.as_deref(), n.sound), (None, None));
        // Chat (All popups) and Up next reach.
        let n = notice_for(&feed_full("queue-add", "m2", "", "", "Ep"), &c, ME);
        assert!(n.toast.is_some());
    }

    #[test]
    fn starting_now_only_when_you_cannot_see_it() {
        let c = ctx();
        let ev = NoticeEvent::PlaybackStarted("Ep 06".to_owned());
        assert_eq!(notice_for(&ev, &c, ME).toast, None, "focused and watching: no pop-up");
        let mut bg = ctx();
        bg.window = WindowActivity::Unfocused;
        assert_eq!(
            notice_for(&ev, &bg, ME).toast.as_deref(),
            Some("Starting now: Ep 06")
        );
        let mut away = ctx();
        away.self_presence = Some(Presence::Afk);
        assert!(notice_for(&ev, &away, ME).toast.is_some());
        let empty = NoticeEvent::PlaybackStarted(String::new());
        assert_eq!(notice_for(&empty, &bg, ME).toast.as_deref(), Some("Starting now"));
    }

    #[test]
    fn chat_popups_follow_mode_and_the_open_panel() {
        let chat = NoticeEvent::Chat(ChatNotice {
            text: "hi".to_owned(),
            from: "Bob".to_owned(),
            from_id: "m2".to_owned(),
            ..ChatNotice::default()
        });
        // Paused-only while playing: no toast, sound remains.
        let mut c = ctx();
        c.chat_popups = ChatPopups::Paused;
        c.playing = true;
        let n = notice_for(&chat, &c, ME);
        assert_eq!((n.toast.as_deref(), n.sound), (None, Some("chat")));
        c.playing = false;
        assert_eq!(notice_for(&chat, &c, ME).toast.as_deref(), Some("Bob: hi"));
        // Off: never pops up.
        let mut c = ctx();
        c.chat_popups = ChatPopups::Off;
        assert_eq!(notice_for(&chat, &c, ME).toast, None);
        // Panel open and focused: read there. Backgrounded: pops up.
        let mut c = ctx();
        c.chat_open = true;
        assert_eq!(notice_for(&chat, &c, ME).toast, None);
        c.window = WindowActivity::Minimised;
        assert_eq!(notice_for(&chat, &c, ME).toast.as_deref(), Some("Bob: hi"));
    }

    #[test]
    fn replayed_feed_is_log_only() {
        let mut event = feed("join", "Bob");
        if let NoticeEvent::Feed { feed, .. } = &mut event {
            feed.replayed = true;
        }
        let n = notice_for(&event, &ctx(), ME);
        assert_eq!((n.toast.as_deref(), n.sound), (None, None));
        assert!(n.log.is_some());
        assert_eq!(n.category, NoticeCategory::People);
    }

    #[test]
    fn notices_carry_the_actors_id_for_the_toast_avatar() {
        let c = ctx();
        // Feed and chat notices name their member id; the toast view
        // resolves the sender's picture by it before falling back to
        // the display name.
        let n = notice_for(&feed("join", "Bob"), &c, ME);
        assert_eq!(n.actor.as_deref(), Some("Bob"));
        assert_eq!(n.actor_id, "m2");
        let n = notice_for(&chat_event("m2", "Bob", "hi"), &c, ME);
        assert_eq!(n.actor_id, "m2");
        // A toast with no actor carries no id either (queue-skip
        // names nobody) — the with() normalization.
        let n = notice_for(&feed_full("queue-skip", "m2", "", "gone", "Ep 07"), &c, ME);
        assert!(n.toast.is_some() && n.actor.is_none() && n.actor_id.is_empty());
        // Name-only notices (nudge, member errors) keep the name;
        // the avatar then resolves by name.
        let n = notice_for(&NoticeEvent::Nudged("Bob".to_owned()), &c, ME);
        assert_eq!(n.actor.as_deref(), Some("Bob"));
        assert!(n.actor_id.is_empty());
    }

    #[test]
    fn nudge_and_problem_and_refused_wording() {
        let c = ctx();
        let n = notice_for(&NoticeEvent::Nudged("Bob".to_owned()), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Bob nudged you"));
        assert_eq!(n.sound, Some("nudge"));
        assert!(n.attention);
        assert!(
            crate::platform::attention::should_request(WindowActivity::Focused) == false
                && crate::platform::attention::should_request(WindowActivity::Unfocused)
                && crate::platform::attention::should_request(WindowActivity::Minimised),
            "attention is a background-only request like the Dart runner"
        );
        assert!(!notice_for(&NoticeEvent::PlaybackStarted("Ep".to_owned()), &c, ME).attention);
        let n = notice_for(&NoticeEvent::Nudged(String::new()), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Someone nudged you"));
        let n = notice_for(
            &NoticeEvent::MemberCantPlay {
                name: "Bob".to_owned(),
                error: "Not allowed (403)".to_owned(),
            },
            &c,
            ME,
        );
        assert_eq!(n.toast.as_deref(), Some("Bob can't play this: Not allowed (403)"));
        let n = notice_for(&NoticeEvent::ServerRefused("Up next is full".to_owned()), &c, ME);
        assert_eq!(n.toast.as_deref(), Some("Up next is full"));
    }
}
