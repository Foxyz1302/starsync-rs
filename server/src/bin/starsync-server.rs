// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/bin/starsync-server.rs
//! Dedicated Starsync server binary (`starsync-server`).
//!
//! Port of `packages/server/bin/server.dart`: parses the same flags into the
//! same [`AppConfig`], sets the yt-dlp cookies up, runs
//! `starsync_server::serve` until SIGINT/SIGTERM, and runs the updater for
//! `--upgrade` / `--check-update` (SRV-22 / SRV-23).
//!
//! CLI behavior matched against `package:args` 2.7.0 (the version in
//! `packages/server/pubspec.lock`):
//!
//! - `--name value`, `--name=value`, `-p value`, `-pvalue` all read the
//!   value; flags are `--yt-dlp` / `--no-yt-dlp` (negatable), and `--upgrade`,
//!   `--check-update`, `--help` are non-negatable; the last occurrence of an
//!   option wins.
//! - Positional arguments and anything after `--` are collected as the rest
//!   and ignored (package:args' default `allowTrailingOptions`).
//! - Parse errors print the package:args message, a blank line and the usage
//!   below on stderr and exit with code 64; `--help` prints the version line
//!   plus usage on stdout and exits 0; start failures exit 1; `--upgrade` /
//!   `--check-update` exit with the [`run_upgrade`] code (0 ok, 1 failed,
//!   2 not a packaged install).
//! - There is no `--version` flag, as in Dart (an unknown option: exit 64).
//! - `--upgrade` / `--check-update` run before any logging is set up, `--help`
//!   before both, exactly as in Dart.
//!
//! Deviations from Dart (documented where they happen):
//! - `Platform.operatingSystemVersion` (a `uname` string) is rebuilt from
//!   `/proc/sys/kernel/*` on Linux and falls back to `<os> <arch>` elsewhere;
//!   `libc`'s `uname` would need `unsafe`, which this crate forbids.
//! - The `media file not found` warning is Dart's `SyncServer.start` (the
//!   `serve` module), not the binary's.

#![forbid(unsafe_code)]
#![allow(clippy::all)]

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use starsync_core::config::{AppConfig, ConfigMap, JellyfinCredential, parse_port_flag};
use starsync_core::constants::RelayConstants;
use starsync_core::cookies::{CookiesError, YtDlpCookies};
use starsync_core::errors::ConfigException;
use starsync_core::logging::{Level, create_logger, init_logging, start_log_files_with, start_log_writer};
use starsync_core::updater::{APP_VERSION, UpgradeOptions, run_upgrade};

// ---------------------------------------------------------------------------
// Serve wiring (the one seam that tracks `crates/starsync-server/src/serve.rs`)
//
// Dart's `serve(config, events:)` reports `{'t':'ready','port':p,'stop':port}`
// or `{'t':'error','message':m}` on the events port and then runs until a
// `{'t':'stop'}` message lands; the future completes once the server is down.
// The Rust entrypoint this binary calls is expected to be (SRV-1; `serve.rs`
// was still a stub when this file was written, so the integration pass should
// adapt the import and the match below to whatever shape landed):
//
// ```ignore
// /// The `ready` / `error` events of Dart's `serve`.
// pub enum ServeEvent {
//     /// Listening; sending on `stop` shuts the server down cleanly.
//     Ready { port: u16, stop: tokio::sync::mpsc::Sender<()> },
//     /// Start failed; `serve` returns without listening.
//     Error { message: String },
// }
//
// /// Runs the server until stopped; completes once it is down. `config` is
// /// the [`AppConfig`] map plus the `ServeOptions` extras (`logDir`,
// /// `loopbackOnly`). Log records go through `starsync_core::logging`
// /// directly (console + files), not through `events`.
// pub async fn serve(
//     config: starsync_core::config::ConfigMap,
//     events: tokio::sync::mpsc::Sender<ServeEvent>,
// );
// ```
use starsync_server::serve::{ServeEvent, serve};

use tokio::sync::mpsc;

/// The `parser.usage` text of `bin/server.dart`, byte-for-byte what
/// `package:args` 2.7.0 generates for it (insertion order, title column of 20
/// plus the abbreviation column, `(defaults to ...)` lines on their own).
const USAGE: &str = r#"-p, --port              TCP port to listen on (all IPv4 interfaces).
                        (defaults to "8080")
    --secret            Shared password. Empty means an open server: anyone who can reach it can join.
                        (defaults to "")
    --name              Server name, reported by /health.
                        (defaults to "server")
    --media             Local file to serve as the starting media.
                        (defaults to "")
    --animeflow         AnimeFlow app API address for the schedule.
    --advertise-host    Host put in file-media URLs instead of the one each client dialled.
                        (defaults to "")
    --jellyfin          YAML or JSON file with a Jellyfin login (baseUrl, token, client, device, deviceId, version[, serverId]) to relay Jellyfin media to viewers without an account. The device fields must be the ones the token was issued with.
    --[no-]yt-dlp       Read web pages (YouTube, Twitter/X, ...) for "the server fetches it" with yt-dlp, downloaded on first use.
                        (defaults to on)
    --yt-dlp-dir        Writable folder for that yt-dlp (default: yt-dlp next to this binary).
                        (defaults to "")
    --yt-dlp-cookies    cookies.txt or browser-extension JSON export to log that yt-dlp in (sites that refuse guests). An account login: keep it private. Copied into --yt-dlp-dir at start.
                        (defaults to "")
    --config            YAML or JSON config file (keys as in AppConfig); overrides the other flags.
    --log-dir           Folder for the rotating log files (server-YYYY-MM-DD.log, and session-YYYY-MM-DD.log with every member's shared diagnostics merged in; kept 7 days). Default: logs next to --config, else logs next to this binary (systemd: $STATE_DIRECTORY/logs).
    --upgrade           Update this install (the whole folder, app included) to the latest release, then exit. Restart the server afterwards to run it.
    --check-update      Print whether a newer release exists, then exit.
-h, --help              Show this help."#;

/// One parsed command line (the `ArgResults` of Dart's parser), with the
/// same defaults filled in (`port` stays a string here; the binary validates
/// it with [`parse_port_flag`] while building the config, as Dart does).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedArgs {
    /// `--port` / `-p` (`'8080'`).
    port: String,
    /// `--secret` (`''`).
    secret: String,
    /// `--name` (`'server'`).
    name: String,
    /// `--media` (`''`).
    media: String,
    /// `--advertise-host` (`''`).
    anime_flow: String,
    advertise_host: String,
    /// `--jellyfin` (absent by default, unlike the flags above).
    jellyfin: Option<String>,
    /// `--[no-]yt-dlp` (on).
    yt_dlp: bool,
    /// `--yt-dlp-dir` (`''`).
    yt_dlp_dir: String,
    /// `--yt-dlp-cookies` (`''`).
    yt_dlp_cookies: String,
    /// `--config` (absent).
    config: Option<String>,
    /// `--log-dir` (absent).
    log_dir: Option<String>,
    /// `--upgrade`.
    upgrade: bool,
    /// `--check-update`.
    check_update: bool,
    /// `--help` / `-h`.
    help: bool,
}

impl Default for ParsedArgs {
    fn default() -> Self {
        Self {
            anime_flow: Default::default(),
            port: "8080".to_string(),
            secret: String::new(),
            name: "server".to_string(),
            media: String::new(),
            advertise_host: String::new(),
            jellyfin: None,
            yt_dlp: true,
            yt_dlp_dir: String::new(),
            yt_dlp_cookies: String::new(),
            config: None,
            log_dir: None,
            upgrade: false,
            check_update: false,
            help: false,
        }
    }
}

/// Options that take a value (`addOption` in Dart; the rest are flags).
fn takes_value(name: &str) -> bool {
    matches!(
        name,
        "port"
            | "secret"
            | "name"
            | "media"
            | "animeflow"
            | "advertise-host"
            | "jellyfin"
            | "yt-dlp-dir"
            | "yt-dlp-cookies"
            | "config"
            | "log-dir"
    )
}

/// A flag that supports `--no-<name>` (only `yt-dlp` is negatable).
fn negatable(name: &str) -> bool {
    name == "yt-dlp"
}

/// Every known option name.
fn known(name: &str) -> bool {
    takes_value(name) || matches!(name, "yt-dlp" | "upgrade" | "check-update" | "help")
}

/// The one-letter abbreviations (`-p`, `-h`).
fn abbreviation(c: char) -> Option<&'static str> {
    match c {
        'p' => Some("port"),
        'h' => Some("help"),
        _ => None,
    }
}

fn is_option_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

fn set_value(parsed: &mut ParsedArgs, name: &str, value: &str) {
    match name {
        "port" => parsed.port = value.to_string(),
        "secret" => parsed.secret = value.to_string(),
        "name" => parsed.name = value.to_string(),
        "media" => parsed.media = value.to_string(),
        "animeflow" => parsed.anime_flow = value.to_string(),
        "advertise-host" => parsed.advertise_host = value.to_string(),
        "jellyfin" => parsed.jellyfin = Some(value.to_string()),
        "yt-dlp-dir" => parsed.yt_dlp_dir = value.to_string(),
        "yt-dlp-cookies" => parsed.yt_dlp_cookies = value.to_string(),
        "config" => parsed.config = Some(value.to_string()),
        "log-dir" => parsed.log_dir = Some(value.to_string()),
        _ => unreachable!("set_value on non-option {name}"),
    }
}

fn set_flag(parsed: &mut ParsedArgs, name: &str, value: bool) {
    match name {
        "yt-dlp" => parsed.yt_dlp = value,
        "upgrade" => parsed.upgrade = value,
        "check-update" => parsed.check_update = value,
        "help" => parsed.help = value,
        _ => unreachable!("set_flag on non-flag {name}"),
    }
}

/// Parses `args` like Dart's `parser.parse(args)` for this grammar
/// (package:args 2.7.0, default `allowTrailingOptions`): returns the message
/// of the `ArgParserException` on error. Unrecognized arguments that are not
/// option-like, and everything after `--`, are the rest — and the rest is
/// ignored, so they never error.
fn parse_args(args: &[String]) -> Result<ParsedArgs, String> {
    let mut parsed = ParsedArgs::default();
    let mut queue: VecDeque<&str> = args.iter().map(String::as_str).collect();
    while let Some(current) = queue.front().copied() {
        if current == "--" {
            // The argument terminator: the rest is ignored.
            queue.pop_front();
            break;
        }
        if try_solo_option(&mut queue, &mut parsed)? {
            continue;
        }
        if try_abbreviation(&mut queue, &mut parsed)? {
            continue;
        }
        if try_long_option(&mut queue, &mut parsed)? {
            continue;
        }
        // Neither option nor `--`: rest (package:args keeps parsing options
        // after positional arguments unless told otherwise, and this binary
        // ignores the rest).
        queue.pop_front();
    }
    Ok(parsed)
}

/// `-x` with a single letter/digit: a flag is set, an option reads the next
/// argument as its value.
fn try_solo_option(queue: &mut VecDeque<&str>, parsed: &mut ParsedArgs) -> Result<bool, String> {
    let Some(current) = queue.front().copied() else {
        return Ok(false);
    };
    let mut chars = current.chars();
    let Some('-') = chars.next() else {
        return Ok(false);
    };
    let Some(letter) = chars.next() else {
        return Ok(false);
    };
    if chars.next().is_some() || !letter.is_ascii_alphanumeric() {
        return Ok(false);
    }
    let Some(name) = abbreviation(letter) else {
        return Err(format!("Could not find an option or flag \"-{letter}\"."));
    };
    queue.pop_front();
    if takes_value(name) {
        // Dart: `Missing argument for "-p".`
        let Some(value) = queue.pop_front() else {
            return Err(format!("Missing argument for \"-{letter}\"."));
        };
        set_value(parsed, name, value);
    } else {
        set_flag(parsed, name, true);
    }
    Ok(true)
}

/// `-hph`, `-p9000`, `-p9000x`: a series of collapsed abbreviations, or one
/// option with its value attached (`-{letter}{rest}` for a non-flag).
fn try_abbreviation(queue: &mut VecDeque<&str>, parsed: &mut ParsedArgs) -> Result<bool, String> {
    let Some(current) = queue.front().copied() else {
        return Ok(false);
    };
    let chars: Vec<char> = current.chars().collect();
    if chars.len() < 2 || chars[0] != '-' {
        return Ok(false);
    }
    // Letters/digits first, then the unparsed rest of the argument.
    let mut index = 1;
    while index < chars.len() && chars[index].is_ascii_alphanumeric() {
        index += 1;
    }
    if index == 1 {
        return Ok(false);
    }
    let letters: String = chars[1..index].iter().collect();
    let rest: String = chars[index..].iter().collect();
    if rest.contains('\n') || rest.contains('\r') {
        return Ok(false);
    }
    let first = letters.chars().next().expect("at least one letter above");
    let Some(name) = abbreviation(first) else {
        return Err(format!(
            "Could not find an option with short name \"-{first}\"."
        ));
    };
    if takes_value(name) {
        // Everything after the first letter is the value (`-p9000`).
        let value = format!("{}{}", &letters[1..], rest);
        set_value(parsed, name, &value);
    } else {
        // A flag cannot take a value; every other letter must be a flag.
        if !rest.is_empty() {
            return Err(format!(
                "Option \"-{first}\" is a flag and cannot handle value \"{}{rest}\".",
                &letters[1..]
            ));
        }
        for letter in letters.chars() {
            let Some(name) = abbreviation(letter) else {
                return Err(format!(
                    "Could not find an option with short name \"-{letter}\"."
                ));
            };
            if takes_value(name) {
                return Err(format!(
                    "Option \"-{letter}\" must be a flag to be in a collapsed \"-\"."
                ));
            }
            set_flag(parsed, name, true);
        }
    }
    queue.pop_front();
    Ok(true)
}

/// `--name value` / `--name=value` / `--flag`, including `--no-<flag>`
/// negation. The name may only hold letters, digits, `-` and `_`; anything
/// else (`-x`, a lone `-`) is not option-shaped and becomes rest.
fn try_long_option(queue: &mut VecDeque<&str>, parsed: &mut ParsedArgs) -> Result<bool, String> {
    let Some(current) = queue.front().copied() else {
        return Ok(false);
    };
    if !current.starts_with("--") {
        return Ok(false);
    }
    let body = &current[2..];
    let (name, value) = match body.find('=') {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    };
    if !name.chars().all(is_option_char) {
        return Ok(false);
    }
    if let Some(value) = value {
        if value.contains('\n') || value.contains('\r') {
            return Ok(false);
        }
    }
    if known(name) {
        queue.pop_front();
        if !takes_value(name) {
            if value.is_some() {
                return Err(format!(
                    "Flag option \"--{name}\" should not be given a value."
                ));
            }
            set_flag(parsed, name, true);
        } else if let Some(value) = value {
            set_value(parsed, name, value);
        } else {
            let Some(value) = queue.pop_front() else {
                return Err(format!("Missing argument for \"--{name}\"."));
            };
            set_value(parsed, name, value);
        }
    } else if let Some(positive) = name.strip_prefix("no-") {
        let Some(flag) = known(positive).then_some(positive) else {
            return Err(format!("Could not find an option named \"--{name}\"."));
        };
        queue.pop_front();
        if takes_value(flag) {
            return Err(format!("Cannot negate non-flag option \"--{name}\"."));
        }
        if !negatable(flag) {
            return Err(format!("Cannot negate option \"--{name}\"."));
        }
        set_flag(parsed, flag, false);
    } else {
        return Err(format!("Could not find an option named \"--{name}\"."));
    }
    Ok(true)
}

/// Builds the config from the parsed flags: `--config` replaces them
/// entirely (`AppConfig.loadFile`), the flags fill in their fields with the
/// Dart constructor defaults otherwise, and `--jellyfin` merges the
/// credential file into either. `hostKey` stays empty: a dedicated server
/// has no host.
fn build_config(parsed: &ParsedArgs) -> Result<AppConfig, ConfigException> {
    let mut config = match &parsed.config {
        Some(path) => AppConfig::load_file(path)?,
        None => {
            let port = parse_port_flag(&parsed.port)?;
            AppConfig {
                port,
                secret: parsed.secret.clone(),
                name: parsed.name.clone(),
                media_path: parsed.media.clone(),
                anime_flow: parsed.anime_flow.clone(),
                advertise_host: parsed.advertise_host.clone(),
                yt_dlp: parsed.yt_dlp,
                yt_dlp_dir: parsed.yt_dlp_dir.clone(),
                yt_dlp_cookies: parsed.yt_dlp_cookies.clone(),
                ..AppConfig::defaults()
            }
        }
    };
    if let Some(path) = &parsed.jellyfin {
        config.jellyfin = Some(JellyfinCredential::load_file(path)?);
    }
    Ok(config)
}

/// Where the rotating log files go: `--log-dir`, else `logs` next to
/// `--config`, else [`server_data_dir`].
fn resolve_log_dir(parsed: &ParsedArgs) -> String {
    if let Some(dir) = &parsed.log_dir {
        return dir.clone();
    }
    if let Some(path) = &parsed.config {
        // Dart: File(path).absolute.parent.path + separator + 'logs' (the
        // absolute form, symlinks not resolved; the file need not exist).
        let absolute = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
        let parent = absolute.parent().unwrap_or(absolute.as_path());
        return parent.join("logs").to_string_lossy().into_owned();
    }
    server_data_dir("logs")
}

/// A writable folder [name] for the dedicated server's own files:
/// `$STATE_DIRECTORY/<name>` (systemd), else next to the binary if writable,
/// else `~/.cache/watch-together/<name>`.
fn server_data_dir(name: &str) -> String {
    let state = std::env::var("STATE_DIRECTORY").unwrap_or_default();
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    server_data_dir_from(&state, exe_dir.as_deref(), &home, name)
}

/// [`server_data_dir`] with the environment read out (for tests).
fn server_data_dir_from(state_dir: &str, exe_dir: Option<&Path>, home: &str, name: &str) -> String {
    // systemd puts a colon-separated list there; the first entry wins.
    let state = state_dir.split(':').next().unwrap_or("");
    if !state.is_empty() {
        return Path::new(state).join(name).to_string_lossy().into_owned();
    }
    // Next to the binary when that folder is writable (probed with a
    // `.writable` file, as in Dart). Dart skips the probe while running under
    // `dart run` — the "binary" would be the SDK's VM; a compiled Rust binary
    // is always the real one, so there is no launcher to detect.
    if let Some(dir) = exe_dir.map(|dir| dir.join(name)) {
        if fs::create_dir_all(&dir).is_ok() {
            let probe = dir.join(".writable");
            if fs::write(&probe, "").is_ok() && fs::remove_file(&probe).is_ok() {
                return dir.to_string_lossy().into_owned();
            }
        }
    }
    Path::new(home)
        .join(".cache")
        .join("watch-together")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// The server's own yt-dlp folder: `--yt-dlp-dir`, else [`server_data_dir`].
fn server_yt_dlp_dir(configured: &str) -> String {
    if configured.is_empty() {
        server_data_dir("yt-dlp")
    } else {
        configured.to_string()
    }
}

/// The private cookie copy in the server's yt-dlp folder: converted from
/// `--yt-dlp-cookies`, or removed when none is given (so dropping the flag
/// logs yt-dlp out). A bad file is a [`ConfigException`] with the same
/// message shapes Dart produces.
fn set_up_cookies(config: &AppConfig) -> Result<(), ConfigException> {
    if !config.yt_dlp {
        return Ok(());
    }
    let cookies = YtDlpCookies::new(server_yt_dlp_dir(&config.yt_dlp_dir));
    if config.yt_dlp_cookies.is_empty() {
        return cookies.remove().map_err(|error| {
            ConfigException::new(format!(
                "--yt-dlp-cookies: {error} ({})",
                cookies.file_path().display()
            ))
        });
    }
    let kept = cookies
        .import(Path::new(&config.yt_dlp_cookies), None)
        .map_err(|error| match error {
            // Dart's FileSystemException shape: message and path.
            CookiesError::Io(error) => ConfigException::new(format!(
                "--yt-dlp-cookies: {error} ({})",
                config.yt_dlp_cookies
            )),
            // Dart's FormatException shape (no parens, no values echoed).
            error => ConfigException::new(format!(
                "--yt-dlp-cookies {}: {error}",
                config.yt_dlp_cookies
            )),
        })?;
    println!(
        "yt-dlp cookies: {} for {}",
        kept.count,
        kept.sites.join(", ")
    );
    Ok(())
}

/// Dart `Platform.operatingSystemVersion`: the `uname` string on Linux
/// (`Linux <release> <version>`; verified against the Dart SDK), the same
/// `uname` fields on other systems. The standard library has no `uname` and
/// `libc`'s would need `unsafe`, so Linux reads the same values from `/proc`
/// and other systems fall back to `<os> <arch>`.
#[cfg(target_os = "linux")]
fn operating_system_version() -> String {
    let read = |path: &str| {
        fs::read_to_string(path)
            .ok()
            .map(|text| text.trim().to_string())
    };
    match (
        read("/proc/sys/kernel/ostype"),
        read("/proc/sys/kernel/osrelease"),
        read("/proc/sys/kernel/version"),
    ) {
        (Some(sysname), Some(release), Some(version)) => format!("{sysname} {release} {version}"),
        _ => format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
    }
}

/// [`operating_system_version`] off Linux.
#[cfg(not(target_os = "linux"))]
fn operating_system_version() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Runs `serve` and returns the process exit code: it reports `ready` or
/// `error` on the events channel (log records among the events are not part
/// of the expected API; see the seam comment above), the binary prints
/// `READY port=... name=...`, hooks SIGINT/SIGTERM to the server's stop
/// handle and waits for the server to be down.
async fn serve_until_stopped(config_map: ConfigMap, name: &str) -> i32 {
    let (events_tx, mut events_rx) = mpsc::channel(16);
    let mut serve_task = std::pin::pin!(serve(config_map, events_tx));
    let mut code = 0;
    let mut stop = None;
    while let Some(event) = events_rx.recv().await {
        match event {
            ServeEvent::Error { message } => {
                eprintln!("server failed to start: {message}");
                create_logger("server").severe(format!("failed to start: {message}"));
                code = 1;
                break;
            }
            ServeEvent::Log(_) => {}
            ServeEvent::Ready {
                port,
                stop: stop_tx,
            } => {
                println!("READY port={port} name={name}");
                stop = Some(stop_tx);
                break;
            }
        }
    }
    if let Some(stop) = stop {
        // Dart watches SIGINT (and SIGTERM off Windows) only from here on: a
        // signal before `ready` keeps the default handling.
        tokio::select! {
            _ = wait_for_stop_signal() => {
                let _ = stop.send(()).await;
            }
            _ = &mut serve_task => {}
        }
    }
    serve_task.await;
    code
}

/// Waits for Ctrl+C (SIGINT) or SIGTERM. Windows has no SIGTERM; Dart only
/// watches SIGINT there either.
#[cfg(unix)]
async fn wait_for_stop_signal() {
    let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    else {
        let _ = tokio::signal::ctrl_c().await;
        return;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

/// [`wait_for_stop_signal`] on Windows.
#[cfg(windows)]
async fn wait_for_stop_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

/// Dart `main`: parse, help, upgrade, set logging and files up, config,
/// cookies, warnings, serve. Returns the process exit code.
async fn run(args: &[String]) -> i32 {
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}\n\n{USAGE}");
            return 64;
        }
    };
    if parsed.help {
        println!(
            "starsync-server {APP_VERSION} (proto {})\n\n{USAGE}",
            RelayConstants::PROTO_VERSION
        );
        return 0;
    }
    if parsed.upgrade || parsed.check_update {
        // `--upgrade` wins when both are given (Dart: checkOnly = !upgrade).
        return run_upgrade(UpgradeOptions::server(!parsed.upgrade)).await;
    }

    init_logging(Level::Info, true);
    let files = start_log_files_with(&resolve_log_dir(&parsed), "server");
    if let Some(files) = &files {
        println!("logs: {}", files.dir);
    }
    let _log_writer = start_log_writer();
    create_logger("server").info(format!(
        "starsync-server {APP_VERSION} (proto {}) on {} {}, pid {}",
        RelayConstants::PROTO_VERSION,
        std::env::consts::OS,
        operating_system_version(),
        std::process::id()
    ));

    let config = match build_config(&parsed) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("{}", error.message);
            return 64;
        }
    };
    if let Err(error) = set_up_cookies(&config) {
        eprintln!("{}", error.message);
        return 64;
    }
    if config.secret.is_empty() {
        eprintln!(
            "WARNING: no --secret set: this is an open server, anyone who can reach port {} can join.",
            config.port
        );
    }

    // The session log (every member's diagnostics and the server's records
    // merged) goes next to the server's own files.
    let mut config_map = config.to_map();
    if let Some(files) = &files {
        config_map.insert("logDir".to_string(), Value::String(files.dir.clone()));
    }
    serve_until_stopped(config_map, &config.name).await
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let code = run(&args).await;
    if code != 0 {
        std::process::exit(code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> ParsedArgs {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        parse_args(&owned).expect("parses")
    }

    fn parse_error(args: &[&str]) -> String {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        parse_args(&owned).expect_err("errors")
    }

    // ------------------------------------------------------------- parsing

    #[test]
    fn defaults_match_dart() {
        assert_eq!(
            parse(&[]),
            ParsedArgs {
                anime_flow: Default::default(),
                port: "8080".to_string(),
                secret: String::new(),
                name: "server".to_string(),
                media: String::new(),
                advertise_host: String::new(),
                jellyfin: None,
                yt_dlp: true,
                yt_dlp_dir: String::new(),
                yt_dlp_cookies: String::new(),
                config: None,
                log_dir: None,
                upgrade: false,
                check_update: false,
                help: false,
            }
        );
    }

    #[test]
    fn values_are_read_in_every_dart_form() {
        for args in [
            vec!["--port", "9000"],
            vec!["--port=9000"],
            vec!["-p", "9000"],
            vec!["-p9000"],
        ] {
            assert_eq!(parse(&args).port, "9000", "args: {args:?}");
        }
        // After a non-flag abbreviation letter, everything up to the first
        // non-letter/digit is the value (package:args quirk).
        assert_eq!(parse(&["-p9000x"]).port, "9000x");
        assert_eq!(parse(&["-p=9000"]).port, "=9000");

        let parsed = parse(&[
            "--secret",
            "pw",
            "--name",
            "mine",
            "--media",
            "/m.mkv",
            "--advertise-host",
            "1.2.3.4",
            "--yt-dlp-dir",
            "/yt",
            "--yt-dlp-cookies",
            "/ck",
            "--config",
            "cfg.yaml",
            "--log-dir",
            "/ld",
            "--jellyfin",
            "jf.yaml",
        ]);
        assert_eq!(parsed.secret, "pw");
        assert_eq!(parsed.name, "mine");
        assert_eq!(parsed.media, "/m.mkv");
        assert_eq!(parsed.advertise_host, "1.2.3.4");
        assert_eq!(parsed.yt_dlp_dir, "/yt");
        assert_eq!(parsed.yt_dlp_cookies, "/ck");
        assert_eq!(parsed.config.as_deref(), Some("cfg.yaml"));
        assert_eq!(parsed.log_dir.as_deref(), Some("/ld"));
        assert_eq!(parsed.jellyfin.as_deref(), Some("jf.yaml"));

        // `--name=` sets the empty string, not the default.
        assert_eq!(parse(&["--name="]).name, "");
    }

    #[test]
    fn flags_and_negation_and_last_wins() {
        assert!(parse(&["--yt-dlp"]).yt_dlp);
        assert!(!parse(&["--no-yt-dlp"]).yt_dlp);
        assert!(!parse(&["--yt-dlp", "--no-yt-dlp"]).yt_dlp);
        assert!(parse(&["--no-yt-dlp", "--yt-dlp"]).yt_dlp);
        assert!(parse(&["--upgrade"]).upgrade);
        assert!(parse(&["--check-update"]).check_update);
        assert!(parse(&["--help"]).help);
        assert!(parse(&["-h"]).help);
        // A value-looking argument after a flag is just the next argument.
        assert!(!parse(&["--upgrade", "--no-yt-dlp"]).help);
    }

    #[test]
    fn rest_arguments_are_ignored_like_package_args_rest() {
        // Positional arguments are rest; options keep parsing after them.
        let parsed = parse(&["stray", "--port", "1"]);
        assert_eq!(parsed.port, "1");
        // The terminator stops option parsing for good.
        assert_eq!(parse(&["--", "--port", "5"]).port, "8080");
        assert_eq!(parse(&["--"]).port, "8080");
        // Not option-shaped: rest. `---` is an option with the name "-".
        assert_eq!(parse(&["-"]).port, "8080");
        assert_eq!(parse(&["--port", "-1"]).port, "-1");
    }

    #[test]
    fn errors_match_dart_messages() {
        assert_eq!(
            parse_error(&["--foo"]),
            "Could not find an option named \"--foo\"."
        );
        assert_eq!(parse_error(&["--port"]), "Missing argument for \"--port\".");
        assert_eq!(parse_error(&["-p"]), "Missing argument for \"-p\".");
        assert_eq!(
            parse_error(&["--config"]),
            "Missing argument for \"--config\"."
        );
        assert_eq!(
            parse_error(&["-x"]),
            "Could not find an option or flag \"-x\"."
        );
        assert_eq!(
            parse_error(&["--no-upgrade"]),
            "Cannot negate option \"--no-upgrade\"."
        );
        assert_eq!(
            parse_error(&["--no-port"]),
            "Cannot negate non-flag option \"--no-port\"."
        );
        assert_eq!(
            parse_error(&["--yt-dlp=true"]),
            "Flag option \"--yt-dlp\" should not be given a value."
        );
        assert_eq!(
            parse_error(&["--upgrade=1"]),
            "Flag option \"--upgrade\" should not be given a value."
        );
        assert_eq!(
            parse_error(&["-hx"]),
            "Could not find an option with short name \"-x\"."
        );
        assert_eq!(
            parse_error(&["-h=x"]),
            "Option \"-h\" is a flag and cannot handle value \"=x\"."
        );
        assert_eq!(
            parse_error(&["---"]),
            "Could not find an option named \"---\"."
        );
        assert_eq!(
            parse_error(&["--=x"]),
            "Could not find an option named \"--\"."
        );
        assert_eq!(
            parse_error(&["--no-foo"]),
            "Could not find an option named \"--no-foo\"."
        );
    }

    #[test]
    fn usage_is_the_package_args_text() {
        for needle in [
            "-p, --port              TCP port to listen on (all IPv4 interfaces).",
            "                        (defaults to \"8080\")",
            "    --advertise-host    Host put in file-media URLs",
            "    --[no-]yt-dlp       Read web pages",
            "                        (defaults to on)",
            "-h, --help              Show this help.",
            "systemd: $STATE_DIRECTORY/logs",
        ] {
            assert!(USAGE.contains(needle), "missing: {needle}");
        }
        assert!(!USAGE.contains("--version"));
    }

    // -------------------------------------------------------------- config

    #[test]
    fn build_config_from_flags_maps_every_field() {
        let parsed = parse(&[
            "-p",
            "9000",
            "--secret",
            "pw",
            "--name",
            "mine",
            "--media",
            "/m.mkv",
            "--advertise-host",
            "1.2.3.4",
            "--no-yt-dlp",
            "--yt-dlp-dir",
            "/yt",
            "--yt-dlp-cookies",
            "/ck",
        ]);
        let config = build_config(&parsed).expect("valid");
        assert_eq!(
            config,
            AppConfig {
                anime_flow: Default::default(),
                port: 9000,
                secret: "pw".to_string(),
                name: "mine".to_string(),
                media_path: "/m.mkv".to_string(),
                advertise_host: "1.2.3.4".to_string(),
                // A dedicated server has no host and stays on INFO.
                host_key: String::new(),
                log_level: "INFO".to_string(),
                jellyfin: None,
                yt_dlp: false,
                yt_dlp_dir: "/yt".to_string(),
                yt_dlp_cookies: "/ck".to_string(),
            }
        );
    }

    #[test]
    fn build_config_rejects_a_bad_port_with_the_dart_message() {
        for port in ["-1", "65536", "abc", "", "80.5"] {
            let parsed = parse(&["--port", port]);
            let error = build_config(&parsed).expect_err("bad port");
            assert_eq!(error.message, format!("bad --port: {port}"));
        }
        assert_eq!(build_config(&parse(&["-p", "0"])).unwrap().port, 0);
        assert_eq!(build_config(&parse(&["-p", "65535"])).unwrap().port, 65535);
    }

    #[test]
    fn config_file_replaces_the_flags_and_log_dir_still_applies() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cfg.yaml");
        std::fs::write(
            &path,
            "port: 9100\nsecret: from-file\nname: filed\nytDlp: false\n",
        )
        .expect("write");
        let parsed = parse(&[
            "--port",
            "9999",
            "--secret",
            "from-flags",
            "--config",
            path.to_str().expect("utf8 tempdir path"),
        ]);
        let config = build_config(&parsed).expect("valid");
        assert_eq!(config.port, 9100, "the config file replaces the flags");
        assert_eq!(config.secret, "from-file");
        assert_eq!(config.name, "filed");
        assert!(!config.yt_dlp);

        // Dart resolves the log dir from the config path when --log-dir is
        // absent: logs next to the file.
        assert_eq!(parsed.log_dir, None);
        assert_eq!(
            resolve_log_dir(&parsed),
            dir.path().join("logs").to_string_lossy()
        );
    }

    #[test]
    fn jellyfin_flag_merges_the_credential() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jf.json");
        std::fs::write(
            &path,
            r#"{"baseUrl":"http://jf:8096","token":"t","client":"c","device":"d","deviceId":"i","version":"v"}"#,
        )
        .expect("write");
        let parsed = parse(&[
            "-p",
            "9101",
            "--secret",
            "pw",
            "--jellyfin",
            path.to_str().expect("utf8 tempdir path"),
        ]);
        let config = build_config(&parsed).expect("valid");
        assert_eq!(config.port, 9101);
        assert_eq!(config.secret, "pw");
        let credential = config.jellyfin.expect("loaded");
        assert_eq!(credential.base_url, "http://jf:8096");
        assert_eq!(credential.server_id, "");
    }

    #[test]
    fn missing_files_report_the_dart_messages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("nope.yaml");
        let parsed = parse(&["--config", missing.to_str().expect("utf8")]);
        assert_eq!(
            build_config(&parsed).expect_err("missing").message,
            format!("config file not found: {}", missing.display())
        );
        let parsed = parse(&["--jellyfin", missing.to_str().expect("utf8")]);
        assert_eq!(
            build_config(&parsed).expect_err("missing").message,
            format!("config file not found: {}", missing.display())
        );
    }

    // ---------------------------------------------------------- log folder

    #[test]
    fn log_dir_flag_wins_over_everything() {
        let parsed = parse(&[
            "--config",
            "/etc/starsync/cfg.yaml",
            "--log-dir",
            "/var/logs",
        ]);
        assert_eq!(resolve_log_dir(&parsed), "/var/logs");
    }

    #[test]
    fn log_dir_defaults_to_logs_next_to_the_config_file() {
        let parsed = parse(&["--config", "/etc/starsync/cfg.yaml"]);
        assert_eq!(resolve_log_dir(&parsed), "/etc/starsync/logs");
    }

    // ------------------------------------------------------- data folders

    #[test]
    fn state_directory_wins_and_uses_its_first_entry() {
        assert_eq!(
            server_data_dir_from("/srv/starsync", None, "/home/u", "logs"),
            "/srv/starsync/logs"
        );
        assert_eq!(
            server_data_dir_from("/srv/one:/srv/two", None, "/home/u", "yt-dlp"),
            "/srv/one/yt-dlp"
        );
        // An empty STATE_DIRECTORY (or a bare separator) is not a folder.
        assert_eq!(
            server_data_dir_from("", None, "/home/u", "logs"),
            "/home/u/.cache/watch-together/logs"
        );
        assert_eq!(
            server_data_dir_from(":", None, "/home/u", "logs"),
            "/home/u/.cache/watch-together/logs"
        );
    }

    #[test]
    fn next_to_the_binary_when_writable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = server_data_dir_from("", Some(dir.path()), "/home/u", "logs");
        assert_eq!(data_dir, dir.path().join("logs").to_string_lossy());
        // The probe file is removed again.
        assert!(dir.path().join("logs").is_dir());
        assert!(!dir.path().join("logs").join(".writable").exists());
    }

    #[test]
    fn cache_fallback_when_nothing_else_is_writable() {
        let dir = tempfile::tempdir().expect("tempdir");
        // The exe "folder" is a regular file: creating a folder under it
        // fails, so the cache path wins.
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, "").expect("write");
        assert_eq!(
            server_data_dir_from("", Some(&file), "/home/u", "yt-dlp"),
            "/home/u/.cache/watch-together/yt-dlp"
        );
        // No HOME at all falls back to '.' (Dart concatenates literally).
        assert_eq!(
            server_data_dir_from("", None, ".", "logs"),
            "./.cache/watch-together/logs"
        );
    }

    #[test]
    fn yt_dlp_dir_prefers_the_configured_folder() {
        assert_eq!(server_yt_dlp_dir("/srv/yt"), "/srv/yt");
        assert_eq!(
            server_yt_dlp_dir(""),
            server_data_dir("yt-dlp"),
            "empty means the server data folder"
        );
    }

    // -------------------------------------------------------------- cookies

    #[test]
    fn cookies_are_imported_into_the_private_copy_and_removed_without_a_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("export.json");
        std::fs::write(
            &source,
            r#"[{"domain":"www.youtube.com","name":"PREF","value":"a=b","path":"/","session":true}]"#,
        )
        .expect("write");
        let yt_dir = dir.path().join("yt-dlp");
        let config = AppConfig {
            yt_dlp_dir: yt_dir.to_string_lossy().into_owned(),
            yt_dlp_cookies: source.to_string_lossy().into_owned(),
            ..AppConfig::defaults()
        };
        set_up_cookies(&config).expect("imported");
        assert!(yt_dir.join("cookies.txt").exists(), "private copy written");

        // Dropping the flag logs yt-dlp out.
        let config = AppConfig {
            yt_dlp_dir: yt_dir.to_string_lossy().into_owned(),
            ..AppConfig::defaults()
        };
        set_up_cookies(&config).expect("removed");
        assert!(!yt_dir.join("cookies.txt").exists());
    }

    #[test]
    fn cookie_errors_carry_the_dart_message_shapes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let yt_dir = dir.path().join("yt-dlp");
        let cookies = |source: String| AppConfig {
            yt_dlp_dir: yt_dir.to_string_lossy().into_owned(),
            yt_dlp_cookies: source,
            ..AppConfig::defaults()
        };

        // Unreadable source: Dart's FileSystemException shape (the io
        // message, then the source path in parens).
        let missing = dir.path().join("nope.txt");
        let error = set_up_cookies(&cookies(missing.to_string_lossy().into_owned()))
            .expect_err("missing file");
        assert!(
            error.message.starts_with("--yt-dlp-cookies: "),
            "unexpected: {}",
            error.message
        );
        assert!(
            error.message.ends_with(&format!("({})", missing.display())),
            "unexpected: {}",
            error.message
        );

        // Unparsable source: Dart's FormatException shape (no parens).
        let bad = dir.path().join("bad.txt");
        std::fs::write(&bad, "not cookies at all\n").expect("write");
        let error =
            set_up_cookies(&cookies(bad.to_string_lossy().into_owned())).expect_err("bad file");
        assert_eq!(
            error.message,
            format!(
                "--yt-dlp-cookies {}: no cookies found (expected a cookies.txt or a JSON export)",
                bad.display()
            )
        );

        // yt-dlp off: no cookie work at all, so even a bad file is fine.
        let off = AppConfig {
            yt_dlp: false,
            yt_dlp_cookies: "/nope".to_string(),
            ..AppConfig::defaults()
        };
        set_up_cookies(&off).expect("skipped");
    }
}
