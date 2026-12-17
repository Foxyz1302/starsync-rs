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
/// Binary-missing error, plain words.
pub const NOT_FOUND_TEXT: &str = "yt-dlp not found: install yt-dlp or set STARSYNC_YTDLP";

enum ResolveCmd {
    Resolve {
        generation: u64,
        url: String,
        exe: PathBuf,
        cookies: Option<PathBuf>,
        cookies_browser: Option<String>,
    },
    Probe {
        generation: u64,
        url: String,
        exe: PathBuf,
        cookies: Option<PathBuf>,
        cookies_browser: Option<String>,
    },
}

/// The app's media opener: every page URL goes to the worker thread
/// running yt-dlp; results land on an mpsc the UI drains in `poll`,
/// waking the UI through the Rune `Waker` as they arrive.
pub struct YtDlpResolver {
    cmd_tx: Option<mpsc::Sender<ResolveCmd>>,
    event_rx: mpsc::Receiver<(u64, ResolveOutcome)>,
    probe_rx: mpsc::Receiver<(u64, ProbeOutcome)>,
    ready: VecDeque<(u64, ResolveOutcome)>,
    ready_probes: VecDeque<(u64, ProbeOutcome)>,
    exe: Option<Option<PathBuf>>,
    cookies: Option<PathBuf>,
    cookies_browser: Option<String>,
    resolved: Option<ResolvedMedia>,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl YtDlpResolver {
    /// Locate lazily, cookies from the environment, worker thread up.
    pub fn new(waker: Waker) -> Self {
        Self::with_exe(None, env_cookies(), waker)
    }

    /// Resolver over an explicit binary (`None`: locate on first use;
    /// `Some(None)` is not expressible — tests that need a missing
    /// binary use [`YtDlpResolver::missing`] instead).
    fn with_exe(exe: Option<PathBuf>, cookies: Option<PathBuf>, waker: Waker) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<ResolveCmd>();
        let (event_tx, event_rx) = mpsc::channel::<(u64, ResolveOutcome)>();
        let (probe_tx, probe_rx) = mpsc::channel::<(u64, ProbeOutcome)>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let join = std::thread::Builder::new()
            .name("starsync-ytdlp".to_owned())
            .spawn(move || worker_loop(cmd_rx, event_tx, probe_tx, waker, thread_shutdown))
            .ok();
        Self {
            cmd_tx: (join.is_some()).then_some(cmd_tx),
            event_rx,
            probe_rx,
            ready: VecDeque::new(),
            ready_probes: VecDeque::new(),
            exe: exe.map(Some),
            cookies,
            cookies_browser: None,
            resolved: None,
            shutdown,
            join,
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

    fn remember_page(&mut self, media: &ResolvedMedia) {
        self.resolved = Some(media.clone());
    }

    fn invalidate_binary(&mut self) {
        self.exe = None;
    }

    fn set_cookies(&mut self, file: Option<PathBuf>, browser: Option<String>) {
        self.cookies = file;
        self.cookies_browser = browser;
    }

    fn start(&mut self, url: &str, generation: u64) {
        let Some(exe) = self.binary() else {
            self.fail_now(generation, NOT_FOUND_TEXT.to_owned());
            return;
        };
        let sent = match &self.cmd_tx {
            Some(tx) => tx
                .send(ResolveCmd::Resolve {
                    generation,
                    url: url.to_owned(),
                    exe,
                    cookies: self.cookies.clone(),
                        cookies_browser: self.cookies_browser.clone(),
                })
                .is_ok(),
            None => false,
        };
        if !sent {
            self.fail_now(generation, NOT_FOUND_TEXT.to_owned());
        }
    }

    fn poll(&mut self) -> Vec<(u64, ResolveOutcome)> {
        let mut out: Vec<(u64, ResolveOutcome)> = self.ready.drain(..).collect();
        while let Ok(item) = self.event_rx.try_recv() {
            out.push(item);
        }
        for (_, outcome) in &out {
            if let ResolveOutcome::Resolved(m, _) = outcome {
                self.resolved = Some(m.clone());
            }
        }
        out
    }

    fn resolved(&self) -> Option<&ResolvedMedia> {
        self.resolved.as_ref()
    }

    fn start_probe(&mut self, url: &str, generation: u64) {
        let Some(exe) = self.binary() else {
            self.fail_probe_now(generation, NOT_FOUND_TEXT.to_owned());
            return;
        };
        let sent = match &self.cmd_tx {
            Some(tx) => tx
                .send(ResolveCmd::Probe {
                    generation,
                    url: url.to_owned(),
                    exe,
                    cookies: self.cookies.clone(),
                        cookies_browser: self.cookies_browser.clone(),
                })
                .is_ok(),
            None => false,
        };
        if !sent {
            self.fail_probe_now(generation, NOT_FOUND_TEXT.to_owned());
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
        self.cmd_tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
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

fn worker_loop(
    cmd_rx: mpsc::Receiver<ResolveCmd>,
    event_tx: mpsc::Sender<(u64, ResolveOutcome)>,
    probe_tx: mpsc::Sender<(u64, ProbeOutcome)>,
    waker: Waker,
    shutdown: Arc<AtomicBool>,
) {
    while !shutdown.load(Ordering::Acquire) {
        match cmd_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ResolveCmd::Resolve {
                generation,
                url,
                exe,
                cookies,
                cookies_browser,
            }) => {
                let outcome = run_resolve(&exe, &url, cookies.as_deref(), cookies_browser.as_deref(), &shutdown);
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                let outcome = plain_outcome(outcome, &cookie_note(cookies.as_deref(), cookies_browser.as_deref()));
                if event_tx.send((generation, outcome)).is_ok() {
                    waker();
                }
            }
            Ok(ResolveCmd::Probe {
                generation,
                url,
                exe,
                cookies,
                cookies_browser,
            }) => {
                let outcome = match run_probe(&exe, &url, cookies.as_deref(), cookies_browser.as_deref(), &shutdown) {
                    Ok(link) => ProbeOutcome::Probed(link),
                    Err(text) => {
                        let plain = starsync_core::play_error_text(&text);
                        let note_text = cookie_note(cookies.as_deref(), cookies_browser.as_deref());
                        let note = if starsync_core::may_need_sign_in(&text) {
                            Some(note_text.as_str())
                        } else {
                            None
                        };
                        ProbeOutcome::Failed(starsync_core::with_cookie_note(&plain, note))
                    }
                };
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if probe_tx.send((generation, outcome)).is_ok() {
                    waker();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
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
) -> Result<ProbedLink, String> {
    if !starsync_core::is_page_url(url) {
        // A media file: its size is the range probe's answer
        // (Dart's LinkProbe.file size, link_probe.dart:234-236).
        let src = HttpRangeSource::new(url.to_owned(), Vec::new());
        let size = src.len();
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
    let mut tracks = Vec::with_capacity(info.tracks.len());
    for track in &info.tracks {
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
        tracks.push(ProbedTrack {
            kind: track.kind.clone(),
            url: format.url.clone(),
            headers: format.headers.clone(),
            chunk_size: chunk,
            size,
            pieces: format.is_pieces().then(|| super::pieces::probe(format)),
        });
    }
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
    let mut args = resolve_args(url, cookies.filter(|_| browser.is_none()));
    if let Some(browser) = browser {
        let browser = super::cookies::browser_arg(browser)?;
        // --cookies-from-browser rides before the `--` separator.
        let at = args.iter().rposition(|a| a == "--").unwrap_or(args.len());
        args.insert(at, browser);
        args.insert(at, "--cookies-from-browser".to_owned());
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
    let out_thread = std::thread::spawn(move || read_all(stdout));
    let err_thread = std::thread::spawn(move || read_all(stderr));
    let deadline = Instant::now() + RESOLVE_TIMEOUT;
    let status: Result<std::process::ExitStatus, String> = loop {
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
                return Err(format!("yt-dlp could not start: {e}"));
            }
        }
    };
    let status = status?;
    let out = out_thread.join().unwrap_or_default();
    let err_text = errors_text(err_thread.join().unwrap_or_default());
    if !status.success() {
        return Err(err_text);
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&out).map_err(|e| format!("unreadable yt-dlp output: {e}"))?;
    Ok(parsed)
}

fn read_all<R: Read>(mut pipe: R) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = pipe.read_to_end(&mut buf);
    buf
}

fn errors_text(bytes: Vec<u8>) -> String {
    yt_dlp_error_text(&String::from_utf8_lossy(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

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
        assert!(resolver.resolved().is_none());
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
