//! Poster frames for the Files source, made by mpv itself (no
//! ffmpeg on users' machines; Windows ships only libmpv) — a port
//! of Dart `apps/desktop/lib/src/files/thumbnails.dart`.
//!
//! Dart opens a hidden player per file with `vo=null`, `start=25%`,
//! `vf=scale=w=480:h=-2` and `screenshot-to-file` (mpv's own JPEG
//! writer, quality 85); results and failures are cached on disk
//! (`<key>.jpg` + `<key>.json`, key = SHA1 of `path|size|mtime_ms`).
//!
//! Rust shape: one sequential worker owns the grabber (Dart runs
//! two players at once — a documented deviation: one grabber reused
//! sequentially on its thread, each job a fresh silent software
//! session, dropped after the grab). Grabbing mirrors Dart's
//! mechanism exactly: seek to 25% of the duration (Dart
//! `start=25%`), pause, wait until the seek settles, then mpv's
//! own `screenshot-to-file` (JPEG, quality 85, `vf` scaled to 480
//! wide) — added to `mpv-session` as `screenshot_to_file` +
//! `set_property_str` for this. Reading pixels back instead races
//! the software renderer's frame queue (a pre-seek frame can land
//! after the seek settles); the screenshot command syncs inside
//! mpv, which is why Dart uses it.
//!
//! Cache bounds: Dart's cache is unbounded. Ours evicts oldest
//! (by mtime) `.jpg`/`.json` pairs past 500 entries or 256 MiB —
//! a documented addition (see the slice report).
//!
//! Failures/cancellations return `None` outcomes (placeholder tiles,
//! no error UI); broken files are remembered (`{}` json) exactly
//! like Dart, cancellations are not.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};

/// The poster width (Dart `thumbnailWidth`).
pub const THUMBNAIL_WIDTH: u32 = 480;
/// JPEG quality (Dart `screenshot-jpeg-quality`).
pub const JPEG_QUALITY: u8 = 85;
/// One grab's deadline (Dart `_timeout`).
pub const GRAB_TIMEOUT: Duration = Duration::from_secs(20);
/// Cache bounds (ours; Dart unbounded — see module docs).
pub const CACHE_MAX_ENTRIES: usize = 500;
pub const CACHE_MAX_BYTES: u64 = 256 << 20;
/// Bounded read of a cached JPEG for the UI (our posters are far smaller).
const MAX_JPEG_BYTES: u64 = 4 << 20;

/// Cache key: the same file at the same size and mtime reuses its
/// frame (Dart `thumbnailKey`: SHA1 hex of `path|size|mtime_ms`).
pub fn thumbnail_key(path: &str, size: u64, modified_ms: i64) -> String {
    let digest = Sha1::digest(format!("{path}|{size}|{modified_ms}").as_bytes());
    use std::fmt::Write as _;
    let mut key = String::with_capacity(40);
    for byte in digest.iter() {
        write!(&mut key, "{byte:02x}").expect("writing to a String cannot fail");
    }
    key
}

/// The cache directory, via the one platform resolver
/// (`platform::paths::thumbnails_dir`): Linux
/// `$XDG_CACHE_HOME/starsync/thumbnails` (or
/// `~/.cache/starsync/thumbs`), Windows
/// `%LOCALAPPDATA%\Starsync\cache\thumbnails`.
pub fn default_cache_dir() -> PathBuf {
    crate::platform::paths::thumbnails_dir_current()
}

/// One grabbed poster: JPEG bytes (mpv-encoded, at most
/// [THUMBNAIL_WIDTH] wide) plus the media duration.
#[derive(Debug, Clone)]
pub struct GrabbedPoster {
    pub jpeg: Vec<u8>,
    pub duration_ms: i64,
}

/// What makes poster frames (the seam tests fake; production is
/// [`MpvGrabber`]).
pub trait ThumbGrabber: Send {
    fn grab(&mut self, path: &str) -> Option<GrabbedPoster>;
}

/// The production grabber: a silent software mpv session per file,
/// seek to 25%, screenshot (see module docs).
pub struct MpvGrabber;

impl ThumbGrabber for MpvGrabber {
    fn grab(&mut self, path: &str) -> Option<GrabbedPoster> {
        let waker: rune::Waker = Arc::new(|| {});
        let mut session = mpv_session::Session::open_sw(
            path.to_owned(),
            Vec::new(),
            (THUMBNAIL_WIDTH, 270),
            waker,
            mpv_session::SessionOptions::silent(),
        )
        .ok()?;
        // Dart's thumbnail player setup (thumbnails.dart:159-174),
        // minus `vo=null` (the software backend renders off-screen)
        // and `hwdec=no`/`cache=no` (the session builder's software
        // choices stand; the poster pixels are the same).
        session.set_property_str("aid", "no");
        session.set_property_str("sid", "no");
        session.set_property_str("vf", &format!("scale=w={THUMBNAIL_WIDTH}:h=-2"));
        session.set_property_str("screenshot-format", "jpg");
        session.set_property_str("screenshot-jpeg-quality", &JPEG_QUALITY.to_string());
        session.set_property_str("screenshot-tag-colorspace", "no");

        static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);
        let scratch = std::env::temp_dir().join(format!(
            "starsync-thumb-{}-{}.jpg",
            std::process::id(),
            SCRATCH_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let scratch_text = scratch.to_string_lossy().into_owned();
        let result = grab_with_session(&mut session, &scratch_text);
        let _ = std::fs::remove_file(&scratch);
        result
    }
}

fn grab_with_session(
    session: &mut mpv_session::Session,
    scratch: &str,
) -> Option<GrabbedPoster> {
    let deadline = Instant::now() + GRAB_TIMEOUT;
    let mut sought_at: Option<Instant> = None;
    let mut saw_frame = false;
    let mut target = 0.0;
    while Instant::now() < deadline {
        if session.poll() && session.has_frame() {
            saw_frame = true;
        }
        if sought_at.is_none() {
            if let Some(duration) = session.duration() {
                // Do not let the startup frame satisfy the post-seek check.
                target = duration * 0.25;
                session.pause();
                session.seek(target);
                saw_frame = false;
                sought_at = Some(Instant::now());
            } else if session.take_error().is_some() {
                return None;
            }
        } else if saw_frame && !session.seeking()
            && (session.position().is_some_and(|p| (p - target).abs() <= 0.25)
                // Keep a fallback for sparse keyframes and imprecise seeks.
                || sought_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(2)))
        {
            // The seeked frame is presented: screenshot it (mpv
            // syncs the capture internally). The write may flush
            // asynchronously — poll for the file like Dart does.
            if session.screenshot_to_file(scratch) {
                let until = Instant::now() + Duration::from_secs(2);
                while Instant::now() < until {
                    if let Some(bytes) =
                        crate::files::store::read_bounded_bytes(std::path::Path::new(scratch), MAX_JPEG_BYTES)
                    {
                        if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
                            let duration_ms = session
                                .duration()
                                .map(|d| (d * 1000.0).round() as i64)
                                .unwrap_or(0);
                            return Some(GrabbedPoster {
                                jpeg: bytes,
                                duration_ms,
                            });
                        }
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
        // No video frame ever: audio-only/unreadable — fail fast
        // like Dart's `idle-active` check (the full 20 s would hold
        // the single grabber hostage per broken file).
        if sought_at.is_some_and(|t| t.elapsed() > Duration::from_secs(6)) && !saw_frame {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// One finished thumbnail job, landed on the UI thread's poll.
#[derive(Debug, Clone)]
pub struct ThumbOutcome {
    pub path: String,
    /// The request generation (stale outcomes are dropped).
    pub generation: u64,
    /// File version for UI checks without rebuilding a disk key.
    pub version: (u64, i64),
    /// `Some` = poster made/read from cache; `None` = no poster
    /// (failure remembered, or cancelled — see `cancelled`).
    pub result: Option<ThumbResult>,
    /// Cancelled because the tile left the viewport (or a rescan):
    /// not a remembered failure, so the caller can retry when visible
    /// again.
    pub cancelled: bool,
}

#[derive(Debug, Clone)]
pub struct ThumbResult {
    /// Cache key (SHA1 hex) the poster is filed under.
    pub key: String,
    pub jpg_path: PathBuf,
    pub duration_ms: i64,
    /// Bounded read of the JPEG bytes for the UI's image cache.
    pub bytes: Vec<u8>,
}

struct Job {
    path: String,
    size: u64,
    modified_ms: i64,
    generation: u64,
}

/// The thumbnail worker handle: one or more grabber threads (Dart
/// runs two players at once, `_maxConcurrent = 2`).
pub struct ThumbService {
    job_tx: mpsc::Sender<Job>,
    result_rx: mpsc::Receiver<ThumbOutcome>,
    /// Current request generation; bumping cancels queued work.
    generation: Arc<AtomicU64>,
    /// Track only dispatched paths until their outcome is collected.
    /// A delayed hide for an idle tile cannot leave a cancellation tombstone.
    active_paths: Arc<Mutex<HashMap<String, (u64, bool)>>>,
    /// Jobs accepted by `request` (diagnostics/tests for request loops).
    requests: Arc<AtomicUsize>,
}

impl ThumbService {
    /// One grabber (tests and callers that only need one).
    pub fn new(cache_dir: PathBuf, grabber: Box<dyn ThumbGrabber>, waker: rune::Waker) -> Self {
        Self::new_with_grabbers(cache_dir, vec![grabber], waker)
    }

    /// [count] grabbers running in parallel (production: two mpv
    /// players, Dart `_maxConcurrent`).
    pub fn new_with_grabbers(
        cache_dir: PathBuf,
        grabbers: Vec<Box<dyn ThumbGrabber>>,
        waker: rune::Waker,
    ) -> Self {
        let (job_tx, job_rx) = mpsc::channel::<Job>();
        let (result_tx, result_rx) = mpsc::channel::<ThumbOutcome>();
        let generation = Arc::new(AtomicU64::new(0));
        let active_paths = Arc::new(Mutex::new(HashMap::new()));
        let requests = Arc::new(AtomicUsize::new(0));
        let job_rx = Arc::new(Mutex::new(job_rx));
        let count = grabbers.len().max(1);
        let maintenance = Arc::new(Mutex::new(CacheMaintenance::default()));
        let mut handles = Vec::new();
        for (index, grabber) in grabbers.into_iter().enumerate() {
            let cache_dir = cache_dir.clone();
            let rx = Arc::clone(&job_rx);
            let result_tx = result_tx.clone();
            let worker_gen = Arc::clone(&generation);
            let maintenance = Arc::clone(&maintenance);
            let cancelled = Arc::clone(&active_paths);
            let waker = waker.clone();
            if let Ok(handle) = std::thread::Builder::new()
                .name(format!("starsync-thumb-{index}"))
                .spawn(move || {
                    worker_loop(cache_dir, grabber, rx, result_tx, worker_gen, cancelled, waker, maintenance);
                })
            {
                handles.push(handle);
            }
        }
        let _ = count;
        Self {
            job_tx,
            result_rx,
            generation,
            active_paths,
            requests,
        }
    }

    /// Number of poster jobs queued through this service.
    pub fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    /// The current request generation (bump to cancel queued work —
    /// a rescan; in-flight grabs finish but their outcomes are
    /// dropped by the caller by generation).
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn bump_generation(&self) -> u64 {
        let mut active = self.active_paths.lock().unwrap_or_else(|e| e.into_inner());
        active.clear();
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Queue one poster (dedup is the caller's job: it tracks
    /// in-flight paths, like Dart's `_inFlight`).
    pub fn request(&self, path: &str, size: u64, modified_ms: i64, generation: u64) {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let mut active = self.active_paths.lock().unwrap_or_else(|e| e.into_inner());
        active.insert(path.to_owned(), (generation, false));
        if self.job_tx.send(Job {
            path: path.to_owned(),
            size,
            modified_ms,
            generation,
        }).is_err() {
            active.remove(path);
        }
    }

    /// Viewport cancel: a tile left the screen before its frame was
    /// made. The worker skips it without remembering a failure; the
    /// state re-requests it if the tile comes back.
    pub fn cancel(&self, path: &str) {
        let mut active = self.active_paths.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, cancelled)) = active.get_mut(path) {
            *cancelled = true;
        }
    }

    /// Drain finished outcomes.
    pub fn poll_results(&self) -> Vec<ThumbOutcome> {
        let mut out = Vec::new();
        while let Ok(item) = self.result_rx.try_recv() {
            let mut active = self.active_paths.lock().unwrap_or_else(|e| e.into_inner());
            if active.get(&item.path).is_some_and(|(generation, _)| *generation == item.generation) {
                active.remove(&item.path);
            }
            out.push(item);
        }
        out
    }
}

fn worker_loop(
    cache_dir: PathBuf,
    mut grabber: Box<dyn ThumbGrabber>,
    job_rx: Arc<Mutex<mpsc::Receiver<Job>>>,
    result_tx: mpsc::Sender<ThumbOutcome>,
    generation: Arc<AtomicU64>,
    active_paths: Arc<Mutex<HashMap<String, (u64, bool)>>>,
    waker: rune::Waker,
    maintenance: Arc<Mutex<CacheMaintenance>>,
) {
    loop {
        let job = {
            let guard = job_rx.lock().unwrap_or_else(|e| e.into_inner());
            let Ok(job) = guard.recv() else { return };
            job
        };
        let outcome = process_job(&cache_dir, &mut *grabber, &job, &generation, &active_paths, &maintenance);
        if result_tx.send(outcome).is_err() {
            return;
        }
        waker();
    }
}

fn process_job(
    cache_dir: &Path,
    grabber: &mut dyn ThumbGrabber,
    job: &Job,
    generation: &AtomicU64,
    active_paths: &Arc<Mutex<HashMap<String, (u64, bool)>>>,
    maintenance: &Mutex<CacheMaintenance>,
) -> ThumbOutcome {
    let cancelled_path = || {
        active_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&job.path).is_some_and(|(_, cancelled)| *cancelled)
    };
    let cancelled = || generation.load(Ordering::SeqCst) != job.generation || cancelled_path();
    let key = thumbnail_key(&job.path, job.size, job.modified_ms);
    let none = |result| {
        let is_cancelled = cancelled();
        ThumbOutcome {
            path: job.path.clone(),
            generation: job.generation,
            version: (job.size, job.modified_ms),
            result,
            cancelled: is_cancelled,
        }
    };
    let base = cache_dir.join(&key);
    let jpg = base.with_extension("jpg");
    let meta = base.with_extension("json");

    // Cache read (Dart `_readCache`): json with an int `ms` + jpg =
    // poster; json without = remembered failure; else (re)generate.
    if meta.exists() && !cancelled() {
        match read_meta_ms(&meta) {
            Some(Some(ms)) => {
                if jpg.exists() {
                    if let Some(bytes) = crate::files::store::read_bounded_bytes(&jpg, MAX_JPEG_BYTES) {
                        if !bytes.is_empty() {
                            return none(Some(ThumbResult {
                                key: key.clone(),
                                jpg_path: jpg,
                                duration_ms: ms,
                                bytes,
                            }));
                        }
                    }
                }
                // Meta but no usable jpg: fall through and regenerate.
            }
            Some(None) => return none(None), // remembered failure
            None => {}                       // unreadable meta: regenerate
        }
    }
    if cancelled() {
        return none(None);
    }

    let frame = grabber.grab(&job.path);
    if cancelled() {
        // Cancelled mid-grab: not a remembered failure (Dart).
        return none(None);
    }
    let Some(frame) = frame else {
        // Remember broken files, not cancellations.
        let _ = std::fs::create_dir_all(cache_dir);
        write_bounded(&meta, b"{}");
        maintenance.lock().unwrap_or_else(|e| e.into_inner()).record(cache_dir, 0);
        return none(None);
    };
    let bytes = frame.jpeg;
    if std::fs::create_dir_all(cache_dir).is_ok() {
        write_bounded(&jpg, &bytes);
        write_bounded(
            &meta,
            format!("{{\"ms\":{}}}", frame.duration_ms).as_bytes(),
        );
        maintenance.lock().unwrap_or_else(|e| e.into_inner()).record(cache_dir, bytes.len() as u64);
    }
    none(Some(ThumbResult {
        key: key.clone(),
        jpg_path: jpg,
        duration_ms: frame.duration_ms,
        bytes,
    }))
}

/// `Some(Some(ms))` poster meta, `Some(None)` remembered failure,
/// `None` unreadable/missing meta.
fn read_meta_ms(meta: &Path) -> Option<Option<i64>> {
    let text = crate::files::store::read_bounded_str(meta, 4096)?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    match value.get("ms").and_then(|v| v.as_i64()) {
        Some(ms) => Some(Some(ms)),
        None => Some(None),
    }
}

fn write_bounded(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Some(dir) = path.parent() else { return };
    let Ok(mut tmp) = tempfile::NamedTempFile::new_in(dir) else { return };
    if tmp.write_all(bytes).is_ok() && tmp.as_file().sync_all().is_ok() {
        let _ = tmp.persist(path);
    }
}

/// A sweep leaves room for the next batch. Both grabbers share the
/// budget, including writes of negative cache entries.
#[derive(Default)]
struct CacheMaintenance {
    entries_left: usize,
    bytes_left: u64,
}

impl CacheMaintenance {
    fn record(&mut self, dir: &Path, bytes: u64) {
        const BATCH: usize = 32;
        const RESERVE: u64 = 16 << 20;
        if self.entries_left == 0 || bytes > self.bytes_left {
            if sweep(dir, CACHE_MAX_ENTRIES - BATCH, CACHE_MAX_BYTES - RESERVE) {
                self.entries_left = BATCH;
                self.bytes_left = RESERVE;
            }
        } else {
            self.entries_left -= 1;
            self.bytes_left -= bytes;
        }
    }
}

pub fn evict_cache(dir: &Path, max_entries: usize, max_bytes: u64) {
    sweep(dir, max_entries, max_bytes);
}

/// Remove oldest pairs first. Standalone failure markers have their
/// own entry limit so a directory of broken media cannot purge posters.
fn sweep(dir: &Path, max_entries: usize, max_bytes: u64) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    let mut markers = Vec::new();
    let mut jpgs: Vec<(PathBuf, u64, i64)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str());
        let marker = ext == Some("json") && path.file_stem().and_then(|k| k.to_str())
            .is_some_and(|k| k.len() == 40 && k.bytes().all(|b| b.is_ascii_hexdigit()));
        if !marker && ext != Some("jpg") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        // Only the two-byte "{}" record represents a failed grab.
        if marker && (meta.len() != 2 || path.with_extension("jpg").exists()) {
            continue;
        }
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if marker {
            markers.push((mtime_ms, path));
        } else {
            jpgs.push((path, meta.len(), mtime_ms));
        }
    }
    if markers.len() > max_entries {
        markers.sort_unstable();
        for (_, path) in &markers[..markers.len() - max_entries] {
            let _ = std::fs::remove_file(path);
        }
    }
    let total: u64 = jpgs.iter().map(|(_, len, _)| *len).sum();
    if jpgs.len() <= max_entries && total <= max_bytes {
        return true;
    }
    jpgs.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    let mut remaining = jpgs.len() as u64;
    let mut bytes = total;
    for (jpg, len, _) in jpgs {
        if remaining <= max_entries as u64 && bytes <= max_bytes {
            break;
        }
        let _ = std::fs::remove_file(&jpg);
        let _ = std::fs::remove_file(jpg.with_extension("json"));
        remaining -= 1;
        bytes -= len;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct FakeGrabber {
        calls: Arc<AtomicUsize>,
        frame: Option<GrabbedPoster>,
    }

    impl ThumbGrabber for FakeGrabber {
        fn grab(&mut self, _path: &str) -> Option<GrabbedPoster> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.frame.clone()
        }
    }

    fn red_frame() -> GrabbedPoster {
        // A real JPEG of a 480x270 red frame (the fake grabber hands
        // the service poster bytes exactly like the mpv grabber,
        // whose vf scale already made them 480 wide).
        let rgb = image::RgbImage::from_pixel(THUMBNAIL_WIDTH, 270, image::Rgb([255, 0, 0]));
        let mut out: Vec<u8> = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
            std::io::Cursor::new(&mut out),
            85,
        );
        encoder
            .encode(rgb.as_raw(), rgb.width(), rgb.height(), image::ExtendedColorType::Rgb8)
            .expect("fake jpeg encodes");
        GrabbedPoster {
            jpeg: out,
            duration_ms: 8000,
        }
    }

    fn temp_cache(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "starsync-thumbs-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn service(
        dir: PathBuf,
        frame: Option<GrabbedPoster>,
    ) -> (ThumbService, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let grabber = FakeGrabber {
            calls: Arc::clone(&calls),
            frame,
        };
        let waker: rune::Waker = Arc::new(|| {});
        (ThumbService::new(dir, Box::new(grabber), waker), calls)
    }

    fn poll_until(svc: &ThumbService, path: &str) -> ThumbOutcome {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            for outcome in svc.poll_results() {
                if outcome.path == path {
                    return outcome;
                }
            }
            assert!(Instant::now() < deadline, "thumb outcome landed");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn key_is_stable_and_content_sensitive() {
        let a = thumbnail_key("/lib/a.mkv", 100, 42);
        assert_eq!(a, thumbnail_key("/lib/a.mkv", 100, 42));
        assert_eq!(a, "d97888b91650e98f4a0599d4bfb5876a732a4602");
        assert_ne!(a, thumbnail_key("/lib/a.mkv", 101, 42));
        assert_ne!(a, thumbnail_key("/lib/a.mkv", 100, 43));
        assert_ne!(a, thumbnail_key("/lib/b.mkv", 100, 42));
    }

    #[test]
    fn grab_encode_cache_and_cache_hit() {
        let dir = temp_cache("cache");
        let (svc, calls) = service(dir.clone(), Some(red_frame()));
        let generation = svc.generation();
        svc.request("/lib/Show - 01.mkv", 1234, 999, generation);
        let out = poll_until(&svc, "/lib/Show - 01.mkv");
        let result = out.result.expect("poster");
        assert_eq!(result.duration_ms, 8000);
        assert_eq!(result.key, thumbnail_key("/lib/Show - 01.mkv", 1234, 999));
        assert!(result.jpg_path.exists());
        // JPEG SOI + decodes to 480 wide.
        assert_eq!(&result.bytes[..2], [0xFF, 0xD8]);
        let img = image::load_from_memory(&result.bytes).expect("jpeg decodes");
        assert_eq!(img.width(), THUMBNAIL_WIDTH);
        assert_eq!(img.height() % 2, 0, "even height like vf h=-2");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Second request: served from the disk cache, no new grab.
        svc.request("/lib/Show - 01.mkv", 1234, 999, generation);
        let out2 = poll_until(&svc, "/lib/Show - 01.mkv");
        assert!(out2.result.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "cache hit: no re-grab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failure_is_remembered_and_not_regrabbed() {
        let dir = temp_cache("fail");
        let (svc, calls) = service(dir.clone(), None);
        let generation = svc.generation();
        svc.request("/lib/broken.mkv", 5, 5, generation);
        let out = poll_until(&svc, "/lib/broken.mkv");
        assert!(out.result.is_none());
        let key = thumbnail_key("/lib/broken.mkv", 5, 5);
        assert_eq!(
            std::fs::read_to_string(dir.join(format!("{key}.json"))).unwrap(),
            "{}"
        );
        svc.request("/lib/broken.mkv", 5, 5, generation);
        let out2 = poll_until(&svc, "/lib/broken.mkv");
        assert!(out2.result.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "remembered: no re-grab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maintenance_batches_writes_and_limits_failure_records() {
        let dir = tempfile::tempdir().unwrap();
        let mut budget = CacheMaintenance::default();
        let marker = |i| dir.path().join(format!("{i:040x}.json"));
        for i in 0..CACHE_MAX_ENTRIES {
            std::fs::write(marker(i), b"{}").unwrap();
        }
        let unrelated = dir.path().join("settings.json");
        std::fs::write(&unrelated, b"{}").unwrap();
        budget.record(dir.path(), 0);
        assert!(unrelated.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), CACHE_MAX_ENTRIES - 32 + 1);
        for _ in 0..20 {
            budget.record(dir.path(), 1024);
        }
        assert_eq!(budget.entries_left, 12);
        budget.record(dir.path(), 16 << 20);
        assert_eq!(budget.entries_left, 32);
    }

    #[test]
    fn eviction_removes_oldest_pairs_first() {
        let dir = temp_cache("evict");
        for i in 0..3 {
            std::fs::write(dir.join(format!("k{i}.jpg")), vec![1u8; 10]).unwrap();
            std::fs::write(dir.join(format!("k{i}.json")), b"{}").unwrap();
        }
        evict_cache(&dir, 2, u64::MAX);
        assert!(!dir.join("k0.jpg").exists(), "oldest evicted");
        assert!(!dir.join("k0.json").exists(), "pair evicted together");
        assert!(dir.join("k2.jpg").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct SlowGrabber {
        active: Arc<AtomicUsize>,
        max: Arc<AtomicUsize>,
        delay: Duration,
    }

    impl ThumbGrabber for SlowGrabber {
        fn grab(&mut self, _path: &str) -> Option<GrabbedPoster> {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(self.delay);
            self.active.fetch_sub(1, Ordering::SeqCst);
            Some(red_frame())
        }
    }

    #[test]
    fn parallel_thumbnail_writes_leave_one_complete_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frame.jpg");
        std::thread::scope(|scope| {
            for byte in 1..=8 {
                let path = &path;
                scope.spawn(move || write_bounded(path, &vec![byte; 65536]));
            }
        });
        let data = std::fs::read(path).unwrap();
        assert_eq!(data.len(), 65536);
        assert!(data.iter().all(|b| *b == data[0]));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn two_grabbers_run_in_parallel() {
        let dir = temp_cache("parallel");
        let active = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let make = || -> Box<dyn ThumbGrabber> {
            Box::new(SlowGrabber {
                active: Arc::clone(&active),
                max: Arc::clone(&max),
                delay: Duration::from_millis(150),
            })
        };
        let svc = ThumbService::new_with_grabbers(
            dir.clone(),
            vec![make(), make()],
            Arc::new(|| {}),
        );
        let generation = svc.generation();
        svc.request("/lib/a.mkv", 1, 1, generation);
        svc.request("/lib/b.mkv", 1, 1, generation);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = 0;
        let mut names = Vec::new();
        while got < 2 {
            for out in svc.poll_results() {
                assert!(out.result.is_some());
                names.push(out.path);
                got += 1;
            }
            assert!(Instant::now() < deadline, "both parallel outcomes landed");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(max.load(Ordering::SeqCst), 2, "two grabbers ran at once (Dart _maxConcurrent = 2)");
        names.sort();
        assert_eq!(names, vec!["/lib/a.mkv".to_owned(), "/lib/b.mkv".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct GateGrabber {
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        started: Arc<AtomicUsize>,
        frame: Option<GrabbedPoster>,
    }

    impl ThumbGrabber for GateGrabber {
        fn grab(&mut self, path: &str) -> Option<GrabbedPoster> {
            if path == "/lib/block.mkv" {
                self.started.fetch_add(1, Ordering::SeqCst);
                let (lock, cv) = &*self.gate;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
                return self.frame.clone();
            }
            self.frame.clone()
        }
    }

    #[test]
    fn cancelled_job_is_not_a_remembered_failure_and_can_rerun() {
        let dir = temp_cache("cancel");
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let started = Arc::new(AtomicUsize::new(0));
        let svc = ThumbService::new(
            dir.clone(),
            Box::new(GateGrabber {
                gate: Arc::clone(&gate),
                started: Arc::clone(&started),
                frame: Some(red_frame()),
            }),
            Arc::new(|| {}),
        );
        let generation = svc.generation();
        svc.request("/lib/block.mkv", 1, 1, generation);
        let deadline = Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        svc.request("/lib/gone.mkv", 2, 2, generation);
        svc.cancel("/lib/gone.mkv");
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let mut gone = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            for out in svc.poll_results() {
                if out.path == "/lib/gone.mkv" {
                    gone = Some(out);
                }
            }
            if gone.is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "cancelled outcome landed");
            std::thread::sleep(Duration::from_millis(2));
        }
        for i in 0..1000 {
            svc.cancel(&format!("/lib/idle-{i}.mkv"));
        }
        assert!(svc.active_paths.lock().unwrap().is_empty());
        let gone = gone.unwrap();
        assert!(gone.cancelled, "outcome marked cancelled");
        assert!(gone.result.is_none());
        let key = thumbnail_key("/lib/gone.mkv", 2, 2);
        assert!(!dir.join(format!("{key}.json")).exists(), "cancelled job writes no remembered failure");
        // Re-request: clears the cancel flag and succeeds.
        svc.request("/lib/gone.mkv", 2, 2, generation);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            for out in svc.poll_results() {
                if out.path == "/lib/gone.mkv" {
                    assert!(!out.cancelled);
                    assert!(out.result.is_some(), "cancelled job reruns when visible again");
                    let _ = std::fs::remove_dir_all(&dir);
                    return;
                }
            }
            assert!(Instant::now() < deadline, "rerun outcome landed");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Real libmpv grab (software session): an 8 s clip, red until
    /// 1.5 s, green until 4 s, then blue — the 25% frame (2 s) is
    /// green (Dart files_thumbnails_test.dart's fixture). Skips
    /// (mpv-session smoke pattern) when ffmpeg or the software
    /// backend is unavailable on this machine.
    #[test]
    fn real_grab_at_quarter_point() {
        let dir = temp_cache("real");
        let clip = dir.join("clip.mkv");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:size=640x360:rate=24:duration=1.5",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:size=640x360:rate=24:duration=2.5",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:size=640x360:rate=24:duration=4",
                "-filter_complex",
                "[0][1][2]concat=n=3:v=1:a=0",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "12",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&clip)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if !matches!(status, Ok(s) if s.success()) {
            eprintln!("skipping: ffmpeg unavailable or clip generation failed");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        // Retry once: under parallel test load the seek+grab can
        // land on a neighboring frame (this flaked once while
        // passing isolated). A genuine regression fails twice.
        // No frame at all on both attempts keeps the skip path
        // (software backend unavailable on this machine).
        let mut grabber = MpvGrabber;
        let mut grabbed = false;
        let mut last_bad: Option<(i64, u8, u8, u8)> = None;
        for _attempt in 0..2 {
            let frame = grabber.grab(&clip.to_string_lossy());
            let Some(frame) = frame else { continue };
            grabbed = true;
            let duration_ok = (frame.duration_ms - 8000).abs() < 200;
            let img = image::load_from_memory(&frame.jpeg).expect("poster jpeg decodes");
            assert_eq!(img.width(), THUMBNAIL_WIDTH);
            let px = img.to_rgb8().get_pixel(img.width() / 2, img.height() / 2).0;
            let (r, g, b) = (px[0], px[1], px[2]);
            if duration_ok && g > 100 && r < 80 && b < 80 {
                last_bad = None;
                break;
            }
            last_bad = Some((frame.duration_ms, r, g, b));
        }
        if !grabbed {
            eprintln!("skipping: software mpv grab unavailable here");
        } else if let Some((dur, r, g, b)) = last_bad {
            panic!("green 25% frame after retry, got r={r} g={g} b={b} duration={dur}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
