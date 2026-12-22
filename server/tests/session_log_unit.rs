// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/tests/session_log_unit.rs
#![allow(clippy::all)]
//! Parity tests for the session log (`packages/server/test/session_log_test.dart`)
//! and unit tests for the `/l/...` diagnostics routes, with a tempdir and a
//! fake clock. Needs `flate2.workspace = true` in the crate's Cargo.toml
//! (integration pass) for the gzip round-trips.

use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use chrono::{DateTime, Local, TimeDelta, TimeZone};
use flate2::read::GzDecoder;
use http::StatusCode;
use parking_lot::Mutex;
use starsync_core::constants::DIAG_BATCH_BYTES;
use starsync_core::diag_share::{DiagBatch, DiagLine, DiagMark, NowFn};
use starsync_core::logging::Logger;
use starsync_server::diagnostics::{
    DiagHub, DiagLogSource, DiagMember, mount_session_log_routes_with_now,
};
use starsync_server::session_log::SessionLog;
use tower::Service;

const TOK_A: &str = "50989dda73c45a4710751f8aff4a1982";
const TOK_B: &str = "ba9db9972f6b9e3f2472ba7f1ec1b6dc";

// ------------------------------------------------------------------ helpers

/// A fake clock for tests.
#[derive(Clone)]
struct Clock(Arc<Mutex<DateTime<Local>>>);

impl Clock {
    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> Clock {
        Clock(Arc::new(Mutex::new(
            Local.with_ymd_and_hms(y, mo, d, h, mi, s).single().unwrap(),
        )))
    }

    fn now(&self) -> DateTime<Local> {
        *self.0.lock()
    }

    fn set(&self, t: DateTime<Local>) {
        *self.0.lock() = t;
    }

    fn advance(&self, delta: TimeDelta) {
        let mut t = self.0.lock();
        *t += delta;
    }

    fn now_fn(&self) -> NowFn {
        let c = self.clone();
        Arc::new(move || c.now())
    }
}

/// Epoch ms of 2026-10-12 18:00:<s>.<ms> local (the Dart test's `at`).
fn at(s: u32, ms: u32) -> i64 {
    Local
        .with_ymd_and_hms(2026, 10, 12, 18, 0, s)
        .single()
        .unwrap()
        .timestamp_millis()
        + ms as i64
}

fn read_log(dir: &Path, day: &str) -> String {
    std::fs::read_to_string(dir.join(format!("session-{day}.log"))).unwrap()
}

/// The hub callbacks with a fixed member table (Dart `ServerHub`'s pieces
/// the routes use).
struct FakeHub {
    // (sid, token, name)
    members: Vec<(&'static str, &'static str, &'static str)>,
}

impl DiagHub for FakeHub {
    fn member(&self, sid: &str, token: &str) -> Option<DiagMember> {
        self.members
            .iter()
            .find(|(s, t, _)| *s == sid && *t == token)
            .map(|(_, t, n)| DiagMember {
                token: (*t).to_owned(),
                name: (*n).to_owned(),
            })
    }

    /// `name (id)`; the tests use ids 2 and 3 like the Dart names.
    fn who(&self, token: &str) -> String {
        match self.members.iter().position(|(_, t, _)| *t == token) {
            Some(i) => {
                let n = self.members[i].2;
                format!("{n} ({})", i + 2)
            }
            None => "unknown member".to_owned(),
        }
    }

    fn session_has_token(&self, token: &str) -> bool {
        self.members.iter().any(|(_, t, _)| *t == token)
    }
}

async fn post(app: &mut Router, uri: &str, body: Vec<u8>) -> axum::response::Response {
    let req = http::Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/gzip")
        .body(Body::from(body))
        .unwrap();
    app.call(req).await.unwrap()
}

async fn get(app: &mut Router, uri: &str) -> axum::response::Response {
    let req = http::Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    app.call(req).await.unwrap()
}

async fn body_text(res: axum::response::Response) -> String {
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn body_gunzip(res: axum::response::Response) -> String {
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let mut d = GzDecoder::new(&bytes[..]);
    let mut s = String::new();
    d.read_to_string(&mut s).unwrap();
    s
}

fn line(t: i64, level: &str, logger: &str, message: &str) -> DiagLine {
    DiagLine {
        t,
        level: level.to_owned(),
        logger: logger.to_owned(),
        message: message.to_owned(),
    }
}

// ------------------------------------------------------ session log (files)

#[test]
fn merges_lines_of_every_side_in_server_clock_order_after_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 30);
    let log = SessionLog::builder(dir.path().to_str().unwrap())
        .window(Duration::from_secs(15))
        .now(clock.now_fn())
        .open()
        .unwrap();
    log.add(at(12, 0), "Bob (m2)", "INFO", "relay", "second");
    log.add(
        at(10, 5),
        "server",
        "WARNING",
        "server_hub",
        "first\n  error: boom",
    );
    log.add(at(20, 0), "Alice (m1)", "INFO", "mpv", "too new");
    log.add(
        at(14, 0),
        "Alice (m1)",
        "INFO",
        "media",
        "open http://h:1/r/default/50989dda73c45a4710751f8aff4a1982/2/0/x?sig=abc",
    );
    log.mark(at(13, 0), "Alice (m1)", "Alice", "stutter\nhere");
    log.flush();
    let lines: Vec<String> = read_log(dir.path(), "2026-10-12")
        .trim_end()
        .split('\n')
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines,
        vec![
            "18:00:10.005 [server] WARNING server_hub: first",
            "    error: boom",
            "18:00:12.000 [Bob (m2)] relay: second",
            "18:00:13.000 [Alice (m1)] === PROBLEM marked by Alice: stutter here ===",
            "18:00:14.000 [Alice (m1)] media: open http://h:1/r/default/***/2/0/x?sig=\u{2026}",
        ]
    );
    // The waiting lines too.
    assert!(
        log.recent(Duration::from_secs(3600))
            .ends_with("[Alice (m1)] mpv: too new"),
        "{}",
        log.recent(Duration::from_secs(3600))
    );
    clock.set(
        Local
            .with_ymd_and_hms(2026, 10, 12, 18, 1, 0)
            .single()
            .unwrap(),
    );
    log.close();
    assert!(read_log(dir.path(), "2026-10-12").contains("18:00:20.000 [Alice (m1)] mpv: too new"));
}

#[test]
fn take_batch_notes_the_version_once_opt_out_once_and_dropped_lines() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let log = SessionLog::builder(dir.path().to_str().unwrap())
        .now(clock.now_fn())
        .open()
        .unwrap();
    let t = clock.now().timestamp_millis();
    log.take_batch(
        "tok",
        "Bob (m2)",
        "Bob",
        &DiagBatch {
            version: "WT 1.0".to_owned(),
            lines: vec![line(t, "INFO", "app", "hi")],
            dropped: 3,
            ..Default::default()
        },
    );
    log.take_batch(
        "tok",
        "Bob (m2)",
        "Bob",
        &DiagBatch {
            version: "WT 1.0".to_owned(),
            lines: vec![line(t, "INFO", "app", "again")],
            ..Default::default()
        },
    );
    log.take_batch(
        "tok2",
        "Cleo (m3)",
        "Cleo",
        &DiagBatch {
            version: "WT 1.0".to_owned(),
            share: false,
            lines: vec![line(0, "INFO", "app", "never")],
            ..Default::default()
        },
    );
    log.take_batch(
        "tok2",
        "Cleo (m3)",
        "Cleo",
        &DiagBatch {
            version: "WT 1.0".to_owned(),
            share: false,
            ..Default::default()
        },
    );
    log.close();
    let text = read_log(dir.path(), "2026-10-12");
    assert_eq!(text.matches("shares diagnostics").count(), 1, "{text}");
    assert!(text.contains("[server] diag: Bob (m2) shares diagnostics (WT 1.0)"));
    assert!(text.contains("[server] diag: Cleo (m3) doesn't share diagnostics (WT 1.0)"));
    assert_eq!(text.matches("doesn't share").count(), 1, "{text}");
    assert!(
        text.contains("[Bob (m2)] WARNING diag: 3 lines dropped"),
        "{text}"
    );
    assert!(!text.contains("never"));
    assert!(text.contains("[Bob (m2)] app: hi"), "{text}");
    assert!(text.contains("[Bob (m2)] app: again"), "{text}");
}

#[test]
fn take_batch_notes_a_version_change_and_marks_go_in_while_opted_out() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let log = SessionLog::builder(dir.path().to_str().unwrap())
        .now(clock.now_fn())
        .open()
        .unwrap();
    let t = clock.now().timestamp_millis();
    log.take_batch(
        "tok",
        "Bob (m2)",
        "Bob",
        &DiagBatch {
            version: "WT 1.0".to_owned(),
            ..Default::default()
        },
    );
    log.take_batch(
        "tok",
        "Bob (m2)",
        "Bob",
        &DiagBatch {
            version: "WT 1.1".to_owned(),
            ..Default::default()
        },
    );
    // Marks go in even with share:false.
    log.take_batch(
        "tok2",
        "Cleo (m3)",
        "Cleo",
        &DiagBatch {
            version: "WT 1.1".to_owned(),
            share: false,
            marks: vec![DiagMark {
                t,
                note: "still broken\nhere".to_owned(),
            }],
            ..Default::default()
        },
    );
    log.flush_all();
    let text = read_log(dir.path(), "2026-10-12");
    assert_eq!(text.matches("now runs").count(), 1, "{text}");
    assert!(
        text.contains("[server] diag: Bob (m2) now runs WT 1.1"),
        "{text}"
    );
    assert!(
        text.contains("=== PROBLEM marked by Cleo: still broken here ==="),
        "{text}"
    );
    assert!(
        text.contains("[server] diag: Cleo (m3) doesn't share diagnostics (WT 1.1)"),
        "{text}"
    );
    log.close();
}

#[test]
fn capture_own_takes_the_server_records() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 30);
    let log = SessionLog::builder(dir.path().to_str().unwrap())
        .now(clock.now_fn())
        .open()
        .unwrap();
    log.capture_own();
    Logger::new("relay").warning("own line password=hunter2");
    Logger::new("relay").info("a quiet own line");
    log.flush_all();
    log.close();
    let text = read_log(dir.path(), "2026-10-12");
    assert!(
        text.contains("[server] WARNING relay: own line password=***"),
        "{text}"
    );
    assert!(text.contains("[server] relay: a quiet own line"), "{text}");
}

#[test]
fn push_clamps_a_far_ahead_clock_and_drops_older_than_the_files_keep() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let log = SessionLog::builder(dir.path().to_str().unwrap())
        .now(clock.now_fn())
        .open()
        .unwrap();
    let now = clock.now().timestamp_millis();
    log.add(now + 5 * 60_000, "A (9)", "INFO", "app", "future line");
    log.add(now - 8 * 86_400_000, "A (9)", "INFO", "app", "ancient line");
    log.flush_all();
    let text = read_log(dir.path(), "2026-10-12");
    assert!(
        text.contains("18:00:00.000 [A (9)] app: future line"),
        "{text}"
    );
    assert!(!text.contains("ancient line"));
    log.close();
}

#[test]
fn recent_keeps_about_max_bytes_of_the_newest() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let log = SessionLog::builder(dir.path().to_str().unwrap())
        .now(clock.now_fn())
        .open()
        .unwrap();
    let now = clock.now().timestamp_millis();
    let filler = |n: usize| "x".repeat(n);
    log.add(now, "A (1)", "INFO", "app", &filler(100));
    log.add(now, "B (2)", "INFO", "app", &filler(100));
    log.add(now, "C (3)", "INFO", "app", &filler(100));
    log.flush_all();
    let all = log.recent(Duration::from_secs(3600));
    assert!(all.contains("A (1)") && all.contains("C (3)"));
    // About 150 bytes: one 101-byte line fits, two do not: the newest kept.
    let trimmed = log.recent_with_max(Duration::from_secs(3600), 150);
    assert!(!trimmed.contains("A (1)"), "{trimmed}");
    assert!(trimmed.contains("C (3)"), "{trimmed}");
    log.close();
}

// ------------------------------------------------------------------- routes

fn app_with_log(
    log: Arc<SessionLog>,
    clock: &Clock,
    members: Vec<(&'static str, &'static str, &'static str)>,
) -> Router {
    let source: DiagLogSource = {
        let l = Arc::clone(&log);
        Arc::new(move || Some(Arc::clone(&l)))
    };
    let hub: Arc<dyn DiagHub> = Arc::new(FakeHub { members });
    mount_session_log_routes_with_now(hub, source, clock.now_fn())
}

#[tokio::test]
async fn members_post_batches_and_marks_and_any_member_reads_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let log = Arc::new(
        SessionLog::builder(dir.path().to_str().unwrap())
            .now(clock.now_fn())
            .open()
            .unwrap(),
    );
    let mut app = app_with_log(
        Arc::clone(&log),
        &clock,
        vec![("s1", TOK_A, "Alice"), ("s1", TOK_B, "Bob")],
    );
    let t = clock.now().timestamp_millis();
    let batch = DiagBatch {
        version: "WT 1.0".to_owned(),
        lines: vec![line(t, "INFO", "relay", "alice line password=hunter2")],
        ..Default::default()
    };
    let res = post(&mut app, &format!("/l/s1/{TOK_A}"), batch.encode()).await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let marks = DiagBatch {
        marks: vec![DiagMark {
            t,
            note: "audio drifts".to_owned(),
        }],
        ..Default::default()
    };
    let res = post(&mut app, &format!("/l/s1/{TOK_B}"), marks.encode()).await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    log.flush_all();
    let res = get(&mut app, &format!("/l/s1/{TOK_A}?hours=1")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get("content-type").unwrap(),
        "application/gzip"
    );
    assert_eq!(res.headers().get("cache-control").unwrap(), "no-store");
    let text = body_gunzip(res).await;
    assert!(
        text.contains("[Alice (2)] relay: alice line password=***"),
        "{text}"
    );
    assert!(
        text.contains("=== PROBLEM marked by Bob: audio drifts ==="),
        "{text}"
    );
    assert!(
        text.contains("[server] diag: Alice (2) shares diagnostics (WT 1.0)"),
        "{text}"
    );
    // Bob reads it too (friends); a stranger does not.
    let res = get(&mut app, &format!("/l/s1/{TOK_B}")).await;
    assert!(body_gunzip(res).await.contains("PROBLEM"));
    let res = get(&mut app, &format!("/l/other/{TOK_B}")).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    log.close();
}

#[tokio::test]
async fn post_rejects_bad_gzip_and_oversized_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let log = Arc::new(
        SessionLog::builder(dir.path().to_str().unwrap())
            .now(clock.now_fn())
            .open()
            .unwrap(),
    );
    let mut app = app_with_log(log, &clock, vec![("s1", TOK_A, "Alice")]);
    let res = post(&mut app, &format!("/l/s1/{TOK_A}"), b"not gzip".to_vec()).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_text(res).await, "bad batch");
    let big = vec![0u8; DIAG_BATCH_BYTES + 1];
    let res = post(&mut app, &format!("/l/s1/{TOK_A}"), big).await;
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body_text(res).await, "status 413");
    // At the cap but not gzip: the decode refuses it.
    let full = vec![0u8; DIAG_BATCH_BYTES];
    let res = post(&mut app, &format!("/l/s1/{TOK_A}"), full).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_text(res).await, "bad batch");
}

#[tokio::test]
async fn unknown_tokens_are_401_and_a_logless_server_404s_the_get_but_takes_posts() {
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let source: DiagLogSource = Arc::new(|| -> Option<Arc<SessionLog>> { None });
    let hub: Arc<dyn DiagHub> = Arc::new(FakeHub {
        members: vec![("s1", TOK_A, "Alice")],
    });
    let mut app = mount_session_log_routes_with_now(hub, source, clock.now_fn());
    let res = post(
        &mut app,
        &format!("/l/s1/{TOK_A}"),
        DiagBatch::default().encode(),
    )
    .await;
    assert_eq!(
        res.status(),
        StatusCode::NO_CONTENT,
        "a batch is taken and dropped"
    );
    let res = post(&mut app, "/l/s1/nope", DiagBatch::default().encode()).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(body_text(res).await, "status 401");
    let res = post(&mut app, "/l/other/TOK_A", DiagBatch::default().encode()).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let res = get(&mut app, &format!("/l/s1/{TOK_A}")).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_text(res).await, "this server keeps no session log");
}

#[tokio::test]
async fn posts_are_rate_limited_per_member_and_minute() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let log = Arc::new(
        SessionLog::builder(dir.path().to_str().unwrap())
            .now(clock.now_fn())
            .open()
            .unwrap(),
    );
    let mut app = app_with_log(
        Arc::clone(&log),
        &clock,
        vec![("s1", TOK_A, "Alice"), ("s1", TOK_B, "Bob")],
    );
    let uri = format!("/l/s1/{TOK_A}");
    let empty = DiagBatch::default().encode();
    for _ in 0..30 {
        let res = post(&mut app, &uri, empty.clone()).await;
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
    }
    let res = post(&mut app, &uri, empty.clone()).await;
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(res.headers().get("retry-after").unwrap(), "30");
    assert_eq!(body_text(res).await, "too many");
    // A minute later the member can post again.
    clock.advance(TimeDelta::minutes(2));
    let res = post(&mut app, &uri, empty.clone()).await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    // Another member has its own budget.
    let uri_b = format!("/l/s1/{TOK_B}");
    let res = post(&mut app, &uri_b, empty).await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    log.close();
}

#[tokio::test]
async fn line_bytes_are_rate_limited_per_member_and_minute() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let log = Arc::new(
        SessionLog::builder(dir.path().to_str().unwrap())
            .now(clock.now_fn())
            .open()
            .unwrap(),
    );
    let mut app = app_with_log(log, &clock, vec![("s1", TOK_A, "Alice")]);
    let uri = format!("/l/s1/{TOK_A}");
    let t = clock.now().timestamp_millis();
    // About 900 kB of line size per batch: four fit under 4 MiB, the fifth
    // does not (and 4 posts stay under the 30 posts cap).
    let big = DiagBatch {
        lines: vec![line(t, "INFO", "app", &"a".repeat(900_000))],
        ..Default::default()
    };
    for _ in 0..4 {
        let res = post(&mut app, &uri, big.encode()).await;
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
    }
    let res = post(&mut app, &uri, big.encode()).await;
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(res.headers().get("retry-after").unwrap(), "30");
}

#[tokio::test]
async fn get_hours_defaults_to_six_and_clamps() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let log = Arc::new(
        SessionLog::builder(dir.path().to_str().unwrap())
            .now(clock.now_fn())
            .open()
            .unwrap(),
    );
    log.add(
        clock.now().timestamp_millis(),
        "A (2)",
        "INFO",
        "app",
        "in the log",
    );
    log.flush_all();
    let mut app = app_with_log(Arc::clone(&log), &clock, vec![("s1", TOK_A, "Alice")]);
    for uri in [
        format!("/l/s1/{TOK_A}"),
        format!("/l/s1/{TOK_A}?hours=0"),
        format!("/l/s1/{TOK_A}?hours=99999"),
        format!("/l/s1/{TOK_A}?hours=nope"),
    ] {
        let res = get(&mut app, &uri).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        assert!(body_gunzip(res).await.contains("in the log"), "{uri}");
    }
    log.close();
}

#[tokio::test(flavor = "current_thread")]
async fn log_scan_runs_off_the_request_thread() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::at(2026, 10, 12, 18, 0, 0);
    let observed = Arc::new(Mutex::new(None));
    let record = observed.clone();
    let now = clock.now_fn();
    let log = Arc::new(
        SessionLog::builder(dir.path().to_str().unwrap())
            .now(Arc::new(move || {
                *record.lock() = Some(std::thread::current().id());
                now()
            }))
            .open()
            .unwrap(),
    );
    let mut app = app_with_log(log.clone(), &clock, vec![("s1", TOK_A, "Alice")]);
    *observed.lock() = None;
    let res = get(&mut app, &format!("/l/s1/{TOK_A}")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_ne!(observed.lock().unwrap(), std::thread::current().id());
    log.close();
}
