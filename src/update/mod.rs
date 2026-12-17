//! On-demand checks and explicit installation. Each operation owns a
//! receiver. Dropping a check cannot deliver a stale offer to another feed.
mod feed;
mod install;
mod remote;

pub(crate) use feed::https as valid_address;
pub(crate) use remote::{RemoteConfig, RemoteConfigSource};

use crate::state::State;
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
};

type Result<T> = std::result::Result<T, &'static str>;

enum Event {
    Checked(Result<Option<feed::Release>>),
    Progress(u8),
    Installed(Result<PathBuf>),
}

#[derive(Default)]
pub(crate) struct Updater {
    rx: Option<Receiver<Event>>,
    offer: Option<feed::Release>,
    pub message: String,
    pub installing: bool,
    pub installed: bool,
}

impl Updater {
    pub fn busy(&self) -> bool {
        self.rx.is_some()
    }
    pub fn reset(&mut self) {
        if !self.installing && !self.installed {
            *self = Self::default()
        }
    }
    pub fn offer_label(&self) -> Option<String> {
        let release = self.offer.as_ref()?;
        Some(format!("Install {}", release.version))
    }
    fn receive(&mut self, event: Event) {
        match event {
            Event::Checked(Ok(Some(release))) => {
                let warning = if release.protocol > starsync_core::constants::PROTO_VERSION as u64 {
                    " · Newer sync protocol"
                } else {
                    ""
                };
                self.message = format!(
                    "Starsync RS {} · {:.1} MiB{warning}\n{}",
                    release.version,
                    release.bytes as f64 / 1048576.,
                    release.notes
                );
                self.offer = Some(release);
            }
            Event::Checked(Ok(None)) => self.message = "You’re up to date.".into(),
            Event::Progress(n) => {
                self.message = format!("Downloading and verifying… {n}%");
                return;
            }
            Event::Installed(Ok(backup)) => {
                self.installed = true;
                self.message = format!(
                    "Installed. Restart Starsync to use the update. Previous executable saved at {}",
                    backup.display()
                );
            }
            Event::Checked(Err(error)) | Event::Installed(Err(error)) => {
                self.message = error.into()
            }
        }
        self.rx = None;
        self.installing = false;
    }
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok(event) => self.receive(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.receive(Event::Installed(Err("The update worker stopped.")))
                }
            }
            changed = true;
        }
        changed
    }
}
impl State {
    pub fn check_updates(&mut self) {
        if self.updater.busy() || self.updater.installed {
            return;
        }
        self.updater.reset();
        let mirror = self.config_address_text.text.trim().to_owned();
        if !mirror.is_empty() && !feed::https(&mirror) {
            self.updater.message =
                "Enter an HTTPS config address without credentials, query or fragment.".into();
            return;
        }
        self.settings.set_config_address(&mirror);
        let dev = self.settings.update_channel == "dev";
        let Some(wake) = self.waker.clone() else {
            return;
        };
        let (send, rx) = mpsc::channel();
        self.updater.rx = Some(rx);
        self.updater.message = "Checking signed releases…".into();
        std::thread::spawn(move || {
            let _ = send.send(Event::Checked(feed::check(dev, &mirror)));
            wake();
        });
    }
    pub fn install_update(&mut self) {
        let Some(wake) = self.waker.clone() else {
            return;
        };
        let Some(release) = self.updater.offer.take() else {
            return;
        };
        let (send, rx) = mpsc::channel();
        self.updater.rx = Some(rx);
        self.updater.installing = true;
        self.updater.message = "Downloading…".into();
        std::thread::spawn(move || {
            let result = install::download(&release, |n| {
                let _ = send.send(Event::Progress(n));
                wake();
            });
            let _ = send.send(Event::Installed(result));
            wake();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn channel_reset_drops_late_results_and_revokes_previous_offer() {
        let (tx, rx) = mpsc::channel();
        let mut updater = Updater {
            rx: Some(rx),
            ..Default::default()
        };
        tx.send(Event::Checked(Ok(None))).unwrap();
        updater.reset();
        assert!(!updater.poll());
        assert!(updater.message.is_empty());
        updater.receive(Event::Checked(Ok(Some(feed::Release {
            version: "1.2.0".parse().unwrap(),
            protocol: 18,
            url: String::new(),
            digest: String::new(),
            bytes: 1000,
            notes: "New release".into(),
        }))));
        assert_eq!(updater.offer_label().unwrap(), "Install 1.2.0");
        assert!(updater.message.contains("Newer sync protocol"));
        updater.reset();
        assert!(updater.offer_label().is_none());
    }
}
