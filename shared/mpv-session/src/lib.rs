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
//!   `NativeSurface` to paint with `el().native_surface(..)`. On
//!   Windows the same module shape carries shared D3D11 textures
//!   (`NativeSurface::push_shared`, `SharedTexture::on_release` ->
//!   `presented()`); see `export_windows.rs`.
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
//!
//! Audio & isolation:
//! - Audio is opt-in per session via [`SessionOptions::audio`]
//!   (default `true` for interactive library callers). When disabled,
//!   the engine is built with `ao=null` *before* init/load, so the
//!   host audio device is never opened — tests and headless runs must
//!   pass [`SessionOptions::silent`]. Read the effective driver back
//!   with [`Session::audio_output`].
//! - Both backends always set mpv `config=no`: an embedded player's
//!   hwdec/ao/cache/vo behavior must be deterministic and identical
//!   in tests and in the app, never silently altered by the user's
//!   `~/.config/mpv/mpv.conf`. `config=no` only skips mpv's own
//!   config directory; subtitle rendering via system fontconfig
//!   fonts is unaffected.
//! - Both backends always set mpv `ytdl=no`: mpv's own yt-dlp hook
//!   never runs. Consumers resolve web pages themselves (the app's
//!   yt-dlp subprocess) and hand the session stream URLs, an mpv
//!   EDL, headers and all — one resolve path, no second resolver
//!   hiding inside the player (the Flutter app pins this too).

// `deny`, not `forbid`: the Windows export backend must duplicate
// mpv-engine's raw shared NT handle via std's
// `BorrowedHandle::borrow_raw` (the one unsafe construction in the
// crate, allowed only inside that module). Everything else stays
// unsafe-free.
#![deny(unsafe_code)]

#[cfg(target_os = "linux")]
mod export_session;
#[cfg(target_os = "windows")]
#[path = "export_windows.rs"]
mod export_session;
mod meta;
mod size;
mod stream;
mod sw_session;
mod subtitles;
pub use subtitles::ExternalSubtitle;

use rune::{NativeSurface, Pixels, Waker};

pub use meta::{CacheRanges, Chapter, Track, TrackKind};
pub use size::{fit_render_size, fit_render_size_capped};

/// How many segments behind its edge a live HLS stream opens
/// (ffmpeg's default is three; the Flutter app pins six,
/// `liveOpenSegments` in player_host.dart:258, so the group's live
/// point — halfway from a player's position to its edge — sits
/// inside every player's cache).
pub const LIVE_OPEN_SEGMENTS: i64 = 6;

/// ffmpeg's demuxer option that opens a live HLS stream [segments]
/// behind its edge (the app's `liveStartOption`, player_host.dart:264);
/// other formats ignore it.
pub fn live_start_option(segments: i64) -> String {
    format!("live_start_index=-{segments}")
}

/// A player's position in the stream's own time: `time-pos` plus
/// `demuxer-start-time` (the Flutter app's report and follow math,
/// session_coordinator.dart:1114 and live_follow.dart:11-12 — the
/// stream's timestamps, the same for every viewer and rendition).
/// [time_pos] and [start] are both in seconds.
pub fn stream_position(time_pos: f64, start: f64) -> f64 {
    time_pos + start
}

/// A live player's edge in stream time: the demuxer's `duration`
/// plus `demuxer-start-time` (the app's report formula,
/// session_coordinator.dart:1116). mpv's `duration` tracks the
/// highest timestamp demuxed minus the start time, so this is the
/// stream end this player has seen — unlike `demuxer-cache-time`,
/// which ends where the read-ahead stops while playing behind
/// (verified against mpv 0.42 on a local live HLS stream,
/// 2026-12-17).
pub fn stream_edge(duration: f64, start: f64) -> f64 {
    duration + start
}

/// The end of the demuxer cache in stream time: `demuxer-cache-time`
/// (player time, like `time-pos`) plus `demuxer-start-time`.
pub fn cache_end_stream_time(cache_time: f64, start: f64) -> f64 {
    cache_time + start
}

/// Streams get the demuxer cache; local files do not. An `edl://`
/// source counts: its substreams are network streams the consumer
/// resolved itself, headers included.
pub fn is_stream_source(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://") || source.starts_with("edl://")
}

/// Per-session open options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionOptions {
    /// Open a real audio output. `false` builds the engine with
    /// `ao=null` before init, so no audio device is ever opened.
    /// Tests, headless/tooling runs and any non-interactive playback
    /// must use `false` ([`SessionOptions::silent`]).
    pub audio: bool,
    /// The source is a live stream (no end): the engine opens it
    /// [`LIVE_OPEN_SEGMENTS`] behind its edge and never cache-pauses
    /// at the edge (a live player is always near the end of its
    /// cache; pausing for buffer there only stalls it). The
    /// `live_start_index` pin itself applies to every stream open,
    /// as in the Flutter app (it pins the player, not the media);
    /// other formats ignore the option.
    pub live: bool,
    /// Set pause before loading so a prepared source never starts playing.
    pub start_paused: bool,
}

impl Default for SessionOptions {
    /// Audio on — the interactive library-caller default.
    fn default() -> Self {
        Self { audio: true, live: false, start_paused: false }
    }
}

impl SessionOptions {
    /// No audio device is opened (`ao=null`).
    pub fn silent() -> Self {
        Self { audio: false, live: false, start_paused: false }
    }

    #[must_use]
    pub fn with_audio(mut self, audio: bool) -> Self {
        self.audio = audio;
        self
    }

    #[must_use]
    pub fn with_live(mut self, live: bool) -> Self {
        self.live = live;
        self
    }
}

enum Backend {
    Exported(export_session::ExportSession),
    Sw(sw_session::SwSession),
}

/// One playing source on either backend. See the crate docs for the
/// backend split and thread rules.
pub struct Session(Backend, subtitles::Subtitles);

impl Session {
    /// Open with the exported DMA-BUF backend (GPU-resident, primary).
    /// Fails rather than falling back if the export backend cannot
    /// attach — fallback policy belongs to the consumer.
    pub fn open_exported(
        source: String,
        headers: Vec<(String, String)>,
        target: (u32, u32),
        waker: Waker,
        options: SessionOptions,
    ) -> Result<Self, String> {
        Ok(Self(Backend::Exported(export_session::ExportSession::open(
            source, headers, target, waker, options,
        )?), Default::default()))
    }

    /// Open with the software-render backend (CPU copy-back fallback).
    pub fn open_sw(
        source: String,
        headers: Vec<(String, String)>,
        target: (u32, u32),
        waker: Waker,
        options: SessionOptions,
    ) -> Result<Self, String> {
        Ok(Self(Backend::Sw(sw_session::SwSession::open(
            source, headers, target, waker, options,
        )?), Default::default()))
    }

    /// The audio output driver mpv actually opened (`ao` property):
    /// `"null"` for a silent session, e.g. `"pulse"`/`"alsa"` when
    /// audio is enabled. Empty until the engine configures audio.
    /// This readback is the evidence that a silent session never
    /// touched the host audio device.
    pub fn audio_output(&self) -> String {
        match &self.0 {
            Backend::Exported(session) => session.audio_output(),
            Backend::Sw(session) => session.audio_output(),
        }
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

    /// Select the audio track by mpv id (`aid`).
    pub fn set_audio_track(&mut self, aid: i64) {
        match &mut self.0 {
            Backend::Exported(session) => session.set_audio_track(aid),
            Backend::Sw(session) => session.set_audio_track(aid),
        }
    }

    /// Select the subtitle track by mpv id (`sid`); `None` turns
    /// subtitles off.
    pub fn set_subtitle_track(&mut self, sid: Option<i64>) {
        if let Some(id) = sid {
            self.refresh_deferred(id);
        }
        match &mut self.0 {
            Backend::Exported(session) => session.set_subtitle_track(sid),
            Backend::Sw(session) => session.set_subtitle_track(sid),
        }
    }

    /// The currently selected mpv track ids (`aid`, `sid`); `None`
    /// where mpv reports none/off.
    pub fn current_track_ids(&self) -> (Option<i64>, Option<i64>) {
        match &self.0 {
            Backend::Exported(session) => session.current_track_ids(),
            Backend::Sw(session) => session.current_track_ids(),
        }
    }

    /// The playing source's chapters (titles + start seconds), read
    /// on demand through mpv's expanded `chapter-list/N/*`
    /// properties — see the `meta` module for the read path and
    /// cost. Empty while loading or when the file has none.
    pub fn chapters(&self) -> Vec<Chapter> {
        match &self.0 {
            Backend::Exported(session) => session.chapters(),
            Backend::Sw(session) => session.chapters(),
        }
    }

    /// Whether the caller should refresh its chapter and track snapshots.
    /// Direct reads remain available for commands needing immediate feedback.
    pub fn take_metadata_dirty(&mut self) -> bool {
        match &mut self.0 {
            Backend::Exported(session) => session.metadata.take_dirty(),
            Backend::Sw(session) => session.metadata.take_dirty(),
        }
    }

    /// The playing source's audio/subtitle tracks (video tracks are
    /// not listed), read on demand the same way.
    pub fn tracks(&self) -> Vec<Track> {
        let mut tracks = match &self.0 {
            Backend::Exported(session) => session.tracks(),
            Backend::Sw(session) => session.tracks(),
        };
        self.restore_reloaded_metadata(&mut tracks);
        tracks
    }

    /// Whether the track list has settled enough to apply a saved
    /// selection against (Dart `waitForTracks`' rule): use it as the
    /// readiness gate instead of applying at open and hoping mpv
    /// honors a not-yet-demuxed track id.
    pub fn tracks_ready(&self) -> bool {
        meta::tracks_ready(&self.tracks(), self.current_track_ids().0)
    }

    /// Select a track by kind+id; for subtitles `None` turns them
    /// off; for audio `None` changes nothing.
    pub fn select_track(&mut self, ty: TrackKind, id: Option<i64>) {
        if ty == TrackKind::Sub {
            // A manual choice wins even if a saved track is still downloading.
            self.1.preferred = None;
            self.set_subtitle_track(id);
            return;
        }
        match &mut self.0 {
            Backend::Exported(session) => session.select_track(ty, id),
            Backend::Sw(session) => session.select_track(ty, id),
        }
    }

    /// Set a string mpv property at runtime (`name=value`).
    /// Best-effort (errors dropped): frame-grabbers use it for
    /// `vf`/`screenshot-*` setup mirroring Dart's thumbnail player.
    pub fn set_property_str(&self, name: &str, value: &str) {
        match &self.0 {
            Backend::Exported(session) => session.set_property_str(name, value),
            Backend::Sw(session) => session.set_property_str(name, value),
        }
    }

    /// Subtitle size (mpv `sub-scale`, 1 = as the file has them):
    /// applies live and to each new player (Dart `SubScaleSetting`).
    pub fn set_sub_scale(&self, scale: f64) {
        self.set_property_str("sub-scale", &format!("{scale}"));
    }

    /// The decoder choice (mpv `hwdec`): switches decoders on the
    /// fly (Dart `applyHwdecLive`); also the open-time value the app
    /// puts on a fresh session.
    pub fn set_hwdec(&self, hwdec: &str) {
        self.set_property_str("hwdec", hwdec);
    }

    /// Bottom-subtitle lift (mpv `sub-pos`, 100 = the file's own
    /// placement; Dart `SubtitleLifter`): lines move up over the
    /// control bar while it is up.
    pub fn set_sub_pos(&self, pos: f64) {
        self.set_property_str("sub-pos", &format!("{pos:.2}"));
    }

    /// The upscaling shaders (mpv `glsl-shaders`): set the joined
    /// path list ('' for off, Dart `applyShaders`) and return mpv's
    /// read-back of the property, so the caller can verify the list
    /// actually took (`shaderListMatches` accepts mpv's `,`, `;` and
    /// `:` joined forms). `None` when the read-back fails.
    pub fn set_glsl_shaders(&self, shaders: &str) -> Option<String> {
        self.set_property_str("glsl-shaders", shaders);
        self.glsl_shaders()
    }

    /// mpv's current `glsl-shaders` read-back (the joined path list,
    /// '' for off), or `None` when unreadable.
    pub fn glsl_shaders(&self) -> Option<String> {
        match &self.0 {
            Backend::Exported(session) => session.glsl_shaders(),
            Backend::Sw(session) => session.glsl_shaders(),
        }
    }

    /// The first render error mpv logged since the last call
    /// (`libmpv_render` prefix at error level — a shader that failed
    /// to load or compile; mpv renders without it and the property
    /// still reads back as set, so the log is the only signal, as in
    /// Dart's `_onLog`). Drained by `poll`. The software backend
    /// never compiles user shaders and always returns `None`.
    pub fn take_shader_error(&mut self) -> Option<String> {
        match &mut self.0 {
            Backend::Exported(session) => session.take_shader_error(),
            Backend::Sw(_) => None,
        }
    }

    /// The source this session opened (load string + headers), for
    /// consumers that must re-read or reopen it (a live playlist's
    /// window; Dart `_MkPlayer._lastOpen`).
    pub fn opened_load(&self) -> Option<&(String, Vec<(String, String)>)> {
        match &self.0 {
            Backend::Exported(session) => session.opened_load(),
            Backend::Sw(session) => session.opened_load(),
        }
    }

    /// Reopen the current source from the top (Dart `reloadVideo`).
    pub fn reload(&mut self) -> bool {
        // Consume any outstanding Loaded notification for the outgoing file.
        self.poll();
        let (engine, loaded) = match &mut self.0 {
            Backend::Exported(s) => (&s.engine, &mut s.loaded),
            Backend::Sw(s) => (&s.engine, &mut s.loaded),
        };
        let Ok(path) = engine.get_property::<String>("path") else { return false };
        if path.is_empty() || engine.command("loadfile", &[&path]).is_err() {
            return false;
        }
        *loaded = false;
        self.attach_subtitles(self.1.tracks.clone(), self.1.preferred);
        true
    }

    /// Capture the current video frame to [path] (mpv
    /// `screenshot-to-file <path> video`): the frame mpv presents
    /// right now, encoded by mpv itself (`screenshot-format` /
    /// `screenshot-jpeg-quality` properties apply). Synchronous
    /// enough for grabbers: the file may still be flushing when
    /// this returns `true` — callers poll for it (Dart's loop does).
    pub fn screenshot_to_file(&self, path: &str) -> bool {
        match &self.0 {
            Backend::Exported(session) => session.screenshot_to_file(path),
            Backend::Sw(session) => session.screenshot_to_file(path),
        }
    }

    /// Capture the current frame to [path] in mpv's screenshot [mode]
    /// (`"video"` clean, `"subtitles"` with subtitles drawn in — the
    /// two copies the Flutter app's frame grab takes back to back,
    /// `mpv_frame_grab.dart`). Same flush caveat as
    /// [`screenshot_to_file`](Self::screenshot_to_file).
    pub fn screenshot_to_file_mode(&self, path: &str, mode: &str) -> bool {
        match &self.0 {
            Backend::Exported(session) => session.screenshot_to_file_mode(path, mode),
            Backend::Sw(session) => session.screenshot_to_file_mode(path, mode),
        }
    }

    /// Whether mpv is currently seeking (`seeking` property).
    /// Frame-grabbers use it to not mistake a pre-seek frame for
    /// the seek's result (Dart's thumbnail loop waits the same way:
    /// `seeking != 'yes'` before `screenshot-to-file`).
    pub fn seeking(&self) -> bool {
        match &self.0 {
            Backend::Exported(session) => session.seeking(),
            Backend::Sw(session) => session.seeking(),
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

    /// The stream time of this player's 0 (mpv `demuxer-start-time`),
    /// `None` until the media is in (the app reads it once per open
    /// and keeps it, as the Flutter app does). A live stream's
    /// position in its own time is `time-pos` plus this.
    pub fn stream_start(&self) -> Option<f64> {
        match &self.0 {
            Backend::Exported(session) => session.stream_start(),
            Backend::Sw(session) => session.stream_start(),
        }
    }

    /// This player's position in the stream's own time
    /// ([`stream_position`]); `None` until both parts are known.
    pub fn stream_position(&self) -> Option<f64> {
        match (self.position(), self.stream_start()) {
            (Some(pos), Some(start)) => Some(stream_position(pos, start)),
            _ => None,
        }
    }

    /// The edge of what this player has of the stream, in stream
    /// time ([`stream_edge`]: `duration + demuxer-start-time`);
    /// `None` until both parts are known.
    pub fn stream_edge(&self) -> Option<f64> {
        match (self.duration(), self.stream_start()) {
            (Some(dur), Some(start)) => Some(stream_edge(dur, start)),
            _ => None,
        }
    }

    /// Whether mpv stopped at the end of what it had (`eof-reached`;
    /// with `keep-open` the player stays there). A live player at
    /// the stream's end reports the end instead of an edge.
    pub fn completed(&self) -> bool {
        match &self.0 {
            Backend::Exported(session) => session.completed(),
            Backend::Sw(session) => session.completed(),
        }
    }

    /// What mpv's demuxer cache holds, seekable ranges in player
    /// time (`demuxer-cache-state`, 250 ms steps; empty until the
    /// media is in). A live stream seeks only inside this.
    pub fn cached_ranges(&self) -> CacheRanges {
        match &self.0 {
            Backend::Exported(session) => session.cached_ranges(),
            Backend::Sw(session) => session.cached_ranges(),
        }
    }

    /// Open the current source again in this same session, starting
    /// [segments] behind its live edge (`demuxer-lavf-o`
    /// `live_start_index=-<segments>`, then a reload of mpv's own
    /// `path`): a live stream seeks only inside its cache, so a
    /// rewind past it opens it again there. Scope the override to this
    /// playlist entry so the outgoing position cannot reset it early.
    pub fn reopen_live(&self, segments: i64) -> bool {
        let engine = match &self.0 {
            Backend::Exported(s) => &s.engine,
            Backend::Sw(s) => &s.engine,
        };
        let Ok(path) = engine.get_property::<String>("path") else { return false };
        let options = format!("demuxer-lavf-o={}", live_start_option(segments));
        !path.is_empty() && engine.command("loadfile", &[&path, "replace", "-1", &options]).is_ok()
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

    /// Expand SDR highlights on supported HDR outputs, including paused video.
    #[cfg(target_os = "linux")]
    pub fn set_inverse_tone_mapping(&mut self, enabled: bool) {
        if let Backend::Exported(session) = &mut self.0 {
            session.set_inverse_tone_mapping(enabled);
        }
    }

    /// Cap the render size at 1080p-class (`true`, the default) or
    /// render at screen size ("sharp video", Dart's
    /// `ScreenResSetting`): applies on the next `poll`'s target
    /// recompute and immediately to the current target.
    pub fn set_render_cap(&mut self, capped: bool) {
        match &mut self.0 {
            Backend::Exported(session) => session.set_render_cap(capped),
            Backend::Sw(session) => session.set_render_cap(capped),
        }
    }

    /// Drain the newest frame into the backend's paint handle.
    /// True when a frame landed (the picture changed).
    pub fn poll(&mut self) -> bool {
        let (changed, loaded) = match &mut self.0 {
            Backend::Exported(session) => (session.poll(), session.loaded),
            Backend::Sw(session) => (session.poll(), session.loaded),
        };
        if loaded {
            self.poll_subtitles();
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// Serialize real-engine tests across concurrent cargo invocations
    /// sharing a target dir (and across test threads in one invocation):
    /// concurrent exported sessions contend for the DRM render node and
    /// wedge. The lock lives beside the shared target dir when
    /// `CARGO_TARGET_DIR` names one (the guard script exports the
    /// workspace-shared target), else in `/tmp/opencode`.
    pub(super) struct EngineGuard {
        _file: File,
    }

    pub(super) fn acquire_engine_guard() -> EngineGuard {
        let base = std::env::var_os("CARGO_TARGET_DIR")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("opencode"));
        let _ = std::fs::create_dir_all(&base);
        let path = base.join("starsync-mpv-tests.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .unwrap_or_else(|e| panic!("mpv-session test lock {}: {e}", path.display()));
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            match file.try_lock() {
                Ok(()) => return EngineGuard { _file: file },
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        panic!(
                            "mpv-session engine test lock {} still held after 120 s — another cargo test invocation is running real-engine tests",
                            path.display()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    panic!("mpv-session test lock {}: {e}", path.display());
                }
            }
        }
    }

    #[test]
    fn stream_sources_include_edl_not_files() {
        assert!(is_stream_source("https://cdn.example/v.m4s"));
        assert!(is_stream_source("http://cdn.example/v.mp4"));
        assert!(is_stream_source("edl://!no_clip;%12%http://h/0/x;!new_stream;!no_clip;%12%http://h/1/x"));
        assert!(!is_stream_source("/home/me/ep.mkv"));
        assert!(!is_stream_source("ep.mkv"));
    }

    #[test]
    fn live_stream_math_mirrors_the_app_formulas() {
        // session_coordinator.dart:1114-1116: own = positionSecs +
        // start, edge = durationSecs + start (stream time).
        assert!((stream_position(8.923222, 7201.376778) - 7210.3).abs() < 1e-9);
        assert!((stream_edge(12.004722, 7201.376778) - 7213.3815).abs() < 1e-9);
        assert!((cache_end_stream_time(11.723222, 7201.376778) - 7213.1).abs() < 1e-9);
        assert_eq!(live_start_option(LIVE_OPEN_SEGMENTS), "live_start_index=-6");
        assert_eq!(live_start_option(102), "live_start_index=-102");
        assert!(!SessionOptions::default().live);
        assert!(SessionOptions::silent().with_live(true).live);
    }

    /// A short HLS playlist generated with ffmpeg (lavfi sources,
    /// 1 s segments, output timestamps offset so `demuxer-start-time`
    /// is far from 0): the live accessors read back consistent stream
    /// times on a real engine. Degrades to a skip (vendor-test
    /// pattern) when ffmpeg or the sw backend is unavailable.
    #[test]
    fn live_accessors_on_generated_hls() {
        // Flake history: under machine load (parallel test threads +
        // another build) the fixed 8 s readiness deadline expired
        // before mpv finished opening the generated playlist — the
        // ffmpeg generation above the deadline was never the slow
        // part, the engine open was. Two bounds instead of a blind
        // raise: the deadlines scale by the measured pace of this
        // process's own ffmpeg generation (unloaded ≈ factor 1, so
        // the original 8 s/4 s), and a readiness miss retries the
        // open exactly once. Formula asserts never retry.
        let _guard = acquire_engine_guard();
        let dir = std::env::temp_dir().join(format!("mpv-session-live-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let playlist = dir.join("stream.m3u8");
        let gen_start = Instant::now();
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f", "lavfi", "-i", "color=blue:size=64x32:rate=10",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=4",
                "-map", "0:v", "-map", "1:a",
                "-c:v", "libx264", "-preset", "ultrafast", "-g", "10",
                "-c:a", "aac",
                "-t", "4",
                "-f", "hls", "-hls_time", "1", "-hls_list_size", "0",
                "-output_ts_offset", "7200",
            ])
            .arg(&playlist)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if !matches!(status, Ok(s) if s.success()) {
            eprintln!("skipping: ffmpeg unavailable or HLS generation failed");
            return;
        }
        let pace = gen_start.elapsed().as_secs_f64().clamp(1.0, 4.0);
        let ready_secs = Duration::from_secs_f64(8.0 * pace);
        let reopen_secs = Duration::from_secs_f64(4.0 * pace);

        // One open+ready+assert pass. `Err` = readiness miss (the
        // retryable kind); a missing sw backend is a skip, not a miss.
        enum Attempt {
            Ready,
            Miss(String),
            Skip,
        }
        let attempt = |playlist: &std::path::Path| -> Attempt {
            let waker: Waker = Arc::new(|| {});
            let mut session = match Session::open_sw(
                playlist.to_string_lossy().into_owned(),
                Vec::new(),
                (64, 64),
                waker,
                SessionOptions::silent().with_live(true),
            ) {
                Ok(session) => session,
                Err(e) => {
                    eprintln!("skipping: sw backend unavailable: {e}");
                    return Attempt::Skip;
                }
            };
            // Poll until the media is in and the live reads settle.
            let deadline = Instant::now() + ready_secs;
            let mut start = None;
            while Instant::now() < deadline {
                session.poll();
                start = session.stream_start();
                if start.is_some() && session.position().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let start = match start {
                Some(start) if start > 7000.0 && session.position().is_some() => start,
                other => {
                    return Attempt::Miss(format!(
                        "demuxer-start-time must read back near the 7200 offset, got {other:?} position={:?} (error: {:?})",
                        session.position(),
                        session.take_error()
                    ));
                }
            };
            // Stream-time reads are the pure formulas over the raw ones.
            let pos = session.position().expect("position");
            assert_eq!(session.stream_position(), Some(stream_position(pos, start)));
            if let Some(dur) = session.duration() {
                assert_eq!(session.stream_edge(), Some(stream_edge(dur, start)));
                assert!(session.stream_edge().unwrap() >= session.stream_position().unwrap());
            }
            // Cache ranges read back quantized (250 ms steps), when mpv
            // names any this early.
            for &(s, e) in &session.cached_ranges().ranges {
                assert!(e > s, "range {s}..{e}");
                assert_eq!((s * 4.0).fract(), 0.0, "start {s} on a 250 ms step");
                assert_eq!((e * 4.0).fract(), 0.0, "end {e} on a 250 ms step");
            }
            // The live reopen reloads the same source in-session.
            assert!(session.reopen_live(1), "reopen_live on a loaded playlist");
            let deadline = Instant::now() + reopen_secs;
            let Backend::Sw(sw) = &mut session.0 else { unreachable!() };
            sw.loaded = false;
            loop {
                sw.poll();
                if sw.loaded {
                    let options = sw.engine.get_property::<String>("options/demuxer-lavf-o").unwrap();
                    assert!(options.contains("live_start_index=-1"), "{options}");
                    break;
                }
                if Instant::now() >= deadline {
                    return Attempt::Miss("live reopen timed out".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Attempt::Ready
        };

        match attempt(&playlist) {
            Attempt::Ready | Attempt::Skip => {}
            Attempt::Miss(first) => match attempt(&playlist) {
                Attempt::Ready | Attempt::Skip => {}
                Attempt::Miss(second) => {
                    panic!("live accessors never became ready (pace {pace:.2}): first: {first}; second: {second}")
                }
            },
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Silent engine smoke test: a real exported session on a
    /// generated clip (with an audio track, so the audio chain
    /// engages) must publish a frame with `ao == "null"` read back —
    /// proof by construction that no audio device was opened. The
    /// clip is rawvideo, so `hwdec-current` readback is exercised but
    /// legitimately empty. Degrades to a skip (vendor-test pattern)
    /// when ffmpeg or a DRM render node is unavailable.
    #[test]
    fn silent_exported_session_publishes_frame_with_null_ao() {
        let _guard = acquire_engine_guard();
        let dir = std::env::temp_dir().join(format!(
            "mpv-session-smoke-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let clip = dir.join("smoke.nut");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=red:size=64x32:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-vf",
                "pad=64:64:0:0:black",
                "-t",
                "1",
                "-c:v",
                "rawvideo",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&clip)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if !matches!(status, Ok(s) if s.success()) {
            eprintln!("skipping: ffmpeg unavailable or clip generation failed");
            return;
        }
        let waker: Waker = Arc::new(|| {});
        let mut session = match Session::open_exported(
            clip.to_string_lossy().into_owned(),
            Vec::new(),
            (64, 64),
            waker,
            SessionOptions::silent(),
        ) {
            Ok(session) => session,
            Err(e) => {
                eprintln!("skipping: exported backend unavailable: {e}");
                return;
            }
        };
        // Poll for the first published frame (bounded well under 10s).
        let deadline = Instant::now() + Duration::from_secs(8);
        while !session.has_frame() && Instant::now() < deadline {
            session.poll();
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            session.has_frame(),
            "no exported frame published within 8s (error: {:?})",
            session.take_error()
        );
        assert_eq!(
            session.audio_output(),
            "null",
            "silent session must read back ao=null (device never opened)"
        );
        #[cfg(target_os = "linux")]
        {
            let Backend::Exported(export) = &session.0 else {
                panic!("expected the Linux DMA-BUF backend");
            };
            for (key, expected) in [("target-prim", "bt.709"), ("target-trc", "srgb")] {
                assert_eq!(export.engine.get_property::<String>(key).unwrap(), expected, "{key}");
            }
            let (_, modifier, _) = session.frame_info().expect("published DMA-BUF layout");
            assert_ne!(modifier, 0x00ff_ffff_ffff_ffff, "implicit DMA-BUF layout");
        }
        // hwdec-current readback path works (empty for rawvideo).
        let _ = session.hwdec_current();
        // The settings property wrappers apply without erroring the
        // session (sub-scale/hwdec/sub-pos/glsl-shaders round-trips).
        session.set_sub_scale(1.5);
        session.set_hwdec("no");
        session.set_sub_pos(85.0);
        let _ = session.set_glsl_shaders("");
        session.poll();
        assert!(session.take_error().is_none(), "property setters must not error");
        let _ = std::fs::remove_file(&clip);
    }

    /// A chaptered, multi-track clip generated with ffmpeg (lavfi
    /// sources + an srt + ffmetadata chapters): Opening 0s,
    /// Chapter 2 5s, Ending 9s; two audio tracks (Japanese/English)
    /// and one subtitle track. `None` when ffmpeg cannot make it
    /// (the skip-if-unavailable pattern of the smoke test above).
    fn make_meta_clip(dir: &std::path::Path) -> Option<std::path::PathBuf> {
        let subs = dir.join("subs.srt");
        std::fs::write(&subs, "1\n00:00:00,000 --> 00:00:04,000\nHello\n").ok()?;
        let meta = dir.join("chapters.txt");
        std::fs::write(
            &meta,
            ";FFMETADATA1\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=5000\ntitle=Opening\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=5000\nEND=9000\ntitle=Chapter 2\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=9000\nEND=12000\ntitle=Ending\n",
        )
        .ok()?;
        let clip = dir.join("meta.mkv");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f", "lavfi", "-i", "color=red:size=64x32:rate=10",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=12",
                "-f", "lavfi", "-i", "sine=frequency=880:duration=12",
                "-i",
            ])
            .arg(&subs)
            .arg("-i")
            .arg(&meta)
            .args([
                "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s",
                "-map_metadata", "4",
                "-c:v", "mpeg4", "-c:a", "pcm_s16le", "-c:s", "srt",
                "-metadata:s:a:0", "title=Japanese",
                "-metadata:s:a:0", "language=jpn",
                "-metadata:s:a:1", "title=English",
                "-metadata:s:a:1", "language=eng",
                "-metadata:s:s:0", "title=Full subs",
                "-metadata:s:s:0", "language=eng",
                "-t", "12",
                "-f", "matroska",
            ])
            .arg(&clip)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if matches!(status, Ok(s) if s.success()) {
            Some(clip)
        } else {
            None
        }
    }

    fn check_meta_session(session: &mut Session, clip: &std::path::Path) {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut chapters = Vec::new();
        let mut tracks = Vec::new();
        while Instant::now() < deadline {
            session.poll();
            chapters = session.chapters();
            tracks = session.tracks();
            if chapters.len() == 3 && tracks.iter().filter(|t| t.ty == TrackKind::Audio).count() >= 2
                && tracks.iter().any(|t| t.ty == TrackKind::Sub)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            chapters.iter().map(|c| (c.title.as_str(), c.time)).collect::<Vec<_>>(),
            vec![("Opening", 0.0), ("Chapter 2", 5.0), ("Ending", 9.0)],
            "chapters of {} (error: {:?})",
            clip.display(),
            session.take_error()
        );
        let audios: Vec<&Track> = tracks.iter().filter(|t| t.ty == TrackKind::Audio).collect();
        assert_eq!(audios.len(), 2, "two audio tracks: {tracks:?}");
        assert!(audios.iter().any(|t| t.lang == "jpn" && t.title == "Japanese"), "{audios:?}");
        assert!(audios.iter().any(|t| t.lang == "eng"), "{audios:?}");
        let sub = tracks.iter().find(|t| t.ty == TrackKind::Sub).expect("a subtitle track");
        assert_eq!(sub.lang, "eng");
        assert!(session.tracks_ready(), "tracks settled after demux");

        // Selection goes through the expanded list: pick the second
        // audio and the subtitle, both stick.
        assert!(session.take_metadata_dirty());
        assert!(!session.take_metadata_dirty(), "unchanged lists should stay cached");
        let second_audio = audios[1].id;
        let sub_id = sub.id;
        session.select_track(TrackKind::Audio, Some(second_audio));
        session.select_track(TrackKind::Sub, Some(sub_id));
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            session.poll();
            let (aid, sid) = session.current_track_ids();
            if aid == Some(second_audio) && sid == Some(sub_id) && session.take_metadata_dirty() {
                break;
            }
            assert!(Instant::now() < deadline, "track selection did not stick: aid={aid:?} sid={sid:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        let tracks = session.tracks();
        assert!(tracks.iter().find(|t| t.ty == TrackKind::Sub).unwrap().selected);
        session.select_track(TrackKind::Sub, None);
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            session.poll();
            if session.current_track_ids().1.is_none()
                && !session.tracks().iter().filter(|t| t.ty == TrackKind::Sub).any(|t| t.selected)
            {
                break;
            }
            assert!(Instant::now() < deadline, "subtitles-off did not stick");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn external_subtitle_attaches_after_load_and_restores_selection() {
        let _guard = acquire_engine_guard();
        let dir = std::env::temp_dir().join(format!("mpv-session-sub-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let Some(clip) = make_meta_clip(&dir) else {
            eprintln!("skipping: clip generation failed");
            return;
        };
        let sub = dir.join("external.srt");
        std::fs::write(&sub, "1\n00:00:01,000 --> 00:00:02,000\nHello\n").unwrap();
        let mut session = Session::open_sw(clip.to_string_lossy().into_owned(), vec![], (64, 64),
            Arc::new(|| {}), SessionOptions::silent()).unwrap();
        session.attach_subtitles(vec![ExternalSubtitle {
            index: 18, url: sub.to_string_lossy().into_owned(), title: "Spanish".into(), language: "spa".into(),
        }], Some(18));
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            session.poll();
            if let Some(&(id, index)) = session.external_subtitle_ids().first() {
                assert_eq!(index, 18);
                if session.current_track_ids().1 == Some(id) {
                    assert!(session.tracks().iter().any(|t| t.external && t.id == id && t.ty == TrackKind::Sub));
                    break;
                }
            }
            assert!(Instant::now() < deadline, "external track did not load");
            std::thread::sleep(Duration::from_millis(20));
        }
        let external = session.external_subtitle_ids()[0].0;
        let embedded = session.tracks().iter()
            .find(|t| !t.external && t.ty == TrackKind::Sub)
            .expect("generated clip has subtitles").id;
        for choice in [Some(external), None, Some(embedded)] {
            session.select_track(TrackKind::Sub, choice);
            assert_eq!(session.current_track_ids().1, choice);
            assert!(session.reload_local_subtitle(18));
            session.poll();
            assert_eq!(session.current_track_ids().1, choice);
        }
        session.select_track(TrackKind::Sub, Some(external));
        assert_eq!(session.current_track_ids().1, Some(external));
        assert!(session.reload());
        assert!(session.external_subtitle_ids().is_empty());
        let deadline = Instant::now() + Duration::from_secs(8);
        while session.subtitles_pending() {
            session.poll();
            assert!(Instant::now() < deadline, "subtitle reload timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(session.external_subtitle_ids().len(), 1);
        assert_eq!(session.tracks().iter().filter(|t| t.external && t.ty == TrackKind::Sub).count(), 1);
        drop(session);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Chapters + tracks through the expanded-property read path on
    /// a real generated clip (both backends share the reader; the
    /// software backend runs headless here, the exported one skips
    /// without a DRM node).
    #[test]
    fn chapters_and_tracks_from_generated_clip() {
        let _guard = acquire_engine_guard();
        let dir = std::env::temp_dir().join(format!("mpv-session-meta-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let Some(clip) = make_meta_clip(&dir) else {
            eprintln!("skipping: ffmpeg unavailable or clip generation failed");
            return;
        };
        let waker: Waker = Arc::new(|| {});
        match Session::open_sw(
            clip.to_string_lossy().into_owned(),
            Vec::new(),
            (64, 64),
            waker.clone(),
            SessionOptions::silent(),
        ) {
            Ok(mut session) => check_meta_session(&mut session, &clip),
            Err(e) => eprintln!("skipping: sw backend unavailable: {e}"),
        }
        match Session::open_exported(
            clip.to_string_lossy().into_owned(),
            Vec::new(),
            (64, 64),
            waker,
            SessionOptions::silent(),
        ) {
            Ok(mut session) => check_meta_session(&mut session, &clip),
            Err(e) => eprintln!("skipping: exported backend unavailable: {e}"),
        }
        let _ = std::fs::remove_file(&clip);
    }

    /// `glsl-shaders` through the exported backend, end to end: a
    /// generated clip paused on one frame, a tiny invert shader
    /// written by the test (no app assets in this shared crate).
    /// The read-back is mpv's string form of the list; the shader
    /// visibly applies (screenshot pixels change, and clearing
    /// restores the exact frame); a broken shader still reads back
    /// as set but surfaces through `take_shader_error`. Degrades to
    /// a skip when ffmpeg or the exported backend is unavailable.
    #[test]
    fn glsl_shaders_apply_and_report_errors_on_exported() {
        let _guard = acquire_engine_guard();
        let dir =
            std::env::temp_dir().join(format!("mpv-session-glsl-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let clip = dir.join("testsrc2.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=5:duration=3",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&clip)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if !matches!(status, Ok(s) if s.success()) {
            eprintln!("skipping: ffmpeg unavailable");
            return;
        }
        let waker: Waker = Arc::new(|| {});
        let mut session = match Session::open_exported(
            clip.to_string_lossy().into_owned(),
            Vec::new(),
            (320, 240),
            waker,
            SessionOptions::silent(),
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("skipping: exported backend unavailable: {e}");
                return;
            }
        };
        let deadline = Instant::now() + Duration::from_secs(8);
        while !session.has_frame() && Instant::now() < deadline {
            session.poll();
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(session.has_frame(), "frame expected (error: {:?})", session.take_error());
        // Freeze one frame so screenshots compare deterministically.
        session.pause();
        session.seek(0.6);
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            session.poll();
            if session.position().is_some_and(|p| p >= 0.55) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        session.poll();
        let shot = |session: &mut Session, name: &str| -> Vec<u8> {
            let path = dir.join(format!("{name}.png"));
            assert!(session.screenshot_to_file(&path.to_string_lossy()), "screenshot {name}");
            let mut last = 0usize;
            for _ in 0..50 {
                std::thread::sleep(Duration::from_millis(100));
                let n = std::fs::metadata(&path).map(|m| m.len() as usize).unwrap_or(0);
                if n > 0 && n == last {
                    break;
                }
                last = n;
            }
            std::fs::read(&path).expect("png readable")
        };
        let settle = |session: &mut Session| {
            let until = Instant::now() + Duration::from_secs(2);
            while Instant::now() < until {
                session.poll();
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        let none = shot(&mut session, "none");
        let invert = dir.join("invert.glsl");
        std::fs::write(
            &invert,
            "//!DESC invert (test)\n//!HOOK MAIN\n//!BIND MAIN\n\
             vec4 hook() { vec4 c = MAIN_tex(MAIN_pos); return vec4(1.0 - c.rgb, c.a); }\n",
        )
        .unwrap();
        let invert_path = invert.to_string_lossy().into_owned();
        let got = session.set_glsl_shaders(&invert_path);
        assert_eq!(
            got.as_deref(),
            Some(invert_path.as_str()),
            "read-back is the set list (one path: exact)"
        );
        settle(&mut session);
        let inverted = shot(&mut session, "invert");
        assert_ne!(inverted, none, "the shader visibly applies on the exported path");
        assert_eq!(session.glsl_shaders().as_deref(), Some(invert_path.as_str()));
        let got = session.set_glsl_shaders("");
        assert_eq!(got.as_deref(), Some(""), "cleared reads back empty");
        settle(&mut session);
        assert_eq!(shot(&mut session, "cleared"), none, "clearing restores the frame");
        // A broken shader: property takes, compile fails — the log
        // is the only signal, surfaced by take_shader_error.
        let broken = dir.join("broken.glsl");
        std::fs::write(
            &broken,
            "//!DESC broken\n//!HOOK MAIN\n//!BIND MAIN\nvec4 hook() { return vec4(1.0, 2.0, ; }\n",
        )
        .unwrap();
        let got = session.set_glsl_shaders(&broken.to_string_lossy());
        assert!(got.is_some(), "broken shader still reads back as set");
        let mut shader_err = None;
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            session.poll();
            if let Some(e) = session.take_shader_error() {
                shader_err = Some(e);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(shader_err.is_some(), "broken shader surfaces via take_shader_error");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
