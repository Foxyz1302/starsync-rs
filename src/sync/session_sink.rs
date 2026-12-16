//! The app's `PlayerSink`: wraps the `Option<Session>` the shell owns.
//! `mpv-session` opens one source per `Session` (no reopen/stop verb), so
//! `open(url)` drops the current session and opens a fresh exported one
//! (the GPU path `main.rs` uses for the startup clip), and `stop()` drops
//! it. The shell re-applies volume/mute/rate after an open (see
//! `take_opened`) and keeps painting `State.session` as usual — the poll
//! loop hands the option over for the duration of one sync drain.

use mpv_session::{Session, SessionOptions, fit_render_size};
use rune::Waker;

use super::coordinator::PlayerSink;

/// Borrowing adapter over the shell's session slot.
pub struct SessionSink<'a> {
    session: &'a mut Option<Session>,
    waker: Waker,
    target: (u32, u32),
    audio: bool,
    pending_error: Option<String>,
    opened: bool,
}

impl<'a> SessionSink<'a> {
    pub fn new(
        session: &'a mut Option<Session>,
        waker: Waker,
        target: (u32, u32),
        audio: bool,
    ) -> Self {
        Self {
            session,
            waker,
            target,
            audio,
            pending_error: None,
            opened: false,
        }
    }

    /// A fresh session was opened during this drain (the shell should
    /// re-apply volume/mute/rate to it).
    pub fn take_opened(&mut self) -> bool {
        let opened = self.opened;
        self.opened = false;
        opened
    }
}

impl PlayerSink for SessionSink<'_> {
    fn position(&self) -> f64 {
        self.session.as_ref().and_then(|s| s.position()).unwrap_or(0.0)
    }

    fn duration(&self) -> f64 {
        self.session.as_ref().and_then(|s| s.duration()).unwrap_or(0.0)
    }

    fn buffered_secs(&self) -> f64 {
        self.session.as_ref().map_or(0.0, |s| s.buffered_secs())
    }

    fn is_playing(&self) -> bool {
        self.session.as_ref().is_some_and(|s| !s.is_paused())
    }

    fn play(&mut self) {
        if let Some(session) = self.session.as_mut() {
            session.play();
        }
    }

    fn pause(&mut self) {
        if let Some(session) = self.session.as_mut() {
            session.pause();
        }
    }

    fn seek(&mut self, secs: f64) {
        if let Some(session) = self.session.as_ref() {
            session.seek(secs);
        }
    }

    fn set_rate(&mut self, rate: f64) {
        if let Some(session) = self.session.as_mut() {
            session.set_rate(rate);
        }
    }

    fn open(&mut self, url: &str) {
        // Drop first: one source per Session, and the drop joins the old
        // backend's render thread before the new engine starts.
        *self.session = None;
        let target = fit_render_size(self.target, None);
        let options = SessionOptions { audio: self.audio };
        match Session::open_exported(
            url.to_owned(),
            Vec::new(),
            target,
            self.waker.clone(),
            options,
        ) {
            Ok(session) => {
                *self.session = Some(session);
                self.opened = true;
            }
            Err(error) => {
                self.pending_error = Some(error);
            }
        }
    }

    fn stop(&mut self) {
        *self.session = None;
    }

    fn take_error(&mut self) -> Option<String> {
        if let Some(error) = self.pending_error.take() {
            return Some(error);
        }
        self.session.as_mut().and_then(|s| s.take_error())
    }
}
