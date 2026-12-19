//! One libmpv session on the exported-frame backend: engine, hidden GL
//! render thread inside mpv-engine, and the DMA-BUF -> Rune
//! `NativeSurface` handoff. There is no render worker thread of ours:
//! `attach_exported_render`'s callback fires after each publish on
//! mpv-engine's own thread, and `poll` (UI thread) drains the newest
//! published frame with `acquire_frame` (latest-wins inside the pool).

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};

use mpv_engine::{Engine, ExportOptions, ExportedFrame};
use rune::native_surface::linux::{
    DRM_FORMAT_ABGR2101010, DRM_FORMAT_MOD_LINEAR, Dmabuf, DmabufBuffer, DmabufPlane,
    import_formats, import_target,
};
use rune::{NativeSurface, Waker};

use crate::is_stream_source;
use crate::meta::{self, Chapter, Track, TrackKind};
use crate::size::fit_render_size_capped;

/// Identity of one pool buffer, for caching its `Arc<DmabufBuffer>` so
/// Rune's importer imports each pool allocation once instead of per
/// frame. Keyed on the pool fd's live identity (raw fd + dev/inode of
/// the dmabuf) plus the full layout tuple: the fd and inode stay stable
/// while the pool buffer lives, and the layout fields make a recycled
/// fd number after a resize harmless (the cache is also cleared on
/// resize).
type BufferKey = (i32, u64, u64, u32, u32, u32, u64, u32, u32);

/// Per-buffer / render-size diagnostics are env-gated
/// (`STARSYNC_DMABUF_LOG=1`): at 60fps the unconditional lines were
/// log spam in normal use (owner windowed log).
fn dmabuf_log() -> bool {
    static LOG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LOG.get_or_init(|| {
        std::env::var("STARSYNC_DMABUF_LOG")
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false)
    })
}

fn buffer_key(frame: &ExportedFrame) -> BufferKey {
    let raw = frame.dma_buf_fd().as_raw_fd();
    let (dev, ino) = std::fs::metadata(format!("/proc/self/fd/{raw}"))
        .map(|m| (m.dev(), m.ino()))
        .unwrap_or((u64::MAX, 0));
    (
        raw,
        dev,
        ino,
        frame.width(),
        frame.height(),
        frame.fourcc(),
        frame.modifier(),
        frame.stride(),
        frame.plane_offset(),
    )
}

/// One playing source. `poll` moves the newest exported frame into the
/// `NativeSurface`; transport calls go straight to mpv.
pub(crate) struct ExportSession {
    /// Only AB30 frames rendered after switching mpv targets carry PQ.
    pq: bool,
    hdr_capable: Option<bool>,
    inverse_tone_mapping: bool,
    // libmpv reloads glsl-shaders by path when the Anime4K chain changes.
    expansion: Option<tempfile::TempPath>,
    pub(super) engine: Arc<Engine>,
    surface: NativeSurface,
    buffers: HashMap<BufferKey, Arc<DmabufBuffer>>,
    /// Insertion order of `buffers` keys (bounded retention:
    /// oldest evicted past the cap, across resizes — the layout
    /// tuple in each key makes stale-size entries inert).
    buffer_order: std::collections::VecDeque<BufferKey>,
    frame_id: u64,
    size: (u32, u32),
    /// (fourcc, modifier, stride) of the newest pushed frame.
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
    import_target_seen: Option<String>,
    /// Errors reported from Rune threads via `Dmabuf::on_read`,
    /// drained into `error` by `poll`.
    read_errors: Arc<Mutex<Option<String>>>,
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
    /// caller shows in the status line (owner's GPU-mandatory spike).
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
            // Embedded determinism: never let the user's mpv.conf
            // alter hwdec/ao/cache/vo (crate docs). System fontconfig
            // fonts for subtitles are unaffected by config=no.
            .property("config", "no")
            // Pages are resolved by the app's own yt-dlp, never by
            // mpv's Lua hook (crate docs).
            .property("ytdl", "no")
            .property("vo", "libmpv")
            // Rune samples our AR24/XR24 DMA-BUF as sRGB. libmpv has
            // no window profile here and auto can encode tone-mapped
            // PQ as gamma 2.2 instead. Match the consumer for both SDR
            // and tone-mapped HDR until a PQ target is negotiated.
            .property("target-prim", "bt.709")
            .property("target-trc", "srgb")
            .property("hwdec", "auto-safe")
            .property("keep-open", "always")
            // No display link drives the exported renderer; desync lets
            // the playback clock follow wall time (fallback spike's
            // software-renderer setup).
            .property("video-sync", "desync")
            // mpv caps `volume` at `volume-max` (130 by default); the
            // transport exposes 0..=150.
            .property("volume-max", "150")
            .property("cache-secs", "30")
            .property("demuxer-max-bytes", "64MiB")
            // A live HLS stream opens LIVE_OPEN_SEGMENTS behind its
            // edge (the app pins this on every player; other formats
            // ignore the option).
            .property("demuxer-lavf-o", &lavf_live_open);
        if !options.audio {
            // Set before init/load so no audio device is ever opened.
            builder = builder.property("ao", "null");
        }
        if is_stream {
            builder = if options.live {
                // A live player is always near its cache's end;
                // cache-pause would stall it there waiting for
                // buffer that is the stream itself.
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
        let ui_wake = Arc::new(Mutex::new(Some(waker)));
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
            pq: false,
            hdr_capable: None,
            inverse_tone_mapping: false,
            expansion: None,
            target: (0, 0),
            render_cap: true,
            export_size: initial,
            paused: options.start_paused,
            volume: 100.0,
            muted: false,
            rate: 1.0,
            error: None,
            shader_error: None,
            import_target_seen: None,
            read_errors: Arc::new(Mutex::new(None)),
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

    #[allow(dead_code)] // facade exposes has_frame via size()
    pub fn has_frame(&self) -> bool {
        self.size().0 > 0
    }

    /// `(fourcc, modifier, stride)` of the newest pushed frame, if any.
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
        if name == "glsl-shaders"
            && let Some(path) = self.expansion.as_deref()
        {
            let separator = if value.is_empty() { "" } else { ":" };
            let _ = self
                .engine
                .set_property(name, format!("{value}{separator}{}", path.display()));
        } else {
            let _ = self.engine.set_property(name, value);
        }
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
        let list = self.engine.get_property::<String>("glsl-shaders").ok()?;
        // The settings UI validates the Anime4K chain independently.
        if let Some(path) = self.expansion.as_deref()
            && let Some(prefix) = list.strip_suffix(path.to_str()?)
        {
            return Some(prefix.trim_end_matches([',', ':', ';']).to_owned());
        }
        Some(list)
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

    pub fn set_inverse_tone_mapping(&mut self, enabled: bool) {
        if enabled != self.inverse_tone_mapping {
            self.inverse_tone_mapping = enabled;
            // Wake a paused renderer so the next poll can renegotiate.
            self.engine.set_export_10bit(self.pq);
        }
    }

    fn expand_sdr(&mut self, enable: bool) -> bool {
        use std::io::Write;
        if !enable {
            if let Some(path) = self.expansion.take() {
                let _ = self.engine.command(
                    "change-list",
                    &["glsl-shaders", "remove", &path.to_string_lossy()],
                );
            }
            return false;
        }
        if self.expansion.is_some() {
            return true;
        }
        let install = || {
            let mut f = tempfile::Builder::new().suffix(".glsl").tempfile().ok()?;
            f.write_all(include_bytes!("inverse.glsl")).ok()?;
            let path = f.into_temp_path();
            self.engine
                .command("change-list", &["glsl-shaders", "append", path.to_str()?])
                .ok()?;
            Some(path)
        };
        self.expansion = install();
        if self.expansion.is_none() {
            self.inverse_tone_mapping = false;
            self.error = Some("Could not install inverse tone mapping".into());
        }
        self.expansion.is_some()
    }

    // Never relabel the frame that triggered a mode switch. Pool buffers still in
    // flight retain their fourcc and are retired on the render thread.
    fn accept_output(&mut self, fourcc: u32) -> bool {
        if self.hdr_capable.is_none() && import_target().is_some() {
            self.hdr_capable = Some(
                std::env::var_os("WAYLAND_DISPLAY").is_some()
                    && std::env::var("STARSYNC_HDR").as_deref() != Ok("0")
                    && import_formats().contains(&(DRM_FORMAT_ABGR2101010, DRM_FORMAT_MOD_LINEAR)),
            );
        }
        let gamma = if self.hdr_capable == Some(true) {
            self.engine
                .get_property::<String>("video-params/gamma")
                .ok()
        } else {
            None
        };
        let was_expanded = self.expansion.is_some();
        let expand = self.expand_sdr(self.inverse_tone_mapping && is_sdr(gamma.as_deref()));
        let want = expand || gamma.as_deref() == Some("pq");
        let ten_bit = fourcc == DRM_FORMAT_ABGR2101010;
        if want == self.pq && (!want || ten_bit) {
            // An SDR/PQ stream change can keep the same AB30 layout.
            // Discard the frame rendered with the previous shader chain.
            if was_expanded != expand {
                self.engine.set_export_10bit(want);
                return false;
            }
            return ten_bit == want;
        }
        // A late 8-bit frame may also indicate a rejected GBM allocation.
        // Query the renderer again before waiting for another 10-bit frame.
        self.pq = want
            && self.engine.set_property("target-prim", "bt.2020").is_ok()
            && self.engine.set_property("target-trc", "pq").is_ok()
            && self.engine.set_property("target-peak", "10000").is_ok()
            && self.engine.set_property("dither-depth", "10").is_ok()
            && self.engine.set_export_10bit(true);
        if !self.pq {
            self.expand_sdr(false);
            if want {
                self.hdr_capable = Some(false);
            }
            let _ = self.engine.set_property("target-prim", "bt.709");
            let _ = self.engine.set_property("target-trc", "srgb");
            let _ = self.engine.set_property("target-peak", "auto");
            let _ = self.engine.set_property("dither-depth", "auto");
            self.engine.set_export_10bit(false);
        }
        self.buffers.clear();
        self.buffer_order.clear();
        if dmabuf_log() {
            eprintln!("mpv-session: PQ output {}", self.pq);
        }
        false
    }

    fn recompute_size(&mut self) {
        let size = fit_render_size_capped(self.target, self.source_size, self.render_cap);
        if size == self.export_size || size.0 < 2 || size.1 < 2 {
            return;
        }
        if dmabuf_log() {
            eprintln!(
                "mpv-session: render size target={:?} source={:?} capped={} export={size:?}",
                self.target, self.source_size, self.render_cap
            );
        }
        self.export_size = size;
        // Buffer cache survives resizes (bounded FIFO below): keys
        // carry the full layout tuple, so stale-size entries are
        // inert and returning to a previous size hits the cache
        // instead of re-importing (the wholesale clear on every
        // resize was the repeated "new dmabuf buffer" churn).
        if let Err(e) = self.engine.set_export_size(size.0, size.1) {
            self.error = Some(format!("mpv export resize failed: {e}"));
        }
    }

    /// Drain the newest published frame into the surface. True when a
    /// frame was pushed (the picture changed). Errors (dmabuf rejected
    /// by Rune, push failure) land in `error` for the status line and
    /// are logged; the frame is dropped back to the pool either way.
    pub fn poll(&mut self) -> bool {
        // A live reopen read its start: back to the usual option for
        // later opens (the app's reopenLive does the same once its
        // player reports loaded).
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
        if let Some(e) = self.read_errors.lock().unwrap_or_else(|e| e.into_inner()).take() {
            self.error = Some(format!("dmabuf read failed: {e}"));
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
        // Evidence trail for the headless/windowed device question:
        // log import_target once per change (None before Rune's Vulkan
        // device is noted, Some(render_node) after).
        let target_now = format!("{:?}", import_target());
        if self.import_target_seen.as_deref() != Some(target_now.as_str()) {
            if dmabuf_log() {
                eprintln!("mpv-session: import_target={target_now}");
            }
            self.import_target_seen = Some(target_now);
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
        if !self.accept_output(frame.fourcc()) {
            return false;
        }
        let (width, height) = (frame.width(), frame.height());
        let info = (frame.fourcc(), frame.modifier(), frame.stride());
        let key = buffer_key(&frame);
        let cached = self.buffers.contains_key(&key);
        let buffer = match self.buffers.get(&key) {
            Some(buffer) => Arc::clone(buffer),
            None => {
                let dup = match frame.dma_buf_fd().try_clone_to_owned() {
                    Ok(fd) => fd,
                    Err(e) => {
                        self.error = Some(format!("dup dmabuf fd failed: {e}"));
                        return false;
                    }
                };
                let plane = DmabufPlane {
                    fd: dup,
                    offset: frame.plane_offset(),
                    stride: frame.stride(),
                    modifier: frame.modifier(),
                };
                match DmabufBuffer::new(plane, [width, height], frame.fourcc()) {
                    Ok(buffer) => {
                        let buffer = Arc::new(buffer);
                        self.buffers.insert(key, Arc::clone(&buffer));
                        self.buffer_order.push_back(key);
                        // Bounded retention across resizes (the pool
                        // cycles a handful of buffers per size).
                        while self.buffer_order.len() > 32 {
                            match self.buffer_order.pop_front() {
                                Some(old) => {
                                    self.buffers.remove(&old);
                                }
                                None => break,
                            }
                        }
                        if dmabuf_log() {
                            eprintln!(
                                "mpv-session: new dmabuf buffer key={key:?}                              ({width}x{height} fourcc={:#x} modifier={:#x} stride={})",
                                frame.fourcc(),
                                frame.modifier(),
                                frame.stride()
                            );
                        }
                        buffer
                    }
                    Err(e) => {
                        let msg = format!(
                            "dmabuf rejected by Rune: {e} \
                             (fourcc={:#x} modifier={:#x} stride={} offset={} {width}x{height})",
                            info.0, info.1, info.2,
                            frame.plane_offset()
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
            if dmabuf_log() {
                eprintln!(
                    "mpv-session: export frame {width}x{height} fourcc={:#x} modifier={:#x} \
                     stride={} offset={} buffer_key={key:?} cached={cached} import_target={:?}",
                    info.0,
                    info.1,
                    info.2,
                    frame.plane_offset(),
                    import_target()
                );
            }
        }
        self.frame_id += 1;
        let frame_id = self.frame_id;
        // The ExportedFrame moves into on_read: the pool slot is only
        // released (presented) after Rune's GPU read of the dmabuf
        // completes. If Rune never draws this frame (replaced first),
        // the callback is dropped without running and the frame's own
        // Drop returns the slot instead.
        let read_errors = Arc::clone(&self.read_errors);
        let mut dmabuf = Dmabuf::new(buffer);
        if self.pq {
            dmabuf = dmabuf.with_color(rune::image::ColorInfo {
                transfer: rune::image::Transfer::Pq,
                gamut: rune::image::ColorGamut::Bt2020,
                ..Default::default()
            });
        }
        let dmabuf = dmabuf.on_read(move |read: Result<(), String>| {
            if let Err(e) = &read {
                eprintln!("mpv-session: dmabuf on_read error: {e}");
                *read_errors.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.clone());
            }
            frame.presented();
        });
        match self.surface.push_dmabuf(dmabuf, frame_id) {
            Ok(()) => {
                self.size = (width, height);
                self.frame_info = Some(info);
                true
            }
            Err(e) => {
                let msg = format!("push_dmabuf failed: {e}");
                eprintln!("mpv-session: {msg}");
                self.error = Some(msg);
                false
            }
        }
    }
}

impl Drop for ExportSession {
    fn drop(&mut self) {
        // Release the surface's frame first (its on_read closure holds
        // an ExportedFrame), then detach: dropping the engine joins
        // mpv-engine's render thread with its GL context current.
        self.surface.clear();
        self.engine.detach_render();
    }
}

fn is_sdr(gamma: Option<&str>) -> bool {
    matches!(
        gamma,
        Some(
            "srgb"
                | "bt.1886"
                | "bt.709"
                | "gamma1.8"
                | "gamma2.0"
                | "gamma2.2"
                | "gamma2.4"
                | "gamma2.6"
                | "gamma2.8"
        )
    )
}

#[test]
fn only_sdr_requests_highlight_expansion() {
    for gamma in [
        None,
        Some("unknown"),
        Some("pq"),
        Some("hlg"),
        Some("linear"),
    ] {
        assert!(!is_sdr(gamma));
    }
    for gamma in ["srgb", "bt.1886", "gamma2.2"] {
        assert!(is_sdr(Some(gamma)));
    }
}

#[test]
fn paused_pq_switch_replaces_the_buffer_and_restores_sdr() {
    paused_switch(false);
}

#[test]
fn paused_sdr_expansion_survives_shader_changes_and_restores_sdr() {
    paused_switch(true);
}

#[cfg(test)]
fn paused_switch(expand: bool) {
    use std::time::{Duration, Instant};
    let _guard = crate::tests::acquire_engine_guard();
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("clip.mkv");
    let source = if expand {
        "color=white:s=64x64:d=1,format=yuv420p,setparams=color_trc=bt709:color_primaries=bt709:colorspace=bt709"
    } else {
        "color=white:s=64x64:d=1,format=yuv420p10le,setparams=color_trc=smpte2084:color_primaries=bt2020:colorspace=bt2020nc"
    };
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-v", "error", "-y", "-f", "lavfi", "-i", source, "-c:v", "ffv1",
        ])
        .arg(&clip)
        .status();
    if !matches!(status, Ok(s) if s.success()) {
        eprintln!("skipping PQ smoke test, ffmpeg or ffv1 unavailable");
        return;
    }
    let result = ExportSession::open(
        clip.to_string_lossy().into_owned(),
        Vec::new(),
        (64, 64),
        Arc::new(|| {}),
        crate::SessionOptions {
            start_paused: true,
            ..crate::SessionOptions::silent()
        },
    );
    let Ok(mut session) = result else {
        eprintln!("skipping PQ smoke test, exported backend unavailable");
        return;
    };
    // Simulate an AB30 importer. No compositor or Vulkan device is needed.
    session.hdr_capable = Some(true);
    let deadline = Instant::now() + Duration::from_secs(8);
    if expand {
        while !session.poll() {
            assert!(Instant::now() < deadline, "missing initial SDR frame");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!session.pq);
    }
    session.set_inverse_tone_mapping(true);
    loop {
        if session.poll() && (session.pq || session.hdr_capable == Some(false)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no paused frame after target change"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let ab30 = DRM_FORMAT_ABGR2101010;
    if session.pq {
        assert_eq!(session.expansion.is_some(), expand);
        if expand {
            let shader = dir.path().join("identity.glsl");
            std::fs::write(
                &shader,
                "//!HOOK MAIN\n//!BIND HOOKED\nvec4 hook() { return HOOKED_tex(HOOKED_pos); }\n",
            )
            .unwrap();
            session.set_property_str("glsl-shaders", shader.to_str().unwrap());
            assert_eq!(session.glsl_shaders().as_deref(), shader.to_str());
            session.set_property_str("glsl-shaders", "");
            assert_eq!(session.glsl_shaders().as_deref(), Some(""));
            assert!(
                session
                    .engine
                    .get_property::<String>("glsl-shaders")
                    .unwrap()
                    .contains(".glsl")
            );
        }
        assert_eq!(session.frame_info().unwrap().0, ab30);
        assert_eq!(
            session.surface.latest().unwrap().color.transfer,
            rune::image::Transfer::Pq
        );
        if expand {
            session.set_inverse_tone_mapping(false);
        } else {
            session.hdr_capable = Some(false);
        }
        assert!(!session.accept_output(ab30));
        assert!(session.expansion.is_none());
        assert_eq!(session.glsl_shaders().as_deref(), Some(""));
        assert!(
            !session.accept_output(ab30),
            "late PQ frame accepted as SDR"
        );
        while !session.poll() {
            assert!(
                Instant::now() < deadline,
                "no paused SDR frame after demotion"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert_ne!(session.frame_info().unwrap().0, ab30);
    assert_eq!(
        session.surface.latest().unwrap().color.transfer,
        rune::image::Transfer::Srgb
    );
    assert_eq!(
        session.engine.get_property::<String>("target-trc").unwrap(),
        "srgb"
    );
}
