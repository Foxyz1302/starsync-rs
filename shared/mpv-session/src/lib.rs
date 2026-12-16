//! Generic libmpv session facade for Rune shells: one playing source,
//! engine config, render backends and transport queries. No app types,
//! no sync/room state, no UI strings — consumers own presentation and
//! policy (which backend to open, what errors mean to the user).
//!
//! Backends:
//! - **Exported (primary, GPU-resident):** mpv-engine's exported-frame
//!   backend renders into DMA-BUFs on its own hidden-GL render thread;
//!   frames are handed to Rune as `DmabufBuffer`s on a `NativeSurface`
//!   with `Dmabuf::on_read` -> `ExportedFrame::presented()`, so a pool
//!   slot is released only after Rune's GPU read completes. No CPU
//!   pixel copies on the display path. `surface()` returns the
//!   `NativeSurface` to paint with `el().native_surface(..)`.
//! - **Software (fallback):** a render worker thread copies RGBA frames
//!   out of libmpv into a Rune `Pixels` mailbox. `pixels()` returns the
//!   handle to paint with `el().pixels_fit(..)`. Kept for platforms /
//!   drivers where export attach or dmabuf import is unavailable;
//!   backend choice is the consumer's (open-time), never a silent
//!   mid-session switch.
//!
//! Thread rules a consumer must respect:
//! - Call `poll()` from the UI thread once per frame (it drains mpv
//!   events, acquires the newest frame, samples source size). All
//!   transport calls (`play`/`pause`/`seek`/`set_volume`/...) are safe
//!   to call from the UI thread; the sw backend's engine is `Arc`ed to
//!   its worker thread, the exported backend's frames are acquired on
//!   whatever thread calls `poll`.
//! - The exported backend's `on_read` callback runs on a Rune thread;
//!   it only releases the frame (`presented()`) and records errors for
//!   the next `poll` — never call session methods from it.
//! - Drop = teardown: the exported backend detaches (joining
//!   mpv-engine's render thread with its GL context current); the sw
//!   backend stops and joins its worker. Do not leak a session.

#![forbid(unsafe_code)]

mod export_session;
mod size;
mod sw_session;

use rune::{NativeSurface, Pixels, Waker};

pub use size::fit_render_size;

/// Streams (http/https) get the demuxer cache; local files do not.
pub fn is_stream_source(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

enum Backend {
    Exported(export_session::ExportSession),
    Sw(sw_session::SwSession),
}

/// One playing source on either backend. See the crate docs for the
/// backend split and thread rules.
pub struct Session(Backend);

impl Session {
    /// Open with the exported DMA-BUF backend (GPU-resident, primary).
    /// Fails rather than falling back if the export backend cannot
    /// attach — fallback policy belongs to the consumer.
    pub fn open_exported(
        source: String,
        headers: Vec<(String, String)>,
        target: (u32, u32),
        waker: Waker,
    ) -> Result<Self, String> {
        Ok(Self(Backend::Exported(export_session::ExportSession::open(
            source, headers, target, waker,
        )?)))
    }

    /// Open with the software-render backend (CPU copy-back fallback).
    pub fn open_sw(
        source: String,
        headers: Vec<(String, String)>,
        target: (u32, u32),
        waker: Waker,
    ) -> Result<Self, String> {
        Ok(Self(Backend::Sw(sw_session::SwSession::open(
            source, headers, target, waker,
        )?)))
    }

    /// The `NativeSurface` to paint (exported backend only).
    pub fn surface(&self) -> Option<&NativeSurface> {
        match &self.0 {
            Backend::Exported(session) => Some(session.surface()),
            Backend::Sw(_) => None,
        }
    }

    /// The `Pixels` frame to paint (software backend only).
    pub fn pixels(&self) -> Option<&Pixels> {
        match &self.0 {
            Backend::Exported(_) => None,
            Backend::Sw(session) => Some(session.pixels()),
        }
    }

    /// Whether this session runs the exported backend.
    pub fn is_exported(&self) -> bool {
        matches!(self.0, Backend::Exported(_))
    }

    pub fn size(&self) -> (u32, u32) {
        match &self.0 {
            Backend::Exported(session) => session.size(),
            Backend::Sw(session) => session.size(),
        }
    }

    pub fn has_frame(&self) -> bool {
        self.size().0 > 0
    }

    /// `(fourcc, modifier, stride)` of the newest pushed frame
    /// (exported backend only; `None` on software).
    pub fn frame_info(&self) -> Option<(u32, u64, u32)> {
        match &self.0 {
            Backend::Exported(session) => session.frame_info(),
            Backend::Sw(_) => None,
        }
    }

    pub fn play(&mut self) {
        match &mut self.0 {
            Backend::Exported(session) => session.play(),
            Backend::Sw(session) => session.play(),
        }
    }

    pub fn pause(&mut self) {
        match &mut self.0 {
            Backend::Exported(session) => session.pause(),
            Backend::Sw(session) => session.pause(),
        }
    }

    #[allow(dead_code)]
    pub fn is_paused(&self) -> bool {
        match &self.0 {
            Backend::Exported(session) => session.is_paused(),
            Backend::Sw(session) => session.is_paused(),
        }
    }

    /// Absolute seek in seconds.
    pub fn seek(&self, secs: f64) {
        match &self.0 {
            Backend::Exported(session) => session.seek(secs),
            Backend::Sw(session) => session.seek(secs),
        }
    }

    pub fn set_rate(&mut self, rate: f64) {
        match &mut self.0 {
            Backend::Exported(session) => session.set_rate(rate),
            Backend::Sw(session) => session.set_rate(rate),
        }
    }

    #[allow(dead_code)]
    pub fn rate(&self) -> f64 {
        match &self.0 {
            Backend::Exported(session) => session.rate(),
            Backend::Sw(session) => session.rate(),
        }
    }

    /// Volume 0..=150 (percent; above 100 boosts).
    pub fn set_volume(&mut self, volume: f64) {
        match &mut self.0 {
            Backend::Exported(session) => session.set_volume(volume),
            Backend::Sw(session) => session.set_volume(volume),
        }
    }

    #[allow(dead_code)]
    pub fn volume(&self) -> f64 {
        match &self.0 {
            Backend::Exported(session) => session.volume(),
            Backend::Sw(session) => session.volume(),
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        match &mut self.0 {
            Backend::Exported(session) => session.set_muted(muted),
            Backend::Sw(session) => session.set_muted(muted),
        }
    }

    #[allow(dead_code)]
    pub fn muted(&self) -> bool {
        match &self.0 {
            Backend::Exported(session) => session.muted(),
            Backend::Sw(session) => session.muted(),
        }
    }

    pub fn position(&self) -> Option<f64> {
        match &self.0 {
            Backend::Exported(session) => session.position(),
            Backend::Sw(session) => session.position(),
        }
    }

    pub fn duration(&self) -> Option<f64> {
        match &self.0 {
            Backend::Exported(session) => session.duration(),
            Backend::Sw(session) => session.duration(),
        }
    }

    /// Seconds of demuxer cache ahead of the playhead, 0 when unknown.
    pub fn buffered_secs(&self) -> f64 {
        match &self.0 {
            Backend::Exported(session) => session.buffered_secs(),
            Backend::Sw(session) => session.buffered_secs(),
        }
    }

    /// The decoder mpv actually engaged (`hwdec-current`); empty until
    /// the first frame configures the video chain.
    pub fn hwdec_current(&self) -> String {
        match &self.0 {
            Backend::Exported(session) => session.hwdec_current(),
            Backend::Sw(session) => session.hwdec_current(),
        }
    }

    pub fn take_error(&mut self) -> Option<String> {
        match &mut self.0 {
            Backend::Exported(session) => session.take_error(),
            Backend::Sw(session) => session.take_error(),
        }
    }

    pub fn set_target(&mut self, destination: (u32, u32)) {
        match &mut self.0 {
            Backend::Exported(session) => session.set_target(destination),
            Backend::Sw(session) => session.set_target(destination),
        }
    }

    /// Drain the newest frame into the backend's paint handle.
    /// True when a frame landed (the picture changed).
    pub fn poll(&mut self) -> bool {
        match &mut self.0 {
            Backend::Exported(session) => session.poll(),
            Backend::Sw(session) => session.poll(),
        }
    }
}
