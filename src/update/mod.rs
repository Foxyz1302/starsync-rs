//! In-app update flow (Dart `update_controller.dart`, `whats_new.dart`,
//! `packages/core/lib/src/updater.dart`, `widgets/update_banner.dart`,
//! `screens/home/update_indicator.dart`): automatic checks on open and
//! every four hours, manual Check now, channel selection with downgrade
//! confirmation, required updates for newer protocols, What's new from
//! the signed manifest, progress/error/retry, Update and restart, and the
//! `--upgrade` / `--check-update` CLI. Each operation owns a receiver;
//! dropping a check cannot deliver a stale offer to another feed.
mod actions;
mod feed;
mod install;
mod notes;
mod remote;
mod upgrade;

pub(crate) use feed::{Release, https as valid_address};
pub(crate) use install::{Installed, cleanup_update_leftovers, find_install_root};
pub(crate) use notes::{ChangeKind, ReleaseChanges, ReleaseNotes};
pub(crate) use remote::{RemoteConfig, RemoteConfigSource};
pub(crate) use upgrade::{UpgradeOptions, run_upgrade};

use crate::state::State;
use rune::{Tx, Waker};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, mpsc::{self, Receiver, TryRecvError}},
    time::Duration,
};

type Result<T> = std::result::Result<T, &'static str>;

/// How often a running app looks again (`updateCheckEvery`).
pub(crate) const UPDATE_CHECK_EVERY_SECS: f64 = 4.0 * 3600.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpdateChannel {
    Stable,
    Dev,
    Actions,
}

impl UpdateChannel {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Dev => "dev",
            UpdateChannel::Actions => "actions",
        }
    }

    pub(crate) fn from_setting(value: &str) -> Option<Self> {
        match value {
            "stable" => Some(UpdateChannel::Stable),
            "dev" => Some(UpdateChannel::Dev),
            "actions" => Some(UpdateChannel::Actions),
            _ => None,
        }
    }

    pub(crate) fn default_for(version: &str) -> Self {
        if is_dev_build(version) {
            UpdateChannel::Dev
        } else {
            UpdateChannel::Stable
        }
    }
}

/// A test build (`1.1.3-dev.4`); `0.0.0-dev` (a dev run) is not one.
pub(crate) fn is_dev_build(version: &str) -> bool {
    version.contains("-dev.")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UpdatePhase {
    #[default]
    Idle,
    Available,
    Downloading,
    Applying,
    Restarting,
    Failed,
}

impl UpdatePhase {
    /// An install under way: a re-check never cuts into it.
    pub(crate) fn installing(self) -> bool {
        matches!(
            self,
            UpdatePhase::Downloading | UpdatePhase::Applying | UpdatePhase::Restarting
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct UpdateStatus {
    pub phase: UpdatePhase,
    pub manifest: Option<Release>,
    /// 0.0 .. 1.0 while downloading.
    pub progress: Option<f64>,
    pub error: Option<String>,
    /// The failure is a refusal: the error says it in plain words.
    pub refused: bool,
    /// False for dev runs / unpacked builds: the band tells the user to
    /// update by hand instead of offering the button.
    pub can_install: bool,
}

impl UpdateStatus {
    pub(crate) fn with_manifest(mut self, manifest: Release) -> Self {
        self.manifest = Some(manifest);
        self
    }
    pub(crate) fn with_progress(mut self, progress: f64) -> Self {
        self.progress = Some(progress);
        self
    }
    pub(crate) fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }
    pub(crate) fn can_install(mut self, can_install: bool) -> Self {
        self.can_install = can_install;
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UpdateCheckState {
    #[default]
    NotRun,
    Checking,
    Done,
}

enum CheckEvent {
    Done {
        channel: UpdateChannel,
        result: Result<Release>,
    },
}

enum InstallEvent {
    Progress(u8),
    Installed(Result<Installed>),
}

#[cfg(test)]
type TestCheckFn = Arc<dyn Fn(UpdateChannel, &str) -> Result<Release> + Send + Sync>;
#[cfg(test)]
type TestStableFn = Arc<dyn Fn() -> Option<Release> + Send + Sync>;
#[cfg(test)]
type TestInstallFn =
    Arc<dyn Fn(&Release, &Path, &Path, &mut dyn FnMut(u8)) -> Result<Installed> + Send + Sync>;

pub(crate) struct Updater {
    pub(crate) status: UpdateStatus,
    /// The manifest of the last check that read one, newer or not
    /// (What's new picks up this version's notes from it).
    pub(crate) latest: Option<Release>,
    /// Outcome of the last finished check, for Settings/About wording.
    pub(crate) last_check: Option<String>,
    /// On the stable channel in a test build: the latest release when it
    /// is older than this build (offered only after asking).
    pub(crate) stable_behind: Option<Release>,
    pub(crate) check_state: UpdateCheckState,
    check_once_ran: bool,
    pub(crate) auto_check_enabled: bool,
    pub(crate) periodic_every: f64,
    next_periodic: Option<f64>,
    /// Setup only: actually relaunch the app after a successful install.
    pub(crate) restart_enabled: bool,
    pub(crate) skip_dev_builds: bool,
    pub(crate) current_version: Option<String>,
    pub(crate) exe: Option<String>,
    /// `Some(Some(root))` pins the install root; `Some(None)` forces "not
    /// a packaged install"; `None` auto-detects from the executable.
    pub(crate) root_override: Option<Option<PathBuf>>,
    /// Where the signed config copy/keys live; `None`: the data dir.
    pub(crate) config_dir_override: Option<Option<PathBuf>>,
    pub(crate) dialog_open: bool,
    pub(crate) go_back_confirm: Option<Release>,
    generation: u64,
    check_rx: Option<(u64, Receiver<CheckEvent>)>,
    stable_rx: Option<(u64, Receiver<Option<Release>>)>,
    install_rx: Option<(u64, Receiver<InstallEvent>)>,
    #[cfg(test)]
    pub(crate) test_check: Option<TestCheckFn>,
    #[cfg(test)]
    pub(crate) test_stable: Option<TestStableFn>,
    #[cfg(test)]
    pub(crate) test_install: Option<TestInstallFn>,
}

impl Default for Updater {
    fn default() -> Self {
        Self {
            status: UpdateStatus::default(),
            latest: None,
            last_check: None,
            stable_behind: None,
            check_state: UpdateCheckState::NotRun,
            check_once_ran: false,
            auto_check_enabled: false,
            periodic_every: UPDATE_CHECK_EVERY_SECS,
            next_periodic: None,
            restart_enabled: false,
            skip_dev_builds: true,
            current_version: None,
            exe: None,
            root_override: None,
            config_dir_override: None,
            dialog_open: false,
            go_back_confirm: None,
            generation: 0,
            check_rx: None,
            stable_rx: None,
            install_rx: None,
            #[cfg(test)]
            test_check: None,
            #[cfg(test)]
            test_stable: None,
            #[cfg(test)]
            test_install: None,
        }
    }
}

impl Updater {
    pub(crate) fn current_version(&self) -> String {
        self.current_version
            .clone()
            .unwrap_or_else(|| crate::sync::APP_VERSION.to_owned())
    }

    /// Whether a background check is running.
    pub(crate) fn busy(&self) -> bool {
        self.check_rx.is_some() || self.stable_rx.is_some() || self.install_rx.is_some()
    }

    pub(crate) fn checking(&self) -> bool {
        self.check_rx.is_some() || self.check_state == UpdateCheckState::Checking
    }

    pub(crate) fn installing(&self) -> bool {
        self.status.phase.installing()
    }

    /// Drop an in-flight check and its offer (channel/config change).
    /// An install under way is left alone.
    pub(crate) fn reset(&mut self) {
        if self.status.phase.installing() || self.install_rx.is_some() {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        self.check_rx = None;
        self.stable_rx = None;
        self.status = UpdateStatus::default();
        self.latest = None;
        self.last_check = None;
        self.stable_behind = None;
        self.check_state = UpdateCheckState::NotRun;
        self.go_back_confirm = None;
        self.dialog_open = false;
    }

    /// The offered update's version for the profile card footer.
    pub(crate) fn offer_version(&self) -> Option<String> {
        if self.status.phase == UpdatePhase::Idle {
            return None;
        }
        self.status
            .manifest
            .as_ref()
            .map(|release| release.version.to_string())
    }

    /// Hides the band (Dart `dismiss`): Later until the next check/start.
    /// A required update has no Later.
    pub(crate) fn dismiss(&mut self) {
        let required = self.status.manifest.as_ref().is_some_and(Release::is_required);
        if matches!(self.status.phase, UpdatePhase::Available | UpdatePhase::Failed) && !required {
            self.status = UpdateStatus::default();
        }
    }

    /// One-line update state (`UpdateStatusLine`).
    pub(crate) fn status_line(&self) -> String {
        let current = self.current_version();
        if self.skip_dev_builds && current.ends_with("-dev") {
            return "Dev build — update checks are off".to_owned();
        }
        if self.status.phase != UpdatePhase::Idle {
            if let Some(manifest) = &self.status.manifest {
                if self.status.phase == UpdatePhase::Failed {
                    if self.status.refused {
                        return self.status.error.clone().unwrap_or_default();
                    }
                    return format!("Update to v{} failed", manifest.version);
                }
                return format!("Update v{} available", manifest.version);
            }
        }
        match self.check_state {
            UpdateCheckState::NotRun => "Not checked yet".to_owned(),
            UpdateCheckState::Checking => "Checking…".to_owned(),
            UpdateCheckState::Done => self
                .last_check
                .clone()
                .unwrap_or_else(|| "Not checked yet".to_owned()),
        }
    }
}

pub(crate) fn is_refused(error: &str) -> bool {
    error.starts_with("Update refused")
}

/// The explanation printed when a manifest's protocol is newer than this
/// build's (`requiredUpdateNote`).
pub(crate) fn required_update_note(release: &Release) -> String {
    format!(
        "Required update: servers on {} speak protocol {}, this build speaks {} and cannot join them.",
        release.version,
        release.protocol,
        starsync_core::constants::PROTO_VERSION
    )
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn spawn_detached(exe: &str, args: &[String]) {
    let mut command = std::process::Command::new(exe);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Ok(cwd) = std::env::current_dir() {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    if let Err(error) = command.spawn() {
        eprintln!("starsync: update: relaunch of {exe} failed: {error}");
    }
}

fn launch_args_for_restart() -> Vec<String> {
    std::env::args()
        .skip(1)
        .filter(|arg| arg != "--upgrade" && starsync_core::InviteLink::parse(arg).is_none())
        .collect()
}

impl State {
    fn updater_version(&self) -> String {
        self.updater.current_version()
    }

    fn updater_exe(&self) -> String {
        self.updater
            .exe
            .clone()
            .unwrap_or_else(install::current_executable_path)
    }

    fn updater_root(&self) -> Option<PathBuf> {
        match &self.updater.root_override {
            Some(root) => root.clone(),
            None => find_install_root(Path::new(&self.updater_exe())),
        }
    }

    fn updater_config_dir(&self) -> Option<PathBuf> {
        match &self.updater.config_dir_override {
            Some(dir) => dir.clone(),
            None => Some(crate::platform::paths::data_dir_current()),
        }
    }

    fn updater_channel(&self) -> UpdateChannel {
        UpdateChannel::from_setting(&self.settings.update_channel)
            .unwrap_or_else(|| UpdateChannel::default_for(&self.updater_version()))
    }

    fn updater_wake(&self) -> Waker {
        self.waker
            .clone()
            .unwrap_or_else(|| Arc::new(|| {}) as Waker)
    }

    /// Setup wiring: What's new start, then the automatic check on open
    /// and every four hours (Dart `_autoCheck`). Headless tooling and
    /// `STARSYNC_NO_UPDATE_CHECK=1` skip the automatic network check.
    pub(crate) fn start_update_flow(&mut self, headless: bool) {
        self.whats_new_start();
        let enabled = !headless && !env_truthy("STARSYNC_NO_UPDATE_CHECK");
        self.updater.auto_check_enabled = enabled;
        self.updater.periodic_every = UPDATE_CHECK_EVERY_SECS;
        self.updater.restart_enabled = !headless;
    }

    fn whats_new_start(&mut self) {
        let current = self.updater_version();
        if self.settings.whats_new_seen == current {
            return;
        }
        if self.settings.whats_new_seen.is_empty() && self.settings.fresh_install {
            self.settings.set_whats_new_seen_only(&current);
            return;
        }
        if let Some(known) = self.whats_new_current() {
            self.whatsnew_due = Some(known);
        }
    }

    /// This version's kept notes, when known (Settings → About).
    pub(crate) fn whats_new_current(&self) -> Option<ReleaseNotes> {
        let value: serde_json::Value =
            serde_json::from_str(&self.settings.whats_new_notes).ok()?;
        let notes = ReleaseNotes::from_json(&value)?;
        (notes.version == self.updater_version() && !notes.is_empty()).then_some(notes)
    }

    fn whats_new_offer(&mut self, release: &Release) {
        let notes = release.notes();
        if notes.version != self.updater_version() || notes.is_empty() {
            return;
        }
        self.settings
            .set_whats_new_notes(&notes.to_json().to_string());
        if self.settings.whats_new_seen != self.updater_version()
            && !self.settings.fresh_install
        {
            self.whatsnew_due = Some(notes);
        }
    }

    fn open_whats_new_card(
        &mut self,
        notes: ReleaseNotes,
        overline: Option<String>,
        install: bool,
    ) {
        self.whatsnew_open = true;
        self.whats_new_notes = notes;
        self.whats_new_overline = overline;
        self.whatsnew_install = install;
        self.whatsnew_all = false;
    }

    /// Seed the What's new card (scenes/tests).
    pub(crate) fn show_whats_new(
        &mut self,
        notes: ReleaseNotes,
        overline: Option<String>,
        install: bool,
    ) {
        self.open_whats_new_card(notes, overline, install);
    }

    /// About: "What's new in X" for the running version's kept notes.
    pub(crate) fn open_whats_new_current(&mut self) {
        if let Some(notes) = self.whats_new_current() {
            self.open_whats_new_card(notes, None, false);
        }
    }

    /// Band "What's new": the offered version's card, with Update and
    /// restart when it can install here.
    pub(crate) fn open_whats_new_offer(&mut self) {
        if self.updater.status.phase == UpdatePhase::Idle {
            return;
        }
        let Some(release) = self.updater.status.manifest.clone() else {
            return;
        };
        let install = self.updater.status.can_install;
        let overline = if install {
            Some("Starsync RS · ready to install".to_owned())
        } else {
            Some("Starsync RS · new release".to_owned())
        };
        self.open_whats_new_card(release.notes(), overline, install);
    }

    pub(crate) fn close_whats_new(&mut self) {
        self.whatsnew_open = false;
        self.whatsnew_all = false;
        self.whatsnew_install = false;
        self.whats_new_overline = None;
    }

    pub(crate) fn install_from_whats_new(&mut self) {
        self.close_whats_new();
        self.install_update();
    }

    pub(crate) fn toggle_whats_new_all(&mut self) {
        self.whatsnew_all = !self.whatsnew_all;
    }

    fn maybe_show_whats_new(&mut self) -> bool {
        if self.whatsnew_open {
            return false;
        }
        let Some(notes) = self.whatsnew_due.clone() else {
            return false;
        };
        if self.update_watching_video() {
            return false;
        }
        self.whatsnew_due = None;
        let current = self.updater_version();
        self.settings.set_whats_new_seen_only(&current);
        self.open_whats_new_card(notes, Some("Starsync RS · updated".to_owned()), false);
        true
    }

    /// A video is on in the full player (not finished): What's new waits
    /// and the update bar stays off the full player.
    pub(crate) fn update_watching_video(&self) -> bool {
        if self.player_mode() != crate::state::PlayerMode::Full {
            return false;
        }
        if self.local_clip_mode && self.sync.is_none() {
            return self.local_play.as_ref().is_some_and(|play| !play.at_end);
        }
        self.sync.as_ref().is_some_and(|side| {
            side.conn.state().online()
                && side.coord.media_name().is_some()
                && side.coord.transport().is_some_and(|transport| transport != "finished")
        })
    }

    /// Manual Check now / config submit. Validates the config-address field
    /// first (Dart `ConfigAddressSetting` + the updater's address rule).
    pub(crate) fn check_updates(&mut self) {
        if self.updater_channel() == UpdateChannel::Actions {
            self.spawn_check(true);
            return;
        }
        let mirror = self.config_address_text.text.trim().to_owned();
        if !mirror.is_empty() && !valid_address(&mirror) {
            self.updater.last_check = Some(
                "Enter an HTTPS config address without credentials, query or fragment."
                    .to_owned(),
            );
            self.updater.check_state = UpdateCheckState::Done;
            return;
        }
        if mirror != self.settings.config_address.trim() {
            self.updater.reset();
            self.settings.set_config_address(&mirror);
        }
        self.spawn_check(true);
    }

    /// Settings page "Check now" while a check is in flight joins it.
    pub(crate) fn check_now_update(&mut self) {
        self.check_updates();
    }

    fn spawn_check(&mut self, force: bool) {
        if self.updater.check_rx.is_some() {
            return;
        }
        if !force && self.updater.check_once_ran {
            return;
        }
        let current = self.updater_version();
        if self.updater.skip_dev_builds && current.ends_with("-dev") {
            self.updater.check_once_ran = true;
            self.updater.check_state = UpdateCheckState::Done;
            self.updater.last_check = Some("Dev build — update checks are off".to_owned());
            return;
        }
        self.updater.check_once_ran = true;
        self.updater.check_state = UpdateCheckState::Checking;
        let channel = self.updater_channel();
        let mirror = self.settings.config_address.trim().to_owned();
        let config_dir = self.updater_config_dir();
        let root = self.updater_root();
        let wake = self.updater_wake();
        let generation = self.updater.generation;
        let (send, rx) = mpsc::channel();
        self.updater.check_rx = Some((generation, rx));
        #[cfg(test)]
        let test_check = self.updater.test_check.clone();
        let spawned = std::thread::Builder::new()
            .name("starsync-update-check".to_owned())
            .spawn(move || {
                if let Some(root) = &root {
                    cleanup_update_leftovers(root);
                }
                #[cfg(test)]
                let result = {
                    let _ = (config_dir, &current);
                    if let Some(check) = test_check {
                        check(channel, &mirror)
                    } else {
                        Err("Update check failed: network disabled in tests")
                    }
                };
                #[cfg(not(test))]
                let result = feed::check(channel, &mirror, &current, config_dir);
                let _ = send.send(CheckEvent::Done { channel, result });
                wake();
            });
        if spawned.is_err() {
            self.updater.check_rx = None;
            self.updater.check_state = UpdateCheckState::Done;
            self.updater.last_check =
                Some("Update check failed: could not start the update worker".to_owned());
        }
    }

    /// Midnight optional: internal periodic tick / post-stable-behind check.
    pub(crate) fn run_update_check_now(&mut self) {
        self.spawn_check(true);
    }

    fn start_stable_behind_check(&mut self) {
        let wake = self.updater_wake();
        let current = self.updater_version();
        let mirror = self.settings.config_address.trim().to_owned();
        let config_dir = self.updater_config_dir();
        let generation = self.updater.generation;
        let (send, rx) = mpsc::channel();
        self.updater.stable_rx = Some((generation, rx));
        #[cfg(test)]
        let test_stable = self.updater.test_stable.clone();
        let spawned = std::thread::Builder::new()
            .name("starsync-update-stable".to_owned())
            .spawn(move || {
                #[cfg(test)]
                let result = {
                    let _ = (config_dir, &current, &mirror);
                    test_stable.and_then(|check| check())
                };
                #[cfg(not(test))]
                let result = feed::stable_to_go_back_to(&mirror, &current, config_dir);
                let _ = send.send(result);
                wake();
            });
        if spawned.is_err() {
            self.updater.stable_rx = None;
            self.run_update_check_now();
        }
    }

    pub(crate) fn choose_update_channel(&mut self, channel: &str) {
        if self.updater.installing() || UpdateChannel::from_setting(channel).is_none() {
            return;
        }
        if self.settings.update_channel == channel {
            return;
        }
        self.updater.reset();
        self.settings.set_update_channel(channel);
        if channel == "stable" && is_dev_build(&self.updater_version()) {
            self.start_stable_behind_check();
        } else {
            self.spawn_check(true);
        }
    }

    pub(crate) fn confirm_go_back(&mut self) {
        if let Some(release) = self.updater.go_back_confirm.take() {
            self.go_back_to(release);
        }
    }

    pub(crate) fn stay_on_test_build(&mut self) {
        self.updater.go_back_confirm = None;
        self.run_update_check_now();
    }

    /// Installs an older stable release after asking (`goBackTo`).
    fn go_back_to(&mut self, release: Release) {
        if self.updater.installing() {
            return;
        }
        let can_install = self.updater_root().is_some();
        self.updater.status = UpdateStatus {
            phase: UpdatePhase::Available,
            manifest: Some(release),
            progress: None,
            error: None,
            refused: false,
            can_install,
        };
        if can_install {
            self.install_update();
        }
    }

    /// Hides the band until the next check or start (`dismiss`). A
    /// required update has no Later.
    pub(crate) fn dismiss_update(&mut self) {
        self.updater.dismiss();
    }

    pub(crate) fn open_update_dialog(&mut self) {
        if self.updater.status.phase != UpdatePhase::Idle
            && self.updater.status.manifest.is_some()
        {
            self.updater.dialog_open = true;
        }
    }

    pub(crate) fn close_update_dialog(&mut self) {
        self.updater.dialog_open = false;
    }

    /// "Update and restart": download with progress, verify, apply over the
    /// install, then save the new notes and relaunch (`install`).
    pub(crate) fn install_update(&mut self) {
        let Some(manifest) = self.updater.status.manifest.clone() else {
            return;
        };
        let Some(root) = self.updater_root() else {
            return;
        };
        if !matches!(
            self.updater.status.phase,
            UpdatePhase::Available | UpdatePhase::Failed
        ) || self.updater.install_rx.is_some()
        {
            return;
        }
        self.updater.status = UpdateStatus {
            phase: UpdatePhase::Downloading,
            manifest: Some(manifest.clone()),
            progress: Some(0.0),
            error: None,
            refused: false,
            can_install: true,
        };
        let exe = PathBuf::from(self.updater_exe());
        let worker_manifest = manifest.clone();
        let wake = self.updater_wake();
        let generation = self.updater.generation;
        let (send, rx) = mpsc::channel();
        self.updater.install_rx = Some((generation, rx));
        #[cfg(test)]
        let test_install = self.updater.test_install.clone();
        let spawned = std::thread::Builder::new()
            .name("starsync-update-install".to_owned())
            .spawn(move || {
                cleanup_update_leftovers(&root);
                let progress_send = send.clone();
                let progress_wake = wake.clone();
                let mut progress = move |pct: u8| {
                    let _ = progress_send.send(InstallEvent::Progress(pct));
                    progress_wake();
                };
                #[cfg(test)]
                let result = {
                    let _ = &exe;
                    if let Some(install) = test_install {
                        install(&worker_manifest, &root, &exe, &mut progress)
                    } else {
                        Err("The update worker is unavailable in tests.")
                    }
                };
                #[cfg(not(test))]
                let result = {
                    let mut say = |line: &str| eprintln!("starsync: update: {line}");
                    install::download_and_apply(&worker_manifest, &root, &exe, &mut progress, &mut say)
                };
                let _ = send.send(InstallEvent::Installed(result));
                wake();
            });
        if spawned.is_err() {
            self.updater.install_rx = None;
            self.updater.status = UpdateStatus {
                phase: UpdatePhase::Failed,
                manifest: Some(manifest),
                progress: None,
                error: Some("Could not start the update worker.".to_owned()),
                refused: false,
                can_install: true,
            };
        }
    }

    fn apply_check_event(&mut self, channel: UpdateChannel, result: Result<Release>) {
        let current = self.updater_version();
        match result {
            Ok(release) => {
                self.updater.latest = Some(release.clone());
                self.whats_new_offer(&release);
                let behind = channel == UpdateChannel::Stable
                    && feed::is_stable_behind(&current, &release);
                self.updater.stable_behind = behind.then(|| release.clone());
                if behind {
                    eprintln!(
                        "starsync: update: stable channel: latest release {} is older than {current}",
                        release.version
                    );
                    self.updater.last_check = Some(format!(
                        "Stable is at {}, older than this test build",
                        release.version
                    ));
                    let showing_other = self
                        .updater
                        .status
                        .manifest
                        .as_ref()
                        .is_some_and(|shown| shown.version != release.version);
                    if !self.updater.installing() && showing_other {
                        self.updater.status = UpdateStatus::default();
                    }
                    return;
                }
                if !release.newer_than(&current) {
                    eprintln!(
                        "starsync: update: up to date ({current}, latest {})",
                        release.version
                    );
                    self.updater.last_check = Some("Up to date".to_owned());
                    return;
                }
                eprintln!(
                    "starsync: update: update available: {} (proto {})",
                    release.version, release.protocol
                );
                self.updater.last_check =
                    Some(format!("Update v{} available", release.version));
                if self.updater.installing() {
                    return;
                }
                let can_install = self.updater_root().is_some();
                self.updater.status = UpdateStatus {
                    phase: UpdatePhase::Available,
                    manifest: Some(release),
                    progress: None,
                    error: None,
                    refused: false,
                    can_install,
                };
            }
            Err(error) => {
                eprintln!("starsync: update: update check: {error}");
                self.updater.last_check = Some(if is_refused(error) {
                    error.to_owned()
                } else {
                    format!("Update check failed: {error}")
                });
            }
        }
    }

    fn apply_install_result(&mut self, result: Result<Installed>, tx: &mut Tx) {
        match result {
            Ok(installed) => {
                let Some(manifest) = self.updater.status.manifest.clone() else {
                    return;
                };
                eprintln!(
                    "starsync: update: updated to {} ({}, backup {})",
                    manifest.version,
                    if installed.bundle { "bundle" } else { "executable" },
                    installed
                        .backup
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "none".to_owned())
                );
                self.updater.status = UpdateStatus {
                    phase: UpdatePhase::Restarting,
                    manifest: Some(manifest.clone()),
                    progress: None,
                    error: None,
                    refused: false,
                    can_install: true,
                };
                // Keep the new version's notes for its first start
                // (`WhatsNew.installing` / beforeRestart).
                let notes = manifest.notes();
                self.settings
                    .set_whats_new_notes(&notes.to_json().to_string());
                if self.updater.restart_enabled {
                    self.restart_into_update(tx);
                }
            }
            Err(error) => {
                eprintln!("starsync: update: update failed: {error}");
                let manifest = self.updater.status.manifest.clone();
                self.updater.status = UpdateStatus {
                    phase: UpdatePhase::Failed,
                    manifest,
                    progress: None,
                    error: Some(error.to_owned()),
                    refused: is_refused(error),
                    can_install: true,
                };
            }
        }
    }

    fn restart_into_update(&mut self, tx: &mut Tx) {
        let exe = install::relaunch_executable(&self.updater_exe());
        let args = launch_args_for_restart();
        self.shutdown_own_server();
        // Release the single-instance claim before the new process starts
        // (its startup claims the same lock).
        self.instance_guard = None;
        spawn_detached(&exe, &args);
        tx.quit();
    }

    // Done is terminal. The worker may still own its sender when its
    // wake reaches the UI, and dropping it does not issue another wake.
    fn poll_check_result(&mut self) -> bool {
        let Some((generation, rx)) = self.updater.check_rx.take() else {
            return false;
        };
        if generation != self.updater.generation {
            return false;
        }
        match rx.try_recv() {
            Ok(CheckEvent::Done { channel, result }) => self.apply_check_event(channel, result),
            Err(TryRecvError::Empty) => {
                self.updater.check_rx = Some((generation, rx));
                return false;
            }
            Err(TryRecvError::Disconnected) => {
                self.updater.last_check = Some("Update check failed: the update worker stopped.".into());
            }
        }
        self.updater.check_state = UpdateCheckState::Done;
        true
    }

    /// Drain update worker events, the automatic timer, the due What's new
    /// card and the update dialog. Called every frame near the updater poll.
    pub(crate) fn poll_updater(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = self.poll_check_result();

        // -- stable-to-go-back-to results ----------------------------------
        let mut stable_result: Option<Option<Release>> = None;
        let mut stable_closed = false;
        if let Some((generation, rx)) = self.updater.stable_rx.take() {
            match rx.try_recv() {
                Ok(result) => stable_result = Some(result),
                Err(TryRecvError::Empty) => {
                    self.updater.stable_rx = Some((generation, rx));
                }
                Err(TryRecvError::Disconnected) => {
                    stable_closed = true;
                    let _ = generation;
                }
            }
        }
        if stable_result.is_some() || stable_closed {
            match stable_result {
                Some(Some(release)) => {
                    self.updater.go_back_confirm = Some(release);
                    changed = true;
                }
                Some(None) | None => {
                    self.run_update_check_now();
                    changed = true;
                }
            }
        }

        // -- install progress/results --------------------------------------
        let mut install_events = Vec::new();
        let mut install_closed = false;
        if let Some((generation, rx)) = self.updater.install_rx.take() {
            loop {
                match rx.try_recv() {
                    Ok(event) => install_events.push((generation, event)),
                    Err(TryRecvError::Empty) => {
                        self.updater.install_rx = Some((generation, rx));
                        break;
                    }
                    Err(TryRecvError::Disconnected) => {
                        install_closed = true;
                        break;
                    }
                }
            }
        }
        if !install_events.is_empty() || install_closed {
            let mut finished = false;
            for (generation, event) in install_events {
                if generation != self.updater.generation {
                    continue;
                }
                match event {
                    InstallEvent::Progress(percent) => {
                        if let Some(manifest) = self.updater.status.manifest.clone() {
                            if percent >= 100 {
                                self.updater.status = UpdateStatus {
                                    phase: UpdatePhase::Applying,
                                    manifest: Some(manifest),
                                    progress: None,
                                    error: None,
                                    refused: false,
                                    can_install: true,
                                };
                            } else {
                                self.updater.status = UpdateStatus {
                                    phase: UpdatePhase::Downloading,
                                    manifest: Some(manifest),
                                    progress: Some(f64::from(percent) / 100.0),
                                    error: None,
                                    refused: false,
                                    can_install: true,
                                };
                            }
                            changed = true;
                        }
                    }
                    InstallEvent::Installed(result) => {
                        finished = true;
                        self.apply_install_result(result, tx);
                        changed = true;
                    }
                }
            }
            if finished || install_closed {
                self.updater.install_rx = None;
                if self.updater.status.phase == UpdatePhase::Downloading
                    || self.updater.status.phase == UpdatePhase::Applying
                {
                    self.updater.status = UpdateStatus {
                        phase: UpdatePhase::Failed,
                        manifest: self.updater.status.manifest.clone(),
                        progress: None,
                        error: Some("The update worker stopped.".to_owned()),
                        refused: false,
                        can_install: true,
                    };
                    changed = true;
                }
            }
        }

        // -- automatic check on open and periodic timer --------------------
        if self.updater.auto_check_enabled {
            if self.updater.next_periodic.is_none() {
                self.updater.next_periodic = Some(now + self.updater.periodic_every);
            }
            if !self.updater.check_once_ran && self.updater.check_rx.is_none() {
                self.spawn_check(false);
                changed = true;
            } else if let Some(next) = self.updater.next_periodic {
                if now >= next && self.updater.check_rx.is_none() {
                    self.updater.next_periodic = Some(now + self.updater.periodic_every);
                    self.spawn_check(true);
                    changed = true;
                }
            }
            if self.updater.check_rx.is_none() {
                if let Some(next) = self.updater.next_periodic {
                    tx.wake_after(Duration::from_secs_f64((next - now).max(0.0)));
                }
            }
        }

        // -- What's new due card and update dialog auto-close --------------
        if self.maybe_show_whats_new() {
            changed = true;
        }
        if self.updater.dialog_open
            && (self.updater.status.phase == UpdatePhase::Idle
                || self.updater.status.manifest.is_none())
        {
            self.updater.dialog_open = false;
            changed = true;
        }
        if changed {
            // Update status arrives from a background check/worker poll
            // (unprompted): animate so the band/dialog/What's new fade in
            // and out instead of popping.
            tx.animated();
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::notes::ReleaseChanges;

    fn release(version: &str, protocol: u64, notes: &str) -> Release {
        Release {
            version: version.parse().unwrap(),
            protocol,
            notes: notes.to_owned(),
            changes: None,
            highlights: Vec::new(),
            url: "https://example.org/app".to_owned(),
            digest: "ab".repeat(32),
            bytes: 30,
            bundle: None,
        }
    }

    #[test]
    fn channel_defaults_and_downgrade_rules_match_dart() {
        assert_eq!(UpdateChannel::default_for("1.4.0-dev.3"), UpdateChannel::Dev);
        assert_eq!(UpdateChannel::default_for("1.4.0"), UpdateChannel::Stable);
        assert_eq!(UpdateChannel::default_for("0.0.0-dev"), UpdateChannel::Stable);
        assert_eq!(UpdateChannel::from_setting("dev"), Some(UpdateChannel::Dev));
        assert_eq!(UpdateChannel::from_setting("beta"), None);
        assert!(is_dev_build("1.1.3-dev.4"));
        assert!(!is_dev_build("0.0.0-dev"));
        assert!(feed::is_stable_behind("1.4.0-dev.3", &release("1.3.2", 17, "")));
        assert!(!feed::is_stable_behind("1.4.0-dev.3", &release("1.4.0", 17, "")));
        assert!(!feed::is_stable_behind("1.3.2", &release("1.3.1", 17, "")));
        assert!(!feed::is_stable_behind("1.4.0-dev.3", &release("1.4.0-dev.2", 17, "")));
        assert!(!feed::is_newer_version("1.0.0", &release("1.0.0+build7", 17, "").version));
        assert!(feed::is_newer_version("1.2.3-rc1", &release("1.2.3", 17, "").version));
        assert!(feed::is_newer_version("1.2.3-rc.2", &release("1.2.3-rc.10", 17, "").version));
    }

    #[test]
    fn dismiss_ignores_required_updates_and_installs() {
        let mut updater = Updater::default();
        updater.status = UpdateStatus {
            phase: UpdatePhase::Available,
            manifest: Some(release("2.0.0", 17, "notes")),
            can_install: true,
            ..Default::default()
        };
        // Mutable dismiss check via the same rule State uses: required
        // prevents dismissal.
        updater.dismiss();
        assert_eq!(updater.status.phase, UpdatePhase::Idle);
        let mut required = release("2.0.0", 18, "notes");
        required.protocol = 18;
        assert!(required.is_required());
        updater.status = UpdateStatus {
            phase: UpdatePhase::Available,
            manifest: Some(required),
            can_install: true,
            ..Default::default()
        };
        updater.dismiss();
        assert_eq!(updater.status.phase, UpdatePhase::Available);
        updater.status.phase = UpdatePhase::Downloading;
        updater.status.manifest = Some(release("2.0.0", 17, "notes"));
        updater.dismiss();
        assert_eq!(updater.status.phase, UpdatePhase::Downloading);
    }

    #[test]
    fn status_line_wording_covers_dev_check_available_and_failure() {
        let mut updater = Updater::default();
        updater.current_version = Some("0.0.0-dev".to_owned());
        assert_eq!(updater.status_line(), "Dev build — update checks are off");
        updater.current_version = Some("1.0.0".to_owned());
        assert_eq!(updater.status_line(), "Not checked yet");
        updater.check_state = UpdateCheckState::Checking;
        assert_eq!(updater.status_line(), "Checking…");
        updater.check_state = UpdateCheckState::Done;
        updater.last_check = Some("Up to date".to_owned());
        assert_eq!(updater.status_line(), "Up to date");
        updater.status = UpdateStatus {
            phase: UpdatePhase::Available,
            manifest: Some(release("2.0.0", 17, "")),
            can_install: true,
            ..Default::default()
        };
        assert_eq!(updater.status_line(), "Update v2.0.0 available");
        updater.status = UpdateStatus {
            phase: UpdatePhase::Failed,
            manifest: Some(release("2.0.0", 17, "")),
            error: Some("Update refused: bad checksum".to_owned()),
            refused: true,
            can_install: true,
            ..Default::default()
        };
        assert_eq!(updater.status_line(), "Update refused: bad checksum");
        updater.status.refused = false;
        assert_eq!(updater.status_line(), "Update to v2.0.0 failed");
    }

    #[test]
    fn done_finishes_check_while_sender_is_still_alive() {
        let mut state = State::default();
        let (tx, rx) = mpsc::channel();
        state.updater.check_rx = Some((state.updater.generation, rx));
        state.updater.check_state = UpdateCheckState::Checking;
        assert!(!state.poll_check_result());
        tx.send(CheckEvent::Done {
            channel: UpdateChannel::Stable,
            result: Err("fixture"),
        }).unwrap();
        assert!(state.poll_check_result());
        assert!(!state.updater.checking());
        drop(tx);
    }

    #[test]
    fn reset_drops_late_results_revokes_offer_and_leaves_installs_alone() {
        let mut updater = Updater::default();
        let (_tx, rx) = mpsc::channel();
        updater.check_rx = Some((0, rx));
        updater.status = UpdateStatus {
            phase: UpdatePhase::Available,
            manifest: Some(release("1.2.0", 17, "New release")),
            can_install: true,
            ..Default::default()
        };
        updater.last_check = Some("Update v1.2.0 available".to_owned());
        updater.latest = Some(release("1.2.0", 17, "New release"));
        updater.reset();
        assert!(!updater.busy());
        assert_eq!(updater.status.phase, UpdatePhase::Idle);
        assert!(updater.status.manifest.is_none());
        assert!(updater.latest.is_none());
        assert!(updater.last_check.is_none());

        // An install under way is not touched by a channel/config reset.
        updater.status = UpdateStatus {
            phase: UpdatePhase::Downloading,
            manifest: Some(release("1.2.0", 17, "New release")),
            progress: Some(0.4),
            can_install: true,
            ..Default::default()
        };
        updater.reset();
        assert_eq!(updater.status.phase, UpdatePhase::Downloading);
        assert_eq!(updater.status.progress, Some(0.4));
    }

    #[test]
    fn notes_offer_keeps_only_the_running_version() {
        let mut state = State::default();
        state.updater.current_version = Some("1.3.3".to_owned());
        state.settings.whats_new_seen = "1.3.2".to_owned();
        let mut manifest = release("1.3.4", 17, "Other");
        manifest.changes = Some(ReleaseChanges::default());
        state.whats_new_offer(&release("1.3.4", 17, "Other"));
        assert!(state.whatsnew_due.is_none());
        let mut current = release("1.3.3", 17, "Chat, relay");
        current.changes = Some(ReleaseChanges {
            added: vec!["A".to_owned()],
            ..Default::default()
        });
        current.highlights = vec!["H".to_owned()];
        state.whats_new_offer(&current);
        let due = state.whatsnew_due.clone().expect("due notes for this version");
        assert_eq!(due.version, "1.3.3");
        assert_eq!(due.highlights, ["H"]);
        let stored = state.whats_new_current().expect("kept notes");
        assert_eq!(stored.changes.unwrap().added, ["A"]);
        assert_eq!(state.settings.whats_new_seen, "1.3.2", "offer does not mark seen");
    }

    #[test]
    fn fresh_install_records_seen_silently_and_due_cards_wait_for_full_player() {
        let mut state = State::default();
        state.updater.current_version = Some("1.0.0".to_owned());
        state.settings.fresh_install = true;
        state.start_update_flow(true);
        assert_eq!(state.settings.whats_new_seen, "1.0.0");
        assert!(state.whatsnew_due.is_none());
        assert!(!state.whatsnew_open);
        assert!(!state.updater.auto_check_enabled, "headless tooling skips auto check");

        let mut state = State::default();
        state.updater.current_version = Some("1.0.0".to_owned());
        state.settings.whats_new_seen = "0.9.0".to_owned();
        state.settings.whats_new_notes = ReleaseNotes {
            version: "1.0.0".to_owned(),
            notes: "What changed".to_owned(),
            ..Default::default()
        }
        .to_json()
        .to_string();
        state.start_update_flow(true);
        assert_eq!(state.whatsnew_due.as_ref().unwrap().version, "1.0.0");
        // A playing full-player video holds the card; it opens once free.
        state.local_clip_mode = true;
        state.local_play = Some(crate::state::files::LocalPlay {
            path: "clip.mkv".to_owned(),
            title: "clip".to_owned(),
            watch: starsync_core::WatchSession::new(),
            runtime: 100.0,
            resume_pending: None,
            at_end: false,
        });
        state.player_mode_field = crate::state::PlayerMode::Full;
        assert!(state.update_watching_video());
        assert!(!state.maybe_show_whats_new(), "waits while the full player plays");
        assert!(state.whatsnew_due.is_some());
        assert!(!state.whatsnew_open);
        // Finished: the due card opens and marks the current version seen.
        state.local_play.as_mut().unwrap().at_end = true;
        assert!(!state.update_watching_video());
        assert!(state.maybe_show_whats_new());
        assert!(state.whatsnew_open);
        assert!(state.whatsnew_due.is_none());
        assert_eq!(state.settings.whats_new_seen, "1.0.0");
        assert!(state.whats_new_current().is_some());
    }

    #[test]
    fn required_update_note_names_protocols() {
        let required = release("2.0.0", 18, "");
        assert_eq!(
            required_update_note(&required),
            "Required update: servers on 2.0.0 speak protocol 18, this build speaks 17 and cannot join them."
        );
    }

    #[test]
    fn check_results_keep_version_floor_and_error_wording() {
        let mut state = State::default();
        state.updater.current_version = Some("1.1.0".to_owned());
        state.updater.root_override = Some(None);
        state.apply_check_event(
            UpdateChannel::Stable,
            Ok(release("1.0.9", 17, "old")),
        );
        assert_eq!(state.updater.last_check.as_deref(), Some("Up to date"));
        assert_eq!(state.updater.status.phase, UpdatePhase::Idle);
        assert!(state.updater.status.manifest.is_none());
        assert_eq!(state.updater.latest.as_ref().unwrap().version.to_string(), "1.0.9");

        state.apply_check_event(
            UpdateChannel::Stable,
            Ok(release("1.1.0+build7", 17, "same build metadata")),
        );
        assert_eq!(state.updater.last_check.as_deref(), Some("Up to date"));
        assert!(state.updater.status.manifest.is_none(), "no reinstall for build metadata");

        state.apply_check_event(
            UpdateChannel::Stable,
            Ok(release("1.2.0", 18, "required")),
        );
        assert_eq!(
            state.updater.last_check.as_deref(),
            Some("Update v1.2.0 available")
        );
        assert_eq!(state.updater.status.phase, UpdatePhase::Available);
        assert!(!state.updater.status.can_install, "stray binary cannot self-replace");
        let manifest = state.updater.status.manifest.as_ref().unwrap();
        assert!(manifest.is_required(), "protocol 18 is a required update");
        state.dismiss_update();
        assert_eq!(state.updater.status.phase, UpdatePhase::Available);

        state.apply_check_event(
            UpdateChannel::Stable,
            Err("Update refused: it is not signed by Starsync's developer"),
        );
        assert_eq!(
            state.updater.last_check.as_deref(),
            Some("Update refused: it is not signed by Starsync's developer")
        );
        state.apply_check_event(UpdateChannel::Stable, Err("No signed release feed is available for this channel."));
        assert_eq!(
            state.updater.last_check.as_deref(),
            Some("Update check failed: No signed release feed is available for this channel.")
        );
        // An install under way is never cut into by a re-check.
        state.updater.status.phase = UpdatePhase::Downloading;
        state.apply_check_event(
            UpdateChannel::Stable,
            Ok(release("1.3.0", 17, "new")),
        );
        assert_eq!(state.updater.status.phase, UpdatePhase::Downloading);
        assert_eq!(state.updater.last_check.as_deref(), Some("Update v1.3.0 available"));
    }
}
