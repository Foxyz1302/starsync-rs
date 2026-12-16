//! The app model: the mpv session slot, the local player counters and
//! the live sync side. `view/` builds trees from this; handlers call
//! the methods here (and the coordinator's) instead of growing logic
//! in builders.

use mpv_session::Session;
use rune::Waker;

use crate::sync::coordinator::Coordinator;
use crate::sync::link::Link;
use crate::sync::Connection;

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
        }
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
