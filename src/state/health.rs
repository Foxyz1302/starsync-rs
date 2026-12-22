//! Recent-server `/health` probing for the join popover + offer
//! card (Dart `health_probe.dart`: poll every 10 s while the card
//! is open, `connect_cards.dart:247-325`). One worker thread runs
//! the blocking probes FIFO; results keyed by `host:port` land on a
//! channel the app drains in `poll` (woken through the Rune
//! `Waker`, the yt-dlp/Jellyfin worker shape).

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::Duration;

use rune::Waker;
use starsync_core::Health;

use crate::sync::{HealthFail, probe_health_full, version_fit_message};

/// One recent's live health (Dart `ServerHealth`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RecentHealth {
    /// No answer yet (`checking…`).
    Checking,
    /// The server answered (`● online · N watching`, greenAccent400;
    /// `needs_update` adds the errorContainer chip).
    Online {
        /// The server's own name, cleaned ('' = the default `server`).
        name: String,
        version: String,
        viewers: i64,
        needs_update: bool,
        /// Plain-words version-gate text when `needs_update`.
        version_message: String,
    },
    /// No answer / not ok (`○ offline`).
    Offline,
}

impl RecentHealth {
    pub(crate) fn from_result(result: &Result<Health, HealthFail>) -> Self {
        match result {
            Ok(health) => RecentHealth::Online {
                name: clean_label(&health.name),
                version: health.version.clone(),
                viewers: health.viewers,
                needs_update: version_fit_message(health).is_some(),
                version_message: version_fit_message(health).unwrap_or_default(),
            },
            Err(_) => RecentHealth::Offline,
        }
    }

    /// `(status text, is_online)` in Dart's words (connect_cards.dart:349-353).
    pub(crate) fn status_text(&self) -> String {
        match self {
            RecentHealth::Checking => "checking…".to_owned(),
            RecentHealth::Online { viewers, .. } => format!("● online · {viewers} watching"),
            RecentHealth::Offline => "○ offline".to_owned(),
        }
    }
}

/// The server's own name for people ('' for the default `server`;
/// Dart `ServerHealth.label`, health_probe.dart:67).
pub(crate) fn clean_label(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() || name == "server" {
        String::new()
    } else {
        name.to_owned()
    }
}

/// Canonical map key for a server: lower-cased host + port (Dart
/// `RecentServer.key` uses host:port; invite keys lower-case the host).
pub(crate) fn health_key(host: &str, port: u16) -> String {
    format!("{}:{}", host.to_lowercase(), port)
}

type Job = Vec<(String, String, u16)>;
type Answer = (String, Result<Health, HealthFail>);

/// Inert for tests. Production supplies a waker at setup but only
/// creates the channel pair and worker on the first real probe.
#[derive(Default)]
pub(crate) struct HealthProber {
    waker: Option<Waker>,
    cmd: Option<mpsc::Sender<Job>>,
    rx: Option<mpsc::Receiver<Answer>>,
}

impl HealthProber {
    pub(crate) fn new(waker: Waker) -> Self {
        Self { waker: Some(waker), ..Self::default() }
    }

    pub(crate) fn ensure_started(&mut self) -> bool {
        let Some(waker) = self.waker.take() else { return self.cmd.is_some() };
        let (cmd_tx, cmd_rx) = mpsc::channel::<Job>();
        let (ans_tx, ans_rx) = mpsc::channel::<Answer>();
        let spawned = std::thread::Builder::new()
            .name("starsync-health".to_owned())
            .spawn(move || {
                while let Ok(jobs) = cmd_rx.recv() {
                    for (key, host, port) in &jobs {
                        let result = probe_health_full(host, *port);
                        if ans_tx.send((key.clone(), result)).is_err() {
                            return;
                        }
                    }
                    waker();
                }
            })
            .is_ok();
        if spawned {
            self.cmd = Some(cmd_tx);
            self.rx = Some(ans_rx);
        }
        spawned
    }

    /// Queue one round of probes `(key, host, port)`.
    pub(crate) fn probe(&self, jobs: Job) {
        if let Some(tx) = &self.cmd {
            let _ = tx.send(jobs);
        }
    }

    pub(crate) fn drain(&self) -> Vec<Answer> {
        let Some(rx) = &self.rx else { return Vec::new() };
        let mut out = Vec::new();
        while let Ok(answer) = rx.try_recv() {
            out.push(answer);
        }
        out
    }
}

/// Poll cadence while the popover/offer is up (healthPollEvery).
pub(crate) const HEALTH_POLL_SECS: f64 = 10.0;
pub(crate) const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Test seam answers, keyed by [`health_key`].
pub(crate) type FakeHealth = std::sync::Arc<std::sync::Mutex<HashMap<String, Result<Health, HealthFail>>>>;

pub(crate) fn fake_health(map: &[(&str, Result<Health, HealthFail>)]) -> FakeHealth {
    std::sync::Arc::new(std::sync::Mutex::new(
        map.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_polling_only_starts_one_worker_on_demand() {
        let mut inert = HealthProber::default();
        assert!(!inert.ensure_started());
        let mut prober = HealthProber::new(std::sync::Arc::new(|| {}));
        assert!(prober.drain().is_empty());
        assert!(prober.cmd.is_none() && prober.rx.is_none());
        assert!(prober.ensure_started());
        assert!(prober.waker.is_none());
        assert!(prober.ensure_started());
        assert!(prober.cmd.is_some() && prober.rx.is_some());
    }

    #[test]
    fn health_shapes_match_dart_words() {
        let health = Health {
            ok: true,
            name: "Bob's server".to_owned(),
            version: "1.2.3".to_owned(),
            viewers: 2,
            ..Health::default()
        };
        let shaped = RecentHealth::from_result(&Ok(health));
        assert_eq!(shaped.status_text(), "● online · 2 watching");
        match &shaped {
            RecentHealth::Online { name, needs_update, .. } => {
                assert_eq!(name, "Bob's server");
                assert!(!needs_update);
            }
            other => panic!("expected Online, got {other:?}"),
        }
        assert_eq!(RecentHealth::Checking.status_text(), "checking…");
        assert_eq!(RecentHealth::Offline.status_text(), "○ offline");
        assert_eq!(clean_label("server"), "");
        assert_eq!(clean_label("  "), "");
        assert_eq!(health_key("EXAMPLE.org", 9000), "example.org:9000");
    }
}
