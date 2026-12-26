//! The yt-dlp subprocess resolver: locate the binary, run it on a
//! worker thread (blocking socket-style loop like the link thread),
//! and turn its `-J` dump into a resolved media via core.
//!
//! Binary location order: `STARSYNC_YTDLP` env override, then the
//! managed self-downloaded copy (`ytdlp_download`), then `yt-dlp`
//! on PATH (`which`), then a plain-words not-found error.

use std::collections::VecDeque;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rune::Waker;
use starsync_core::{ResolvedMedia, yt_dlp_error_text};

use super::source::{ByteSource, HttpRangeSource};
use super::{MediaOpener, ProbeOutcome, ProbedLink, ProbedTrack, ResolveOutcome};

/// Subprocess timeout: Dart `YtDlp.resolve`'s default
/// (yt_dlp.dart:696) — killed past this, with its error text.
pub const RESOLVE_TIMEOUT: Duration = Duration::from_secs(25);
/// yt-dlp prints page-controlled metadata. Bound both pipes before JSON parsing.
const MAX_DUMP_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 1024 * 1024;
/// Binary-missing error, plain words.
pub const NOT_FOUND_TEXT: &str = "yt-dlp not found: install yt-dlp or set STARSYNC_YTDLP";

struct ResolveCmd {
    generation: u64,
    url: String,
    exe: PathBuf,
    cookies: Option<PathBuf>,
    cookies_browser: Option<String>,
    cancel: Arc<AtomicBool>,
    preview: bool,
}

// Start each FIFO on first use. A slow probe (including HTTP size checks)
// cannot delay playback, and no probe owner supersedes another owner's job.
#[derive(Default)]
struct Worker {
    tx: Option<mpsc::Sender<ResolveCmd>>,
    join: Option<JoinHandle<()>>,
}

impl Worker {
    fn send<T: Send + 'static>(
        &mut self,
        job: ResolveCmd,
        name: &str,
        out: &mpsc::Sender<(u64, T)>,
        wake: &Waker,
        run: fn(&ResolveCmd) -> T,
    ) -> bool {
        if self.tx.is_none() {
            let (tx, rx) = mpsc::channel::<ResolveCmd>();
            let out = out.clone();
            let wake = wake.clone();
            let worker = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
                while let Ok(job) = rx.recv() {
                    if job.cancel.load(Ordering::Acquire) {
                        continue;
                    }
                    let result = run(&job);
                    if !job.cancel.load(Ordering::Acquire) && out.send((job.generation, result)).is_ok() {
                        wake();
                    }
                }
            });
            let Ok(worker) = worker else { return false };
            self.tx = Some(tx);
            self.join = Some(worker);
        }
        self.tx.as_ref().is_some_and(|tx| tx.send(job).is_ok())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.join.take() {
            let _ = worker.join();
        }
    }
}

/// The app's media opener: every page URL goes to the worker thread
/// running yt-dlp; results land on an mpsc the UI drains in `poll`,
/// waking the UI through the Rune `Waker` as they arrive.
pub struct YtDlpResolver {
    playback: Worker,
    probes: Worker,
    playback_cancel: Option<Arc<AtomicBool>>,
    preview_cancel: Option<Arc<AtomicBool>>,
    waker: Waker,
    event_tx: mpsc::Sender<(u64, ResolveOutcome)>,
    probe_tx: mpsc::Sender<(u64, ProbeOutcome)>,
    event_rx: mpsc::Receiver<(u64, ResolveOutcome)>,
    probe_rx: mpsc::Receiver<(u64, ProbeOutcome)>,
    ready: VecDeque<(u64, ResolveOutcome)>,
    ready_probes: VecDeque<(u64, ProbeOutcome)>,
    exe: Option<Option<PathBuf>>,
    cookies: Option<PathBuf>,
    cookies_browser: Option<String>,
    shutdown: Arc<AtomicBool>,
}

impl YtDlpResolver {
    /// Locate lazily, cookies from the environment, workers on demand.
    pub fn new(waker: Waker) -> Self {
        Self::with_exe(None, env_cookies(), waker)
    }

    /// Resolver over an explicit binary (`None`: locate on first use;
    /// `Some(None)` is not expressible — tests that need a missing
    /// binary use [`YtDlpResolver::missing`] instead).
    fn with_exe(exe: Option<PathBuf>, cookies: Option<PathBuf>, waker: Waker) -> Self {
        let (event_tx, event_rx) = mpsc::channel::<(u64, ResolveOutcome)>();
        let (probe_tx, probe_rx) = mpsc::channel::<(u64, ProbeOutcome)>();
        let shutdown = Arc::new(AtomicBool::new(false));
        Self {
            playback: Worker::default(),
            probes: Worker::default(),
            playback_cancel: None,
            preview_cancel: None,
            waker,
            event_tx,
            probe_tx,
            event_rx,
            probe_rx,
            ready: VecDeque::new(),
            ready_probes: VecDeque::new(),
            exe: exe.map(Some),
            cookies,
            cookies_browser: None,
            shutdown,
        }
    }

    /// A resolver whose binary does not exist (tests; and any future
    /// "no yt-dlp here" device).
    #[cfg(test)]
    pub fn missing(waker: Waker) -> Self {
        let mut r = Self::with_exe(None, None, waker);
        r.exe = Some(None);
        r
    }

    fn binary(&mut self) -> Option<PathBuf> {
        if self.exe.is_none() {
            self.exe = Some(locate_binary());
        }
        self.exe.clone().flatten()
    }

    fn enqueue_probe(&mut self, url: &str, generation: u64, preview: bool) {
        let Some(exe) = self.binary() else {
            self.fail_probe_now(generation, NOT_FOUND_TEXT.to_owned());
            return;
        };
        let cancel = if preview {
            let token = Arc::new(AtomicBool::new(false));
            self.preview_cancel = Some(token.clone());
            token
        } else {
            self.shutdown.clone()
        };
        let job = ResolveCmd {
            generation,
            url: url.to_owned(),
            exe,
            cookies: self.cookies.clone(),
            cookies_browser: self.cookies_browser.clone(),
            cancel,
            preview,
        };
        let sent = self.probes.send(job, "starsync-ytdlp-probe", &self.probe_tx, &self.waker, probe);
        if !sent {
            self.fail_probe_now(generation, NOT_FOUND_TEXT.to_owned());
        }
    }

    fn fail_now(&mut self, generation: u64, text: String) {
        self.ready.push_back((generation, ResolveOutcome::Failed(text)));
    }

    fn fail_probe_now(&mut self, generation: u64, text: String) {
        self.ready_probes
            .push_back((generation, ProbeOutcome::Failed(text)));
    }
}

impl MediaOpener for YtDlpResolver {
    fn page_config(&self) -> Option<PageConfig> {
        Some(PageConfig {
            exe: self.exe.clone(),
            cookies: self.cookies.clone(),
            browser: self.cookies_browser.clone(),
        })
    }

    fn invalidate_binary(&mut self) {
        self.exe = None;
    }

    fn set_cookies(&mut self, file: Option<PathBuf>, browser: Option<String>) {
        self.cookies = file;
        self.cookies_browser = browser;
    }

    fn cancel_playback(&mut self) {
        if let Some(cancel) = self.playback_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
    }

    fn start(&mut self, url: &str, generation: u64) {
        self.cancel_playback();
        let Some(exe) = self.binary() else {
            self.fail_now(generation, NOT_FOUND_TEXT.to_owned());
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.playback_cancel = Some(cancel.clone());
        let job = ResolveCmd {
            generation,
            url: url.to_owned(),
            exe,
            cookies: self.cookies.clone(),
            cookies_browser: self.cookies_browser.clone(),
            cancel,
            preview: false,
        };
        let sent = self.playback.send(job, "starsync-ytdlp", &self.event_tx, &self.waker, resolve);
        if !sent {
            self.fail_now(generation, NOT_FOUND_TEXT.to_owned());
        }
    }

    fn poll(&mut self) -> Vec<(u64, ResolveOutcome)> {
        let mut out: Vec<(u64, ResolveOutcome)> = self.ready.drain(..).collect();
        while let Ok(item) = self.event_rx.try_recv() {
            out.push(item);
        }
        out
    }

    fn start_probe(&mut self, url: &str, generation: u64) {
        self.enqueue_probe(url, generation, false);
    }

    fn start_preview(&mut self, url: &str, generation: u64) {
        self.cancel_preview();
        self.enqueue_probe(url, generation, true);
    }

    fn cancel_preview(&mut self) {
        if let Some(cancel) = self.preview_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
    }

    fn poll_probes(&mut self) -> Vec<(u64, ProbeOutcome)> {
        let mut out: Vec<(u64, ProbeOutcome)> = self.ready_probes.drain(..).collect();
        while let Ok(item) = self.probe_rx.try_recv() {
            out.push(item);
        }
        out
    }
}

impl Drop for YtDlpResolver {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.cancel_preview();
        self.cancel_playback();
    }
}

/// `STARSYNC_YTDLP_COOKIES` when set and non-blank.
fn env_cookies() -> Option<PathBuf> {
    std::env::var("STARSYNC_YTDLP_COOKIES")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
}

/// Locate the binary: env override first, then PATH via `which`.
/// `None` when neither finds one.
/// The managed binary's path (`<data>/yt-dlp/yt-dlp[.exe]`, Dart
/// `YtDlp.managedPath` under the app-support dir).
pub fn managed_binary_path() -> PathBuf {
    let exe = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };
    crate::platform::paths::data_dir_current().join("yt-dlp").join(exe)
}

/// Binary location order: `STARSYNC_YTDLP` env override, then the
/// managed (self-downloaded) copy when it is there, then `yt-dlp`
/// on PATH (`which`). Dart checks the managed copy runs before
/// using it; here existence is the gate and a broken managed copy
/// fails its resolves in plain words (the download worker replaces
/// it). Pure pieces are split out for precedence tests.
pub fn locate_binary() -> Option<PathBuf> {
    locate_binary_with(
        std::env::var("STARSYNC_YTDLP").ok().as_deref(),
        &managed_binary_path(),
        || which::which("yt-dlp").ok(),
    )
}

pub(crate) fn locate_binary_with(
    env: Option<&str>,
    managed: &std::path::Path,
    find_on_path: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(value) = env.filter(|v| !v.trim().is_empty()) {
        return Some(PathBuf::from(value));
    }
    if managed.is_file() {
        return Some(managed.to_path_buf());
    }
    find_on_path()
}

/// The command line a resolve runs (Dart `resolveArgs`,
/// yt_dlp.dart:812): dump JSON for one video, no playlist, no
/// config, yt-dlp's own player pick at most 1080p, subtitles but
/// danmaku, cookies when configured.
pub fn resolve_args(url: &str, cookies: Option<&std::path::Path>) -> Vec<String> {
    let mut args: Vec<String> = [
        "-J",
        "--no-playlist",
        "--no-warnings",
        "--ignore-config",
        "-f",
        starsync_core::yt_dlp::PLAY_FORMAT,
        "--write-subs",
        "--sub-langs",
        starsync_core::yt_dlp::PLAY_SUB_LANGS,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if let Some(path) = cookies {
        args.push("--cookies".to_owned());
        args.push(path.to_string_lossy().into_owned());
    }
    args.push("--".to_owned());
    args.push(url.to_owned());
    args
}

fn resolve(job: &ResolveCmd) -> ResolveOutcome {
    let cookies = job.cookies.as_deref();
    let browser = job.cookies_browser.as_deref();
    let outcome = run_resolve(&job.exe, &job.url, cookies, browser, &job.cancel);
    plain_outcome(outcome, &cookie_note(cookies, browser))
}

fn probe(job: &ResolveCmd) -> ProbeOutcome {
    let cookies = job.cookies.as_deref();
    let browser = job.cookies_browser.as_deref();
    match run_probe(&job.exe, &job.url, cookies, browser, &job.cancel, job.preview) {
        Ok(link) => ProbeOutcome::Probed(link),
        Err(text) => {
            let plain = starsync_core::play_error_text(&text);
            let note = cookie_note(cookies, browser);
            let note = starsync_core::may_need_sign_in(&text).then_some(note.as_str());
            ProbeOutcome::Failed(starsync_core::with_cookie_note(&plain, note))
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct PageConfig {
    exe: Option<Option<PathBuf>>,
    cookies: Option<PathBuf>,
    browser: Option<String>,
}

impl PageConfig {
    pub(crate) fn resolve(self, url: &str, cancel: &AtomicBool) -> Option<Page> {
        let exe = self.exe.unwrap_or_else(locate_binary)?;
        run_resolve(&exe, url, self.cookies.as_deref(), self.browser.as_deref(), cancel).ok()
    }
}

pub(crate) type Page = (ResolvedMedia, Option<Box<super::bili::Playback>>);

/// Run one resolve and map its failure to plain words for the sink:
/// spawn failure and timeout keep yt-dlp's own texts (Dart
/// yt_dlp.dart:711), a non-zero exit goes through
/// `ytDlpErrorText` then the plain-words rules, with the cookies
/// note attached when the error may be about signing in (Dart
/// :717-721; the note here is only "which source" — counting the
/// file's cookies for the site is the settings slice's job).
fn plain_outcome(raw: Result<Page, String>, cookies_note: &str) -> ResolveOutcome {
    match raw {
        Ok((media, playback)) => ResolveOutcome::Resolved(media, playback),
        Err(text) => {
            let plain = starsync_core::play_error_text(&text);
            let note = if starsync_core::may_need_sign_in(&text) {
                Some(cookies_note)
            } else {
                None
            };
            ResolveOutcome::Failed(starsync_core::with_cookie_note(&plain, note))
        }
    }
}

/// Which cookies a run used, in Dart `cookieNoteText`'s with-count-
/// unknown forms (cookies.dart:190-201): the file, or the browser's
/// ("used Firefox (work)'s cookies"). Site counts are a follow-up.
fn cookie_note(file: Option<&std::path::Path>, browser: Option<&str>) -> String {
    use starsync_core::cookies::{CookieBrowser, CookieFile, CookieSource, cookie_note_text};
    let source = if let Some(spec) = browser.filter(|b| !b.trim().is_empty()) {
        let spec = spec.trim();
        let parsed = match spec.find(':') {
            None => CookieBrowser::new(spec),
            Some(i) => CookieBrowser::with_profile(&spec[..i], &spec[i + 1..]),
        };
        Some(CookieSource::Browser(parsed))
    } else if let Some(path) = file {
        Some(CookieSource::File(CookieFile::new(
            path.to_string_lossy().into_owned(),
            -1,
            Vec::new(),
        )))
    } else {
        None
    };
    cookie_note_text(source.as_ref(), "", -1, None)
}

fn run_resolve(
    exe: &std::path::Path,
    url: &str,
    cookies: Option<&std::path::Path>,
    cookies_browser: Option<&str>,
    shutdown: &AtomicBool,
) -> Result<Page, String> {
    let parsed = run_dump(exe, url, cookies, cookies_browser, shutdown)?;
    let mut media = ResolvedMedia::from_dump(&parsed)?;
    if !super::bili::is_bili(url) {
        return Ok((media, None));
    }
    // Resolver drop joins this worker. A slow CDN probe must not hold
    // the UI open on shutdown. Unclaimed playback resources drop here.
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("bili-prepare".into())
        .spawn(move || {
            let playback = super::bili::Playback::prepare(&parsed, &mut media);
            let _ = tx.send((media, Some(playback)));
        })
        .map_err(|_| "Cannot start Bilibili playback")?;
    while !shutdown.load(Ordering::Acquire) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(page) => return Ok(page),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Err("yt-dlp interrupted".to_owned())
}

/// Probe a link for a through-me swap (Dart `probeLink` +
/// `LinkRelayMedia.open`, link_probe.dart:207-268,502-523): a
/// media-file URL is one track read as-is (its size probed by a
/// range GET here on the worker); a page goes through yt-dlp's
/// info and its picked relay tracks, each size from the format's
/// `filesize` when given, else the same range probe. Pieces
/// tracks are reported (the swapper refuses them this slice).
fn run_probe(
    exe: &std::path::Path,
    url: &str,
    cookies: Option<&std::path::Path>,
    cookies_browser: Option<&str>,
    shutdown: &AtomicBool,
    preview: bool,
) -> Result<ProbedLink, String> {
    if !starsync_core::is_page_url(url) {
        // A media file: its size is the range probe's answer
        // (Dart's LinkProbe.file size, link_probe.dart:234-236).
        let size = if preview {
            None
        } else {
            HttpRangeSource::new(url.to_owned(), Vec::new()).len()
        };
        return Ok(ProbedLink {
            title: String::new(),
            uploader: String::new(),
            duration: None,
            is_live: false,
            is_page: false,
            thumbnail: None,
            tracks: vec![ProbedTrack {
                kind: String::new(),
                url: url.to_owned(),
                headers: Vec::new(),
                chunk_size: None,
                size,
                pieces: None,
            }],
        });
    }
    let parsed = run_dump(exe, url, cookies, cookies_browser, shutdown)?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| "unreadable yt-dlp output: not an object".to_owned())?;
    let info = starsync_core::YtDlpInfo::parse(obj)?;
    // The preview uses only track presence, not relay viability. Skip
    // synchronous HTTP probes so a stale preview can always yield promptly.
    let tracks = if preview {
        info.tracks.iter().map(|track| ProbedTrack {
            kind: track.kind.clone(),
            url: track.format.url.clone(),
            headers: track.format.headers.clone(),
            chunk_size: None,
            size: None,
            pieces: None,
        }).collect()
    } else {
        super::source::probe_tracks(&info.tracks, |track| {
            let format = &track.format;
            let chunk = format.chunk_size.filter(|n| *n > 0).map(|n| n as u64);
            // The authoritative size is the range probe's (Dart reads
            // sizes at the swap check, session_coordinator.dart:1705);
            // yt-dlp's exact `filesize` is only the fallback metadata
            // when the probe cannot tell — never `filesize_approx`,
            // and serving re-probes regardless (HttpRangeSource.len).
            let size = if format.is_pieces() {
                None
            } else {
                let src = HttpRangeSource::with_chunk(
                    format.url.clone(),
                    format.headers.clone(),
                    chunk,
                );
                src.len().or_else(|| {
                    format
                        .filesize
                        .filter(|n| *n > 0)
                        .map(|n| n as u64)
                })
            };
            ProbedTrack {
                kind: track.kind.clone(),
                url: format.url.clone(),
                headers: format.headers.clone(),
                chunk_size: chunk,
                size,
                pieces: format.is_pieces().then(|| super::pieces::probe(format)),
            }
        })
    };

    Ok(ProbedLink {
        title: info.title.clone(),
        uploader: info.uploader.clone(),
        duration: info.duration,
        is_live: info.is_live,
        is_page: true,
        thumbnail: info.thumbnail.clone(),
        tracks,
    })
}

fn run_dump(
    exe: &std::path::Path,
    url: &str,
    cookies: Option<&std::path::Path>,
    cookies_browser: Option<&str>,
    shutdown: &AtomicBool,
) -> Result<serde_json::Value, String> {
    let browser = cookies_browser.filter(|b| !b.trim().is_empty());
    // yt-dlp writes its cookie jar back at exit. Isolate overlapping
    // probes, playback and preloads from that write and from cancellation.
    let private = cookies.filter(|_| browser.is_none()).map(|path| {
        use super::cookies::MAX_COOKIE_FILE_BYTES;
        let mut input = std::fs::File::open(path)?.take(MAX_COOKIE_FILE_BYTES + 1);
        let mut copy = tempfile::NamedTempFile::new()?;
        if std::io::copy(&mut input, &mut copy)? > MAX_COOKIE_FILE_BYTES {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
        }
        Ok(copy.into_temp_path())
    }).transpose().map_err(|_| "could not prepare yt-dlp cookies".to_owned())?;
    let mut args = resolve_args(url, private.as_deref());
    if let Some(browser) = browser {
        let browser = super::cookies::browser_arg(browser)?;
        // --cookies-from-browser rides before the `--` separator.
        let at = args.iter().rposition(|a| a == "--").unwrap_or(args.len());
        args.insert(at, browser);
        args.insert(at, "--cookies-from-browser".to_owned());
    }
    if shutdown.load(Ordering::Acquire) {
        return Err("yt-dlp interrupted".to_owned());
    }
    let mut child: Child = Command::new(exe)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("yt-dlp could not start: {e}"))?;
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    let overflow = Arc::new(AtomicBool::new(false));
    let out_overflow = Arc::clone(&overflow);
    let err_overflow = Arc::clone(&overflow);
    let out_thread = std::thread::spawn(move || read_bounded(stdout, MAX_DUMP_BYTES, &out_overflow));
    let err_thread = std::thread::spawn(move || read_bounded(stderr, MAX_ERROR_BYTES, &err_overflow));
    let deadline = Instant::now() + RESOLVE_TIMEOUT;
    let status: Result<std::process::ExitStatus, String> = loop {
        if overflow.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_thread.join();
            let _ = err_thread.join();
            return Err("yt-dlp output exceeded the size limit".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if shutdown.load(Ordering::Acquire) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("yt-dlp interrupted".to_owned());
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("yt-dlp took longer than {} s", RESOLVE_TIMEOUT.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("yt-dlp could not start: {e}"));
            }
        }
    };
    let status = status?;
    let out = out_thread.join().unwrap_or_default();
    let err_text = errors_text(err_thread.join().unwrap_or_default());
    if overflow.load(Ordering::Acquire) {
        return Err("yt-dlp output exceeded the size limit".to_owned());
    }
    if !status.success() {
        return Err(err_text);
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&out).map_err(|e| format!("unreadable yt-dlp output: {e}"))?;
    Ok(parsed)
}

fn read_bounded<R: Read>(mut pipe: R, limit: usize, overflow: &AtomicBool) -> Vec<u8> {
    let mut captured = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let count = match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        let remaining = limit - captured.len();
        captured.extend_from_slice(&chunk[..count.min(remaining)]);
        if count > remaining {
            overflow.store(true, Ordering::Release);
        }
        // Keep draining both pipes until the subprocess exits, even after
        // either limit is reached. Otherwise it can block on a full pipe.
    }
    captured
}

fn errors_text(bytes: Vec<u8>) -> String {
    yt_dlp_error_text(&String::from_utf8_lossy(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn bounded_pipe_reader_drains_after_limit() {
        let input = b"abcdefghij".to_vec();
        let mut reader = std::io::Cursor::new(input);
        let overflow = AtomicBool::new(false);
        assert_eq!(read_bounded(&mut reader, 4, &overflow), b"abcd");
        assert!(overflow.load(Ordering::Acquire));
        assert_eq!(reader.position(), 10);

        let overflow = AtomicBool::new(false);
        assert_eq!(read_bounded(&b"abcd"[..], 4, &overflow), b"abcd");
        assert!(!overflow.load(Ordering::Acquire));
    }

    #[cfg(unix)]
    #[test]
    fn oversized_output_stops_yt_dlp_without_waiting_for_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fake-yt-dlp");
        std::fs::write(dir.path().join("stdout"), vec![b'x'; MAX_DUMP_BYTES + 1]).unwrap();
        std::fs::write(dir.path().join("stderr"), vec![b'x'; MAX_ERROR_BYTES + 1]).unwrap();
        std::fs::write(&exe, "#!/bin/sh\nroot=${0%/*}\nwhile [ \"$1\" != -- ]; do shift; done\ncase \"$2\" in\n  *stderr) cat \"$root/stderr\" 1>&2 ;;\n  *) cat \"$root/stdout\" ;;\nesac\nexec sleep 10\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        for stream in ["stdout", "stderr"] {
            let start = Instant::now();
            let error = run_dump(
                &exe,
                &format!("https://example.test/{stream}"),
                None,
                None,
                &AtomicBool::new(false),
            )
            .unwrap_err();
            assert_eq!(error, "yt-dlp output exceeded the size limit", "{stream}");
            assert!(start.elapsed() < Duration::from_secs(10), "{stream} stalled");
        }
    }

    #[test]
    fn dart_resolve_args_mirrored() {
        // Dart YtDlp.resolveArgs (yt_dlp.dart:812-819).
        let args = resolve_args("https://example.com/watch?v=1", None);
        assert_eq!(
            args,
            vec![
                "-J", "--no-playlist", "--no-warnings", "--ignore-config",
                "-f", "bv*[height<=1080]+ba/b", "--write-subs", "--sub-langs", "all,-danmaku",
                "--", "https://example.com/watch?v=1",
            ]
        );
        let with = resolve_args("https://x/y", Some(std::path::Path::new("/tmp/cookies.txt")));
        assert_eq!(&with[with.len() - 4..], &["--cookies", "/tmp/cookies.txt", "--", "https://x/y"]);
    }

    #[test]
    fn locate_prefers_env_then_managed_then_path() {
        let dir = std::env::temp_dir().join(format!("starsync-locate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let managed = dir.join("yt-dlp");
        // Nothing present: PATH is consulted.
        assert_eq!(
            locate_binary_with(None, &managed, || Some(PathBuf::from("/usr/bin/yt-dlp"))),
            Some(PathBuf::from("/usr/bin/yt-dlp"))
        );
        // Managed present: it wins over PATH, env wins over both.
        std::fs::write(&managed, b"fake").unwrap();
        assert_eq!(
            locate_binary_with(None, &managed, || panic!("path not consulted")),
            Some(managed.clone())
        );
        assert_eq!(
            locate_binary_with(Some("/opt/yt-dlp"), &managed, || panic!("path not consulted")),
            Some(PathBuf::from("/opt/yt-dlp"))
        );
        assert_eq!(locate_binary_with(Some("  "), &managed, || None), Some(managed));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subprocess_failure_maps_to_plain_words() {
        // /bin/false exits 1 with no stderr: ytDlpErrorText's
        // fallback text, then plain-words passthrough.
        let shutdown = AtomicBool::new(false);
        let err = run_resolve(std::path::Path::new("/bin/false"), "https://x/y", None, None, &shutdown).unwrap_err();
        assert_eq!(err, "yt-dlp failed");
        let outcome = plain_outcome(Err(err), "no cookies were used");
        assert!(matches!(outcome, ResolveOutcome::Failed(t) if t == "yt-dlp failed"));
    }

    #[test]
    fn cookie_note_uses_core_texts_including_browser_profile() {
        assert_eq!(cookie_note(None, None), "no cookies were used");
        assert_eq!(
            cookie_note(Some(std::path::Path::new("/tmp/c.txt")), None),
            "used the cookies file"
        );
        assert_eq!(cookie_note(None, Some("firefox")), "used Firefox's cookies");
        assert_eq!(
            cookie_note(None, Some("firefox:work")),
            "used Firefox (work)'s cookies"
        );
        assert_eq!(
            cookie_note(Some(std::path::Path::new("/tmp/c.txt")), Some("chrome")),
            "used Chrome's cookies",
            "the browser wins over the file"
        );
    }

    #[test]
    fn sign_in_errors_carry_the_cookie_note() {
        let outcome = plain_outcome(Err("HTTP Error 412: Precondition Failed".to_owned()), "no cookies were used");
        assert!(matches!(
            outcome,
            ResolveOutcome::Failed(t) if t == "This site needs cookies (no cookies were used) — Settings → Library & accounts → Web links → Cookies"
        ));
        let outcome = plain_outcome(Err("[x] 1: No video formats found!".to_owned()), "used the cookies file");
        assert!(matches!(
            outcome,
            ResolveOutcome::Failed(t) if t == "No video found: it may need signing in (used the cookies file)"
        ));
    }

    #[test]
    fn plan_classifies_pages_files_and_edl() {
        // The default MediaOpener plan (media/mod.rs): page URLs
        // resolve, media files and EDLs open direct. An own-server
        // /r/ URL named without an extension still classifies as a
        // page here — excluding it is the sink's job (set_server).
        let waker: Waker = Arc::new(|| {});
        let resolver = YtDlpResolver::missing(waker);
        use super::super::OpenPlan;
        assert_eq!(resolver.plan("https://site/watch?v=1"), OpenPlan::Page);
        assert_eq!(resolver.plan("https://cdn/v.mkv"), OpenPlan::Direct);
        assert_eq!(
            resolver.plan("edl://!no_clip;%12%http://h/0/x;!new_stream;!no_clip;%12%http://h/1/x"),
            OpenPlan::Direct
        );
        assert_eq!(
            resolver.plan("http://127.0.0.1:18084/r/default/tok/7/p"),
            OpenPlan::Page,
            "page-shaped until the sink's own-server exclusion"
        );
    }

    #[test]
    fn missing_binary_fails_now_with_plain_words() {
        let waker: Waker = Arc::new(|| {});
        let mut resolver = YtDlpResolver::missing(waker);
        resolver.start("https://example.com/watch", 7);
        let out = resolver.poll();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, 7);
        assert!(matches!(&out[0].1, ResolveOutcome::Failed(t) if t == NOT_FOUND_TEXT));
    }

    #[test]
    #[ignore = "requires yt-dlp, python3 and loopback networking"]
    fn synthetic_zen_and_json_import_reach_local_media() {
        use std::io::{BufRead, BufReader, Write};
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("zen profile");
        std::fs::create_dir(&profile).unwrap();
        // Only a synthetic language preference for the loopback server.
        assert!(Command::new("python3").arg("-c").arg(r#"
import sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    db.execute("CREATE TABLE moz_cookies(host, name, value, path, expiry, isSecure, originAttributes)")
    db.execute("INSERT INTO moz_cookies VALUES ('127.0.0.1','lang','fr','/',4102444800,0,'')")
"#).arg(profile.join("cookies.sqlite")).status().unwrap().success());
        let json = root.path().join("export.json");
        let fixture = r#"[{"domain":"127.0.0.1","name":"lang","value":"fr","hostOnly":true,"expirationDate":4102444800}]"#;
        std::fs::write(&json, fixture).unwrap();
        use starsync_core::cookies::CookieSource;
        let store = crate::media::cookies::YtDlpCookies::new(root.path().join("managed"));
        for zen in [true, false] {
            if zen {
                store.save_browser("zen", profile.to_str().unwrap()).unwrap();
            } else {
                store.import(&json, None).unwrap();
            }
            let (file, spec) = match store.read().unwrap() {
                CookieSource::Browser(b) => (None, Some(b.spec())),
                CookieSource::File(f) => (Some(PathBuf::from(f.path)), None),
            };
            assert_eq!(spec.is_some(), zen);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/test.mp4", listener.local_addr().unwrap());
            let worker = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                let mut headers = BufReader::new(&socket).lines().map_while(Result::ok)
                    .take_while(|line| !line.is_empty());
                let ok = headers.any(|line| line.eq_ignore_ascii_case("cookie: lang=fr"));
                let code = if ok { "200 OK" } else { "403 Forbidden" };
                write!(socket, "HTTP/1.1 {code}\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest").unwrap();
                ok
            });
            let exe = which::which("yt-dlp").unwrap();
            run_dump(&exe, &url, file.as_deref(), spec.as_deref(), &AtomicBool::new(false)).unwrap();
            assert!(worker.join().unwrap());
        }
        assert_eq!(std::fs::read_to_string(json).unwrap(), fixture);
    }

    #[cfg(unix)]
    #[test]
    fn preview_supersession_and_clear_leave_fifo_probes_and_playback_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fake-yt-dlp");
        std::fs::write(&exe, r#"#!/bin/sh
root=${0%/*}
while [ "$1" != "--" ]; do shift; done
case "$2" in
    */preview) touch "$root/preview"; exec sleep 15 ;;
    */playback)
        touch "$root/playing"
        while [ ! -f "$root/release" ]; do sleep 0.02; done ;;
    */clear) touch "$root/clear"; exec sleep 15 ;;
esac
exit 1
"#).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut resolver = YtDlpResolver::with_exe(Some(exe), None, Arc::new(|| {}));
        fn wait(mut ready: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !ready() {
                assert!(Instant::now() < deadline, "worker blocked");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // Different consumers can reuse the same generation number.
        resolver.start_preview("https://example.com/preview", 10);
        wait(|| dir.path().join("preview").exists());
        resolver.start("https://example.com/playback", 10);
        resolver.start_probe("https://example.com/first", 10);
        resolver.start_probe("https://example.com/second", 11);
        wait(|| dir.path().join("playing").exists());
        resolver.start_preview("https://example.com/clear", 12);
        wait(|| dir.path().join("clear").exists());
        resolver.cancel_preview();
        resolver.start_probe("https://example.com/current", 13);
        std::fs::write(dir.path().join("release"), "").unwrap();
        let mut probes = Vec::new();
        let mut playback = Vec::new();
        wait(|| {
            probes.extend(resolver.poll_probes().into_iter().map(|(id, _)| id));
            playback.extend(resolver.poll().into_iter().map(|(id, _)| id));
            probes.contains(&13) && !playback.is_empty()
        });
        assert_eq!(probes, [10, 11, 13]);
        assert_eq!(playback, [10]);
    }

    #[cfg(unix)]
    #[test]
    fn playback_supersedes_silent_child_without_cancelling_fifo_probes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fake-yt-dlp");
        let cookies = dir.path().join("fixture.txt");
        std::fs::write(&cookies, "fixture").unwrap();
        std::fs::write(&exe, r#"#!/bin/sh
root=${0%/*}
while [ "$1" != "--" ]; do
    if [ "$1" = "--cookies" ]; then
        shift
        echo changed > "$1"
    fi
    shift
done
case "$2" in
    */probe)
        touch "$root/probing"
        while [ ! -f "$root/release" ]; do sleep 0.02; done ;;
    */stale)
        touch "$root/resolving"
        exec sleep 15 ;;
esac
exit 1
"#).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut resolver = YtDlpResolver::with_exe(Some(exe), Some(cookies.clone()), Arc::new(|| {}));
        fn wait(mut ready: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !ready() {
                assert!(Instant::now() < deadline, "worker blocked");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        resolver.start_probe("https://example.com/probe", 1);
        resolver.start_probe("https://example.com/second", 2);
        wait(|| dir.path().join("probing").exists());
        resolver.start("https://example.com/stale", 1);
        wait(|| dir.path().join("resolving").exists());
        resolver.start("https://example.com/current", 2);
        let mut done = Vec::new();
        wait(|| {
            done.extend(resolver.poll().into_iter().map(|(id, _)| id));
            !done.is_empty()
        });
        assert_eq!(done, [2]);
        assert!(resolver.poll_probes().is_empty());
        std::fs::write(dir.path().join("release"), "").unwrap();
        let mut probes = Vec::new();
        wait(|| {
            probes.extend(resolver.poll_probes().into_iter().map(|(id, _)| id));
            probes.len() == 2
        });
        assert_eq!(probes, [1, 2]);
        assert_eq!(std::fs::read_to_string(cookies).unwrap(), "fixture");
    }

    // Unix-only: the fake binary is a /bin/sh script made
    // executable via PermissionsExt (a Windows test would need a
    // real .exe stub instead).
    #[cfg(unix)]
    #[test]
    fn abort_kills_a_silent_binary() {
        // A script that never answers (ignoring its yt-dlp args):
        // the poll loop kills it when the shutdown flag lands. The
        // production deadline is the real 25 s constant; here the
        // abort path proves kill-on-stop without waiting it out.
        let exe = {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir().join(format!("starsync-ytdlp-test-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let exe = dir.join("silent-yt-dlp");
            std::fs::write(&exe, "#!/bin/sh\nsleep 30\n").unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            exe
        };
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag.store(true, Ordering::Release);
        });
        let err = run_resolve(&exe, "https://x/y", None, None, &shutdown).unwrap_err();
        let _ = killer.join();
        assert_eq!(err, "yt-dlp interrupted");
    }
}

#[test]
#[ignore = "requires yt-dlp, a public Bilibili video and network access"]
fn bili_live_playback() {
    use mpv_session::{Session, SessionOptions, TrackKind};
    let url = std::env::var("STARSYNC_TEST_BILI_URL").unwrap();
    assert!(super::bili::is_bili(&url));
    let (media, playback) = run_resolve(
        &locate_binary().unwrap(), &url, None, None, &AtomicBool::new(false),
    ).expect("resolve Bilibili");
    assert!(media.load.starts_with("edl://") && media.load.contains("127.0.0.1:"));
    assert!(media.headers.is_empty());
    let mut player = Session::open_sw(media.load, media.headers, (320, 180),
        Arc::new(|| {}), SessionOptions::silent()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut sought = false;
    loop {
        player.poll();
        assert!(player.take_error().is_none(), "playback failed");
        if player.has_frame() && player.position().unwrap_or_default() > 0.1 {
            if !sought {
                assert!(player.tracks().iter().any(|t| t.ty == TrackKind::Audio));
                player.seek(4.0);
                sought = true;
            } else if player.position().unwrap_or_default() >= 4.0 && !player.seeking() {
                break;
            }
        }
        assert!(Instant::now() < deadline, "no playback after opening or seeking");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(player);
    drop(playback);
}
