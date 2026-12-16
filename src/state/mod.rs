//! The app model: the mpv session slot, the local player counters and
//! the live sync side. `view/` builds trees from this; handlers call
//! the methods here (and the coordinator's) instead of growing logic
//! in builders.

use std::sync::Arc;

use mpv_session::Session;
use rune::{TextEdit, Waker};
use starsync_core::{ClientMsg, InviteLink};

use crate::sync::coordinator::Coordinator;
use crate::sync::link::Link;
use crate::sync::{ConnIntent, Connection, ConnectParams, IdentityStore};

pub(crate) mod settings;
pub(crate) use settings::ConnectSettings;

/// The live connection side: transport + state machine + coordinator.
/// Created in `setup` when auto-join env/argv say so (see `sync_target`
/// in `main.rs`), or by the home screen's Connect action. The link is
/// a trait object so tests can inject a fake (`FakeLink`,
/// `RecordingLink`): `Link` is object-safe (all methods take
/// `&mut self`/`&self`), and neither the runtime nor the poll loop
/// asks for `Send` on the state, so no extra bound is needed.
pub(crate) struct SyncSide {
    pub(crate) link: Box<dyn Link>,
    pub(crate) conn: Connection,
    pub(crate) coord: Coordinator,
    pub(crate) waker: Waker,
    pub(crate) audio: bool,
}

pub(crate) struct State {
    pub(crate) session: Option<Session>,
    pub(crate) paused: bool,
    pub(crate) volume: f64,
    pub(crate) muted: bool,
    pub(crate) rate: f64,
    pub(crate) position: f64,
    pub(crate) duration: f64,
    pub(crate) buffered: f64,
    pub(crate) hwdec: String,
    pub(crate) hwdec_seen: String,
    pub(crate) ao: String,
    pub(crate) modifier: Option<u64>,
    pub(crate) error: Option<String>,
    pub(crate) status: String,
    pub(crate) video_size: (f32, f32),
    pub(crate) last_sample: f64,
    pub(crate) sync: Option<SyncSide>,
    /// Chat lines accumulated for the next slice's panel (the buffer
    /// itself lives in the coordinator).
    pub(crate) chat_count: usize,
    // -- home / connect screen --------------------------------------
    /// Waker from `setup`, kept for dialling a `WsLink` from a handler.
    pub(crate) waker: Option<Waker>,
    /// Whether sessions opened from here may open audio (headless
    /// tooling forces silent; set in `setup`).
    pub(crate) audio_flag: bool,
    /// The identity handed to the next `Connection` (taken on connect,
    /// returned on leave so `seq` keeps rising across connects).
    pub(crate) identity: Option<IdentityStore>,
    /// Test seam: the link the next connect uses instead of a `WsLink`.
    pub(crate) inject_link: Option<Box<dyn Link>>,
    pub(crate) settings: ConnectSettings,
    pub(crate) home_address: TextEdit,
    pub(crate) home_password: TextEdit,
    pub(crate) home_name: TextEdit,
    /// A cold-start invite link awaiting the user's Join/Not now.
    pub(crate) offer: Option<InviteLink>,
    /// Outbound frames queued by handlers, flushed by `poll`.
    pub(crate) pending_out: Vec<ClientMsg>,
    /// A clip opened with no sync side (the spike's local-file mode)
    /// shows the session screen instead of home.
    pub(crate) local_clip_mode: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            session: None,
            paused: false,
            volume: 100.0,
            muted: false,
            rate: 1.0,
            position: 0.0,
            duration: 0.0,
            buffered: 0.0,
            hwdec: String::new(),
            hwdec_seen: String::new(),
            ao: String::new(),
            modifier: None,
            error: None,
            status: "0.0 / 0.0s · buffered 0.0s · hwdec: -".to_owned(),
            video_size: (880.0, 480.0),
            last_sample: 0.0,
            sync: None,
            chat_count: 0,
            waker: None,
            audio_flag: true,
            identity: None,
            inject_link: None,
            settings: ConnectSettings::ephemeral(),
            home_address: TextEdit::new(""),
            home_password: TextEdit::new(""),
            home_name: TextEdit::new(""),
            offer: None,
            pending_out: Vec::new(),
            local_clip_mode: false,
        }
    }
}

/// `host:port` as typed (IPv6 in brackets); a bare host means the
/// invite-link default port. `None` for an empty/unusable address.
pub(crate) fn parse_address(text: &str) -> Option<(String, u16)> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = text.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        if host.is_empty() {
            return None;
        }
        let after = &rest[close + 1..];
        if after.is_empty() {
            return Some((host.to_owned(), starsync_core::invite::DEFAULT_INVITE_PORT));
        }
        let port: u16 = after.strip_prefix(':')?.trim().parse().ok()?;
        if port == 0 {
            return None;
        }
        return Some((host.to_owned(), port));
    }
    match text.rsplit_once(':') {
        Some((host, port)) if !host.trim().is_empty() => {
            if let Ok(port) = port.trim().parse::<u16>() {
                if port == 0 {
                    return None;
                }
                return Some((host.trim().to_owned(), port));
            }
            Some((text.to_owned(), starsync_core::invite::DEFAULT_INVITE_PORT))
        }
        _ => Some((text.to_owned(), starsync_core::invite::DEFAULT_INVITE_PORT)),
    }
}

impl State {
    /// The session screen shows while online (or reconnecting after
    /// having been online) and in local-clip mode; home shows while
    /// closed/connecting/refused so retry/cancel stay reachable.
    pub(crate) fn in_session(&self) -> bool {
        if self.local_clip_mode && self.sync.is_none() {
            return true;
        }
        match &self.sync {
            Some(side) => side.conn.state().online() || side.conn.state().retrying(),
            None => false,
        }
    }

    /// Queue outbound frames from a handler; `poll` flushes them.
    pub(crate) fn send_msgs(&mut self, msgs: Vec<ClientMsg>) {
        self.pending_out.extend(msgs);
    }

    /// Prefill the home fields from the persisted last-used values.
    pub(crate) fn prefill_from_settings(&mut self) {
        self.home_name = TextEdit::new(&self.settings.name.clone());
        self.home_address = TextEdit::new(&self.settings.address.clone());
        self.home_password = TextEdit::new(&self.settings.password.clone());
    }

    /// Start connecting with an explicit link (production handlers
    /// build a `WsLink` and route here via `connect_from_home`).
    pub(crate) fn begin_connect_with(
        &mut self,
        params: ConnectParams,
        link: Box<dyn Link>,
        waker: Waker,
    ) {
        let identity = self
            .identity
            .take()
            .unwrap_or_else(IdentityStore::ephemeral);
        let audio = self.audio_flag;
        let mut side = SyncSide {
            link,
            conn: Connection::new(params, identity),
            coord: Coordinator::new(),
            waker,
            audio,
        };
        let now = crate::sync::now_ms();
        for intent in side.conn.begin(now) {
            apply_conn_intent(&mut side, intent);
        }
        self.sync = Some(side);
        self.offer = None;
        refresh_status(self);
    }

    /// The home Connect button: parse the fields, persist them as
    /// last-used + newest recent, and dial. No usable address: the
    /// status line stays as it is (nothing dials).
    pub(crate) fn connect_from_home(&mut self) {
        let Some((host, port)) = parse_address(&self.home_address.text) else {
            return;
        };
        let name = self.home_name.text.trim();
        let name = if name.is_empty() {
            "Rune".to_owned()
        } else {
            name.to_owned()
        };
        let address = self.home_address.text.trim().to_owned();
        let password = self.home_password.text.clone();
        self.settings.record(&name, &address, &password);
        let params = ConnectParams {
            host,
            port,
            secret: password,
            name,
        };
        let waker = self
            .waker
            .clone()
            .unwrap_or_else(|| Arc::new(|| {}) as Waker);
        let link: Box<dyn Link> = match self.inject_link.take() {
            Some(link) => link,
            None => Box::new(crate::sync::link::WsLink::new(waker.clone())),
        };
        self.begin_connect_with(params, link, waker);
    }

    /// "Retry" after a refusal: the connection schedules its next
    /// attempt (Dart `retry`); `poll`/`tick` dials when it comes due.
    pub(crate) fn retry_connect(&mut self) {
        if let Some(side) = &mut self.sync {
            let now = crate::sync::now_ms();
            for intent in side.conn.retry(now) {
                apply_conn_intent(side, intent);
            }
        }
        refresh_status(self);
    }

    /// Cancel while connecting: drop the socket and the sync side,
    /// back to a clean home form (fields keep what was typed).
    pub(crate) fn cancel_connect(&mut self) {
        if let Some(mut side) = self.sync.take() {
            for intent in side.conn.cancel() {
                apply_conn_intent(&mut side, intent);
            }
            self.identity = Some(side.conn.identity().clone());
        }
        refresh_status(self);
    }

    /// Leave the session: `bye` goes out now, the socket drops, the
    /// home fields come back prefilled with where we were.
    pub(crate) fn leave_session(&mut self) {
        let Some(mut side) = self.sync.take() else {
            self.local_clip_mode = false;
            return;
        };
        for msg in side.coord.leave() {
            side.link.send(&msg);
        }
        for intent in side.conn.cancel() {
            apply_conn_intent(&mut side, intent);
        }
        self.identity = Some(side.conn.identity().clone());
        if let Some(params) = side.conn.params() {
            let address = if params.host.contains(':') {
                format!("[{}]:{}", params.host, params.port)
            } else {
                format!("{}:{}", params.host, params.port)
            };
            self.home_address = TextEdit::new(&address);
            self.home_password = TextEdit::new(&params.secret);
            self.home_name = TextEdit::new(&params.name);
        }
        self.pending_out.clear();
        self.chat_count = 0;
        self.local_clip_mode = false;
        refresh_status(self);
    }

    /// A cold-start invite link arrived: show the offer card (the
    /// fields are only prefilled on Join).
    pub(crate) fn offer_invite(&mut self, link: InviteLink) {
        self.offer = Some(link);
    }

    /// Join from the offer card: prefill address/password from the
    /// link (the typed name stays), then connect.
    pub(crate) fn join_offer(&mut self) {
        let Some(link) = self.offer.take() else {
            return;
        };
        self.home_address = TextEdit::new(&link.address());
        self.home_password = TextEdit::new(link.password.as_deref().unwrap_or(""));
        self.connect_from_home();
    }

    pub(crate) fn dismiss_offer(&mut self) {
        self.offer = None;
    }

    /// A recent row was picked: fill the form from it.
    pub(crate) fn apply_recent(&mut self, index: usize) {
        let Some(recent) = self.settings.recents.get(index).cloned() else {
            return;
        };
        self.home_name = TextEdit::new(&recent.name);
        self.home_address = TextEdit::new(&recent.address);
        self.home_password = TextEdit::new(&recent.password);
    }

    /// Plain-words status for the home screen: connection state (plus
    /// the last non-terminal error), never the password.
    pub(crate) fn connect_status_text(&self) -> String {
        match &self.sync {
            None => "not connected".to_owned(),
            Some(side) => match side.conn.last_error() {
                Some(error) if !error.is_empty() => {
                    format!("{} · {error}", side.conn.state().label())
                }
                _ => side.conn.state().label(),
            },
        }
    }
}

/// Apply one `Connection` intent to a side's link.
pub(crate) fn apply_conn_intent(side: &mut SyncSide, intent: ConnIntent) {
    match intent {
        ConnIntent::Dial(msg) => {
            if let Some(params) = side.conn.params() {
                side.link.connect(&params.host.clone(), params.port, &msg);
            }
        }
        ConnIntent::Drop => side.link.disconnect(),
    }
}

/// The connection segment appended to the status line: state, member
/// count, media name, who the group waits for, the pending-media note.
pub(crate) fn sync_status_text(s: &State) -> Option<String> {
    let side = s.sync.as_ref()?;
    let mut parts = vec![side.conn.state().label()];
    if side.conn.state().online() {
        let count = side.coord.member_count();
        parts.push(format!("{count} member{}", if count == 1 { "" } else { "s" }));
        if let Some(name) = side.coord.media_name() {
            parts.push(name.to_owned());
        }
        let waiting = side.coord.waiting_names();
        if !waiting.is_empty() {
            parts.push(format!("waiting for {}", waiting.join(", ")));
        }
    }
    if let Some(note) = side.coord.pending_media_note() {
        parts.push(note.to_owned());
    }
    Some(parts.join(" · "))
}

pub(crate) fn status_text(s: &State) -> String {
    if let Some(error) = &s.error {
        return format!("error: {error}");
    }
    let hwdec = if s.hwdec.is_empty() {
        "-"
    } else {
        s.hwdec.as_str()
    };
    let ao = if s.ao.is_empty() { "-" } else { s.ao.as_str() };
    let modifier = match s.modifier {
        Some(modifier) => format!(" · mod {modifier:#x}"),
        None => String::new(),
    };
    let base = format!(
        "{:.1} / {:.1}s · buffered {:.1}s · hwdec: {} · ao: {} · {}{}",
        s.position,
        s.duration,
        s.buffered,
        hwdec,
        ao,
        if s.paused { "paused" } else { "playing" },
        modifier
    );
    match sync_status_text(s) {
        Some(segment) => format!("{base} · {segment}"),
        None => base,
    }
}

pub(crate) fn refresh_status(s: &mut State) -> bool {
    let text = status_text(s);
    if text != s.status {
        s.status = text;
        true
    } else {
        false
    }
}

pub(crate) fn toggle_play(s: &mut State) {
    s.paused = !s.paused;
    if let Some(session) = &mut s.session {
        if s.paused {
            session.pause();
        } else {
            session.play();
        }
    }
}

pub(crate) fn seek_by(s: &mut State, delta: f64) {
    s.position = (s.position + delta).max(0.0);
    if let Some(session) = &s.session {
        session.seek(s.position);
    }
    refresh_status(s);
}

pub(crate) fn adjust_volume(s: &mut State, delta: f64) {
    s.volume = (s.volume + delta).clamp(0.0, 150.0);
    if let Some(session) = &mut s.session {
        session.set_volume(s.volume);
    }
}

pub(crate) fn toggle_mute(s: &mut State) {
    s.muted = !s.muted;
    if let Some(session) = &mut s.session {
        session.set_muted(s.muted);
    }
}
