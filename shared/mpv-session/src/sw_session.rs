//! One libmpv session: engine, software-render worker thread and the frame
//! mailbox between them. Simplified from runebooru's desktop worker to a
//! single session with no ambient/preload/HUD machinery.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use mpv_engine::{Engine, RenderPixelFormat};
use rune::{Pixels, Waker};

use crate::is_stream_source;
use crate::meta::{self, Chapter, Track, TrackKind};
use crate::size::fit_render_size_capped;

struct Frame {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

struct SharedState {
    size: (u32, u32),
    request: bool,
    force: bool,
    ready: Option<Frame>,
    idle: Vec<Vec<u8>>,
    error: Option<String>,
    stop: bool,
    rendered_any: bool,
}

struct Shared {
    state: Mutex<SharedState>,
    wake: Condvar,
    ui: Mutex<Option<Waker>>,
}

impl Shared {
    fn new(waker: Waker) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SharedState {
                size: (0, 0),
                request: false,
                force: false,
                ready: None,
                idle: Vec::new(),
                error: None,
                stop: false,
                rendered_any: false,
            }),
            wake: Condvar::new(),
            ui: Mutex::new(Some(waker)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, SharedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn notify(&self) {
        let mut state = self.lock();
        state.request = true;
        drop(state);
        self.wake.notify_one();
    }

    fn set_size(&self, size: (u32, u32)) {
        let mut state = self.lock();
        if state.size == size {
            return;
        }
        state.size = size;
        if size.0 >= 2 && size.1 >= 2 {
            state.force = true;
        }
        drop(state);
        self.wake.notify_one();
    }

    fn request_force(&self) {
        self.lock().force = true;
        self.wake.notify_one();
    }

    fn take_frame(&self) -> Option<Frame> {
        self.lock().ready.take()
    }

    fn recycle(&self, buffer: Vec<u8>) {
        let mut state = self.lock();
        if state.idle.len() < 2 {
            state.idle.push(buffer);
        }
    }

    fn take_error(&self) -> Option<String> {
        self.lock().error.take()
    }

    fn wake_ui(&self) {
        if let Some(waker) = self
            .ui
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .cloned()
        {
            waker();
        }
    }
}

/// One playing source. `poll` moves the newest rendered frame into `pixels`;
/// transport calls go straight to mpv.
pub(crate) struct SwSession {
    engine: Arc<Engine>,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    pixels: Pixels,
    size: (u32, u32),
    source_size: Option<(u32, u32)>,
    target: (u32, u32),
    render_cap: bool,
    paused: AtomicBool,
    volume: f64,
    muted: bool,
    rate: f64,
    error: Option<String>,
    /// A `reopen_live` is in flight: restore the usual
    /// `live_start_index` once the reopened media reports a position.
    live_restore: std::cell::Cell<bool>,
    /// The source opened (load + headers).
    opened: Option<(String, Vec<(String, String)>)>,
}

impl SwSession {
    /// Build the engine, attach the software renderer, load `source` and
    /// start the render worker. Desktop keeps hardware decode available
    /// (`hwdec=auto-safe`, never `hwdec=no`); copy-back formats let the
    /// software renderer consume hardware-decoded frames.
    pub fn open(
        source: String,
        headers: Vec<(String, String)>,
        target: (u32, u32),
        waker: Waker,
        options: crate::SessionOptions,
    ) -> Result<Self, String> {
        let shared = Shared::new(waker);
        let wake = Arc::clone(&shared);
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
            .property("hwdec", "auto-safe")
            .property("keep-open", "always")
            // No display link drives the software renderer; desync lets the
            // playback clock follow wall time (runebooru's sw-renderer setup).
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
            builder = builder.property("cache", "no");
        }
        let engine = Arc::new(
            builder
                .build()
                .map_err(|e| format!("mpv init failed: {e}"))?,
        );
        engine
            .attach_sw_render(move || wake.notify())
            .map_err(|e| format!("mpv render attach failed: {e}"))?;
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
        engine
            .load(&source)
            .map_err(|_| "mpv load failed".to_owned())?;

        let thread_shared = Arc::clone(&shared);
        let thread_engine = Arc::clone(&engine);
        let worker = std::thread::spawn(move || render_loop(thread_engine, thread_shared));

        let mut session = Self {
            engine,
            shared,
            worker: Some(worker),
            pixels: Pixels::new(),
            size: (0, 0),
            source_size: None,
            target: (0, 0),
            render_cap: true,
            paused: AtomicBool::new(false),
            volume: 100.0,
            muted: false,
            rate: 1.0,
            error: None,
            live_restore: std::cell::Cell::new(false),
            opened: Some((source.clone(), headers.clone())),
        };
        session.set_volume(100.0);
        session.set_target(target);
        Ok(session)
    }

    pub fn pixels(&self) -> &Pixels {
        &self.pixels
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    #[allow(dead_code)] // facade exposes has_frame via size()
    pub fn has_frame(&self) -> bool {
        self.size().0 > 0
    }

    pub fn play(&self) {
        self.paused.store(false, Ordering::Relaxed);
        let _ = self.engine.set_paused(false);
        self.shared.request_force();
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
        let _ = self.engine.set_paused(true);
        self.shared.request_force();
    }

    #[allow(dead_code)] // sync-layer API, unused by the spike UI
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Absolute seek in seconds.
    pub fn seek(&self, secs: f64) {
        let _ = self.engine.seek_absolute(secs.max(0.0));
        self.shared.request_force();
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

    /// Issue an mpv command; `Err` is mpv's error text.
    pub fn command(&self, name: &str, args: &[&str]) -> Result<(), String> {
        self.engine.command(name, args).map_err(|e| e.to_string())
    }

    /// Add an external subtitle track (`sub-add <url> <flags> <title>
    /// <lang>`).
    pub fn add_subtitle(&self, url: &str, flags: &str, title: &str, lang: &str) -> Result<(), String> {
        self.command("sub-add", &[url, flags, title, lang])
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
        let ok = match self.engine.get_property::<String>("path") {
            Ok(path) if !path.is_empty() => {
                self.engine.command("loadfile", &[path.as_str()]).is_ok()
            }
            _ => false,
        };
        if ok {
            self.live_restore.set(true);
        }
        ok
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

    /// The decoder mpv actually engaged (`hwdec-current`); empty until the
    /// first frame configures the video chain.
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

    fn recompute_size(&self) {
        let size = fit_render_size_capped(self.target, self.source_size, self.render_cap);
        self.shared.set_size(size);
    }

    /// Take the newest rendered frame into `pixels`. True when a frame was
    /// taken (the texture updated; a resize also needs a view rebuild).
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
            if let mpv_engine::PlaybackEvent::Failed { message, .. } = event {
                self.error = Some(message);
            }
        }
        if let Some(error) = self.shared.take_error() {
            self.error = Some(error);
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
        let Some(frame) = self.shared.take_frame() else {
            return false;
        };
        let (width, height) = (frame.width, frame.height);
        let old = self.pixels.replace(width, height, frame.data);
        if !old.is_empty() {
            self.shared.recycle(old);
        }
        self.size = (width, height);
        true
    }
}

impl Drop for SwSession {
    fn drop(&mut self) {
        {
            let mut state = self.shared.lock();
            state.stop = true;
        }
        self.shared.wake.notify_all();
        // Join, unlike runebooru's detach: at process exit a detached worker
        // still inside libmpv segfaults against static teardown (observed in
        // the headless snap run, exit 139). One in-flight render bounds the wait.
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn render_loop(engine: Arc<Engine>, shared: Arc<Shared>) {
    loop {
        let (width, height) = {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    return;
                }
                let force = state.force && state.rendered_any;
                if state.request || force {
                    state.request = false;
                    state.force = false;
                    let size = state.size;
                    if size.0 >= 2 && size.1 >= 2 {
                        break size;
                    }
                }
                state = shared.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        let mut buffer = shared.lock().idle.pop().unwrap_or_default();
        // Consume mpv's update flags first; rendering without it leaves the
        // frame flag set and mpv paces the next frame off its fallback clock.
        let _ = engine.render_update();
        match engine.render_sw_with(
            width as i32,
            height as i32,
            RenderPixelFormat::Rgba,
            &mut buffer,
        ) {
            Ok(()) => {
                engine.report_swap();
                let mut state = shared.lock();
                state.rendered_any = true;
                if let Some(old) = state.ready.replace(Frame {
                    width,
                    height,
                    data: buffer,
                }) {
                    if state.idle.len() < 2 {
                        state.idle.push(old.data);
                    }
                }
                drop(state);
                shared.wake_ui();
            }
            Err(error) => {
                shared.lock().error = Some(error.to_string());
                shared.wake_ui();
            }
        }
    }
}
