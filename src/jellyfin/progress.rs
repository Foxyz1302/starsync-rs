//! Playing / Progress / Stopped for one item played with this
//! viewer's own account (port of Dart
//! `apps/desktop/lib/src/jellyfin/progress.dart`), so Jellyfin's
//! watched state and Continue Watching follow what this viewer
//! saw. Fed a [`PlayerSnapshot`] about once a second ([`update`],
//! [`sample_watch`]); Progress goes every [`Reporter::INTERVAL_MS`]
//! (10 s) and at once on pause, resume, seek (a jump of more than
//! 3 s from where playback should be) or a track change. Reports
//! go out one after another through the caller's queue
//! ([`take_next`]/[`report_done`]); a failure is logged and never
//! touches playback. A 401 ends reporting (the caller marks the
//! account expired, Dart's `onUnauthorized`).
//!
//! Watched-or-not is core `WatchSession`'s rule (time In, D3), not
//! Jellyfin's position percentages: the reporter reads its verdict
//! at stop. An item played before stays played (re-marked after
//! Playing, Progress without a position, Stopped without one, then
//! marked played again and its resume point cleared); otherwise
//! Progress leaves the position out past 85 % of the runtime so
//! Jellyfin cannot mark it played on its own, and Stopped carries
//! what the rule says (progress.dart:20-36).

use std::collections::VecDeque;

use starsync_core::{MediaSource, PlaybackReport, StreamType, WatchOutcome, WatchSession, secs_to_ticks};

use super::client::{AccountSnap, JellyfinError};

/// What the player shows, sampled about once a second. `aid`/`sid`
/// are mpv track ids (`None` = none / subtitles off)
/// (progress.dart:9-18).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayerSnapshot {
    pub position: f64,
    pub paused: bool,
    pub aid: Option<i64>,
    pub sid: Option<i64>,
}

/// Which report a queued job is (the worker maps it to its endpoint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportKind {
    Playing,
    Progress,
    Stopped,
    MarkPlayed,
    ClearResume,
}

/// Outcome of handing one finished report back ([`Reporter::report_done`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportOutcome {
    /// Sent (or the queue was already dead-quiet).
    Sent,
    /// The server rejected the token: reporting is over; the
    /// caller marks the account expired.
    Unauthorized,
    /// Logged, reporting continues with the next job.
    Failed,
}

/// Progress sends every this often by default (progress.dart:58).
pub const DEFAULT_INTERVAL_MS: i64 = 10_000;
/// Past this share of the runtime Progress carries no position
/// (progress.dart:71-73).
const NO_POSITION_FROM: f64 = 0.85;

#[derive(Debug)]
pub struct Reporter {
    /// (mpv sid, Jellyfin stream index) for successfully added tracks.
    pub(crate) external_subtitles: Vec<(i64, i64)>,
    account: AccountSnap,
    item_id: String,
    source: MediaSource,
    play_session_id: String,
    interval_ms: i64,
    watch: WatchSession,
    keep_played: bool,
    runtime: f64,
    ending_start: Option<f64>,
    queue: VecDeque<(ReportKind, PlaybackReport)>,
    in_flight: bool,
    started: bool,
    dead: bool,
    last: Option<PlayerSnapshot>,
    last_at_ms: Option<i64>,
    last_sent_at_ms: Option<i64>,
}

impl Reporter {
    /// `played_before`/`resume_ticks_before` from the item's user
    /// data before this open (progress.dart:51-69). The watch
    /// session starts there too.
    pub fn new(
        account: AccountSnap,
        item_id: impl Into<String>,
        source: MediaSource,
        play_session_id: impl Into<String>,
        played_before: bool,
        resume_ticks_before: i64,
    ) -> Self {
        let runtime = source.run_time_secs().unwrap_or(0.0);
        Self {
            account,
            external_subtitles: Vec::new(),
            item_id: item_id.into(),
            source,
            play_session_id: play_session_id.into(),
            interval_ms: DEFAULT_INTERVAL_MS,
            watch: WatchSession::with_options(played_before, resume_ticks_before as f64 / 10_000_000.0, 10.0),
            keep_played: played_before,
            runtime,
            ending_start: None,
            queue: VecDeque::new(),
            in_flight: false,
            started: false,
            dead: false,
            last: None,
            last_at_ms: None,
            last_sent_at_ms: None,
        }
    }

    pub fn account(&self) -> &AccountSnap {
        &self.account
    }

    /// Between `start` and `stop` (progress.dart:90).
    pub fn active(&self) -> bool {
        self.started && !self.dead
    }

    pub fn dead(&self) -> bool {
        self.dead
    }

    /// Whether the item counts as played here (before, or by the
    /// rule at a stop) (progress.dart:93).
    pub fn keeps_played(&self) -> bool {
        self.keep_played
    }

    pub(crate) fn verdict(&self) -> starsync_core::WatchVerdict {
        self.watch.verdict(self.runtime, self.ending_start)
    }

    pub(crate) fn item_id(&self) -> &str { &self.item_id }

    pub fn watch(&self) -> &WatchSession {
        &self.watch
    }

    pub fn watch_mut(&mut self) -> &mut WatchSession {
        &mut self.watch
    }

    /// The player's duration (used when Jellyfin gave no runtime)
    /// and where the ending starts (progress.dart:97-100).
    pub fn timeline(&mut self, duration: f64, ending_start: Option<f64>) {
        self.update_duration(duration);
        self.ending_start = ending_start;
    }

    pub(crate) fn update_duration(&mut self, duration: f64) {
        if self.source.run_time_ticks.unwrap_or(0) <= 0 && duration > 0.0 {
            self.runtime = duration;
        }
    }

    /// Feed the watch rule one heartbeat (the coordinator's
    /// `_sampleWatch`: position, playing here, viewer present).
    pub fn sample_watch(&mut self, position: f64, playing: bool, present: bool, now_ms: i64) {
        self.watch.sample(position, playing, present, now_ms);
    }

    /// The report body for [s]: ticks, pause, and mpv's aid/sid
    /// mapped to Jellyfin stream indices (-1 = subtitles off)
    /// (progress.dart:104-116).
    pub fn report_for(&self, s: &PlayerSnapshot, with_position: bool) -> PlaybackReport {
        PlaybackReport {
            item_id: self.item_id.clone(),
            media_source_id: self.source.id.clone(),
            play_session_id: self.play_session_id.clone(),
            position_ticks: with_position.then(|| secs_to_ticks(s.position)),
            is_paused: s.paused,
            audio_stream_index: s
                .aid
                .and_then(|aid| self.source.jellyfin_index_for_mpv_track(StreamType::Audio, aid)),
            subtitle_stream_index: Some(match s.sid {
                None => -1,
                Some(sid) => self.external_subtitles.iter()
                    .find_map(|&(id, index)| (id == sid).then_some(index))
                    .or_else(|| self.source.jellyfin_index_for_mpv_track(StreamType::Subtitle, sid))
                    .unwrap_or(-1),
            }),
            ..PlaybackReport::default()
        }
    }

    fn progress_position(&self, position: f64) -> bool {
        !self.keep_played && self.runtime > 0.0 && position < NO_POSITION_FROM * self.runtime
    }

    /// Playing: once the media is open. Again after `stop`
    /// (played to the end, then someone seeked back) starts
    /// reporting anew. A played item is marked played again right
    /// after (progress.dart:129-135).
    pub fn start(&mut self, s: PlayerSnapshot, now_ms: i64) {
        if self.started || self.dead {
            return;
        }
        self.started = true;
        self.last = Some(s);
        self.last_at_ms = Some(now_ms);
        self.last_sent_at_ms = Some(now_ms);
        let report = self.report_for(&s, true);
        self.queue.push_back((ReportKind::Playing, report));
        if self.keep_played {
            self.queue.push_back((ReportKind::MarkPlayed, self.bare_report()));
        }
    }

    fn bare_report(&self) -> PlaybackReport {
        PlaybackReport {
            item_id: self.item_id.clone(),
            media_source_id: self.source.id.clone(),
            play_session_id: self.play_session_id.clone(),
            ..PlaybackReport::default()
        }
    }

    /// Progress when due (progress.dart:138-158).
    pub fn update(&mut self, s: PlayerSnapshot, now_ms: i64, force: bool) {
        if !self.started || self.dead {
            return;
        }
        let due = if force {
            true
        } else {
            match (self.last, self.last_at_ms, self.last_sent_at_ms) {
                (Some(last), Some(last_at), Some(sent_at)) => {
                    let elapsed = (now_ms - last_at) as f64 / 1_000.0;
                    let expected = last.position + if last.paused { 0.0 } else { elapsed };
                    s.paused != last.paused
                        || s.aid != last.aid
                        || s.sid != last.sid
                        || (s.position - expected).abs() > 3.0
                        || now_ms - sent_at >= self.interval_ms
                }
                _ => true,
            }
        };
        self.last = Some(s);
        self.last_at_ms = Some(now_ms);
        if !due {
            return;
        }
        self.last_sent_at_ms = Some(now_ms);
        let report = self.report_for(&s, self.progress_position(s.position));
        self.queue.push_back((ReportKind::Progress, report));
    }

    /// Stopped (swap, leave, kick, window close, played to the
    /// end), as the watch verdict says (progress.dart:165-193).
    pub fn stop(&mut self, s: PlayerSnapshot) -> Option<(WatchOutcome, Option<i64>)> {
        if !self.started || self.dead {
            return None;
        }
        self.started = false;
        let verdict = self.verdict();
        let ticks: Option<i64> = match verdict.outcome {
            WatchOutcome::Played | WatchOutcome::KeepPlayed => {
                self.keep_played = true;
                None
            }
            WatchOutcome::Peek => Some(secs_to_ticks(self.watch.resume_before)),
            WatchOutcome::Partial => {
                let at = verdict.resume_at.unwrap_or(s.position);
                Some(secs_to_ticks(if self.runtime > 0.0 {
                    at.min(NO_POSITION_FROM * self.runtime)
                } else {
                    at
                }))
            }
        };
        let mut report = self.bare_report();
        report.position_ticks = ticks;
        self.queue.push_back((ReportKind::Stopped, report));
        if ticks.is_none() {
            self.queue.push_back((ReportKind::MarkPlayed, self.bare_report()));
            // Marking played keeps a resume point Progress left
            // (Continue would still list it): clear it.
            self.queue.push_back((ReportKind::ClearResume, self.bare_report()));
        }
        Some((verdict.outcome, ticks))
    }

    /// The next job to send, when nothing is in flight (Dart's
    /// `_chain` serialises sends; the worker's FIFO does the rest).
    pub fn take_next(&mut self) -> Option<(ReportKind, PlaybackReport)> {
        if self.in_flight || self.dead {
            return None;
        }
        let job = self.queue.pop_front()?;
        self.in_flight = true;
        Some(job)
    }

    /// Retire this reporter. The service FIFO already owns the in-flight job.
    pub(crate) fn into_pending(self) -> VecDeque<(ReportKind, PlaybackReport)> {
        self.queue
    }

    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Hand a finished send back (progress.dart `_send`:200-214):
    /// failures are logged in plain words; a 401 ends reporting.
    pub fn report_done(&mut self, kind: ReportKind, result: &Result<(), JellyfinError>) -> ReportOutcome {
        self.in_flight = false;
        match result {
            Ok(()) => ReportOutcome::Sent,
            Err(e) => {
                eprintln!("starsync: jellyfin {:?} report for {} failed: {}", kind_name(kind), self.item_id, e.message);
                if e.is_unauthorized() {
                    self.dead = true;
                    self.queue.clear();
                    ReportOutcome::Unauthorized
                } else {
                    ReportOutcome::Failed
                }
            }
        }
    }
}

fn kind_name(kind: ReportKind) -> &'static str {
    match kind {
        ReportKind::Playing => "Playing",
        ReportKind::Progress => "Progress",
        ReportKind::Stopped => "Stopped",
        ReportKind::MarkPlayed => "played",
        ReportKind::ClearResume => "resume cleared",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::{JellyfinClientInfo, MediaStream, StreamType};

    fn source(run_time_ticks: Option<i64>) -> MediaSource {
        MediaSource {
            id: "src1".to_owned(),
            run_time_ticks,
            media_streams: vec![
                MediaStream {
                    index: 0,
                    stream_type: StreamType::Video,
                    ..MediaStream::default()
                },
                MediaStream {
                    index: 1,
                    stream_type: StreamType::Audio,
                    language: Some("jpn".into()),
                    is_default: true,
                    ..MediaStream::default()
                },
                MediaStream {
                    index: 2,
                    stream_type: StreamType::Audio,
                    language: Some("eng".into()),
                    ..MediaStream::default()
                },
                MediaStream {
                    index: 3,
                    stream_type: StreamType::Subtitle,
                    language: Some("eng".into()),
                    title: Some("Full".into()),
                    is_default: true,
                    ..MediaStream::default()
                },
                MediaStream {
                    index: 4,
                    stream_type: StreamType::Subtitle,
                    language: Some("eng".into()),
                    title: Some("Signs".into()),
                    ..MediaStream::default()
                },
            ],
            ..MediaSource::default()
        }
    }

    fn snap(position: f64, paused: bool, aid: Option<i64>, sid: Option<i64>) -> PlayerSnapshot {
        PlayerSnapshot {
            position,
            paused,
            aid,
            sid,
        }
    }

    fn reporter(played_before: bool) -> Reporter {
        let account = AccountSnap {
            server_id: "srv1".to_owned(),
            base_url: "http://jf:8096".to_owned(),
            token: "tok".to_owned(),
            user_id: "u1".to_owned(),
            client_info: JellyfinClientInfo {
                client: "Watch Together".into(),
                device: "PC".into(),
                device_id: "dev".into(),
                version: "1".into(),
            },
        };
        // 1440 s runtime.
        Reporter::new(account, "item1", source(Some(14_400_000_000)), "ps1", played_before, 3_000_000_000)
    }

    fn drain(r: &mut Reporter) -> Vec<(ReportKind, PlaybackReport)> {
        let mut out = Vec::new();
        while let Some(job) = r.take_next() {
            let kind = job.0;
            out.push(job);
            assert_eq!(r.report_done(kind, &Ok(())), ReportOutcome::Sent);
        }
        out
    }

    #[test]
    fn start_sends_playing_with_position_and_mapped_tracks() {
        let mut r = reporter(false);
        r.start(snap(30.0, false, Some(2), Some(1)), 1_000);
        let jobs = drain(&mut r);
        assert_eq!(jobs.len(), 1);
        let (kind, report) = &jobs[0];
        assert_eq!(*kind, ReportKind::Playing);
        assert_eq!(report.position_ticks, Some(300_000_000));
        assert_eq!(report.audio_stream_index, Some(2), "mpv aid 2 -> Jellyfin index 2");
        assert_eq!(report.subtitle_stream_index, Some(3), "mpv sid 1 -> Jellyfin index 3");
        assert!(!report.is_paused && report.can_seek);
        assert_eq!(report.play_method, "DirectPlay");
        assert!(r.active());
    }

    #[test]
    fn played_before_marks_played_after_playing() {
        let mut r = reporter(true);
        r.start(snap(0.0, false, None, None), 0);
        let jobs = drain(&mut r);
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[1].0, ReportKind::MarkPlayed);
        assert_eq!(jobs[1].1.item_id, "item1");
    }

    #[test]
    fn external_progress_uses_the_attached_id() {
        let mut r = reporter(false);
        r.external_subtitles.push((4, 19));
        assert_eq!(r.report_for(&snap(1.0, false, None, Some(4)), true).subtitle_stream_index, Some(19));
    }

    #[test]
    fn subtitles_off_and_no_audio_map_like_dart() {
        let mut r = reporter(false);
        let report = r.report_for(&snap(10.0, true, None, None), true);
        assert_eq!(report.audio_stream_index, None, "no aid: field omitted");
        assert_eq!(report.subtitle_stream_index, Some(-1), "no sid: subtitles off");
        assert!(report.is_paused);
    }

    #[test]
    fn update_gates_on_interval_pause_seek_and_tracks() {
        let mut r = reporter(false);
        r.start(snap(100.0, false, Some(1), Some(1)), 0);
        drain(&mut r);
        // 1 s later, playing on expected: nothing.
        r.update(snap(101.0, false, Some(1), Some(1)), 1_000, false);
        assert_eq!(r.pending(), 0);
        // Pause change: sends at once.
        r.update(snap(101.5, true, Some(1), Some(1)), 1_500, false);
        assert_eq!(r.pending(), 1);
        drain(&mut r);
        // Seek jump while paused (expected stays): sends.
        r.update(snap(300.0, true, Some(1), Some(1)), 2_500, false);
        assert_eq!(r.pending(), 1);
        drain(&mut r);
        // Track change: sends.
        r.update(snap(300.0, true, Some(2), Some(1)), 3_500, false);
        assert_eq!(r.pending(), 1);
        drain(&mut r);
        // Interval: quiet updates send at 10 s from the last send.
        // Last send stamped at 3_500.
        r.update(snap(300.0, true, Some(2), Some(1)), 13_499, false);
        assert_eq!(r.pending(), 0);
        r.update(snap(300.0, true, Some(2), Some(1)), 13_500, false);
        assert_eq!(r.pending(), 1);
        let jobs = drain(&mut r);
        assert_eq!(jobs[0].0, ReportKind::Progress);
        assert_eq!(jobs[0].1.position_ticks, Some(3_000_000_000));
    }

    #[test]
    fn progress_position_dropped_near_end_and_when_played() {
        // Past 85 % of 1440 s (=1224 s): no position.
        let mut r = reporter(false);
        r.start(snap(1300.0, false, None, None), 0);
        drain(&mut r);
        r.update(snap(1300.0, false, None, None), 1_000, true);
        let jobs = drain(&mut r);
        assert_eq!(jobs[0].1.position_ticks, None);
        // Played before: never a position.
        let mut r = reporter(true);
        r.start(snap(100.0, false, None, None), 0);
        drain(&mut r);
        r.update(snap(100.0, false, None, None), 1_000, true);
        let jobs = drain(&mut r);
        assert_eq!(jobs[0].0, ReportKind::Progress);
        assert_eq!(jobs[0].1.position_ticks, None);
    }

    fn feed_watch(r: &mut Reporter, secs: i64, from: f64) {
        // One sample a second, playing while present (core rule).
        for i in 0..=secs {
            let at = (i + 1) * 1_000;
            r.sample_watch(from + i as f64, true, true, at + (r.watch().started_at_ms.map(|_| 0).unwrap_or(0)));
        }
    }

    #[test]
    fn stop_partial_carries_capped_position_only() {
        let mut r = reporter(false);
        r.start(snap(300.0, false, Some(1), Some(1)), 0);
        drain(&mut r);
        // Watched 300 s in (resume point was 300 s: credited counts
        // the resume), then stops part way.
        for i in 0..=300i64 {
            r.sample_watch(300.0 + i as f64, true, true, 10_000 + i * 1_000);
        }
        r.stop(snap(600.0, false, Some(1), Some(1)));
        let jobs = drain(&mut r);
        assert_eq!(jobs.len(), 1, "partial: Stopped only");
        assert_eq!(jobs[0].0, ReportKind::Stopped);
        assert_eq!(jobs[0].1.position_ticks, Some(600 * 10_000_000));
        assert!(!r.active());
        assert!(!r.keeps_played());
    }

    #[test]
    fn stop_peek_restores_the_resume_point() {
        let mut r = reporter(false);
        r.start(snap(900.0, false, None, None), 0);
        drain(&mut r);
        // A peek from far away: 20 s watched, credited under the
        // peek floor (max(2 min, 5 %) of 1440 = 120 s... credited
        // here is just 20 s since playback did not start at the
        // resume point).
        let mut r2 = reporter(false);
        r2.start(snap(900.0, false, None, None), 0);
        drain(&mut r2);
        for i in 0..=20i64 {
            r2.sample_watch(900.0 + i as f64, true, true, 50_000 + i * 1_000);
        }
        r2.stop(snap(920.0, false, None, None));
        let jobs = drain(&mut r2);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].1.position_ticks, Some(3_000_000_000), "the 300 s resume point");
    }

    #[test]
    fn retirement_preserves_terminal_reports_behind_in_flight_playing() {
        let mut r = reporter(false);
        r.start(snap(0., false, None, None), 0);
        assert_eq!(r.take_next().unwrap().0, ReportKind::Playing);
        for i in 0..=1100i64 {
            r.sample_watch(300. + i as f64, true, true, 100_000 + i * 1_000);
        }
        r.stop(snap(1400., false, None, None));
        assert_eq!(
            r.into_pending().into_iter().map(|(kind, _)| kind).collect::<Vec<_>>(),
            vec![ReportKind::Stopped, ReportKind::MarkPlayed, ReportKind::ClearResume]
        );
    }

    #[test]
    fn stop_after_watching_most_marks_played_and_clears_resume() {
        let mut r = reporter(false);
        r.start(snap(0.0, false, None, None), 0);
        drain(&mut r);
        // Resumed-at-300 credit applies only when playing starts
        // near it; here they watch 1100 s from 300 (credited 1400
        // of 1440 >= 70%: played).
        for i in 0..=1100i64 {
            r.sample_watch(300.0 + i as f64, true, true, 100_000 + i * 1_000);
        }
        r.stop(snap(1400.0, false, None, None));
        let jobs = drain(&mut r);
        assert_eq!(
            jobs.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            vec![ReportKind::Stopped, ReportKind::MarkPlayed, ReportKind::ClearResume]
        );
        assert_eq!(jobs[0].1.position_ticks, None);
        assert!(r.keeps_played());
    }

    #[test]
    fn played_before_stop_keeps_played() {
        let mut r = reporter(true);
        r.start(snap(10.0, false, None, None), 0);
        drain(&mut r);
        r.stop(snap(20.0, false, None, None));
        let jobs = drain(&mut r);
        assert_eq!(jobs[0].0, ReportKind::Stopped);
        assert_eq!(jobs[0].1.position_ticks, None);
        assert!(r.keeps_played());
    }

    #[test]
    fn unauthorized_ends_reporting() {
        let mut r = reporter(false);
        r.start(snap(0.0, false, None, None), 0);
        let job = r.take_next().unwrap();
        let err = JellyfinError::new("GET /Users/Me -> 401 ", Some(401));
        assert_eq!(r.report_done(job.0, &Err(err)), ReportOutcome::Unauthorized);
        assert!(r.dead());
        assert!(!r.active());
        r.update(snap(10.0, false, None, None), 5_000, true);
        assert_eq!(r.take_next(), None, "dead reporter sends nothing");
    }

    #[test]
    fn sends_are_serialised_one_in_flight() {
        let mut r = reporter(false);
        r.start(snap(0.0, false, None, None), 0);
        r.update(snap(0.0, true, None, None), 100, true);
        let first = r.take_next().unwrap();
        assert_eq!(first.0, ReportKind::Playing);
        assert_eq!(r.take_next(), None, "second waits for the first");
        r.report_done(first.0, &Ok(()));
        let second = r.take_next().unwrap();
        assert_eq!(second.0, ReportKind::Progress);
    }
}
