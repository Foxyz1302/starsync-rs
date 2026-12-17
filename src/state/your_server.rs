//! App-side state for "your server": lifecycle, sharing and invites,
//! hosted-file control, navigation home/friend, and notice handling
//! (Dart `session/your_server.dart` + `session/navigation.dart`, adapted
//! to our single-threaded poll loop).
//!
//! The transport lives in `crate::your_server`; `State::poll_own_server`
//! drains its notices each poll and advances the invite/lookup clocks.

use std::sync::Arc;
use std::time::Duration;

use rune::{Tx, Waker};

use crate::state::{Place, State, SyncSide, refresh_status, wall_secs};
use crate::sync::link::Link;
use crate::sync::link::WsLink;
use crate::sync::{ConnectParams, IdentityStore};
use crate::your_server::{
    AddressKind, EmbeddedServer, HostedFile, Invite, InviteAddress, InviteReach, ServerConfig,
    ServerNotice, load_or_create_host_key, new_host_key,
};
use starsync_server_core::config::JellyfinCredential;

/// How long Invite waits for the internet address before handing out a
/// local one (the lookup goes on; `reach` and the invite follow later).
pub(crate) const PUBLIC_WAIT_SECS: f64 = 4.0;

#[derive(Clone, Debug)]
struct PendingFile {
    id: u64,
    path: String,
}

#[derive(Clone, Debug)]
struct PendingShare {
    id: u64,
    want: u16,
    secret: String,
}

#[derive(Debug)]
struct PendingInvite {
    generation: u64,
    port: u16,
    copy: bool,
    deadline: f64,
}

struct PendingLookup {
    generation: u64,
    rx: std::sync::mpsc::Receiver<Option<String>>,
    done: bool,
}

/// The app's own server state.
pub(crate) struct OwnServer {
    pub(crate) runner: Option<EmbeddedServer>,
    pub(crate) host_key: String,
    /// The bound loopback port while it runs.
    pub(crate) port: Option<u16>,
    /// Start requested and no Ready/Error yet.
    pub(crate) starting: bool,
    /// Start failed (bind/config) message.
    pub(crate) start_error: Option<String>,
    /// The invite while shared (the network listener attached).
    pub(crate) shared: Option<Invite>,
    /// Where friends can reach it while shared: the internet address
    /// (once looked up) and this machine's; `None` when not shared.
    pub(crate) reach: Option<InviteReach>,
    /// An invite or stop-sharing is under way.
    pub(crate) busy: bool,
    /// The password the server was shared with (empty: none).
    pub(crate) secret: String,
    /// Set when the server died without being stopped.
    pub(crate) crash: Option<String>,
    /// Whether a Ready should connect the client home automatically
    /// (suppressed by an explicit external auto-join and local clips).
    pub(crate) autoconnect: bool,
    /// The client asked to be on its own server as soon as it is ready.
    pub(crate) pending_home: bool,
    /// This app ever started its own server (even if it later crashed):
    /// leaving a friend returns to a new one.
    pub(crate) enabled: bool,
    /// What `/health` calls it ("Bob's server"), '' when unnamed.
    pub(crate) name: String,
    /// Settings → Party → Your server address row's invite pick
    /// (`None`: the invite's own/best address).
    pub(crate) invite_pick: Option<String>,
    /// "Other addresses" unfolded in the members card.
    pub(crate) invite_others_open: bool,
    /// Plain-words invite/share failure shown in the card / last notice.
    pub(crate) invite_error: Option<String>,
    /// Bumped by every share and unshare: an earlier lookup is dropped.
    pub(crate) share_generation: u64,
    next_id: u64,
    pending_share: Option<PendingShare>,
    pending_unshare: Option<u64>,
    pending_file: Option<PendingFile>,
    pending_invite: Option<PendingInvite>,
    pending_lookup: Option<PendingLookup>,
    lookup_result: Option<Option<String>>,
    /// Test seam: the internet lookup's answer (`None` = no address),
    /// instead of asking the real services.
    pub(crate) public_fake: Option<Option<String>>,
    error_toast: Option<String>,
}

impl Default for OwnServer {
    fn default() -> Self {
        Self {
            runner: None,
            host_key: String::new(),
            port: None,
            starting: false,
            start_error: None,
            shared: None,
            reach: None,
            busy: false,
            secret: String::new(),
            crash: None,
            autoconnect: false,
            pending_home: false,
            enabled: false,
            name: String::new(),
            invite_pick: None,
            invite_others_open: false,
            invite_error: None,
            share_generation: 0,
            next_id: 0,
            pending_share: None,
            pending_unshare: None,
            pending_file: None,
            pending_invite: None,
            pending_lookup: None,
            lookup_result: None,
            public_fake: None,
            error_toast: None,
        }
    }
}

impl OwnServer {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// The choices the members card lists for [invite] (Dart
    /// `reach?.choices ?? [(host, addressKind(host))]`).
    pub(crate) fn invite_choices(&self, invite: &Invite) -> Vec<InviteAddress> {
        match &self.reach {
            Some(reach) => reach.choices(),
            None => vec![InviteAddress {
                host: invite.host.clone(),
                kind: crate::your_server::address_kind(&invite.host),
            }],
        }
    }

    /// The address picked in the card (Dart `_picked` fallback):
    /// `invite_pick` while it names one of [choices], else the invite's.
    pub(crate) fn invite_picked(&self, invite: &Invite, choices: &[InviteAddress]) -> String {
        match &self.invite_pick {
            Some(picked) if choices.iter().any(|c| &c.host == picked) => picked.clone(),
            _ => invite.host.clone(),
        }
    }

    /// The hint the card shows for the picked address (Dart `note`).
    pub(crate) fn invite_note(
        &self,
        invite: &Invite,
        choices: &[InviteAddress],
    ) -> Option<String> {
        let picked = self.invite_picked(invite, choices);
        let kind = choices
            .iter()
            .find(|c| c.host == picked)
            .map(|c| c.kind)
            .unwrap_or_else(|| crate::your_server::address_kind(&picked));
        let reach = self.reach.as_ref();
        match kind {
            AddressKind::Public if reach.is_some_and(|r| r.forwarding()) => Some(format!(
                "Friends outside your home network need port {} forwarded to this computer.",
                invite.port
            )),
            AddressKind::Public => None,
            _ if reach.is_some_and(|r| !r.looking && r.public.is_none()) => Some(
                "Couldn't find your internet address: this link works on your home network only."
                    .to_owned(),
            ),
            _ => None,
        }
    }

    pub(crate) fn looking(&self) -> bool {
        self.reach.as_ref().is_some_and(|r| r.looking)
    }

    fn clear_sharing(&mut self) {
        self.shared = None;
        self.reach = None;
        self.busy = false;
        self.pending_invite = None;
        self.pending_lookup = None;
        self.lookup_result = None;
        self.invite_pick = None;
        self.invite_others_open = false;
        self.pending_share = None;
        self.pending_unshare = None;
        self.share_generation += 1;
    }
}

impl State {
    /// Boots the embedded own server (Dart `YourServer.start`): loopback
    /// only on a free port, config name from the profile, persisted host
    /// key under the app data dir. A no-op when one is already running.
    pub(crate) fn start_own_server(&mut self, waker: Waker) {
        if self.your_server.runner.is_some() {
            return;
        }
        let dir = self.settings.dir().map(|p| p.to_path_buf());
        let host_key = match &dir {
            Some(dir) => load_or_create_host_key(&dir.join("own-server.key")),
            None => new_host_key(),
        };
        self.your_server.host_key = host_key.clone();
        let who = self.stored_name().unwrap_or_default();
        let who = who.trim();
        let config_name = if who.is_empty() {
            "server".to_owned()
        } else {
            format!("{who}'s server")
        };
        self.your_server.name =
            if who.is_empty() { String::new() } else { config_name.clone() };
        let yt_dlp_dir = dir
            .as_ref()
            .map(|d| d.join("yt-dlp"))
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let log_dir = dir
            .as_ref()
            .map(|d| d.join("logs"))
            .map(|p| p.to_string_lossy().into_owned());
        let config = ServerConfig {
            name: config_name,
            host_key,
            yt_dlp_dir,
            log_dir,
        };
        match EmbeddedServer::start(config, waker) {
            Ok(server) => {
                self.your_server.runner = Some(server);
                self.your_server.starting = true;
                self.your_server.start_error = None;
                self.your_server.enabled = true;
            }
            Err(message) => {
                self.your_server.starting = false;
                self.your_server.start_error = Some(message.clone());
                self.your_server.error_toast =
                    Some(format!("couldn't start your server: {message}"));
                self.your_server.enabled = true;
            }
        }
    }

    /// The own server can be returned to (running, starting or crashed
    /// and restarted).
    pub(crate) fn has_own_server_home(&self) -> bool {
        self.your_server.enabled
    }

    fn default_waker(&self) -> Waker {
        self.waker.clone().unwrap_or_else(|| Arc::new(|| {}) as Waker)
    }

    /// Goes back to the own server once it is ready (restarting it if it
    /// crashed away), or stays pending until `Ready` arrives.
    pub(crate) fn go_home(&mut self) {
        if let Some(port) = self.your_server.port {
            self.connect_home(port);
            return;
        }
        if self.your_server.runner.is_none() && self.your_server.enabled {
            let waker = self.default_waker();
            self.start_own_server(waker);
        }
        if self.your_server.runner.is_some() {
            self.your_server.pending_home = true;
        } else {
            self.place = Place::None;
        }
    }

    /// Dials the loopback own server as home (Dart `goHome`): carries the
    /// host key so this member is the host, with the stored profile.
    pub(crate) fn connect_home(&mut self, port: u16) {
        self.place = Place::Home;
        self.your_server.pending_home = false;
        let who = self.stored_name().unwrap_or_default();
        let name = if who.trim().is_empty() {
            "Me".to_owned()
        } else {
            who.trim().to_owned()
        };
        let params = ConnectParams {
            host: "127.0.0.1".to_owned(),
            port,
            secret: String::new(),
            name,
        };
        let waker = self.default_waker();
        let link: Box<dyn Link> = match self.inject_link.take() {
            Some(link) => link,
            None => Box::new(WsLink::new(waker.clone())),
        };
        self.next_host_key = Some(self.your_server.host_key.clone());
        self.begin_connect_with(params, link, waker);
    }

    /// The relay logins this app offers the shared server (Dart
    /// `relayCredentialsFor`): one per linked Jellyfin account whose
    /// token is not known expired, the default account first.
    pub(crate) fn own_server_relay_credentials(&self) -> Vec<JellyfinCredential> {
        let Some(store) = &self.jellyfin_accounts else {
            return Vec::new();
        };
        let store = store.lock().unwrap_or_else(|e| e.into_inner());
        let info = store.client_info();
        let default_id = store.default_account().map(|a| a.server_id.clone());
        let mut ordered: Vec<&crate::jellyfin::JellyfinAccount> = Vec::new();
        if let Some(default) = store.default_account() {
            ordered.push(default);
        }
        for account in store.accounts() {
            if Some(&account.server_id) != default_id.as_ref() {
                ordered.push(account);
            }
        }
        ordered
            .into_iter()
            .filter(|account| !account.expired)
            .map(|account| JellyfinCredential {
                base_url: account.base_url().to_owned(),
                server_id: account.server_id.clone(),
                token: account.token.clone(),
                client: info.client.clone(),
                device: info.device.clone(),
                device_id: info.device_id.clone(),
                version: info.version.clone(),
            })
            .collect()
    }

    /// Copies [uri] to the clipboard with the invite toast (Dart
    /// `copyToClipboard(..., done: 'Invite link copied')`).
    pub(crate) fn copy_invite_uri(&mut self, tx: &mut Tx, uri: String) {
        self.last_invite_uri = Some(uri.clone());
        self.note_clipboard_copied(&uri);
        self.pasteboard.copy_text(
            tx,
            uri,
            Box::new(|s: &mut State, res, tx| {
                let text = if res.is_ok() {
                    "Invite link copied"
                } else {
                    "Couldn't copy the invite link"
                };
                s.show_toast_at(tx.clock(), text);
            }),
        );
    }

    /// The members card's copy link while in a friend's server (Dart
    /// `friendInviteLink` with the password joined with).
    pub(crate) fn copy_friend_invite(&mut self, tx: &mut Tx) {
        let Some(params) = self.sync.as_ref().and_then(|side| side.conn.params()).cloned() else {
            return;
        };
        let name = match self.recent_health.get(&crate::state::health_key(&params.host, params.port)) {
            Some(crate::state::RecentHealth::Online { name, .. }) if !name.is_empty() => {
                Some(name.clone())
            }
            _ => None,
        };
        let link = starsync_core::InviteLink {
            host: params.host,
            port: params.port,
            name,
            password: (!params.secret.is_empty()).then(|| params.secret),
        };
        self.copy_invite_uri(tx, link.to_uri());
    }

    /// Copies the shared invite's link at [host] (with the share secret).
    pub(crate) fn copy_own_invite_at(&mut self, host: &str, tx: &mut Tx) {
        let Some(invite) = self.your_server.shared.clone() else {
            return;
        };
        let uri = invite.at(host.to_owned()).link(&self.your_server.secret).to_uri();
        self.copy_invite_uri(tx, uri);
    }

    /// The members card's "Copy invite link": copies at the address the
    /// card has picked (Dart `YourInvite` copy button).
    pub(crate) fn copy_own_invite(&mut self, tx: &mut Tx) {
        let Some(invite) = self.your_server.shared.clone() else {
            return;
        };
        let choices = self.your_server.invite_choices(&invite);
        let picked = self.your_server.invite_picked(&invite, &choices);
        self.copy_own_invite_at(&picked, tx);
    }

    pub(crate) fn select_invite_address(&mut self, host: String) {
        self.your_server.invite_pick = Some(host);
    }

    pub(crate) fn toggle_invite_others(&mut self) {
        self.your_server.invite_others_open = !self.your_server.invite_others_open;
    }

    /// The strip Invite / YourInvite Invite: opens the server to friends
    /// (if not yet) and copies the invite link (Dart `inviteFriends`).
    pub(crate) fn invite_friends(&mut self, tx: &mut Tx) {
        if self.your_server.busy {
            return;
        }
        if let Some(invite) = self.your_server.shared.clone() {
            self.copy_own_invite_at(&invite.host, tx);
            return;
        }
        let want_parsed = self
            .settings
            .host_port
            .trim()
            .parse::<u32>()
            .ok()
            .unwrap_or(8080);
        let want = u16::try_from(want_parsed).unwrap_or(8080);
        let Some(runner) = &self.your_server.runner else {
            let reason = self
                .your_server
                .start_error
                .clone()
                .unwrap_or_else(|| "Bad state: your server is not running".to_owned());
            self.invite_failed(want_parsed, &reason, tx);
            return;
        };
        if self.your_server.port.is_none() {
            let reason = self
                .your_server
                .start_error
                .clone()
                .unwrap_or_else(|| "the server is starting".to_owned());
            self.invite_failed(want_parsed, &reason, tx);
            return;
        }
        let secret = self.settings.host_secret.clone();
        let jellyfin = self.own_server_relay_credentials();
        let id = self.your_server.next_id();
        self.your_server.busy = true;
        self.your_server.invite_error = None;
        self.your_server.pending_share = Some(PendingShare {
            id,
            want,
            secret,
        });
        if let Some(runner) = &self.your_server.runner {
            runner.share(id, want, self.settings.host_secret.clone(), Some(jellyfin));
        }
    }

    fn invite_failed(&mut self, want: u32, reason: &str, tx: &mut Tx) {
        let text = format!(
            "couldn't open your server on port {want}: {reason} — pick another port in Settings → Party"
        );
        self.your_server.invite_error = Some(text.clone());
        self.your_server.busy = false;
        self.show_toast_at(tx.clock(), text);
    }

    /// Requests the own server make [path] its hosted file; the swap
    /// goes up once the control reply lands (`on_hosted_file_ready`).
    pub(crate) fn request_hosted_swap(&mut self, path: &str) {
        if self.your_server.runner.is_none() || self.your_server.port.is_none() {
            self.source_note = Some("your server is not running".to_owned());
            return;
        }
        let id = self.your_server.next_id();
        self.your_server.pending_file = Some(PendingFile {
            id,
            path: path.to_owned(),
        });
        if let Some(runner) = &self.your_server.runner {
            runner.set_file(id, path.to_owned());
        }
    }

    /// Stop sharing (YourInvite's Stop sharing): closes the network
    /// listener; everyone else leaves, you and Up next stay.
    pub(crate) fn stop_own_sharing(&mut self) {
        if self.your_server.busy || self.your_server.shared.is_none() {
            return;
        }
        if self.your_server.runner.is_some() && self.your_server.shared.is_some() {
            let id = self.your_server.next_id();
            if let Some(runner) = &self.your_server.runner {
                self.your_server.busy = true;
                self.your_server.pending_unshare = Some(id);
                runner.unshare(id);
            }
        } else if self.your_server.runner.is_some() {
            // Nothing shared: just settle busy.
            self.your_server.busy = false;
        } else {
            self.your_server.clear_sharing();
        }
    }

    /// Requests the leave-confirm dialog (friend's server) or closes the
    /// player (own server), Dart `_confirmLeave`.
    pub(crate) fn request_leave(&mut self) {
        if self.place == Place::Friend {
            self.leave_confirm_open = true;
        } else {
            self.close_player();
        }
    }

    /// Drops the current sync side and resets the session surface (used
    /// by leave and by joining a friend from home). Returns whether a
    /// side was present.
    pub(crate) fn teardown_current_session(&mut self) -> bool {
        self.page_request = Default::default();
        // Session-log upload: what waits goes now (best effort).
        self.flush_diag_now();
        self.stop_source();
        self.preload = Default::default();
        if self.local_play.is_some() {
            self.checkpoint_local();
            self.local_play = None;
            self.pending_local_open = None;
        }
        self.now_playing_file = None;
        let Some(mut side) = self.sync.take() else {
            self.local_clip_mode = false;
            self.media_opened = false;
            self.tab = crate::state::ShellTab::Library;
            return false;
        };
        // The Jellyfin reporter's Stopped goes out on leave (Dart
        // stops it on swap/leave/close): enqueue it from the
        // sampled position before the side drops.
        if let Some(jf) = &mut side.jellyfin {
            let (aid, sid) = self
                .session
                .as_ref()
                .map_or((None, None), |s| s.current_track_ids());
            jf.stop_for_leave(crate::jellyfin::PlayerSnapshot {
                position: self.position,
                paused: self.paused,
                aid,
                sid,
            });
        }
        for msg in side.coord.leave() {
            side.link.send(&msg);
        }
        for intent in side.conn.cancel() {
            crate::state::apply_conn_intent(&mut side, intent);
        }
        self.identity = Some(side.conn.identity().clone());
        if let Some(params) = side.conn.params() {
            let address = if params.host.contains(':') {
                format!("[{}]:{}", params.host, params.port)
            } else {
                format!("{}:{}", params.host, params.port)
            };
            self.home_address = rune::TextEdit::new(&address);
            self.home_password = rune::TextEdit::new(&params.secret);
            self.home_name = rune::TextEdit::new(&params.name);
        }
        self.pending_out.clear();
        self.session = None;
        self.chat_count = 0;
        self.chat_open = false;
        self.chat_seen = 0;
        self.selected_member = None;
        self.person_everyone = true;
        self.profile_card_open = false;
        self.hover_card = None;
        self.picture_view = None;
        self.close_picture_picker();
        self.swap_open = false;
        self.scrub_pos = None;
        self.space_cancel();
        self.local_clip_mode = false;
        self.media_opened = false;
        self.details = None;
        self.tab = crate::state::ShellTab::Library;
        self.join_open = false;
        true
    }

    /// The host stopped sharing their server while we were in it (close
    /// code 4016): back home and say why (Dart `Navigation` effect).
    pub(crate) fn handle_friend_closed(&mut self, tx: &mut Tx) -> bool {
        // Only when the friend connection was online at some point (not
        // a join refusal shown in the join card).
        let closed = self.sync.as_ref().is_some_and(|side| {
            matches!(
                side.conn.state(),
                crate::sync::ConnState::Refused { code, .. } if code == "closed"
            )
        }) && self.place == Place::Friend;
        if !closed {
            return false;
        }
        self.teardown_current_session();
        self.place = Place::None;
        if self.has_own_server_home() {
            self.go_home();
        }
        self.show_toast_at(tx.clock(), "The host stopped sharing their server");
        true
    }

    /// Swaps a local file put up on the own server once the server's
    /// control channel answered with its hosted name/size (Dart
    /// `swapFile`'s host branch).
    fn on_hosted_file_ready(&mut self, id: u64, file: Option<HostedFile>, changed: &mut bool) {
        let Some(pending) = self.your_server.pending_file.clone() else {
            return;
        };
        if pending.id != id {
            return;
        }
        self.your_server.pending_file = None;
        let Some(file) = file else {
            self.source_note = Some("file not found — check the path".to_owned());
            *changed = true;
            return;
        };
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.swap_file_hosted(&file.name, file.size);
            self.send_msgs(msgs);
            self.note_pending_art(crate::state::art::ArtKind::FilePath(pending.path));
            *changed = true;
        }
    }

    fn on_share_done(
        &mut self,
        id: u64,
        result: Result<u16, String>,
        now: f64,
        tx: &mut Tx,
        changed: &mut bool,
    ) {
        let Some(share) = self.your_server.pending_share.clone() else {
            return;
        };
        if share.id != id {
            return;
        }
        self.your_server.pending_share = None;
        match result {
            Err(message) => {
                self.your_server.busy = false;
                self.your_server.shared = None;
                self.your_server.reach = None;
                self.your_server.pending_invite = None;
                self.your_server.pending_lookup = None;
                self.your_server.lookup_result = None;
                self.your_server.invite_error = Some(message.clone());
                let text = format!(
                    "couldn't open your server on port {}: {message} — pick another port in Settings → Party",
                    share.want
                );
                self.show_toast_at(tx.clock(), text);
                *changed = true;
            }
            Ok(bound) => {
                self.your_server.secret = share.secret.clone();
                self.your_server.share_generation += 1;
                let generation = self.your_server.share_generation;
                let local = crate::your_server::invite_addresses(&crate::your_server::machine_interfaces());
                self.your_server.reach =
                    Some(InviteReach::new(None, local.clone(), true));
                self.your_server.shared = None;
                self.your_server.pending_lookup = None;
                self.your_server.lookup_result = None;
                self.your_server.invite_pick = None;
                self.your_server.invite_others_open = false;
                match &self.your_server.public_fake {
                    Some(ip) => {
                        self.your_server.lookup_result = Some(ip.clone());
                    }
                    None => {
                        let (lookup_tx, lookup_rx) = std::sync::mpsc::channel();
                        let waker = self.default_waker();
                        let spawned = std::thread::Builder::new()
                            .name("starsync-public-ip".to_owned())
                            .spawn(move || {
                                let ip = crate::your_server::look_up_public_address();
                                let _ = lookup_tx.send(ip);
                                waker();
                            });
                        if spawned.is_ok() {
                            self.your_server.pending_lookup = Some(PendingLookup {
                                generation,
                                rx: lookup_rx,
                                done: false,
                            });
                        } else {
                            self.your_server.lookup_result = Some(None);
                        }
                    }
                }
                self.your_server.pending_invite = Some(PendingInvite {
                    generation,
                    port: bound,
                    copy: true, // the strip Invite / YourInvite both copy on success
                    deadline: now + PUBLIC_WAIT_SECS,
                });
                *changed = true;
            }
        }
    }

    fn complete_invite(
        &mut self,
        public: Option<String>,
        looking: bool,
        generation: u64,
        now: f64,
        tx: &mut Tx,
    ) {
        if generation != self.your_server.share_generation {
            return;
        }
        let Some(pending) = self.your_server.pending_invite.take() else {
            return;
        };
        let local = self
            .your_server
            .reach
            .as_ref()
            .map(|r| r.local.clone())
            .unwrap_or_default();
        let reach = InviteReach::new(public, local, looking);
        let host = reach.best().unwrap_or_else(|| "127.0.0.1".to_owned());
        let invite = Invite {
            host: host.clone(),
            port: pending.port,
            name: self.your_server.name.clone(),
            password: !self.your_server.secret.is_empty(),
            version: crate::sync::APP_VERSION.to_owned(),
            fp: None,
        };
        self.your_server.reach = Some(reach);
        self.your_server.shared = Some(invite);
        self.your_server.busy = false;
        self.your_server.invite_error = None;
        self.your_server.invite_pick = None;
        self.your_server.invite_others_open = false;
        if pending.copy {
            self.copy_own_invite_at(&host, tx);
        }
        let _ = now;
    }

    /// Drains own-server notices and advances the share/lookup clocks.
    /// Called from `poll` on the UI thread.
    pub(crate) fn poll_own_server(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        if let Some(message) = self.your_server.error_toast.take() {
            self.show_toast_at(tx.clock(), message);
            changed = true;
        }
        let mut notices = Vec::new();
        let mut disconnected = false;
        if let Some(runner) = &mut self.your_server.runner {
            let (batch, dead) = runner.poll_notices();
            notices = batch;
            disconnected = dead;
        }
        for notice in notices {
            match notice {
                ServerNotice::Ready { port } => {
                    self.your_server.port = Some(port);
                    self.your_server.starting = false;
                    self.your_server.start_error = None;
                    let should_connect = (self.your_server.autoconnect
                        || self.your_server.pending_home)
                        && self.sync.is_none()
                        && self.place != Place::Friend;
                    if should_connect {
                        self.connect_home(port);
                    }
                    changed = true;
                }
                ServerNotice::Error { message } => {
                    self.your_server.starting = false;
                    self.your_server.port = None;
                    self.your_server.start_error = Some(message.clone());
                    self.your_server.error_toast =
                        Some(format!("couldn't start your server: {message}"));
                    self.diag(&format!("your server: start failed: {message}"));
                    changed = true;
                }
                ServerNotice::Crash { message } => {
                    self.your_server.port = None;
                    self.your_server.starting = false;
                    let was_friend = self.place == Place::Friend;
                    let had_service = self.your_server.shared.is_some();
                    self.your_server.clear_sharing();
                    self.your_server.crash = Some(format!("server crashed: {message}"));
                    self.diag(&format!("your server crashed: {message}"));
                    self.show_toast_at(
                        tx.clock(),
                        format!(
                            "Your server crashed: {message} — a new one starts; anyone who was in it joins again."
                        ),
                    );
                    // The old runner's thread is gone; drop it before a restart.
                    self.your_server.runner = None;
                    if was_friend {
                        // Your server stays down while you are in a friend's;
                        // leaving theirs starts a new one.
                        changed = true;
                        continue;
                    }
                    if self.place == Place::Home || self.sync.is_some() {
                        self.teardown_current_session();
                    }
                    self.place = Place::None;
                    let _ = had_service;
                    let waker = self.default_waker();
                    self.your_server.pending_home = true;
                    self.start_own_server(waker);
                    changed = true;
                }
                ServerNotice::Stopped => {}
                ServerNotice::Log(log) => {
                    self.diag(&format!("server: {}", log.line));
                }
                ServerNotice::FileSet { id, file } => {
                    self.on_hosted_file_ready(id, file, &mut changed);
                }
                ServerNotice::ShareDone { id, result } => {
                    self.on_share_done(id, result, now, tx, &mut changed);
                }
                ServerNotice::UnshareDone { id } => {
                    if self.your_server.pending_unshare == Some(id) {
                        self.your_server.clear_sharing();
                        self.your_server.invite_error = None;
                        changed = true;
                    }
                }
            }
        }
        if disconnected && self.your_server.runner.is_some() {
            // The server thread ended without a notice it was stopped:
            // report a crash (once).
            if let Some(runner) = self.your_server.runner.take() {
                drop(runner);
            }
            if self.your_server.port.is_some() || self.your_server.starting {
                self.your_server.port = None;
                self.your_server.starting = false;
                let was_friend = self.place == Place::Friend;
                self.your_server.clear_sharing();
                let message = "the server stopped unexpectedly".to_owned();
                self.your_server.crash = Some(format!("server crashed: {message}"));
                self.show_toast_at(
                    tx.clock(),
                    format!(
                        "Your server crashed: {message} — a new one starts; anyone who was in it joins again."
                    ),
                );
                if !was_friend {
                    if self.place == Place::Home || self.place == Place::None && self.sync.is_some() {
                        self.teardown_current_session();
                    }
                    self.place = Place::None;
                    let waker = self.default_waker();
                    self.your_server.pending_home = true;
                    self.start_own_server(waker);
                }
                changed = true;
            }
        }

        // Lookup result for the current share generation.
        if let Some(lookup) = &mut self.your_server.pending_lookup {
            if !lookup.done {
                match lookup.rx.try_recv() {
                    Ok(ip) => {
                        lookup.done = true;
                        if lookup.generation == self.your_server.share_generation {
                            self.your_server.lookup_result = Some(ip);
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        lookup.done = true;
                        if lookup.generation == self.your_server.share_generation {
                            self.your_server.lookup_result = Some(None);
                        }
                    }
                }
            }
        }

        // Complete a pending invite: as soon as the lookup answers, or
        // after publicWait with a local address (the lookup keeps going).
        if self.your_server.pending_invite.is_some() {
            let deadline = self
                .your_server
                .pending_invite
                .as_ref()
                .map(|p| p.deadline)
                .unwrap_or(now);
            let generation = self
                .your_server
                .pending_invite
                .as_ref()
                .map(|p| p.generation)
                .unwrap_or(0);
            if let Some(result) = self.your_server.lookup_result.take() {
                self.complete_invite(result, false, generation, now, tx);
                changed = true;
            } else if now >= deadline {
                self.complete_invite(None, true, generation, now, tx);
                changed = true;
            }
        } else if self.your_server.shared.is_some() {
            if let Some(result) = self.your_server.lookup_result.take() {
                let generation = self
                    .your_server
                    .pending_lookup
                    .as_ref()
                    .map(|l| l.generation)
                    .unwrap_or(0);
                if generation == self.your_server.share_generation {
                    if let Some(reach) = &mut self.your_server.reach {
                        reach.looking = false;
                        reach.public = result.clone();
                    }
                    if let Some(ip) = result {
                        let best = self
                            .your_server
                            .reach
                            .as_ref()
                            .and_then(|r| r.best())
                            .unwrap_or(ip);
                        if let Some(shared) = &mut self.your_server.shared {
                            shared.host = best;
                        }
                    }
                    changed = true;
                }
            }
        }

        // Keep wakes coming while server startup/share compares or a
        // lookup deadline is ticking without a sync side waking us.
        if self.your_server.starting
            || self.your_server.pending_invite.is_some()
            || self.your_server.busy
            || self.your_server.pending_lookup.is_some()
            || self.your_server.pending_file.is_some()
        {
            tx.wake_after(Duration::from_millis(100));
        }
        if changed {
            refresh_status(self);
        }
        changed
    }

    /// App close: stop the own server (sockets closed, port freed).
    pub(crate) fn shutdown_own_server(&mut self) {
        if let Some(runner) = self.your_server.runner.take() {
            runner.shutdown(Duration::from_millis(600));
        }
        self.your_server.port = None;
        self.your_server.clear_sharing();
        let _ = wall_secs();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::settings::ConnectSettings;

    #[test]
    fn relay_credentials_order_default_first_and_skip_expired() {
        use crate::jellyfin::{AccountsStore, JellyfinAccount};

        let mut store = AccountsStore::ephemeral();
        let account = |id: &str, expired: bool| JellyfinAccount {
            server_id: id.to_owned(),
            server_name: String::new(),
            server_version: String::new(),
            urls: vec![format!("http://{id}.example")],
            user_id: "u".to_owned(),
            user_name: "user".to_owned(),
            user_image_tag: None,
            token: format!("tok-{id}"),
            expired,
        };
        store.upsert(account("a", false));
        store.upsert(account("b", false));
        store.upsert(account("c", true));
        store.set_default("b");

        let mut state = State::default();
        state.jellyfin_accounts = Some(Arc::new(std::sync::Mutex::new(store)));
        let creds = state.own_server_relay_credentials();
        assert_eq!(
            creds.iter().map(|c| c.server_id.as_str()).collect::<Vec<_>>(),
            vec!["b", "a"],
            "default first, expired skipped"
        );
        assert_eq!(creds[0].base_url, "http://b.example");
        assert_eq!(creds[0].token, "tok-b");
        let info = state
            .jellyfin_accounts
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .client_info();
        assert_eq!(creds[0].client, info.client);
        assert_eq!(creds[0].device_id, info.device_id);
    }

    #[test]
    fn invite_card_picks_note_and_forwarding_hint() {
        let mut own = OwnServer::default();
        let mut invite = Invite::new("203.0.113.7", 8080);
        invite.name = "Bob's server".to_owned();
        invite.password = true;
        own.reach = Some(InviteReach::new(
            Some("203.0.113.7".to_owned()),
            vec!["192.168.1.20".to_owned(), "100.64.1.2".to_owned()],
            false,
        ));
        let choices = own.invite_choices(&invite);
        assert_eq!(own.invite_picked(&invite, &choices), "203.0.113.7");
        assert_eq!(
            own.invite_note(&invite, &choices).as_deref(),
            Some("Friends outside your home network need port 8080 forwarded to this computer.")
        );
        own.invite_pick = Some("192.168.1.20".to_owned());
        let picked = own.invite_picked(&invite, &choices);
        assert_eq!(picked, "192.168.1.20");
        // Local picked and no public known: no internet address note.
        own.reach = Some(InviteReach::new(
            None,
            vec!["192.168.1.20".to_owned()],
            false,
        ));
        assert_eq!(
            own.invite_note(&invite, &choices).as_deref(),
            Some("Couldn't find your internet address: this link works on your home network only.")
        );
        // Looking: no note yet.
        own.reach = Some(InviteReach::new(None, vec!["192.168.1.20".to_owned()], true));
        assert_eq!(own.invite_note(&invite, &choices), None);
        // Picked host no longer in choices falls back to the invite's.
        own.reach = Some(InviteReach::new(
            Some("203.0.113.7".to_owned()),
            vec!["192.168.1.20".to_owned()],
            false,
        ));
        own.invite_pick = Some("100.64.1.2".to_owned());
        let fresh = own.invite_choices(&invite);
        assert_eq!(own.invite_picked(&invite, &fresh), "203.0.113.7");
        // No reach: choices is just the invite's address.
        own.reach = None;
        let fallback = own.invite_choices(&invite);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].kind, AddressKind::Public);
    }

    #[test]
    fn start_own_server_config_names_profile_or_server() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = ConnectSettings::load(dir.path().join("settings.txt"));
        settings.name = "Bob".to_owned();
        let mut state = State::default();
        state.settings = settings;
        let waker: Waker = Arc::new(|| {});
        state.start_own_server(waker);
        assert_eq!(state.your_server.name, "Bob's server");
        assert!(state.your_server.host_key.len() == 32);
        let key_path = dir.path().join("own-server.key");
        assert!(key_path.is_file(), "host key persisted in the data dir");

        let mut bare = State::default();
        bare.settings = ConnectSettings::load(dir.path().join("settings2.txt"));
        bare.start_own_server(Arc::new(|| {}));
        // No profile name: health name is "server" and the invite is unnamed.
        assert_eq!(bare.your_server.name, "");
        assert!(!bare.your_server.host_key.is_empty());
    }
}
