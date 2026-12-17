// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/tests/cli_smoke.rs
//! CLI smoke test for the dedicated `starsync-server` binary: the same black
//! box checks `scripts/smoke_server.sh` makes (the `READY` line, `GET
//! /health`, a clean SIGTERM exit), plus the exit codes of a parse error, a
//! bad config and `--help` — all against the real binary cargo builds for
//! integration tests (`CARGO_BIN_EXE_starsync-server`, the `[[bin]]` of this
//! crate).
//!
//! Every wait is bounded and the child is killed on the way out (Drop), so a
//! failure fails instead of hanging the test run.
//!
//! Unix only: the shutdown is signalled with SIGTERM, which has no Windows
//! equivalent (the Dart binary only watches it off Windows either).

#![cfg(unix)]
#![allow(clippy::all)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

/// How long the READY line may take to appear (the binary is already built
/// when the tests run, so startup is the only wait).
const READY_TIMEOUT: Duration = Duration::from_secs(15);

/// The connect/read/write timeouts of the raw `/health` request.
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long SIGTERM may take to bring the server down before the test fails.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a flag-error run may take to exit (it exits at once when right).
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

// ------------------------------------------------------------------ helpers

/// A spawned `starsync-server` with its output on hand, killed if a test
/// leaves it behind.
struct TestChild {
    child: Child,
    /// The stdout lines, read by a detached thread (`Disconnected` = EOF).
    stdout: Receiver<String>,
    /// The stderr text, collected by a thread that ends at EOF (so joining
    /// it only makes sense once the process is gone).
    stderr: Option<JoinHandle<String>>,
}

impl TestChild {
    /// The pid, for `kill`.
    fn pid(&self) -> libc::pid_t {
        self.child.id() as libc::pid_t
    }

    /// SIGTERM, exactly what `scripts/smoke_server.sh` sends.
    fn terminate(&self) {
        let sent = unsafe { libc::kill(self.pid(), libc::SIGTERM) };
        assert_eq!(sent, 0, "kill -TERM {}", self.pid());
    }

    /// The exit status once the process is reaped (`None` while alive).
    fn try_status(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().expect("try_wait")
    }

    /// Polls for the exit until `timeout` has passed (`None` then).
    fn wait_limited(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_status() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The collected stderr; the reader thread ends at EOF, so this is only
    /// for a process that is already gone.
    fn stderr_text(&mut self) -> String {
        match self.stderr.take() {
            Some(handle) => handle.join().expect("stderr reader thread"),
            None => String::new(),
        }
    }

    /// Every stdout line: those already read plus the rest up to EOF. Only
    /// for a process that is already gone (the reader thread ends there).
    fn drain_stdout(&mut self, read: Vec<String>) -> Vec<String> {
        let mut lines = read;
        loop {
            match self.stdout.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => lines.push(line),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
        lines
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        // A test that failed (or panicked) with the server up must not leak
        // the process: SIGKILL unless it is already gone.
        if let Ok(None) = self.child.try_wait() {
            let _ = unsafe { libc::kill(self.pid(), libc::SIGKILL) };
        }
        let _ = self.child.wait();
    }
}

/// Spawns the binary cargo built for these tests with the given flags, both
/// output pipes read by helper threads.
fn spawn_server(args: &[&str]) -> TestChild {
    let mut child = Command::new(env!("CARGO_BIN_EXE_starsync-server"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn starsync-server");
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let (line_tx, line_rx) = mpsc::channel();
    // Detached: it ends at EOF, which the Drop guard's kill also triggers.
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            match line {
                Ok(line) => {
                    if line_tx.send(line).is_err() {
                        break; // the test is done with the child
                    }
                }
                Err(_) => break,
            }
        }
    });
    let stderr_reader = thread::spawn(move || {
        let mut text = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut text);
        text
    });
    TestChild {
        child,
        stdout: line_rx,
        stderr: Some(stderr_reader),
    }
}

/// Reads stdout until the `READY` line lands, with an early exit turned into
/// a failure report (the `server exited before READY` of the smoke script).
/// Returns the line and everything printed before it.
fn wait_for_ready(server: &mut TestChild, timeout: Duration) -> (String, Vec<String>) {
    let deadline = Instant::now() + timeout;
    let mut lines = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("no READY line within {timeout:?}; stdout so far: {lines:?}");
        }
        match server.stdout.recv_timeout(remaining) {
            Ok(line) if line.starts_with("READY port=") => return (line, lines),
            Ok(line) => lines.push(line),
            Err(RecvTimeoutError::Timeout) => {
                panic!("no READY line within {timeout:?}; stdout so far: {lines:?}");
            }
            Err(RecvTimeoutError::Disconnected) => {
                let status = server.try_status();
                panic!(
                    "server exited before READY (status: {status:?})\nstdout: {lines:?}\nstderr: {}",
                    server.stderr_text()
                );
            }
        }
    }
}

/// The exact `println!("READY port={port} name={name}")` of the binary:
/// checks the shape and returns the bound port.
fn assert_ready_line(line: &str, name: &str) -> u16 {
    let rest = line
        .strip_prefix("READY port=")
        .expect("the READY line starts with 'READY port='");
    let (port, name_field) = rest
        .split_once(' ')
        .expect("the READY line carries the name too");
    assert_eq!(name_field, format!("name={name}"), "the READY name field");
    let port: u16 = port.parse().expect("the READY port is numeric");
    assert_ne!(port, 0, "the READY port is the bound one, not the flag");
    port
}

/// `GET /health` over a raw `TcpStream` (no HTTP client dependency), with
/// bounded timeouts and `Connection: close` so the body ends at EOF. The
/// body is the `health_json` object.
fn get_health(port: u16) -> Value {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, HTTP_TIMEOUT)
        .expect("connect to the port READY reported");
    stream
        .set_read_timeout(Some(HTTP_TIMEOUT))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(HTTP_TIMEOUT))
        .expect("write timeout");
    let request =
        format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .expect("send the request");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .expect("read the whole response");
    let response = String::from_utf8(response).expect("utf8 response");
    let (head, body) = response
        .split_once("\r\n\r\n")
        .expect("a HTTP response with a body");
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "GET /health status: {head}"
    );
    serde_json::from_str(body).unwrap_or_else(|error| panic!("health JSON: {error} in {body:?}"))
}

// -------------------------------------------------------------------- tests

/// The happy path of `scripts/smoke_server.sh`: the READY line carries the
/// bound port exactly once, `/health` reports ok/proto/name/version, and
/// SIGTERM brings the server down quickly with a success exit code.
#[test]
fn ready_line_health_and_clean_sigterm_shutdown() {
    let temp = tempfile::tempdir().expect("tempdir");
    let log_dir = temp.path().join("logs");
    let yt_dlp_dir = temp.path().join("yt-dlp");
    // Port 0: the OS picks a free port and READY reports the bound one.
    // `--log-dir`/`--yt-dlp-dir` keep the run's files out of the build
    // folder, where they would land by default (next to the binary).
    let mut server = spawn_server(&[
        "--port",
        "0",
        "--name",
        "Smoke",
        "--log-dir",
        log_dir.to_str().expect("utf8 log dir"),
        "--yt-dlp-dir",
        yt_dlp_dir.to_str().expect("utf8 yt-dlp dir"),
    ]);

    let (ready_line, earlier_lines) = wait_for_ready(&mut server, READY_TIMEOUT);
    let port = assert_ready_line(&ready_line, "Smoke");

    let health = get_health(port);
    assert_eq!(health["ok"], Value::Bool(true), "health ok");
    assert_eq!(health["proto"], 17, "health proto");
    assert_eq!(health["protoMin"], 17, "health protoMin");
    assert_eq!(health["protoMax"], 17, "health protoMax");
    assert_eq!(health["name"], "Smoke", "health name");
    assert_eq!(health["tls"], Value::Bool(false), "health tls");
    let version = health["version"].as_str().expect("health version string");
    assert!(!version.is_empty(), "health version is reported");

    server.terminate();
    let status = server
        .wait_limited(SHUTDOWN_TIMEOUT)
        .expect("the server did not stop on SIGTERM in time");
    assert!(status.success(), "a clean SIGTERM exit: {status}");

    // The process is gone, so stdout is complete: the binary prints the
    // READY line exactly once per run.
    let mut lines = vec![ready_line];
    lines.extend(server.drain_stdout(earlier_lines));
    let ready_count = lines
        .iter()
        .filter(|line| line.starts_with("READY port="))
        .count();
    assert_eq!(ready_count, 1, "READY printed once, not more: {lines:?}");
}

/// An unknown option is Dart's parse error: the package:args message plus a
/// blank line plus the usage on stderr, exit code 64, immediately.
#[test]
fn unknown_flag_exits_64_with_the_usage_text() {
    let mut child = spawn_server(&["--definitely-not-a-flag"]);
    let status = child
        .wait_limited(EXIT_TIMEOUT)
        .expect("a parse error must exit at once, not hang");
    assert_eq!(status.code(), Some(64), "the package:args exit code");
    let stderr = child.stderr_text();
    assert!(
        stderr.contains("Could not find an option named \"--definitely-not-a-flag\"."),
        "the parse error message on stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("-h, --help              Show this help."),
        "the usage text on stderr: {stderr:?}"
    );
}

/// A port that is not a number fails while building the config, with the
/// Dart message and the same exit code 64 — before anything listens.
#[test]
fn bad_port_fails_the_config_with_exit_64() {
    let mut child = spawn_server(&["--port", "not-a-port"]);
    let status = child
        .wait_limited(EXIT_TIMEOUT)
        .expect("a bad --port must exit at once, not hang");
    assert_eq!(status.code(), Some(64), "the config error exit code");
    let stderr = child.stderr_text();
    assert!(
        stderr.contains("bad --port: not-a-port"),
        "the config error message on stderr: {stderr:?}"
    );
}

/// `--help` prints the version line and usage on stdout and exits 0, before
/// any logging or server work.
#[test]
fn help_prints_the_version_line_and_usage_and_exits_zero() {
    let mut child = spawn_server(&["--help"]);
    let status = child
        .wait_limited(EXIT_TIMEOUT)
        .expect("--help must exit at once, not hang");
    assert_eq!(status.code(), Some(0), "--help exits zero");
    let stdout = child.drain_stdout(Vec::new()).join("\n");
    assert!(
        stdout.contains("starsync-server") && stdout.contains("(proto 17)"),
        "the version line on stdout: {stdout:?}"
    );
    assert!(
        stdout.contains("-h, --help              Show this help."),
        "the usage text on stdout: {stdout:?}"
    );
}
