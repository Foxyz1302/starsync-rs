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

use crate::state::{Place, State, refresh_status};
use crate::sync::link::Link;
use crate::sync::link::WsLink;
use crate::sync::ConnectParams;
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
    pub(crate) fn set_queue_simultaneous(&mut self, on: bool) {
        self.settings.set_queue_simultaneous(on);
        if let Some(runner) = &self.your_server.runner {
            runner.set_queue_simultaneous(on);
        }
    }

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
        if self.your_server.runner.is_none() {
            let reason = self
                .your_server
                .start_error
                .clone()
                .unwrap_or_else(|| "Bad state: your server is not running".to_owned());
            self.invite_failed(want_parsed, &reason, tx);
            return;
        }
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
        self.cancel_jellyfin_link_swap();
        self.close_room_watch();
        self.room_captions = Default::default();
        self.page_request = Default::default();
        self.jf_queue = Default::default();
        self.jf_playable.clear();
        if self.link_queue_pending {
            self.link_queue_pending = false;
            self.link_busy = false;
        }
        // Session-log upload: what waits goes now (best effort).
        self.flush_diag_now();
        self.close_problem();
        self.diag_uploader.end_session_marks(self.diag_inflight.as_mut());
        self.stop_source();
        self.preload = Default::default();
        self.queue_web_art = None;
        self.queue_add_pending = None;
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

    /// Closing the join card after a refused join (or a join cancelled by
    /// closing it) brings the client back to its own server instead of
    /// leaving it offline (Dart Navigation.join failure -> goHome).
    pub(crate) fn maybe_return_home_after_join(&mut self) -> bool {
        if self.place != Place::None
            || self.join_open
            || self.offer.is_some()
            || self.local_clip_mode
            || self.your_server.pending_home
            || !self.your_server.enabled
            || self.your_server.start_error.is_some()
            || (self.your_server.runner.is_none() && self.your_server.port.is_none())
        {
            return false;
        }
        let offline = match self.sync.as_ref().map(|side| side.conn.state()) {
            None => true,
            Some(crate::sync::ConnState::Refused { .. })
            | Some(crate::sync::ConnState::Closed) => true,
            _ => false,
        };
        if !offline {
            return false;
        }
        self.go_home();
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
        let ref_ = self.matched_file_ref(&pending.path);
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.swap_file_hosted(&file.name, file.size, ref_);
            self.send_msgs(msgs);
            self.expect_hosted_watch(pending.path.clone(), file.name.clone(), file.size);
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
                    if let Some(runner) = &self.your_server.runner {
                        runner.set_queue_simultaneous(self.settings.queue_simultaneous);
                    }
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
                self.complete_invite(result, false, generation, tx);
                changed = true;
            } else if now >= deadline {
                self.complete_invite(None, true, generation, tx);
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

    /// App close: sends a bye to whichever server the client is in, then
    /// stops the own server (sockets closed, port freed).
    pub(crate) fn shutdown_own_server(&mut self) {
        if let Some(mut side) = self.sync.take() {
            self.stop_source();
            for msg in side.coord.leave() {
                side.link.send(&msg);
            }
            for intent in side.conn.cancel() {
                crate::state::apply_conn_intent(&mut side, intent);
            }
            self.identity = Some(side.conn.identity().clone());
        }
        if let Some(runner) = self.your_server.runner.take() {
            runner.shutdown(Duration::from_millis(600));
        }
        self.your_server.port = None;
        self.your_server.clear_sharing();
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

    // -- loopback end-to-end tests (real embedded server + real client) ----

    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration as StdDuration, Instant};

    use rune::{Env, Runtime};
    use tungstenite::protocol::{Message, WebSocket};
    use tungstenite::protocol::CloseFrame;

    #[test]
    fn teardown_discards_a_pending_jellyfin_link_without_reusing_its_generation() {
        let mut state = State::default();
        state.jf_link_seq = 7;
        state.jf_link_pending = Some(crate::state::JfLinkPending {
            generation: 7,
            url: "https://example.invalid/item".into(),
            server_id: None,
            link: starsync_core::JellyfinLink {
                base_url: "https://example.invalid".into(),
                item_id: "ep1".into(),
                server_id: None,
            },
        });
        state.link_busy = true;
        state.probe_from_library = true;
        state.teardown_current_session();
        assert!(state.jf_link_pending.is_none());
        assert!(!state.link_busy && !state.probe_from_library);
        assert_eq!(state.jf_link_seq, 7);
    }

    fn own_state(name: &str) -> (tempfile::TempDir, State, Waker) {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = ConnectSettings::load(dir.path().join("settings.txt"));
        settings.name = name.to_owned();
        settings.host_port = free_port().to_string();
        let mut state = State::default();
        state.settings = settings;
        state.identity = Some(crate::sync::IdentityStore::load(dir.path().join("identity.txt")));
        state.no_player = true;
        let waker: Waker = Arc::new(|| {});
        state.waker = Some(waker.clone());
        state.your_server.autoconnect = true;
        state.start_own_server(waker.clone());
        (dir, state, waker)
    }

    fn own_runtime(state: State) -> Runtime<State> {
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(state, crate::view::view, (1280.0, 720.0), env);
        rt.poll = Some(crate::poll);
        rt.on_key = Some(crate::on_key);
        rt.frame(0.0);
        rt
    }

    fn pump_until(
        rt: &mut Runtime<State>,
        timeout_ms: u64,
        what: &str,
        mut condition: impl FnMut(&State) -> bool,
    ) {
        let deadline = Instant::now() + StdDuration::from_millis(timeout_ms);
        loop {
            rt.frame(1.0 / 60.0);
            if condition(&rt.state) {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for {what} (place={:?}, port={:?}, shared={:?}, busy={}, sync={}, conn={:?})",
                    rt.state.place,
                    rt.state.your_server.port,
                    rt.state.your_server.shared.as_ref().map(|i| i.address()),
                    rt.state.your_server.busy,
                    rt.state.sync.is_some(),
                    rt.state.sync.as_ref().map(|s| s.conn.state().label()),
                );
            }
            std::thread::sleep(StdDuration::from_millis(10));
        }
    }

    fn wait_home_online(rt: &mut Runtime<State>) {
        pump_until(rt, 5000, "home online", |s| {
            s.place == Place::Home
                && s.your_server.port.is_some()
                && s.sync.as_ref().is_some_and(|side| {
                    side.conn.state().online()
                        && !side.coord.own_member_id().is_empty()
                        && side.coord.last_state().is_some()
                })
        });
    }

    fn tap(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is mounted"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
    }

    fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    fn http_request(port: u16, path: &str, range: Option<&str>) -> (u16, String, Vec<u8>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(StdDuration::from_secs(3))).unwrap();
        let mut request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
        if let Some(range) = range {
            request.push_str(&format!("Range: {range}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("http header end");
        let head = String::from_utf8_lossy(&raw[..split]).into_owned();
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, head, raw[split + 4..].to_vec())
    }

    fn url_encode_name(name: &str) -> String {
        let mut out = String::new();
        for byte in name.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
        out
    }

    struct RawClient {
        sock: WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
        inbox: Vec<serde_json::Value>,
        token: String,
        member_id: String,
    }

    impl RawClient {
        fn connect(port: u16, name: &str, secret: &str) -> RawClient {
            let url = format!("ws://127.0.0.1:{port}/sync");
            let (sock, _) = tungstenite::connect(url.as_str()).expect("raw websocket connect");
            if let tungstenite::stream::MaybeTlsStream::Plain(stream) = sock.get_ref() {
                stream
                    .set_read_timeout(Some(StdDuration::from_millis(100)))
                    .unwrap();
            }
            let mut client = RawClient {
                sock,
                inbox: Vec::new(),
                token: String::new(),
                member_id: String::new(),
            };
            client.send(serde_json::json!({
                "t": "hello",
                "protoMin": 17,
                "proto": 17,
                "secret": secret,
                "user": {"name": name, "avatar": ""},
                "media": {},
                "client": format!("{:0>22}", name),
                "seq": 1,
                "app": crate::sync::APP_VERSION,
                "platform": "linux",
                "caps": {"source": true, "resolve": true, "jellyfin": false},
            }));
            let welcome = client
                .wait_for(StdDuration::from_secs(3), |v| v.get("t").and_then(|t| t.as_str()) == Some("welcome"))
                .expect("raw welcome");
            client.token = welcome["token"].as_str().unwrap_or_default().to_owned();
            client.member_id = welcome["memberId"].as_str().unwrap_or_default().to_owned();
            client
        }

        fn send(&mut self, value: serde_json::Value) {
            self.sock
                .write(Message::Text(value.to_string().into()))
                .unwrap();
            self.sock.flush().unwrap();
        }

        fn wait_for(
            &mut self,
            timeout: StdDuration,
            mut matches: impl FnMut(&serde_json::Value) -> bool,
        ) -> Option<serde_json::Value> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(index) = self.inbox.iter().position(|v| matches(v)) {
                    return Some(self.inbox.remove(index));
                }
                if Instant::now() >= deadline {
                    return None;
                }
                match self.sock.read() {
                    Ok(Message::Text(text)) => {
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text.as_str()) {
                            self.inbox.push(value);
                        }
                    }
                    Ok(Message::Close(_)) => return None,
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(e))
                        if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(_) => return None,
                }
            }
        }

        fn wait_state(
            &mut self,
            timeout: StdDuration,
            mut matches: impl FnMut(&serde_json::Value) -> bool,
        ) -> serde_json::Value {
            self.wait_for(timeout, |v| {
                v.get("t").and_then(|t| t.as_str()) == Some("state") && matches(v)
            })
            .expect("state frame")
        }

        /// Reads until the server closes the socket; returns the close code.
        fn wait_close(&mut self, timeout: StdDuration) -> Option<u16> {
            let deadline = Instant::now() + timeout;
            loop {
                if Instant::now() >= deadline {
                    return None;
                }
                match self.sock.read() {
                    Ok(Message::Close(frame)) => {
                        return Some(frame.map(|CloseFrame { code, .. }| u16::from(code)).unwrap_or(0));
                    }
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(e))
                        if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(_) => return Some(0),
                }
            }
        }
    }

    #[test]
    #[ignore = "uses ffmpeg, two mpv clients and an embedded room"]
    fn local_queue_drag_reorders_for_both_clients_and_plays_new_head() {
        let (dir, mut state, _) = own_state("Owner");
        let first = dir.path().join("Start.mkv");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25",
                "-f", "lavfi", "-i", "sine=frequency=440", "-t", "14", "-c:v", "mpeg4", "-c:a", "aac"])
            .arg(&first).status().unwrap().success());
        state.no_player = false;
        let mut owner = own_runtime(state);
        wait_home_online(&mut owner);
        let port = owner.state.your_server.port.unwrap();
        let (_guest_dir, mut state, _) = own_state("Guest");
        state.no_player = false;
        let mut guest = own_runtime(state);
        wait_home_online(&mut guest);
        guest.update(|s, _| {
            s.join_address = rune::TextEdit::new("127.0.0.1");
            s.join_port = rune::TextEdit::new(port.to_string());
            s.join_password = rune::TextEdit::new("");
            s.join_open = true;
            s.connect_from_join();
        });
        pump_until(&mut guest, 6000, "join owner", |s| s.place == Place::Friend
            && !s.join_open && s.sync.as_ref().is_some_and(|side| !side.coord.is_alone()));
        owner.update(|s, _| s.swap_file_path(&first));
        fn room(rt: &Runtime<State>) -> &starsync_core::StateBroadcast {
            rt.state.sync.as_ref().unwrap().coord.last_state().unwrap()
        }
        let wait = |a: &mut Runtime<State>, b: &mut Runtime<State>, title: &str, order: &[&str]| {
            let deadline = Instant::now() + StdDuration::from_secs(12);
            loop {
                a.frame(1. / 60.);
                b.frame(1. / 60.);
                if [&*a, &*b].iter().all(|rt| {
                    let r = room(rt);
                    r.media.as_ref().is_some_and(|m| m.name == title)
                        && r.queue.iter().map(|q| q.media.name.as_str()).eq(order.iter().copied())
                        && rt.state.session.as_ref().is_some_and(|p| p.has_frame())
                }) { break; }
                assert!(Instant::now() < deadline, "waiting for {title} with {order:?}");
                std::thread::sleep(StdDuration::from_millis(15));
            }
        };
        wait(&mut owner, &mut guest, "Start.mkv", &[]);
        let names = ["Red.mkv", "Blue.mkv", "Gold.mkv"];
        for name in names {
            let file = dir.path().join(name);
            std::fs::copy(&first, &file).unwrap();
            owner.update(|s, tx| s.add_file_to_queue(file.to_str().unwrap(), false, tx.clock()).unwrap());
        }
        wait(&mut owner, &mut guest, "Start.mkv", &names);
        tap(&mut guest, "up-next-button");
        let drag = |rt: &mut Runtime<State>, from: usize, to: usize| {
            let q = &room(rt).queue;
            let (x, y) = rt.find(&format!("queue-grip-{}", q[from].id)).unwrap();
            let (end_x, end_y) = rt.find(&format!("queue-row-{}", q[to].id)).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_move(x + 10., y);
            rt.pointer_move(end_x, end_y);
            rt.frame(0.);
            assert!(rt.find("queue-insertion").is_some());
            rt.pointer_up(end_x, end_y);
            rt.frame(0.);
            assert!(rt.find("queue-insertion").is_none());
        };
        drag(&mut guest, 2, 0);
        wait(&mut owner, &mut guest, "Start.mkv", &["Gold.mkv", "Red.mkv", "Blue.mkv"]);
        drag(&mut guest, 0, 1);
        wait(&mut owner, &mut guest, "Start.mkv", &["Red.mkv", "Gold.mkv", "Blue.mkv"]);
        drag(&mut guest, 0, 2);
        wait(&mut owner, &mut guest, "Start.mkv", &["Gold.mkv", "Blue.mkv", "Red.mkv"]);
        owner.update(|s, _| assert!(s.play_next()));
        wait(&mut owner, &mut guest, "Gold.mkv", &["Blue.mkv", "Red.mkv"]);
        owner.update(|s, _| s.toggle_play_group());
        let deadline = Instant::now() + StdDuration::from_secs(6);
        while [&owner, &guest].iter().any(|rt| {
            rt.state.session.as_ref().and_then(|p| p.position()).unwrap_or_default() < 0.5
        }) {
            owner.frame(1. / 60.);
            guest.frame(1. / 60.);
            assert!(Instant::now() < deadline, "both players should advance");
            std::thread::sleep(StdDuration::from_millis(15));
        }
        guest.state.shutdown_own_server();
        owner.state.shutdown_own_server();
    }

    #[test]
    fn own_server_client_boots_home_hosts_with_crown_and_cleans_up() {
        let (dir, state, _waker) = own_state("Bob");
        let mut rt = own_runtime(state);
        wait_home_online(&mut rt);
        let port = rt.state.your_server.port.unwrap();
        assert!(rt.state.room_captions.enabled(), "embedded server negotiated live captions");
        assert!(dir.path().join("own-server.key").is_file(), "host key in the data dir");
        // /health is the profile's server name.
        let health = crate::sync::probe_health_full("127.0.0.1", port).expect("health");
        assert_eq!(health.name, "Bob's server");
        assert_eq!(health.viewers, 1);
        // Our member is the host (crown) and carried the stored profile name.
        let side = rt.state.sync.as_ref().unwrap();
        let own_id = side.coord.own_member_id().to_owned();
        let state = side.coord.last_state().unwrap();
        let me = state.members.iter().find(|m| m.id == own_id).expect("own member");
        assert!(me.host, "host key marks this member host");
        assert_eq!(me.name, "Bob");
        assert!(rt.find("host-crown").is_some(), "strip own avatar wears the crown");
        assert!(rt.find("strip-invite").is_some(), "Invite on your own server");
        assert!(rt.find("strip-leave").is_none(), "no Leave at home");
        assert!(rt.find("sharing-chip").is_none(), "not shared yet");
        assert!(rt.find("strip-join").is_some(), "Join a friend available");
        // App close stops the server: port closed, health fails, runner gone.
        rt.state.shutdown_own_server();
        assert!(rt.state.your_server.runner.is_none());
        assert!(rt.state.your_server.port.is_none());
        let deadline = Instant::now() + StdDuration::from_secs(3);
        loop {
            if crate::sync::probe_health_full("127.0.0.1", port).is_err() {
                break;
            }
            assert!(Instant::now() < deadline, "server stopped listening after shutdown");
            std::thread::sleep(StdDuration::from_millis(20));
        }
    }

    #[test]
    #[ignore = "uses ffmpeg and two mpv sessions"]
    fn local_hosted_episode_plays_its_continuation() {
        hosted_episode(false);
    }

    #[test]
    #[ignore = "uses ffmpeg, two mpv clients and an embedded room"]
    fn local_radial_next_episode() {
        hosted_episode(true);
    }

    fn hosted_episode(radial: bool) {
        let (dir, mut state, _) = own_state("Owner");
        let first = dir.path().join("Orion - 01.mkv");
        let next = dir.path().join("Orion - 02.mkv");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25",
                "-f", "lavfi", "-i", "sine=frequency=440", "-t", "14", "-c:v", "mpeg4", "-c:a", "aac"])
            .arg(&first).status().unwrap().success());
        std::fs::copy(&first, &next).unwrap();
        state.no_player = false;
        let mut owner = own_runtime(state);
        wait_home_online(&mut owner);
        let port = owner.state.your_server.port.unwrap();
        let (_viewer_dir, mut state, _) = own_state("Viewer");
        state.no_player = false;
        let mut viewer = own_runtime(state);
        wait_home_online(&mut viewer);
        viewer.update(|s, _| {
            s.join_address = rune::TextEdit::new("127.0.0.1");
            s.join_port = rune::TextEdit::new(port.to_string());
            s.join_password = rune::TextEdit::new("");
            s.join_open = true;
            s.connect_from_join();
        });
        pump_until(&mut viewer, 6000, "join owner", |s| s.place == Place::Friend
            && !s.join_open && s.sync.as_ref().is_some_and(|side| !side.coord.is_alone()));
        owner.update(|s, _| s.swap_file_path(&first));
        let deadline = Instant::now() + StdDuration::from_secs(22);
        let mut promoted = false;
        loop {
            owner.frame(1. / 60.);
            viewer.frame(1. / 60.);
            let room = viewer.state.sync.as_ref().unwrap().coord.last_state().unwrap();
            let ready = [&owner, &viewer].iter().all(|r| {
                r.state.session.as_ref().is_some_and(|p| p.position().is_some())
            });
            if !promoted && ready && room.queue.len() == 1 && viewer.state.preload.test_ready() {
                assert!(room.media.as_ref().unwrap().relay.is_none());
                assert!(room.queue[0].auto);
                assert_eq!(room.queue[0].media.name, "Orion - 02.mkv");
                if radial {
                    let (x, y) = owner.find("video-area").unwrap();
                    owner.secondary_down(x, y);
                    for _ in 0..12 { owner.frame(1. / 60.); }
                    assert!(owner.find("player-radial").is_some());
                    owner.pointer_move(x + 78., y);
                    owner.frame(0.);
                    owner.secondary_up(x + 78., y);
                    owner.frame(0.);
                    assert!(owner.find("player-radial").is_none());
                } else {
                    let id = room.queue[0].id.clone();
                    owner.update(|s, _| s.play_queue_item(&id));
                }
                promoted = true;
            } else if promoted && ready && viewer.state.preload.promotions == 1 {
                assert_eq!(room.media.as_ref().unwrap().name, "Orion - 02.mkv");
                assert!(room.queue.is_empty());
                let player = viewer.state.session.as_mut().unwrap();
                assert!(player.tracks().iter().any(|t| t.ty == mpv_session::TrackKind::Audio));
                player.seek(6.);
                player.play();
                while !player.has_frame() || player.position().unwrap_or_default() < 6.5 {
                    player.poll();
                    assert!(Instant::now() < deadline && player.take_error().is_none());
                    std::thread::sleep(StdDuration::from_millis(15));
                }
                break;
            }
            assert!(Instant::now() < deadline, "hosted playback stalled, promoted={promoted}");
            std::thread::sleep(StdDuration::from_millis(15));
        }
    }

    #[test]
    fn hosted_episode_continues_across_a_gap_and_respects_clear() {
        let (dir, state, _) = own_state("Alice");
        let mut rt = own_runtime(state);
        wait_home_online(&mut rt);
        let mut guest = RawClient::connect(rt.state.your_server.port.unwrap(), "Guest", "");
        let episode = |n| dir.path().join(format!("Orion - {n:02}.mkv"));
        for n in [1, 3, 4] {
            std::fs::write(episode(n), vec![n; 4096]).unwrap();
        }
        rt.update(|s, _| s.swap_file_path(&episode(1)));
        pump_until(&mut rt, 5000, "hosted continuation", |s| {
            s.sync.as_ref().unwrap().coord.last_state().unwrap().queue.len() == 1
        });
        let room = guest.wait_state(StdDuration::from_secs(3), |v| v["queue"][0]["auto"] == true);
        assert_eq!(room["media"]["name"], "Orion - 01.mkv");
        assert!(room["media"].get("relay").is_none());
        let row = &room["queue"][0];
        assert_eq!(row["media"]["name"], "Orion - 03.mkv");
        assert!(row["sub"].as_str().unwrap().contains("skips"));
        assert!(!room.to_string().contains(dir.path().to_str().unwrap()));
        rt.update(|s, _| s.play_queue_item(row["id"].as_str().unwrap()));
        pump_until(&mut rt, 5000, "relayed follow-up", |s| {
            let room = s.sync.as_ref().unwrap().coord.last_state().unwrap();
            room.media.as_ref().is_some_and(|m| m.name == "Orion - 03.mkv")
                && room.queue.len() == 1 && room.queue[0].media.name == "Orion - 04.mkv"
        });
        rt.update(|s, _| s.clear_queue_continuation());
        pump_until(&mut rt, 5000, "clear", |s| {
            s.sync.as_ref().unwrap().coord.last_state().unwrap().queue.is_empty()
        });
        rt.update(|s, _| {
            s.settings.set_auto_advance(false);
            s.swap_file_path(&episode(1));
        });
        pump_until(&mut rt, 5000, "auto off", |s| {
            let room = s.sync.as_ref().unwrap().coord.last_state().unwrap();
            room.media.as_ref().is_some_and(|m| m.name == "Orion - 01.mkv") && room.queue.is_empty()
        });
    }

    #[test]
    fn own_server_hosted_file_swap_streams_to_a_second_client() {
        let (dir, state, _waker) = own_state("Alice");
        let mut rt = own_runtime(state);
        wait_home_online(&mut rt);
        let port = rt.state.your_server.port.unwrap();
        let bytes: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let file_name = "ep 2.mkv";
        let path = dir.path().join(file_name);
        std::fs::write(&path, &bytes).unwrap();
        let path_for_queue = path.to_string_lossy().into_owned();
        rt.update(|s, _tx| {
            s.no_player = true;
            s.swap_file_path(&path);
        });
        pump_until(&mut rt, 5000, "hosted swap state", |s| {
            s.sync
                .as_ref()
                .and_then(|side| side.coord.last_state())
                .and_then(|st| st.media.as_ref())
                .is_some_and(|m| m.name == file_name && m.size == bytes.len() as i64 && m.relay.is_none() && m.url.is_none())
        });
        pump_until(&mut rt, 5000, "own file swap settled", |s| {
            s.your_server.pending_file.is_none()
        });
        // Second loopback client joins and sees the hosted media state.
        let mut guest = RawClient::connect(port, "Guest", "");
        let guest_state = guest.wait_state(StdDuration::from_secs(3), |v| {
            v.get("media")
                .and_then(|m| m.get("name"))
                .and_then(|n| n.as_str())
                == Some(file_name)
        });
        assert_eq!(guest_state["media"]["size"], bytes.len() as i64);
        assert!(guest_state["media"].get("url").is_none(), "hosted file has no url in state");
        assert!(guest_state["media"].get("relay").is_none(), "hosted file is not relayed");
        // Fetch the hosted file from the server with a Range.
        // Use our member token to build the /m path (the server serves the
        // hosted file to any member token).
        let own_token = rt.state.sync.as_ref().unwrap().coord.own_token().to_owned();
        let path = format!("/m/default/{}/{}", own_token, url_encode_name(file_name));
        let (status, head, body) = http_request(port, &path, Some("bytes=10-19"));
        assert_eq!(status, 206, "range served: {head}");
        assert!(head.to_ascii_lowercase().contains(&format!("content-range: bytes 10-19/{}", bytes.len())), "{head}");
        assert_eq!(body, &bytes[10..20]);
        // Full file too.
        let (status, _, full) = http_request(port, &path, None);
        assert_eq!(status, 200);
        assert_eq!(full, bytes);
        // Own state also carries the media name (media id assigned) and the
        // room is no longer alone.
        let side = rt.state.sync.as_ref().unwrap();
        assert!(side.coord.last_state().unwrap().media.is_some());
        pump_until(&mut rt, 3000, "no longer alone", |s| {
            s.sync.as_ref().is_some_and(|side| !side.coord.is_alone())
        });

        // Chat goes through the own server to the guest.
        rt.update(|s, _tx| {
            s.chat_draft = rune::TextEdit::new("hello room");
            s.send_chat_draft();
        });
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            guest
                .wait_for(StdDuration::from_secs(3), |v| {
                    v.get("t").and_then(|t| t.as_str()) == Some("chat")
                        && v.get("text").and_then(|t| t.as_str()) == Some("hello room")
                })
                .is_some(),
            "guest received chat through the own server"
        );
        // Presence: BRB reaches the guest.
        rt.update(|s, _tx| {
            if let Some(side) = &mut s.sync {
                let msgs = side.coord.set_brb(true, false);
                s.send_msgs(msgs);
            }
        });
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            guest
                .wait_for(StdDuration::from_secs(3), |v| {
                    v.get("t").and_then(|t| t.as_str()) == Some("state")
                        && v.get("members").and_then(|m| m.as_array()).is_some_and(|members| {
                            members.iter().any(|m| {
                                m.get("name").and_then(|n| n.as_str()) == Some("Alice")
                                    && m.get("presence").and_then(|p| p.as_str()) == Some("brb")
                            })
                        })
                })
                .is_some(),
            "guest saw host BRB presence"
        );
        // Up next: adding a local file to the queue shows up in the state.
        rt.update(|s, tx| {
            let _ = s.add_file_to_queue(&path_for_queue, false, tx.clock());
        });
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            guest
                .wait_for(StdDuration::from_secs(3), |v| {
                    v.get("t").and_then(|t| t.as_str()) == Some("state")
                        && v.get("queue")
                            .and_then(|q| q.as_array())
                            .is_some_and(|q| q.len() == 1)
                })
                .is_some(),
            "guest saw the Up next item added through the own server"
        );
        drop(guest);
        rt.state.shutdown_own_server();
    }

    #[test]
    fn own_server_share_invite_copies_lists_addresses_and_unshares() {
        let (_dir, state, _waker) = own_state("Alice");
        let share_port: u16 = free_port();
        let mut state = state;
        state.settings.host_port = share_port.to_string();
        state.settings.host_secret = "pw".to_owned();
        // Deterministic internet lookup: no public address.
        state.your_server.public_fake = Some(None);
        let mut rt = own_runtime(state);
        wait_home_online(&mut rt);
        assert!(rt.state.your_server.port.is_some());

        // Invite from the strip: opens the configured port and copies the link.
        tap(&mut rt, "strip-invite");
        pump_until(&mut rt, 5000, "share completed", |s| {
            s.your_server.shared.is_some() && !s.your_server.busy
        });
        let shared = rt.state.your_server.shared.clone().unwrap();
        assert_eq!(shared.port, share_port);
        assert_eq!(shared.name, "Alice's server");
        assert!(shared.password);
        assert!(!rt.state.your_server.looking(), "lookup answered (none)");
        let uri = rt.state.last_invite_uri.clone().expect("invite link copied");
        let link = starsync_core::InviteLink::parse(&uri).expect("invite link parses");
        assert_eq!(link.port, share_port);
        assert_eq!(link.password.as_deref(), Some("pw"));
        assert_eq!(link.name.as_deref(), Some("Alice's server"));
        assert_eq!(uri, shared.link("pw").to_uri());
        let write = rt.take_copy_request().expect("copy queued");
        assert_eq!(write.content().text(), uri);
        let id = write.id().expect("completion id");
        assert!(rt.complete_copy(id, Ok(())));
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Invite link copied")
        );
        // Alone at home while shared: the Sharing chip shows the port; click
        // opens the members card with YourInvite's controls.
        assert!(rt.find("sharing-chip").is_some(), "sharing chip in the strip");
        tap(&mut rt, "sharing-chip");
        assert!(rt.state.members_open, "chip opens the members card");
        assert!(rt.find("members-card").is_some());
        assert!(rt.find("your-invite").is_some(), "YourInvite mounted");
        assert!(rt.find("copy-invite").is_some(), "Copy invite link button");
        assert!(rt.find("stop-sharing").is_some(), "Stop sharing button");
        assert!(
            rt.find("invite-note").is_some(),
            "no-internet hint shown when lookup found none"
        );
        // Other addresses expand when more than one address exists; with a
        // single address (or none) the toggle is absent like Dart.
        let choices = rt
            .state
            .your_server
            .invite_choices(&rt.state.your_server.shared.clone().unwrap());
        assert_eq!(rt.find("invite-other-addresses").is_some(), choices.len() > 1);

        // A guest joins through the shared port with the password.
        let mut guest = RawClient::connect(share_port, "Guest", "pw");
        assert!(guest
            .wait_for(StdDuration::from_secs(3), |v| {
                v.get("t").and_then(|t| t.as_str()) == Some("state")
                    && v.get("members").and_then(|m| m.as_array()).is_some_and(|a| a.len() >= 2)
            })
            .is_some(), "guest sees host + self");
        pump_until(&mut rt, 5000, "host sees guest", |s| {
            s.sync
                .as_ref()
                .and_then(|side| side.coord.last_state())
                .is_some_and(|st| st.members.len() == 2)
        });
        // Stop sharing: the guest is told (4016) and leaves; host stays home.
        tap(&mut rt, "stop-sharing");
        pump_until(&mut rt, 5000, "unshared", |s| {
            s.your_server.shared.is_none() && !s.your_server.busy
        });
        assert_eq!(guest.wait_close(StdDuration::from_secs(3)), Some(4016));
        pump_until(&mut rt, 5000, "guest gone from host state", |s| {
            s.sync
                .as_ref()
                .and_then(|side| side.coord.last_state())
                .is_some_and(|st| st.members.len() == 1)
        });
        assert_eq!(rt.state.place, Place::Home, "still home after unshare");
        assert!(rt.find("sharing-chip").is_none(), "chip gone after unshare");
        // Members card still open on YourInvite's not-shared state.
        assert!(rt.find("your-invite").is_some());
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);

        // A port in use is a plain notice, nothing shared; fixing the port
        // and pressing Invite works again.
        let hog = TcpListener::bind(("127.0.0.1", share_port)).unwrap();
        tap(&mut rt, "strip-invite");
        pump_until(&mut rt, 5000, "share failure surfaced", |s| {
            s.your_server.invite_error.is_some() && !s.your_server.busy
        });
        assert!(rt.state.your_server.shared.is_none());
        assert!(rt.state.your_server.invite_error.is_some());
        let toast = rt.state.toasts.current().map(|t| t.text.clone()).unwrap_or_default();
        assert!(
            toast.contains(&format!("couldn't open your server on port {share_port}"))
                && toast.contains("pick another port in Settings → Party"),
            "bind error toast: {toast:?}"
        );
        drop(hog);
        tap(&mut rt, "strip-invite");
        pump_until(&mut rt, 5000, "retry shares", |s| {
            s.your_server.shared.is_some() && !s.your_server.busy
        });
        rt.state.shutdown_own_server();
    }

    #[test]
    fn leaving_a_friends_server_returns_to_your_own_server() {
        let (_dir, state, waker) = own_state("Bob");
        let mut rt = own_runtime(state);
        wait_home_online(&mut rt);
        let home_port = rt.state.your_server.port.unwrap();

        // A friend's server (no shared host key for us: we are a guest).
        let friend_dir = tempfile::tempdir().unwrap();
        let mut friend = EmbeddedServer::start(
            ServerConfig {
                name: "Friend's server".to_owned(),
                host_key: "friend-host-key-not-ours-1234".to_owned(),
                yt_dlp_dir: friend_dir.path().join("yt-dlp").to_string_lossy().into_owned(),
                log_dir: Some(friend_dir.path().join("logs").to_string_lossy().into_owned()),
            },
            waker.clone(),
        )
        .unwrap();
        let friend_port = {
            let deadline = Instant::now() + StdDuration::from_secs(4);
            let mut ready = None;
            loop {
                let (notices, _) = friend.poll_notices();
                for notice in notices {
                    if let ServerNotice::Ready { port } = notice {
                        ready = Some(port);
                    }
                }
                if let Some(port) = ready {
                    break port;
                }
                assert!(Instant::now() < deadline, "friend server never reported ready");
                std::thread::sleep(StdDuration::from_millis(10));
            }
        };

        // The join popover stays open while home is online (its health poll
        // must not close it just because the own server welcomed us).
        tap(&mut rt, "strip-join");
        for _ in 0..10 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.join_open, "join popover stays open on home server");
        assert!(rt.find("join-popover").is_some());

        // Join the friend from home (the own server stays up).
        rt.update(|s, _tx| {
            s.join_address = rune::TextEdit::new("127.0.0.1");
            s.join_port = rune::TextEdit::new(friend_port.to_string());
            s.join_password = rune::TextEdit::new("");
            s.join_open = true;
            s.connect_from_join();
        });
        pump_until(&mut rt, 5000, "in friend's server", |s| {
            s.place == Place::Friend
                && !s.join_open
                && s.sync.as_ref().is_some_and(|side| {
                    side.conn.state().online()
                        && !side.coord.own_member_id().is_empty()
                        && side.coord.last_state().is_some()
                })
        });
        assert_eq!(rt.state.your_server.port, Some(home_port), "own server stayed up");
        // Leaving home for the friend sent our bye to the own server.
        let deadline = Instant::now() + StdDuration::from_secs(3);
        loop {
            let health = crate::sync::probe_health_full("127.0.0.1", home_port).unwrap();
            if health.viewers == 0 {
                break;
            }
            assert!(Instant::now() < deadline, "own server saw us leave (viewers {})", health.viewers);
            std::thread::sleep(StdDuration::from_millis(20));
        }
        assert!(rt.find("strip-leave").is_some(), "Leave shown in a friend's server");
        assert!(rt.find("strip-invite").is_none(), "Invite hidden in a friend's server");
        assert!(rt.find("host-crown").is_none(), "guest is not the host");
        let side = rt.state.sync.as_ref().unwrap();
        let own_id = side.coord.own_member_id().to_owned();
        let state = side.coord.last_state().unwrap();
        let me = state.members.iter().find(|m| m.id == own_id).expect("guest member");
        assert!(!me.host, "own host key is not sent to a friend's server");

        // Leave asks first, then returns to the own server with the crown.
        tap(&mut rt, "strip-leave");
        assert!(rt.state.leave_confirm_open, "Leave confirm opens");
        assert!(rt.find("confirm-leave").is_some());
        tap(&mut rt, "confirm-leave");
        pump_until(&mut rt, 5000, "back home online", |s| {
            s.place == Place::Home
                && s.your_server.port == Some(home_port)
                && s.sync.as_ref().is_some_and(|side| {
                    side.conn.state().online()
                        && side.coord.last_state().is_some_and(|st| {
                            !side.coord.own_member_id().is_empty()
                                && st
                                    .members
                                    .iter()
                                    .any(|m| m.id == side.coord.own_member_id() && m.host)
                        })
                })
        });
        assert!(rt.find("host-crown").is_some(), "host crown back at home");
        assert!(rt.find("strip-invite").is_some());
        assert!(rt.find("strip-leave").is_none());
        // The friend's server saw us leave (no viewers left for long).
        let deadline = Instant::now() + StdDuration::from_secs(3);
        loop {
            let health = crate::sync::probe_health_full("127.0.0.1", friend_port).unwrap();
            if health.viewers == 0 {
                break;
            }
            assert!(Instant::now() < deadline, "guest left friend's server (viewers {})", health.viewers);
            std::thread::sleep(StdDuration::from_millis(20));
        }
        rt.state.shutdown_own_server();
        friend.shutdown(StdDuration::from_secs(2));
    }
    fn spawn_origin(payload: Vec<u8>, transferred: Arc<std::sync::atomic::AtomicUsize>) -> (u16, std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>) {
        spawn_reporting_origin(payload, transferred, None, None)
    }

    fn spawn_reporting_origin(
        payload: Vec<u8>, transferred: Arc<std::sync::atomic::AtomicUsize>,
        reports: Option<std::sync::mpsc::Sender<String>>,
        fail_first_probe: Option<Arc<std::sync::atomic::AtomicUsize>>,
    ) -> (u16, Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = std::thread::spawn(move || {
            while !stop_thread.load(std::sync::atomic::Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(conn) => conn,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(StdDuration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                stream.set_read_timeout(Some(StdDuration::from_secs(2))).unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 2048];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            raw.extend_from_slice(&buf[..n]);
                            if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let head = String::from_utf8_lossy(&raw);
                // A small Jellyfin fixture for the two-client queue test.
                let path = head.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap();
                if path == "/refresh-page" {
                    let name = if transferred.load(std::sync::atomic::Ordering::Relaxed) == 0 { "first" } else { "second" };
                    let html = format!(r#"<html><title>Clip</title><video src="http://127.0.0.1:{port}/{name}.mkv"></video></html>"#);
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len());
                    continue;
                }
                if path == "/Items/11111111111111111111111111111111" || path == "/Shows/series/Episodes" {
                    let episode = |id: u8, season: u8, n: u8| serde_json::json!({
                        "Id": id.to_string().repeat(32), "SeriesId":"series", "Type":"Episode",
                        "Name":format!("Episode {n}"), "SeriesName":"Test", "ParentIndexNumber":season,
                        "IndexNumber":n, "RunTimeTicks":140000000
                    });
                    let data = if path.starts_with("/Items/") { episode(1,1,11) } else {
                        serde_json::json!({"Items":[episode(1,1,11),episode(2,1,12),episode(3,1,12),
                            episode(4,2,1),episode(5,2,2),episode(6,2,3),episode(7,2,4)]})
                    }.to_string();
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len());
                    continue;
                }
                if path == "/watch" {
                    let art = format!("http://127.0.0.1:{port}/poster.png");
                    let html = format!(r#"<html><head><title>Example</title><meta property="og:image" content="{art}"></head><body><video poster="{art}" src="/next.mkv"></video></body></html>"#);
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len());
                    continue;
                }
                if path == "/poster.png" {
                    let image = crate::demo_art_png();
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", image.len());
                    let _ = stream.write_all(&image);
                    continue;
                }
                let picture;
                let payload: &[u8] = if path == "/Items/0123456789abcdef0123456789abcdef" {
                    br#"{"Id":"0123456789abcdef0123456789abcdef","Name":"The Pilot","Type":"Episode","SeriesId":"show1","SeriesName":"Blue","ParentIndexNumber":2,"IndexNumber":3,"RunTimeTicks":140000000,"ImageTags":{"Primary":"image"},"ProviderIds":{"Tvdb":"9999"}} "#
                } else if path == "/Items/77777777777777777777777777777777" {
                    br#"{"Id":"77777777777777777777777777777777","Name":"One","Type":"Episode","SeriesId":"prompt","ParentIndexNumber":1,"IndexNumber":1}"#
                } else if path == "/Shows/prompt/Episodes" {
                    br#"{"Items":[{"Id":"77777777777777777777777777777777","Name":"One","Type":"Episode","ParentIndexNumber":1,"IndexNumber":1},{"Id":"88888888888888888888888888888888","Name":"Two","Type":"Episode","SeriesId":"prompt","ParentIndexNumber":1,"IndexNumber":2}]}"#
                } else if path == "/MediaSegments/77777777777777777777777777777777" {
                    br#"{"Items":[{"Type":"Outro","StartTicks":40000000,"EndTicks":130000000}]}"#
                } else if path == "/Items/show1" {
                    br#"{"Id":"show1","Name":"Blue","Type":"Series","ImageTags":{"Banner":"series-banner"},"ProviderIds":{"Tvdb":"1234","AniList":"5678"}}"#
                } else if path == "/Items/show1/Images/Banner" && head.to_ascii_lowercase().contains("authorization:") {
                    picture = test_art_png(320, 90);
                    &picture
                } else if path.ends_with("/Images/Primary") {
                    picture = crate::demo_art_png();
                    &picture
                } else if path.ends_with("/PlaybackInfo") {
                    br#"{"MediaSources":[{"Id":"preferred","MediaStreams":[{"Index":2,"Type":"Subtitle","IsExternal":true,"Codec":"srt","Language":"eng","IsForced":true}]}]}"#
                } else if reports.is_some() && path.starts_with("/MediaSegments/") {
                    br#"{"Items":[{"Type":"Outro","StartTicks":65000000,"EndTicks":130000000}]}"#
                } else if path.ends_with("/Stream.srt") {
                    b"1\n00:00:00,100 --> 00:00:08,000\nWarm guest\n\n"
                } else if path.ends_with("/stream") || path.ends_with(".mkv") {
                    &payload
                } else {
                    b"{}"
                };
                if let Some(tx) = &reports && head.starts_with("POST ") {
                    let _ = tx.send(path.to_owned());
                }
                let range = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if !name.trim().eq_ignore_ascii_case("range") {
                        return None;
                    }
                    let spec = value.trim().strip_prefix("bytes=")?;
                    let (start, end) = spec.split_once('-')?;
                    let start: usize = start.trim().parse().ok()?;
                    let end = if end.trim().is_empty() {
                        payload.len().saturating_sub(1)
                    } else {
                        end.trim().parse::<usize>().ok()?.min(payload.len().saturating_sub(1))
                    };
                    (start <= end && start < payload.len()).then_some((start, end))
                });
                if path.ends_with("/stream") && range == Some((0, 0))
                    && let Some(count) = &fail_first_probe
                    && count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0
                {
                    let _ = stream.write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    continue;
                }
                let (status, extra, body): (&str, String, &[u8]) = match range {
                    Some((start, end)) => (
                        "206 Partial Content",
                        format!(
                            "Content-Range: bytes {start}-{end}/{}\r\n",
                            payload.len()
                        ),
                        &payload[start..=end],
                    ),
                    None => ("200 OK", String::new(), &payload[..]),
                };
                if matches!(path, "/next.mkv" | "/first.mkv") && body.len() > 1 {
                    transferred.fetch_add(body.len(), std::sync::atomic::Ordering::Relaxed);
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: video/x-matroska\r\nAccept-Ranges: bytes\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });
        (port, stop, handle)
    }

    #[test]
    #[ignore = "uses ffmpeg, a loopback Jellyfin fixture and two mpv players"]
    fn local_timed_next_episode() {
        warm_guest_room(starsync_core::QueueHow::Jellyfin, "/prompt");
    }

    #[test]
    #[ignore = "uses ffmpeg, yt-dlp and two mpv sessions"]
    fn local_late_link_room() {
        let (dir, mut state, _) = own_state("Sender");
        let clip = dir.path().join("movie.mkv");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25",
                "-f", "lavfi", "-i", "sine=frequency=440", "-t", "14", "-c:v", "mpeg4", "-c:a", "aac"])
            .arg(&clip).status().unwrap().success());
        let (origin, stop, join) = spawn_origin(std::fs::read(&clip).unwrap(), Arc::default());
        let page = format!("http://127.0.0.1:{origin}/watch");
        state.no_player = false;
        let mut host = own_runtime(state);
        wait_home_online(&mut host);
        let port = host.state.your_server.port.unwrap();
        assert!(host.state.sync.as_ref().unwrap().coord.is_alone());
        tap(&mut host, "tab-library");
        tap(&mut host, "source-link");
        tap(&mut host, "link-mode-me");
        host.update(|s, _| s.fallthrough_link_swap(&page));
        pump_until(&mut host, 15000, "solo playback with relay", |s| {
            s.session.as_ref().is_some_and(|p| p.position().is_some())
                && s.relay_source.as_ref().is_some_and(|r| r.is_serving())
        });
        host.update(|s, _| s.add_link_to_queue(&page, 0.).unwrap());
        fn room(s: &State) -> &starsync_core::StateBroadcast {
            s.sync.as_ref().unwrap().coord.last_state().unwrap()
        }
        pump_until(&mut host, 12000, "solo queue", |s| !room(s).queue.is_empty());
        let (_guest_dir, mut state, _) = own_state("Late viewer");
        state.no_player = false;
        let mut guest = own_runtime(state);
        wait_home_online(&mut guest);
        guest.update(|s, _| {
            s.join_address = rune::TextEdit::new("127.0.0.1");
            s.join_port = rune::TextEdit::new(port.to_string());
            s.join_password = rune::TextEdit::new("");
            s.join_open = true;
            s.connect_from_join();
        });
        let deadline = Instant::now() + StdDuration::from_secs(12);
        loop {
            host.frame(1. / 60.);
            guest.frame(1. / 60.);
            if guest.state.session.as_ref().is_some_and(|p| p.has_frame()) { break; }
            assert!(Instant::now() < deadline, "no frame from the relay");
            std::thread::sleep(StdDuration::from_millis(15));
        }
        let seen = room(&guest.state);
        assert_eq!(seen.media_id, room(&host.state).media_id);
        assert!(seen.media.as_ref().unwrap().url.is_none());
        assert_eq!(seen.queue[0].id, room(&host.state).queue[0].id);
        assert_eq!(seen.queue[0].how, starsync_core::QueueHow::Through);
        assert!(seen.queue[0].media.url.is_none());
        for viewer in [&host, &guest] {
            let session = viewer.state.session.as_ref().unwrap();
            assert!(session.tracks().iter().any(|t| t.ty == mpv_session::TrackKind::Audio));
            assert!((session.position().unwrap() - seen.position).abs() < 0.5);
        }
        let viewer = guest.state.session.as_ref().unwrap();
        assert!(viewer.opened_load().unwrap().0.contains("/r/default/"));
        guest.state.shutdown_own_server();
        host.state.shutdown_own_server();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        join.join().unwrap();
    }

    #[test]
    fn own_server_link_relay_source_channel_feeds_guests() {
        let (_dir, state, _waker) = own_state("Alice");
        let mut rt = own_runtime(state);
        wait_home_online(&mut rt);
        let port = rt.state.your_server.port.unwrap();
        let payload: Vec<u8> = (0..6000u32).map(|i| ((i * 7 + 3) % 251) as u8).collect();
        let (origin_port, origin_stop, origin_join) = spawn_origin(payload.clone(), Arc::default());
        let url = format!("http://127.0.0.1:{origin_port}/movie.mkv");

        // A guest joins the own server first (not alone: one link track
        // through this member serves the guest from our relay source).
        let mut guest = RawClient::connect(port, "Guest", "");
        pump_until(&mut rt, 3000, "host sees guest", |s| {
            s.sync.as_ref().is_some_and(|side| !side.coord.is_alone())
        });
        let host_id = rt
            .state
            .sync
            .as_ref()
            .unwrap()
            .coord
            .own_member_id()
            .to_owned();
        let track = starsync_core::LinkTrackSource {
            pieces: None,
            kind: String::new(),
            url: url.clone(),
            headers: Vec::new(),
            chunk_size: None,
            known_size: Some(payload.len() as u64),
        };
        rt.update(|s, _tx| {
            if let Some(side) = &mut s.sync {
                let msgs = side
                    .coord
                    .swap_link_relayed(&url, "movie.mkv", payload.len() as i64, &[track]);
                s.send_msgs(msgs);
            }
        });
        // Our relay source starts when the state claims us as the source.
        pump_until(&mut rt, 8000, "relay source serving", |s| {
            s.source_note.as_deref() == Some("passing it on through the server")
        });
        let guest_state = guest.wait_state(StdDuration::from_secs(8), |v| {
            v.get("media")
                .and_then(|m| m.get("name"))
                .and_then(|n| n.as_str())
                == Some("movie.mkv")
                && v.get("media")
                    .and_then(|m| m.get("relay"))
                    .and_then(|r| r.get("source"))
                    .and_then(|s| s.as_str())
                    == Some(host_id.as_str())
                && v.get("media")
                    .and_then(|m| m.get("relay"))
                    .and_then(|r| r.get("live"))
                    .and_then(|l| l.as_bool())
                    == Some(true)
        });
        let media_id = guest_state["mediaId"].as_i64().unwrap_or_default().to_string();
        let path = format!(
            "/r/default/{}/{}/{}",
            guest.token,
            media_id,
            url_encode_name("movie.mkv")
        );
        // Fetch a range through the server's relay buffer (fed by our
        // source channel), then the full file.
        let mut fetched = None;
        let deadline = Instant::now() + StdDuration::from_secs(8);
        while Instant::now() < deadline {
            let (status, head, body) = http_request(port, &path, Some("bytes=100-199"));
            if status == 206 {
                assert!(
                    head.to_ascii_lowercase()
                        .contains(&format!("content-range: bytes 100-199/{}", payload.len())),
                    "{head}"
                );
                fetched = Some(body);
                break;
            }
            std::thread::sleep(StdDuration::from_millis(50));
        }
        assert_eq!(fetched.as_deref(), Some(&payload[100..200]), "relay range bytes");
        let (status, _, full) = http_request(port, &path, None);
        assert_eq!(status, 200);
        assert_eq!(full, payload, "relay full bytes");
        drop(guest);
        rt.state.stop_source();
        rt.state.shutdown_own_server();
        origin_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = origin_join.join();
    }

    fn test_art_png(w: u32, h: u32) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(w, h).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    #[test]
    #[ignore = "uses ffmpeg and two mpv sessions"]
    fn local_shared_series_art() {
        warm_guest_room(starsync_core::QueueHow::Jellyfin, "/series-art");
    }

    #[test]
    #[ignore = "uses ffmpeg and two mpv sessions"]
    fn local_shared_matched_file_art() {
        warm_guest_room(starsync_core::QueueHow::File, "/file-art");
    }

    fn seed_file_art(s: &mut State, dir: &std::path::Path) {
        use sha2::{Digest, Sha256};
        let folder = dir.to_str().unwrap();
        let scan = Arc::new(crate::files::scan_folder_sync(folder));
        s.install_files_library(crate::state::files::group_scans(&[scan], &[folder.to_owned()]));
        let key = s.files_library().unwrap().shows[0].key.clone();
        let poster = "https://s4.anilist.co/file/test/poster";
        let banner = "https://s4.anilist.co/file/test/banner";
        s.anilist_cache = dir.join("art");
        std::fs::create_dir_all(&s.anilist_cache).unwrap();
        for (url, w, h) in [(poster, 80, 120), (banner, 320, 90)] {
            let path = s.anilist_cache.join(format!("{:x}", Sha256::digest(url.as_bytes())));
            std::fs::write(path, test_art_png(w, h)).unwrap();
        }
        let pin = crate::files::anilist::Entry::parse(&serde_json::json!({
            "id": 7654, "title": {"english":"Orion"}, "format":"TV",
            "coverImage":{"large":poster}, "bannerImage":banner,
        })).unwrap();
        s.identification.show_pins.insert(key, pin);
    }

    #[test]
    fn cancelling_a_join_in_flight_returns_to_your_own_server() {
        let (_dir, state, _waker) = own_state("Bob");
        let mut rt = own_runtime(state);
        wait_home_online(&mut rt);
        // A black-hole server: accepts TCP but never answers /health.
        let stall = TcpListener::bind("127.0.0.1:0").unwrap();
        let stall_port = stall.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = stop.clone();
        let stall_join = std::thread::spawn(move || {
            stall.set_nonblocking(true).unwrap();
            let mut held: Vec<TcpStream> = Vec::new();
            while !stop_thread.load(std::sync::atomic::Ordering::Relaxed) {
                match stall.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_read_timeout(Some(StdDuration::from_millis(50)));
                        held.push(stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(StdDuration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        rt.update(|s, _tx| {
            s.join_address = rune::TextEdit::new("127.0.0.1");
            s.join_port = rune::TextEdit::new(stall_port.to_string());
            s.join_password = rune::TextEdit::new("");
            s.join_open = true;
            s.connect_from_join();
        });
        pump_until(&mut rt, 3000, "join connecting", |s| {
            s.place == Place::None
                && s.sync
                    .as_ref()
                    .is_some_and(|side| matches!(side.conn.state(), crate::sync::ConnState::Connecting))
        });
        assert!(rt.find("join-cancel").is_some(), "Cancel while connecting");
        tap(&mut rt, "join-cancel");
        pump_until(&mut rt, 5000, "home again", |s| {
            s.place == Place::Home
                && s.sync.as_ref().is_some_and(|side| {
                    side.conn.state().online()
                        && side.coord.last_state().is_some_and(|st| {
                            !side.coord.own_member_id().is_empty()
                                && st
                                    .members
                                    .iter()
                                    .any(|m| m.id == side.coord.own_member_id() && m.host)
                        })
                })
        });
        assert!(rt.find("strip-invite").is_some());
        rt.state.shutdown_own_server();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = stall_join.join();
    }

    #[test]
    fn invite_uses_the_public_address_when_the_lookup_answers_quickly() {
        let (_dir, state, _waker) = own_state("Alice");
        let share_port: u16 = free_port();
        let mut state = state;
        state.settings.host_port = share_port.to_string();
        state.settings.host_secret = "pw".to_owned();
        state.your_server.public_fake = Some(Some("203.0.113.7".to_owned()));
        let mut rt = own_runtime(state);
        wait_home_online(&mut rt);
        tap(&mut rt, "strip-invite");
        pump_until(&mut rt, 5000, "share at public address", |s| {
            s.your_server.shared.is_some() && !s.your_server.busy
        });
        let shared = rt.state.your_server.shared.clone().unwrap();
        assert_eq!(shared.host, "203.0.113.7");
        assert_eq!(shared.port, share_port);
        assert!(shared.password);
        let reach = rt.state.your_server.reach.clone().unwrap();
        assert_eq!(reach.public.as_deref(), Some("203.0.113.7"));
        assert!(!reach.looking);
        assert!(reach.forwarding(), "public address is the router's (not a local interface)");
        assert_eq!(
            rt.state.last_invite_uri.clone().unwrap(),
            format!("starsync://203.0.113.7:{share_port}/?name=Alice%27s+server&pw=pw")
        );
        rt.state.shutdown_own_server();
    }

    #[test]
    fn closing_a_refused_join_card_returns_to_your_own_server() {
        let (_dir, state, _waker) = own_state("Bob");
        let mut rt = own_runtime(state);
        wait_home_online(&mut rt);
        let closed_port = free_port();
        tap(&mut rt, "strip-join");
        rt.update(|s, _tx| {
            s.join_address = rune::TextEdit::new("127.0.0.1");
            s.join_port = rune::TextEdit::new(closed_port.to_string());
            s.join_password = rune::TextEdit::new("");
            s.connect_from_join();
        });
        pump_until(&mut rt, 5000, "join refused in card", |s| {
            s.place == Place::None
                && s.join_open
                && matches!(
                    s.sync.as_ref().map(|side| side.conn.state().clone()),
                    Some(crate::sync::ConnState::Refused { .. })
                )
        });
        assert!(rt.find("join-error").is_some(), "refusal shown in the join card");
        assert!(rt.find("join-retry").is_some());
        // Closing the card returns home rather than staying offline.
        tap(&mut rt, "join-scrim");
        assert!(!rt.state.join_open);
        pump_until(&mut rt, 5000, "home after closing refused join", |s| {
            s.place == Place::Home
                && s.sync.as_ref().is_some_and(|side| {
                    side.conn.state().online()
                        && side.coord.last_state().is_some_and(|st| {
                            !side.coord.own_member_id().is_empty()
                                && st
                                    .members
                                    .iter()
                                    .any(|m| m.id == side.coord.own_member_id() && m.host)
                        })
                })
        });
        assert!(rt.find("host-crown").is_some());
        rt.state.shutdown_own_server();
    }

    #[test]
    #[ignore = "uses ffmpeg and two real mpv sessions"]
    fn local_expanded_continuation() {
        warm_guest_room(starsync_core::QueueHow::Jellyfin, "/episodes");
    }

    fn check_continuation(host: &mut Runtime<State>, guest: &mut Runtime<State>) {
        let has_auto = |s: &State| s.sync.as_ref().unwrap().coord.last_state().unwrap().queue.iter().any(|q| q.auto);
        pump_until(host, 5000, "automatic continuation", has_auto);
        pump_until(guest, 5000, "guest sees automatic continuation", has_auto);
        assert!(guest.state.continuation_choices().is_empty(), "guest has no account");
        let ids: Vec<_> = host.state.continuation_choices().into_iter().map(|(_,e)| e.id.clone()).collect();
        assert_eq!(ids, ["4".repeat(32), "5".repeat(32), "6".repeat(32)]);
        host.update(|s,_| s.queue_panel_open = true);
        host.frame(1. / 60.);
        let key = format!("queue-suggest-{}", ids[0]);
        tap(host, &key);
        let promoted = |s: &State| s.sync.as_ref().unwrap().coord.last_state().unwrap().queue.iter()
            .any(|q| !q.auto && q.media.jellyfin.as_ref().is_some_and(|r| r.item_id == ids[0]));
        pump_until(host, 5000, "promote later episode", promoted);
        pump_until(guest, 5000, "guest sees added episode", promoted);
        assert!(host.find(&key).is_none());
        tap(host, "queue-clear-continuation");
        pump_until(guest, 5000, "guest sees Clear", |s| !has_auto(s));
        assert!(promoted(&guest.state));
        assert!(host.state.continuation_choices().is_empty());
    }

    #[test]
    #[ignore = "requires ffmpeg, libmpv and native video export"]
    fn local_warm_guest_room() {
        warm_guest_room(starsync_core::QueueHow::Jellyfin, "/next.mkv");
    }

    #[test]
    #[ignore = "requires ffmpeg, libmpv and native video export"]
    fn local_warm_file_and_link_room() {
        warm_guest_room(starsync_core::QueueHow::File, "/next.mkv");
        warm_guest_room(starsync_core::QueueHow::Through, "/next.mkv");
    }

    #[test]
    #[ignore = "uses ffmpeg and two local mpv sessions"]
    fn local_jellyfin_link_queue_art_and_playback() {
        warm_guest_room(starsync_core::QueueHow::Jellyfin, "/details");
    }

    #[test]
    #[ignore = "requires yt-dlp, ffmpeg, libmpv and native video export"]
    fn local_warm_shared_page() {
        warm_guest_room(starsync_core::QueueHow::Through, "/watch");
    }

    #[test]
    #[ignore = "uses ffmpeg, mpv, yt-dlp and a loopback page"]
    fn local_reload_page() {
        reload_room_media(true);
    }

    #[test]
    #[ignore = "uses ffmpeg, mpv and a loopback Jellyfin server"]
    fn local_reload_jellyfin() {
        reload_room_media(false);
    }

    fn reload_room_media(page: bool) {
        use crate::jellyfin::{AccountsStore, JellyfinAccount, JellyfinService};
        let (dir, mut state, wake) = own_state("Owner");
        let clip = dir.path().join("episode.mkv");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25",
                "-f", "lavfi", "-i", "sine=frequency=440", "-t", "14", "-c:v", "mpeg4", "-c:a", "aac"])
            .arg(&clip).status().unwrap().success());
        let (tx, rx) = std::sync::mpsc::channel();
        let (port, stop, join) = spawn_reporting_origin(
            std::fs::read(clip).unwrap(), Arc::default(), Some(tx), None,
        );
        let mut store = AccountsStore::ephemeral();
        store.upsert(JellyfinAccount {
            server_id: "abc123".into(), server_name: "Fixture".into(),
            server_version: "10.11.11".into(), urls: vec![format!("http://127.0.0.1:{port}")],
            user_id: "u".into(), user_name: "Test".into(), user_image_tag: None,
            token: "test".into(), expired: false,
        });
        state.jellyfin_accounts = Some(Arc::new(std::sync::Mutex::new(store)));
        state.jellyfin_service = Some(JellyfinService::new(wake));
        state.no_player = false;
        let mut owner = own_runtime(state);
        wait_home_online(&mut owner);
        owner.update(|s, _| {
            let coord = &mut s.sync.as_mut().unwrap().coord;
            let msgs = if page {
                coord.swap_url(&format!("http://127.0.0.1:{port}/refresh-page"))
            } else {
                coord.swap_jellyfin(&starsync_core::JellyfinRef {
                    item_id: "0123456789abcdef0123456789abcdef".into(),
                    server_id: "abc123".into(), title: "Episode".into(), ..Default::default()
                }, None)
            };
            s.send_msgs(msgs);
        });
        pump_until(&mut owner, 12000, "first open", |s| {
            s.session.as_ref().is_some_and(|p| p.position().is_some())
        });
        fn room(s: &State) -> &starsync_core::StateBroadcast {
            s.sync.as_ref().unwrap().coord.last_state().unwrap()
        }
        let id = room(&owner.state).media_id;
        if page {
            assert!(owner.state.session.as_ref().unwrap().opened_load().unwrap().0.contains("first.mkv"));
        } else {
            assert!(rx.try_iter().any(|path| path.ends_with("/PlaybackInfo")));
        }
        owner.update(|s, _| s.user_seek_to(5.0, 1.0));
        pump_until(&mut owner, 4000, "room seek", |s| room(s).position >= 4.9);
        let mut key = rune::KeyEvent::from(rune::Key::Command('r'));
        key.mods.ctrl = true;
        key.mods.cmd = true;
        owner.key(key);
        let mut refreshed = false;
        pump_until(&mut owner, 12000, "fresh stream at room position", |s| {
            assert_eq!(room(s).media_id, id);
            refreshed |= rx.try_iter().any(|path| path.ends_with("/PlaybackInfo"));
            s.session.as_ref().is_some_and(|p| {
                let fresh = if page {
                    p.opened_load().is_some_and(|(url, _)| url.contains("second.mkv"))
                } else {
                    refreshed
                };
                fresh && p.has_frame() && p.is_paused()
                    && p.position().is_some_and(|pos| (pos - 5.0).abs() < 0.25)
            })
        });
        owner.update(|s, _| s.toggle_play_group());
        pump_until(&mut owner, 5000, "play refreshed media", |s| {
            room(s).media_id == id && s.session.as_ref()
                .is_some_and(|p| p.position().unwrap_or_default() > 5.5)
        });
        owner.state.shutdown_own_server();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        join.join().unwrap();
    }

    #[test]
    #[ignore = "uses ffmpeg and two mpv sessions"]
    fn local_credits_commit_owner_and_guest_history() {
        warm_guest_room(starsync_core::QueueHow::File, "/credits");
    }

    #[test]
    #[ignore = "uses ffmpeg, a Jellyfin fixture and two mpv sessions"]
    fn local_outro_marks_jellyfin_played() {
        warm_guest_room(starsync_core::QueueHow::Jellyfin, "/outro");
    }

    #[test]
    #[ignore = "uses ffmpeg, two mpv sessions and real-time playback"]
    fn local_room_watch_persists_owner_and_guest_progress() {
        warm_guest_room(starsync_core::QueueHow::File, "/history");
    }

    #[test]
    fn simultaneous_picks_preserve_order_and_allow_replacements() {
        let (_dir, mut state, _) = own_state("Owner");
        state.set_queue_simultaneous(true);
        let mut rt = own_runtime(state);
        wait_home_online(&mut rt);
        let port = rt.state.your_server.port.unwrap();
        let mut first = RawClient::connect(port, "First", "");
        let mut second = RawClient::connect(port, "Second", "");
        let pick = |name: &str| serde_json::json!({
            "t": "swap", "media": {
                "name": name, "url": format!("http://127.0.0.1:1/{name}"), "size": 0
            }
        });
        let timeout = StdDuration::from_secs(3);
        first.send(pick("one"));
        first.wait_state(timeout, |v| v["media"]["name"] == "one");
        first.send(pick("replacement"));
        first.wait_state(timeout, |v| v["media"]["name"] == "replacement");
        second.send(pick("two"));
        let room = first.wait_state(timeout, |v| v["queue"][0]["title"] == "two");
        assert_eq!(room["media"]["name"], "replacement");
        assert_eq!(room["queue"][0]["by"], second.member_id);
        std::thread::sleep(StdDuration::from_millis(3050));
        second.send(pick("later"));
        second.wait_state(timeout, |v| v["media"]["name"] == "later");
        rt.update(|s, _| s.set_queue_simultaneous(false));
        pump_until(&mut rt, 3000, "replacement arrived", |s| {
            s.sync.as_ref().unwrap().coord.last_state().and_then(|v| v.media.as_ref())
                .is_some_and(|m| m.name == "later")
        });
        first.send(pick("off"));
        let room = first.wait_state(timeout, |v| v["media"]["name"] == "off");
        assert_eq!(room["queue"].as_array().unwrap().len(), 1);
    }

    #[test]
    #[ignore = "uses ffmpeg and two mpv sessions"]
    fn local_simultaneous_file_plays_from_queue() {
        warm_guest_room(starsync_core::QueueHow::File, "/race");
    }

    #[test]
    #[ignore = "uses ffmpeg and two mpv sessions"]
    fn local_simultaneous_private_link_plays_from_queue() {
        warm_guest_room(starsync_core::QueueHow::Through, "/race");
    }

    #[test]
    #[ignore = "uses ffmpeg, two mpv clients and a loopback Jellyfin server"]
    fn local_late_jellyfin_guest() {
        late_jellyfin_guest(false, false);
        late_jellyfin_guest(true, false);
    }

    #[test]
    #[ignore = "uses ffmpeg, two mpv clients and a loopback Jellyfin server"]
    fn local_jellyfin_guest_recovers_after_failed_probe() {
        late_jellyfin_guest(false, true);
    }

    fn late_jellyfin_guest(stale_capability: bool, fail_probe: bool) {
        use crate::jellyfin::{AccountsStore, JellyfinAccount, JellyfinService};
        let (dir, mut state, wake) = own_state("Owner");
        let clip = dir.path().join("episode.mkv");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25",
                "-f", "lavfi", "-i", "sine=frequency=440", "-t", "14", "-c:v", "mpeg4", "-c:a", "aac"])
            .arg(&clip).status().unwrap().success());
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (port, stop, join) = spawn_reporting_origin(
            std::fs::read(clip).unwrap(), Arc::default(), None, fail_probe.then(|| probes.clone()),
        );
        let mut store = AccountsStore::ephemeral();
        store.upsert(JellyfinAccount {
            server_id: "abc123".into(), server_name: "Fixture".into(),
            server_version: "10.11.11".into(), urls: vec![format!("http://127.0.0.1:{port}")],
            user_id: "u".into(), user_name: "Test".into(), user_image_tag: None,
            token: "test".into(), expired: false,
        });
        let linked = Arc::new(std::sync::Mutex::new(store));
        state.jellyfin_accounts = Some(linked.clone());
        state.jellyfin_service = Some(JellyfinService::new(wake));
        state.no_player = false;
        let mut owner = own_runtime(state);
        wait_home_online(&mut owner);
        let room_port = owner.state.your_server.port.unwrap();
        owner.update(|s, _| {
            let item = starsync_core::JellyfinRef {
                item_id: "0123456789abcdef0123456789abcdef".into(),
                server_id: "abc123".into(), title: "Episode".into(), ..Default::default()
            };
            let msgs = s.sync.as_mut().unwrap().coord.swap_jellyfin(&item, None);
            s.send_msgs(msgs);
        });
        pump_until(&mut owner, 6000, "owner opens alone", |s| {
            s.session.as_ref().is_some_and(|p| p.position().is_some())
        });
        assert!(owner.state.relay_source.is_none());
        let (_dir, mut state, wake) = own_state("Guest");
        state.no_player = false;
        state.jellyfin_service = Some(JellyfinService::new(wake));
        let mut viewer = own_runtime(state);
        wait_home_online(&mut viewer);
        viewer.update(|s, _| {
            s.join_address = rune::TextEdit::new("127.0.0.1");
            s.join_port = rune::TextEdit::new(room_port.to_string());
            s.join_password = rune::TextEdit::new("");
            s.join_open = true;
            // Capability is advertised once at hello. A sign-out after
            // dial must still request the member relay.
            if stale_capability { s.jellyfin_accounts = Some(linked.clone()); }
            s.connect_from_join();
            s.jellyfin_accounts = Some(Arc::new(std::sync::Mutex::new(AccountsStore::ephemeral())));
        });
        pump_until(&mut viewer, 5000, "guest joins", |s| s.place == Place::Friend
            && s.sync.as_ref().is_some_and(|side| !side.coord.is_alone()));
        let deadline = Instant::now() + StdDuration::from_secs(8);
        loop {
            owner.frame(1. / 60.);
            viewer.frame(1. / 60.);
            let room = viewer.state.sync.as_ref().unwrap().coord.last_state().unwrap();
            let live = room.media.as_ref().and_then(|m| m.relay.as_ref()).is_some_and(|r| r.live);
            if live && viewer.state.session.as_ref().is_some_and(|p| p.position().is_some()) {
                let player = viewer.state.session.as_mut().unwrap();
                player.seek(6.);
                player.play();
                while !player.has_frame() || player.position().unwrap_or_default() < 6.5 {
                    player.poll();
                    assert!(Instant::now() < deadline && player.take_error().is_none());
                    std::thread::sleep(StdDuration::from_millis(15));
                }
                break;
            }
            assert!(Instant::now() < deadline, "stale={stale_capability} live={live} source={:?}", owner.state.source_note);
            std::thread::sleep(StdDuration::from_millis(15));
        }
        if fail_probe {
            assert_eq!(probes.load(std::sync::atomic::Ordering::Relaxed), 2);
        }
        viewer.state.shutdown_own_server();
        owner.state.shutdown_own_server();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        join.join().unwrap();
    }

    fn warm_guest_room(how: starsync_core::QueueHow, link: &str) {
        use starsync_core::QueueHow;
        use crate::jellyfin::{AccountsStore, JellyfinAccount, JellyfinService};
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join(if link == "/file-art" { "Orion - 01.mkv" } else { "movie.mkv" });
        assert!(
            std::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=320x180:rate=25",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440",
                    "-t",
                    "14",
                    "-c:v",
                    "mpeg4",
                    "-c:a",
                    "aac"
                ])
                .arg(&clip)
                .status()
                .unwrap()
                .success()
        );
        let transferred = Arc::new(std::sync::atomic::AtomicUsize::default());
        let size = clip.metadata().unwrap().len() as usize;
        if link == "/credits" {
            let marks = dir.path().join("marks.txt");
            std::fs::write(&marks, ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=6500\ntitle=Part A\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=6500\nEND=14000\ntitle=Credits\n").unwrap();
            let marked = dir.path().join("marked.mkv");
            assert!(std::process::Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(&clip)
                .arg("-i").arg(marks).args(["-map_chapters", "1", "-c", "copy"])
                .arg(&marked).status().unwrap().success());
            std::fs::rename(marked, &clip).unwrap();
        }
        let (tx, reports) = std::sync::mpsc::channel();
        let (origin_port, stop, join) = spawn_reporting_origin(std::fs::read(&clip).unwrap(),
            transferred.clone(), (link == "/outro").then_some(tx), None);
        let base = format!("http://127.0.0.1:{origin_port}");
        let (_dir, mut state, wake) = own_state("Viewer");
        state.no_player = false;
        if link == "/watch" {
            state.image_cache = Some(rune::ImageCache::new(wake.clone()));
            state.art_fetcher = Some(crate::state::avatars::AvatarFetcher::start(wake.clone()));
        }
        state.jellyfin_service = Some(JellyfinService::new(wake));
        if link.ends_with("-art") {
            state.art_fetcher = Some(crate::state::avatars::AvatarFetcher::start(Arc::new(|| {})));
            state.image_cache = Some(rune::ImageCache::new(Arc::new(|| {})));
        }
        let mut guest = own_runtime(state);
        wait_home_online(&mut guest);
        let port = guest.state.your_server.port.unwrap();
        let (_dir2, state, wake) = own_state("Source");
        let mut host = own_runtime(state);
        wait_home_online(&mut host);
        let mut store = AccountsStore::ephemeral();
        store.upsert(JellyfinAccount {
            server_id: "abc123".into(),
            server_name: "Fake".into(),
            server_version: "10.11.11".into(),
            urls: vec![base.clone()],
            user_id: "u".into(),
            user_name: "Test".into(),
            user_image_tag: None,
            token: "test".into(),
            expired: false,
        });
        host.update(|s, _| {
            s.no_player = false;
            s.settings.guest_subtitles = true;
            if link == "/file-art" { seed_file_art(s, dir.path()); }
            s.jellyfin_accounts = Some(Arc::new(std::sync::Mutex::new(store)));
            s.jellyfin_service = Some(JellyfinService::new(wake.clone()));
            s.join_address = rune::TextEdit::new("127.0.0.1");
            s.join_port = rune::TextEdit::new(port.to_string());
            s.join_password = rune::TextEdit::new("");
            s.join_open = true;
            s.connect_from_join();
        });
        pump_until(&mut host, 7000, "join", |s| {
            s.place == Place::Friend
                && !s.join_open
                && s.sync.as_ref().is_some_and(|side| !side.coord.is_alone())
        });
        let first = if link == "/race" {
            guest.update(|s, _| s.set_queue_simultaneous(true));
            &mut guest
        } else {
            &mut host
        };
        first.update(|s, _| {
            let msgs = s.sync.as_mut().unwrap().coord.swap_url(&format!("{base}/movie.mkv"));
            s.send_msgs(msgs);
        });
        pump_until(first, 6000, "initial clip", |s| {
            s.session.as_ref().is_some_and(|p| p.position().is_some())
        });
        let item = starsync_core::JellyfinRef {
            server_id: "abc123".into(),
            item_id: if link == "/episodes" { "1".repeat(32) } else { "0123456789abcdef0123456789abcdef".into() },
            title: "Episode".into(),
            ..Default::default()
        };
        let item = if link == "/prompt" {
            host.update(|s, _| s.settings.set_auto_advance(false));
            starsync_core::JellyfinRef { item_id: "7".repeat(32), ..item }
        } else { item };
        host.update(|s, _| match how {
            QueueHow::Through if link == "/race" => {
                s.link_relay = starsync_core::LinkRelay::Me;
                s.fallthrough_link_swap(&format!("{base}/next.mkv"));
            }
            QueueHow::File if link == "/race" => s.swap_file_path(&clip),
            QueueHow::File => s.add_file_to_queue(clip.to_str().unwrap(), false, 0.).unwrap(),
            QueueHow::Through => s.add_link_to_queue_mode(
                &format!("{base}{link}"), false, 0., starsync_core::LinkRelay::Me,
            ).unwrap(),
            QueueHow::Jellyfin if link == "/details" => {
                s.queue_add_text = rune::TextEdit::new(format!(
                    "{base}/web/#/details?id={}&serverId=abc123&mediaSourceId=preferred", item.item_id));
                s.submit_queue_add_field(0.);
            }
            QueueHow::Jellyfin => s.add_jellyfin_to_queue(&item, 0.).unwrap(),
            _ => unreachable!(),
        });
        let until = Instant::now() + StdDuration::from_secs(22);
        let mut swapped = None;
        if link == "/watch" {
            guest.update(|s,_| s.queue_panel_open = true);
        }
        loop {
            host.frame(1. / 60.);
            guest.frame(1. / 60.);
            let h = &host.state;
            let g = &guest.state;
            let room = h.sync.as_ref().unwrap().coord.last_state().unwrap();
            if swapped.is_none() && g.preload.test_ready() && h.preload.test_ready() {
                assert!(g.session.is_some());
                if link == "/watch" {
                    let row = &g.sync.as_ref().unwrap().coord.last_state().unwrap().queue[0];
                    assert!(!row.thumb.is_empty(), "page thumbnail missing on guest");
                    assert!(!serde_json::to_string(row).unwrap().contains("poster.png"));
                    if g.art_image(&row.thumb).is_none() {
                        assert!(Instant::now() < until, "guest did not decode thumbnail");
                        std::thread::sleep(StdDuration::from_millis(15));
                        continue;
                    }
                    let key = format!("queue-thumb-{}", row.id);
                    assert!(guest.find(&key).is_some(), "guest queue should render the page thumbnail");
                }
                assert_eq!(room.queue[0].how, how);
                if link == "/race" {
                    assert_eq!(room.media.as_ref().unwrap().url.as_deref(), Some(format!("{base}/movie.mkv").as_str()));
                    assert_eq!(room.queue.len(), 1);
                    let other = g.sync.as_ref().unwrap().coord.last_state().unwrap();
                    assert_eq!(other.queue[0].id, room.queue[0].id);
                }
                assert!(room.queue[0].media.url.is_none());
                assert!(room.queue[0].media.relay.as_ref().unwrap().live);
                if link == "/details" {
                    let other = g.sync.as_ref().unwrap().coord.last_state().unwrap();
                    let row = &other.queue[0];
                    assert_eq!(row.title, "The Pilot");
                    assert_eq!(row.sub, "Blue · S2E3");
                    assert_eq!(row.duration, 14.);
                    assert_eq!(row.media.jellyfin.as_ref().unwrap().media_source_id.as_deref(), Some("preferred"));
                    assert_eq!(row.media.ref_.as_ref().unwrap()["tvdbId"], 1234);
                    assert_eq!(row.media.ref_.as_ref().unwrap()["anilistId"], 5678);
                    assert!(!row.thumb.is_empty());
                    let token = g.sync.as_ref().unwrap().coord.own_token();
                    let art = crate::state::art::art_url("127.0.0.1", port, token, &row.thumb);
                    assert_eq!(crate::jellyfin::client::fetch_image(&art).unwrap(), crate::demo_art_png());
                    assert!(!serde_json::to_string(row).unwrap().contains(&base));
                }
                let id = room.queue[0].id.clone();
                host.update(|s, _| s.play_queue_item(&id));
                swapped = Some(id);
            } else if let Some(id) = &swapped
                && g.preload.promotions == 1
                && g.session.as_ref().is_some_and(|s| s.position().is_some())
                && h.relay_source.as_ref().is_some_and(|s| s.is_serving())
            {
                let relay = room.media.as_ref().unwrap().relay.as_ref().unwrap();
                assert_eq!(&relay.queue_id, id);
                if link == "/details" {
                    let other = g.sync.as_ref().unwrap().coord.last_state().unwrap();
                    let playing = other.media.as_ref().unwrap();
                    assert_eq!(playing.name,"The Pilot");
                    assert_eq!(playing.ref_.as_ref().unwrap()["ep"],3);
                }
                assert!(room.queue.iter().all(|q| q.auto) && relay.live);
                assert!(!h.guest_incomplete);
                let active = g.session.as_ref().unwrap();
                if how == QueueHow::Jellyfin {
                    assert!(active.tracks().iter().any(|t| t.ty == mpv_session::TrackKind::Sub));
                }
                assert!(
                    active
                        .tracks()
                        .iter()
                        .any(|t| t.ty == mpv_session::TrackKind::Audio)
                );
                assert!(h.warm_guest.is_none());
                break;
            }
            assert!(Instant::now() < until, "timed out, swapped = {swapped:?}");
            std::thread::sleep(StdDuration::from_millis(15));
        }
        if how == QueueHow::Through && link == "/next.mkv" {
            // A cached translation on the source should appear on a paused
            // relay viewer without ever opening the viewer's subtitle menu.
            host.update(|s, _| {
                s.page_request.bili = Some(crate::media::bili::Playback::cached_for_test());
                s.transport_visible = true;
                s.track_menu = Some(mpv_session::TrackKind::Sub);
            });
            host.frame(1. / 60.);
            assert!(!guest.state.room_captions.offered());
            tap(&mut host, "track-room-translation");
            pump_until(&mut guest, 5000, "automatic room subtitles", |s| {
                s.session.as_ref().unwrap().tracks().iter()
                    .any(|t| t.selected && t.title == "Room translation")
            });
            assert!(guest.state.track_menu.is_none());
            tap(&mut host, "track-room-translation");
            pump_until(&mut guest, 5000, "withdraw room subtitles", |s| {
                s.session.as_ref().unwrap().external_subtitle_ids().is_empty()
            });
        }
        if matches!(link, "/credits" | "/outro") {
            let history = dir.path().join("owner.txt");
            let viewer = dir.path().join("viewer.txt");
            host.state.watch_store = crate::files::WatchStore::load(history.clone());
            guest.state.watch_store = crate::files::WatchStore::load(viewer.clone());
            if !host.state.sync.as_ref().unwrap().coord.last_state().unwrap().wants_play() {
                host.update(|s, _| s.toggle_play_group());
            }
            let deadline = Instant::now() + StdDuration::from_secs(20);
            while host.state.position.min(guest.state.position) < 8.4 {
                host.frame(1. / 60.);
                guest.frame(1. / 60.);
                assert!(Instant::now() < deadline, "playback stopped at {} / {}", host.state.position, guest.state.position);
                std::thread::sleep(StdDuration::from_millis(15));
            }
            assert!(host.state.position.max(guest.state.position) < 9.6, "under 70% watched");
            if link == "/credits" {
                host.update(|s, _| s.toggle_play_group());
                while !history.exists() || !viewer.exists() {
                    host.frame(1. / 60.);
                    guest.frame(1. / 60.);
                    assert!(Instant::now() < deadline);
                }
                assert!(crate::files::WatchStore::load(history).is_played(clip.to_str().unwrap()));
                assert!(crate::files::WatchStore::load(viewer).entries_newest_first()[0].1.played);
            } else {
                assert!(!host.state.segments.is_empty(), "missing Outro");
                host.update(|s, _| {
                    let msgs = s.sync.as_mut().unwrap().coord.swap_url(&format!("{base}/movie.mkv"));
                    s.send_msgs(msgs);
                });
                let mut sent = Vec::new();
                while !sent.iter().any(|p: &String| p.ends_with("/UserData")) {
                    host.frame(1. / 60.);
                    guest.frame(1. / 60.);
                    sent.extend(reports.try_iter());
                    assert!(Instant::now() < deadline, "reports {sent:?}");
                    std::thread::sleep(StdDuration::from_millis(15));
                }
                assert!(sent.iter().any(|p| p.starts_with("/UserPlayedItems/")), "{sent:?}");
            }
        } else if link == "/history" {
            let history = dir.path().join("owner.txt");
            let viewer = dir.path().join("viewer.txt");
            host.state.watch_store = crate::files::WatchStore::load(history.clone());
            guest.state.watch_store = crate::files::WatchStore::load(viewer.clone());
            if !host.state.sync.as_ref().unwrap().coord.last_state().unwrap().wants_play() {
                host.update(|s, _| s.toggle_play_group());
            }
            let start = Instant::now();
            while start.elapsed() < StdDuration::from_secs(6) {
                host.frame(1. / 60.);
                guest.frame(1. / 60.);
                std::thread::sleep(StdDuration::from_millis(16));
            }
            host.update(|s, _| s.toggle_play_group());
            while !history.exists() || !viewer.exists() {
                host.frame(1. / 60.);
                guest.frame(1. / 60.);
                assert!(start.elapsed() < StdDuration::from_secs(10), "no checkpoints: host {} guest {}", host.state.position,guest.state.position);
                std::thread::sleep(StdDuration::from_millis(16));
            }
            let saved = crate::files::WatchStore::load(history.clone());
            let entry = saved.entry_for_path(clip.to_str().unwrap()).unwrap();
            assert!(!entry.played && entry.resume_at > 3.5, "{entry:?}");
            let saved = crate::files::WatchStore::load(viewer.clone());
            let entries = saved.entries_newest_first();
            assert_eq!(entries.len(), 1);
            assert!(entries[0].0.starts_with("media:movie.mkv|"));
            assert!(entries[0].1.resume_at > 3.5);
            eprintln!("reloaded host and guest positions {} {}", entry.resume_at, entries[0].1.resume_at);
            guest.update(|s, _| {
                let msgs = s.sync.as_mut().unwrap().coord.set_out(None);
                s.send_msgs(msgs);
            });
            host.update(|s, _| s.toggle_play_group());
            let deadline = Instant::now() + StdDuration::from_secs(16);
            while !host.state.watch_store.is_played(clip.to_str().unwrap()) {
                host.frame(1. / 60.);
                guest.frame(1. / 60.);
                assert!(Instant::now() < deadline, "owner stopped at {}", host.state.position);
                std::thread::sleep(StdDuration::from_millis(16));
            }
            assert!(crate::files::WatchStore::load(history).is_played(clip.to_str().unwrap()));
            let after = crate::files::WatchStore::load(viewer).entries_newest_first();
            assert!(!after[0].1.played);
            assert!((after[0].1.resume_at - entries[0].1.resume_at).abs() < 0.5);
        } else {
            if link.ends_with("-art") {
                let deadline = Instant::now() + StdDuration::from_secs(8);
                loop {
                    host.frame(1. / 60.);
                    guest.frame(1. / 60.);
                    let g = &guest.state;
                    let now = g.now_playing().unwrap();
                    if g.art_image(&now.poster_hash).is_some() && g.art_image(&now.banner_hash).is_some() {
                        assert_ne!(now.poster_hash, now.banner_hash);
                        assert!(!now.thumbnail);
                        let banner = image::load_from_memory(&g.art_bytes[&now.banner_hash]).unwrap();
                        assert_eq!((banner.width(), banner.height()), (320, 90));
                        let room = g.sync.as_ref().unwrap().coord.last_state().unwrap();
                        let wire = serde_json::to_string(&room.media).unwrap();
                        assert!(!wire.contains("s4.anilist.co") && !wire.contains(&base)
                            && !wire.contains(dir.path().to_str().unwrap()));
                        assert!(g.account_snap("abc123").is_none());
                        guest.update(|s, _| s.transport_visible = true);
                        guest.frame(1. / 60.);
                        assert!(guest.find("now-playing-cover-img").is_some());
                        break;
                    }
                    assert!(Instant::now() < deadline, "guest missing poster or banner, received {} images", g.art_bytes.len());
                    std::thread::sleep(StdDuration::from_millis(15));
                }
            }
            let player = guest.state.session.as_mut().unwrap();
            player.seek(6.);
            player.play();
            while !player.has_frame() || player.position().unwrap_or_default() < 6.5 {
                player.poll();
                assert!(Instant::now() < until && player.take_error().is_none());
                std::thread::sleep(StdDuration::from_millis(20));
            }
        }
        if link == "/prompt" {
            pump_until(&mut host, 5000, "Outro", |s| !s.segments.is_empty());
            assert!(host.find("next-episode-pill").is_none());
            host.update(|s, _| s.user_seek_to(6., 1.));
            pump_until(&mut host, 5000, "timed action", |s| s.next_episode_prompt().is_some());
            host.frame(1. / 60.);
            assert!(host.find("skip-pill").is_some());
            tap(&mut host, "next-episode-pill");
            let deadline = Instant::now() + StdDuration::from_secs(10);
            loop {
                host.frame(1. / 60.);
                guest.frame(1. / 60.);
                if [&host, &guest].iter().all(|r| {
                    let room = r.state.sync.as_ref().unwrap().coord.last_state().unwrap();
                    room.media.as_ref().and_then(|m| m.jellyfin.as_ref()).is_some_and(|j| j.item_id == "8".repeat(32))
                        && r.state.session.as_ref().is_some_and(|p| p.position().is_some())
                }) { break; }
                assert!(Instant::now() < deadline, "both viewers open episode two");
                std::thread::sleep(StdDuration::from_millis(15));
            }
            assert!(host.find("next-episode-pill").is_none());
        }
        if how == QueueHow::Through {
            assert_eq!(host.state.preload.promotions, 1);
            let bytes = transferred.load(std::sync::atomic::Ordering::Relaxed);
            eprintln!("player and guest read {bytes} origin bytes for {size} bytes of media");
            assert_eq!(bytes, size, "one upstream copy, excluding one-byte probes");
        }
        if link == "/episodes" { check_continuation(&mut host, &mut guest); }
        guest.state.shutdown_own_server();
        host.state.shutdown_own_server();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        join.join().unwrap();
    }
}
