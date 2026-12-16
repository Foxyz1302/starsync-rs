//! Starsync (Rune port) — Phase-0 GPU player spike: play one local file
//! or URL through libmpv's exported DMA-BUF backend into a Rune
//! `NativeSurface` (hardware decode + zero CPU pixel copies on the
//! display path), minimal transport chrome. No software fallback: an
//! export/dmabuf failure surfaces in the status line.
//! The clip opens once in `setup` (never in `State::default`, which headless
//! tests construct directly) from the first non-flag argument, else
//! `STARSYNC_TEST_CLIP`, else no session.
//!
//! Wiring only: the model lives in `state/`, the trees in `view/`,
//! connection + coordination in `sync/`.

#![forbid(unsafe_code)]

use std::time::Duration;

mod state;
mod sync;
mod view;

use mpv_session::{Session, SessionOptions, fit_render_size};
use rune::{AppSpec, Tx, Waker};
use starsync_core::InviteLink;

use state::{State, SyncSide, refresh_status};
use sync::coordinator::Coordinator;
use sync::link::WsLink;
#[cfg(test)]
use sync::link::Link as _;
use sync::session_sink::SessionSink;
use sync::{ConnIntent, Connection, ConnectParams, IdentityStore};

/// Rune headless-tooling flags (`--snap`/`--tree`/`--frames`): checked
/// in both process args and Rune's extra args (either may carry them).
fn headless_tooling_requested() -> bool {
    let flags = ["--snap", "--tree", "--frames"];
    std::env::args()
        .chain(rune::extra_args().iter().cloned())
        .any(|arg| {
            flags
                .iter()
                .any(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")))
        })
}

fn no_audio_env() -> bool {
    std::env::var("STARSYNC_NO_AUDIO")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// Audio is for windowed interactive runs only: Rune headless tooling
/// (`--snap`/`--tree`/`--frames`) and `STARSYNC_NO_AUDIO=1` both force
/// a silent session (`ao=null`, device never opened).
fn audio_for_run() -> (bool, bool, bool) {
    let headless = headless_tooling_requested();
    let no_audio = no_audio_env();
    (!headless && !no_audio, headless, no_audio)
}

/// What startup decided, parsed purely from argv + env values (so the
/// invite-offer path is testable without a process): the clip to open,
/// an env auto-join, or an invite-link offer awaiting Join.
pub(crate) struct StartupPlan {
    pub clip: Option<String>,
    pub auto_join: Option<ConnectParams>,
    pub offer: Option<InviteLink>,
}

/// `STARSYNC_SERVER=host:port` (valid only with a port) auto-joins and
/// wins over an argv invite link; otherwise a `starsync://…` argv link
/// becomes an offer, not an auto-join. The secret is `STARSYNC_SECRET`
/// else the link's password; the name `STARSYNC_NAME` else "Rune".
pub(crate) fn startup_plan(
    args: &[String],
    env_server: Option<&str>,
    env_secret: Option<&str>,
    env_name: Option<&str>,
    env_clip: Option<&str>,
) -> StartupPlan {
    let clip = args
        .iter()
        .find(|arg| !arg.is_empty() && !arg.starts_with('-') && !arg.starts_with("starsync://"))
        .cloned()
        .or_else(|| env_clip.filter(|value| !value.is_empty()).map(str::to_owned));
    let link = args.iter().find_map(|arg| InviteLink::parse(arg));
    let from_env = env_server
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| {
            let value = value.trim();
            let (host, port) = value.rsplit_once(':')?;
            let port: u16 = port.trim().parse().ok()?;
            if port == 0 || host.trim().is_empty() {
                return None;
            }
            Some((host.trim().to_owned(), port))
        });
    let secret = env_secret
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| link.as_ref().and_then(|l| l.password.clone()))
        .unwrap_or_default();
    let name = env_name
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("Rune")
        .to_owned();
    match from_env {
        Some((host, port)) => StartupPlan {
            clip,
            auto_join: Some(ConnectParams {
                host,
                port,
                secret,
                name,
            }),
            offer: None,
        },
        None => StartupPlan {
            clip,
            auto_join: None,
            offer: link,
        },
    }
}

fn apply_intents(side: &mut SyncSide, intents: Vec<ConnIntent>) {
    for intent in intents {
        match intent {
            ConnIntent::Dial(msg) => {
                if let Some(params) = side.conn.params() {
                    side.link.connect(&params.host.clone(), params.port, &msg);
                }
            }
            ConnIntent::Drop => side.link.disconnect(),
        }
    }
}

/// Open the startup clip once: first non-flag `extra_args` entry, else
/// `STARSYNC_TEST_CLIP`, else no session (the placeholder shows). Then
/// auto-join a server when the env says so, or show the invite offer
/// when argv carried a `starsync://` link.
fn setup(s: &mut State, waker: Waker) {
    let plan = startup_plan(
        rune::extra_args(),
        std::env::var("STARSYNC_SERVER").ok().as_deref(),
        std::env::var("STARSYNC_SECRET").ok().as_deref(),
        std::env::var("STARSYNC_NAME").ok().as_deref(),
        std::env::var("STARSYNC_TEST_CLIP").ok().as_deref(),
    );
    let (audio, headless, no_audio_env) = audio_for_run();
    s.waker = Some(waker.clone());
    s.audio_flag = audio;
    s.settings = state::ConnectSettings::load_default();
    s.prefill_from_settings();
    s.identity = Some(IdentityStore::load_default());
    if let Some(source) = plan.clip.clone() {
        let target = fit_render_size((1280, 720), None);
        eprintln!(
            "starsync: audio={audio} (headless_tooling={headless}, STARSYNC_NO_AUDIO={no_audio_env})"
        );
        let options = SessionOptions { audio };
        match Session::open_exported(source, Vec::new(), target, waker.clone(), options) {
            Ok(mut session) => {
                session.set_volume(s.volume);
                session.set_muted(s.muted);
                session.set_rate(s.rate);
                if s.paused {
                    session.pause();
                }
                s.session = Some(session);
                s.status = "opening…".to_owned();
            }
            Err(error) => {
                s.error = Some(error);
                refresh_status(s);
            }
        }
        if s.session.is_some() && plan.auto_join.is_none() && plan.offer.is_none() {
            s.local_clip_mode = true;
        }
    }
    if let Some(params) = plan.auto_join.clone() {
        eprintln!("starsync: auto-join {}:{}", params.host, params.port);
        s.begin_connect_with(params, Box::new(WsLink::new(waker.clone())), waker);
    } else if let Some(offer) = plan.offer.clone() {
        eprintln!("starsync: invite offer for {}", offer.address());
        s.offer_invite(offer);
    }
}

/// Per-frame: take new frames, resize the render target to the video area,
/// and sample position/duration/buffered/hwdec at ~4 Hz while session exists.
fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    let mut status_dirty = false;
    if let Some(session) = &mut s.session {
        let scale = tx.scale();
        let target = fit_render_size(
            (
                (s.video_size.0 * scale).round().max(0.0) as u32,
                (s.video_size.1 * scale).round().max(0.0) as u32,
            ),
            None,
        );
        session.set_target(target);
        if session.poll() {
            changed = true;
        }
        // With a live sync side the coordinator's 1 s report carries the
        // player error to the server; don't steal it here.
        if s.sync.is_none() {
            if let Some(error) = session.take_error() {
                s.error = Some(error);
                status_dirty = true;
            }
        }
        s.paused = session.is_paused();
        if s.last_sample <= 0.0 || now - s.last_sample >= 0.25 {
            s.last_sample = now;
            if let Some(position) = session.position() {
                s.position = position;
            }
            if let Some(duration) = session.duration() {
                s.duration = duration;
            }
            s.buffered = session.buffered_secs();
            let hwdec = session.hwdec_current();
            if !hwdec.is_empty() && hwdec != s.hwdec_seen {
                eprintln!("starsync: hwdec-current={hwdec}");
                s.hwdec_seen = hwdec.clone();
            }
            s.hwdec = hwdec;
            s.ao = session.audio_output();
            if let Some((_, modifier, _)) = session.frame_info() {
                s.modifier = Some(modifier);
            }
            status_dirty = true;
        }
        if !s.paused {
            tx.wake_after(Duration::from_millis(250));
        }
    }

    // Sync drain: link events -> connection + coordinator -> sink and
    // back out; then both clocks tick. The session slot is handed to the
    // sink for the drain (no rendering happens concurrently).
    if s.sync.is_some() {
        let now = sync::now_ms();
        let scale = tx.scale();
        let target = (
            (s.video_size.0 * scale).round().max(0.0) as u32,
            (s.video_size.1 * scale).round().max(0.0) as u32,
        );
        let mut session_slot = s.session.take();
        let mut out_msgs: Vec<starsync_core::ClientMsg> = std::mem::take(&mut s.pending_out);
        let drain_changed;
        {
            let side = s.sync.as_mut().expect("checked above");
            let mut sink = SessionSink::new(&mut session_slot, side.waker.clone(), target, side.audio);
            let events = side.link.poll_events();
            drain_changed = !events.is_empty();
            for event in &events {
                let intents = side.conn.on_event(event, now);
                apply_intents(side, intents);
                let msgs = side.coord.on_link_event(event, now, &mut sink);
                out_msgs.extend(msgs);
            }
            let tick_intents = side.conn.tick(now, side.link.is_open());
            let tick_msgs = side.coord.tick(now, &mut sink);
            out_msgs.extend(tick_msgs);
            let opened = sink.take_opened();
            drop(sink);
            if opened {
                if let Some(session) = session_slot.as_mut() {
                    session.set_volume(s.volume);
                    session.set_muted(s.muted);
                    session.set_rate(s.rate);
                }
            }
            apply_intents(side, tick_intents);
            for msg in &out_msgs {
                side.link.send(msg);
            }
            s.chat_count = side.coord.chat_lines().len();
        }
        s.session = session_slot;
        tx.wake_after(Duration::from_millis(250));
        if drain_changed || !out_msgs.is_empty() {
            changed = true;
        }
        let _ = status_dirty;
    }
    if refresh_status(s) {
        changed = true;
    }
    changed
}

fn main() {
    rune::run(AppSpec {
        setup: Some(setup),
        poll: Some(poll),
        ..AppSpec::new("Starsync", (960.0, 600.0), State::default, view::view)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};
    use state::sync_status_text;

    fn runtime() -> Runtime<State> {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(State::default(), view::view, (960.0, 600.0), env);
        rt.frame(0.0);
        rt
    }

    /// The session screen without a server: local-clip mode (no sync).
    fn session_runtime() -> Runtime<State> {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut state = State::default();
        state.local_clip_mode = true;
        let mut rt = Runtime::new(state, view::view, (960.0, 600.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        rt
    }

    /// A `Link` double with a shared handle the test can inspect
    /// after boxing.
    #[derive(Default)]
    struct RecInner {
        connects: Vec<(String, u16, starsync_core::ClientMsg)>,
        sent: Vec<starsync_core::ClientMsg>,
        inbound: std::collections::VecDeque<sync::link::LinkEvent>,
        disconnects: usize,
    }

    #[derive(Clone, Default)]
    struct RecordingLink(std::sync::Arc<std::sync::Mutex<RecInner>>);

    impl RecordingLink {
        fn push(&self, event: sync::link::LinkEvent) {
            self.0.lock().unwrap().inbound.push_back(event);
        }
        fn sent(&self) -> Vec<starsync_core::ClientMsg> {
            self.0.lock().unwrap().sent.clone()
        }
        fn connects(&self) -> Vec<(String, u16, starsync_core::ClientMsg)> {
            self.0.lock().unwrap().connects.clone()
        }
    }

    impl sync::link::Link for RecordingLink {
        fn poll_events(&mut self) -> Vec<sync::link::LinkEvent> {
            self.0.lock().unwrap().inbound.drain(..).collect()
        }
        fn send(&mut self, msg: &starsync_core::ClientMsg) {
            self.0.lock().unwrap().sent.push(msg.clone());
        }
        fn connect(&mut self, host: &str, port: u16, hello: &starsync_core::ClientMsg) {
            self.0
                .lock()
                .unwrap()
                .connects
                .push((host.to_owned(), port, hello.clone()));
        }
        fn disconnect(&mut self) {
            self.0.lock().unwrap().disconnects += 1;
        }
        fn is_open(&self) -> bool {
            true
        }
    }

    fn tap(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is mounted"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
    }

    #[test]
    fn play_toggle_flips_state_without_needing_mpv() {
        let mut rt = session_runtime();
        assert!(!rt.state.paused);
        tap(&mut rt, "play-toggle");
        assert!(rt.state.paused, "first tap pauses");
        tap(&mut rt, "play-toggle");
        assert!(!rt.state.paused, "second tap plays");
    }

    #[test]
    fn status_label_exists_and_view_builds_with_no_session() {
        let rt = session_runtime();
        assert!(rt.state.session.is_none());
        assert!(rt.find("player-status").is_some(), "status label mounted");
        assert!(rt.find("video-area").is_some(), "video area mounted");
        assert!(rt.find("seek-back").is_some());
        assert!(rt.find("seek-forward").is_some());
    }

    #[test]
    fn sync_status_segment_shows_state_members_and_waiting() {
        use starsync_core::{HoldInfo, Member, StateBroadcast, WelcomeMessage};
        use sync::link::FakeLink;

        let mut s = State::default();
        assert!(sync_status_text(&s).is_none(), "no sync side, no segment");

        let waker: rune::Waker = std::sync::Arc::new(|| {});
        let mut side = SyncSide {
            link: Box::new(FakeLink::new()),
            conn: Connection::with_seed(
                ConnectParams {
                    host: "127.0.0.1".to_owned(),
                    port: 18082,
                    secret: "pw".to_owned(),
                    name: "Rune".to_owned(),
                },
                IdentityStore::ephemeral(),
                3,
            ),
            coord: Coordinator::new(),
            waker,
            audio: false,
        };
        side.conn.begin(0);
        s.sync = Some(side);
        let seg = sync_status_text(&s).expect("segment");
        assert_eq!(seg, "connecting");

        // Welcome + a held state: online, members, waiting names.
        let side = s.sync.as_mut().unwrap();
        side.conn.on_event(
            &sync::link::LinkEvent::Frame(starsync_core::ServerMsg::Welcome(
                WelcomeMessage {
                    token: "tok".to_owned(),
                    member_id: "m1".to_owned(),
                    instance: "boot".to_owned(),
                    ..WelcomeMessage::default()
                },
            )),
            10,
        );
        let mut sink = sync::coordinator::FakePlayer::default();
        let mut st = StateBroadcast {
            event_id: 1,
            transport: "held".to_string(),
            position: 10.0,
            server_time: "2026-01-01T12:00:00Z".to_owned(),
            media_id: 1,
            wish: "pause".to_owned(),
            members: vec![
                Member {
                    id: "m1".to_owned(),
                    name: "Me".to_owned(),
                    ..Member::default()
                },
                Member {
                    id: "m2".to_owned(),
                    name: "Bob".to_owned(),
                    presence: "brb".to_owned(),
                    ..Member::default()
                },
            ],
            hold: Some(HoldInfo {
                brb: vec!["m2".to_owned()],
                ..HoldInfo::default()
            }),
            ..StateBroadcast::default()
        };
        st.media = Some(starsync_core::Media {
            name: "Ep 06.mkv".to_owned(),
            ..starsync_core::Media::default()
        });
        side.coord
            .on_server_msg(&starsync_core::ServerMsg::State(st), 10, &mut sink);

        let seg = sync_status_text(&s).expect("segment");
        assert!(seg.contains("online"), "{seg}");
        assert!(seg.contains("2 members"), "{seg}");
        assert!(seg.contains("Ep 06.mkv"), "{seg}");
        assert!(seg.contains("waiting for Bob"), "{seg}");
        assert!(
            seg.contains("media via jellyfin/relay — not supported yet"),
            "url-less media sets the pending note: {seg}"
        );
    }

    #[test]
    fn volume_buttons_move_within_0_to_150_without_a_session() {
        let mut rt = session_runtime();
        assert_eq!(rt.state.volume, 100.0);
        tap(&mut rt, "volume-up");
        assert_eq!(rt.state.volume, 110.0);
        for _ in 0..6 {
            tap(&mut rt, "volume-up");
        }
        assert_eq!(rt.state.volume, 150.0, "clamped at 150");
        tap(&mut rt, "volume-down");
        assert_eq!(rt.state.volume, 140.0);
    }

    #[test]
    fn home_mounts_fields_connect_and_status() {
        let rt = runtime();
        for key in ["server-field", "password-field", "name-field", "connect", "connect-status"] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        assert!(rt.find("play-toggle").is_none(), "session chrome stays off home");
        assert_eq!(rt.state.connect_status_text(), "not connected");
    }

    #[test]
    fn typing_in_home_fields_updates_state() {
        let mut rt = runtime();
        tap(&mut rt, "server-field");
        for ch in "h:1".chars() {
            rt.key(rune::KeyEvent::from(rune::Key::Text(ch.to_string())));
            rt.frame(0.0);
        }
        assert_eq!(rt.state.home_address.text, "h:1");
        tap(&mut rt, "name-field");
        rt.key(rune::KeyEvent::from(rune::Key::Text("Bo".to_owned())));
        rt.frame(0.0);
        assert_eq!(rt.state.home_name.text, "Bo");
    }

    #[test]
    fn connect_press_dials_and_refusal_offers_retry() {
        let rec = RecordingLink::default();
        let mut state = State::default();
        state.home_address = rune::TextEdit::new("127.0.0.1:18083");
        state.home_password = rune::TextEdit::new("probe-pw");
        state.home_name = rune::TextEdit::new("Rune");
        state.inject_link = Some(Box::new(rec.clone()));
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(state, view::view, (960.0, 600.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "connect");
        let connects = rec.connects();
        assert_eq!(connects.len(), 1, "hello dialled once: {connects:?}");
        assert_eq!(connects[0].0, "127.0.0.1");
        assert_eq!(connects[0].1, 18083);
        assert!(rt.find("cancel").is_some(), "cancel while connecting");

        rec.push(sync::link::LinkEvent::Refused {
            code: String::new(),
            message: "host offline — check address and port".to_owned(),
        });
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            rt.state.connect_status_text().contains("refused"),
            "status: {}",
            rt.state.connect_status_text()
        );
        assert!(!rt.state.connect_status_text().contains("probe-pw"), "password never in status");
        assert!(rt.find("retry").is_some(), "retry mounted after refusal");
        assert_eq!(rt.state.settings.address, "127.0.0.1:18083", "last-used recorded");
    }

    #[test]
    fn startup_plan_env_autojoins_and_link_offers() {
        let link_arg = vec!["starsync://example.org:9000/?name=Bob%27s&pw=hunter2".to_owned()];
        let plan = startup_plan(&link_arg, None, None, None, None);
        assert!(plan.auto_join.is_none());
        let offer = plan.offer.expect("link becomes an offer");
        assert_eq!(offer.address(), "example.org:9000");

        let plan = startup_plan(&link_arg, Some("192.168.1.5:8080"), Some("envpw"), None, None);
        assert!(plan.offer.is_none(), "env wins over the offer");
        let auto = plan.auto_join.expect("env auto-join");
        assert_eq!(auto.host, "192.168.1.5");
        assert_eq!(auto.secret, "envpw");
        assert_eq!(auto.name, "Rune");
    }

    #[test]
    fn invite_offer_mounts_and_join_prefills_and_connects() {
        let rec = RecordingLink::default();
        let mut state = State::default();
        let link = InviteLink::parse("starsync://example.org:9000/?name=Bob%27s+server&pw=hunter2")
            .expect("link parses");
        state.offer_invite(link);
        state.inject_link = Some(Box::new(rec.clone()));
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(state, view::view, (960.0, 600.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        assert!(rt.find("join-offer").is_some(), "offer card mounted");
        tap(&mut rt, "join-offer-join");
        assert_eq!(rt.state.home_address.text, "example.org:9000");
        assert_eq!(rt.state.home_password.text, "hunter2");
        assert_eq!(rec.connects().len(), 1, "join dials");
        assert!(rt.state.offer.is_none(), "offer consumed");
    }
}
