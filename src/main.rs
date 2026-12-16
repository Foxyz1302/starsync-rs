//! Starsync (Rune port) — Phase-0 GPU player spike: play one local file
//! or URL through libmpv's exported DMA-BUF backend into a Rune
//! `NativeSurface` (hardware decode + zero CPU pixel copies on the
//! display path), minimal transport chrome. No software fallback: an
//! export/dmabuf failure surfaces in the status line.
//! The clip opens once in `setup` (never in `State::default`, which headless
//! tests construct directly) from the first non-flag argument, else
//! `STARSYNC_TEST_CLIP`, else no session.

#![forbid(unsafe_code)]

use std::time::Duration;

use mpv_session::{Session, SessionOptions, fit_render_size};
use rune::tok::{self, type_};
use rune::{AppSpec, Cx, El, SurfaceFit, Tx, Waker, col, el, row, text};

struct State {
    session: Option<Session>,
    paused: bool,
    volume: f64,
    muted: bool,
    rate: f64,
    position: f64,
    duration: f64,
    buffered: f64,
    hwdec: String,
    hwdec_seen: String,
    ao: String,
    modifier: Option<u64>,
    error: Option<String>,
    status: String,
    video_size: (f32, f32),
    last_sample: f64,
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
        }
    }
}

fn status_text(s: &State) -> String {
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
    format!(
        "{:.1} / {:.1}s · buffered {:.1}s · hwdec: {} · ao: {} · {}{}",
        s.position,
        s.duration,
        s.buffered,
        hwdec,
        ao,
        if s.paused { "paused" } else { "playing" },
        modifier
    )
}

fn refresh_status(s: &mut State) -> bool {
    let text = status_text(s);
    if text != s.status {
        s.status = text;
        true
    } else {
        false
    }
}

fn toggle_play(s: &mut State) {
    s.paused = !s.paused;
    if let Some(session) = &mut s.session {
        if s.paused {
            session.pause();
        } else {
            session.play();
        }
    }
}

fn seek_by(s: &mut State, delta: f64) {
    s.position = (s.position + delta).max(0.0);
    if let Some(session) = &s.session {
        session.seek(s.position);
    }
    refresh_status(s);
}

fn adjust_volume(s: &mut State, delta: f64) {
    s.volume = (s.volume + delta).clamp(0.0, 150.0);
    if let Some(session) = &mut s.session {
        session.set_volume(s.volume);
    }
}

fn toggle_mute(s: &mut State) {
    s.muted = !s.muted;
    if let Some(session) = &mut s.session {
        session.set_muted(s.muted);
    }
}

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

/// Open the startup clip once: first non-flag `extra_args` entry, else
/// `STARSYNC_TEST_CLIP`, else no session (the placeholder shows).
fn setup(s: &mut State, waker: Waker) {
    let source = rune::extra_args()
        .iter()
        .find(|arg| !arg.is_empty() && !arg.starts_with('-'))
        .cloned()
        .or_else(|| {
            std::env::var("STARSYNC_TEST_CLIP")
                .ok()
                .filter(|value| !value.is_empty())
        });
    let Some(source) = source else {
        return;
    };
    let target = fit_render_size((1280, 720), None);
    let (audio, headless, no_audio_env) = audio_for_run();
    eprintln!(
        "starsync: audio={audio} (headless_tooling={headless}, STARSYNC_NO_AUDIO={no_audio_env})"
    );
    let options = SessionOptions { audio };
    match Session::open_exported(source, Vec::new(), target, waker, options) {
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
        if let Some(error) = session.take_error() {
            s.error = Some(error);
            status_dirty = true;
        }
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
    if status_dirty && refresh_status(s) {
        changed = true;
    }
    changed
}

fn transport_button(key: &'static str, label: &str, a11y: &str, t: &tok::Theme) -> El {
    el().key(key)
        .role("button")
        .label(a11y.to_owned())
        .focusable(true)
        .px(12.0)
        .py(6.0)
        .radius(8.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .child(text(label.to_owned()).font(type_::LABEL).color(t.text))
}

fn view(s: &State, _: &mut Cx<State>) -> El {
    let t = tok::theme(true);
    let media: El = match &s.session {
        Some(session) if session.has_frame() => {
            if let Some(surface) = session.surface() {
                el()
                    .key("video")
                    .w_full()
                    .h_full()
                    .native_surface(surface, SurfaceFit::Fit)
            } else if let Some(pixels) = session.pixels() {
                el()
                    .key("video")
                    .w_full()
                    .h_full()
                    .pixels_fit(pixels, SurfaceFit::Fit)
            } else {
                text("loading…")
                    .font(type_::BODY)
                    .color(t.text_secondary)
            }
        }
        Some(_) => text("loading…")
            .font(type_::BODY)
            .color(t.text_secondary),
        None => text("pass a video file as argument")
            .font(type_::BODY)
            .color(t.text_secondary),
    };
    let video_area = col()
        .key("video-area")
        .w_full()
        .grow(1.0)
        .center()
        .radius(10.0)
        .fill(t.card)
        .on_layout(|s: &mut State, r: [f32; 4]| {
            s.video_size = (r[2], r[3]);
        })
        .child(media);
    let play_toggle = transport_button(
        "play-toggle",
        if s.paused { "Play" } else { "Pause" },
        "Play or pause",
        &t,
    )
    .on_press(|s: &mut State| toggle_play(s));
    let transport = row()
        .key("transport")
        .w_full()
        .gap(8.0)
        .items_center()
        .child(
            transport_button("seek-back", "-10s", "Seek back 10 seconds", &t)
                .on_press(|s: &mut State| seek_by(s, -10.0)),
        )
        .child(play_toggle)
        .child(
            transport_button("seek-forward", "+10s", "Seek forward 10 seconds", &t)
                .on_press(|s: &mut State| seek_by(s, 10.0)),
        )
        .child(
            text(format!("vol {:.0}", s.volume))
                .key("volume-label")
                .font(type_::LABEL)
                .color(t.text_secondary),
        )
        .child(
            transport_button("volume-down", "-", "Volume down", &t)
                .on_press(|s: &mut State| adjust_volume(s, -10.0)),
        )
        .child(
            transport_button("volume-up", "+", "Volume up", &t)
                .on_press(|s: &mut State| adjust_volume(s, 10.0)),
        )
        .child(
            transport_button(
                "mute-toggle",
                if s.muted { "Unmute" } else { "Mute" },
                "Mute or unmute",
                &t,
            )
            .on_press(|s: &mut State| toggle_mute(s)),
        );
    let status = text(s.status.clone())
        .key("player-status")
        .font(type_::LABEL)
        .color(t.text_secondary);
    col()
        .w_full()
        .h_full()
        .fill(t.bg)
        .padding(12.0)
        .gap(8.0)
        .child(video_area)
        .child(transport)
        .child(status)
}

fn main() {
    rune::run(AppSpec {
        setup: Some(setup),
        poll: Some(poll),
        ..AppSpec::new("Starsync", (960.0, 600.0), State::default, view)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn runtime() -> Runtime<State> {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(State::default(), view, (960.0, 600.0), env);
        rt.frame(0.0);
        rt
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
        let mut rt = runtime();
        assert!(!rt.state.paused);
        tap(&mut rt, "play-toggle");
        assert!(rt.state.paused, "first tap pauses");
        tap(&mut rt, "play-toggle");
        assert!(!rt.state.paused, "second tap plays");
    }

    #[test]
    fn status_label_exists_and_view_builds_with_no_session() {
        let rt = runtime();
        assert!(rt.state.session.is_none());
        assert!(rt.find("player-status").is_some(), "status label mounted");
        assert!(rt.find("video-area").is_some(), "video area mounted");
        assert!(rt.find("seek-back").is_some());
        assert!(rt.find("seek-forward").is_some());
    }

    #[test]
    fn volume_buttons_move_within_0_to_150_without_a_session() {
        let mut rt = runtime();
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
}
