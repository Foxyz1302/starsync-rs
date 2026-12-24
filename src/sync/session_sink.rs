//! The app's `PlayerSink`: wraps the `Option<Session>` the shell owns
//! through a [`SessionBackend`], and puts the media opener in front
//! of every open: direct URLs bypass resolution; page URLs stop the old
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

mod cold;
pub(crate) use cold::Opening;

use std::sync::{Arc, Mutex};
use std::time::Instant;

use mpv_session::{ExternalSubtitle, Session, SessionOptions};
use rune::Waker;
use starsync_core::{JellyfinRef, ResolvedMedia};

use super::coordinator::PlayerSink;
use crate::jellyfin::client::ResolvedOwn;
use crate::jellyfin::{
    AccountSnap, AccountsStore, JellyfinService, PlayerSnapshot, ReportEvent, Reporter, ResolveEvent,
    TrackPrefsStore, choose_tracks,
};
use crate::media::ytdlp::{Page, PageConfig};
use crate::media::{MediaOpener, OpenPlan, ResolveOutcome};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One playing source behind the sink (the real one wraps the
/// shell's session slot; tests record opens instead of opening mpv).
pub trait SessionBackend {
    fn shared_load(&mut self) -> Option<String> {
        self.links().and_then(|links| links.load())
    }
    fn links(&mut self) -> Option<&mut crate::media::shared::Links> { None }
    fn take_page(&mut self, _url: &str, _config: &PageConfig) -> Option<Page> { None }
    fn ready_to_seek(&self) -> bool { true }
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
    /// A pending stage must land before attaching tracks or reporting
    /// progress. A matching warm player can still be installed at once.
    fn open(
        &mut self, load: &str, headers: &[(String, String)], stage: &mut Opening<Session>,
    ) -> Result<(), String>;
    fn install(&mut self, _session: Session) {
        unreachable!("only staging backends produce a session")
    }
    /// Drop the current media.
    fn stop(&mut self);
    fn take_error(&mut self) -> Option<String>;
    fn attach_subtitles(&mut self, tracks: Vec<ExternalSubtitle>, preferred: Option<i64>);
    fn subtitle_ids(&self) -> &[(i64, i64)] { &[] }

    /// The currently selected mpv track ids (`aid`, `sid`); `None`
    /// where none/off. Default: no tracks (fakes that don't care).
    fn track_ids(&self) -> (Option<i64>, Option<i64>) {
        (None, None)
    }
    /// Apply a track carry-over pick: `Some(aid)` selects that
    /// audio track, `Some(sid)` that subtitle track, and
    /// [subtitles_off] `true` turns subtitles off. `None` fields
    /// without off keep the player's choice. Default: no-op.
    fn set_track_ids(&mut self, _aid: Option<i64>, _sid: Option<i64>, _subtitles_off: bool) {}
    // -- live streams --------------------------------------------------
    /// The stream time of the player's 0 (`demuxer-start-time`).
    fn stream_start(&self) -> Option<f64> {
        None
    }
    /// Whether the player stopped at the end of what it had.
    fn completed(&self) -> bool {
        false
    }
    /// What mpv's cache holds, in player time.
    fn cached_ranges(&self) -> mpv_session::CacheRanges {
        mpv_session::CacheRanges::default()
    }
    /// Reload the current source from the top.
    fn reload(&mut self) {}
    /// Reopen the current source [segments] behind its live edge.
    fn reopen_live(&mut self, _segments: i64) -> bool {
        false
    }
    /// The next open is a live stream's (opened live).
    fn set_live(&mut self, _live: bool) {}
    /// The load currently open (URL + headers), if any.
    fn live_load(&self) -> Option<(String, Vec<(String, String)>)> {
        None
    }
}

/// The real backend: the shell's session slot, opened exported.
pub struct RealBackend<'a> {
    pub session: &'a mut Option<Session>,
    pub(crate) preload: &'a mut crate::state::preload::QueuePreload,
    pub target: (u32, u32),
    pub waker: Waker,
    pub audio: bool,
    pub(crate) settings: &'a crate::state::ConnectSettings,
    pub(crate) shader_open_problem: &'a mut Option<String>,
    /// The next open is a live stream's (opened live: never
    /// cache-paused at its edge).
    pub live: bool,
    /// Test seam: accept opens without touching mpv.
    #[cfg(test)]
    pub(crate) no_player: bool,
}

impl SessionBackend for RealBackend<'_> {
    fn links(&mut self) -> Option<&mut crate::media::shared::Links> { Some(&mut self.preload.links) }
    fn take_page(&mut self, url: &str, config: &PageConfig) -> Option<Page> {
        self.preload.take_page(url, config)
    }
    fn ready_to_seek(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.position().is_some())
    }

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

    fn open(
        &mut self, load: &str, headers: &[(String, String)], stage: &mut Opening<Session>,
    ) -> Result<(), String> {
        #[cfg(test)]
        if self.no_player {
            let _ = (load, headers);
            return Ok(());
        }
        // Silence and detach the previous slot before promoting or opening.
        self.preload.retire_player(self.session);
        // Raw destination: the session fits its render size itself
        // (capped, or screen-size when sharp video is on).
        let target = self.target;
        if let Some(session) = self.preload.promote(load, headers, self.live) {
            // Follow-destination sizing (not fixed-export): install
            // applies the sharp-video render cap first, then the
            // target lands once at the right cap.
            self.install(session);
            if let Some(session) = self.session.as_mut() {
                session.set_target(target);
            }
            return Ok(());
        }
        // The coordinator owns transport. Even live opens must stay silent
        // if the room moves on before the worker can hand the player over.
        let options = SessionOptions {
            audio: self.audio,
            live: self.live,
            start_paused: true,
            cache_dir: Some(std::sync::Arc::new(crate::platform::paths::mpv_cache_dir_current())),
            ..Default::default()
        };
        let load = load.to_owned();
        let headers = headers.to_vec();
        let wake = self.waker.clone();
        stage.start(wake.clone(), move || {
            Session::open_exported(load, headers, target, wake, options)
        })
    }

    fn install(&mut self, mut session: Session) {
        *self.shader_open_problem = crate::state::configure_video(&mut session, self.settings);
        *self.session = Some(session);
    }

    fn stop(&mut self) {
        self.preload.retire_player(self.session);
    }

    fn take_error(&mut self) -> Option<String> {
        self.session.as_mut().and_then(|s| s.take_error())
    }

    fn attach_subtitles(&mut self, tracks: Vec<ExternalSubtitle>, preferred: Option<i64>) {
        if let Some(session) = self.session.as_mut() {
            session.attach_subtitles(tracks, preferred);
        }
    }

    fn subtitle_ids(&self) -> &[(i64, i64)] {
        self.session.as_ref().map_or(&[], Session::external_subtitle_ids)
    }

    fn track_ids(&self) -> (Option<i64>, Option<i64>) {
        self.session.as_ref().map_or((None, None), |s| s.current_track_ids())
    }

    fn set_track_ids(&mut self, aid: Option<i64>, sid: Option<i64>, subtitles_off: bool) {
        if let Some(session) = self.session.as_mut() {
            if let Some(aid) = aid {
                session.set_audio_track(aid);
            }
            if subtitles_off {
                session.set_subtitle_track(None);
            } else if let Some(sid) = sid {
                session.set_subtitle_track(Some(sid));
            }
        }
    }

    fn stream_start(&self) -> Option<f64> {
        self.session.as_ref().and_then(|s| s.stream_start())
    }

    fn completed(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.completed())
    }

    fn cached_ranges(&self) -> mpv_session::CacheRanges {
        self.session.as_ref().map_or_else(mpv_session::CacheRanges::default, |s| s.cached_ranges())
    }

    fn reload(&mut self) {
        if let Some(session) = self.session.as_mut() {
            session.reload();
        }
    }

    fn reopen_live(&mut self, segments: i64) -> bool {
        self.session.as_ref().is_some_and(|s| s.reopen_live(segments))
    }

    fn set_live(&mut self, live: bool) {
        self.live = live;
    }

    fn live_load(&self) -> Option<(String, Vec<(String, String)>)> {
        // The session remembers its open across drains (the shell
        // hands the slot over for one drain at a time).
        self.session.as_ref().and_then(|s| s.opened_load().cloned())
    }
}

/// What opening a Jellyfin ref decided (Dart's `JellyfinPlan`
/// outcomes, session_media.dart:182-300).
pub enum JfStart {
    /// Own-account resolve is running on the worker; the open
    /// lands via `poll` (or falls back then).
    ResolvingOwn,
    /// A fallback URL opened at once (the server's `/j/` login, a
    /// member's `/r/`, or this member's own pasted link).
    RelayOpened,
    RelayWaiting,
    /// No route: the blocked message is on the plan.
    Blocked,
    /// A fallback open failed; the error rides the sink's.
    OpenFailed(String),
}

enum JfPlan {
    None,
    Resolving {
        ref_: JellyfinRef,
        account: AccountSnap,
        fallback: Option<String>,
        via_member: bool,
    },
    OpeningOwn {
        ref_: JellyfinRef,
        account: AccountSnap,
        resolved: Box<ResolvedOwn>,
    },
    WaitingRelay {
        ref_: JellyfinRef,
        fallback: String,
        via_member: bool,
        problem: Option<&'static str>,
    },
    Own {
        ref_: JellyfinRef,
        guest: crate::jellyfin::guest::Input,
    },
    Relay {
        ref_: JellyfinRef,
        via_member: bool,
        problem: Option<&'static str>,
    },
    Blocked {
        message: String,
    },
}

/// What one `poll` of the Jellyfin machine produced for the sink.
pub struct JfPoll {
    /// An own-account stream opened just now (seek resync follows,
    /// like a late page resolution).
    pub opened_now: bool,
    /// An open failure in plain words.
    pub error: Option<String>,
}

/// Dart `BlockedPlay.message` (session_media.dart:236-240):
/// "No Jellyfin account here for <where>, and nobody is passing
/// it on", plus the problem in parens when there is one.
fn blocked_message(server_name: Option<&str>, problem: Option<&str>) -> String {
    let where_ = server_name.filter(|n| !n.is_empty()).unwrap_or("that Jellyfin server");
    let base = format!("No Jellyfin account here for {where_}, and nobody is passing it on");
    match problem {
        Some(problem) => format!("{base} ({problem})"),
        None => base,
    }
}

const EXPIRED_PROBLEM: &str = "your sign-in expired, reconnect it in Settings → Library & accounts";

/// The Jellyfin playback state machine behind the sink (Dart
/// `openJellyfin` + `_playJellyfin` + the progress reporter,
/// media_pipeline.dart:617-_, session_coordinator.dart:1908-2010):
/// resolves a ref with this install's account on the worker,
/// opens the direct stream, applies the viewer's track
/// carry-over, reports Playing/Progress/Stopped, and falls back
/// own -> origin link -> server login -> member relay -> blocked
/// exactly as Dart's resolve does. Owned by the sync side (like
/// the opener) so it survives the per-drain sink; every open/stop
/// supersedes it by generation, and a superseded resolve's late
/// answer is dropped (its reporter's Stopped still goes out
/// first — the worker is FIFO).
pub struct JellyfinPlayback {
    service: JellyfinService,
    accounts: Arc<Mutex<AccountsStore>>,
    track_prefs: Arc<Mutex<TrackPrefsStore>>,
    plan: JfPlan,
    generation: u64,
    pending: Option<u64>,
    reporter: Option<Reporter>,
    stopped: Vec<LibraryStop>,
    report_id: Option<u64>,
    started_at: Instant,
    /// The last carry-over pick handed to the backend, for the app
    /// to re-apply once mpv's track list settles (Dart's
    /// `waitForTracks` gate — an id set before demux may not stick).
    pending_tracks: Option<(Option<i64>, Option<i64>, bool)>,
    /// Series of the item resolved through our own account (the
    /// per-series track-choice save key; Dart `selectTrack` saves
    /// under `own.item.seriesId`).
    current_series: Option<String>,
    member_relay_live: bool,
}

pub(crate) struct LibraryStop {
    pub server: String,
    pub item: String,
    /// None clears resume for a watched item. Peeks never enter this queue.
    pub ticks: Option<i64>,
}

impl JellyfinPlayback {
    fn record_stop(stops: &mut Vec<LibraryStop>, reporter: &mut Reporter, snapshot: PlayerSnapshot) {
        let Some((outcome, ticks)) = reporter.stop(snapshot) else { return };
        if outcome != starsync_core::WatchOutcome::Peek {
            stops.push(LibraryStop {
                server: reporter.account().server_id.clone(),
                item: reporter.item_id().to_owned(),
                ticks,
            });
        }
    }

    pub(crate) fn take_stops(&mut self) -> Vec<LibraryStop> {
        std::mem::take(&mut self.stopped)
    }

    pub(crate) fn watching(&self, server: &str, item: &str) -> Option<bool> {
        self.reporter.as_ref().filter(|r| r.active() && r.account().server_id == server
            && r.item_id() == item).map(|r| r.verdict().watched())
    }

    pub(crate) fn resolving_own(&self) -> bool {
        self.pending.is_some() || matches!(self.plan, JfPlan::OpeningOwn { .. })
    }

    pub fn new(
        service: JellyfinService,
        accounts: Arc<Mutex<AccountsStore>>,
        track_prefs: Arc<Mutex<TrackPrefsStore>>,
    ) -> Self {
        Self {
            service,
            accounts,
            track_prefs,
            plan: JfPlan::None,
            generation: 0,
            pending: None,
            reporter: None,
            stopped: Vec::new(),
            report_id: None,
            started_at: Instant::now(),
            pending_tracks: None,
            current_series: None,
            member_relay_live: true,
        }
    }

    pub fn set_member_relay_live(&mut self, live: bool) {
        self.member_relay_live = live;
    }

    // Never feed another item's stream or a
    // viewer-side relay URL back into the source channel.
    pub(crate) fn guest_input(&self, item: &JellyfinRef) -> crate::jellyfin::guest::Resolution {
        use crate::jellyfin::guest::Resolution;
        let matches = |r: &JellyfinRef| r.server_id == item.server_id
            && r.item_id == item.item_id && r.media_source_id == item.media_source_id;
        match &self.plan {
            JfPlan::Resolving { ref_, .. } | JfPlan::OpeningOwn { ref_, .. }
                if matches(ref_) => Resolution::Waiting,
            JfPlan::Own { ref_, guest } if matches(ref_) => Resolution::Ready(guest.clone()),
            _ => Resolution::Unavailable,
        }
    }

    /// The series of the currently playing own-account item, if
    /// any (the per-series track-choice key).
    pub fn series_id(&self) -> Option<&str> {
        self.current_series.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn set_series_for_test(&mut self, series_id: Option<String>) {
        self.current_series = series_id;
    }

    /// Take the last applied carry-over pick, if any (the app
    /// re-applies it when the session's tracks are ready).
    pub fn take_pending_tracks(&mut self) -> Option<(Option<i64>, Option<i64>, bool)> {
        self.pending_tracks.take()
    }

    fn now_ms(&self) -> i64 {
        self.started_at.elapsed().as_millis() as i64
    }

    fn snapshot<B: SessionBackend>(&self, backend: &B) -> PlayerSnapshot {
        let (aid, sid) = backend.track_ids();
        PlayerSnapshot {
            position: backend.position(),
            paused: !backend.is_playing(),
            aid,
            sid,
        }
    }

    fn display_name_for(&self, server_id: &str) -> Option<String> {
        lock(&self.accounts).account(server_id).map(|a| a.display_name())
    }

    fn pump_reporter(&mut self) {
        if let Some(reporter) = &mut self.reporter {
            if let Some((kind, report)) = reporter.take_next() {
                let account = reporter.account().clone();
                self.report_id = Some(self.service.enqueue_report(account, kind, report));
            }
        }
    }

    /// Stop the live reporter with [snapshot] and enqueue
    /// everything it still owes (Stopped, then played marks). The
    /// sends are fire-and-forget from here: a 401 among them still
    /// lands via `poll`'s report events.
    fn stop_reporter_now(&mut self, snapshot: PlayerSnapshot) {
        if let Some(mut reporter) = self.reporter.take() {
            Self::record_stop(&mut self.stopped, &mut reporter, snapshot);
            self.report_id = None;
            let account = reporter.account().clone();
            for (kind, report) in reporter.into_pending() {
                self.service.enqueue_report(account.clone(), kind, report);
            }
        }
    }

    /// A newer media (or a stop) arrived: cancel any resolving
    /// Jellyfin plan and stop its reporter with the position the
    /// backend still reports.
    pub fn supersede<B: SessionBackend>(&mut self, backend: &B) {
        self.generation += 1;
        self.pending = None;
        self.current_series = None;
        self.pending_tracks = None;
        let snapshot = self.snapshot(backend);
        self.stop_reporter_now(snapshot);
        self.plan = JfPlan::None;
    }

    /// Open [ref_] (Dart `resolveJellyfinRef` precedence): own
    /// account resolve first; then the origin's pasted link (this
    /// member put it up by link, Dart plays it itself); then the
    /// server's `/j/` login; then the member relay; else blocked.
    pub fn start<B: SessionBackend>(
        &mut self,
        backend: &mut B,
        stage: &mut Opening<Session>,
        ref_: &JellyfinRef,
        server_login: Option<&str>,
        member_relay: Option<&str>,
        origin_link: Option<&str>,
    ) -> JfStart {
        self.supersede(backend);
        let via_member = origin_link.is_none() && server_login.is_none() && member_relay.is_some();
        let fallback = origin_link
            .or(server_login)
            .or(member_relay)
            .map(str::to_owned);
        let (snap, display, expired) = {
            let store = lock(&self.accounts);
            match store.account(&ref_.server_id) {
                Some(a) => {
                    let display = a.display_name();
                    if a.expired {
                        (None, Some(display), true)
                    } else {
                        (
                            Some(AccountSnap {
                                server_id: a.server_id.clone(),
                                base_url: a.base_url().to_owned(),
                                token: a.token.clone(),
                                user_id: a.user_id.clone(),
                                client_info: store.client_info(),
                            }),
                            Some(display),
                            false,
                        )
                    }
                }
                None => (None, None, false),
            }
        };
        if let Some(account) = snap {
            self.generation += 1;
            let generation = self.generation;
            self.pending = Some(generation);
            self.service
                .start_resolve(generation, account.clone(), &ref_.item_id, ref_.media_source_id.as_deref());
            self.plan = JfPlan::Resolving {
                ref_: ref_.clone(),
                account,
                fallback,
                via_member,
            };
            return JfStart::ResolvingOwn;
        }
        if let Some(url) = fallback {
            if via_member && !self.member_relay_live {
                self.plan = JfPlan::WaitingRelay {
                    ref_: ref_.clone(),
                    fallback: url,
                    via_member,
                    problem: None,
                };
                return JfStart::RelayWaiting;
            }
            return match backend.open(&url, &[], stage) {
                Ok(()) => {
                    self.plan = JfPlan::Relay { ref_: ref_.clone(), via_member, problem: None };
                    JfStart::RelayOpened
                }
                Err(e) => {
                    self.plan = JfPlan::Blocked {
                        message: blocked_message(display.as_deref(), None),
                    };
                    JfStart::OpenFailed(e)
                }
            };
        }
        let problem = expired.then_some(EXPIRED_PROBLEM);
        self.plan = JfPlan::Blocked {
            message: blocked_message(display.as_deref(), problem),
        };
        JfStart::Blocked
    }

    /// Drain finished resolves/reports: open a landed own stream
    /// (and start its reporter + track carry-over), fall back or
    /// block on a failed resolve, advance the reporter's chain.
    pub fn poll<B: SessionBackend>(&mut self, backend: &mut B, stage: &mut Opening<Session>) -> JfPoll {
        let mut outcome = JfPoll {
            opened_now: false,
            error: None,
        };
        if self.member_relay_live && matches!(&self.plan, JfPlan::WaitingRelay { .. }) {
            let JfPlan::WaitingRelay { ref_, fallback, via_member, problem } =
                std::mem::replace(&mut self.plan, JfPlan::None)
            else {
                unreachable!()
            };
            match backend.open(&fallback, &[], stage) {
                Ok(()) => {
                    self.plan = JfPlan::Relay { ref_, via_member, problem };
                    outcome.opened_now = !stage.pending();
                }
                Err(e) => {
                    outcome.error = Some(e);
                    let display = self.display_name_for(&ref_.server_id);
                    self.plan = JfPlan::Blocked {
                        message: blocked_message(display.as_deref(), problem),
                    };
                }
            }
        }
        if let Some(reporter) = &mut self.reporter {
            backend.subtitle_ids().clone_into(&mut reporter.external_subtitles);
        }
        for event in self.service.poll_reports() {
            let ReportEvent::Done {
                id,
                kind,
                server_id,
                result,
            } = event;
            if result.as_ref().is_err_and(|e| e.is_unauthorized()) {
                lock(&self.accounts).mark_expired(&server_id);
            }
            // A retired reporter or a library action can complete here too.
            if self.report_id != Some(id) {
                continue;
            }
            self.report_id = None;
            if let Some(reporter) = &mut self.reporter {
                let _ = reporter.report_done(kind, &result);
            }
        }
        self.pump_reporter();
        for event in self.service.poll_resolves() {
            let ResolveEvent::Resolved { generation, result } = event;
            if self.pending != Some(generation) {
                continue; // superseded by a newer open or a stop
            }
            self.pending = None;
            let JfPlan::Resolving {
                ref_,
                account: snap_account,
                fallback,
                via_member,
            } = std::mem::replace(&mut self.plan, JfPlan::None)
            else {
                continue;
            };
            match result {
                Ok(resolved) => match backend.open(&resolved.stream_url, &[], stage) {
                    Ok(()) => {
                        self.plan = JfPlan::OpeningOwn {
                            ref_,
                            account: snap_account,
                            resolved: Box::new(resolved),
                        };
                        if !stage.pending() {
                            self.finish_own(backend);
                        }
                        outcome.opened_now = !stage.pending();
                    }
                    Err(e) => {
                        outcome.error = Some(e);
                        self.plan = JfPlan::Blocked {
                            message: blocked_message(None, None),
                        };
                    }
                },
                Err(e) => {
                    if e.is_unauthorized() {
                        lock(&self.accounts).mark_expired(&ref_.server_id);
                    }
                    let problem = if e.is_unauthorized() {
                        EXPIRED_PROBLEM
                    } else if e.status == Some(404) {
                        "your account cannot see this item"
                    } else {
                        "could not reach it"
                    };
                    let display = self.display_name_for(&ref_.server_id);
                    match fallback {
                        Some(url) if via_member && !self.member_relay_live => {
                            self.plan = JfPlan::WaitingRelay { ref_, fallback: url, via_member, problem: Some(problem) };
                        }
                        Some(url) => match backend.open(&url, &[], stage) {
                            Ok(()) => {
                                self.plan = JfPlan::Relay { ref_, via_member, problem: Some(problem) };
                                outcome.opened_now = !stage.pending();
                            }
                            Err(open_err) => {
                                outcome.error = Some(open_err);
                                self.plan = JfPlan::Blocked {
                                    message: blocked_message(display.as_deref(), Some(problem)),
                                };
                            }
                        },
                        None => {
                            self.plan = JfPlan::Blocked {
                                message: blocked_message(display.as_deref(), Some(problem)),
                            };
                        }
                    }
                }
            }
        }
        outcome
    }

    // Only a session installed in the active room may start a progress
    // reporter. Superseding the plan discards the account and stream.
    fn finish_own<B: SessionBackend>(&mut self, backend: &mut B) {
        if !matches!(self.plan, JfPlan::OpeningOwn { .. }) {
            return;
        }
        let JfPlan::OpeningOwn { ref_, account: snap_account, resolved } =
            std::mem::replace(&mut self.plan, JfPlan::None)
        else {
            unreachable!()
        };
        let (played, resume_ticks) = resolved.user_data.as_ref().map_or((false, 0), |u| {
            (u.played, u.playback_position_ticks)
        });
        // The viewer's audio/subtitle carry-over,
        // applied at open (Dart `_applyTrackChoice`).
        let series_id = resolved.item.as_ref().and_then(|i| i.series_id.clone());
        self.current_series = series_id.clone();
        let choice = lock(&self.track_prefs).choice_for(series_id.as_deref());
        let (tracks, preferred) = crate::jellyfin::subtitles::external_tracks(
            &snap_account, &ref_.item_id, &resolved.source, choice.as_ref(),
        );
        let guest = crate::jellyfin::guest::Input::new(
            &resolved.stream_url, &resolved.source, &tracks,
        );
        backend.attach_subtitles(tracks, preferred);
        let mut reporter = Reporter::new(
            snap_account,
            ref_.item_id.clone(),
            resolved.source.clone(),
            resolved.play_session_id.clone(),
            played,
            resume_ticks,
        );
        let snapshot = self.snapshot(backend);
        reporter.start(snapshot, self.now_ms());
        self.reporter = Some(reporter);
        self.plan = JfPlan::Own { ref_: ref_.clone(), guest };
        self.pump_reporter();
        if let Some(choice) = choice {
            let (aid, sid, off) = choose_tracks(&choice, Some(&resolved.source));
            backend.set_track_ids(aid, sid, off);
            self.pending_tracks = Some((aid, sid, off));
        }
    }

    fn open_failed(&mut self) {
        let message = match &self.plan {
            JfPlan::OpeningOwn { .. } => blocked_message(None, None),
            JfPlan::Relay { ref_, problem, .. } => {
                let display = self.display_name_for(&ref_.server_id);
                blocked_message(display.as_deref(), *problem)
            }
            _ => return,
        };
        self.plan = JfPlan::Blocked { message };
    }

    pub(crate) fn watch_timeline(&mut self, duration: f64, ending: Option<f64>) {
        if let Some(reporter) = &mut self.reporter {
            reporter.timeline(duration, ending);
        }
    }

    /// The ~1 s heartbeat: feed the watch rule and the reporter's
    /// due checks, then pump its chain.
    pub fn tick<B: SessionBackend>(&mut self, backend: &B, playing_here: bool, present: bool) {
        if self.reporter.as_ref().is_some_and(|r| r.active()) {
            let snapshot = self.snapshot(backend);
            let now = self.now_ms();
            let duration = backend.duration();
            let playing = backend.is_playing();
            if let Some(reporter) = &mut self.reporter {
                reporter.update_duration(duration);
                reporter.sample_watch(snapshot.position, playing_here && playing, present, now);
                reporter.update(snapshot, now, false);
            }
        }
        self.pump_reporter();
    }

    /// Transport finished: the reporter sends its Stopped with the
    /// group's final position (Dart `_jellyfinTransport`).
    pub fn finished<B: SessionBackend>(&mut self, backend: &B, position: f64) {
        if self.reporter.as_ref().is_some_and(|r| r.active()) {
            let mut snapshot = self.snapshot(backend);
            snapshot.position = position;
            snapshot.paused = true;
            if let Some(reporter) = &mut self.reporter {
                Self::record_stop(&mut self.stopped, reporter, snapshot);
            }
        }
        self.pump_reporter();
    }

    /// Transport left `finished`: the reporter restarts (no-op
    /// while already started, Dart's `start` guard).
    pub fn resumed<B: SessionBackend>(&mut self, backend: &B) {
        if self.reporter.as_ref().is_some_and(|r| !r.dead()) {
            let snapshot = self.snapshot(backend);
            let now = self.now_ms();
            if let Some(reporter) = &mut self.reporter {
                reporter.start(snapshot, now);
            }
        }
        self.pump_reporter();
    }

    /// `report.jf` access for the current plan (Dart `jfAccess`).
    pub fn access(&self) -> Option<bool> {
        match &self.plan {
            JfPlan::Own { .. } => Some(true),
            JfPlan::Relay { .. } | JfPlan::WaitingRelay { .. } => Some(false),
            _ => None,
        }
    }

    /// The blocked message once settled blocked.
    pub fn blocked_message(&self) -> Option<String> {
        match &self.plan {
            JfPlan::Blocked { message } => Some(message.clone()),
            _ => None,
        }
    }

    /// Leave/stop with a snapshot taken outside a backend (the
    /// shell's sampled position): Stopped still goes out.
    pub fn stop_for_leave(&mut self, snapshot: PlayerSnapshot) {
        self.generation += 1;
        self.pending = None;
        self.current_series = None;
        self.plan = JfPlan::None;
        self.stop_reporter_now(snapshot);
    }
}

/// A page resolver can answer many frames after the requesting sink
/// was dropped. Keep its cancellation generation across sync drains.
#[derive(Default)]
pub(crate) struct PageRequest {
    // Artwork belongs to the accepted open, never a late resolver result.
    page_url: Option<String>,
    thumbnail: Option<String>,
    pub(crate) bili: Option<Box<crate::media::bili::Playback>>,
    // A drain can end before the next report. Keep the local failure visible
    // until a new attempt, independently of the one-shot server report.
    pub(crate) fault: Option<String>,
    generation: u64,
    pending: Option<u64>,
    // Keep the page reader and captions alive until this exact player lands.
    cold: Opening<Session>,
    cold_page: Option<Page>,
    pending_error: Option<String>,
    fresh: bool,
    // mpv can accept loadfile several drains before it accepts a seek.
    just_opened: bool,
}

impl PageRequest {
    // Keep the same worker across dials. A late player from another room
    // must never land in the new sink or block navigation during teardown.
    pub(crate) fn reset_room(&mut self) {
        self.supersede();
        self.bili = None;
        self.fault = None;
        self.fresh = false;
        self.just_opened = false;
    }

    fn supersede(&mut self) {
        self.generation += 1;
        self.cold.cancel();
        self.cold_page = None;
        self.pending_error = None;
        self.page_url = None;
        self.thumbnail = None;
        self.pending = None;
    }

    pub(crate) fn thumbnail_for(&self, url: &str) -> Option<&str> {
        self.thumbnail.as_deref().filter(|_| self.page_url.as_deref() == Some(url))
    }
}

fn page_subtitles(media: &ResolvedMedia) -> Vec<ExternalSubtitle> {
    // mpv applies the video's HTTP fields to sub-add too. When those
    // include credentials, only accept the same unambiguous origin.
    let private = media.headers.iter().any(|(name, _)| {
        name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("authorization")
    });
    fn origin(url: &str) -> Option<(&str, &str)> {
        let (scheme, rest) = url.split_once("://")?;
        let host = rest.split(['/', '?', '#']).next()?;
        (matches!(scheme, "https" | "http") && !host.is_empty() && !host.contains('@'))
            .then_some((scheme, host))
    }
    media.subtitles.iter().enumerate().filter_map(|(index, sub)| {
        let site = origin(&sub.url)?;
        if private && origin(&media.load) != Some(site) {
            return None;
        }
        Some(ExternalSubtitle {
            index: index as i64,
            url: sub.url.clone(),
            title: if sub.name.is_empty() { sub.lang.clone() } else { sub.name.clone() },
            language: sub.lang.clone(),
        })
    }).collect()
}

/// Borrowing adapter over the shell's session slot and the media
/// opener. Constructed per sync drain; lives only for the drain.
pub struct SessionSink<'a, B: SessionBackend = RealBackend<'a>> {
    backend: B,
    opener: &'a mut dyn MediaOpener,
    opened: bool,
    pub(crate) page: PageRequest,
    resolved: Option<ResolvedMedia>,
    pub(crate) queue_art: Option<&'a std::collections::HashMap<String, Vec<u8>>>,
    /// The dialled server's host:port; its own URLs open directly.
    server: Option<(String, u16)>,
    /// The Jellyfin playback machine, when this install has
    /// accounts/service wired (owned by the sync side; borrowed
    /// here per drain). `None`: Jellyfin refs fall back to their
    /// relay URLs or block, as before this slice.
    jellyfin: Option<&'a mut JellyfinPlayback>,
    /// The media being opened is a live stream (the coordinator's
    /// hint for the drain; a resolved page's own `is_live` also
    /// counts at its open).
    live_hint: bool,
}

impl<'a, B: SessionBackend> SessionSink<'a, B> {
    pub fn new(backend: B, opener: &'a mut dyn MediaOpener, jellyfin: Option<&'a mut JellyfinPlayback>) -> Self {
        Self {
            backend,
            opener,
            opened: false,
            page: PageRequest::default(),
            resolved: None,
            server: None,
            queue_art: None,
            jellyfin,
            live_hint: false,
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
        self.page.pending.is_some()
    }

    fn open_page(&mut self, (media, bili): Page) {
        self.page.pending = None;
        // Keep page metadata, captions and artwork, but never forward site
        // headers to the local shared HTTP endpoint.
        // Keep serving the existing shared reader to guests. The viewer
        // explicitly requested the newly resolved URL and headers.
        let shared = if self.page.fresh {
            None
        } else {
            self.backend.shared_load()
        };
        let (load, headers) = match shared {
            Some(url) if !media.is_live => (url, vec![]),
            _ => (media.load.clone(), media.headers.clone()),
        };
        self.backend.set_live(self.live_hint || media.is_live);
        match self.backend.open(&load, &headers, &mut self.page.cold) {
            Ok(()) if self.page.cold.pending() => self.page.cold_page = Some((media, bili)),
            Ok(()) => self.finish_page((media, bili)),
            Err(error) => self.page.pending_error = Some(error),
        }
    }

    fn finish_page(&mut self, (media, mut bili): Page) {
        let mut subtitles = page_subtitles(&media);
        if let Some(player) = bili.as_mut() {
            player.tracks.append(&mut subtitles);
            subtitles = player.tracks.clone();
        }
        let preferred = bili.as_ref().and_then(|p| p.preferred());
        self.backend.attach_subtitles(subtitles, preferred);
        self.page.thumbnail = media.thumbnail.clone();
        self.resolved = Some(media);
        self.page.bili = bili;
        self.opened = true;
        self.page.just_opened = true;
    }

    fn poll_cold(&mut self) {
        let Some(result) = self.page.cold.poll() else { return };
        let page = self.page.cold_page.take();
        match result {
            Ok(player) => {
                self.backend.install(player);
                if let Some(jf) = self.jellyfin.as_deref_mut() {
                    jf.finish_own(&mut self.backend);
                }
                if let Some(page) = page {
                    self.finish_page(page);
                } else {
                    self.opened = true;
                    // The original state diff ran without a player. Seek to
                    // the current room clock once mpv accepts seeks.
                    self.page.just_opened = true;
                }
            }
            Err(error) => {
                if let Some(jf) = self.jellyfin.as_deref_mut() {
                    jf.open_failed();
                }
                self.page.pending_error = Some(error);
            }
        }
    }

    fn open_url(&mut self, url: &str, fresh: bool) {
        self.page.fresh = fresh;
        self.page.bili = None;
        self.page.fault = None;
        self.opener.cancel_playback();
        self.page.supersede();
        self.opened = false;
        self.resolved = None;
        self.page.just_opened = false;
        if let Some(jf) = self.jellyfin.as_deref_mut() {
            jf.supersede(&self.backend);
        }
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
            OpenPlan::Direct => {
                self.backend.set_live(self.live_hint);
                let shared = if fresh { None } else { self.backend.shared_load() };
                match self.backend.open(shared.as_deref().unwrap_or(url), &[], &mut self.page.cold) {
                    Ok(()) if self.page.cold.pending() => {}
                    Ok(()) => {
                        self.opened = true;
                        self.page.just_opened = fresh;
                    }
                    Err(error) => {
                        self.page.pending_error = Some(error);
                    }
                }
            }
            OpenPlan::Page => {
                self.page.page_url = Some(url.to_owned());
                // Nobody sees the previous media while the page
                // resolves (Dart's pipeline stops it at once).
                self.backend.stop();
                if !self.live_hint && !self.page.fresh
                    && let Some(config) = self.opener.page_config()
                    && let Some(page) = self.backend.take_page(url, &config)
                {
                    self.open_page(page);
                    return;
                }
                self.opener.start(url, self.page.generation);
                self.page.pending = Some(self.page.generation);
            }
        }
    }

    fn apply_pending(&mut self) {
        for (generation, outcome) in self.opener.poll() {
            if self.page.pending != Some(generation) {
                continue; // superseded by a newer open or a stop
            }
            match outcome {
                ResolveOutcome::Resolved(media, bili) => self.open_page((media, bili)),
                ResolveOutcome::Failed(text) => {
                    self.page.pending = None;
                    self.page.pending_error = Some(text);
                }
            }
        }
    }
}

impl<B: SessionBackend> PlayerSink for SessionSink<'_, B> {
    fn select_link(&mut self, id: i64, queue: &str, origin: Option<&starsync_core::MediaOrigin>) {
        if let Some(links) = self.backend.links() { links.select(id, queue, origin); }
    }

    fn queue_thumb(&self, hash: &str) -> String {
        self.queue_art.and_then(|art| art.get(hash))
            .filter(|b| b.len() <= starsync_core::constants::MAX_POSTER_BYTES as usize)
            .map(|b| crate::state::settings::base64_encode(b))
            .unwrap_or_default()
    }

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

    fn open_fresh(&mut self, url: &str) {
        self.open_url(url, true);
    }

    fn open(&mut self, url: &str) {
        self.open_url(url, false);
    }

    fn stop(&mut self) {
        self.page.bili = None;
        self.page.fault = None;
        self.opener.cancel_playback();
        self.page.supersede();
        self.opened = false;
        self.resolved = None;
        self.page.just_opened = false;
        if let Some(jf) = self.jellyfin.as_deref_mut() {
            jf.supersede(&self.backend);
        }
        self.backend.stop();
    }

    fn take_error(&mut self) -> Option<String> {
        let error = self.page.pending_error.take().or_else(|| self.backend.take_error())?;
        self.page.fault = Some(error.clone());
        Some(error)
    }

    fn poll_pending(&mut self) {
        self.apply_pending();
        self.poll_cold();
        if let Some(jf) = self.jellyfin.as_deref_mut() {
            let outcome = jf.poll(&mut self.backend, &mut self.page.cold);
            if outcome.opened_now {
                self.opened = true;
                self.page.just_opened = true;
            }
            if let Some(error) = outcome.error {
                self.page.pending_error = Some(error);
            }
        }
        if let Some(error) = &self.page.pending_error {
            self.page.fault = Some(error.clone());
        }
    }

    fn take_just_opened(&mut self) -> bool {
        // Live starts before its first stream timestamp is known. Only
        // the VOD landing attempts a seek and must wait for a position.
        if !self.page.just_opened || (!self.live_hint && !self.backend.ready_to_seek()) {
            return false;
        }
        self.page.just_opened = false;
        true
    }

    fn open_jellyfin(
        &mut self,
        ref_: &JellyfinRef,
        server_login: Option<&str>,
        member_relay: Option<&str>,
        origin_link: Option<&str>,
    ) {
        self.page.bili = None;
        self.page.fault = None;
        self.opener.cancel_playback();
        self.page.supersede();
        self.opened = false;
        self.resolved = None;
        self.page.just_opened = false;
        // A Jellyfin item is never a live stream.
        self.backend.set_live(false);
        if let Some(jf) = self.jellyfin.as_deref_mut() {
            match jf.start(&mut self.backend, &mut self.page.cold, ref_, server_login, member_relay, origin_link) {
                JfStart::ResolvingOwn => {
                    // Nothing plays while the own stream resolves
                    // (Dart pauses/stops the previous media first).
                    self.backend.stop();
                }
                JfStart::RelayOpened if self.page.cold.pending() => {}
                JfStart::RelayOpened => {
                    self.opened = true;
                    self.page.just_opened = !self.backend.ready_to_seek();
                }
                JfStart::RelayWaiting => {
                    self.backend.stop();
                }
                JfStart::Blocked => {}
                JfStart::OpenFailed(e) => {
                    self.page.pending_error = Some(e);
                }
            }
        } else if let Some(url) = origin_link.or(server_login).or(member_relay) {
            match self.backend.open(url, &[], &mut self.page.cold) {
                Ok(()) if self.page.cold.pending() => {}
                Ok(()) => {
                    self.opened = true;
                    self.page.just_opened = !self.backend.ready_to_seek();
                }
                Err(e) => {
                    self.page.pending_error = Some(e);
                }
            }
        }
    }

    fn set_member_relay_live(&mut self, live: bool) {
        if let Some(jf) = self.jellyfin.as_deref_mut() {
            jf.set_member_relay_live(live);
        }
    }

    fn jellyfin_access(&self) -> Option<bool> {
        self.jellyfin.as_deref().and_then(|jf| jf.access())
    }

    fn jellyfin_member_relay(&self) -> bool {
        self.jellyfin.as_deref().is_some_and(|jf| {
            matches!(jf.plan, JfPlan::Relay { via_member: true, .. })
        })
    }

    fn jellyfin_blocked_message(&self) -> Option<String> {
        self.jellyfin.as_deref().and_then(|jf| jf.blocked_message())
    }

    fn jellyfin_tick(&mut self, _now_ms: i64, playing_here: bool, present: bool) {
        if let Some(jf) = self.jellyfin.as_deref_mut() {
            jf.tick(&self.backend, playing_here, present);
        }
    }

    fn jellyfin_finished(&mut self, position: f64) {
        if let Some(jf) = self.jellyfin.as_deref_mut() {
            jf.finished(&self.backend, position);
        }
    }

    fn jellyfin_resumed(&mut self) {
        if let Some(jf) = self.jellyfin.as_deref_mut() {
            jf.resumed(&self.backend);
        }
    }

    fn stream_start(&self) -> Option<f64> {
        self.backend.stream_start()
    }

    fn completed(&self) -> bool {
        self.backend.completed()
    }

    fn cached_ranges(&self) -> starsync_core::CachedRanges {
        let ranges = self.backend.cached_ranges();
        starsync_core::CachedRanges { ranges: ranges.ranges, to_end: ranges.to_end }
    }

    fn reload_video(&mut self) {
        self.backend.reload();
    }

    fn reopen_live(&mut self, segments: i64) -> bool {
        self.backend.reopen_live(segments)
    }

    fn live_load(&self) -> Option<(String, Vec<(String, String)>)> {
        self.backend.live_load()
    }

    fn start_live_window_read(
        &mut self,
        url: String,
        headers: Vec<(String, String)>,
        reply: std::sync::mpsc::Sender<Option<starsync_core::HlsWindow>>,
    ) {
        let _ = std::thread::Builder::new().name("live-playlist".into()).spawn(move || {
            let _ = reply.send(fetch_live_window(&url, &headers));
        });
    }

    fn set_live_hint(&mut self, live: bool) {
        self.live_hint = live;
        self.backend.set_live(live);
    }
}

/// The window of the live playlist at [url] (a master playlist's
/// first variant); `None` when it is not one or cannot be read
/// (Dart `fetchHlsWindow`, live_window.dart:143-165: at most two
/// hops, a non-200 answer is none). The body read is capped — a
/// playlist is small, and an unending body must not grow without
/// bound. Runs on a worker. The coordinator polls for the result
/// on subsequent live updates and caches it per URL and media.
pub fn fetch_live_window(url: &str, headers: &[(String, String)]) -> Option<starsync_core::HlsWindow> {
    use std::io::Read;
    use std::str::FromStr;
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(std::time::Duration::from_secs(5)))
        .timeout_recv_response(Some(std::time::Duration::from_secs(5)))
        .timeout_recv_body(Some(std::time::Duration::from_secs(5)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut uri = url.to_owned();
    for _ in 0..2 {
        if !uri.starts_with("http://") && !uri.starts_with("https://") {
            return None;
        }
        let mut req = agent.get(&uri);
        for (name, value) in headers {
            if ureq::http::HeaderName::from_str(name).is_ok()
                && ureq::http::HeaderValue::from_str(value).is_ok()
            {
                req = req.header(name.as_str(), value.as_str());
            }
        }
        let mut resp = req.call().ok()?;
        if resp.status().as_u16() != 200 {
            return None;
        }
        let mut bytes = Vec::new();
        resp.body_mut()
            .as_reader()
            .take(256 * 1024)
            .read_to_end(&mut bytes)
            .ok()?;
        let body = String::from_utf8_lossy(&bytes).into_owned();
        match starsync_core::hls_variant_of(&body, &uri) {
            Some(variant) => uri = variant,
            None => return starsync_core::parse_hls_window(&body),
        }
    }
    None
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
    shared_url: Option<String>,
    pub opens: Vec<(String, Vec<(String, String)>)>,
    pub stops: usize,
    pub subtitles: Vec<ExternalSubtitle>,
    pub preferred: Option<i64>,
    pub fail_with: Option<String>,
    fail_cold: bool,
    pub tracks: (Option<i64>, Option<i64>),
    pub set_track_calls: Vec<(Option<i64>, Option<i64>, bool)>,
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
            shared_url: None,
            opens: Vec::new(),
            stops: 0,
            subtitles: Vec::new(),
            preferred: None,
            fail_with: None,
            fail_cold: false,
            tracks: (None, None),
            set_track_calls: Vec::new(),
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
    fn shared_load(&mut self) -> Option<String> { self.shared_url.clone() }
    fn attach_subtitles(&mut self, tracks: Vec<ExternalSubtitle>, preferred: Option<i64>) {
        self.subtitles = tracks;
        self.preferred = preferred;
    }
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
    fn open(
        &mut self, load: &str, headers: &[(String, String)], stage: &mut Opening<Session>,
    ) -> Result<(), String> {
        if self.fail_cold {
            return stage.start(Arc::new(|| {}), || Err("cold failure".into()));
        }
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
    fn track_ids(&self) -> (Option<i64>, Option<i64>) {
        self.tracks
    }
    fn set_track_ids(&mut self, aid: Option<i64>, sid: Option<i64>, subtitles_off: bool) {
        self.set_track_calls.push((aid, sid, subtitles_off));
        if let Some(aid) = aid {
            self.tracks.0 = Some(aid);
        }
        if subtitles_off {
            self.tracks.1 = None;
        } else if let Some(sid) = sid {
            self.tracks.1 = Some(sid);
        }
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

    /// `fetch_live_window` against a localhost HTTP server: a
    /// master playlist hop to its variant, a media playlist read
    /// directly, and a 404 reading as no window. Localhost only —
    /// no live URL is invented beyond generated content.
    #[test]
    fn fetch_live_window_over_localhost() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let media_body = {
            let mut b = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n"
                .to_owned();
            for i in 0..450 {
                b += &format!("#EXTINF:2.0,\nseg{}.ts\n", 100 + i);
            }
            b
        };
        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let (code, body) = if req.contains("/master.m3u8") {
                    (200, "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nmedia.m3u8\n".to_owned())
                } else if req.contains("/media.m3u8") {
                    (200, media_body.clone())
                } else {
                    (404, "nope".to_owned())
                };
                let resp = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: application/vnd.apple.mpegurl\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let base = format!("http://127.0.0.1:{port}");
        assert_eq!(
            fetch_live_window(&format!("{base}/master.m3u8"), &[("User-Agent".to_owned(), "ua".to_owned())]),
            Some(starsync_core::HlsWindow { secs: 900.0, count: 450 }),
            "master hop to the variant"
        );
        assert_eq!(
            fetch_live_window(&format!("{base}/media.m3u8"), &[]),
            Some(starsync_core::HlsWindow { secs: 900.0, count: 450 })
        );
        assert_eq!(fetch_live_window(&format!("{base}/gone.m3u8"), &[]), None, "404: no window");
        assert_eq!(fetch_live_window("file:///nope.m3u8", &[]), None, "not http(s)");
        let _ = server.join();
    }

    #[test]
    fn fresh_direct_open_bypasses_shared_url_without_discarding_it() {
        let mut opener = FakeOpener::new();
        let mut backend = FakeBackend::new();
        let local = "http://127.0.0.1:8080/shared";
        let direct = "https://example.org/clip.mp4";
        backend.shared_url = Some(local.into());
        let mut sink = SessionSink::new(backend, &mut opener, None);
        sink.open(direct);
        sink.open_fresh(direct);
        sink.open(direct);
        let loads: Vec<_> = sink.backend.opens.iter().map(|(url, _)| url.as_str()).collect();
        assert_eq!(loads, [local, direct, local]);
    }

    #[test]
    fn cold_open_failure_persists_until_report_and_is_cancelled_by_stop_or_swap() {
        for action in ["report", "stop", "swap", "redial"] {
            let mut opener = FakeOpener::new();
            let mut first = SessionSink::new(FakeBackend::new(), &mut opener, None);
            let (wake, ready) = std::sync::mpsc::channel();
            first.page.cold_page = Some((resolved_page(), None));
            first.page.cold.start(Arc::new(move || wake.send(()).unwrap()), || {
                Err("Engine failed".into())
            }).unwrap();
            ready.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            let page = first.page;
            let mut second = SessionSink::new(FakeBackend::new(), &mut opener, None);
            second.page = page;
            match action {
                "stop" => second.stop(),
                "redial" => second.page.reset_room(),
                "swap" => second.open("https://cdn.example/new.mkv"),
                _ => {}
            }
            second.poll_pending();
            assert_eq!(second.take_opened(), action == "swap");
            assert!(!second.take_just_opened());
            assert!(second.page.cold_page.is_none());
            let page = second.page;
            let mut report = SessionSink::new(FakeBackend::new(), &mut opener, None);
            report.page = page;
            let expected = (action == "report").then_some("Engine failed");
            assert_eq!(report.page.fault.as_deref(), expected);
            assert_eq!(report.take_error().as_deref(), expected);
            assert_eq!(report.take_error(), None);
        }
    }

    #[test]
    fn direct_url_opens_immediately_without_resolver() {
        let mut opener = FakeOpener::new();
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, None);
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
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, None);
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
    fn page_subtitles_survive_a_new_sink_and_only_attach_to_the_latest_open() {
        let dump = serde_json::json!({
            "url":"https://cdn.example/v.mp4", "title":"Page",
            "requested_subtitles":{
                "en":{"url":"https://cdn.example/en.vtt","name":"English"},
                "es":{"url":"https://subs.example/es.srt"},
                "local":{"url":"file:///tmp/ignored.srt"},
                "danmaku":{"url":"https://cdn.example/ignored"}
            }
        });
        let mut media = ResolvedMedia::from_dump(&dump).unwrap();
        assert_eq!(page_subtitles(&media).len(), 2);
        media.headers.push(("Cookie".into(), "test=1".into()));
        assert_eq!(page_subtitles(&media).len(), 1);
        media.headers.clear();
        let mut opener = FakeOpener::new()
            .plan_url("https://page/old", OpenPlan::Page)
            .plan_url("https://page/new", OpenPlan::Page)
            .outcome_resolved("https://page/old", resolved_page())
            .outcome_resolved("https://page/new", media);
        let mut first = SessionSink::new(FakeBackend::new(), &mut opener, None);
        first.open("https://page/old");
        let page = first.page;
        let mut second = SessionSink::new(FakeBackend::new(), &mut opener, None);
        second.page = page;
        second.open("https://page/new");
        let page = second.page;
        let mut third = SessionSink::new(FakeBackend::new(), &mut opener, None);
        third.page = page;
        third.poll_pending();
        assert_eq!(third.backend.opens.len(), 1);
        assert_eq!(third.backend.opens[0].0, "https://cdn.example/v.mp4");
        let tracks = &third.backend.subtitles;
        assert_eq!(tracks.len(), 2);
        assert!(tracks.iter().any(|s| s.title == "English" && s.language == "en"));
        assert!(tracks.iter().any(|s| s.title == "es" && s.language == "es"));
    }

    #[test]
    fn resolver_failure_becomes_the_plain_words_error() {
        let mut opener = FakeOpener::new()
            .plan_url("https://example.com/watch?v=1", OpenPlan::Page)
            .outcome_failed("https://example.com/watch?v=1", "Not allowed (403)");
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, None);
        sink.open("https://example.com/watch?v=1");
        sink.poll_pending();
        assert!(!sink.resolving());
        assert!(sink.backend.opens.is_empty(), "nothing opened");
        assert_eq!(sink.take_error().as_deref(), Some("Not allowed (403)"));
    }

    #[test]
    fn artwork_tracks_only_the_accepted_page() {
        let page = "https://example.com/watch?v=1";
        let mut opener = FakeOpener::new()
            .plan_url(page, OpenPlan::Page)
            .outcome_resolved(page, resolved_page());
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, None);
        sink.open(page);
        sink.poll_pending();
        assert_eq!(sink.page.thumbnail_for(page), Some("https://img/t.jpg"));
        assert_eq!(sink.page.thumbnail_for("https://example.com/other"), None);
        sink.open(page);
        sink.open("https://cdn.example/new.mkv");
        sink.poll_pending();
        assert_eq!(sink.page.thumbnail_for(page), None);
    }

    #[test]
    fn superseded_resolution_is_dropped() {
        let mut opener = FakeOpener::new()
            .plan_url("https://example.com/watch?v=1", OpenPlan::Page)
            .outcome_resolved("https://example.com/watch?v=1", resolved_page());
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, None);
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
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, None);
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
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, None);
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
        let mut sink = SessionSink::new(backend, &mut opener, None);
        sink.open("https://cdn.example/ep06.mkv");
        assert_eq!(sink.take_error().as_deref(), Some("mpv init failed: boom"));
        assert!(!sink.take_opened());
    }

    // -- Jellyfin playback (real worker against a loopback stub) --

    use std::io::{BufRead, BufReader, Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct JfStub {
        base: String,
        heads: mpsc::Receiver<String>,
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for JfStub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn jf_stub<F>(respond: F) -> JfStub
    where
        F: Fn(&str) -> (u16, &'static str) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut head = String::new();
                        loop {
                            let mut line = String::new();
                            match reader.read_line(&mut line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let done = line == "\r\n" || line == "\n";
                                    head.push_str(&line);
                                    if done {
                                        break;
                                    }
                                }
                            }
                        }
                        let mut length = 0usize;
                        for line in head.lines() {
                            if line.to_ascii_lowercase().starts_with("content-length:") {
                                length = line.split(':').nth(1).unwrap_or("0").trim().parse().unwrap_or(0);
                            }
                        }
                        let take = length.min(1 << 20);
                        let mut body = vec![0u8; take];
                        if take > 0 {
                            let _ = reader.read_exact(&mut body);
                        }
                        let _ = tx.send(head.clone());
                        let (status, payload) = respond(&head);
                        let response = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        JfStub {
            base: format!("http://{addr}"),
            heads: rx,
            stop,
            join: Some(join),
        }
    }

    fn jf_account(base: &str, expired: bool) -> crate::jellyfin::JellyfinAccount {
        crate::jellyfin::JellyfinAccount {
            server_id: "srv1".to_owned(),
            server_name: "Example Server".to_owned(),
            server_version: "10.11.11".to_owned(),
            urls: vec![base.to_owned()],
            user_id: "u1".to_owned(),
            user_name: "alice".to_owned(),
            user_image_tag: None,
            token: "TOK".to_owned(),
            expired,
        }
    }

    fn jf_playback(service: JellyfinService, accounts: Arc<Mutex<AccountsStore>>) -> JellyfinPlayback {
        JellyfinPlayback::new(
            service,
            accounts,
            Arc::new(Mutex::new(crate::jellyfin::TrackPrefsStore::ephemeral())),
        )
    }

    fn poll_until<F: FnMut() -> bool>(mut done: F) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("condition not met within deadline");
    }

    const PLAYBACK_INFO_BODY: &str = r#"{"PlaySessionId":"ps1","MediaSources":[{"Id":"ep1","SupportsDirectPlay":true,"RunTimeTicks":14400000000,"MediaStreams":[{"Index":0,"Type":"Video","Codec":"h264"},{"Index":1,"Type":"Audio","Language":"jpn","Codec":"eac3","Channels":2,"IsDefault":true,"Title":"Japanese"},{"Index":3,"Type":"Subtitle","Language":"eng","Codec":"ass","Title":"Full","IsDefault":true},{"Index":8,"Type":"Subtitle","Codec":"subrip","IsExternal":true,"Language":"spa","DisplayTitle":"Spanish","DeliveryUrl":"https://other.invalid/sub"},{"Index":9,"Type":"Subtitle","Codec":"unknown","IsExternal":true}]}]}"#;

    fn jf_ref() -> JellyfinRef {
        JellyfinRef {
            server_id: "srv1".to_owned(),
            item_id: "ep1".to_owned(),
            title: "Pilot".to_owned(),
            ..JellyfinRef::default()
        }
    }

    #[test]
    fn cold_jellyfin_open_failure_never_starts_a_reporter_or_applies_tracks() {
        let stub = jf_stub(|head| {
            if head.contains("/Items/ep1/PlaybackInfo") {
                (200, PLAYBACK_INFO_BODY)
            } else {
                (200, "{}")
            }
        });
        for own in [true, false] {
            let accounts = Arc::new(Mutex::new(AccountsStore::ephemeral()));
            if own {
                lock(&accounts).upsert(jf_account(&stub.base, false));
            }
            let mut playback = jf_playback(JellyfinService::new(Arc::new(|| {})), accounts);
            let mut opener = FakeOpener::new();
            let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, Some(&mut playback));
            sink.backend.fail_cold = true;
            sink.open_jellyfin(&jf_ref(), None, Some("http://relay/ep"), None);
            if own {
                poll_until(|| {
                    sink.poll_pending();
                    sink.page.cold.pending()
                });
                let jf = sink.jellyfin.as_ref().unwrap();
                assert!(jf.resolving_own());
                assert!(matches!(jf.guest_input(&jf_ref()), crate::jellyfin::guest::Resolution::Waiting));
            }
            assert!(!sink.take_opened());
            poll_until(|| {
                sink.poll_pending();
                sink.jellyfin_blocked_message().is_some()
            });
            assert_eq!(sink.take_error().as_deref(), Some("cold failure"));
            assert!(sink.jellyfin.as_ref().unwrap().reporter.is_none());
            assert!(sink.backend.subtitles.is_empty() && sink.backend.set_track_calls.is_empty());
            assert!(!sink.take_opened() && !sink.take_just_opened());
        }
    }

    #[test]
    fn own_account_jellyfin_opens_direct_stream_and_reports_progress() {
        let stub = jf_stub(|head| {
            if head.contains("/Items/ep1/PlaybackInfo") {
                (200, PLAYBACK_INFO_BODY)
            } else if head.contains("/UserItems/ep1/UserData") {
                (200, r#"{"Played":false,"PlaybackPositionTicks":0,"PlayCount":0}"#)
            } else if head.contains("/Items/ep1") {
                (200, r#"{"Id":"ep1","Name":"Pilot","Type":"Episode","SeriesId":"s1","IndexNumber":1,"ParentIndexNumber":1}"#)
            } else {
                (204, "")
            }
        });
        let waker: Waker = Arc::new(|| {});
        let service = JellyfinService::new(waker);
        let accounts = Arc::new(Mutex::new(AccountsStore::ephemeral()));
        lock(&accounts).upsert(jf_account(&stub.base, false));
        let mut playback = jf_playback(service, accounts);
        let mut opener = FakeOpener::new();
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, Some(&mut playback));

        lock(&sink.jellyfin.as_ref().unwrap().track_prefs).save(
            crate::jellyfin::TrackChoice {
                audio: None,
                subtitle: Some(starsync_core::TrackPreference {
                    stream_type: starsync_core::StreamType::Subtitle,
                    language: Some("spa".into()),
                    ..Default::default()
                }),
                subtitles_off: false,
            },
            Some("s1"),
        );
        sink.open_jellyfin(&jf_ref(), None, Some("http://relay/ep"), None);
        assert!(sink.backend.opens.is_empty(), "resolving: nothing opened yet");
        assert_eq!(sink.backend.stops, 1, "previous media stopped while resolving");

        poll_until(|| {
            sink.poll_pending();
            sink.jellyfin_access() == Some(true)
        });
        assert_eq!(sink.backend.opens.len(), 1);
        let (url, headers) = &sink.backend.opens[0];
        assert!(
            url.starts_with(&format!("{}/Videos/ep1/stream?static=true&mediaSourceId=ep1", stub.base)),
            "direct stream URL: {url}"
        );
        assert!(url.ends_with("&api_key=TOK"), "own token in the stream URL: {url}");
        assert!(headers.is_empty(), "no headers needed with api_key");
        let playback = sink.jellyfin.as_ref().unwrap();
        use crate::jellyfin::guest::Resolution;
        assert!(matches!(playback.guest_input(&jf_ref()), Resolution::Ready(_)));
        let other = JellyfinRef { item_id: "ep2".into(), ..jf_ref() };
        assert!(matches!(playback.guest_input(&other), Resolution::Unavailable));
        assert_eq!(sink.backend.preferred, Some(8));
        assert_eq!(sink.backend.subtitles.len(), 1);
        let sub = &sink.backend.subtitles[0];
        assert_eq!(sub.url, format!("{}/Videos/ep1/ep1/Subtitles/8/Stream.srt?api_key=TOK", stub.base));
        assert_eq!((&*sub.title, &*sub.language, sub.index), ("Spanish", "spa", 8));
        assert!(sink.take_just_opened(), "late open flagged for the tick resync");
        assert!(sink.take_opened());

        // Progress at Dart's cadence: a pause->play change sends at
        // once (the reporter was started paused: the fake backend
        // is not playing). Playing went out on the worker.
        sink.backend.play();
        sink.jellyfin_tick(0, true, true);
        let mut saw_playing = false;
        let mut saw_progress = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !(saw_playing && saw_progress) {
            sink.poll_pending();
            while let Ok(head) = stub.heads.try_recv() {
                saw_playing |= head.starts_with("POST /Sessions/Playing ");
                saw_progress |= head.starts_with("POST /Sessions/Playing/Progress");
                if head.starts_with("POST /Sessions/Playing/Progress") {
                    assert!(head.to_ascii_lowercase().contains("authorization:"), "reports authed: {head}");
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_playing, "Playing reported");
        assert!(saw_progress, "Progress reported after the play-state change");

        // Swap away: the reporter's Stopped goes out (supersede).
        sink.open("https://cdn.example/other.mkv");
        let mut saw_stopped = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !saw_stopped {
            sink.poll_pending();
            while let Ok(head) = stub.heads.try_recv() {
                saw_stopped |= head.starts_with("POST /Sessions/Playing/Stopped");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_stopped, "Stopped reported on swap");
    }

    #[test]
    fn swap_with_unpolled_playing_still_sends_stopped() {
        let stub = jf_stub(|head| {
            if head.contains("/PlaybackInfo") {
                (200, PLAYBACK_INFO_BODY)
            } else {
                (200, "{}")
            }
        });
        let service = JellyfinService::new(Arc::new(|| {}));
        let accounts = Arc::new(Mutex::new(AccountsStore::ephemeral()));
        lock(&accounts).upsert(jf_account(&stub.base, false));
        let mut playback = jf_playback(service, accounts);
        let mut opener = FakeOpener::new();
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, Some(&mut playback));
        sink.open_jellyfin(&jf_ref(), None, None, None);
        poll_until(|| {
            sink.poll_pending();
            sink.jellyfin.as_ref().unwrap().report_id.is_some()
        });
        sink.open("https://example.invalid/next");
        assert!(sink.jellyfin.as_ref().unwrap().report_id.is_none());
        let mut playing = false;
        poll_until(|| {
            while let Ok(head) = stub.heads.try_recv() {
                playing |= head.starts_with("POST /Sessions/Playing ");
                if head.starts_with("POST /Sessions/Playing/Stopped") {
                    assert!(playing);
                    return true;
                }
            }
            false
        });
    }

    #[test]
    fn own_account_failure_falls_back_to_the_relay_url() {
        // PlaybackInfo 404: Dart falls through to the member relay.
        let stub = jf_stub(|head| {
            if head.contains("/Items/ep1/PlaybackInfo") {
                (404, "Not found")
            } else {
                (200, "{}")
            }
        });
        let waker: Waker = Arc::new(|| {});
        let service = JellyfinService::new(waker);
        let accounts = Arc::new(Mutex::new(AccountsStore::ephemeral()));
        lock(&accounts).upsert(jf_account(&stub.base, false));
        let mut playback = jf_playback(service, accounts);
        let mut opener = FakeOpener::new();
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, Some(&mut playback));

        sink.open_jellyfin(&jf_ref(), None, Some("http://relay/ep"), None);
        poll_until(|| {
            sink.poll_pending();
            sink.jellyfin_access() == Some(false)
        });
        assert!(sink.jellyfin_member_relay());
        assert!(sink.take_just_opened(), "late relay fallback needs timeline sync");
        assert_eq!(sink.backend.opens, vec![("http://relay/ep".to_owned(), Vec::new())]);
        assert_eq!(sink.jellyfin_blocked_message(), None);
    }

    #[test]
    fn own_account_failure_waits_for_member_relay_live() {
        let stub = jf_stub(|head| {
            if head.contains("/Items/ep1/PlaybackInfo") {
                (404, "Not found")
            } else {
                (200, "{}")
            }
        });
        let waker: Waker = Arc::new(|| {});
        let service = JellyfinService::new(waker);
        let accounts = Arc::new(Mutex::new(AccountsStore::ephemeral()));
        lock(&accounts).upsert(jf_account(&stub.base, false));
        let mut playback = jf_playback(service, accounts);
        let mut opener = FakeOpener::new();
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, Some(&mut playback));

        sink.set_member_relay_live(false);
        sink.open_jellyfin(&jf_ref(), None, Some("http://relay/ep"), None);
        poll_until(|| {
            sink.poll_pending();
            matches!(&sink.jellyfin.as_ref().unwrap().plan, JfPlan::WaitingRelay { .. })
        });
        assert!(sink.backend.opens.is_empty(), "relay URL waits for relay.live");
        assert_eq!(sink.jellyfin_access(), Some(false));
        assert!(!sink.jellyfin_member_relay());
        assert!(!sink.take_just_opened());
        assert_eq!(sink.jellyfin_blocked_message(), None);

        sink.set_member_relay_live(true);
        sink.poll_pending();
        assert!(sink.jellyfin_member_relay());
        assert!(sink.take_just_opened(), "deferred relay fallback needs timeline sync");
        assert_eq!(sink.backend.opens, vec![("http://relay/ep".to_owned(), Vec::new())]);
    }

    #[test]
    fn member_relay_fallback_without_own_account_waits_for_live() {
        let waker: Waker = Arc::new(|| {});
        let service = JellyfinService::new(waker);
        let accounts = Arc::new(Mutex::new(AccountsStore::ephemeral()));
        let mut playback = jf_playback(service, accounts);
        let mut opener = FakeOpener::new();
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, Some(&mut playback));

        sink.set_member_relay_live(false);
        sink.open_jellyfin(&jf_ref(), None, Some("http://relay/ep"), None);
        assert!(sink.backend.opens.is_empty());
        assert_eq!(sink.jellyfin_access(), Some(false));
        assert_eq!(sink.jellyfin_blocked_message(), None);

        sink.set_member_relay_live(true);
        sink.poll_pending();
        assert!(sink.jellyfin_member_relay());
        assert!(sink.take_just_opened());
        assert_eq!(sink.backend.opens, vec![("http://relay/ep".to_owned(), Vec::new())]);
    }

    #[test]
    fn no_account_and_no_relay_blocks_with_dart_words() {
        let waker: Waker = Arc::new(|| {});
        let service = JellyfinService::new(waker);
        let accounts = Arc::new(Mutex::new(AccountsStore::ephemeral()));
        let mut playback = jf_playback(service, accounts);
        let mut opener = FakeOpener::new();
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, Some(&mut playback));

        sink.open_jellyfin(&jf_ref(), None, None, None);
        assert_eq!(sink.jellyfin_access(), None);
        assert_eq!(
            sink.jellyfin_blocked_message().as_deref(),
            Some("No Jellyfin account here for that Jellyfin server, and nobody is passing it on")
        );
        assert!(sink.backend.opens.is_empty());
        drop(sink);

        // An expired account names the server and the problem.
        let accounts = Arc::new(Mutex::new(AccountsStore::ephemeral()));
        lock(&accounts).upsert(jf_account("http://jf:8096", true));
        let waker: Waker = Arc::new(|| {});
        let mut playback = jf_playback(JellyfinService::new(waker), accounts);
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, Some(&mut playback));
        sink.open_jellyfin(&jf_ref(), None, None, None);
        assert_eq!(
            sink.jellyfin_blocked_message().as_deref(),
            Some("No Jellyfin account here for Example Server, and nobody is passing it on (your sign-in expired, reconnect it in Settings → Library & accounts)")
        );
    }

    #[test]
    fn track_carry_over_applies_at_open() {
        use starsync_core::{StreamType, TrackPreference};
        let stub = jf_stub(|head| {
            if head.contains("/Items/ep1/PlaybackInfo") {
                (200, PLAYBACK_INFO_BODY)
            } else if head.contains("/UserItems/ep1/UserData") {
                (200, r#"{"Played":false,"PlaybackPositionTicks":0,"PlayCount":0}"#)
            } else if head.contains("/Items/ep1") {
                (200, r#"{"Id":"ep1","Name":"Pilot","Type":"Episode","SeriesId":"s1"}"#)
            } else {
                (204, "")
            }
        });
        let waker: Waker = Arc::new(|| {});
        let service = JellyfinService::new(waker);
        let accounts = Arc::new(Mutex::new(AccountsStore::ephemeral()));
        lock(&accounts).upsert(jf_account(&stub.base, false));
        let prefs = Arc::new(Mutex::new(crate::jellyfin::TrackPrefsStore::ephemeral()));
        lock(&prefs).save(
            crate::jellyfin::TrackChoice {
                audio: Some(TrackPreference {
                    stream_type: StreamType::Audio,
                    language: Some("jpn".into()),
                    ..TrackPreference::default()
                }),
                subtitle: None,
                subtitles_off: true,
            },
            Some("s1"),
        );
        let mut playback = JellyfinPlayback::new(service, accounts, prefs);
        let mut opener = FakeOpener::new();
        let mut sink = SessionSink::new(FakeBackend::new(), &mut opener, Some(&mut playback));

        sink.open_jellyfin(&jf_ref(), None, None, None);
        poll_until(|| {
            sink.poll_pending();
            sink.jellyfin_access() == Some(true)
        });
        assert_eq!(sink.backend.preferred, None);
        // mpv ids: audio idx1 -> aid 1; subtitles off -> sid off.
        assert_eq!(
            sink.backend.set_track_calls,
            vec![(Some(1), None, true)],
            "carry-over applied at open"
        );
        assert_eq!(sink.backend.tracks, (Some(1), None));
        drop(sink);
        assert_eq!(playback.series_id(), Some("s1"), "own item's series recorded for the per-series save");
    }
}
