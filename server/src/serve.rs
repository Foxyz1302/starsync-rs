// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/serve.rs
//! The one server entrypoint (port of `packages/server/lib/src/serve.dart`):
//! the dedicated binary and the desktop app's hosting runner both start a
//! [`SyncServer`] through [`serve`] / [`serve_with_options`].
//!
//! Dart's isolate ports (`SendPort` / `ReceivePort`) map onto tokio channels:
//!
//! - [`ServeEvent`] is what `events` receives: [`ServeEvent::Ready`] (the
//!   bound port and the control handle in `stop`), [`ServeEvent::Error`]
//!   (start failed) and [`ServeEvent::Log`] (records from the process-wide
//!   logger while the server runs).
//! - [`ServeControl`] mirrors Dart's control `SendPort`: `stop` (also as
//!   `send(())`, the dedicated binary's stop signal), `set_file`, `share`
//!   and `unshare`, answering in the same shape the Dart serve loop sends
//!   back (`{'ok': ...}` on the wire in Dart).
//!
//! [`serve`] starts the server task as soon as it is called and returns the
//! future that completes when it is down (the dedicated binary pins that
//! future while it waits for `Ready` on the events channel). The async
//! [`serve_optional`] / [`serve_with_options`] forms start when awaited and
//! keep Dart's "without events a start failure throws": they return
//! [`ServeError`], whereas with an event channel the failure is reported as
//! [`ServeEvent::Error`] and the future resolves `Ok(())`.
//!
//! Port of `packages/server/lib/src/serve.dart`.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use serde_json::{Map, Value};
use starsync_core::config::{AppConfig, ConfigMap, JellyfinCredential, ServeOptions};
use starsync_core::logging::{LogRecord, LogSubscription, Logger};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::sync_server::{SyncServer, SyncServerOptions};

/// The file `set_file` made the hosted one (`{'ok': true, 'name', 'size'}`
/// in Dart), or the session's current hosted file info.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerFile {
    pub name: String,
    pub size: i64,
}

/// One forwarded log record (`{'t': 'log', ...}` in Dart): level and logger
/// names are the uppercase Dart names (`INFO`, `server_hub`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeLog {
    pub level: String,
    pub logger: String,
    pub message: String,
    pub error: Option<String>,
    pub stack: Option<String>,
}

impl ServeLog {
    /// The line the desktop runner logs for this record (Dart
    /// `ServerIsolate`'s `onLog` formatting):
    /// `LEVEL logger: message[ (error)][\nstack]`.
    #[must_use]
    pub fn line(&self) -> String {
        let mut out = format!("{} {}: {}", self.level, self.logger, self.message);
        if let Some(error) = &self.error {
            out.push_str(&format!(" ({error})"));
        }
        if let Some(stack) = &self.stack {
            out.push('\n');
            out.push_str(stack);
        }
        out
    }
}

/// An event sent to the `events` channel of [`serve`].
#[derive(Debug, Clone)]
pub enum ServeEvent {
    /// The server is listening: `port` is the bound port, `stop` is the
    /// control handle (Dart's `{'t': 'ready', 'port': p, 'stop': port}`).
    Ready { port: u16, stop: ServeControl },
    /// The server failed to start (`{'t': 'error', 'message': m}`); `serve`
    /// returns right after this.
    Error { message: String },
    /// A record from the process-wide logger (`{'t': 'log', ...}`).
    Log(ServeLog),
}

impl ServeEvent {
    /// The record, when this is [`ServeEvent::Log`].
    #[must_use]
    pub fn log(&self) -> Option<&ServeLog> {
        match self {
            ServeEvent::Log(log) => Some(log),
            ServeEvent::Ready { .. } | ServeEvent::Error { .. } => None,
        }
    }
}

/// A start failure surfaced by [`serve_optional`] / [`serve_with_options`]
/// when no event channel was given (Dart's rethrown `e`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeError {
    pub message: String,
}

impl ServeError {
    pub fn new(message: impl Into<String>) -> ServeError {
        ServeError {
            message: message.into(),
        }
    }
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ServeError {}

/// What the running server's control loop accepts. Replies travel through
/// the one-shot sender each command carries, like the `reply` `SendPort` of
/// Dart's control messages.
enum ServeCommand {
    Stop,
    QueueSimultaneous(bool),
    SetFile {
        path: String,
        reply: oneshot::Sender<Option<ServerFile>>,
    },
    Share {
        port: u16,
        secret: String,
        jellyfin: Option<Vec<JellyfinCredential>>,
        reply: oneshot::Sender<Result<u16, String>>,
    },
    Unshare {
        reply: oneshot::Sender<()>,
    },
}

/// The control handle in [`ServeEvent::Ready`] (Dart's `stop` `SendPort`,
/// which carries every control message). Cloneable: every clone talks to the
/// same server.
#[derive(Clone)]
pub struct ServeControl {
    commands: mpsc::UnboundedSender<ServeCommand>,
}

impl fmt::Debug for ServeControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ServeControl")
    }
}

impl ServeControl {
    /// Asks the server to close its sockets and stop (`{'t': 'stop'}`); the
    /// future that drives the server completes once it is down. Sending to a
    /// server that already stopped is a no-op.
    pub fn stop(&self) {
        let _ = self.commands.send(ServeCommand::Stop);
    }

    /// Dart's `stop.send({'t': 'stop'})`, for the dedicated binary: waits
    /// nothing and reports whether the stop signal was accepted. Equivalent
    /// to [`ServeControl::stop`].
    pub fn send(&self, _signal: ()) -> std::future::Ready<Result<(), ()>> {
        self.stop();
        std::future::ready(Ok(()))
    }

    pub fn set_queue_simultaneous(&self, on: bool) {
        let _ = self.commands.send(ServeCommand::QueueSimultaneous(on));
    }

    /// Makes `path` the hosted file (`{'t': 'file', ...}`) and answers its
    /// name and size, or `None` when the file is missing / the server is
    /// gone (`{'ok': false}` in Dart). The caller follows with a `swap`
    /// carrying that name and size to put it up.
    pub async fn set_file(&self, path: impl Into<String>) -> Option<ServerFile> {
        let (reply, answered) = oneshot::channel();
        if self
            .commands
            .send(ServeCommand::SetFile {
                path: path.into(),
                reply,
            })
            .is_err()
        {
            return None;
        }
        answered.await.ok().flatten()
    }

    /// Opens the running server to the network on `port` (0: a free one)
    /// with the password `secret` (`""`: open) and the Jellyfin logins
    /// `jellyfin` (`None` keeps the current ones). Answers the bound port or
    /// the server's error message (`{'ok': true, 'port': p}` /
    /// `{'ok': false, 'message': m}`). On a closed server the error is Dart's
    /// `StateError` string `"Bad state: the server is not running"`.
    pub async fn share(
        &self,
        port: u16,
        secret: impl Into<String>,
        jellyfin: Option<Vec<JellyfinCredential>>,
    ) -> Result<u16, String> {
        let (reply, answered) = oneshot::channel();
        if self
            .commands
            .send(ServeCommand::Share {
                port,
                secret: secret.into(),
                jellyfin,
                reply,
            })
            .is_err()
        {
            return Err("Bad state: the server is not running".to_string());
        }
        match answered.await {
            Ok(result) => result,
            Err(_) => Err("the server did not answer".to_string()),
        }
    }

    /// Closes the network listener again (`{'t': 'unshare'}`); everyone but
    /// the host leaves, the password goes back to none. Errors are ignored
    /// as in Dart's serve loop.
    pub async fn unshare(&self) {
        let (reply, answered) = oneshot::channel();
        if self.commands.send(ServeCommand::Unshare { reply }).is_err() {
            return;
        }
        let _ = answered.await;
    }
}

/// The logger subscription forwarding records to `events`; cancels on drop
/// so an aborted server task never leaves a global listener (and its sender
/// clone) behind.
struct LogsGuard {
    subscription: Option<LogSubscription>,
}

impl LogsGuard {
    fn cancel(&mut self) {
        if let Some(subscription) = self.subscription.take() {
            subscription.cancel();
        }
    }
}

impl Drop for LogsGuard {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn subscribe_logs(events: &Option<mpsc::Sender<ServeEvent>>) -> LogsGuard {
    let Some(sender) = events.as_ref().cloned() else {
        return LogsGuard { subscription: None };
    };
    let subscription = Logger::on_record(Arc::new(move |record: &LogRecord| {
        // Logs never block the server: a receiver that stopped draining (the
        // dedicated binary after `READY`) just loses further log events.
        let _ = sender.try_send(ServeEvent::Log(ServeLog {
            level: record.level.name().to_string(),
            logger: record.logger.clone(),
            message: record.message.clone(),
            error: record.error.clone(),
            stack: record.stack.clone(),
        }));
    }));
    LogsGuard {
        subscription: Some(subscription),
    }
}

/// Reports a start failure: with an event channel, sends [`ServeEvent::Error`]
/// and returns `Ok(())`; without one, returns the error (Dart's `rethrow`).
async fn start_failed(
    events: &Option<mpsc::Sender<ServeEvent>>,
    message: String,
) -> Result<(), ServeError> {
    match events {
        Some(sender) => {
            let _ = sender.send(ServeEvent::Error { message }).await;
            Ok(())
        }
        None => Err(ServeError::new(message)),
    }
}

/// The future [`serve`] returns: completes when the spawned server task is
/// down. Dropping it early aborts the server task (and with it the server
/// cleans up its listeners), like killing the Dart isolate.
pub struct ServeFuture {
    handle: Option<JoinHandle<()>>,
}

impl Future for ServeFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let Some(handle) = this.handle.as_mut() else {
            return Poll::Ready(());
        };
        match Pin::new(handle).poll(cx) {
            Poll::Ready(_) => {
                this.handle = None;
                Poll::Ready(())
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for ServeFuture {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Starts the server at once (spawns it on the current tokio runtime) from a
/// primitive config map (`AppConfig.toMap()` plus the optional `loopbackOnly`
/// and `logDir` keys), like Dart's `serve(config, events: events)`.
///
/// Events go to `events`: [`ServeEvent::Ready`] (with the port and the
/// control handle), [`ServeEvent::Error`] on a start failure, and
/// [`ServeEvent::Log`] records. The returned [`ServeFuture`] completes once
/// the server is down (after `stop` on the control handle, or right after an
/// error event); dropping it early aborts the server task.
///
/// # Panics
///
/// Panics when called outside a tokio runtime; call it from a task (the
/// dedicated binary's `#[tokio::main]`, the desktop runner's runtime).
pub fn serve(config: ConfigMap, events: mpsc::Sender<ServeEvent>) -> ServeFuture {
    let handle = tokio::spawn(async move {
        let _ = serve_optional(config, Some(events)).await;
    });
    ServeFuture {
        handle: Some(handle),
    }
}

/// [`serve`] with Dart's optional `events`: awaits until the server stops.
/// Without `events` a start failure returns [`ServeError`] (Dart rethrows);
/// with one it sends [`ServeEvent::Error`] and resolves `Ok(())`.
pub async fn serve_optional(
    config: ConfigMap,
    events: Option<mpsc::Sender<ServeEvent>>,
) -> Result<(), ServeError> {
    let mut logs = subscribe_logs(&events);
    let app_config = match AppConfig::from_map(&config) {
        Ok(config) => config,
        Err(error) => {
            logs.cancel();
            return start_failed(&events, error.to_string()).await;
        }
    };
    let options = ServeOptions::from_map(&config);
    serve_options_inner(app_config, options, events, logs).await
}

/// Starts a server from an [`AppConfig`] and [`ServeOptions`] (`loopbackOnly`
/// + `logDir`) and drives it until stopped; the typed equivalent of
/// [`serve_optional`].
pub async fn serve_with_options(
    config: AppConfig,
    options: ServeOptions,
    events: Option<mpsc::Sender<ServeEvent>>,
) -> Result<(), ServeError> {
    let logs = subscribe_logs(&events);
    serve_options_inner(config, options, events, logs).await
}

async fn serve_options_inner(
    config: AppConfig,
    options: ServeOptions,
    events: Option<mpsc::Sender<ServeEvent>>,
    mut logs: LogsGuard,
) -> Result<(), ServeError> {
    let server_options = SyncServerOptions {
        loopback_only: options.loopback_only,
        log_dir: options.log_dir.filter(|dir| !dir.is_empty()),
        ..SyncServerOptions::default()
    };
    let mut server = SyncServer::with_options(config, server_options);
    if let Err(error) = server.start().await {
        logs.cancel();
        return start_failed(&events, error.to_string()).await;
    }

    let (command_tx, mut command_rx) = mpsc::unbounded_channel();
    let control = ServeControl {
        commands: command_tx.clone(),
    };
    if let Some(events) = &events {
        let _ = events
            .send(ServeEvent::Ready {
                port: server.bound_port(),
                stop: control,
            })
            .await;
    }
    // Keep the command channel open even when no events receiver took the
    // `Ready` handle: Dart's control ReceivePort lives as long as the serve
    // loop does.
    let _keep_open = command_tx;

    while let Some(command) = command_rx.recv().await {
        match command {
            ServeCommand::Stop => break,
            ServeCommand::QueueSimultaneous(on) => {
                let mut hub = server.hub.lock();
                hub.queue_simultaneous = on;
                hub.last_manual_swap = None;
            }
            ServeCommand::SetFile { path, reply } => {
                let ok = server.set_local_file(path).await;
                let file = if ok {
                    server.session_media().and_then(|media| {
                        media.file.map(|_| ServerFile {
                            name: media.name,
                            size: media.size,
                        })
                    })
                } else {
                    None
                };
                let _ = reply.send(file);
            }
            ServeCommand::Share {
                port,
                secret,
                jellyfin,
                reply,
            } => {
                let result = server
                    .share(port, secret, jellyfin)
                    .await
                    .map_err(|error| error.to_string());
                let _ = reply.send(result);
            }
            ServeCommand::Unshare { reply } => {
                server.unshare().await;
                let _ = reply.send(());
            }
        }
    }

    server.stop().await;
    logs.cancel();
    Ok(())
}

/// Builds the primitive config map `serve` takes from a typed [`AppConfig`],
/// `loopbackOnly` and `logDir` (the Dart callers' `{...config.toMap(),
/// 'loopbackOnly': true, 'logDir': logDir}` shape).
#[must_use]
pub fn serve_config_map(
    config: &AppConfig,
    loopback_only: bool,
    log_dir: Option<&str>,
) -> ConfigMap {
    let mut map: Map<String, Value> = config.to_map();
    if loopback_only {
        map.insert("loopbackOnly".to_string(), Value::Bool(true));
    }
    if let Some(dir) = log_dir.filter(|dir| !dir.is_empty()) {
        map.insert("logDir".to_string(), Value::String(dir.to_string()));
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event_name(event: &ServeEvent) -> &'static str {
        match event {
            ServeEvent::Ready { .. } => "ready",
            ServeEvent::Error { .. } => "error",
            ServeEvent::Log(_) => "log",
        }
    }

    #[tokio::test]
    async fn invalid_config_map_is_an_error_without_events() {
        let mut config = ConfigMap::new();
        config.insert("port".to_string(), Value::String("nope".to_string()));
        let error = serve_optional(config, None).await.expect_err("must fail");
        assert!(error.message.starts_with("ConfigException: "));
        assert!(error.message.contains("port"));
    }

    #[tokio::test]
    async fn invalid_config_map_is_an_error_event_with_events() {
        let mut config = ConfigMap::new();
        config.insert("port".to_string(), Value::from(70000));
        let (tx, mut rx) = mpsc::channel(16);
        let result = serve_optional(config, Some(tx)).await;
        assert!(result.is_ok());
        // Skip any log records that arrived while parsing.
        loop {
            match rx.try_recv().expect("event") {
                ServeEvent::Error { message } => {
                    assert!(message.starts_with("ConfigException: "));
                    assert!(message.contains("port"));
                    break;
                }
                ServeEvent::Log(_) => continue,
                other => panic!("expected error event, got {}", event_name(&other)),
            }
        }
    }

    #[test]
    fn log_line_matches_desktop_runner_format() {
        let log = ServeLog {
            level: "WARNING".to_string(),
            logger: "sync_server".to_string(),
            message: "hi".to_string(),
            error: Some("boom".to_string()),
            stack: Some("a\nb".to_string()),
        };
        assert_eq!(log.line(), "WARNING sync_server: hi (boom)\na\nb");
        let plain = ServeLog {
            level: "INFO".to_string(),
            logger: "server_hub".to_string(),
            message: "join alice (m1), 1.4.0".to_string(),
            error: None,
            stack: None,
        };
        assert_eq!(plain.line(), "INFO server_hub: join alice (m1), 1.4.0");
    }

    #[tokio::test]
    async fn serve_reports_ready_file_share_and_stop_through_control() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = ConfigMap::new();
        config.insert("port".to_string(), Value::from(0u16));
        config.insert("secret".to_string(), Value::from(""));
        config.insert("name".to_string(), Value::from("iso"));
        config.insert("ytDlp".to_string(), Value::from(false));
        config.insert(
            "ytDlpDir".to_string(),
            Value::from(dir.path().join("yt").to_string_lossy().into_owned()),
        );
        let (tx, mut rx) = mpsc::channel(64);
        let task = serve(config, tx);
        let stop = loop {
            match rx.recv().await {
                Some(ServeEvent::Ready { port, stop }) => {
                    assert!(port > 0);
                    break stop;
                }
                Some(ServeEvent::Error { message }) => panic!("start failed: {message}"),
                Some(ServeEvent::Log(_)) => continue,
                None => panic!("serve ended before ready"),
            }
        };

        let file = dir.path().join("ep 2.mkv");
        std::fs::write(&file, vec![1u8; 1000]).expect("write");
        let info = stop
            .set_file(file.to_string_lossy().into_owned())
            .await
            .expect("hosted file");
        assert_eq!(info.name, "ep 2.mkv");
        assert_eq!(info.size, 1000);
        assert!(
            stop.set_file(
                dir.path()
                    .join("missing.mkv")
                    .to_string_lossy()
                    .into_owned()
            )
            .await
            .is_none()
        );

        let shared = stop.share(0, "pw", None).await.expect("share");
        assert!(shared > 0);
        stop.unshare().await;
        stop.stop();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("serve stops");
        assert!(stop.share(0, "", None).await.is_err());
    }

    #[test]
    fn config_map_carries_extra_serve_keys_only_when_set() {
        let config = AppConfig::new(0, "", "own");
        let map = serve_config_map(&config, false, None);
        assert_eq!(map.get("port"), Some(&Value::from(0u16)));
        assert_eq!(map.get("name"), Some(&Value::from("own")));
        assert!(map.get("loopbackOnly").is_none());
        assert!(map.get("logDir").is_none());
        let extra = serve_config_map(&config, true, Some("/tmp/logs"));
        assert_eq!(extra.get("loopbackOnly"), Some(&Value::Bool(true)));
        assert_eq!(extra.get("logDir"), Some(&Value::from("/tmp/logs")));
        let empty = serve_config_map(&config, false, Some(""));
        assert!(empty.get("logDir").is_none());
    }
}
