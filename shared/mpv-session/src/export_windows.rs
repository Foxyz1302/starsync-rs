//! One libmpv session on the Windows exported-frame backend: engine,
//! hidden WGL render thread inside mpv-engine, and the shared D3D11
//! texture -> Rune `NativeSurface::push_shared` handoff. Structure
//! mirrors `export_session.rs` (Linux dmabuf) with the platform
//! currency swapped: pool frames arrive as `ExportedFrame`s whose
//! backing shared NT handle (`shared_handle()`, DXGI_FORMAT
//! B8G8R8A8_UNORM) names a texture Rune imports on its D3D12 device
//! (one GPU copy into Rune's pooled target on first draw — pin
//! `rune-media` native_surface/windows docs).
//!
//! Handle ownership is the one sharp edge. mpv-engine's
//! `SurfaceBuffer` OWNS the NT handle and closes it on drop, while
//! Rune's `SharedTexture::from_nt_handle` takes ownership of an
//! `OwnedHandle` and closes it too — handing Rune the borrowed
//! handle would double-close (and could close a recycled handle
//! value). The pin's own docs name the intended source: a handle
//! duplicated via `DuplicateHandle`. So per pool buffer we
//! duplicate ONCE (std `BorrowedHandle::try_clone_to_owned`, which
//! is DuplicateHandle inside std) and cache a prototype
//! `SharedTexture` keyed by (handle value, size, dxgi format);
//! per frame we clone the prototype (shared `Arc<OwnedHandle>` —
//! Rune's importer cache keys on that Arc, so the D3D12 open is
//! reused) and attach `on_release` carrying the `ExportedFrame`:
//! released means Rune's copy finished (or the frame was dropped /
//! superseded / cleared), which is exactly the Linux
//! `Dmabuf::on_read` -> `presented()` contract. Cloning a
//! SharedTexture and attaching on_release on the clone does not
//! disturb the prototype's (empty) slot — pin release semantics.
//!
//! hwdec stays `auto-safe`: under the WGL interop export mpv picks
//! copy-back d3d11va/dxva2 variants (expected `hwdec-current`
//! values, unverifiable without a Windows box).
#![allow(unsafe_code)]

use std::collections::HashMap;
use std::os::windows::io::{BorrowedHandle, OwnedHandle};
use std::sync::Arc;

use mpv_engine::{Engine, ExportOptions, ExportedFrame};
use rune::native_surface::windows::SharedTexture;
use rune::native_surface::Format;
use rune::{NativeSurface, Waker};

use crate::is_stream_source;
use crate::meta::{self, Chapter, Track, TrackKind};
use crate::size::fit_render_size_capped;

/// Identity of one pool buffer, for caching its prototype
/// `SharedTexture`: the NT handle value (stable while the pool
/// buffer lives; mpv-engine owns it) plus the layout tuple, so a
/// reused handle value after a resize is harmless (the cache is
/// also bounded-FIFO evicted like the Linux one).
type BufferKey = (usize, u32, u32, u32);

/// Per-buffer diagnostics are env-gated (`STARSYNC_DMABUF_LOG=1`,
/// the same switch as the Linux backend).
fn shared_log() -> bool {
    static LOG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LOG.get_or_init(|| {
        std::env::var("STARSYNC_DMABUF_LOG")
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false)
    })
}

fn buffer_key(frame: &ExportedFrame) -> BufferKey {
    (
        frame.shared_handle() as usize,
        frame.width(),
        frame.height(),
        frame.dxgi_format(),
    )
}

/// Duplicate mpv-engine's borrowed shared NT handle into an owned
/// one Rune may close. The raw handle is valid while `frame` lives
/// (the caller holds it across this call, and the pool buffer owns
/// the handle for its whole pool life beyond that).
fn duplicate_handle(frame: &ExportedFrame) -> Result<OwnedHandle, String> {
    let raw = frame.shared_handle();
    if raw.is_null() || raw as isize == -1 {
        return Err("mpv shared NT handle is null/invalid".to_owned());
    }
    // SAFETY: `raw` is the live shared NT handle of the pool buffer
    // backing `frame` (mpv-engine `SurfaceBuffer::handle`, closed
    // only when that buffer drops — it outlives this borrow);
    // `frame` is alive for the whole call. We only duplicate it;
    // ownership stays with mpv-engine.
    let borrowed = unsafe { BorrowedHandle::borrow_raw(raw) };
    borrowed
        .try_clone_to_owned()
        .map_err(|e| format!("duplicate shared NT handle failed: {e}"))
}

/// The Rune `Format` for an mpv-engine dxgi format (`87` =
/// DXGI_FORMAT_B8G8R8A8_UNORM is the only format this backend
/// allocates).
fn rune_format(dxgi_format: u32) -> Result<Format, String> {
    match dxgi_format {
        87 => Ok(Format::Bgra),
        other => Err(format!(
            "unsupported dxgi format {other} from mpv export (want 87 BGRA8_UNORM)"
        )),
    }
}

/// One playing source. `poll` moves the newest exported frame into
/// the `NativeSurface`; transport calls go straight to mpv.
pub(crate) struct ExportSession {
    pub(super) engine: Arc<Engine>,
    surface: NativeSurface,
    /// Prototype shared textures per pool buffer (no `on_release`
    /// attached; clones get one per frame).
    buffers: HashMap<BufferKey, SharedTexture>,
    /// Insertion order of `buffers` keys (bounded retention:
    /// oldest evicted past the cap, across resizes — the layout
    /// tuple in each key makes stale-size entries inert).
    buffer_order: std::collections::VecDeque<BufferKey>,
    frame_id: u64,
    size: (u32, u32),
    /// (dxgi_format, 0, 0) of the newest pushed frame (the Linux
    /// (fourcc, modifier, stride) triple has no Windows analog).
    frame_info: Option<(u32, u64, u32)>,
    source_size: Option<(u32, u32)>,
    target: (u32, u32),
    render_cap: bool,
    export_size: (u32, u32),
    paused: bool,
    volume: f64,
    muted: bool,
    rate: f64,
    error: Option<String>,
    /// First `libmpv_render` error log since the last drain (a
    /// shader that failed in mpv); see `take_shader_error`.
    shader_error: Option<String>,
    logged_first_frame: bool,
    /// A `reopen_live` is in flight: restore the usual
    /// `live_start_index` once the reopened media reports a position.
    live_restore: std::cell::Cell<bool>,
    /// The source opened (load + headers).
    opened: Option<(String, Vec<(String, String)>)>,
}

impl ExportSession {
    /// Build the engine, attach the exported renderer, load `source`.
    /// No software fallback: an export attach failure is an error the
    /// caller shows in the status line (same policy as Linux).
    pub fn open(
        source: String,
        headers: Vec<(String, String)>,
        target: (u32, u32),
        waker: Waker,
        options: crate::SessionOptions,
    ) -> Result<Self, String> {
        let is_stream = is_stream_source(&source);
        let lavf_live_open = crate::live_start_option(crate::LIVE_OPEN_SEGMENTS);
        let mut builder = Engine::video()
            .property("config", "no")
            .property("ytdl", "no")
            .property("vo", "libmpv")
            .property("hwdec", "auto-safe")
            .property("keep-open", "always")
            .property("video-sync", "desync")
            .property("volume-max", "150")
            .property("cache-secs", "30")
            .property("demuxer-max-bytes", "64MiB")
            .property("demuxer-lavf-o", &lavf_live_open);
        if !options.audio {
            builder = builder.property("ao", "null");
        }
        if is_stream {
            builder = if options.live {
                builder
                    .property("cache", "yes")
                    .property("cache-pause", "no")
            } else {
                builder
                    .property("cache", "yes")
                    .property("cache-pause", "yes")
                    .property("cache-pause-wait", "0.5")
                    .property("cache-pause-initial", "yes")
            };
        } else {
            // A paused local source must cross the room’s four-second
            // readiness threshold before either client can start.
            builder = builder.property("cache", "no").property("demuxer-readahead-secs", "8");
        }
        let engine = Arc::new(
            builder
                .build()
                .map_err(|e| format!("mpv init failed: {e}"))?,
        );
        let surface = NativeSurface::new();
        surface.set_waker(waker.clone());
        let ui_wake = Arc::new(std::sync::Mutex::new(Some(waker)));
        let initial = if target.0 >= 2 && target.1 >= 2 {
            target
        } else {
            (1280, 720)
        };
        engine
            .attach_exported_render(
                ExportOptions::new(initial.0, initial.1).pool_size(4),
                move || {
                    let wake = ui_wake
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(wake) = wake {
                        wake();
                    }
                },
            )
            .map_err(|e| format!("mpv export attach failed: {e}"))?;
        if is_stream {
            let _ = engine.set_property("user-agent", "Starsync/0.1");
            let fields = headers
                .iter()
                .filter(|(name, value)| !name.contains(',') && !value.contains(','))
                .map(|(name, value)| format!("{name}: {value}"))
                .collect::<Vec<_>>()
                .join(",");
            if !fields.is_empty() {
                let _ = engine.set_property("http-header-fields", fields);
            }
        }
        if options.start_paused {
            engine.load_paused(&source)
        } else {
            engine.load(&source)
        }
        .map_err(|_| "mpv load failed".to_owned())?;

        let mut session = Self {
            engine,
            surface,
            buffers: HashMap::new(),
            buffer_order: std::collections::VecDeque::new(),
            frame_id: 0,
            size: (0, 0),
            frame_info: None,
            source_size: None,
            target: (0, 0),
            render_cap: true,
            export_size: initial,
            paused: options.start_paused,
            volume: 100.0,
            muted: false,
            rate: 1.0,
            error: None,
            shader_error: None,
            logged_first_frame: false,
            live_restore: std::cell::Cell::new(false),
            opened: Some((source.clone(), headers.clone())),
        };
        session.set_volume(100.0);
        session.set_target(target);
        Ok(session)
    }

    pub fn surface(&self) -> &NativeSurface {
        &self.surface
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    #[allow(dead_code)]
    pub fn has_frame(&self) -> bool {
        self.size().0 > 0
    }

    /// `(dxgi_format, 0, 0)` of the newest pushed frame, if any.
    pub fn frame_info(&self) -> Option<(u32, u64, u32)> {
        self.frame_info
    }

    pub fn play(&mut self) {
        self.paused = false;
        let _ = self.engine.set_paused(false);
    }

    pub fn pause(&mut self) {
        self.paused = true;
        let _ = self.engine.set_paused(true);
    }

    #[allow(dead_code)]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Absolute seek in seconds.
    pub fn seek(&self, secs: f64) {
        let _ = self.engine.seek_absolute(secs.max(0.0));
    }

    pub fn set_rate(&mut self, rate: f64) {
        self.rate = rate.clamp(0.25, 4.0);
        let _ = self.engine.set_property("speed", self.rate);
    }

    #[allow(dead_code)]
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Volume 0..=150 (percent; above 100 boosts, `volume-max=150` above).
    pub fn set_volume(&mut self, volume: f64) {
        self.volume = volume.clamp(0.0, 150.0);
        let _ = self.engine.set_volume(self.volume);
    }

    #[allow(dead_code)]
    pub fn volume(&self) -> f64 {
        self.volume
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        let _ = self.engine.set_muted(muted);
    }

    #[allow(dead_code)]
    pub fn muted(&self) -> bool {
        self.muted
    }

    /// Select the audio track by mpv id (`aid`).
    pub fn set_audio_track(&mut self, aid: i64) {
        let _ = self.engine.set_property("aid", aid);
    }

    /// Select the subtitle track by mpv id (`sid`); `None` turns
    /// subtitles off.
    pub fn set_subtitle_track(&mut self, sid: Option<i64>) {
        match sid {
            Some(id) => {
                let _ = self.engine.set_property("sid", id);
            }
            None => {
                let _ = self.engine.set_property("sid", "no");
            }
        }
    }

    /// The currently selected mpv track ids (`aid`, `sid`); `None`
    /// where mpv reports none/off (or the property is unreadable,
    /// e.g. `sid=no`).
    pub fn current_track_ids(&self) -> (Option<i64>, Option<i64>) {
        (
            self.engine.get_property::<i64>("aid").ok(),
            self.engine.get_property::<i64>("sid").ok(),
        )
    }

    /// The playing source's chapters (see `meta` module docs for
    /// the read path and cost).
    pub fn chapters(&self) -> Vec<Chapter> {
        meta::read_chapters(&self.engine)
    }

    /// The playing source's audio/subtitle tracks.
    pub fn tracks(&self) -> Vec<Track> {
        meta::read_tracks(&self.engine)
    }

    /// Select a track by kind+id; for subtitles `None` turns them
    /// off; for audio `None` changes nothing.
    pub fn select_track(&mut self, ty: TrackKind, id: Option<i64>) {
        match ty {
            TrackKind::Audio => {
                if let Some(id) = id {
                    self.set_audio_track(id);
                }
            }
            TrackKind::Sub => self.set_subtitle_track(id),
        }
    }

    pub fn opened_load(&self) -> Option<&(String, Vec<(String, String)>)> {
        self.opened.as_ref()
    }

    pub fn set_property_str(&self, name: &str, value: &str) {
        let _ = self.engine.set_property(name, value);
    }

    /// Reopen the current source from the top (mpv `loadfile` of
    /// its own `path` property; Dart `reloadVideo`). Best-effort.
    pub fn reload(&self) -> bool {
        match self.engine.get_property::<String>("path") {
            Ok(path) if !path.is_empty() => self
                .engine
                .command("loadfile", &[path.as_str()])
                .is_ok(),
            _ => false,
        }
    }

    pub fn screenshot_to_file(&self, path: &str) -> bool {
        self.screenshot_to_file_mode(path, "video")
    }

    pub fn screenshot_to_file_mode(&self, path: &str, mode: &str) -> bool {
        self.engine
            .command("screenshot-to-file", &[path, mode])
            .is_ok()
    }

    pub fn seeking(&self) -> bool {
        self.engine.get_property::<bool>("seeking").unwrap_or(false)
    }

    pub fn position(&self) -> Option<f64> {
        self.engine
            .get_property::<f64>("time-pos")
            .ok()
            .filter(|value| value.is_finite())
    }

    pub fn duration(&self) -> Option<f64> {
        self.engine
            .get_property::<f64>("duration")
            .ok()
            .filter(|value| value.is_finite() && *value > 0.0)
    }

    /// The start time reported by the demuxer (`demuxer-start-time`),
    /// finite only.
    pub fn stream_start(&self) -> Option<f64> {
        self.engine
            .get_property::<f64>("demuxer-start-time")
            .ok()
            .filter(|value| value.is_finite())
    }

    /// Whether mpv stopped at the end of what it had (`eof-reached`).
    pub fn completed(&self) -> bool {
        self.engine.get_property::<bool>("eof-reached").unwrap_or(false)
    }

    /// The demuxer cache's seekable ranges in player time
    /// (`demuxer-cache-state` expanded properties).
    pub fn cached_ranges(&self) -> crate::CacheRanges {
        meta::read_cache_ranges(&self.engine)
    }

    /// Reopen the current source [segments] behind its live edge in
    /// this same session; the usual option is restored by `poll`
    /// once the reopened media reports a position.
    pub fn reopen_live(&self, segments: i64) -> bool {
        let _ = self
            .engine
            .set_property("demuxer-lavf-o", crate::live_start_option(segments));
        match self.engine.get_property::<String>("path") {
            Ok(path) if !path.is_empty() => {
                let ok = self.engine.command("loadfile", &[path.as_str()]).is_ok();
                if ok {
                    self.live_restore.set(true);
                }
                ok
            }
            _ => false,
        }
    }

    /// Seconds of demuxer cache ahead of the playhead:
    /// `max(0, demuxer-cache-time - position)`, 0 when either is unavailable.
    pub fn buffered_secs(&self) -> f64 {
        let (Some(position), Ok(cache_time)) = (
            self.position(),
            self.engine.get_property::<f64>("demuxer-cache-time"),
        ) else {
            return 0.0;
        };
        if cache_time.is_finite() {
            (cache_time - position).max(0.0)
        } else {
            0.0
        }
    }

    /// The decoder mpv actually engaged (`hwdec-current`); empty until
    /// the first frame configures the video chain.
    /// The `ao` driver mpv actually opened ("null" when silent).
    pub fn audio_output(&self) -> String {
        self.engine
            .get_property::<String>("ao")
            .unwrap_or_default()
    }

    pub fn hwdec_current(&self) -> String {
        self.engine
            .get_property::<String>("hwdec-current")
            .unwrap_or_default()
    }

    pub fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    pub fn glsl_shaders(&self) -> Option<String> {
        self.engine.get_property::<String>("glsl-shaders").ok()
    }

    pub fn take_shader_error(&mut self) -> Option<String> {
        self.shader_error.take()
    }

    pub fn set_target(&mut self, destination: (u32, u32)) {
        if destination == self.target {
            return;
        }
        self.target = destination;
        self.recompute_size();
    }

    /// Cap the render size at 1080p-class (`true`, the default) or
    /// render at screen size ("sharp video").
    pub fn set_render_cap(&mut self, capped: bool) {
        if capped == self.render_cap {
            return;
        }
        self.render_cap = capped;
        self.recompute_size();
    }


    fn recompute_size(&mut self) {
        let size = fit_render_size_capped(self.target, self.source_size, self.render_cap);
        if size == self.export_size || size.0 < 2 || size.1 < 2 {
            return;
        }
        if shared_log() {
            eprintln!(
                "mpv-session: render size target={:?} source={:?} capped={} export={size:?}",
                self.target, self.source_size, self.render_cap
            );
        }
        self.export_size = size;
        // Prototype cache survives resizes (bounded FIFO): keys carry
        // the full layout tuple, so stale-size entries are inert.
        if let Err(e) = self.engine.set_export_size(size.0, size.1) {
            self.error = Some(format!("mpv export resize failed: {e}"));
        }
    }

    /// Drain the newest published frame into the surface. True when a
    /// frame was pushed (the picture changed). Errors land in `error`
    /// for the status line and are logged; the frame is dropped back
    /// to the pool either way.
    pub fn poll(&mut self) -> bool {
        if self.live_restore.get() && self.position().is_some() {
            self.live_restore.set(false);
            let _ = self.engine.set_property(
                "demuxer-lavf-o",
                crate::live_start_option(crate::LIVE_OPEN_SEGMENTS),
            );
        }
        for event in self.engine.pump_events() {
            match event {
                mpv_engine::PlaybackEvent::Failed { message, .. } => {
                    self.error = Some(message);
                }
                mpv_engine::PlaybackEvent::Log { prefix, level, text }
                    if prefix == "libmpv_render" && level == "error" =>
                {
                    if self.shader_error.is_none() {
                        self.shader_error = Some(text.trim().to_owned());
                    }
                }
                _ => {}
            }
        }
        if self.source_size.is_none() {
            if let Ok(width) = self.engine.get_property::<i64>("dwidth") {
                if let Ok(height) = self.engine.get_property::<i64>("dheight") {
                    if width > 0 && height > 0 {
                        self.source_size = Some((width as u32, height as u32));
                        self.recompute_size();
                    }
                }
            }
        }
        // Latest-wins: intermediates return to the pool unpushed.
        let mut newest: Option<ExportedFrame> = None;
        loop {
            match self.engine.acquire_frame() {
                Ok(Some(frame)) => newest = Some(frame),
                Ok(None) => break,
                Err(e) => {
                    self.error = Some(format!("mpv acquire_frame failed: {e}"));
                    break;
                }
            }
        }
        let Some(frame) = newest else {
            return false;
        };
        let (width, height) = (frame.width(), frame.height());
        let dxgi = frame.dxgi_format();
        let info = (dxgi, 0, 0);
        let key = buffer_key(&frame);
        let cached = self.buffers.contains_key(&key);
        let prototype = match self.buffers.get(&key) {
            Some(proto) => proto.clone(),
            None => {
                let format = match rune_format(dxgi) {
                    Ok(format) => format,
                    Err(msg) => {
                        eprintln!("mpv-session: {msg}");
                        self.error = Some(msg);
                        return false;
                    }
                };
                let owned = match duplicate_handle(&frame) {
                    Ok(handle) => handle,
                    Err(msg) => {
                        eprintln!("mpv-session: {msg}");
                        self.error = Some(msg);
                        return false;
                    }
                };
                match SharedTexture::from_nt_handle(owned, width, height, format) {
                    Ok(proto) => {
                        self.buffers.insert(key, proto.clone());
                        self.buffer_order.push_back(key);
                        while self.buffer_order.len() > 32 {
                            match self.buffer_order.pop_front() {
                                Some(old) => {
                                    self.buffers.remove(&old);
                                }
                                None => break,
                            }
                        }
                        if shared_log() {
                            eprintln!(
                                "mpv-session: new shared texture key={key:?} ({width}x{height} dxgi={dxgi})"
                            );
                        }
                        proto
                    }
                    Err(e) => {
                        let msg = format!(
                            "shared texture rejected by Rune: {e} (dxgi={dxgi} {width}x{height})"
                        );
                        eprintln!("mpv-session: {msg}");
                        self.error = Some(msg);
                        return false;
                    }
                }
            }
        };
        if !self.logged_first_frame {
            self.logged_first_frame = true;
            if shared_log() {
                eprintln!(
                    "mpv-session: export frame {width}x{height} dxgi={dxgi} buffer_key={key:?} cached={cached}"
                );
            }
        }
        self.frame_id += 1;
        let frame_id = self.frame_id;
        // The ExportedFrame moves into on_release: the pool slot is
        // only released (presented) after Rune's D3D12 copy of the
        // shared texture completes — or immediately if the frame is
        // dropped/superseded/cleared before being drawn (pin
        // SharedTexture::on_release docs). If Rune never draws this
        // frame, the callback still runs on drop and the frame's own
        // Drop returns the slot (presented() is idempotent-safe:
        // it only flags a swap report).
        let texture = prototype.on_release(move || {
            frame.presented();
        });
        match self.surface.push_shared(texture, frame_id) {
            Ok(()) => {
                self.size = (width, height);
                self.frame_info = Some(info);
                true
            }
            Err(e) => {
                let msg = format!("push_shared failed: {e}");
                eprintln!("mpv-session: {msg}");
                self.error = Some(msg);
                false
            }
        }
    }
}

impl Drop for ExportSession {
    fn drop(&mut self) {
        // Release the surface's frame first (its on_release closure
        // holds an ExportedFrame), then detach: dropping the engine
        // joins mpv-engine's render thread with its GL context current.
        self.surface.clear();
        self.engine.detach_render();
    }
}
