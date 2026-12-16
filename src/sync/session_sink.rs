//! The app's `PlayerSink`: wraps the `Option<Session>` the shell owns
//! through a [`SessionBackend`], and puts the media opener in front
//! of every open: direct URLs open at once; page URLs stop the old
//! media, resolve asynchronously, and open the resolved load string
//! (stream URL or mpv EDL) with its headers when the answer lands.
//!
//! `mpv-session` opens one source per `Session` (no reopen/stop
//! verb), so the real backend's `open` drops the current session and
//! opens a fresh exported one (the GPU path `main.rs` uses for the
//! startup clip), and `stop` drops it. The shell re-applies
//! volume/mute/rate after an open (see `take_opened`) and keeps
//! painting `State.session` as usual — the poll loop hands the slot
//! over for the duration of one sync drain.
//!
//! A resolution that lands for a superseded open (a newer media, or
//! a stop, arrived meanwhile) is dropped by generation. Resolver
//! failures arrive already in plain words and ride the existing
//! error path (`take_error` → the coordinator's report); the last
//! resolved media is recorded here for the live slice.
//!
//! URLs on this session's own server (`/r/…`, `/j/…`, `/m/…` — set
//! through [`SessionSink::set_server`]) always open directly, however
//! page-shaped the name is: Dart's `_isPage` excludes the server's own
//! host (media_pipeline.dart:201-207), so a relay URL whose name has no
//! media extension is not handed to yt-dlp.

use mpv_session::{Session, SessionOptions, fit_render_size};
use rune::Waker;
use starsync_core::ResolvedMedia;

use super::coordinator::PlayerSink;
use crate::media::{MediaOpener, OpenPlan, ResolveOutcome};

/// One playing source behind the sink (the real one wraps the
/// shell's session slot; tests record opens instead of opening mpv).
pub trait SessionBackend {
    fn position(&self) -> f64;
    fn duration(&self) -> f64;
    fn buffered_secs(&self) -> f64;
    fn is_playing(&self) -> bool;
    fn play(&mut self);
    fn pause(&mut self);
    fn seek(&mut self, secs: f64);
    fn set_rate(&mut self, rate: f64);
    /// Open [load] (a file, stream URL or mpv EDL) with [headers],
    /// replacing whatever plays. `Err` is shown as-is.
    fn open(&mut self, load: &str, headers: &[(String, String)]) -> Result<(), String>;
    /// Drop the current media.
    fn stop(&mut self);
    fn take_error(&mut self) -> Option<String>;
}

/// The real backend: the shell's session slot, opened exported.
pub struct RealBackend<'a> {
    pub session: &'a mut Option<Session>,
    pub target: (u32, u32),
    pub waker: Waker,
    pub audio: bool,
}

impl SessionBackend for RealBackend<'_> {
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

    fn open(&mut self, load: &str, headers: &[(String, String)]) -> Result<(), String> {
        // Drop first: one source per Session, and the drop joins the old
        // backend's render thread before the new engine starts.
        *self.session = None;
        let target = fit_render_size(self.target, None);
        let options = SessionOptions { audio: self.audio };
        match Session::open_exported(
            load.to_owned(),
            headers.to_vec(),
            target,
            self.waker.clone(),
            options,
        ) {
            Ok(session) => {
                *self.session = Some(session);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn stop(&mut self) {
        *self.session = None;
    }

    fn take_error(&mut self) -> Option<String> {
        self.session.as_mut().and_then(|s| s.take_error())
    }
}

/// Borrowing adapter over the shell's session slot and the media
/// opener. Constructed per sync drain; lives only for the drain.
pub struct SessionSink<'a, B: SessionBackend = RealBackend<'a>> {
    backend: B,
    opener: &'a mut dyn MediaOpener,
    pending_error: Option<String>,
    opened: bool,
    generation: u64,
    pending: Option<u64>,
    resolved: Option<ResolvedMedia>,
    just_opened: bool,
    /// The dialled server's host:port; its own URLs open directly.
    server: Option<(String, u16)>,
}

impl<'a, B: SessionBackend> SessionSink<'a, B> {
    pub fn new(backend: B, opener: &'a mut dyn MediaOpener) -> Self {
        Self {
            backend,
            opener,
            pending_error: None,
            opened: false,
            generation: 0,
            pending: None,
            resolved: None,
            just_opened: false,
            server: None,
        }
    }

    /// The server this session dialled (host as dialled, brackets and
    /// all): URLs on it are this server's own (`/r/`, `/j/`, `/m/`)
    /// and never resolve as web pages.
    pub fn set_server(&mut self, host: &str, port: u16) {
        self.server = Some((host.to_owned(), port));
    }

    /// A fresh session was opened during this drain (the shell should
    /// re-apply volume/mute/rate to it).
    pub fn take_opened(&mut self) -> bool {
        let opened = self.opened;
        self.opened = false;
        opened
    }

    /// The media most recently resolved and opened here (the live
    /// slice reads `is_live` and the duration from this).
    pub fn resolved_media(&self) -> Option<&ResolvedMedia> {
        self.resolved.as_ref()
    }

    pub fn resolved_is_live(&self) -> bool {
        self.resolved.as_ref().is_some_and(|m| m.is_live)
    }

    pub fn resolved_duration(&self) -> Option<f64> {
        self.resolved.as_ref().and_then(|m| m.duration_secs)
    }

    /// Whether a page resolution is in flight.
    pub fn resolving(&self) -> bool {
        self.pending.is_some()
    }

    fn apply_pending(&mut self) {
        for (generation, outcome) in self.opener.poll() {
            if self.pending != Some(generation) {
                continue; // superseded by a newer open or a stop
            }
            match outcome {
                ResolveOutcome::Resolved(media) => {
                    self.pending = None;
                    let load = media.load.clone();
                    let headers = media.headers.clone();
                    self.resolved = Some(media);
                    match self.backend.open(&load, &headers) {
                        Ok(()) => {
                            self.opened = true;
                            self.just_opened = true;
                        }
                        Err(error) => {
                            self.pending_error = Some(error);
                        }
                    }
                }
                ResolveOutcome::Failed(text) => {
                    self.pending = None;
                    self.pending_error = Some(text);
                }
            }
        }
    }
}

impl<B: SessionBackend> PlayerSink for SessionSink<'_, B> {
    fn position(&self) -> f64 {
        self.backend.position()
    }

    fn duration(&self) -> f64 {
        self.backend.duration()
    }

    fn buffered_secs(&self) -> f64 {
        self.backend.buffered_secs()
    }

    fn is_playing(&self) -> bool {
        self.backend.is_playing()
    }

    fn play(&mut self) {
        self.backend.play();
    }

    fn pause(&mut self) {
        self.backend.pause();
    }

    fn seek(&mut self, secs: f64) {
        self.backend.seek(secs);
    }

    fn set_rate(&mut self, rate: f64) {
        self.backend.set_rate(rate);
    }

    fn open(&mut self, url: &str) {
        self.generation += 1;
        self.pending = None;
        self.resolved = None;
        self.just_opened = false;
        // This server's own URL (a relay/file/Jellyfin-relay link the
        // coordinator built): direct whatever its name looks like.
        let own_server = self
            .server
            .as_ref()
            .is_some_and(|(host, port)| url_is_on_server(url, host, *port));
        let plan = if own_server {
            OpenPlan::Direct
        } else {
            self.opener.plan(url)
        };
        match plan {
            OpenPlan::Direct => match self.backend.open(url, &[]) {
                Ok(()) => {
                    self.opened = true;
                }
                Err(error) => {
                    self.pending_error = Some(error);
                }
            },
            OpenPlan::Page => {
                // Nobody sees the previous media while the page
                // resolves (Dart's pipeline stops it at once).
                self.backend.stop();
                self.opener.start(url, self.generation);
                self.pending = Some(self.generation);
            }
        }
    }

    fn stop(&mut self) {
        self.generation += 1;
        self.pending = None;
        self.resolved = None;
        self.just_opened = false;
        self.backend.stop();
    }

    fn take_error(&mut self) -> Option<String> {
        if let Some(error) = self.pending_error.take() {
            return Some(error);
        }
        self.backend.take_error()
    }

    fn poll_pending(&mut self) {
        self.apply_pending();
    }

    fn take_just_opened(&mut self) -> bool {
        let just = self.just_opened;
        self.just_opened = false;
        just
    }
}

/// Whether [url] is an http(s) URL on [host]:[port] (the server this
/// session dialled; Dart `_isPage`'s host+port check,
/// media_pipeline.dart:204-205). Hosts compare unbracketed and
/// case-insensitively; a missing port reads as the scheme default.
pub fn url_is_on_server(url: &str, host: &str, port: u16) -> bool {
    let (scheme, rest) = match url.split_once("://") {
        Some(pair) => pair,
        None => return false,
    };
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "http" => 80,
        "https" => 443,
        _ => return false,
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('@')
        .next()
        .unwrap_or_default();
    if authority.is_empty() {
        return false;
    }
    let bare = |h: &str| {
        h.strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(h)
            .to_ascii_lowercase()
    };
    let (url_host, url_port) = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((inside, after)) => {
                let port = after
                    .strip_prefix(':')
                    .and_then(|p| p.parse::<u16>().ok())
                    .unwrap_or(default_port);
                (inside.to_owned(), port)
            }
            None => return false,
        },
        None => match authority.rsplit_once(':') {
            Some((h, p)) => match p.parse::<u16>() {
                Ok(port) => (h.to_owned(), port),
                Err(_) => (authority.to_owned(), default_port),
            },
            None => (authority.to_owned(), default_port),
        },
    };
    bare(&url_host) == bare(host) && url_port == port
}

#[cfg(test)]
pub struct FakeBackend {
    pub opens: Vec<(String, Vec<(String, String)>)>,
    pub stops: usize,
    pub fail_with: Option<String>,
    position: f64,
    duration: f64,
    buffered: f64,
    playing: bool,
    error: Option<String>,
}

#[cfg(test)]
impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl FakeBackend {
    pub fn new() -> Self {
        Self {
            opens: Vec::new(),
            stops: 0,
            fail_with: None,
            position: 0.0,
            duration: 0.0,
            buffered: 0.0,
            playing: false,
            error: None,
        }
    }
}

#[cfg(test)]
impl SessionBackend for FakeBackend {
    fn position(&self) -> f64 {
        self.position
    }
    fn duration(&self) -> f64 {
        self.duration
    }
    fn buffered_secs(&self) -> f64 {
        self.buffered
    }
    fn is_playing(&self) -> bool {
        self.playing
    }
    fn play(&mut self) {
        self.playing = true;
    }
    fn pause(&mut self) {
        self.playing = false;
    }
    fn seek(&mut self, secs: f64) {
        self.position = secs;
    }
    fn set_rate(&mut self, _rate: f64) {}
    fn open(&mut self, load: &str, headers: &[(String, String)]) -> Result<(), String> {
        if let Some(error) = &self.fail_with {
            return Err(error.clone());
        }
        self.opens.push((load.to_owned(), headers.to_vec()));
        self.position = 0.0;
        Ok(())
    }
    fn stop(&mut self) {
        self.stops += 1;
    }
    fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::FakeOpener;

    fn resolved_page() -> ResolvedMedia {
        ResolvedMedia {
            load: "edl://!no_clip;%19%https://cdn.example/v;!new_stream;!no_clip;%19%https://cdn.example/a"
                .to_owned(),
            headers: vec![
                ("User-Agent".to_owned(), "UA".to_owned()),
                ("Cookie".to_owned(), "s=1".to_owned()),
            ],
            title: "Page".to_owned(),
            duration_secs: Some(95.5),
            is_live: false,
            subtitles: Vec::new(),
            thumbnail: Some("https://img/t.jpg".to_owned()),
        }
    }

    #[test]
    fn direct_url_opens_immediately_without_resolver() {
        let mut opener = FakeOpener::new();
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener);
        sink.open("https://cdn.example/ep06.mkv");
        assert_eq!(
            sink.backend.opens,
            vec![("https://cdn.example/ep06.mkv".to_owned(), Vec::new())]
        );
        assert!(sink.take_opened());
        assert!(!sink.resolving());
        drop(sink);
        assert!(opener.started().is_empty(), "resolver never asked");
    }

    #[test]
    fn page_url_pends_then_opens_resolved_edl_with_headers() {
        let mut opener = FakeOpener::new()
            .plan_url("https://example.com/watch?v=1", OpenPlan::Page)
            .outcome_resolved("https://example.com/watch?v=1", resolved_page());
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener);
        sink.open("https://cdn.example/old.mkv"); // something playing
        sink.open("https://example.com/watch?v=1");
        assert!(sink.resolving(), "pending until the answer lands");
        assert_eq!(sink.backend.opens.len(), 1, "page not opened yet");
        assert_eq!(sink.backend.stops, 1, "previous media stopped at once");

        sink.poll_pending();
        assert!(!sink.resolving());
        assert_eq!(sink.backend.opens.len(), 2);
        let (load, headers) = &sink.backend.opens[1];
        assert!(load.starts_with("edl://"), "EDL opened: {load}");
        assert_eq!(
            headers,
            &vec![
                ("User-Agent".to_owned(), "UA".to_owned()),
                ("Cookie".to_owned(), "s=1".to_owned()),
            ]
        );
        // Recorded for the live slice.
        let media = sink.resolved_media().expect("resolved recorded");
        assert_eq!(media.title, "Page");
        assert!(!sink.resolved_is_live());
        assert_eq!(sink.resolved_duration(), Some(95.5));
        assert!(sink.take_just_opened(), "late open flagged for the tick resync");
        assert!(sink.take_opened());
        drop(sink);
        assert_eq!(opener.started(), vec!["https://example.com/watch?v=1"]);
    }

    #[test]
    fn resolver_failure_becomes_the_plain_words_error() {
        let mut opener = FakeOpener::new()
            .plan_url("https://example.com/watch?v=1", OpenPlan::Page)
            .outcome_failed("https://example.com/watch?v=1", "Not allowed (403)");
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener);
        sink.open("https://example.com/watch?v=1");
        sink.poll_pending();
        assert!(!sink.resolving());
        assert!(sink.backend.opens.is_empty(), "nothing opened");
        assert_eq!(sink.take_error().as_deref(), Some("Not allowed (403)"));
    }

    #[test]
    fn superseded_resolution_is_dropped() {
        let mut opener = FakeOpener::new()
            .plan_url("https://example.com/watch?v=1", OpenPlan::Page)
            .outcome_resolved("https://example.com/watch?v=1", resolved_page());
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener);
        sink.open("https://example.com/watch?v=1");
        sink.open("https://cdn.example/new.mkv");
        sink.poll_pending();
        assert_eq!(sink.backend.opens.len(), 1);
        assert_eq!(sink.backend.opens[0].0, "https://cdn.example/new.mkv");
        assert!(sink.resolved_media().is_none());

        // And a stop supersedes the same way.
        sink.open("https://example.com/watch?v=1");
        sink.stop();
        sink.poll_pending();
        assert_eq!(sink.backend.opens.len(), 1, "stopped page never opens");
        assert_eq!(sink.take_error(), None);
    }

    #[test]
    fn own_server_url_opens_directly_even_when_page_shaped() {
        // The relay URL's name ("p") has no media extension, so the
        // opener would call it a page — but it is this server's own,
        // and Dart's _isPage excludes the server's host. Even a
        // scripted Page plan must not send it to the resolver.
        let url = "http://127.0.0.1:18084/r/default/tok1/7/p";
        let mut opener = FakeOpener::new().plan_url(url, OpenPlan::Page);
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener);
        sink.set_server("127.0.0.1", 18084);
        sink.open(url);
        assert!(!sink.resolving(), "opened at once, not resolving");
        assert_eq!(
            sink.backend.opens,
            vec![(url.to_owned(), Vec::new())],
            "the /r/ URL itself opened"
        );
        drop(sink);
        assert!(opener.started().is_empty(), "resolver never asked");

        // Without set_server the same URL goes the opener's way.
        let mut opener = FakeOpener::new().plan_url(url, OpenPlan::Page);
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener);
        sink.open(url);
        assert!(sink.resolving(), "page-shaped off-server URL resolves");
        drop(sink);
        assert_eq!(opener.started(), vec![url]);
    }

    #[test]
    fn url_is_on_server_matches_host_and_port() {
        assert!(url_is_on_server("http://127.0.0.1:18084/r/x", "127.0.0.1", 18084));
        assert!(url_is_on_server("http://user@[::1]:18084/r", "[::1]", 18084));
        assert!(url_is_on_server("http://[::1]:18084/r", "::1", 18084));
        assert!(url_is_on_server("http://EXAMPLE.org:9/j/x", "example.org", 9));
        assert!(!url_is_on_server("http://127.0.0.1:9999/r", "127.0.0.1", 18084));
        assert!(!url_is_on_server("http://127.0.0.2:18084/r", "127.0.0.1", 18084));
        assert!(!url_is_on_server("https://cdn.example/v.mkv", "127.0.0.1", 18084));
        assert!(!url_is_on_server("edl://!no_clip;%3%a;b", "127.0.0.1", 18084));
        assert!(url_is_on_server("http://h/m/x", "h", 80), "scheme default port");
    }

    #[test]
    fn backend_open_failure_surfaces_as_error() {
        let mut opener = FakeOpener::new();
        let mut backend = FakeBackend::new();
        backend.fail_with = Some("mpv init failed: boom".to_owned());
        let mut sink = SessionSink::new(backend, &mut opener);
        sink.open("https://cdn.example/ep06.mkv");
        assert_eq!(sink.take_error().as_deref(), Some("mpv init failed: boom"));
        assert!(!sink.take_opened());
    }
}
