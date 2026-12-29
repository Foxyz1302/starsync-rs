//! Starsync (Rune port) — Phase-0 GPU player spike: play one local file
//! or URL through libmpv's exported DMA-BUF backend into a Rune
//! `NativeSurface` (hardware decode + zero CPU pixel copies on the
//! display path), minimal transport chrome. No software fallback: an
//! export/dmabuf failure surfaces in the status line.
//! The clip opens once in `setup` (never in `State::default`, which headless
//! tests construct directly) from the first non-flag argument, else
//! `STARSYNC_TEST_CLIP`, else no session.
//!
//! Wiring only: the model lives in `state/`, the trees in `view/`,
//! connection + coordination in `sync/`.

#![forbid(unsafe_code)]

use std::time::Duration;

mod client_runtime;
mod danmaku;
mod files;
mod schedule;
mod flutter_profile;
mod jellyfin;
mod media;
mod platform;
mod state;
mod sync;
mod update;
mod view;
mod your_server;

use mpv_session::{Session, SessionOptions};
use rune::{AppSpec, Tx, Waker};
use starsync_core::{InviteLink, OpenLink};

use state::{State, SyncSide, TargetStep, refresh_status, toggle_mute};
use sync::link::{Link, WsLink};
use sync::session_sink::{RealBackend, SessionSink};
use sync::{ConnIntent, ConnectParams, Connection, IdentityStore};

/// Rune headless-tooling flags (`--snap`/`--tree`/`--frames`): checked
/// in both process args and Rune's extra args (either may carry them).
fn headless_tooling_requested() -> bool {
    let flags = ["--snap", "--tree", "--frames"];
    std::env::args()
        .chain(rune::extra_args().iter().cloned())
        .any(|arg| {
            flags
                .iter()
                .any(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")))
        })
}

fn no_audio_env() -> bool {
    std::env::var("STARSYNC_NO_AUDIO")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// Audio is for windowed interactive runs only: Rune headless tooling
/// (`--snap`/`--tree`/`--frames`) and `STARSYNC_NO_AUDIO=1` both force
/// a silent session (`ao=null`, device never opened).
fn audio_for_run() -> (bool, bool, bool) {
    let headless = headless_tooling_requested();
    let no_audio = no_audio_env();
    (!headless && !no_audio, headless, no_audio)
}

/// What startup decided, parsed purely from argv + env values (so the
/// invite-offer path is testable without a process): the clip to open,
/// an env auto-join, an invite-link offer awaiting Join, or an open
/// link (`starsync://open?url=…`) awaiting its handoff card.
pub(crate) struct StartupPlan {
    pub clip: Option<String>,
    pub auto_join: Option<ConnectParams>,
    pub offer: Option<InviteLink>,
    pub open_link: Option<String>,
}

/// `STARSYNC_SERVER=host:port` (valid only with a port) auto-joins and
/// wins over an argv invite link; otherwise a `starsync://…` argv link
/// becomes an offer, not an auto-join. The secret is `STARSYNC_SECRET`
/// else the link's password; the name `STARSYNC_NAME` else "Rune".
pub(crate) fn startup_plan(
    args: &[String],
    env_server: Option<&str>,
    env_secret: Option<&str>,
    env_name: Option<&str>,
    env_clip: Option<&str>,
) -> StartupPlan {
    let clip = args
        .iter()
        .find(|arg| !arg.is_empty() && !arg.starts_with('-') && !arg.starts_with("starsync://"))
        .cloned()
        .or_else(|| env_clip.filter(|value| !value.is_empty()).map(str::to_owned));
    let open_link = args
        .iter()
        .find_map(|arg| OpenLink::parse(arg))
        .map(|open| open.url);
    // An open link is not an invite for host `open`: skip open-shaped
    // args (valid or not) when looking for an invite.
    let link = args
        .iter()
        .filter(|arg| !starsync_core::looks_like_open_link(arg))
        .find_map(|arg| InviteLink::parse(arg));
    let from_env = env_server
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| {
            let value = value.trim();
            let (host, port) = value.rsplit_once(':')?;
            let port: u16 = port.trim().parse().ok()?;
            if port == 0 || host.trim().is_empty() {
                return None;
            }
            Some((host.trim().to_owned(), port))
        });
    let secret = env_secret
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| link.as_ref().and_then(|l| l.password.clone()))
        .unwrap_or_default();
    let name = env_name
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("Rune")
        .to_owned();
    match from_env {
        Some((host, port)) => StartupPlan {
            clip,
            auto_join: Some(ConnectParams {
                host,
                port,
                secret,
                name,
            }),
            offer: None,
            open_link,
        },
        None => StartupPlan {
            clip,
            auto_join: None,
            offer: link,
            open_link,
        },
    }
}

fn apply_intents(conn: &mut Connection, link: &mut dyn Link, intents: Vec<ConnIntent>) {
    for intent in intents {
        match intent {
            ConnIntent::Dial(msg) => conn.dispatch_dial(link, &msg),
            ConnIntent::Drop => link.disconnect(),
        }
    }
}

/// Open the startup clip once: first non-flag `extra_args` entry, else
/// `STARSYNC_TEST_CLIP`, else no session (the placeholder shows). Then
/// auto-join a server when the env says so, or show the invite offer
/// when argv carried a `starsync://` link.
fn setup(s: &mut State, waker: Waker) {
    // The guard claimed pre-run in `main()` (lock held since before
    // the window existed) moves into the state here.
    s.instance_guard = platform::take_stashed();
    #[cfg(any(unix, windows))]
    if let Some(guard) = &mut s.instance_guard {
        guard.watch(waker.clone());
    }
    let plan = startup_plan(
        rune::extra_args(),
        std::env::var("STARSYNC_SERVER").ok().as_deref(),
        std::env::var("STARSYNC_SECRET").ok().as_deref(),
        std::env::var("STARSYNC_NAME").ok().as_deref(),
        std::env::var("STARSYNC_TEST_CLIP").ok().as_deref(),
    );
    let (audio, headless, no_audio_env) = audio_for_run();
    s.waker = Some(waker.clone());
    if !headless {
        // Window size/position/maximized memory (Dart `WindowMemory`),
        // persisted beside the settings file. Skipped under headless
        // tooling so snapshots and trees never touch the user's window.
        s.window_memory = platform::window::take_startup_memory();
    }
    // A clicked system notification lands off-thread: note it and
    // wake the poll (which raises the window / opens the chat).
    {
        let click_waker = waker.clone();
        rune_notify::on_click(move |click: rune_notify::Click| {
            state::notify::note_notification_click(
                click.get("payload") == Some("chat"),
                click.activation_token().map(str::to_owned),
            );
            click_waker();
        });
    }
    s.ensure_preview_opener();
    // Managed yt-dlp: probe what's here, download if missing,
    // daily-check if present (Dart `warmUp`).
    s.start_ytdlp_update(false);
    s.pasteboard.set_waker(waker.clone());
    s.health_prober = state::HealthProber::new(waker.clone());
    s.image_cache = Some(rune::ImageCache::new(waker.clone()));
    // The only place audio turns on: windowed runs without the
    // headless/no-audio gates (`State::default` stays false, and
    // `cfg(test)` builds never open a device — sfx.rs).
    s.audio_flag = audio;
    s.settings = state::ConnectSettings::load_default();
    s.identification.load(s.settings.dir());
    s.queue_library_art();
    if let Some(dir) = s.settings.dir() {
        s.diag_file =
            state::diag::DiagFile::open(dir.join("logs").join("starsync.log"));
    }
    // Diag worker: batch POSTs + log-file appends off the UI thread.
    s.diag_worker = Some(state::diag::DiagWorker::start(
        waker.clone(),
        s.diag_file.path().map(|p| p.to_path_buf()),
    ));
    // Settings take effect at start: the video volume begins at the
    // stored one, Space holds use the stored timings, the hwdec /
    // config drafts start from the stored texts, and the env profile
    // overrides are recorded (STARSYNC_NAME / STARSYNC_COLOR win in
    // profile_name/hello_color — see State::profile_name).
    s.volume = s.settings.player_volume;
    s.space.timing = s.settings.space_timing();
    s.hwdec_custom_text = rune::TextEdit::new(&s.settings.hwdec_custom.clone());
    s.config_address_text = rune::TextEdit::new(&s.settings.config_address.clone());
    // Update flow (Dart AppGraph/AppShell): What's new from the signed
    // manifest, automatic check on open and every four hours (skipped by
    // headless tooling).
    s.start_update_flow(headless);
    s.env_name = std::env::var("STARSYNC_NAME").ok().filter(|v| !v.trim().is_empty());
    s.env_color = std::env::var("STARSYNC_COLOR").ok().filter(|v| !v.trim().is_empty());
    s.party_name = rune::TextEdit::new(&s.settings.name.clone());
    s.party_hex = rune::TextEdit::new(s.settings.profile_color.trim_start_matches('#'));
    s.host_port_text = rune::TextEdit::new(&s.settings.host_port.clone());
    s.host_secret_text = rune::TextEdit::new(&s.settings.host_secret.clone());
    s.avatar_fetcher = Some(state::avatars::AvatarFetcher::start(waker.clone()));
    s.art_fetcher = Some(state::avatars::AvatarFetcher::start(waker.clone()));
    s.cookies_dir = Some(platform::paths::data_dir_current().join("yt-dlp"));
    s.migrate_legacy_cookies();
    s.refresh_cookies_summary();
    s.watch_store = files::WatchStore::load_default();
    // Headless-proof seed (like the env auto-join): point the Files
    // tab at a folder and scan it synchronously at startup, so a
    // `--snap` of a populated library needs no clicks and no server.
    // In-memory only (not persisted as a watched folder).
    if let Ok(dir) = std::env::var("STARSYNC_FILES_DIR") {
        let dir = dir.trim().to_owned();
        if !dir.is_empty() {
            if !s.settings.folders.contains(&dir) {
                s.settings.folders.push(dir.clone());
            }
            let scan = files::scan_folder_sync(&dir);
            s.files_scans.insert(dir, scan.into());
            s.files_lib_dirty = true;
            s.library_source = state::LibrarySource::Files;
        }
    }
    // Spike wiring (like the env auto-join): put this file up
    // relayed once online, for the two-process relay-source check.
    s.put_up_pending = std::env::var("STARSYNC_PUT_UP_FILE")
        .ok()
        .filter(|v| !v.trim().is_empty());
    s.prefill_from_settings();
    s.identity = Some(IdentityStore::load_default());
    // Jellyfin (spike wiring like the env auto-join): load linked
    // accounts + track prefs, validate stored
    // tokens and authenticate any STARSYNC_JELLYFIN env entries.
    // The sign-in UI lands with the library-shell slice.
    s.jellyfin_accounts = Some(std::sync::Arc::new(std::sync::Mutex::new(
        jellyfin::AccountsStore::load_default(),
    )));
    s.jellyfin_prefs = Some(std::sync::Arc::new(std::sync::Mutex::new(
        jellyfin::TrackPrefsStore::load_default(),
    )));
    let jellyfin_service = jellyfin::JellyfinService::new(waker.clone());
    s.jellyfin_service = Some(jellyfin_service.clone());
    let thumb_waker = waker.clone();
    s.thumb_factory = Some(Box::new(move || {
        files::ThumbService::new_with_grabbers(
            files::thumbnails::default_cache_dir(),
            vec![
                Box::new(files::thumbnails::MpvGrabber),
                Box::new(files::thumbnails::MpvGrabber),
            ],
            thumb_waker,
        )
    }));
    s.seed_jellyfin_env(&jellyfin_service);
    // Restore the saved route stack only when no snap scene seeded one.
    if s.browse_stack.len() == 1 && matches!(s.browse_stack[0], state::library::BrowseRoute::Home) {
        s.restore_browse_location();
    }
    if let Some(source) = plan.clip.clone() {
        let target = (1280, 720);
        eprintln!(
            "starsync: audio={audio} (headless_tooling={headless}, STARSYNC_NO_AUDIO={no_audio_env})"
        );
        let options = SessionOptions { audio, ..Default::default() };
        // Deterministic tooling and mixed clip + invite launches need
        // their initial session before the first frame or room dial.
        if !headless && plan.auto_join.is_none() && plan.offer.is_none() {
            s.local_clip_mode = true;
            s.status = "opening…".to_owned();
            s.stage_local_open(source, target, waker.clone(), options);
        } else {
            match Session::open_exported(source, Vec::new(), target, waker.clone(), options) {
                Ok(mut session) => {
                    s.shader_open_problem = state::configure_video(&mut session, &s.settings);
                    session.set_volume(s.volume);
                    session.set_muted(s.muted);
                    session.set_rate(s.rate);
                    if s.paused {
                        session.pause();
                    }
                    s.session = Some(session);
                    s.status = "opening…".to_owned();
                }
                Err(error) => {
                    s.error = Some(error);
                    refresh_status(s);
                }
            }
        }
        if s.session.is_some() && plan.auto_join.is_none() && plan.offer.is_none() {
            s.local_clip_mode = true;
        }
    }
    if let Some(params) = plan.auto_join.clone() {
        eprintln!("starsync: auto-join {}:{}", params.host, params.port);
        s.begin_connect_with(params, Box::new(WsLink::new(waker.clone())), waker.clone());
    } else if let Some(offer) = plan.offer.clone() {
        eprintln!("starsync: invite offer for {}", offer.address());
        s.offer_invite(offer);
    }
    // A cold-start open link (browser extension, app not running yet):
    // hand it to the confirm card like the clipboard invite check
    // below, never via the clip/local-open path.
    if let Some(url) = plan.open_link.clone() {
        s.offer_open_link(url);
    }
    // Your server (Dart `AppGraph` + `Navigation.start`): the app always
    // runs its own server; boot it early on loopback and connect home
    // unless an explicit external auto-join is active or a local clip
    // spike is playing. Headless tooling (--snap/--tree/--frames) stays
    // server-free for deterministic seeds and tests.
    let own_server_opt_out = std::env::var("STARSYNC_NO_OWN_SERVER")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    if !headless && !own_server_opt_out {
        s.your_server.autoconnect = plan.auto_join.is_none() && !s.local_clip_mode;
        s.start_own_server(waker.clone());
    }
    // One clipboard invite check after the first frame (Dart reads
    // it once after runApp, and again on every focus gain) —
    // except under headless tooling, whose host never answers
    // clipboard reads and would hang the run (A/B vs main).
    s.clip_checks_enabled = !headless;
    s.request_clipboard_offer_check();
}

// mpv_get_property can block behind the first video decoder initialization.
// Keep pumping frames and errors, but defer sampling at most one meter tick
// so audio-only media and paused sessions never wait for a nonexistent frame.
fn local_meter_wait(deadline: f64, now: f64, has_frame: bool, failed: bool) -> Option<Duration> {
    (!failed && !has_frame && now < deadline)
        .then(|| Duration::from_secs_f64((deadline - now).min(0.25)))
}

fn progress_pixel_changed(before: f64, after: f64, duration: f64, width: u32) -> bool {
    if duration <= 0.0 {
        return false;
    }
    let pixel = |pos: f64| ((pos / duration).clamp(0.0, 1.0) * f64::from(width)).floor();
    pixel(before) != pixel(after)
}

/// Keep heartbeat comparisons off the playback and queue paths. Only
/// compare compact room snapshots without extension payloads, countdowns
/// or elapsed-time presence labels. The full comparison includes member
/// identity, order, profile, capabilities, errors and relay status.
fn quiet_room(room: &starsync_core::StateBroadcast) -> bool {
    room.media.is_none() && room.transport == "held"
        && room.queue.is_empty() && room.queue_play.is_none() && room.queue_pass.is_empty()
        && room.hold.is_none() && room.advance.is_none() && room.extra.is_empty()
        && room.members.len() <= 16
        && room.members.iter().all(|m| {
            m.presence == "in" && m.since.is_none() && m.gone_since.is_none()
                && !m.loading && m.extra.is_empty()
                && m.jf.as_ref().is_none_or(|access| access.len() <= 8)
        })
}

/// Per-frame: take new frames, resize the render target to the video area,
/// sample position at display cadence for visible controls and keep
/// background playback bookkeeping on the slower meter.
fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    s.ui_clock = now;
    s.render_scale = tx.scale();
    let toast_seq_before = s.toasts.seq();
    poll_window_memory(s, now, tx);
    // Fold height glides are state-driven: keep frames coming
    // until they land, and report the change so the view
    // re-commits with the new progress each frame.
    let fold_animating = s.fold_animating();
    if fold_animating {
        tx.wake_after(Duration::from_millis(16));
        tx.animated();
    }
    let mut changed = fold_animating;
    changed |= view::session::radial::poll(s, now, tx);
    if s.poll_updater(now, tx) {
        changed = true;
    }
    // Shell surfaces: toast expiry + clipboard settlements run
    // whether or not a sync session is up.
    if s.poll_toasts(now, tx) {
        changed = true;
    }
    changed |= s.poll_shot_saves(tx);
    if s.poll_pasteboard(tx) {
        changed = true;
    }
    if s.poll_instance(tx) {
        changed = true;
    }
    if s.poll_clipboard_offer_check(tx) {
        changed = true;
    }
    // Own server: start notices, share/lookup clocks, hosted-file replies.
    if s.poll_own_server(now, tx) {
        changed = true;
    }
    // Chat field takes focus when the panel opens (Dart
    // ChatPanel.initState requestFocus).
    if s.chat_focus_pending {
        s.chat_focus_pending = false;
        if s.chat_open {
            tx.focus("chat-input", false);
            changed = true;
        }
    }
    if s.poll_health(now, tx) {
        changed = true;
    }
    changed |= s.poll_schedule(now, tx);
    if s.poll_link_preview(now) {
        changed = true;
    }
    if s.poll_library(now, tx) {
        changed = true;
    }
    // Jellyfin auth outcomes land whether or not a sync session is
    // up (env seeding/validate run from startup).
    s.poll_jellyfin_auth();
    if s.poll_jellyfin_signin_at(now, tx) {
        changed = true;
    }
    if s.poll_avatars(tx) {
        changed = true;
    }
    if s.poll_art(tx.scale()) {
        changed = true;
    }
    if s.poll_image_lab(tx.scale()) {
        changed = true;
    }
    if s.poll_image_readiness() {
        changed = true;
    }
    if s.take_image_fade_dirty() {
        // A new image landed or became ready: this poll commit is unprompted,
        // so mark it animated for the fade-in and swap crossfade.
        tx.animated();
        changed = true;
    }
    changed |= s.poll_cookie_import();
    if s.poll_ytdlp_download(now) {
        changed = true;
    }
    if s.poll_system_notes(now) {
        changed = true;
    }
    if s.poll_notification_clicks(tx) {
        changed = true;
    }
    s.observe_member_names();
    if s.name_prompt_open && !s.name_prompt_focused {
        s.name_prompt_focused = true;
        tx.focus("name-card-name", false);
        changed = true;
    }
    if s.poll_profile_pushes_at(state::wall_secs()) {
        changed = true;
    }
    // Space hold: tick the gesture on the frame clock so a hold fires
    // BRB / continue-without without waiting for a key event. At
    // vsync pace (Dart ticks the hold from a per-frame Ticker,
    // app_keys.dart:48-51; a 50 ms wake stepped the hold pill).
    if s.space.down() {
        if modal_dismiss(s).is_some() {
            s.space_cancel();
        } else {
            s.space_tick(now);
        }
        tx.wake_after(Duration::from_millis(16));
        changed = true;
    }
    // AFK watch: visibility safety net + the 1 s tick (Dart's
    // coordinator ticker).
    if s.poll_afk(now, tx) {
        changed = true;
    }
    // Session-log upload tick (10 s; marks force it sooner): the
    // POSTs run on the diag worker thread, never here.
    if s.poll_diag_upload(sync::now_ms()) {
        changed = true;
    }
    changed |= s.poll_queue_preview(now, tx);
    if s.update_transport_visibility(now) {
        changed = true;
        // Subtitle lift follows the bar (mpv `sub-pos`).
        if let Some(session) = &s.session {
            s.apply_sub_pos_to(session);
        }
    }
    if s.poll_volume_flash(now, tx) {
        changed = true;
    }
    if s.poll_quick_chat_idle(now, tx) {
        changed = true;
    }
    if s.poll_mini_snap(now, tx) {
        changed = true;
    }
    // Wake at the auto-hide deadline so the bar hides on time
    // even when no frames are being produced.
    if s.transport_visible && !s.paused {
        if let Some(at) = s.last_pointer_at {
            let left = at + 3.0 - now;
            if left > 0.0 {
                tx.wake_after(Duration::from_secs_f64(left.min(3.0)));
            }
        }
    }
    if s.fullscreen != s.fullscreen_applied {
        tx.set_full_screen(s.fullscreen);
        s.fullscreen_applied = s.fullscreen;
        changed = true;
    }
    let mut sampled_marks = false;
    let mut player_error_diag: Option<String> = None;
    let mut shader_log_diag: Option<String> = None;
    let scale = tx.scale();
    let target = (
        (s.video_size.0 * scale).round().max(0.0) as u32,
        (s.video_size.1 * scale).round().max(0.0) as u32,
    );
    let target_step = if s.session.is_some() {
        Some(s.render_target_settle.request(now, target))
    } else {
        s.render_target_settle = Default::default();
        None
    };
    let (smooth, progress_line) = position_ui(s);
    if let Some(session) = &mut s.session {
        // Resize settle (Dart `VideoOutputSizer`): the first valid
        // target goes straight to mpv; a drag only retargets once the
        // final size holds for the delay, then the wake lands it.
        if let Some(step) = target_step {
            match step {
                TargetStep::Apply(size) => session.set_target(size),
                TargetStep::Wait(seconds) => {
                    tx.wake_after(Duration::from_secs_f64(seconds.max(0.0)));
                }
                TargetStep::Idle => {}
            }
        }
        // A mounted NativeSurface wakes Rune and supplies its own frames.
        // Software Pixels and changes to the surface geometry need a new view.
        let previous_size = session.size();
        if session.poll() && (!session.is_exported() || session.size() != previous_size) {
            changed = true;
        }
        if shader_log_diag.is_none() {
            shader_log_diag = session.take_shader_error();
        }
        // With a live sync side the coordinator's 1 s report carries the
        // player error to the server; don't steal it here.
        if s.sync.is_none() {
            if let Some(error) = session.take_error() {
                let diag_line = format!("player error: {error}");
                s.error = Some(error);
                changed = true;
                player_error_diag = Some(diag_line);
            }
        }
        if let Some(bili) = s.page_request.bili.as_mut() {
            changed |= bili.poll(session);
        }
        // A relay viewer may be paused and have no local page or translation worker.
        if session.subtitles_pending() || s.page_request.bili.as_ref().is_some_and(|b| b.busy()) {
            tx.wake_after(Duration::from_millis(100));
        }
        let paused = session.is_paused();
        changed |= paused != s.paused;
        s.paused = paused;
        let wait = s.local_meter_deadline.and_then(|deadline| {
            local_meter_wait(deadline, now, session.has_frame(), player_error_diag.is_some())
        });
        if wait.is_none() {
            s.local_meter_deadline = None;
        }
        let sample = wait.is_none() && player_error_diag.is_none();
        let meter = sample && (s.last_sample <= 0.0 || now - s.last_sample >= 0.25);
        let position = if meter || (sample && smooth && !paused) { session.position() } else { None };
        let duration = if meter { session.duration() } else { None };
        if meter {
            s.last_sample = now;
            let buffered = session.buffered_secs();
            let cached = session.cached_ranges();
            let ranges = starsync_core::CachedRanges { ranges: cached.ranges, to_end: cached.to_end };
            changed |= (smooth || progress_line)
                && (buffered != s.buffered || ranges != s.cached_ranges);
            s.buffered = buffered;
            s.cached_ranges = ranges;
            let hwdec = session.hwdec_current();
            if !hwdec.is_empty() && hwdec != s.hwdec_seen {
                eprintln!("starsync: hwdec-current={hwdec}");
                s.hwdec_seen = hwdec.clone();
            }
            s.hwdec = hwdec;
            s.ao = session.audio_output();
            if let Some((_, modifier, _)) = session.frame_info() {
                s.modifier = Some(modifier);
            }
            // Chapters/tracks resample with the meter (menus, marks,
            // dots, badges); a change rebuilds the chrome.
            sampled_marks = true;
            if session.take_metadata_dirty() {
                let chapters = session.chapters();
                if chapters != s.chapters {
                    s.chapters = chapters;
                    changed = true;
                }
                let tracks = session.tracks();
                if tracks != s.tracks {
                    s.tracks = tracks;
                    changed = true;
                }
            }
        }
        if let Some(delay) = wait {
            tx.wake_after(delay);
        } else if !paused {
            if smooth {
                tx.wake_after(Duration::from_millis(16));
            } else {
                tx.wake_after(Duration::from_secs_f64((s.last_sample + 0.25 - now).max(0.001)));
            }
        }
        let previous = s.position;
        let old_duration = s.duration;
        if s.note_position_sample(position, duration) {
            changed |= smooth || (progress_line && (s.duration != old_duration
                || progress_pixel_changed(previous, s.position, s.duration, target.0)));
        }
    }
    if sampled_marks {
        // Capture against the player we sampled, before a swap in the
        // sync drain can replace its opening or stop its reporter.
        s.sample_watch_timeline();
    }
    tx.set_keep_awake(s.keep_awake());
    if let Some(line) = player_error_diag {
        s.diag(&line);
    }
    // A shader that failed in mpv (render-error log) turns shaders
    // off with a toast (Dart `_onLog`); a saved choice that cannot
    // run is reported at the first poll with a player up.
    if let Some(text) = shader_log_diag {
        s.shader_log_failed(&text, now);
        changed = true;
    }
    if s.session.is_some() && s.shader_failure_at_open(now) {
        changed = true;
    }
    // The open-time track pick re-applies once the list settles
    // (waitForTracks gate).
    if sampled_marks && !s.tracks.is_empty() && s.apply_pending_track() {
        changed = true;
    }
    // Local-only watch tracking rides the same ~4 Hz sample.
    if s.local_play.is_some() && !s.local_opening.pending() {
        let (pos, dur, paused) = (s.position, s.duration, s.paused);
        s.local_watch_sample(pos, dur, !paused);
    }

    // Sync drain: link events -> connection + coordinator -> sink and
    // back out; then both clocks tick. The session slot is handed to the
    // sink for the drain (no rendering happens concurrently).
    if s.sync.is_some() {
        let clock_now = now;
        let now = sync::now_ms();
        let mut session_slot = s.session.take();
        let mut out_msgs: Vec<starsync_core::ClientMsg> = std::mem::take(&mut s.pending_out);
        let sub_pos_now = s.current_sub_pos();
        let mut notice_events: Vec<state::notify::NoticeEvent> = Vec::new();
        let mut fun_requests: Vec<String> = Vec::new();
        let mut wake_ms = 250;
        let mut viewer_unloaded = false;
        {
            // Disjoint field borrows: the sink holds the opener while
            // the connection/coordinator borrow their own fields.
            let SyncSide {
                link,
                conn,
                coord,
                waker,
                audio,
                opener,
                jellyfin,
            } = s.sync.as_mut().expect("checked above");
            // The account picture feeds the viewer plan's
            // ownJellyfin predicate, caps.jellyfin at the next dial
            // and report.jf's linked set (refreshed each drain).
            if let Some(store) = &s.jellyfin_accounts {
                let store = store.lock().unwrap_or_else(|e| e.into_inner());
                let linked = coord.refresh_jellyfin_servers(store.account_revision(), || store.linked_server_ids());
                conn.set_jellyfin_capability(linked);
            }
            coord.set_auto_advance(s.settings.auto_advance);
            let events = link.poll_events();
            let before = conn.state().clone();
            // Only suppress view commits. Still deliver every frame to
            // both state machines, including duplicate states for liveness.
            let idle = before.online() && session_slot.is_none() && s.local_play.is_none()
                && s.relay_source.is_none() && s.source_note.is_none()
                && s.probe_url.is_none() && s.jf_link_pending.is_none()
                && coord.idle_wake_ms(now).is_some();
            changed |= events.iter().any(|event| match event {
                sync::link::LinkEvent::Frame(starsync_core::ServerMsg::Pong(_)) => false,
                sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(room)) if idle => {
                    !quiet_room(room) || coord.last_state() != Some(room)
                }
                _ => true,
            });
            for event in &events {
                if let sync::link::LinkEvent::Frame(starsync_core::ServerMsg::Welcome(welcome)) = event {
                    if let Some(url) = &welcome.anime_flow {
                        s.settings.remember_anime_flow(url);
                    }
                }
            }
            let backend = RealBackend {
                session: &mut session_slot,
                preload: &mut s.preload,
                target,
                waker: waker.clone(),
                audio: *audio,
                settings: &s.settings,
                shader_open_problem: &mut s.shader_open_problem,
                live: false,
                #[cfg(test)]
                no_player: s.no_player,
            };
            let mut sink = SessionSink::new(backend, &mut **opener, jellyfin.as_mut());
            sink.queue_art = Some(&s.art_bytes);
            let had_fault = s.page_request.fault.is_some();
            sink.page = std::mem::take(&mut s.page_request);
            // The dialled endpoint feeds the viewer plan (/m/, /j/,
            // /r/ URLs) and the sink's own-server page exclusion; the
            // token half arrives with each welcome in the coordinator.
            if let Some(params) = conn.params() {
                coord.set_server_endpoint(&params.host, params.port);
                sink.set_server(&params.host, params.port);
            }
            for event in &events {
                s.room_captions.event(event);
                let intents = conn.on_event(event, now);
                apply_intents(conn, &mut **link, intents);
                let was_unloaded = coord.playback_unloaded();
                let msgs = coord.on_link_event(event, now, &mut sink);
                viewer_unloaded |= !was_unloaded && coord.playback_unloaded();
                out_msgs.extend(msgs);
            }
            let tick_intents = conn.tick(now, link.is_open());
            let tick_msgs = coord.tick(now, &mut sink);
            out_msgs.extend(tick_msgs);
            // Clock traffic still flows, including the pong that can
            // restore an unstable connection. Only visible changes commit.
            changed |= conn.state() != &before;
            if conn.state().online() && s.local_play.is_none() {
                if let Some(delay) = coord.idle_wake_ms(now) {
                    wake_ms = delay;
                }
            }
            // Empty reports still carry the client's Jellyfin access to
            // peers. Any resulting membership update arrives via State.
            changed |= out_msgs.iter().any(|msg| match msg {
                starsync_core::ClientMsg::Ping(_) => false,
                starsync_core::ClientMsg::Report(report) if idle
                    && report.media_id == Some(0) && report.error.is_none()
                    && report.position == 0.0 && report.buffered == 0.0
                    && report.duration.is_none() && report.edge.is_none()
                    && report.from.is_none() && report.extra.is_empty() => {
                        !coord.last_state().is_some_and(quiet_room)
                    }
                _ => true,
            });
            let opened = sink.take_opened();
            changed |= had_fault != sink.page.fault.is_some();
            s.page_request = std::mem::take(&mut sink.page);
            drop(sink);
            if opened && coord.own_passed_link().is_some() {
                if let Some(bili) = s.page_request.bili.as_mut() {
                    bili.start_for_room();
                }
            }
            changed |= s.room_captions.apply(session_slot.as_mut(), opened, s.waker.as_ref());
            if let Some(msg) = s.room_captions.outgoing(s.page_request.bili.as_deref()) {
                out_msgs.push(msg);
            }
            if session_slot.is_none() {
                s.page_request.bili = None;
            }
            if opened || session_slot.is_none() {
                s.pending_track_pick = None;
            }
            if let Some(pb) = jellyfin.as_mut() {
                if let Some(pick) = pb.take_pending_tracks() {
                    s.pending_track_pick = Some(pick);
                }
            }
            if opened {
                changed = true;
                s.error = None;
                if let Some(session) = session_slot.as_mut() {
                    session.set_volume(s.volume);
                    session.set_muted(s.muted);
                    session.set_rate(s.rate);
                    session.set_sub_pos(sub_pos_now);
                }
            }
            apply_intents(conn, &mut **link, tick_intents);
            for msg in &out_msgs {
                link.send(msg);
            }
            s.chat_count = coord.chat_lines().len();
            notice_events.extend(coord.take_notice_events());
            fun_requests.extend(coord.take_fun_requests());
        }
        if !fun_requests.is_empty() {
            #[cfg(not(test))]
            for message in fun_requests {
                crate::sync::fun::launch_run_terminal(&message);
            }
        }
        if viewer_unloaded {
            // The out card reads the room clock. Clear samples belonging
            // to the released player before showing any replacement.
            s.paused = true;
            s.position = 0.0;
            s.duration = 0.0;
            s.buffered = 0.0;
            s.last_sample = 0.0;
            s.cached_ranges = Default::default();
            s.scrub_pos = None;
            s.timeline_hover = None;
            s.tracks.clear();
            s.chapters.clear();
            s.hwdec.clear();
            s.ao.clear();
            s.modifier = None;
            s.close_player_overlays();
        }
        // The notifier: feed/chat/nudge events through the policy
        // (toasts + sounds, gated by the notice/sound settings),
        // then the status detectors (member errors, starting now).
        for event in &notice_events {
            s.handle_notice(event, clock_now);
        }
        if s.poll_notice_detectors(clock_now) {
            changed = true;
        }
        if s.poll_player_media() {
            changed = true;
        }
        s.session = session_slot;
        s.poll_room_watch(now);
        s.poll_preload(target);
        s.sync_chat_seen();
        // Relay-source side: the env put-up fires once online; the
        // coordinator's serve/stop actions drive the source
        // channel; its events ride the status note.
        s.put_up_file_if_ready();
        let queue_probe = s.poll_link_probes();
        s.poll_jellyfin_link();
        if s.poll_jellyfin_queue(clock_now) {
            changed = true;
        }
        if s.poll_queue_probes(clock_now, queue_probe) {
            changed = true;
        }
        if s.poll_queue_continuation() {
            changed = true;
        }
        s.drain_source_actions();
        // Promote the old head before preparing the next guest feed.
        s.poll_warm_guest();
        s.poll_source_events();
        tx.wake_after(Duration::from_millis(wake_ms));
    }
    // Navigation arrival: a friend's server welcomed this client (seeded
    // test sides included) -> place friend; or it stopped sharing -> home.
    if s.place == state::Place::None
        && s.sync.as_ref().is_some_and(|side| {
            side.conn.state().online() || side.conn.state().retrying()
        })
    {
        s.place = state::Place::Friend;
        changed = true;
    }
    if s.handle_friend_closed(tx) {
        changed = true;
    }
    if s.maybe_return_home_after_join() {
        changed = true;
    }
    // Connection-state changes land in the diagnostics ring.
    {
        let label = s
            .sync
            .as_ref()
            .map(|side| side.conn.state().label())
            .unwrap_or_default();
        if label != s.last_conn_diag_label {
            if !label.is_empty() && label != "closed" {
                s.diag(&format!("connection: {label}"));
            }
            s.last_conn_diag_label = label;
        }
    }
    // Minimal-player state polls (countdown, start card, skip
    // announce, jellyfin neighbourhood) ride every frame.
    s.refresh_countdown(sync::now_ms());
    s.poll_live(sync::now_ms());
    let was_started = s.start_started;
    s.poll_start_card();
    changed |= s.start_started != was_started;
    if !s.start_started && s.start_media_id.is_some() && s.start_art_until > now {
        tx.wake_after(Duration::from_secs_f64(s.start_art_until - now));
    }
    changed |= s.poll_skip_announce(now);
    if s.poll_jf_adjacent() {
        changed = true;
    }
    changed |= s.poll_danmaku(now, tx);
    if s.toasts.seq() != toast_seq_before {
        // A toast shown by a poll handler still enters from an unprompted
        // commit; animate it so the pill fades/scales in instead of popping.
        tx.animated();
        changed = true;
    }
    changed
}

// A hidden live band is blank in both skins. Keep the meter sampling
// for room and live-edge calculations without scheduling a UI animation.
fn position_ui(s: &State) -> (bool, bool) {
    let smooth = s.transport_visible || s.player_mode() == state::PlayerMode::Mini;
    (smooth, s.settings.progress_line && !s.is_live())
}

/// Rune delivers native primary shortcuts as Command, but a modified
/// Text event can also reach preview. Only match a single ASCII key.
fn shortcut_char(key: &rune::KeyEvent) -> Option<char> {
    let c = match &key.key {
        rune::Key::Command(c) => *c,
        rune::Key::Text(text) if text.len() == 1 => char::from(text.as_bytes()[0]),
        _ => return None,
    };
    c.is_ascii().then(|| c.to_ascii_lowercase())
}

fn global_shortcut(key: &rune::KeyEvent) -> bool {
    (key.mods.ctrl || key.mods.cmd) && !key.mods.alt
        && matches!((shortcut_char(key), key.mods.shift), (Some(','), false) | (Some('b'), true))
}

/// Match the shell layer order from front to back. Both key preview and
/// the unfocused fallback must defer to the same dialog.
fn modal_dismiss(s: &State) -> Option<fn(&mut State)> {
    use state::{LibrarySource, PlayerMode, ShellTab};
    let close: fn(&mut State) = if s.picker_open {
        State::close_picture_picker
    } else if s.picture_view.is_some() {
        State::close_picture_view
    } else if s.profile_card_open {
        State::close_profile_card
    } else if s.selected_member.is_some() {
        State::close_person
    } else if s.jf_adding && s.tab != ShellTab::Settings
        && s.jf_flow.as_ref().is_some_and(|f| f.reconnect.is_some())
    {
        State::close_jf_add
    } else if s.confirm_show_mark.is_some() {
        State::confirm_show_mark_cancel
    } else if s.context_menu.is_some() {
        State::close_context_menu
    } else if s.link_menu_url.is_some() {
        |s| s.link_menu_url = None
    } else if s.members_open && s.sync.is_some() {
        |s| s.members_open = false
    } else if s.name_prompt_open {
        State::name_prompt_cancel
    } else if s.updater.go_back_confirm.is_some() {
        State::stay_on_test_build
    } else if s.updater.dialog_open {
        State::close_update_dialog
    } else if s.whatsnew_open {
        State::dismiss_whats_new
    } else if s.handoff.is_some() {
        State::close_handoff
    } else if s.leave_confirm_open {
        State::cancel_leave_confirm
    } else if s.problem_open {
        State::close_problem
    } else if s.join_open {
        State::close_join_popover
    } else if s.player_mode() == PlayerMode::Full {
        return None;
    } else if s.tab == ShellTab::Schedule && s.schedule.menu.is_some() {
        State::schedule_close_menu
    } else if s.tab == ShellTab::Schedule && s.schedule.chooser.is_some() {
        State::schedule_dismiss_chooser
    } else if s.tab == ShellTab::Library && s.library_source == LibrarySource::Files
        && (s.identification.wrong_show.is_some() || s.identification.episode_numbers.is_some())
    {
        |s| s.identification.close_dialogs()
    } else {
        return None;
    };
    Some(close)
}

/// Session keyboard (Dart GUIDE "Keyboard shortcuts", verified
/// against `session_player.dart:420-458` + `space_key.dart`; keys
/// never act while typing in a text field — `tx.text_focused()`, which
/// also keeps Tab native there): Space is the gesture (down here, up
/// on the session root's `on_key_up`, holds ticked from `poll`; the
/// root's `on_key_preview` claims Tab before focus navigation, this
/// handler covers the nothing-focused case), ←/→ seek ∓10 s,
/// Shift+→ skips 1:30 (+90 s, no Shift+← binding in Dart), ↑/↓ volume,
/// M mute, Tab chat, F fullscreen, Esc closes person panel, then
/// fullscreen, then chat. PgUp/PgDn step chapters as mpv does.
pub(crate) fn on_key(s: &mut State, key: &rune::KeyEvent, tx: &mut Tx) -> bool {
    // Any key is activity (auto sit-out, Dart `markInput`).
    s.mark_input_clock(tx.clock());
    if let Some(close) = modal_dismiss(s) {
        if matches!(key.key, rune::Key::Escape) {
            close(s);
            return true;
        }
        return false;
    }
    if matches!(key.key, rune::Key::Escape) && s.shot_preview.take().is_some() {
        return true;
    }
    // The screenshot selection claims every key while it is up
    // (Dart `ShotOverlay`'s KeyboardClaim): Esc drops/cancels,
    // Enter picks, T switches the subtitles.
    if s.shot.is_some() {
        let modified = key.mods.ctrl || key.mods.alt || key.mods.cmd;
        let is_t = matches!(&key.key, rune::Key::Text(text) if text.eq_ignore_ascii_case("t"));
        let shot_key = state::screenshots::shot_key_for(
            matches!(key.key, rune::Key::Escape),
            matches!(key.key, rune::Key::Enter),
            is_t,
            modified,
        );
        if let Some(shot_key) = shot_key {
            s.shot_key(shot_key, tx);
        }
        return true;
    }
    // Library search Esc (browser.dart `_onKey`): clear the search
    // first — even with the search field focused — then (next Esc)
    // go back. The chat field's Esc is claimed earlier in preview.
    if matches!(key.key, rune::Key::Escape)
        && s.tab == state::ShellTab::Library
        && s.library_source == state::LibrarySource::Jellyfin
        && s.player_mode() != state::PlayerMode::Full
        && tx.focused() != Some("chat-input")
        && (s.library_search_term.is_some() || !s.library_search.text.is_empty())
    {
        s.clear_library_search();
        return true;
    }
    // Anywhere keys (GUIDE "Keyboard shortcuts"): Ctrl+, opens the
    // last-shown Settings page; Ctrl+Shift+B marks a problem. Both
    // stay live while a text field is focused (Dart CallbackShortcuts
    // and AppKeys check before textInputFocused; preview lets them
    // through the field's gate too).
    if global_shortcut(key) {
        if shortcut_char(key) == Some(',') {
            s.select_tab(state::ShellTab::Settings);
        } else {
            s.mark_problem("", tx.clock());
        }
        return true;
    }
    if tx.text_focused() {
        return false;
    }
    // Ctrl+V outside a text field (app_shell.dart `_onKey`): invite
    // → join offer, link/file → handoff card; with the Up next
    // panel open it adds straight to the queue (queue_ui `_paste`).
    // A focused field pastes on its own (the gate above).
    let primary = key.mods.ctrl || key.mods.cmd;
    let command = primary && !key.mods.alt && !key.mods.shift;
    if command
        && shortcut_char(key) == Some('v')
    {
        if s.queue_panel_open && s.sync.is_some() {
            s.request_queue_paste(tx);
            return true;
        }
        s.request_handoff_paste(tx);
        return true;
    }
    // Ctrl+F focuses library search too (GUIDE "Jellyfin library").
    if command
        && shortcut_char(key) == Some('f')
        && s.tab == state::ShellTab::Library
        && s.library_source == state::LibrarySource::Jellyfin
        && s.player_mode() != state::PlayerMode::Full
    {
        tx.focus("library-search", false);
        return true;
    }
    // `/` focuses library search (the field's `Search  ( / )` hint).
    if !primary && !key.mods.alt && matches!(&key.key, rune::Key::Text(text) if text == "/")
        && s.tab == state::ShellTab::Library
        && s.library_source == state::LibrarySource::Jellyfin
        && s.player_mode() != state::PlayerMode::Full
    {
        tx.focus("library-search", false);
        return true;
    }
    let full = s.player_mode() == state::PlayerMode::Full;
    if matches!(key.key, rune::Key::Escape) {
        // Dart's chain (session_player.dart): menus/panel, chat,
        // fullscreen, shrink the player — then (mini) ask to leave.
        // Player menus and the Up next panel are Dart popup routes:
        // Esc closes them before any player key. The settings panel is
        // not a route; its Esc is a full-player key (debounced).
        if s.player_menus_open() {
            s.close_player_menus();
            return true;
        }
        if s.player_panel_open && !full {
            s.player_panel_open = false;
            return true;
        }
        if s.quick_chat_open {
            s.close_quick_chat();
            return true;
        }
        // The chat panel's field Esc is claimed in preview; an
        // unfocused chat in the full player closes through the
        // debounced player chain below. The mini takes only its leave
        // step (Dart `_globalKey` mini returns before `_playerKey`).
        // Library browser back (browser.dart `_onKey`): Esc goes back
        // a page when nothing above claimed it.
        if s.tab == state::ShellTab::Library
            && s.library_source == state::LibrarySource::Jellyfin
            && !full
            && s.browse_back()
        {
            return true;
        }
        if s.fullscreen && !full {
            s.exit_fullscreen();
            return true;
        }
        if full {
            // The full player's Esc (panel, chat, fullscreen, shrink)
            // is handled with the debounced player keys below.
        } else {
            return match s.player_mode() {
                state::PlayerMode::Full => unreachable!(),
                state::PlayerMode::Mini => {
                    s.mini_escape();
                    true
                }
                state::PlayerMode::None => false,
            };
        }
    }
    // Library browser back keys (browser.dart:180-184): Backspace,
    // Alt+Left, browser Back. Text fields returned above already.
    if !primary && !key.mods.shift && ((!key.mods.alt && matches!(key.key, rune::Key::Backspace | rune::Key::BrowserBack))
        || (key.mods.alt && matches!(key.key, rune::Key::Left)))
    {
        if s.tab == state::ShellTab::Library
            && s.library_source == state::LibrarySource::Jellyfin
            && !full
            && s.browse_back()
        {
            return true;
        }
    }
    if !s.in_session() {
        return false;
    }
    // Modified keys must not fall through to bare player actions.
    if key.mods.alt || (primary && !(command && matches!(shortcut_char(key), Some('r' | 'f' | '0'..='6')))) {
        return false;
    }
    // Dart's player keys belong to the full player (the mini takes
    // only Esc); Space (anywhere in a server) and Tab stay live.
    // With a player menu/popover open the player keys (and Enter) are
    // off: the menu's own focus handles arrows and Enter.
    if full && s.player_menus_open() {
        return false;
    }
    match &key.key {
        rune::Key::Text(text) if text == " " => {
            s.space_down(tx.clock());
            tx.wake_after(Duration::from_millis(16));
            return true;
        }
        rune::Key::Tab => {
            s.toggle_chat();
            return true;
        }
        _ => {}
    }
    if !full {
        return false;
    }
    // Enter: the quick-chat box (Dart reads it before the 350 ms key
    // debounce; not while sitting out).
    if matches!(key.key, rune::Key::Enter) {
        let now = tx.clock();
        s.open_quick_chat(now);
        return if s.quick_chat_open {
            tx.focus("quick-chat-input", false);
            true
        } else {
            false
        };
    }
    let now = tx.clock();
    // Dart `_lastKeyAt` 350 ms gate (session_player.dart:392-394):
    // all `_playerKey` actions after Enter share it.
    if s.last_player_key_at.is_some_and(|last| now - last < 0.35) {
        return false;
    }
    let shortcut = shortcut_char(key);
    match &key.key {
        rune::Key::Text(text)
            if text.eq_ignore_ascii_case("s")
                && !key.mods.ctrl
                && !key.mods.alt
                && !key.mods.cmd =>
        {
            s.last_player_key_at = Some(now);
            if key.mods.shift {
                s.shot_whole_frame(tx);
            } else {
                s.open_shot_area(now);
            }
            true
        }
        rune::Key::Right if key.mods.shift => {
            s.last_player_key_at = Some(now);
            s.skip_forward_90(tx.scale());
            true
        }
        rune::Key::Left => {
            s.last_player_key_at = Some(now);
            s.keyboard_seek(-10.0, tx.scale());
            true
        }
        rune::Key::Right => {
            s.last_player_key_at = Some(now);
            s.keyboard_seek(10.0, tx.scale());
            true
        }
        // PgUp/PgDn: chapter stepping as mpv steps them (Dart
        // `stepChapter`, session_coordinator.dart:1485+); Dart stamps
        // `_lastKeyAt` before the result, even with no chapter.
        rune::Key::PageUp => {
            s.last_player_key_at = Some(now);
            s.step_chapter(1, tx.scale());
            true
        }
        rune::Key::PageDown => {
            s.last_player_key_at = Some(now);
            s.step_chapter(-1, tx.scale());
            true
        }
        // Ctrl+R: reload the video.
        _ if command && shortcut == Some('r') => {
            s.last_player_key_at = Some(now);
            s.reload_current();
            true
        }
        // > / Shift+N: next (Up next, else next episode); < /
        // Shift+P: previous episode. Unhandled when neither (Dart:
        // no timestamp on an unhandled press).
        rune::Key::Text(text)
            if *text == ">" || (key.mods.shift && text.eq_ignore_ascii_case("n")) =>
        {
            if s.play_next() {
                s.last_player_key_at = Some(now);
                true
            } else {
                false
            }
        }
        rune::Key::Text(text)
            if *text == "<" || (key.mods.shift && text.eq_ignore_ascii_case("p")) =>
        {
            if s.play_previous() {
                s.last_player_key_at = Some(now);
                true
            } else {
                false
            }
        }
        // ↑/↓: Dart steps volume without stamping `_lastKeyAt` (they
        // are still subject to the gate above after another key).
        rune::Key::Up => {
            let next = (s.volume + 5.0).clamp(0.0, 150.0);
            s.set_volume_to(next);
            s.flash_volume(now);
            true
        }
        rune::Key::Down => {
            let next = (s.volume - 5.0).clamp(0.0, 150.0);
            s.set_volume_to(next);
            s.flash_volume(now);
            true
        }
        rune::Key::Text(text) if text.eq_ignore_ascii_case("m") && !primary => {
            s.last_player_key_at = Some(now);
            toggle_mute(s);
            s.flash_volume(now);
            true
        }
        // Dart matches the F key with no modifier exclusion (Ctrl+F
        // also toggles fullscreen while the full player owns the keys).
        _ if shortcut == Some('f') && (command || matches!(key.key, rune::Key::Text(_))) => {
            s.last_player_key_at = Some(now);
            s.toggle_fullscreen();
            true
        }
        // Ctrl/Cmd+1…6 or 0 selects a shader preset.
        _ if command && shortcut.is_some() => {
            let preset = match shortcut {
                Some('0') => Some(starsync_core::ShaderPreset::Off),
                Some('1') => Some(starsync_core::ShaderPreset::A),
                Some('2') => Some(starsync_core::ShaderPreset::B),
                Some('3') => Some(starsync_core::ShaderPreset::C),
                Some('4') => Some(starsync_core::ShaderPreset::Aa),
                Some('5') => Some(starsync_core::ShaderPreset::Bb),
                Some('6') => Some(starsync_core::ShaderPreset::Ca),
                _ => None,
            };
            match preset {
                Some(preset) => {
                    s.last_player_key_at = Some(now);
                    s.set_shader_preset_live(preset, now);
                    true
                }
                None => false,
            }
        }
        // Esc dismisses the held wheel before leaving the player.
        rune::Key::Escape => {
            s.last_player_key_at = Some(now);
            if s.radial.take().is_some() { return true; }
            if s.player_panel_open {
                s.player_panel_open = false;
            } else if s.chat_open {
                s.close_chat();
            } else if s.fullscreen {
                s.exit_fullscreen();
            } else {
                s.collapse_player();
            }
            true
        }
        _ => false,
    }
}

/// Snap-only scene seeds (`--scene <name>` headless tooling):
/// populated surfaces without a server, labeled demo data.
fn scene_join_popover(s: &mut State) {
    s.settings.recents = vec![
        state::settings::Recent { name: "Bob's server".to_owned(), address: "example.org:9000".to_owned(), password: "pw".to_owned() },
        state::settings::Recent { name: String::new(), address: "offline.example:8080".to_owned(), password: String::new() },
    ];
    s.open_join_popover();
}

fn scene_library_demo(s: &mut State) {
    s.library_fake = Some(std::sync::Arc::new(state::library::demo_fake_library()));
}

/// Snap seed: the library demo with bright synthetic posters behind
/// the glass bar (contrast verification for the frosted bar). Tags
/// every demo item with a demo primary image and preloads bright
/// images under the demo account's URL keys (`http://demo.local:8096`,
/// the fixture account in the snap's XDG_DATA_HOME). Without that
/// account the scene still renders the placeholder library.
fn scene_library_bright(s: &mut State) {
    use starsync_core::{ImageRef, ImageType, JellyfinItem};
    const DEMO_BASE: &str = "http://demo.local:8096";
    fn tag(item: &mut JellyfinItem) {
        item.image_tags.insert(ImageType::Primary.api_name().to_owned(), "demo".to_owned());
        item.primary_image_aspect_ratio = Some(16.0 / 9.0);
    }
    let mut fake = state::library::demo_fake_library();
    for it in &mut fake.home.resume { tag(it); }
    for it in &mut fake.home.next_up { tag(it); }
    for it in &mut fake.home.recently_played { tag(it); }
    for (_, _, items) in &mut fake.home.latest { for it in items { tag(it); } }
    for it in &mut fake.browse { tag(it); }
    let mut refs: Vec<(String, ImageRef)> = Vec::new();
    let items = fake.home.resume.iter()
        .chain(fake.home.next_up.iter())
        .chain(fake.home.recently_played.iter())
        .chain(fake.home.latest.iter().flat_map(|(_, _, list)| list.iter()));
    for it in items {
        let Some(ref_) = it.image(ImageType::Primary) else { continue };
        if !refs.iter().any(|(id, _)| id == &it.id) {
            refs.push((it.id.clone(), ref_));
        }
    }
    let cache = state::library::new_image_cache();
    for (id, ref_) in &refs {
        let image = cache.load_scaled(demo_bright_art_png(id), 260.0, 1.0);
        for step in [160_i64, 240, 320, 480, 640, 960] {
            let url = crate::jellyfin::client::JellyfinClient::image_url_for(
                DEMO_BASE, ref_, Some(step), None, state::library::IMAGE_QUALITY,
            );
            s.insert_image(url, image.clone());
        }
    }
    s.library_fake = Some(std::sync::Arc::new(fake));
}

/// A generated bright, saturated "poster" (colorful gradient + white
/// highlights) so glass readability is judged over bright artwork.
fn demo_bright_art_png(id: &str) -> Vec<u8> {
    use image::ImageEncoder as _;
    let seed = id.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(u32::from(b)));
    let hue0 = (seed % 360) as f32 / 360.0;
    let img = image::RgbaImage::from_fn(240, 150, |x, y| {
        let fx = x as f32 / 240.0;
        let fy = y as f32 / 150.0;
        let hue = (hue0 + fx * 0.55 + fy * 0.25) % 1.0;
        let k = (hue * 6.0).floor();
        let f = hue * 6.0 - k;
        let (r, g, b) = match k as i32 {
            0 => (1.0, f, 0.0),
            1 => (1.0 - f, 1.0, 0.0),
            2 => (0.0, 1.0, f),
            3 => (0.0, 1.0 - f, 1.0),
            4 => (f, 0.0, 1.0),
            _ => (1.0, 0.0, 1.0 - f),
        };
        let wave = ((x as f32 * 0.11 + y as f32 * 0.06).sin() * 0.5 + 0.5) * 70.0;
        let dx = fx - 0.5;
        let dy = fy - 0.5;
        let halo = if dx * dx + dy * dy < 0.055 { 150.0 } else { 0.0 };
        let px = |v: f32| (v * 205.0 + wave + halo).clamp(0.0, 255.0) as u8;
        image::Rgba([px(r), px(g), px(b), 255])
    });
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(img.as_raw(), 240, 150, image::ExtendedColorType::Rgba8)
        .expect("bright art encodes");
    out
}

/// Owner screenshot reproduction: populated Jellyfin library (Home
/// Videos/Movies/Shows) with chat open (340 pt dock) at 1280x720.
fn scene_library_chat(s: &mut State) {
    scene_chat_activity(s);
    scene_library_demo(s);
}

/// Demo seed for `--scene link-demo` (parity-2): the Link tab
/// populated — a probed preview in the field and recent cards
/// with thumbnails absent (the film fallback shows).
fn scene_link_demo(s: &mut State) {
    s.library_source = state::LibrarySource::Link;
    s.link_text = rune::TextEdit::new("https://www.youtube.com/watch?v=demo");
    s.link_preview_seen_url = "https://www.youtube.com/watch?v=demo".to_owned();
    s.link_preview_url = "https://www.youtube.com/watch?v=demo".to_owned();
    s.link_preview = Some(state::library::LinkPreviewState {
        title: "A nice video".to_owned(),
        subtitle: "youtube.com · Some Channel · 3:07".to_owned(),
        thumb: None,
        problem: None,
    });
    let now = sync::now_ms();
    s.settings.recent_links = vec![
        state::settings::RecentLink {
            url: "https://www.youtube.com/watch?v=demo".to_owned(),
            title: "A nice video".to_owned(),
            thumb: None,
            subtitle: Some("youtube.com · Some Channel · 3:07".to_owned()),
            at_ms: now - 3 * 86_400_000,
        },
        state::settings::RecentLink {
            url: "https://example.org/movie.mkv".to_owned(),
            title: "movie.mkv".to_owned(),
            thumb: None,
            subtitle: Some("example.org".to_owned()),
            at_ms: now - 86_400_000,
        },
    ];
}

/// Snap seed: Jellyfin server switcher dropdown over the library demo
/// (linked accounts come from the private XDG_DATA_HOME's store).
fn scene_library_servers_menu(s: &mut State) {
    scene_library_demo(s);
    s.open_context_menu(96.0, 166.0, state::menu::MenuKind::Servers);
}

/// Snap seed: library search results grouped Shows/Movies/Episodes/Other.
fn scene_library_search(s: &mut State) {
    scene_library_demo(s);
    let mut item = |id: &str, name: &str, kind: &str| {
        let mut i = starsync_core::JellyfinItem::default();
        i.id = id.to_owned();
        i.name = name.to_owned();
        i.item_type = kind.to_owned();
        i
    };
    let mut show = item("sr-show", "Star Show", "Series");
    show.recursive_item_count = Some(21);
    show.production_year = Some(2024);
    let mut movie = item("sr-movie", "Star Film", "Movie");
    movie.run_time_ticks = Some(105 * 60 * 10_000_000);
    let mut ep = item("sr-ep", "The Ninth", "Episode");
    ep.series_id = Some("sr-show".to_owned());
    ep.series_name = Some("Star Show".to_owned());
    ep.index_number = Some(9);
    ep.parent_index_number = Some(2);
    let season = item("sr-season", "Specials", "Season");
    s.library_search = rune::TextEdit::new("star");
    s.library_search_typed = "star".to_owned();
    s.library_search_term = Some("star".to_owned());
    s.search_loading = false;
    s.search_error = None;
    s.search_results = vec![show, movie, ep, season];
    if let Some(fake) = &s.library_fake {
        let mut copy = (**fake).clone();
        copy.search = s.search_results.clone();
        s.library_fake = Some(std::sync::Arc::new(copy));
    }
}

/// Snap seed: Link tab with a refused preview (error/Retry + anyway).
fn scene_link_problem(s: &mut State) {
    scene_link_demo(s);
    if let Some(p) = &mut s.link_preview {
        p.problem = Some("Sign-in required to watch this".to_owned());
        p.subtitle = "youtube.com · Sign-in required to watch this".to_owned();
    }
    s.link_note = Some("Sign-in required to watch this".to_owned());
    s.link_can_force = true;
}

/// Snap seed: Link tab busy while the preview probe/Open runs.
fn scene_link_busy(s: &mut State) {
    scene_link_demo(s);
    s.link_preview = None;
    s.link_preview_loading = true;
    s.link_preview_url = "https://www.youtube.com/watch?v=demo".to_owned();
    s.link_busy = true;
    s.link_open_pending = Some("https://www.youtube.com/watch?v=demo".to_owned());
}

/// Snap seed: details panel with a failed action and Retry.
fn scene_details_action_error(s: &mut State) {
    scene_details_demo(s);
    s.details_action_error = Some("Connect to a server first — then Play puts this up for everyone there.".to_owned());
    s.details_action_retry = Some((
        state::menu::JellyfinAction::PutUp,
        s.details_target().unwrap_or_default(),
    ));
}

/// Snap seed: Files "Wrong show?" dialog with hits and the folder picker.
fn scene_files_wrong_show(s: &mut State) {
    scene_files_demo(s);
    let entry = |id: u64, title: &str, romaji: &str| {
        files::anilist::Entry::parse(&serde_json::json!({
            "id": id, "format": "TV", "episodes": 12, "seasonYear": 2023,
            "title": {"english": title, "romaji": romaji},
            "coverImage": {"large": "https://s4.anilist.co/file/cover.png"}
        })).unwrap()
    };
    s.identification.search_override = Some(vec![
        entry(42, "Show A", "Shou A"),
        entry(43, "Show A: Second Season", "Shou A 2"),
    ]);
    s.open_files_show("showa");
    if let Some(show) = s.files_library().and_then(|l| l.show("showa")).cloned() {
        s.open_wrong_show_dialog(&show);
    }
}

/// Snap seed: Files "Episode numbers…" dialog.
fn scene_files_episode_numbers(s: &mut State) {
    scene_files_demo(s);
    s.open_files_show("showa");
    if let Some(show) = s.files_library().and_then(|l| l.show("showa")).cloned() {
        s.open_episode_numbers_dialog(&show);
    }
}

fn scene_details_demo(s: &mut State) {
    scene_library_demo(s);
    s.open_details("demo-server", "ep1");
}

/// Demo seed for `--scene episode-target`: the Dart details panel —
/// series view with an episode row targeted (no episode page; P0-2).
fn scene_episode_page(s: &mut State) {
    scene_details_demo(s);
    s.tap_episode("ep1", 1.0);
}

/// Demo seed for `--scene series-page`: the series route over the
/// fake library (Dart JellyfinSeriesPage, P0-3).
fn scene_series_page(s: &mut State) {
    scene_library_demo(s);
    let series = s
        .library_fake
        .as_ref()
        .map(|f| f.details.item.clone())
        .unwrap_or_default();
    s.push_series("demo-server", series, None);
}

/// Demo seed for `--scene context-menu-demo`: an anchored Jellyfin
/// card menu over the demo library (Dart showAppMenu, P1-1).
fn scene_context_menu(s: &mut State) {
    scene_library_demo(s);
    let ep = s
        .library_fake
        .as_ref()
        .and_then(|f| f.episodes.first().cloned())
        .unwrap_or_default();
    s.open_jellyfin_menu_at(180.0, 150.0, "demo-server", ep);
}

/// Demo seed for `--scene files-menu-demo`: a Files row menu over the
/// synthetic files demo.
fn scene_files_menu(s: &mut State) {
    scene_files_demo(s);
    let path = "/demo/anime/A Film (2023).mkv".to_owned();
    s.open_files_menu_at(220.0, 240.0, Some(path), None, None);
}

/// Seed a welcomed two-member room for snap scenes (members card,
/// out card): a relayed media up, Bob watching behind on the
/// buffer, self in.
fn scene_online_room(s: &mut State) {
    use starsync_core::{Media, MediaRelay, Member, StateBroadcast, WelcomeMessage};
    let waker: rune::Waker = std::sync::Arc::new(|| {});
    let mut side = state::SyncSide {
        link: Box::new(crate::sync::link::WsLink::new(waker.clone())),
        conn: sync::Connection::with_seed(
            sync::ConnectParams {
                host: "demo.example.org".to_owned(),
                port: 9000,
                secret: "pw".to_owned(),
                name: "Rune".to_owned(),
            },
            sync::IdentityStore::ephemeral(),
            3,
        ),
        coord: sync::coordinator::Coordinator::new(),
        waker: waker.clone(),
        audio: false,
        opener: Box::new(media::YtDlpResolver::new(waker.clone())),
        jellyfin: None,
    };
    let seed_now = crate::sync::now_ms();
    side.conn.begin(seed_now);
    let welcome = starsync_core::ServerMsg::Welcome(WelcomeMessage {
        token: "tok".to_owned(),
        member_id: "m1".to_owned(),
        instance: "boot".to_owned(),
        ..WelcomeMessage::default()
    });
    side.conn.on_event(&crate::sync::link::LinkEvent::Frame(welcome.clone()), seed_now);
    let mut sink = sync::coordinator::FakePlayer::default();
    side.coord.on_server_msg(&welcome, seed_now, &mut sink);
    let mut bob = Member { id: "m2".to_owned(), name: "Bob".to_owned(), buffered: 0.5, rate: 3_200_000, ..Member::default() };
    let relay = MediaRelay {
        source: "m2".to_owned(),
        live: true,
        rate: 4_100_000,
        need: 2_300_000,
        ..MediaRelay::default()
    };
    let _ = &mut bob;
    let st = StateBroadcast {
        event_id: 1,
        transport: "playing".to_owned(),
        position: 600.0,
        server_time: starsync_core::format_iso8601_utc_ms(seed_now),
        media_id: 1,
        media: Some(Media {
            name: "The Ninth".to_owned(),
            duration: 1440.0,
            relay: Some(relay),
            ..Media::default()
        }),
        members: vec![
            Member { id: "m1".to_owned(), name: "Rune".to_owned(), buffered: 9.0, rate: 3_200_000, ..Member::default() },
            bob,
        ],
        ..StateBroadcast::default()
    };
    side.coord.on_server_msg(&starsync_core::ServerMsg::State(st), seed_now, &mut sink);
    s.sync = Some(side);
    s.media_opened = true;
    s.video_size = (1280.0, 660.0);
}

/// Own-server invite state for headless `--scene your-server-*` snaps:
/// shared on a public address with LAN + VPN alternatives.
fn seed_own_server_shared(s: &mut State) {
    s.place = state::Place::Home;
    s.your_server.port = Some(18090);
    s.your_server.name = "Bob's server".to_owned();
    s.your_server.secret = "pw".to_owned();
    s.your_server.busy = false;
    s.your_server.shared = Some(crate::your_server::Invite {
        host: "203.0.113.7".to_owned(),
        port: 8080,
        name: "Bob's server".to_owned(),
        password: true,
        version: sync::APP_VERSION.to_owned(),
        fp: None,
    });
    s.your_server.reach = Some(crate::your_server::InviteReach::new(
        Some("203.0.113.7".to_owned()),
        vec!["192.168.1.20".to_owned(), "100.64.1.2".to_owned()],
        false,
    ));
}

/// `--scene your-server-sharing`: alone at home while sharing (strip
/// Sharing chip + Join + Invite), the default library behind.
fn scene_your_server_sharing(s: &mut State) {
    seed_own_server_shared(s);
}

/// `--scene your-server-invite`: your server's members card with the
/// host crown, delivery/source line and YourInvite (Other addresses
/// unfolded to show Internet/Home network/VPN rows).
fn scene_your_server_invite(s: &mut State) {
    use starsync_core::{Media, MediaRelay, Member, StateBroadcast, WelcomeMessage};
    let waker: rune::Waker = std::sync::Arc::new(|| {});
    let mut side = state::SyncSide {
        link: Box::new(crate::sync::link::FakeLink::new()),
        conn: sync::Connection::with_seed(
            sync::ConnectParams {
                host: "127.0.0.1".to_owned(),
                port: 18090,
                secret: String::new(),
                name: "Bob".to_owned(),
            },
            sync::IdentityStore::ephemeral(),
            3,
        ),
        coord: sync::coordinator::Coordinator::new(),
        waker: waker.clone(),
        audio: false,
        opener: Box::new(media::YtDlpResolver::new(waker.clone())),
        jellyfin: None,
    };
    let seed_now = crate::sync::now_ms();
    side.conn.begin(seed_now);
    let welcome = starsync_core::ServerMsg::Welcome(WelcomeMessage {
        token: "tok".to_owned(),
        member_id: "m1".to_owned(),
        instance: "boot".to_owned(),
        ..WelcomeMessage::default()
    });
    side.conn.on_event(&crate::sync::link::LinkEvent::Frame(welcome.clone()), seed_now);
    let mut sink = sync::coordinator::FakePlayer::default();
    side.coord.on_server_msg(&welcome, seed_now, &mut sink);
    let st = StateBroadcast {
        event_id: 1,
        transport: "playing".to_owned(),
        position: 600.0,
        server_time: starsync_core::format_iso8601_utc_ms(seed_now),
        media_id: 1,
        media: Some(Media {
            name: "The Ninth".to_owned(),
            duration: 1440.0,
            relay: Some(MediaRelay {
                source: "m2".to_owned(),
                live: true,
                rate: 4_100_000,
                need: 2_300_000,
                ..MediaRelay::default()
            }),
            ..Media::default()
        }),
        members: vec![
            Member {
                id: "m1".to_owned(),
                name: "Bob".to_owned(),
                presence: "in".to_owned(),
                host: true,
                buffered: 9.0,
                rate: 3_200_000,
                ..Member::default()
            },
            Member {
                id: "m2".to_owned(),
                name: "Alice".to_owned(),
                presence: "in".to_owned(),
                buffered: 0.5,
                rate: 3_200_000,
                ..Member::default()
            },
        ],
        ..StateBroadcast::default()
    };
    side.coord.on_server_msg(&starsync_core::ServerMsg::State(st), seed_now, &mut sink);
    s.sync = Some(side);
    s.media_opened = true;
    s.video_size = (1280.0, 660.0);
    seed_own_server_shared(s);
    s.your_server.invite_others_open = true;
    s.members_open = true;
}

/// Demo seed for `--scene welcome-demo` (parity-2): the default
/// newcomer state (no account, no recents) — the welcome band.
fn scene_welcome_demo(_s: &mut State) {}

/// Demo seed for `--scene members-card` (parity-2).
fn scene_members_card(s: &mut State) {
    scene_online_room(s);
    s.members_open = true;
}

/// Demo seed for `--scene out-card` (parity-2): self out in the
/// full player.
fn scene_out_card(s: &mut State) {
    scene_online_room(s);
    if let Some(side) = &mut s.sync {
        let _ = side.coord.set_out_self(None);
    }
}

/// Demo seed for `--scene player-panel`: the ⚙ panel open over the
/// minimal player (parity-1).
fn scene_player_panel(s: &mut State) {
    scene_minimal_demo(s);
    s.player_panel_open = true;
}

/// Demo seed for `--scene library-browse`: the library demo with the
/// Shows browse page open (fake pool, newest-first as Show all).
fn scene_library_browse(s: &mut State) {
    scene_library_demo(s);
    if let Some(fake) = &s.library_fake {
        if let Some(view) = fake.home.views.first().cloned() {
            s.open_top_library(view, Some("added"));
        }
    }
}

/// Demo seed for `--scene chat-activity`: a welcomed demo room with
/// the chat panel open and Activity on — joins, a chat line, BRB and
/// a pause interleaved in the merged log (demo data, layout only).
fn scene_chat_activity(s: &mut State) {
    use starsync_core::{ChatNotice, FeedMessage, Member, ServerMsg, StateBroadcast, WelcomeMessage};
    let waker: rune::Waker = std::sync::Arc::new(|| {});
    let mut side = SyncSide {
        link: Box::new(sync::link::FakeLink::new()),
        conn: Connection::with_seed(
            ConnectParams {
                host: "127.0.0.1".to_owned(),
                port: 18083,
                secret: "pw".to_owned(),
                name: "Rune".to_owned(),
            },
            IdentityStore::ephemeral(),
            3,
        ),
        coord: sync::coordinator::Coordinator::new(),
        waker: waker.clone(),
        audio: false,
        opener: Box::new(crate::media::YtDlpResolver::new(waker.clone())),
        jellyfin: None,
    };
    side.conn.begin(0);
    let welcome = ServerMsg::Welcome(WelcomeMessage {
        token: "tok".to_owned(),
        member_id: "m1".to_owned(),
        instance: "boot".to_owned(),
        ..WelcomeMessage::default()
    });
    side.conn.on_event(&sync::link::LinkEvent::Frame(welcome.clone()), 10);
    let mut sink = DemoSink::default();
    side.coord.on_server_msg(&welcome, 10, &mut sink);
    let member = |id: &str, name: &str, host: bool| Member {
        id: id.to_owned(),
        name: name.to_owned(),
        presence: "in".to_owned(),
        host,
        ..Member::default()
    };
    let state = StateBroadcast {
        event_id: 1,
        transport: "paused".to_owned(),
        members: vec![member("m1", "Me", true), member("m2", "Bob", false), member("m3", "Ann", false)],
        ..StateBroadcast::default()
    };
    side.coord.on_server_msg(&ServerMsg::State(state), 10, &mut sink);
    let base = 1_797_449_400_000i64; // 2026-12-16T19:30:00Z-ish
    let feed = |seq: i64, actor: &str, actor_id: &str, action: &str, target: Option<&str>, at: i64| {
        ServerMsg::Feed(FeedMessage {
            seq,
            actor: actor.to_owned(),
            actor_id: Some(actor_id.to_owned()),
            action: action.to_owned(),
            target: target.map(str::to_owned),
            at: starsync_core::format_iso8601_utc_ms(at),
            ..FeedMessage::default()
        })
    };
    side.coord.on_server_msg(&feed(1, "Ann", "m3", "join", None, base), base, &mut sink);
    side.coord.on_server_msg(
        &ServerMsg::Chat(ChatNotice {
            text: "ready when you are".to_owned(),
            from: "Bob".to_owned(),
            from_id: "m2".to_owned(),
            ..ChatNotice::default()
        }),
        base + 60_000,
        &mut sink,
    );
    side.coord.on_server_msg(&feed(2, "Bob", "m2", "brb", None, base + 120_000), base + 120_000, &mut sink);
    side.coord.on_server_msg(&feed(3, "Ann", "m3", "queue-add", Some("Ep 07"), base + 180_000), base + 180_000, &mut sink);
    side.coord.on_server_msg(&feed(4, "server", "server", "resume", None, base + 240_000), base + 240_000, &mut sink);
    s.sync = Some(side);
    s.chat_open = true;
    s.show_activity = true;
}

/// Demo seed for headless `--scene files-demo` snaps ONLY: a
/// synthetic scanned library under `/demo/anime` (no real files;
/// poster tiles show placeholders — layout evidence only, labeled
/// demo data like the library-demo scene). The scans + grouped
/// library are inserted directly (they survive `setup`'s settings
/// reload; `STARSYNC_FILES_DIR` is the real-files variant).
fn scene_files_demo(s: &mut State) {
    let root = "/demo/anime";
    let mut videos = Vec::new();
    let mut add = |rel: &str, videos: &mut Vec<starsync_core::library::LocalFile>| {
        videos.push(starsync_core::library::LocalFile::new(
            format!("{root}/{rel}"),
            1 << 30,
            0,
        ));
    };
    for n in [1, 3, 4] {
        add(&format!("ShowA/[Grp] ShowA - {n:02}.mkv"), &mut videos);
    }
    add("ShowA/[Grp] ShowA - Opening 1.mkv", &mut videos);
    add("A Film (2023).mkv", &mut videos);
    add("clip.mp4", &mut videos);
    let scan = std::sync::Arc::new(files::FolderScan {
        videos,
        ..files::FolderScan::default()
    });
    let grouped = state::files::group_scans(std::slice::from_ref(&scan), &[root.to_owned()]);
    s.files_scans.insert(root.to_owned(), scan);
    s.install_files_library(grouped);
    s.files_lib_dirty = false;
    s.library_source = state::LibrarySource::Files;
}

/// Demo seed for headless `--scene minimal-demo` snaps ONLY: the
/// Minimal player over a paused demo frame (no real media; the
/// video area is black, chapters/tracks are the sampled lists).
/// Paused keeps the chrome up; position/duration mirror the owner
/// reference screenshot's clock proportions.
fn scene_minimal_demo(s: &mut State) {
    s.local_clip_mode = true;
    s.local_play = Some(state::files::LocalPlay {
        path: "/demo/anime/ShowA/[Grp] ShowA - 01.mkv".to_owned(),
        title: "[Grp] ShowA - 01.mkv".to_owned(),
        watch: starsync_core::WatchSession::new(),
        runtime: 1856.0,
        resume_pending: None,
        at_end: false,
    });
    // The snap window is 1280x720 minus the 60 px strip; seeding the
    // laid-out size keeps the absolute chrome at the edges on frame 1.
    s.video_size = (1280.0, 660.0);
    s.paused = true;
    s.duration = 1856.0;
    s.position = 360.0;
    s.buffered = 12.0;
    s.chapters = vec![
        mpv_session::Chapter { title: "OP".to_owned(), time: 0.0 },
        mpv_session::Chapter { title: "Chapter 2".to_owned(), time: 300.0 },
        mpv_session::Chapter { title: "Ending".to_owned(), time: 1650.0 },
    ];
    s.tracks = vec![
        mpv_session::Track {
            id: 1,
            ty: mpv_session::TrackKind::Audio,
            title: "Japanese".to_owned(),
            lang: "jpn".to_owned(),
            codec: "eac3".to_owned(),
            channels: Some(2),
            selected: true,
            external: false,
            is_default: true,
            is_forced: false,
            is_hearing_impaired: false,
        },
        mpv_session::Track {
            id: 2,
            ty: mpv_session::TrackKind::Audio,
            title: "English".to_owned(),
            lang: "eng".to_owned(),
            codec: "aac".to_owned(),
            channels: Some(2),
            selected: false,
            external: false,
            is_default: false,
            is_forced: false,
            is_hearing_impaired: false,
        },
        mpv_session::Track {
            id: 1,
            ty: mpv_session::TrackKind::Sub,
            title: "Full subs".to_owned(),
            lang: "eng".to_owned(),
            codec: "ass".to_owned(),
            channels: None,
            selected: true,
            external: false,
            is_default: false,
            is_forced: false,
            is_hearing_impaired: false,
        },
    ];
    s.start_started = true;
}

fn scene_minimal_menu(s: &mut State) {
    scene_minimal_demo(s);
    s.more_menu_open = true;
}

fn scene_minimal_playing(s: &mut State) {
    scene_minimal_demo(s);
    s.paused = false;
}

/// A no-op player sink for scene seeds.
struct DemoSink {
    position_v: f64,
    duration_v: f64,
    buffered_v: f64,
    stream_start_v: Option<f64>,
    cached_v: starsync_core::CachedRanges,
}

impl Default for DemoSink {
    fn default() -> Self {
        Self {
            position_v: 360.0,
            duration_v: 1856.0,
            buffered_v: 12.0,
            stream_start_v: None,
            cached_v: starsync_core::CachedRanges::default(),
        }
    }
}

impl sync::coordinator::PlayerSink for DemoSink {
    fn position(&self) -> f64 { self.position_v }
    fn duration(&self) -> f64 { self.duration_v }
    fn buffered_secs(&self) -> f64 { self.buffered_v }
    fn is_playing(&self) -> bool { false }
    fn play(&mut self) {}
    fn pause(&mut self) {}
    fn seek(&mut self, _secs: f64) {}
    fn set_rate(&mut self, _rate: f64) {}
    fn open(&mut self, _url: &str) {}
    fn stop(&mut self) {}
    fn take_error(&mut self) -> Option<String> { None }
    fn stream_start(&self) -> Option<f64> { self.stream_start_v }
    fn cached_ranges(&self) -> starsync_core::CachedRanges { self.cached_v.clone() }
}

/// A generated two-tone "poster" for snap scenes (no network, no
/// fixture files): orange left, blue right, so a rendered cover
/// is unmistakable next to the placeholder icon.
fn demo_art_png() -> Vec<u8> {
    use image::ImageEncoder as _;
    let img = image::RgbaImage::from_fn(120, 180, |x, _y| {
        if x < 60 {
            image::Rgba([215, 110, 30, 255])
        } else {
            image::Rgba([35, 80, 190, 255])
        }
    });
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(img.as_raw(), 120, 180, image::ExtendedColorType::Rgba8)
        .expect("demo art encodes");
    out
}

/// Demo seed for `--scene minimal-queue`: a welcomed demo room
/// whose state carries two queued items + a continuation, panel open.
fn scene_minimal_queue(s: &mut State) {
    use starsync_core::{Media, Member, QueueHow, QueueItem, StateBroadcast, WelcomeMessage};
    let waker: rune::Waker = std::sync::Arc::new(|| {});
    let mut side = SyncSide {
        link: Box::new(sync::link::FakeLink::new()),
        conn: Connection::with_seed(
            ConnectParams {
                host: "127.0.0.1".to_owned(),
                port: 18083,
                secret: "pw".to_owned(),
                name: "Rune".to_owned(),
            },
            IdentityStore::ephemeral(),
            3,
        ),
        coord: sync::coordinator::Coordinator::new(),
        waker: waker.clone(),
        audio: false,
        opener: Box::new(crate::media::YtDlpResolver::new(waker.clone())),
        jellyfin: None,
    };
    side.conn.begin(0);
    let welcome = starsync_core::ServerMsg::Welcome(WelcomeMessage {
        token: "tok".to_owned(),
        member_id: "m1".to_owned(),
        instance: "boot".to_owned(),
        ..WelcomeMessage::default()
    });
    side.conn.on_event(&sync::link::LinkEvent::Frame(welcome.clone()), 10);
    let mut sink = DemoSink::default();
    side.coord.on_server_msg(&welcome, 10, &mut sink);
    let member = |id: &str, name: &str| Member {
        id: id.to_owned(),
        name: name.to_owned(),
        presence: "in".to_owned(),
        ..Member::default()
    };
    let direct = QueueItem {
        id: "q1".to_owned(),
        media: Media {
            name: "Next video".to_owned(),
            url: Some("https://example.org/next.mkv".to_owned()),
            ..Media::default()
        },
        how: QueueHow::Direct,
        title: "Next video title".to_owned(),
        sub: "Uploader".to_owned(),
        duration: 754.0,
        by: "m2".to_owned(),
        by_name: "Bob".to_owned(),
        ..QueueItem::default()
    };
    let file = QueueItem {
        id: "q2".to_owned(),
        media: Media { name: "Ep 07.mkv".to_owned(), size: 1 << 30, ..Media::default() },
        how: QueueHow::File,
        title: "ShowA".to_owned(),
        sub: "S1E7".to_owned(),
        duration: 1420.0,
        thumb: "demoartposter".to_owned(),
        by: "m1".to_owned(),
        by_name: "Me".to_owned(),
        key: "keyfile12345".to_owned(),
        ..QueueItem::default()
    };
    let auto = QueueItem {
        id: "q3".to_owned(),
        media: Media { name: "Ep 08.mkv".to_owned(), ..Media::default() },
        how: QueueHow::File,
        title: "ShowA".to_owned(),
        sub: "S1E8".to_owned(),
        duration: 1420.0,
        by: "m1".to_owned(),
        by_name: "Me".to_owned(),
        key: "keyfile22222".to_owned(),
        auto: true,
        for_media: 1,
        ..QueueItem::default()
    };
    let st = StateBroadcast {
        event_id: 1,
        transport: "held".to_string(),
        position: 360.0,
        server_time: "2026-01-01T12:00:00Z".to_owned(),
        media_id: 1,
        media: Some(Media {
            name: "Ep 06.mkv".to_owned(),
            url: Some("https://example.org/ep06.mkv".to_owned()),
            swap_by: Some("m1".to_owned()),
            art: Some(serde_json::json!({ "poster": "demoartposter" })),
            ..Media::default()
        }),
        members: vec![member("m1", "Me"), member("m2", "Bob")],
        queue: vec![direct, file, auto],
        ..StateBroadcast::default()
    };
    side.coord.on_server_msg(&starsync_core::ServerMsg::State(st), 20, &mut sink);
    // Refresh the conn clock to wall time so the snap's tick does
    // not read the demo as dropped.
    let now_ms = crate::sync::now_ms();
    let pong = starsync_core::ServerMsg::Pong(starsync_core::PongMessage {
        client_ms: now_ms,
        server_ms: now_ms,
    });
    side.conn.on_event(&sync::link::LinkEvent::Frame(pong.clone()), now_ms);
    side.coord.on_server_msg(&pong, now_ms, &mut sink);
    s.sync = Some(side);
    // Seeded art for the chip cover + queue thumb (hash match).
    if let Some(cache) = &s.image_cache {
        let image = cache.load_scaled(demo_art_png(), 320.0, 2.0);
        s.art_images.insert("demoartposter".to_owned(), image);
    }
    s.media_opened = true;
    s.queue_panel_open = true;
    s.video_size = (1280.0, 660.0);
    s.duration = 1856.0;
    s.position = 360.0;
    s.buffered = 12.0;
    s.paused = true;
    s.start_started = true;
}

/// Demo seed for `--scene minimal-live`: a welcomed demo room
/// watching a live stream 150 s behind live, rewound group point
/// held, the window everyone can rewind in on the band.
fn scene_minimal_live(s: &mut State) {
    use starsync_core::{Media, Member, StateBroadcast, WelcomeMessage};
    let waker: rune::Waker = std::sync::Arc::new(|| {});
    let mut side = SyncSide {
        link: Box::new(sync::link::FakeLink::new()),
        conn: Connection::with_seed(
            ConnectParams {
                host: "127.0.0.1".to_owned(),
                port: 18083,
                secret: "pw".to_owned(),
                name: "Rune".to_owned(),
            },
            IdentityStore::ephemeral(),
            3,
        ),
        coord: sync::coordinator::Coordinator::new(),
        waker: waker.clone(),
        audio: false,
        opener: Box::new(crate::media::YtDlpResolver::new(waker.clone())),
        jellyfin: None,
    };
    side.conn.begin(0);
    let welcome = starsync_core::ServerMsg::Welcome(WelcomeMessage {
        token: "tok".to_owned(),
        member_id: "m1".to_owned(),
        instance: "boot".to_owned(),
        ..WelcomeMessage::default()
    });
    side.conn.on_event(&sync::link::LinkEvent::Frame(welcome.clone()), 10);
    let mut sink = DemoSink {
        position_v: 550.0,
        duration_v: 900.0,
        buffered_v: 12.0,
        stream_start_v: Some(42000.0),
        cached_v: starsync_core::CachedRanges { ranges: vec![(0.0, 900.0)], to_end: false },
    };
    side.coord.on_server_msg(&welcome, 10, &mut sink);
    let member = |id: &str, name: &str| Member {
        id: id.to_owned(),
        name: name.to_owned(),
        presence: "in".to_owned(),
        ..Member::default()
    };
    let st = StateBroadcast {
        event_id: 1,
        transport: "held".to_string(),
        position: 42550.0,
        server_time: "2026-01-01T12:00:00Z".to_owned(),
        media_id: 1,
        media: Some(Media {
            name: "Live show".to_owned(),
            url: Some("https://example.org/live.m3u8".to_owned()),
            live: true,
            swap_by: Some("m1".to_owned()),
            ..Media::default()
        }),
        members: vec![member("m1", "Me"), member("m2", "Bob")],
        live_from: 42172.0,
        behind: 150.0,
        ..StateBroadcast::default()
    };
    side.coord.on_server_msg(&starsync_core::ServerMsg::State(st), 20, &mut sink);
    // Refresh the conn clock to wall time (the queue scene's trick)
    // so the snap's tick does not read the demo as dropped; the
    // server clock reads the state's stamp time, so the held
    // behind stays the seeded 150 s instead of growing by the
    // wall-clock distance to it.
    let now_ms = crate::sync::now_ms();
    let pong = starsync_core::ServerMsg::Pong(starsync_core::PongMessage {
        client_ms: now_ms,
        server_ms: starsync_core::parse_iso8601_utc_ms("2026-01-01T12:00:00Z").unwrap(),
    });
    side.conn.on_event(&sync::link::LinkEvent::Frame(pong.clone()), now_ms);
    side.coord.on_server_msg(&pong, now_ms, &mut sink);
    s.sync = Some(side);
    s.media_opened = true;
    s.video_size = (1280.0, 660.0);
    s.position = 550.0;
    s.duration = 900.0;
    s.buffered = 12.0;
    s.cached_ranges = starsync_core::CachedRanges { ranges: vec![(300.0, 700.0)], to_end: false };
    s.paused = true;
    s.start_started = true;
}

/// Demo seed for `--scene settings-<page>` snaps ONLY: the Settings
/// tab on one page, with a couple of recents / a linked account so
/// the lists render populated. (setup() reloads persisted
/// settings/accounts over the seed on a real run; the tab/section
/// fields survive.)
fn scene_settings(s: &mut State, section: state::SettingsSection) {
    s.tab = state::ShellTab::Settings;
    s.settings_section = section;
    s.settings.name = "Bob".to_owned();
    s.party_name = rune::TextEdit::new("Bob");
    s.settings.recents = vec![
        state::settings::Recent {
            name: "Bob".to_owned(),
            address: "example.org:9000".to_owned(),
            password: "pw".to_owned(),
        },
        state::settings::Recent {
            name: String::new(),
            address: "192.168.1.5:8080".to_owned(),
            password: String::new(),
        },
    ];
    if let Some(store) = &s.jellyfin_accounts {
        store.lock().unwrap().upsert(crate::jellyfin::JellyfinAccount {
            server_id: "srv1".to_owned(),
            server_name: "Home Jelly".to_owned(),
            server_version: "10.11.0".to_owned(),
            urls: vec!["https://jelly.example.com".to_owned()],
            user_id: "u1".to_owned(),
            user_name: "alice".to_owned(),
            user_image_tag: None,
            token: "tok1".to_owned(),
            expired: false,
        });
    }
}

fn scene_settings_player(s: &mut State) {
    scene_settings(s, state::SettingsSection::Player);
}

fn scene_settings_party(s: &mut State) {
    scene_settings(s, state::SettingsSection::Party);
}

fn scene_settings_notifications(s: &mut State) {
    scene_settings(s, state::SettingsSection::Notifications);
    s.settings_open_folds.push("sounds-each");
}

fn scene_settings_zen(s: &mut State) {
    scene_settings_library(s);
    s.cookies_browser_open = true;
    s.cookies_browser_pick = "zen".into();
}

fn scene_settings_library(s: &mut State) {
    scene_settings(s, state::SettingsSection::Library);
}

fn scene_settings_updates(s: &mut State) {
    scene_settings(s, state::SettingsSection::Updates);
    s.settings_open_folds.push("updates-more");
}

fn demo_update_release(
    version: &str,
    protocol: u64,
    notes: &str,
    changes: Option<crate::update::ReleaseChanges>,
    highlights: &[&str],
) -> crate::update::Release {
    crate::update::Release {
        version: version.parse().expect("demo version"),
        protocol,
        notes: notes.to_owned(),
        changes,
        highlights: highlights.iter().map(|item| (*item).to_owned()).collect(),
        url: format!("https://example.org/starsync-rs-{version}-linux-x64"),
        digest: "ab".repeat(32),
        bytes: 12_582_912,
        bundle: None,
    }
}

fn demo_update_notes() -> crate::update::ReleaseNotes {
    crate::update::ReleaseNotes {
        version: crate::sync::APP_VERSION.to_owned(),
        notes: "Chat, relay".to_owned(),
        changes: Some(crate::update::ReleaseChanges {
            added: vec![
                "Danmaku style notifications".to_owned(),
                "Bilibili style chat box".to_owned(),
            ],
            changed: vec!["A cleaner mini player".to_owned()],
            fixed: vec!["Optimized relay".to_owned(), "Various bug fixes".to_owned()],
        }),
        highlights: vec!["Danmaku over the video".to_owned(), "Chat in the player".to_owned()],
    }
}

fn demo_available_status(required: bool) -> crate::update::UpdateStatus {
    crate::update::UpdateStatus {
        phase: crate::update::UpdatePhase::Available,
        manifest: Some(demo_update_release(
            "0.2.0",
            if required { 18 } else { 17 },
            "Faster relay and a cleaner mini player",
            Some(crate::update::ReleaseChanges {
                added: vec!["Danmaku over the video".to_owned(), "Chat in the player".to_owned()],
                changed: vec!["A cleaner mini player".to_owned()],
                fixed: vec!["Optimized relay".to_owned(), "Various bug fixes".to_owned()],
            }),
            &["Danmaku over the video", "Chat in the player"],
        )),
        progress: None,
        error: None,
        refused: false,
        can_install: true,
    }
}

/// `--scene update-band`: an available update band over the library
/// (never over a playing video).
fn scene_update_band(s: &mut State) {
    scene_library_demo(s);
    s.updater.status = demo_available_status(false);
}

/// `--scene update-required`: a newer-protocol required update (error band,
/// no Later).
fn scene_update_required(s: &mut State) {
    scene_library_demo(s);
    s.updater.status = demo_available_status(true);
}

/// `--scene update-failed`: a refused install error with Retry/Later.
fn scene_update_failed(s: &mut State) {
    scene_library_demo(s);
    s.updater.status = crate::update::UpdateStatus {
        phase: crate::update::UpdatePhase::Failed,
        manifest: demo_available_status(false).manifest,
        progress: None,
        error: Some("Update refused: the download does not match its checksum".to_owned()),
        refused: true,
        can_install: true,
    };
}

/// `--scene update-dialog`: Settings → Updates → Show update card.
fn scene_update_dialog(s: &mut State) {
    scene_update_band(s);
    s.updater.dialog_open = true;
}

/// `--scene update-go-back`: channel downgrade confirmation dialog.
fn scene_update_go_back(s: &mut State) {
    scene_settings(s, state::SettingsSection::Updates);
    s.settings_open_folds.push("updates-more");
    s.settings.update_channel = "dev".to_owned();
    s.updater.current_version = Some("1.4.0-dev.3".to_owned());
    s.updater.go_back_confirm = Some(demo_update_release(
        "1.3.2",
        17,
        "",
        None,
        &[],
    ));
}

/// `--scene whats-new`: the manifest-driven What's new card (highlights
/// first, All changes folded).
fn scene_whats_new(s: &mut State) {
    scene_library_demo(s);
    s.show_whats_new(demo_update_notes(), Some("Starsync RS · updated".to_owned()), false);
}

/// `--scene whats-new-all`: the same card with All changes unfolded.
fn scene_whats_new_all(s: &mut State) {
    scene_whats_new(s);
    s.whatsnew_all = true;
}

/// `--scene whats-new-offer`: the band's What's new card with Update and
/// restart.
fn scene_whats_new_offer(s: &mut State) {
    scene_update_band(s);
    s.open_whats_new_offer();
}

/// `--scene settings-updates-available`: Updates page with an offered update
/// (status line, Show update, Check now, channel + config under More).
fn scene_settings_updates_available(s: &mut State) {
    scene_settings_updates(s);
    s.updater.status = demo_available_status(false);
}

/// `--scene profile-card-update`: the profile card footer update label.
fn scene_profile_card_update(s: &mut State) {
    scene_profile_card(s);
    s.updater.status = demo_available_status(false);
}

fn scene_settings_help(s: &mut State) {
    scene_settings(s, state::SettingsSection::Help);
}

/// Demo seed for `--scene shot-overlay`: the S selection over a
/// fake grabbed frame (160×90 solid, subs copy present), a drag in
/// progress at snap time.
fn scene_shot_overlay(s: &mut State) {
    scene_minimal_demo(s);
    let solid = |v: u8| state::screenshots::FrameData {
        width: 160,
        height: 90,
        rgba: (0..160 * 90).flat_map(|_| [v, 0, 0, 255]).collect(),
    };
    s.shot_fake = Some((solid(200), Some(solid(90))));
    s.open_shot_area(0.0);
    if let Some(o) = &mut s.shot {
        let pic = state::screenshots::picture_rect(1280.0, 660.0, 160, 90);
        o.picture = Some(pic);
        o.anchor = Some((pic.x + pic.width * 0.25, pic.y + pic.height * 0.25));
        o.end = Some((pic.x + pic.width * 0.62, pic.y + pic.height * 0.68));
    }
}

/// Demo seed for `--scene mini-player`: the demo clip shrunk to the
/// floating mini over the Library.
fn scene_mini_player(s: &mut State) {
    scene_minimal_demo(s);
    s.player_mode_field = state::PlayerMode::Mini;
}

/// Demo seed for `--scene person-popover`: Bob's card pinned from
/// the strip in the demo room (Bob BRB, so Don't-wait shows).
fn scene_person_popover(s: &mut State) {
    scene_minimal_queue(s);
    if let Some(side) = &mut s.sync {
        let mut st = side.coord.last_state().cloned().unwrap();
        st.members[1].presence = "brb".to_owned();
        st.members[1].host = true;
        let mut sink = DemoSink::default();
        side.coord
            .on_server_msg(&starsync_core::ServerMsg::State(st), sync::now_ms(), &mut sink);
    }
    s.selected_member = Some("m2".to_owned());
}

/// Demo seed for `--scene profile-card`: the full profile card from the
/// strip's own avatar in the demo room (the card's own facts, edit
/// rows and footer links).
fn scene_profile_card(s: &mut State) {
    scene_online_room(s);
    if let Some(side) = &mut s.sync {
        if let Some(mut st) = side.coord.last_state().cloned() {
            if let Some(me) = st.members.iter_mut().find(|m| m.id == "m1") {
                me.name = "Rune".to_owned();
                me.app = Some("0.1.0".to_owned());
            }
            let mut sink = DemoSink::default();
            side.coord
                .on_server_msg(&starsync_core::ServerMsg::State(st), sync::now_ms(), &mut sink);
        }
    }
    s.open_profile_card();
}

/// Demo seed for `--scene profile-color`: the profile card with the
/// custom colour picker open.
fn scene_profile_color(s: &mut State) {
    scene_profile_card(s);
    s.toggle_party_color_custom();
}

/// Demo seed for `--scene profile-picker`: the profile card with the
/// crop picker open.
fn scene_profile_picker(s: &mut State) {
    scene_profile_card(s);
    s.open_picture_picker();
}

/// Demo seed for `--scene profile-picker-loaded`: the picker with a
/// picture loaded (editor, previews, zoom slider).
fn scene_profile_picker_loaded(s: &mut State) {
    scene_profile_card(s);
    s.open_picture_picker();
    s.picker_load_bytes(demo_art_png());
}

/// Demo seed for `--scene profile-name-card`: the first-join name card
/// (Dart `askYourName` / `NameCard`).
fn scene_profile_name_card(s: &mut State) {
    scene_online_room(s);
    s.name_prompt_open = true;
    s.name_prompt_text = rune::TextEdit::new("Rune");
}

fn scene_offer(s: &mut State) {
    s.offer_invite(starsync_core::InviteLink {
        host: "example.org".to_owned(),
        port: 9000,
        name: Some("Bob's server".to_owned()),
        password: Some("hunter2".to_owned()),
    });
}

/// Debug Image Lab scene (`--scene image-lab`): full-window picture
/// decode/sampling comparison; never part of normal navigation.
fn scene_image_lab(s: &mut State) {
    s.image_lab = Some(state::image_lab::ImageLab::default());
}

/// `App::on_placement` (X11/Windows): remember the normal bounds for
/// the debounced save and wake the poll at the debounce deadline.
fn on_window_placement(s: &mut State, placement: rune::WindowPlacement, tx: &mut Tx) -> bool {
    let (x, y) = placement.logical_position();
    let (width, height) = placement.logical_content_size();
    let snapshot = platform::window_memory::WindowSnapshot {
        full_screen: placement.full_screen || s.fullscreen || s.fullscreen_applied,
        minimized: placement.minimized,
        maximized: placement.maximized,
        bounds: platform::window_memory::Rect::new(
            x,
            y,
            f64::from(width),
            f64::from(height),
        ),
        scale: Some(placement.scale),
    };
    let now = s.ui_clock;
    if let Some(memory) = &mut s.window_memory {
        memory.note_snapshot(snapshot, now);
        tx.wake_after(Duration::from_secs_f64(
            platform::window_memory::SAVE_DEBOUNCE.as_secs_f64(),
        ));
    }
    false
}

/// `App::on_window_event`: Wayland has no placement events, so track
/// the logical content size from `Resized` (with the confirmed
/// maximized/fullscreen state); position stays compositor-owned.
fn on_window_event(s: &mut State, event: &rune::WindowEvent, tx: &mut Tx) -> bool {
    if let rune::WindowEvent::Resized { width, height } = event {
        let now = s.ui_clock;
        let full_screen = s.fullscreen || s.fullscreen_applied;
        let maximized = tx.window_maximized();
        let scale = f64::from(tx.scale());
        if let Some(memory) = &mut s.window_memory {
            memory.note_wayland_resize(*width, *height, scale, maximized, full_screen, now);
            if memory.has_pending() {
                tx.wake_after(Duration::from_secs_f64(
                    platform::window_memory::SAVE_DEBOUNCE.as_secs_f64(),
                ));
            }
        }
    }
    false
}

/// Per-frame window-memory debounce timer (Dart's 400 ms save timer).
fn poll_window_memory(s: &mut State, now: f64, tx: &mut Tx) {
    let Some(memory) = &mut s.window_memory else {
        return;
    };
    match memory.poll(now) {
        platform::window_memory::WindowPoll::Wait(left) => {
            tx.wake_after(Duration::from_secs_f64(left.max(0.01)));
        }
        platform::window_memory::WindowPoll::Idle | platform::window_memory::WindowPoll::Saved => {}
    }
}

/// Close-time window save (Dart `saveWindow` before hiding): query the
/// live placement when the platform reports one (X11/Windows), else
/// use the last Wayland resize snapshot, and write it synchronously.
fn save_window_memory_on_close(s: &mut State, tx: &mut Tx) {
    let handle = platform::window::handle();
    let placement = handle.as_ref().and_then(|h| h.placement());
    let full_screen = s.fullscreen
        || s.fullscreen_applied
        || placement.is_some_and(|p| p.full_screen);
    let minimized = placement
        .map(|p| p.minimized)
        .unwrap_or_else(|| handle.as_ref().and_then(|h| h.is_minimized()).unwrap_or(false));
    let maximized = placement
        .map(|p| p.maximized)
        .unwrap_or_else(|| tx.window_maximized());
    let Some(memory) = &mut s.window_memory else {
        return;
    };
    let snapshot = match placement {
        Some(p) => {
            let (x, y) = p.logical_position();
            let (width, height) = p.logical_content_size();
            platform::window_memory::WindowSnapshot {
                full_screen,
                minimized,
                maximized,
                bounds: platform::window_memory::Rect::new(
                    x,
                    y,
                    f64::from(width),
                    f64::from(height),
                ),
                scale: Some(p.scale),
            }
        }
        None => match memory.last_snapshot() {
            Some(last) => platform::window_memory::WindowSnapshot {
                full_screen,
                minimized,
                maximized,
                ..last
            },
            None => return,
        },
    };
    memory.save_now(snapshot);
}

/// Rune `WindowPlacement` from the saved logical bounds: X11/Windows
/// take physical desktop pixels, Wayland divides the size back by
/// `scale` (and ignores the origin).
fn rune_startup_placement(
    placement: &platform::window_memory::StartPlacement,
) -> rune::WindowPlacement {
    let scale = if placement.scale.is_finite() && placement.scale > 0.0 {
        placement.scale
    } else {
        1.0
    };
    let (x, y) = placement.position.unwrap_or((0.0, 0.0));
    rune::WindowPlacement {
        position: ((x * scale).round() as i32, (y * scale).round() as i32),
        content_size: (
            (placement.size.0 * scale).round().max(0.0) as u32,
            (placement.size.1 * scale).round().max(0.0) as u32,
        ),
        scale,
        maximized: placement.maximized,
        full_screen: false,
        ..Default::default()
    }
}

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--import-flutter-profile")) {
        if let Err(error) = flutter_profile::run(std::env::args_os().skip(2)) {
            eprintln!("Profile import failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    // `--upgrade` / `--check-update` (Dart main + `runUpgrade`): check or
    // install an update and exit without opening a window.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--upgrade" || arg == "--check-update") {
        let check_only = !args.iter().any(|arg| arg == "--upgrade");
        let mut options = update::UpgradeOptions::app(check_only);
        if args.iter().any(|arg| arg == "--actions") {
            options.channel = Some(update::UpdateChannel::Actions);
        }
        let code = update::run_upgrade(options);
        std::process::exit(code);
    }
    // Single instance first (Dart `InstanceLock.claim` at the top of
    // its main): a second start hands its invite (or a bare focus
    // request) to the running app over the socket and ends here,
    // before any window exists. `STARSYNC_NO_SINGLE_INSTANCE=1`
    // opts out (headless tooling).
    let forward_line = platform::forward_line_from_args(std::env::args().skip(1));
    let launch_token = platform::attention::window_launch_token_current();
    // Headless tooling never claims the lock (documented above): a
    // `--snap` must not hand off to (and focus) the running app.
    if !headless_tooling_requested() {
        match platform::claim_default_with(&forward_line, &launch_token) {
            platform::Claim::HandedOff => return,
            platform::Claim::Primary(guard) => platform::stash(guard),
        }
    }
    // Wayland app_id / X11 WM_CLASS matching the desktop entry and the
    // icons installed by `desktop_entry.rs` (and packaged in the tarball).
    rune::set_app_id(platform::desktop_entry::APP_ID);
    // Desktop notifications identity (rune-notify at the pin rev):
    // before any window opens, so the taskbar/portal groups under
    // it. Linux id matches the shipped desktop entry; Windows gets
    // Dart's AppUserModelId. Headless tooling never registers.
    if !headless_tooling_requested() {
        #[cfg(windows)]
        let notify_id = "Foxyz.Starsync";
        #[cfg(not(windows))]
        let notify_id = "starsync";
        if let Err(e) = rune_notify::register(&rune_notify::Identity::new(notify_id, "Starsync")) {
            eprintln!("starsync: notifications unavailable: {e}");
        }
    }
    // Windows: claim the `starsync://` handler for this install
    // (Dart `registerWindowsScheme()` at startup; release builds
    // only, on a detached thread, primary process only).
    #[cfg(windows)]
    platform::scheme::spawn_register_url_scheme();
    // Linux: runtime launcher entry, hicolor icons and `starsync://`
    // default handler (Dart `installDesktopEntry()` at startup;
    // release installed builds, off-thread, primary process only).
    if !headless_tooling_requested() {
        platform::desktop_entry::spawn_install_desktop_entry();
    }
    // Window memory (Dart `WindowMemory`): open at the last normal
    // size, restore the saved position/maximized state; headless
    // tooling always opens at Flutter's default 1280×720.
    let window_startup = platform::window::remember_startup(
        (!headless_tooling_requested()).then(platform::window_memory::RuntimeWindowMemory::load_default),
    );
    let startup_placement = window_startup
        .placement
        .as_ref()
        .map(rune_startup_placement);
    let startup_centered = window_startup.centered;
    // Flutter's default window is 1280×720 (audit D2); the 60 px
    // own-frame titlebar is the party strip band, with Rune drawing
    // the caption buttons over it (runebooru app.rs pattern).
    let mut app = rune::App::new(AppSpec {
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        fonts: &[include_bytes!("assets/lucide.ttf")],
        scenes: &[
            ("join-popover", scene_join_popover),
            ("library-demo", scene_library_demo),
            ("library-bright", scene_library_bright),
            ("library-chat", scene_library_chat),
            ("details-demo", scene_details_demo),
            ("details-action-error", scene_details_action_error),
            ("episode-page", scene_episode_page),
            ("episode-target", scene_episode_page),
            ("series-page", scene_series_page),
            ("context-menu-demo", scene_context_menu),
            ("files-menu-demo", scene_files_menu),
            ("link-demo", scene_link_demo),
            ("link-problem-demo", scene_link_problem),
            ("link-busy-demo", scene_link_busy),
            ("welcome-demo", scene_welcome_demo),
            ("members-card", scene_members_card),
            ("your-server-sharing", scene_your_server_sharing),
            ("your-server-invite", scene_your_server_invite),
            ("out-card", scene_out_card),
            ("player-panel", scene_player_panel),
            ("offer", scene_offer),
            ("anilist-demo", |s| {
                scene_files_demo(s);
                s.open_files_show("showa");
            }),
            ("files-wrong-show", scene_files_wrong_show),
            ("files-episode-numbers", scene_files_episode_numbers),
            ("library-servers-menu", scene_library_servers_menu),
            ("library-search", scene_library_search),
            ("files-demo", scene_files_demo),
            ("minimal-demo", scene_minimal_demo),
            ("danmaku-demo", danmaku::demo),
            ("minimal-menu", scene_minimal_menu),
            ("minimal-playing", scene_minimal_playing),
            ("minimal-queue", scene_minimal_queue),
            ("minimal-live", scene_minimal_live),
            ("settings-player", scene_settings_player),
            ("settings-party", scene_settings_party),
            ("settings-notifications", scene_settings_notifications),
            ("danmaku-settings", |s| {
                scene_settings(s, state::SettingsSection::Notifications);
                s.settings_open_folds.push("notifications-more");
            }),
            ("settings-library", scene_settings_library),
            ("settings-zen", scene_settings_zen),
            ("settings-updates", scene_settings_updates),
            ("settings-updates-available", scene_settings_updates_available),
            ("update-band", scene_update_band),
            ("update-required", scene_update_required),
            ("update-failed", scene_update_failed),
            ("update-dialog", scene_update_dialog),
            ("update-go-back", scene_update_go_back),
            ("whats-new", scene_whats_new),
            ("whats-new-all", scene_whats_new_all),
            ("whats-new-offer", scene_whats_new_offer),
            ("profile-card-update", scene_profile_card_update),
            ("settings-help", scene_settings_help),
            ("shot-overlay", scene_shot_overlay),
            ("mini-player", scene_mini_player),
            ("person-popover", scene_person_popover),
            ("profile-card", scene_profile_card),
            ("profile-color", scene_profile_color),
            ("profile-picker", scene_profile_picker),
            ("profile-picker-loaded", scene_profile_picker_loaded),
            ("profile-name-card", scene_profile_name_card),
            ("chat-activity", scene_chat_activity),
            ("image-lab", scene_image_lab),
            ("library-browse", scene_library_browse),
            ("schedule-demo", schedule::demo),
            ("schedule-demo-wrap", |s| {
                schedule::demo(s);
                s.schedule.wrap = true;
            }),
        ],
        min_size: Some(platform::window_memory::MIN_SIZE),
        ..AppSpec::new("Starsync RS", window_startup.size, State::default, view::view)
    })
    .titlebar(rune::Titlebar::new(60.0).own_frame(true))
    .on_ready(|handle| {
        platform::window::ready(handle);
    })
    .on_placement(on_window_placement)
    .on_window_event(on_window_event)
    .on_visibility(|s: &mut State, visible: bool, tx: &mut Tx| {
        s.on_visibility_clock(visible, tx.clock());
    })
    .on_focus(|s: &mut State, focused: bool, tx: &mut Tx| {
        if focused {
            // Focusing the window clears the taskbar/urgency attention
            // request (Dart runner `window_focus_in_cb`).
            platform::attention::clear();
        }
        s.on_focus_clock(focused, tx.clock());
    })
    // Bounded decoded-poster residency (pin ImageCache GPU budget):
    // 48 MiB resident heads + 96 MiB purgeable past that, so a long
    // library never holds every poster's full decode.
    .image_gpu_budget(Some(rune::GpuBudget { resident: 48 * 1024 * 1024, volatile: 96 * 1024 * 1024 }))
    .on_close(|s: &mut State, tx: &mut Tx| {
        // Close: remember the window bounds, then stop the embedded own
        // server (Dart app_shutdown: leave + server stop; sockets
        // closed, port freed).
        save_window_memory_on_close(s, tx);
        s.close_room_watch();
        s.shutdown_own_server();
    });
    if let Some(placement) = startup_placement {
        app = app.window_placement(placement);
    }
    if startup_centered {
        // Rune's `centered()` after `window_placement` keeps the saved
        // size/maximized state and drops any position, like Dart
        // `center: !memory.hasPosition` (a no-op on Wayland).
        app = app.centered();
    }
    app.run();
    // Drain the settings persist worker so a toggle made just
    // before quit still lands (writes are off-thread now).
    state::settings::flush_persist_worker();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};
    use state::sync_status_text;
    use sync::Connection;
    use sync::coordinator::Coordinator;

    fn runtime() -> Runtime<State> {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(State::default(), view::view, (960.0, 600.0), env);
        rt.frame(0.0);
        rt
    }

    /// The session screen without a server: local-clip mode (no sync).
    fn session_runtime() -> Runtime<State> {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut state = State::default();
        state.local_clip_mode = true;
        let mut rt = Runtime::new(state, view::view, (960.0, 600.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        rt
    }

    /// A `Link` double with a shared handle the test can inspect
    /// after boxing.
    #[derive(Default)]
    struct RecInner {
        connects: Vec<(String, u16, starsync_core::ClientMsg)>,
        sent: Vec<starsync_core::ClientMsg>,
        inbound: std::collections::VecDeque<sync::link::LinkEvent>,
        disconnects: usize,
    }

    #[derive(Clone, Default)]
    struct RecordingLink(std::sync::Arc<std::sync::Mutex<RecInner>>);

    impl RecordingLink {
        fn push(&self, event: sync::link::LinkEvent) {
            self.0.lock().unwrap().inbound.push_back(event);
        }
        fn sent(&self) -> Vec<starsync_core::ClientMsg> {
            self.0.lock().unwrap().sent.clone()
        }
        fn clear_sent(&self) {
            self.0.lock().unwrap().sent.clear();
        }
        fn connects(&self) -> Vec<(String, u16, starsync_core::ClientMsg)> {
            self.0.lock().unwrap().connects.clone()
        }
    }

    impl sync::link::Link for RecordingLink {
        fn poll_events(&mut self) -> Vec<sync::link::LinkEvent> {
            self.0.lock().unwrap().inbound.drain(..).collect()
        }
        fn send(&mut self, msg: &starsync_core::ClientMsg) {
            self.0.lock().unwrap().sent.push(msg.clone());
        }
        fn connect(&mut self, host: &str, port: u16, hello: &starsync_core::ClientMsg) {
            self.0
                .lock()
                .unwrap()
                .connects
                .push((host.to_owned(), port, hello.clone()));
        }
        fn disconnect(&mut self) {
            self.0.lock().unwrap().disconnects += 1;
        }
        fn is_open(&self) -> bool {
            true
        }
    }

    fn tap(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is mounted"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
    }

    /// Wheel the player panel until [key]'s rect sits inside the
    /// panel's own rect (the panel scrolls like Dart's; presented
    /// rects are layout rects, unclipped by the scroll viewport).
    fn scroll_panel_to(rt: &mut Runtime<State>, key: &str) {
        rt.set_wheel_glide(false);
        for _ in 0..40 {
            let panel = rt.presented("player-panel").expect("panel presented").0;
            if let Some((r, _)) = rt.presented(key) {
                // Inside the scroll viewport (panel minus header/footer).
                if r[1] >= panel[1] + 36.0 && r[1] + r[3] <= panel[1] + panel[3] - 40.0 {
                    return;
                }
                let (px, py) = rt.find("player-panel").expect("panel mounted");
                // Small steps: a 300px notch overshoots the ~296px
                // viewport and skips small rows past the top.
                let dy = if r[1] < panel[1] + 36.0 { 100.0 } else { -100.0 };
                rt.wheel(px, py, dy);
            } else {
                let (px, py) = rt.find("player-panel").expect("panel mounted");
                rt.wheel(px, py, -100.0);
            }
            frames(rt, 3);
        }
    }

    /// Full player: wheel over the settings panel scrolls the panel
    /// (the panel is a child of video-area, so the volume wheel
    /// handler must decline inside its rect); wheel on the bare
    /// picture still steps volume with the panel open.
    #[test]
    fn full_player_panel_wheel_scrolls_panel_not_volume() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.update(|s, _| {
            s.settings.controls_skin = starsync_core::settings_schema::ControlsSkin::Standard;
            s.player_panel_open = true;
            s.set_volume_to(50.0);
        });
        frames(&mut rt, 15);
        let (panel, _) = rt.presented("player-panel").expect("panel presented");
        let (_, max_y) = rt.scroll_max_f64("panel-sections").expect("panel viewport");
        assert!(max_y > 40.0, "panel content overflows: {max_y}");
        rt.set_wheel_glide(false);
        let (px, py) = (panel[0] + panel[2] * 0.5, panel[1] + 120.0);
        for _ in 0..3 {
            rt.wheel(px, py, -300.0);
            frames(&mut rt, 6);
        }
        assert_eq!(rt.state.volume, 50.0, "wheel over panel must not step volume");
        let (_, off_y) = rt.scroll_offset_f64("panel-sections").expect("panel scroll offset");
        assert!(off_y > 0.0, "wheel over panel scrolled it: {off_y}");
        let ([vx, vy, _vw, _vh], _) = rt.presented("video-area").expect("video area");
        rt.wheel_event(rune::WheelEvent::new(0.0, -100.0).at(vx + 60.0, vy + 140.0));
        rt.frame(0.0);
        assert_eq!(rt.state.volume, 45.0, "wheel on bare picture steps volume");
    }

    /// The panel volume readout widens at 100 %; its box is fixed
    /// width so the slider does not shift.
    #[test]
    fn panel_volume_readout_width_keeps_slider_still_at_100() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.update(|s, _| {
            s.player_panel_open = true;
            s.set_volume_to(95.0);
        });
        frames(&mut rt, 10);
        let at95 = key_rect(&rt, "panel-volume");
        rt.update(|s, _| s.set_volume_to(100.0));
        frames(&mut rt, 10);
        let at100 = key_rect(&rt, "panel-volume");
        assert!(
            (at95[0] - at100[0]).abs() < 0.6 && (at95[2] - at100[2]).abs() < 0.6,
            "slider moved at 100 %: {at95:?} -> {at100:?}"
        );
    }

    #[test]
    fn minimal_menus_and_panel_open_and_sharp_toggles() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        tap(&mut rt, "controls-more");
        assert!(rt.find("controls-more-menu").is_some(), "⋯ menu mounted");
        assert!(rt.find("more-reload").is_some());
        assert!(rt.find("more-leave").is_some());
        assert!(rt.find("more-change-video").is_some());
        assert!(rt.find("more-mark-problem").is_some(), "Mark a problem row in the ⋯ menu");
        assert_eq!(
            rt.elements().into_iter().find(|e| e.key.as_deref() == Some("more-change-video")).and_then(|e| e.label),
            Some("Change video".to_owned()),
            "Dart label has no ellipsis"
        );
        assert_eq!(
            rt.elements().into_iter().find(|e| e.key.as_deref() == Some("more-leave")).and_then(|e| e.label),
            Some("Leave server".to_owned()),
        );
        // Esc closes the menu (overlay precedence over fullscreen).
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        assert!(!rt.state.more_menu_open, "Esc closed the ⋯ menu");
        // Subtitles menu: Off row even with no tracks demuxed.
        tap(&mut rt, "control-subtitles");
        assert!(rt.find("subtitles-menu").is_some());
        assert!(rt.find("track-off").is_some());
        tap(&mut rt, "track-off");
        assert!(rt.state.track_menu.is_none(), "pick closes the menu");
        // Player panel + sharp-video toggle.
        tap(&mut rt, "control-settings");
        assert!(rt.find("player-panel").is_some(), "panel mounted");
        assert!(rt.state.settings.screen_res_video, "Dart default: screen-res on");
        // Sharp video lives in the default-closed Troubleshooting
        // fold (player_panel.dart:107-110).
        scroll_panel_to(&mut rt, "panel-fold-troubleshooting");
        tap(&mut rt, "panel-fold-troubleshooting");
        frames(&mut rt, 30);
        scroll_panel_to(&mut rt, "panel-sharp-video");
        tap(&mut rt, "panel-sharp-video");
        assert!(!rt.state.settings.screen_res_video, "sharp toggle persisted in settings");
        tap(&mut rt, "control-settings");
        assert!(!rt.state.player_panel_open, "gear closes the panel");
    }

    /// Parity-1 player-panel completeness: every Dart panel row
    /// (player_panel.dart sections + footer) mounted and firing
    /// through real presses — sliders set values, cycles cycle,
    /// toggles toggle, hidden bar buttons apply to the pill bar
    /// (and surface in ⋯), controls size scales the buttons, and
    /// All settings lands on the last-used section's page.
    #[test]
    fn player_panel_every_row_fires() {
        use starsync_core::settings_schema::{
            ChatPopups, ControlsSize, HwdecMode, NotifyStyle, OptionalControl, ShaderPreset,
            ShaderQuality,
        };
        let mut rt = online_runtime(&RecordingLink::default());
        tap(&mut rt, "control-settings");
        assert!(rt.find("player-panel").is_some());
        // Dart fold defaults pinned (player_panel.dart:37 + SettingFold
        // initiallyOpen=false): Sound/Subtitles/Picture open,
        // Over the video + Controls + Troubleshooting closed.
        assert_eq!(
            rt.state.panel_folded,
            vec!["troubleshooting", "over-video", "controls"],
            "panel fold defaults match Dart"
        );
        assert!(rt.find("notify-style").is_none(), "over-video body folded by default");
        assert!(rt.find("controls-size").is_none(), "controls body folded by default");
        for key in [
            "panel-title",
            "player-panel-close",
            "panel-fold-sound",
            "panel-volume",
            "sound-volume",
            "panel-fold-subtitles",
            "panel-sub-off",
            "sub-scale",
            "panel-lift-subtitles",
            "panel-fold-picture",
            "shader-preset",
            "panel-fold-troubleshooting",
            "panel-fold-over-video",
            "panel-fold-controls",
            "panel-all-settings",
            "panel-mark-problem",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted in the panel");
        }
        // App-sounds slider: a press at the track centre sets ~50%.
        tap(&mut rt, "sound-volume");
        frames(&mut rt, 2);
        let v = rt.state.settings.sound_volume;
        assert!((0.35..0.65).contains(&v), "app sounds slider set from drag: {v}");
        // Subtitle size slider + lift toggle.
        scroll_panel_to(&mut rt, "sub-scale");
        tap(&mut rt, "sub-scale");
        frames(&mut rt, 2);
        let ss = rt.state.settings.sub_scale;
        assert!((1.1..1.4).contains(&ss), "sub scale set from drag: {ss}");
        let lift = rt.state.settings.lift_subtitles;
        scroll_panel_to(&mut rt, "panel-lift-subtitles");
        tap(&mut rt, "panel-lift-subtitles");
        assert_eq!(rt.state.settings.lift_subtitles, !lift, "lift toggles live");
        // Shader preset cycles live; quality segments appear.
        scroll_panel_to(&mut rt, "shader-preset");
        assert_eq!(rt.state.settings.shader_preset, ShaderPreset::Off);
        tap(&mut rt, "shader-preset");
        assert_eq!(rt.state.settings.shader_preset, ShaderPreset::A, "preset cycles to Mode A");
        tap(&mut rt, "shader-quality-fast");
        assert_eq!(rt.state.settings.shader_quality, ShaderQuality::Fast);
        #[cfg(target_os = "linux")]
        {
            scroll_panel_to(&mut rt, "panel-inverse-tone-mapping");
            assert!(!rt.state.settings.inverse_tone_mapping);
            tap(&mut rt, "panel-inverse-tone-mapping");
            assert!(rt.state.settings.inverse_tone_mapping);
            assert_eq!(rt.state.settings.shader_preset, ShaderPreset::A);
            tap(&mut rt, "panel-inverse-tone-mapping");
            assert!(!rt.state.settings.inverse_tone_mapping);
        }
        // Sharp video + Hwdec live in the (default-closed) Troubleshooting
        // fold, as in Dart (player_panel.dart:107-110).
        assert!(rt.find("panel-sharp-video").is_none(), "sharp video folded away by default");
        assert!(rt.find("hwdec").is_none(), "hwdec folded away by default");
        scroll_panel_to(&mut rt, "panel-fold-troubleshooting");
        tap(&mut rt, "panel-fold-troubleshooting");
        frames(&mut rt, 30);
        assert!(rt.find("panel-reload").is_some(), "reload row in troubleshooting");
        assert!(rt.find("panel-sharp-video").is_some(), "sharp video in troubleshooting");
        // Hwdec cycles Auto -> Off -> Custom (field appears).
        scroll_panel_to(&mut rt, "hwdec");
        tap(&mut rt, "hwdec");
        assert_eq!(rt.state.settings.hwdec_mode, HwdecMode::Off);
        tap(&mut rt, "hwdec");
        assert_eq!(rt.state.settings.hwdec_mode, HwdecMode::Custom);
        assert!(rt.find("hwdec-custom").is_some(), "custom hwdec field under Custom");
        scroll_panel_to(&mut rt, "panel-reload");
        tap(&mut rt, "panel-reload");
        // Over the video: style + popups cycle and store.
        scroll_panel_to(&mut rt, "panel-fold-over-video");
        tap(&mut rt, "panel-fold-over-video");
        frames(&mut rt, 30);
        scroll_panel_to(&mut rt, "notify-style");
        assert!(rt.find("notify-style").is_some() && rt.find("chat-popups").is_some());
        tap(&mut rt, "notify-style");
        assert_eq!(rt.state.settings.notify_style, NotifyStyle::Danmaku);
        scroll_panel_to(&mut rt, "chat-popups");
        tap(&mut rt, "chat-popups");
        assert_eq!(rt.state.settings.chat_popups, ChatPopups::Paused);
        // Controls: size scales the pill buttons live.
        scroll_panel_to(&mut rt, "panel-fold-controls");
        tap(&mut rt, "panel-fold-controls");
        frames(&mut rt, 30);
        scroll_panel_to(&mut rt, "controls-size");
        for key in ["player-design", "wait-display", "controls-size", "panel-progress-line", "panel-bar-subtitles"] {
            assert!(rt.find(key).is_some(), "{key} mounted in Controls");
        }
        let before = rt.presented("play-toggle").expect("play presented").0;
        tap(&mut rt, "controls-size");
        assert_eq!(rt.state.settings.controls_size, ControlsSize::Large);
        frames(&mut rt, 40);
        let after = rt.presented("play-toggle").expect("play presented").0;
        assert!(
            (after[3] - 38.0 * 1.25).abs() <= 2.0 && (after[3] / before[3] - 1.25).abs() <= 0.06,
            "play button scaled 38 -> 47.5: before {before:?} after {after:?}"
        );
        scroll_panel_to(&mut rt, "player-design");
        tap(&mut rt, "player-design");
        frames(&mut rt, 15);
        assert!(rt.find("standard-buttons").is_some());
        assert!(rt.find("minimal-buttons").is_none());
        tap(&mut rt, "player-design");
        frames(&mut rt, 15);
        assert!(rt.find("minimal-buttons").is_some());
        // Hidden bar button: subtitles leaves the bar, joins ⋯.
        let sub_shown = !rt.state.settings.hidden_controls.contains(&OptionalControl::Subtitles);
        assert!(sub_shown);
        scroll_panel_to(&mut rt, "panel-bar-subtitles");
        tap(&mut rt, "panel-bar-subtitles");
        assert!(rt.state.settings.hidden_controls.contains(&OptionalControl::Subtitles));
        tap(&mut rt, "player-panel-close");
        assert!(!rt.state.player_panel_open);
        frames(&mut rt, 3);
        assert!(rt.find("control-subtitles").is_none(), "subtitles button hidden from the bar");
        rt.pointer_move(480.0, 300.0);
        frames(&mut rt, 3);
        tap(&mut rt, "controls-more");
        assert!(rt.find("more-subtitles").is_some(), "hidden subtitles button in the ⋯ menu");
        tap(&mut rt, "more-subtitles");
        assert!(rt.find("subtitles-menu").is_some(), "⋯ subtitles row opens the track menu");
        tap(&mut rt, "track-off");
        // Mark a problem fires from the footer.
        tap(&mut rt, "control-settings");
        scroll_panel_to(&mut rt, "panel-mark-problem");
        tap(&mut rt, "panel-mark-problem");
        assert!(rt.find("mark-problem-card").is_some());
        tap(&mut rt, "mark-problem-go");
        let toast = rt.state.toasts.current().map(|t| t.text.clone()).unwrap_or_default();
        assert_eq!(toast, "Problem marked");
        // All settings opens the last-used section's page (Controls
        // was last touched via its fold header press above? — the
        // panel-mark-problem press sits in no section; fold header
        // presses set it. Touch Controls fold to pin it.)
        scroll_panel_to(&mut rt, "panel-fold-controls");
        tap(&mut rt, "panel-fold-controls");
        frames(&mut rt, 10);
        scroll_panel_to(&mut rt, "panel-all-settings");
        tap(&mut rt, "panel-all-settings");
        frames(&mut rt, 3);
        assert_eq!(rt.state.tab, state::ShellTab::Settings);
        assert_eq!(rt.state.settings_section, state::SettingsSection::Player, "controls -> Player page");
        assert!(!rt.state.player_panel_open, "panel closed into Settings");
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Mini, "full shrinks to mini");
    }

    #[test]
    fn minimal_chapter_buttons_skip_pill_and_step() {
        let mut rt = session_runtime();
        rt.state.duration = 1400.0;
        rt.state.position = 60.0;
        rt.state.chapters = vec![
            mpv_session::Chapter { title: "OP".to_owned(), time: 0.0 },
            mpv_session::Chapter { title: "Main".to_owned(), time: 120.0 },
            mpv_session::Chapter { title: "ED".to_owned(), time: 1300.0 },
        ];
        frames(&mut rt, 2);
        assert!(rt.find("control-chapter-next").is_some(), "chapter buttons with chapters");
        // Inside the OP chapter the skip pill offers Skip OP.
        let offer = rt.state.skip_offer().expect("opening offer");
        assert_eq!(offer.kind, starsync_core::SkipKind::Opening);
        assert!(rt.find("skip-pill").is_some(), "skip pill mounted");
        tap(&mut rt, "skip-pill");
        assert_eq!(rt.state.position, 120.0, "skip OP lands at its end");
        // Chapter step forward from Main (120) goes to ED (1300);
        // back within 5 s of ED's start would go to Main — at 120
        // exactly, back goes to OP's start (0).
        tap(&mut rt, "control-chapter-previous");
        assert_eq!(rt.state.position, 0.0, "back at a chapter start goes to the previous");
        // The chapters menu lists with times and checks the current.
        tap(&mut rt, "controls-more");
        tap(&mut rt, "more-chapters");
        assert!(rt.find("chapters-menu").is_some());
        assert!(rt.find("chapter-1").is_some());
    }

    fn queue_state(items: Vec<starsync_core::QueueItem>) -> starsync_core::StateBroadcast {
        use starsync_core::{Member, StateBroadcast};
        let member = |id: &str, name: &str| Member {
            id: id.to_owned(),
            name: name.to_owned(),
            presence: "in".to_owned(),
            ..Member::default()
        };
        StateBroadcast {
            event_id: 2,
            transport: "held".to_string(),
            position: 10.0,
            server_time: "2026-01-01T12:00:00Z".to_owned(),
            media_id: 1,
            media: Some(starsync_core::Media {
                name: "Ep 06.mkv".to_owned(),
                url: Some("https://example.org/ep06.mkv".to_owned()),
                ..starsync_core::Media::default()
            }),
            members: vec![member("m1", "Me"), member("m2", "Bob")],
            queue: items,
            ..StateBroadcast::default()
        }
    }

    fn qdirect(id: &str, by: &str) -> starsync_core::QueueItem {
        starsync_core::QueueItem {
            id: id.to_owned(),
            media: starsync_core::Media {
                name: "Next".to_owned(),
                url: Some("https://example.org/next.mkv".to_owned()),
                ..starsync_core::Media::default()
            },
            how: starsync_core::QueueHow::Direct,
            title: "Next ep".to_owned(),
            by: by.to_owned(),
            by_name: "Bob".to_owned(),
            ..starsync_core::QueueItem::default()
        }
    }

    #[test]
    fn queue_drag_cancel_removed_source_and_keyboard() {
        use starsync_core::{ClientMsg, ServerMsg};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let set = |ids: &[&str]| {
            let rows = ids.iter().map(|id| qdirect(id, "m2")).collect();
            rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(queue_state(rows))));
        };
        set(&["a", "b", "c"]);
        frames(&mut rt, 4);
        tap(&mut rt, "up-next-button");
        let (x, y) = rt.find("queue-grip-c").unwrap();
        let (u, v) = rt.find("queue-row-a").unwrap();
        let start = |rt: &mut Runtime<State>| {
            rt.pointer_down(x, y);
            rt.pointer_move(x + 10., y);
            rt.pointer_move(u, v);
            rt.frame(0.);
            assert!(rt.find("queue-insertion").is_some());
        };
        start(&mut rt);
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.pointer_up(u, v);
        frames(&mut rt, 2);
        assert!(rt.state.queue_panel_open && rt.state.queue_drop.is_none());
        start(&mut rt);
        set(&["a", "b"]);
        frames(&mut rt, 3);
        rt.pointer_up(u, v);
        frames(&mut rt, 3);
        assert!(rt.state.queue_drop.is_none());
        assert!(!rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "move")));
        rt.update(|_, tx| tx.focus("queue-grip-b", false));
        rt.key(rune::KeyEvent::from(rune::Key::Up));
        frames(&mut rt, 2);
        assert!(rec.sent().iter().any(|m| matches!(m,
            ClientMsg::Queue(q) if q.op == "move" && q.id.as_deref() == Some("b") && q.to == Some(0))));
    }

    #[test]
    fn queue_drag_scrolls_past_visible_rows() {
        use starsync_core::{ClientMsg, ServerMsg};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let mut rows: Vec<_> = (0..18).map(|i| qdirect(&format!("q{i}"), "m2")).collect();
        let mut auto = qdirect("auto", "m1");
        auto.auto = true;
        rows.push(auto);
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(queue_state(rows))));
        frames(&mut rt, 4);
        tap(&mut rt, "up-next-button");
        assert!(rt.find("queue-grip-auto").is_none());
        let (x, y) = rt.find("queue-grip-q0").unwrap();
        let ([left, top, w, h], _) = rt.presented("queue-scroll").unwrap();
        let (u, v) = (left + w / 2., top + h - 4.);
        rt.pointer_down(x, y);
        rt.pointer_move(x + 10., y);
        rt.pointer_move(u, v);
        frames(&mut rt, 60);
        rt.pointer_up(u, v);
        frames(&mut rt, 2);
        assert!(rec.sent().iter().any(|m| matches!(m,
            ClientMsg::Queue(q) if q.op == "move" && q.id.as_deref() == Some("q0")
                && q.to.is_some_and(|i| i > 8 && i < 18))), "{:?}", rec.sent());
    }

    #[test]
    fn queue_panel_rows_actions_and_add_field() {
        use starsync_core::{ClientMsg, ServerMsg};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let mut item2 = qdirect("q2", "m1");
        item2.how = starsync_core::QueueHow::File;
        item2.key = "keyfile12345".to_owned();
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(queue_state(vec![
            qdirect("q1", "m2"),
            item2,
        ]))));
        frames(&mut rt, 4);
        assert!(rt.find("up-next-button").is_some(), "NEXT chip mounted");
        tap(&mut rt, "up-next-button");
        assert!(rt.find("queue-panel-layer").is_some(), "panel mounted");
        assert!(rt.find("queue-row-q1").is_some());
        assert!(rt.find("queue-row-q2").is_some());
        assert!(rt.find("queue-play-q1").is_some());
        assert!(rt.find("queue-remove-q1").is_some());
        // Remove sends the intent.
        tap(&mut rt, "queue-remove-q1");
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "remove" && q.id.as_deref() == Some("q1"))),
            "remove sent: {:?}",
            rec.sent()
        );
        // Dragging previews the destination without changing the room.
        let (x, y) = rt.find("queue-grip-q2").unwrap();
        let (tx, ty) = rt.find("queue-row-q1").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_move(x, y - 10.);
        rt.pointer_move(tx, ty - 10.);
        rt.frame(0.);
        assert!(rt.find("queue-insertion").is_some());
        assert!(!rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "move")));
        rt.pointer_up(tx, ty - 10.);
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "move" && q.id.as_deref() == Some("q2") && q.to == Some(0))),
            "move sent: {:?}",
            rec.sent()
        );
        // Add-link field: submit starts a probe; the fake opener's
        // unscripted failure lands as the note.
        tap(&mut rt, "queue-add-link");
        assert!(rt.find("queue-add-field").is_some(), "field mounted");
        rec.clear_sent();
        rt.update(|s, _tx| {
            s.queue_add_text = rune::TextEdit::new("https://example.org/watch?v=1");
            s.submit_queue_add_field(0.0);
        });
        frames(&mut rt, 4);
        assert!(rt.find("queue-adding").is_some() || rt.state.queue_add_note.is_some(), "probe in flight or failed note");
        frames(&mut rt, 4);
        assert!(
            rt.state.queue_add_note.as_deref().is_some_and(|n| n.contains("no scripted probe")),
            "probe failure noted: {:?}",
            rt.state.queue_add_note
        );
        rt.update(|s, _| s.queue_add_typing = true);
        // Esc closes the panel.
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        assert!(!rt.state.queue_panel_open, "Esc closed the queue panel");
        assert!(!rt.state.queue_add_typing);
        tap(&mut rt, "up-next-button");
        tap(&mut rt, "queue-add-link");
        tap(&mut rt, "queue-close");
        assert!(!rt.state.queue_add_typing);
    }

    #[test]
    fn queue_add_file_sends_file_item_and_registers_local() {
        use starsync_core::{ClientMsg, ServerMsg};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(queue_state(vec![]))));
        frames(&mut rt, 3);
        let dir = std::env::temp_dir().join(format!("starsync-qtest-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ShowA")).unwrap();
        let path = dir.join("ShowA/[Grp] ShowA - 07.mkv");
        std::fs::write(&path, b"x".repeat(2048)).unwrap();
        let path_text = path.to_string_lossy().into_owned();
        let result = rt.state.add_file_to_queue(&path_text, false, 0.0);
        assert_eq!(result, Ok(()));
        frames(&mut rt, 3);
        let sent = rec.sent();
        let add = sent.iter().find_map(|m| match m {
            ClientMsg::Queue(q) if q.op == "add" => Some(q),
            _ => None,
        });
        let add = add.expect("queue add sent");
        let item = add.item.as_ref().expect("item");
        assert_eq!(item.how, starsync_core::QueueHow::File);
        assert!(starsync_core::valid_queue_key(&item.key), "key shape: {}", item.key);
        assert_eq!(item.media.size, 2048);
        assert!(item.media.url.is_none(), "a file's path never leaves");
        // The local map knows the key (performer later swaps it up).
        let origin = rt
            .state
            .sync
            .as_ref()
            .and_then(|side| side.coord.queue_local_origin(&item.key).cloned());
        assert_eq!(
            origin,
            Some(starsync_core::MediaOrigin::File { path: path_text.clone() })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn up_next_hover_preview_waits_bridges_and_opens_queue() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let push = |items| rec.push(sync::link::LinkEvent::Frame(
            starsync_core::ServerMsg::State(queue_state(items))
        ));
        push(vec![qdirect("q1", "m2"), qdirect("q2", "m2")]);
        frames(&mut rt, 4);
        let (x, y) = rt.find("up-next-button").unwrap();
        rt.pointer_move(x, y);
        frames(&mut rt, 25);
        assert!(rt.find("up-next-preview").is_none());
        frames(&mut rt, 16);
        let (cx, cy) = rt.find("up-next-preview").unwrap();
        assert!(rt.find("preview-thumb-q1").is_some());
        rt.pointer_move(5., 500.);
        frames(&mut rt, 5);
        rt.pointer_move(cx, cy);
        frames(&mut rt, 20);
        assert!(rt.find("up-next-preview").is_some());
        push(vec![qdirect("q2", "m2")]);
        frames(&mut rt, 3);
        assert!(rt.find("preview-thumb-q2").is_some());
        rt.pointer_move(5., 500.);
        frames(&mut rt, 15);
        assert!(rt.find("up-next-preview").is_none());
        let (x, y) = rt.find("up-next-button").unwrap();
        rt.pointer_move(x, y);
        frames(&mut rt, 42);
        tap(&mut rt, "up-next-preview");
        assert!(rt.find("queue-panel-layer").is_some());
        assert!(rt.find("up-next-preview").is_none());
    }

    #[test]
    fn timed_next_episode_fallback_chapters_and_queue_priority() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let mut room = queue_state(vec![]);
        room.media_id = 9;
        room.event_id = 5;
        room.media.as_mut().unwrap().jellyfin = Some(starsync_core::JellyfinRef {
            item_id: "one".into(), server_id: "server".into(), ..Default::default()
        });
        let push = |room| rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(room)));
        push(room.clone());
        frames(&mut rt, 3);
        let seed = |s: &mut State| {
            s.jf_adjacent_for = Some(9);
            s.jf_adjacent = Some((None, Some(starsync_core::JellyfinItem {
                id: "two".into(), ..Default::default()
            })));
            s.duration = 1400.;
            s.position = 1280.;
        };
        let s = &mut rt.state;
        seed(s);
        assert!(s.next_episode_prompt().is_some());
        s.position -= 1.;
        assert!(s.next_episode_prompt().is_none());
        s.chapters = vec![mpv_session::Chapter { title: "ED".into(), time: 1210. }];
        assert!(s.poll_skip_announce(10.));
        assert_eq!(s.next_prompt_until, 15.);
        assert!(s.poll_skip_announce(15.));
        assert_eq!(s.next_prompt_until, 0.);
        s.position = 1209.;
        assert!(s.next_episode_prompt().is_none());
        room.event_id += 1;
        room.queue.push(qdirect("manual", "m2"));
        push(room);
        frames(&mut rt, 3);
        seed(&mut rt.state);
        assert!(rt.state.next_episode_prompt().is_none());
    }

    #[test]
    fn queue_continuation_adds_auto_from_adjacent() {
        use starsync_core::{ClientMsg, ServerMsg};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let mut st = queue_state(vec![]);
        st.event_id = 3;
        st.media_id = 7;
        let mut media = st.media.take().unwrap();
        media.swap_by = Some("m1".to_owned());
        media.jellyfin = Some(starsync_core::JellyfinRef {
            server_id: "S1".to_owned(),
            item_id: "I1".to_owned(),
            title: "Ep 1".to_owned(),
            ..starsync_core::JellyfinRef::default()
        });
        media.url = None;
        st.media = Some(media);
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        frames(&mut rt, 3);
        // The adjacent fetch landed (seeded): next episode I2.
        let mut next_item = starsync_core::JellyfinItem::default();
        next_item.id = "I2".to_owned();
        next_item.name = "Ep 2".to_owned();
        rt.update(|s, _tx| {
            s.jf_adjacent_for = Some(7);
            s.jf_adjacent = Some((None, Some(next_item.clone())));
        });
        frames(&mut rt, 4);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "add" && q.item.as_ref().is_some_and(|i| i.auto && i.for_media == 7 && i.media.jellyfin.as_ref().is_some_and(|r| r.item_id == "I2")))),
            "auto continuation sent: {:?}",
            rec.sent()
        );
        // And not twice for the same media.
        rec.clear_sent();
        frames(&mut rt, 4);
        assert!(
            !rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "add")),
            "no second auto add: {:?}",
            rec.sent()
        );
    }

    #[test]
    fn play_toggle_flips_state_without_needing_mpv() {
        let mut rt = session_runtime();
        assert!(!rt.state.paused);
        tap(&mut rt, "play-toggle");
        assert!(rt.state.paused, "first tap pauses");
        tap(&mut rt, "play-toggle");
        assert!(!rt.state.paused, "second tap plays");
    }

    #[test]
    fn status_label_exists_and_view_builds_with_no_session() {
        let mut rt = session_runtime();
        assert!(rt.state.session.is_none());
        // Minimal: the status pill only speaks when there is
        // something to say (a player error here).
        assert!(rt.find("player-status").is_none(), "nothing to say: no pill");
        rt.state.error = Some("boom".to_owned());
        frames(&mut rt, 2);
        assert!(rt.find("player-status").is_some(), "error pill mounted");
        assert!(rt.find("video-area").is_some(), "video area mounted");
        assert!(rt.find("seek-bar").is_some(), "seek bar replaces the ±10s buttons");
    }

    #[test]
    fn sync_status_segment_shows_state_members_and_waiting() {
        use starsync_core::{HoldInfo, Member, StateBroadcast, WelcomeMessage};
        use sync::link::FakeLink;

        let mut s = State::default();
        assert!(sync_status_text(&s).is_none(), "no sync side, no segment");

        let waker: rune::Waker = std::sync::Arc::new(|| {});
        let mut side = SyncSide {
            link: Box::new(FakeLink::new()),
            conn: Connection::with_seed(
                ConnectParams {
                    host: "127.0.0.1".to_owned(),
                    port: 18082,
                    secret: "pw".to_owned(),
                    name: "Rune".to_owned(),
                },
                IdentityStore::ephemeral(),
                3,
            ),
            coord: Coordinator::new(),
            waker,
            audio: false,
            opener: Box::new(media::FakeOpener::new()),
            jellyfin: None,
        };
        side.conn.begin(0);
        s.sync = Some(side);
        let seg = sync_status_text(&s).expect("segment");
        assert_eq!(seg, "connecting");

        // Welcome + a held state: online, members, waiting names.
        let side = s.sync.as_mut().unwrap();
        side.conn.on_event(
            &sync::link::LinkEvent::Frame(starsync_core::ServerMsg::Welcome(
                WelcomeMessage {
                    token: "tok".to_owned(),
                    member_id: "m1".to_owned(),
                    instance: "boot".to_owned(),
                    ..WelcomeMessage::default()
                },
            )),
            10,
        );
        let mut sink = sync::coordinator::FakePlayer::default();
        let mut st = StateBroadcast {
            event_id: 1,
            transport: "held".to_string(),
            position: 10.0,
            server_time: "2026-01-01T12:00:00Z".to_owned(),
            media_id: 1,
            wish: "pause".to_owned(),
            members: vec![
                Member {
                    id: "m1".to_owned(),
                    name: "Me".to_owned(),
                    ..Member::default()
                },
                Member {
                    id: "m2".to_owned(),
                    name: "Bob".to_owned(),
                    presence: "brb".to_owned(),
                    ..Member::default()
                },
            ],
            hold: Some(HoldInfo {
                brb: vec!["m2".to_owned()],
                ..HoldInfo::default()
            }),
            ..StateBroadcast::default()
        };
        st.media = Some(starsync_core::Media {
            name: "Ep 06.mkv".to_owned(),
            ..starsync_core::Media::default()
        });
        side.coord
            .on_server_msg(&starsync_core::ServerMsg::State(st), 10, &mut sink);

        let seg = sync_status_text(&s).expect("segment");
        assert!(seg.contains("online"), "{seg}");
        assert!(seg.contains("2 members"), "{seg}");
        assert!(seg.contains("Ep 06.mkv"), "{seg}");
        assert!(seg.contains("waiting for Bob"), "{seg}");
        assert!(
            seg.contains("media via jellyfin/relay — not supported yet"),
            "url-less media sets the pending note: {seg}"
        );
    }

    #[test]
    fn volume_keys_move_within_0_to_150_without_a_session() {
        let mut rt = session_runtime();
        assert_eq!(rt.state.volume, 100.0);
        let key = |rt: &mut Runtime<State>, k: rune::Key| {
            rt.key(rune::KeyEvent::from(k));
            rt.frame(0.0);
        };
        key(&mut rt, rune::Key::Up);
        assert_eq!(rt.state.volume, 105.0);
        for _ in 0..9 {
            key(&mut rt, rune::Key::Up);
        }
        assert_eq!(rt.state.volume, 150.0, "clamped at 150");
        key(&mut rt, rune::Key::Down);
        assert_eq!(rt.state.volume, 145.0);
    }

    #[test]
    fn library_mounts_segments_and_empty_state_without_account() {
        // The old standalone connect screen retired with the shell:
        // the Library body opens on the source segmented control +
        // the no-account empty state (connect lives in the popover).
        let rt = runtime();
        for key in [
            "library-screen", "source-jellyfin", "source-link", "source-files",
            "library-server", "library-search", "no-jellyfin-panel",
            "jellyfin-optional", "jellyfin-link", "no-jf-files", "no-jf-link",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        assert!(rt.find("server-field").is_none(), "the home form is gone");
        assert!(rt.find("play-toggle").is_none(), "session chrome stays off the library");
        assert_eq!(rt.state.connect_status_text(), "not connected");
    }

    #[test]
    fn shell_alone_mounts_strip_tabs_and_join_invite() {
        let rt = runtime();
        for key in ["party-strip", "strip-profile", "tab-library", "tab-settings", "strip-join", "strip-invite"] {
            assert!(rt.find(key).is_some(), "{key} mounted alone");
        }
        assert!(rt.find("tab-schedule").is_some());
        assert!(rt.find("strip-leave").is_none(), "no Leave while alone");
        assert!(rt.find("body-library").is_some(), "library body mounted");
    }

    #[test]
    fn schedule_tab_navigates_local_days() {
        let mut rt = runtime();
        tap(&mut rt, "tab-schedule");
        assert!(rt.find("schedule-screen").is_some());
        rt.update(|s, _| schedule::demo(s));
        rt.frame(1.0 / 60.0);
        for key in [
            "schedule-header",
            "schedule-filter",
            "schedule-filter-jellyfin",
            "schedule-filter-all",
            "schedule-compact",
            "schedule-today",
            "schedule-refresh",
            "schedule-requests",
            "schedule-animeflow",
            "schedule-board",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        let today = chrono::Local::now().date_naive();
        let start = today
            - chrono::Days::new(7 + chrono::Datelike::weekday(&today).num_days_from_monday() as u64);
        let key = format!(
            "day-{}-{}-{}",
            chrono::Datelike::year(&start),
            chrono::Datelike::month(&start),
            chrono::Datelike::day(&start)
        );
        assert!(rt.find(&key).is_some(), "{key} mounted at the window start");
        tap(&mut rt, "schedule-today");
        tap(&mut rt, "schedule-compact");
    }

    #[test]
    fn tab_switches_to_settings_and_back_when_no_player() {
        let mut rt = runtime();
        tap(&mut rt, "tab-settings");
        assert_eq!(rt.state.tab, state::ShellTab::Settings);
        assert!(rt.find("settings-title").is_some(), "settings page mounted");
        assert!(rt.find("body-settings").is_some());
        tap(&mut rt, "tab-library");
        assert_eq!(rt.state.tab, state::ShellTab::Library);
        assert!(rt.find("body-library").is_some());
    }

    #[test]
    fn tab_press_shrinks_the_full_player_to_mini() {
        // Dart `_selectTab`: tabs are live while playing; the full
        // player shrinks to the floating mini over the tab body.
        let mut rt = online_runtime(&RecordingLink::default());
        assert!(rt.state.player_open());
        tap(&mut rt, "tab-settings");
        assert_eq!(rt.state.tab, state::ShellTab::Settings, "tab press works while playing");
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Mini, "full shrinks to mini");
        assert!(rt.find("mini-player").is_some(), "mini over the settings body");
        assert!(rt.find("session-screen").is_none(), "full player gone");
    }

    /// Parity-1 chat toggle (owner: the strip button showed no
    /// panel windowed): press the real strip button in full/mini/
    /// library modes and with the details panel up — the chat rect
    /// must sit inside the window, never under the details float/
    /// dock (Dart positions details in the body-minus-chat area).
    /// The field takes focus on open; Tab/Esc in it close (Dart
    /// `_fieldKey`) with focus back on the strip button.
    #[test]
    fn strip_chat_panel_never_hides_under_details() {
        // Full player at 960: panel flush right, field focused.
        let mut rt = online_runtime(&RecordingLink::default());
        tap(&mut rt, "strip-chat");
        assert!(rt.state.chat_open);
        let (r, _) = rt.presented("chat-panel").expect("chat presented");
        assert!((r[0] + r[2] - 960.0).abs() <= 1.0, "chat flush right: {r:?}");
        frames(&mut rt, 3);
        assert_eq!(rt.presented_focus_key(), Some("chat-input"), "field takes focus on open");
        // Tab in the field closes (Dart _fieldKey), focus returns.
        rt.key(rune::KeyEvent::from(rune::Key::Tab));
        frames(&mut rt, 2);
        assert!(!rt.state.chat_open, "Tab in chat field closes");
        assert_eq!(rt.presented_focus_key(), Some("strip-chat"), "focus returns to the button");
        // Reopen; Esc in the field closes too.
        tap(&mut rt, "strip-chat");
        frames(&mut rt, 3);
        assert_eq!(rt.presented_focus_key(), Some("chat-input"));
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(!rt.state.chat_open, "Esc in chat field closes");

        // 1280 with details docked in the body: details float/dock
        // ends where chat begins — no overlap either way.
        let mut rt = online_runtime_brb_w(&RecordingLink::default(), false, 1280.0, 720.0);
        rt.update(|s, _tx| {
            s.library_fake = Some(std::sync::Arc::new(fake_library()));
        });
        tap(&mut rt, "tab-library");
        frames(&mut rt, 3);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 10);
        tap(&mut rt, "strip-chat");
        frames(&mut rt, 40);
        assert!(rt.state.chat_open);
        let (chat, _) = rt.presented("chat-panel").expect("chat presented");
        assert!((chat[0] + chat[2] - 1280.0).abs() <= 1.0, "chat flush right at 1280: {chat:?}");
        // The dock (body ≥1000 without chat) gives way to the float
        // in the body-minus-chat area (940 < 1000): no overlap.
        assert!(rt.find("details-dock").is_none(), "dock unmounted once chat shrinks the body");
        if let Some((d, _)) = rt.presented("details-float") {
            assert!(
                d[0] + d[2] <= chat[0] + 1.0,
                "details-float must not cover chat: details {d:?} chat {chat:?}"
            );
        }
    }

    fn native_ctrl(c: char) -> rune::KeyEvent {
        let mut ev = rune::KeyEvent::from(rune::Key::Command(c));
        ev.mods.cmd = true;
        ev.mods.ctrl = true;
        ev
    }

    fn ctrl_v(rt: &mut Runtime<State>) {
        rt.key(native_ctrl('v'));
        rt.frame(0.0);
    }

    fn answer_clipboard(rt: &mut Runtime<State>, content: rune::ClipboardContent) {
        let reqs = rt.take_clipboard_read_requests();
        assert_eq!(reqs.len(), 1, "one clipboard read queued");
        assert!(rt.complete_clipboard_read(reqs[0].id, content));
        rt.frame(0.0);
        rt.frame(0.0);
    }

    #[test]
    fn shell_drop_opens_links_invites_and_folders() {
        let mut rt = runtime();
        let point = Some((240., 230.));
        rt.drop_text("https://example.org/watch?v=2", point);
        frames(&mut rt, 3);
        assert!(rt.find("handoff-open-link").is_some());
        tap(&mut rt, "handoff-open-link");
        assert_eq!(rt.state.link_text.text, "https://example.org/watch?v=2");
        let dir = tempfile::tempdir().unwrap();
        rt.drop_files(vec![dir.path().into()], point);
        frames(&mut rt, 3);
        assert!(rt.find("handoff-add-folder").is_some());
        tap(&mut rt, "handoff-add-folder");
        assert_eq!(rt.state.library_source, state::LibrarySource::Files);
        assert!(
            rt.state
                .settings
                .folders
                .contains(&dir.path().display().to_string())
        );
        rt.drop_text("starsync://example.org:9000/?name=Alice", point);
        frames(&mut rt, 3);
        assert!(rt.find("join-offer").is_some());
        assert!(rt.state.handoff.is_none());
    }

    #[test]
    fn shell_drop_queues_native_videos_in_order_but_confirms_text_paths() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("first clip.mkv");
        let b = dir.path().join("second.mp4");
        let other = dir.path().join("notes.txt");
        for path in [&a, &b, &other] {
            std::fs::write(path, b"media").unwrap();
        }
        rt.update(|s, _| s.queue_panel_open = true);
        frames(&mut rt, 2);
        let point = Some((80., 210.));
        rt.drop_files(vec![a.clone(), other, a.clone(), b], point);
        frames(&mut rt, 3);
        let adds: Vec<_> = rec
            .sent()
            .into_iter()
            .filter_map(|m| match m {
                ClientMsg::Queue(q) if q.op == "add" => Some(q.item.unwrap().media.name),
                _ => None,
            })
            .collect();
        assert_eq!(adds, ["first clip.mkv", "second.mp4"]);
        assert!(rt.state.handoff.is_none());
        rt.drop_text(url::Url::from_file_path(&a).unwrap().as_str(), point);
        frames(&mut rt, 3);
        assert!(rt.find("handoff-card").is_some());
        assert_eq!(
            rec.sent()
                .iter()
                .filter(|m| matches!(m, ClientMsg::Queue(q) if q.op == "add"))
                .count(),
            2
        );
    }

    #[test]
    fn shell_drop_queues_link_over_the_panel() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.update(|s, _| s.queue_panel_open = true);
        frames(&mut rt, 2);
        let link = "https://example.org/watch?v=4";
        rt.poll = None; // Inspect the submitted URL before the fake probe answers.
        rt.drop_text(link, Some((700., 150.)));
        frames(&mut rt, 2);
        assert!(rt.state.handoff.is_none());
        assert_eq!(
            rt.state.queue_add_pending.as_ref().map(|p| p.1.as_str()),
            Some(link)
        );
    }

    #[test]
    fn shell_drop_ignores_non_media_and_preserves_the_picture_picker() {
        let mut rt = runtime();
        let point = Some((300., 220.));
        rt.drop_text("neither a file nor a link", point);
        frames(&mut rt, 2);
        assert!(rt.state.handoff.is_none());
        rt.update(|s, _| s.open_picture_picker());
        frames(&mut rt, 2);
        rt.drop_text("https://example.org/watch", point);
        frames(&mut rt, 2);
        assert!(rt.state.handoff.is_none());
    }

    #[test]
    fn ctrl_v_link_shows_handoff_card_and_other_ways_opens_link_page() {
        let mut rt = online_runtime(&RecordingLink::default());
        ctrl_v(&mut rt);
        answer_clipboard(&mut rt, rune::ClipboardContent::new("https://example.org/watch?v=1"));
        assert!(rt.find("handoff-card").is_some(), "handoff card mounted");
        assert!(rt.find("handoff-put-up").is_some());
        assert!(rt.find("handoff-queue").is_some(), "queue offered in a server");
        assert!(rt.find("handoff-play-next").is_some());
        assert!(rt.find("handoff-open-link").is_some());
        // Esc dismisses (Dart popover).
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(rt.find("handoff-card").is_none(), "Esc closes the card");
        // Hosts delivering a modified text event still open the same card.
        let mut ev = rune::KeyEvent::from(rune::Key::Text("v".to_owned()));
        ev.mods.ctrl = true;
        rt.key(ev);
        rt.frame(0.0);
        answer_clipboard(&mut rt, rune::ClipboardContent::new("https://example.org/watch?v=1"));
        tap(&mut rt, "handoff-open-link");
        assert_eq!(rt.state.tab, state::ShellTab::Library);
        assert_eq!(rt.state.library_source, state::LibrarySource::Link);
        assert_eq!(rt.state.link_text.text, "https://example.org/watch?v=1");
    }

    #[test]
    fn ctrl_v_video_file_card_queues_and_adds_folder() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let dir = std::env::temp_dir().join("starsync-parity-handoff");
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mkv");
        std::fs::write(&video, b"fake video bytes").unwrap();
        let content = rune::ClipboardContent::new("").with_files(vec![video.clone()]);
        ctrl_v(&mut rt);
        answer_clipboard(&mut rt, content);
        assert!(rt.find("handoff-card").is_some(), "video handoff card");
        assert!(rt.find("handoff-add-folder").is_some(), "add-its-folder offered");
        // Queue it: a queue-add intent goes out.
        tap(&mut rt, "handoff-queue");
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "add")),
            "queue add sent: {:?}",
            rec.sent()
        );
        assert!(rt.find("handoff-card").is_none(), "card consumed");
        // Paste again: Add its folder lands in Files on that folder.
        let content = rune::ClipboardContent::new("").with_files(vec![video.clone()]);
        ctrl_v(&mut rt);
        answer_clipboard(&mut rt, content);
        tap(&mut rt, "handoff-add-folder");
        assert_eq!(rt.state.library_source, state::LibrarySource::Files);
        assert!(
            rt.state.settings.folders.iter().any(|f| f == &dir.to_string_lossy().into_owned()),
            "folder added: {:?}",
            rt.state.settings.folders
        );
    }

    #[test]
    fn ctrl_v_invite_offers_join_and_field_paste_stays_native() {
        // Invite text → join offer, no handoff card.
        let mut rt = runtime();
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        ctrl_v(&mut rt);
        answer_clipboard(
            &mut rt,
            rune::ClipboardContent::new("starsync://example.org:9000/?name=Bob&pw=hunter2"),
        );
        assert!(rt.state.offer.is_some(), "invite offered");
        assert!(rt.state.handoff.is_none(), "no media handoff card for an invite");
        assert!(rt.find("join-offer").is_some());

        // With a text field focused, Ctrl+V is the field's own
        // paste: no clipboard read is queued by the shell handler.
        let mut rt = library_runtime(fake_library());
        rt.update(|s, tx| tx.focus("library-search", false));
        frames(&mut rt, 2);
        assert_eq!(rt.presented_focus_key(), Some("library-search"));
        let _ = rt.take_clipboard_read_requests();
        ctrl_v(&mut rt);
        frames(&mut rt, 2);
        assert!(rt.take_clipboard_read_requests().is_empty(), "field paste not hijacked");
        assert!(rt.state.handoff.is_none());
    }

    #[test]
    fn ctrl_v_with_queue_panel_open_adds_directly() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.update(|s, _tx| s.queue_panel_open = true);
        rt.frame(0.0);
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("my clip.mkv");
        std::fs::write(&video, b"test").unwrap();
        let content = rune::ClipboardContent::new(video.display().to_string());
        ctrl_v(&mut rt);
        answer_clipboard(&mut rt, content);
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "add")),
            "queue paste added directly: {:?}",
            rec.sent()
        );
        assert!(rt.state.handoff.is_none(), "no card while the queue panel owns paste");
    }

    /// GUIDE shortcut rows not covered elsewhere: Ctrl+, (Settings),
    /// Ctrl+F (search), Backspace/Alt+← (browse back), Esc clears
    /// search before going back, Shift+S (whole-frame screenshot).
    #[test]
    fn command_shortcuts_and_modified_player_keys() {
        let mut rt = online_runtime(&RecordingLink::default());
        let mut command = native_ctrl('1');
        command.mods.ctrl = false;
        rt.key(command);
        rt.frame(0.4);
        assert_eq!(rt.state.settings.shader_preset, starsync_core::ShaderPreset::A);
        let volume = rt.state.volume;
        let fullscreen = rt.state.fullscreen;
        for key in [rune::Key::Down, rune::Key::Text("f".into())] {
            let mut event = rune::KeyEvent::from(key);
            event.mods.alt = true;
            rt.key(event);
            rt.frame(0.4);
        }
        assert_eq!(rt.state.volume, volume);
        assert_eq!(rt.state.fullscreen, fullscreen);
        let mut settings = native_ctrl(',');
        settings.mods.ctrl = false;
        rt.key(settings);
        rt.frame(0.0);
        assert_eq!(rt.state.tab, state::ShellTab::Settings);
    }

    #[test]
    fn native_ctrl_player_shortcuts() {
        use starsync_core::ShaderPreset::*;
        let mut rt = online_runtime(&RecordingLink::default());
        for (digit, preset) in "1234560".chars().zip([A, B, C, Aa, Bb, Ca, Off]) {
            rt.frame(0.4);
            rt.key(native_ctrl(digit));
            rt.frame(0.0);
            assert_eq!(rt.state.settings.shader_preset, preset, "Ctrl+{digit}");
        }
        rt.frame(0.4);
        let before = rt.state.fullscreen;
        rt.key(native_ctrl('f'));
        rt.frame(0.0);
        assert_ne!(rt.state.fullscreen, before);
    }

    #[test]
    fn shortcut_rows_ctrl_comma_ctrl_f_backspace_altleft_esc_clears() {
        // Ctrl+, opens Settings (last page); from the player it
        // shrinks to mini first.
        let mut rt = online_runtime(&RecordingLink::default());
        rt.key(native_ctrl(','));
        rt.frame(0.0);
        assert_eq!(rt.state.tab, state::ShellTab::Settings, "Ctrl+, opens Settings");

        // Library: Ctrl+F focuses search; Esc clears it (field
        // focused) before any back navigation.
        let mut rt = library_runtime(fake_library());
        rt.key(native_ctrl('f'));
        rt.frame(0.0);
        assert_eq!(rt.presented_focus_key(), Some("library-search"), "Ctrl+F focuses search");
        rt.update(|s, _tx| {
            s.library_search = rune::TextEdit::new("star");
            s.submit_library_search();
        });
        frames(&mut rt, 3);
        assert!(rt.state.library_search_term.is_some());
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(rt.state.library_search_term.is_none(), "Esc clears the search first");
        assert_eq!(rt.state.browse_stack.len(), 1, "Esc did not also pop a page");

        // Backspace and Alt+Left go back a browse page.
        tap(&mut rt, "library-view1");
        assert_eq!(rt.state.browse_stack.len(), 2);
        rt.key(rune::KeyEvent::from(rune::Key::Backspace));
        frames(&mut rt, 2);
        assert_eq!(rt.state.browse_stack.len(), 1, "Backspace goes back");
        tap(&mut rt, "library-view1");
        assert_eq!(rt.state.browse_stack.len(), 2);
        let mut alt_left = rune::KeyEvent::from(rune::Key::Left);
        alt_left.mods.alt = true;
        rt.key(alt_left);
        frames(&mut rt, 2);
        assert_eq!(rt.state.browse_stack.len(), 1, "Alt+Left goes back");

        // PgUp/PgDn step chapters (Dart: PgUp = next, PgDn = previous).
        let mut rt = session_runtime();
        rt.state.duration = 1400.0;
        rt.state.position = 60.0;
        rt.state.chapters = vec![
            mpv_session::Chapter { title: "OP".to_owned(), time: 0.0 },
            mpv_session::Chapter { title: "Main".to_owned(), time: 120.0 },
            mpv_session::Chapter { title: "ED".to_owned(), time: 1300.0 },
        ];
        rt.key(rune::KeyEvent::from(rune::Key::PageUp));
        rt.frame(0.0);
        assert_eq!(rt.state.position, 120.0, "PgUp goes to the next chapter");
        rt.frame(0.36); // Dart 350 ms player-key debounce
        rt.key(rune::KeyEvent::from(rune::Key::PageDown));
        rt.frame(0.0);
        assert_eq!(rt.state.position, 0.0, "PgDn goes to the previous chapter");

        // Shift+S: whole-frame screenshot (no session here: the
        // honest no-picture answer, and never a panic).
        let mut rt = session_runtime();
        let mut shift_s = rune::KeyEvent::from(rune::Key::Text("S".to_owned()));
        shift_s.mods.shift = true;
        rt.key(shift_s);
        rt.frame(0.0);
        assert!(rt.state.shot.is_none(), "Shift+S does not open the area overlay");
    }

    #[test]
    fn strip_chat_button_toggles_the_panel() {
        let mut rt = online_runtime(&RecordingLink::default());
        assert!(rt.find("strip-chat").is_some(), "strip chat button mounted");
        tap(&mut rt, "strip-chat");
        assert!(rt.state.chat_open);
        assert!(rt.find("chat-panel").is_some());
    }

    #[test]
    fn chat_virtual_rows_follow_the_tail_and_remount_old_lines() {
        use starsync_core::{ChatNotice, ServerMsg};
        let mut rt = online_runtime(&RecordingLink::default());
        let mut sink = sync::coordinator::FakePlayer::default();
        let coord = &mut rt.state.sync.as_mut().unwrap().coord;
        for i in 0..105 {
            coord.on_server_msg(&ServerMsg::Chat(ChatNotice {
                text: format!("message {i} {}", "wrapped text ".repeat(i % 7)),
                from: "Bob".to_owned(),
                from_id: "m2".to_owned(),
                ..Default::default()
            }), 1_700_000_000_000 + i as i64, &mut sink);
        }
        tap(&mut rt, "strip-chat");
        frames(&mut rt, 10);
        assert!(rt.find("feed-text-99").is_some());
        assert!(rt.find("feed-text-0").is_none());
        rt.update(|_, tx| tx.scroll_to_instant("chat-list", 0.0, 0.0));
        frames(&mut rt, 6);
        assert!(rt.find("feed-text-0").is_some());
        assert!(rt.find("feed-text-99").is_none());
        tap(&mut rt, "feed-avatar-0");
        assert_eq!(rt.state.person_chat_row, Some(0));
    }

    #[test]
    fn chat_panel_merges_activity_behind_the_toggle_at_340() {
        use starsync_core::{ChatNotice, FeedMessage, ServerMsg};
        let mut rt = online_runtime(&RecordingLink::default());
        // Empty state first (Dart: "No messages yet" with activity off).
        tap(&mut rt, "strip-chat");
        assert!(rt.find("chat-empty").is_some(), "empty state mounted");
        let rect = element_rect(&rt, "chat-panel").expect("panel rect");
        assert!((rect[2] - 340.0).abs() < 1.0, "panel is ChatPanel.width 340: {rect:?}");

        // Feed + chat + feed, merged in arrival order.
        let mut sink = sync::coordinator::FakePlayer::default();
        let coord = &mut rt.state.sync.as_mut().unwrap().coord;
        let feed = |seq: i64, action: &str| {
            ServerMsg::Feed(FeedMessage {
                seq,
                actor: "Bob".to_owned(),
                actor_id: Some("m2".to_owned()),
                action: action.to_owned(),
                ..FeedMessage::default()
            })
        };
        coord.on_server_msg(&feed(1, "join"), 1_700_000_000_000, &mut sink);
        coord.on_server_msg(
            &ServerMsg::Chat(ChatNotice {
                text: "hello room".to_owned(),
                from: "Bob".to_owned(),
                from_id: "m2".to_owned(),
                ..ChatNotice::default()
            }),
            1_700_000_060_000,
            &mut sink,
        );
        coord.on_server_msg(&feed(3, "pause"), 1_700_000_120_000, &mut sink);
        frames(&mut rt, 6);
        // The injection bypassed the link, so poll saw no change and
        // the Runtime kept the old tree; close+reopen forces a rebuild
        // (in the app these frames arrive through the link's drain).
        tap(&mut rt, "strip-chat");
        tap(&mut rt, "strip-chat");

        // Activity off (default): only the chat row shows, as line 0.
        assert!(!rt.state.show_activity, "activity defaults off");
        assert_eq!(rt.state.sync.as_ref().unwrap().coord.feed_log().len(), 3, "merged log holds all three");
        assert!(rt.find("chat-panel").is_some(), "panel still open");
        let feed_keys: Vec<String> = rt.elements().iter().filter_map(|e| e.key.clone()).filter(|k| k.contains("feed") || k.contains("chat")).collect();
        assert!(rt.find("feed-text-0").is_some(), "chat row mounted; keys: {feed_keys:?}");
        assert!(rt.find("feed-avatar-0").is_some(), "chat avatar mounted");
        assert!(rt.find("feed-icon-0").is_none(), "no activity rows while off");

        tap(&mut rt, "feed-avatar-0");
        frames(&mut rt, 3);
        assert_eq!(rt.state.person_chat_row, Some(0));
        assert!(rt.find("person-card").is_some());
        rt.key(rune::Key::Escape.into());
        frames(&mut rt, 3);
        assert!(rt.state.selected_member.is_none() && rt.state.chat_open);

        // Toggle on: join/chat/pause interleave in arrival order.
        tap(&mut rt, "chat-activity");
        assert!(rt.state.show_activity);
        assert!(rt.find("feed-icon-0").is_some(), "join activity row first");
        assert!(rt.find("feed-avatar-1").is_some(), "chat row second");
        assert!(rt.find("feed-icon-2").is_some(), "pause activity row third");
        assert!(rt.find("chat-empty").is_none());
    }

    #[test]
    fn window_corners_square_when_maximized() {
        // runebooru pattern (tests.rs window_corners_fold_per_corner):
        // shell root radii [0;4] maximized/fullscreen/tiled vs the
        // 12 pt rounded corners otherwise (view::window_corners;
        // upstream #7948 replaces it after a future pin bump).
        fn root_radii(rt: &mut Runtime<State>) -> [f32; 4] {
            let snap = rt.frame_snapshot(1.0 / 60.0);
            for cmd in &snap.snapshot.commands {
                if let rune::PaintCommand::Fill { key, shape, .. } = cmd
                    && key.as_deref() == Some("shell")
                {
                    return shape.radii;
                }
            }
            panic!("shell root fill not painted");
        }
        fn settle(rt: &mut Runtime<State>, frames: usize) {
            for _ in 0..frames {
                rt.frame(1.0 / 60.0);
            }
        }
        let mut rt = runtime();
        settle(&mut rt, 3);
        assert_eq!(root_radii(&mut rt), [12.0; 4], "windowed");
        rt.set_maximized(true);
        settle(&mut rt, 90);
        assert_eq!(root_radii(&mut rt), [0.0; 4], "maximized");
        rt.set_maximized(false);
        settle(&mut rt, 90);
        assert_eq!(root_radii(&mut rt), [12.0; 4], "restored");
        // Left edge only: the two left corners square (radii are
        // [top_left, top_right, bottom_right, bottom_left]).
        rt.set_window_manager_state(
            rune::WindowManagerState::default()
                .with_tiled_edges(Some(rune::TiledEdges::new(false, false, false, true))),
        );
        settle(&mut rt, 90);
        assert_eq!(root_radii(&mut rt), [0.0, 12.0, 12.0, 0.0], "left tiled");
        rt.set_window_manager_state(rune::WindowManagerState::default());
        settle(&mut rt, 90);
        assert_eq!(root_radii(&mut rt), [12.0; 4], "tiled state cleared");
        rt.set_full_screen(true);
        settle(&mut rt, 90);
        assert_eq!(root_radii(&mut rt), [0.0; 4], "fullscreen");
    }

    #[test]
    fn typing_in_join_fields_updates_state() {
        let mut rt = runtime();
        tap(&mut rt, "strip-join");
        frames(&mut rt, 60);
        rt.update(|s, _| s.join_error = Some("retry".into()));
        tap(&mut rt, "join-address");
        rt.key(rune::KeyEvent::from(rune::Key::Left));
        rt.frame(0.0);
        assert_eq!(rt.state.join_error.as_deref(), Some("retry"));
        rt.key(rune::KeyEvent::from(rune::Key::Text("a".into())));
        rt.frame(0.0);
        assert!(rt.state.join_error.is_none());
        tap(&mut rt, "join-password");
        for ch in "pw".chars() {
            rt.key(rune::KeyEvent::from(rune::Key::Text(ch.to_string())));
            rt.frame(0.0);
        }
        assert_eq!(rt.state.join_password.text, "pw");
    }

    #[test]
    fn connect_press_dials_and_refusal_offers_retry() {
        // Via the join popover now (the home form retired): the same
        // dial/record/refusal contract, in-card keys.
        let rec = RecordingLink::default();
        let mut state = State::default();
        state.join_address = rune::TextEdit::new("127.0.0.1");
        state.join_port = rune::TextEdit::new("18083");
        state.join_password = rune::TextEdit::new("probe-pw");
        state.home_name = rune::TextEdit::new("Rune");
        state.inject_link = Some(Box::new(rec.clone()));
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "strip-join");
        frames(&mut rt, 60);
        tap(&mut rt, "join-submit");
        let connects = rec.connects();
        assert_eq!(connects.len(), 1, "hello dialled once: {connects:?}");
        assert_eq!(connects[0].0, "127.0.0.1");
        assert_eq!(connects[0].1, 18083);
        assert!(rt.find("join-cancel").is_some(), "cancel while connecting");

        rec.push(sync::link::LinkEvent::Refused {
            code: String::new(),
            message: "host offline — check address and port".to_owned(),
        });
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            rt.state.connect_status_text().contains("refused"),
            "status: {}",
            rt.state.connect_status_text()
        );
        assert!(!rt.state.connect_status_text().contains("probe-pw"), "password never in status");
        assert!(rt.find("join-retry").is_some(), "retry mounted after refusal");
        assert!(rt.find("join-error").is_some(), "error box in the card");
        assert_eq!(rt.state.settings.address, "127.0.0.1:18083", "last-used recorded");
    }

    #[test]
    fn startup_plan_env_autojoins_and_link_offers() {
        let link_arg = vec!["starsync://example.org:9000/?name=Bob%27s&pw=hunter2".to_owned()];
        let plan = startup_plan(&link_arg, None, None, None, None);
        assert!(plan.auto_join.is_none());
        let offer = plan.offer.expect("link becomes an offer");
        assert_eq!(offer.address(), "example.org:9000");

        let plan = startup_plan(&link_arg, Some("192.168.1.5:8080"), Some("envpw"), None, None);
        assert!(plan.offer.is_none(), "env wins over the offer");
        let auto = plan.auto_join.expect("env auto-join");
        assert_eq!(auto.host, "192.168.1.5");
        assert_eq!(auto.secret, "envpw");
        assert_eq!(auto.name, "Rune");
    }

    #[test]
    fn startup_plan_open_link_is_not_a_clip_or_invite() {
        let args = vec![
            "starsync://open?url=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1xx411c7mD".to_owned()
        ];
        let plan = startup_plan(&args, None, None, None, None);
        assert_eq!(plan.clip, None, "open links never take the clip path");
        assert_eq!(plan.offer, None, "host `open` is not an invite");
        assert_eq!(
            plan.open_link.as_deref(),
            Some("https://www.bilibili.com/video/BV1xx411c7mD")
        );
        // An invalid open link is ignored entirely (focus-only start).
        let bad = vec!["starsync://open?url=https%3A%2F%2Fexample.com%2Fwatch".to_owned()];
        let plan = startup_plan(&bad, None, None, None, None);
        assert_eq!(plan.open_link, None);
        assert_eq!(plan.clip, None);
        assert_eq!(plan.offer, None, "invalid open lines are not invites");
    }

    #[test]
    fn invite_offer_mounts_and_join_prefills_and_connects() {
        let rec = RecordingLink::default();
        let mut state = State::default();
        let link = InviteLink::parse("starsync://example.org:9000/?name=Bob%27s+server&pw=hunter2")
            .expect("link parses");
        state.settings.name = "Rune".to_owned();
        state.offer_invite(link);
        state.inject_link = Some(Box::new(rec.clone()));
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(state, view::view, (960.0, 600.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        assert!(rt.find("join-offer").is_some(), "offer card mounted");
        tap(&mut rt, "join-offer-join");
        assert_eq!(rt.state.home_address.text, "example.org:9000");
        assert_eq!(rt.state.home_password.text, "hunter2");
        assert_eq!(rec.connects().len(), 1, "join dials");
        assert!(rt.state.offer.is_none(), "offer consumed");
        // Joining remembered the fingerprint (either source, Dart accept).
        assert!(rt.state.settings.seen_invites.len() == 1, "accept remembers the invite");
    }

    #[test]
    fn clipboard_offer_suppression_matrix() {
        let link_text = "join: starsync://example.org:9000/?name=Bob";
        // Embedded in text: offered once, with clipboard source.
        let mut s = State::default();
        assert!(s.offer_from_clipboard_text(link_text));
        assert_eq!(s.offer_source, Some(state::OfferSource::Clipboard));
        // Same text again: hash-deduped, no re-parse (offer stands).
        assert!(!s.offer_from_clipboard_text(link_text));
        // Dismiss remembers the fingerprint...
        s.dismiss_offer();
        assert_eq!(s.settings.seen_invites.len(), 1);
        // ...so the same link in different text is not offered again.
        assert!(!s.offer_from_clipboard_text("other words starsync://example.org:9000/?name=Bob tail"));
        assert!(s.offer.is_none());

        // Plain 1.3.x invite text offers too.
        let mut s = State::default();
        assert!(s.offer_from_clipboard_text("Join me on Starsync: 192.168.1.20:8080"));
        assert_eq!(s.offer.as_ref().map(|l| l.address()), Some("192.168.1.20:8080".to_owned()));

        // Self-copied text is never offered back.
        let mut s = State::default();
        let uri = "starsync://example.org:9000/?name=Bob";
        s.note_clipboard_copied(uri);
        assert!(!s.offer_from_clipboard_text(uri));
        assert!(s.offer.is_none());

        // Our own server (its loopback port) is suppressed; another
        // loopback port is not.
        let mut s = State::default();
        s.your_server.port = Some(8080);
        assert!(!s.offer_from_clipboard_text("starsync://127.0.0.1:8080"));
        assert!(!s.offer_from_clipboard_text("starsync://localhost:8080"));
        assert!(s.offer_from_clipboard_text("starsync://127.0.0.1:9000"));
        // Not running/no port: a loopback address at 8080 is someone else.
        let mut s = State::default();
        assert!(s.offer_from_clipboard_text("starsync://127.0.0.1:8080"));

        // A clicked-link offer dismissed does NOT remember: the
        // same link may still arrive via the clipboard later.
        let mut s = State::default();
        let link = InviteLink::parse("starsync://example.org:9000").unwrap();
        assert!(s.try_offer(link.clone(), state::OfferSource::Link));
        s.dismiss_offer();
        assert!(s.settings.seen_invites.is_empty());
        assert!(s.offer_from_clipboard_text("copy: starsync://example.org:9000"));

        // An open link in the clipboard is not an invite for host "open".
        let mut s = State::default();
        assert!(!s.offer_from_clipboard_text(
            "starsync://open?url=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1xx411c7mD"
        ));
        assert!(s.offer.is_none());
    }

    #[test]
    fn clipboard_offer_suppressed_for_current_server() {
        let rec = RecordingLink::default();
        let mut s = State::default();
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        s.begin_connect_with(
            ConnectParams {
                host: "example.org".to_owned(),
                port: 9000,
                secret: String::new(),
                name: "Rune".to_owned(),
            },
            Box::new(rec),
            waker,
        );
        // The server we are in: suppressed (case-insensitive host).
        assert!(!s.offer_from_clipboard_text("starsync://EXAMPLE.org:9000"));
        assert!(s.offer.is_none());
        // A different server on the same host is offered.
        assert!(s.offer_from_clipboard_text("starsync://example.org:9001"));
    }

    #[test]
    fn clipboard_checks_disabled_never_read() {
        // Headless tooling disables the checks in setup (its host
        // never answers reads, which hung --snap runs vs main).
        let mut rt = runtime();
        rt.poll = Some(poll);
        rt.frame(0.0);
        rt.state.clip_checks_enabled = false;
        rt.state.on_focus_clock(true, 1.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.take_clipboard_read_requests().is_empty());
        assert!(rt.state.offer.is_none());
    }

    #[test]
    fn clipboard_offer_check_runs_on_focus_through_runtime() {
        let mut rt = runtime();
        rt.poll = Some(poll);
        rt.frame(0.0);
        // Focus gain queues the check; poll starts the read.
        rt.state.on_focus_clock(true, 1.0);
        rt.frame(1.0 / 60.0);
        let reqs = rt.take_clipboard_read_requests();
        assert_eq!(reqs.len(), 1, "one clipboard read queued");
        assert_eq!(reqs[0].kind, rune::ClipboardReadKind::Content);
        assert!(rt.complete_clipboard_read(
            reqs[0].id,
            rune::ClipboardContent::new("hi starsync://example.org:9000/?name=Bob"),
        ));
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.offer.as_ref().is_some_and(|l| l.host == "example.org"),
            "clipboard invite offered: {:?}",
            rt.state.offer
        );
        assert_eq!(rt.state.offer_source, Some(state::OfferSource::Clipboard));
        assert!(!rt.state.clip_read_inflight);
        // A second focus with the same clipboard text does not
        // re-offer (hash dedup)...
        rt.state.on_focus_clock(true, 2.0);
        rt.frame(1.0 / 60.0);
        let reqs = rt.take_clipboard_read_requests();
        assert_eq!(reqs.len(), 1, "focus re-reads the clipboard");
        assert!(rt.complete_clipboard_read(
            reqs[0].id,
            rune::ClipboardContent::new("hi starsync://example.org:9000/?name=Bob"),
        ));
        rt.frame(1.0 / 60.0);
        // ...and the offer is still the same single card.
        assert!(rt.find("join-offer").is_some());
    }

    #[test]
    fn join_popover_opens_prefills_and_closes_on_scrim() {
        let mut rt = runtime();
        assert!(rt.find("join-popover").is_none(), "closed at start");
        tap(&mut rt, "strip-join");
        for key in ["join-popover", "join-address", "join-port", "join-password", "join-submit", "join-footer"] {
            assert!(rt.find(key).is_some(), "{key} mounted in the popover");
        }
        assert!(rt.state.join_open);
        tap(&mut rt, "join-scrim");
        assert!(!rt.state.join_open, "scrim press closes");
        assert!(rt.find("join-popover").is_none());
    }

    #[test]
    fn join_address_splits_host_port_and_invite_live() {
        let mut s = State::default();
        s.join_address = rune::TextEdit::new("example.org:9000");
        s.on_join_address_edited();
        assert_eq!(s.join_address.text, "example.org");
        assert_eq!(s.join_port.text, "9000");

        s.join_address = rune::TextEdit::new("starsync://vps.example.com:8080/?name=Bob%27s&pw=hunter2");
        s.on_join_address_edited();
        assert_eq!(s.join_address.text, "vps.example.com");
        assert_eq!(s.join_port.text, "8080");
        assert_eq!(s.join_password.text, "hunter2", "invite password fills the field");

        // Typing the same through the Runtime field splits too.
        let mut rt = runtime();
        tap(&mut rt, "strip-join");
        frames(&mut rt, 60);
        tap(&mut rt, "join-address");
        for ch in "h:1".chars() {
            rt.key(rune::KeyEvent::from(rune::Key::Text(ch.to_string())));
            rt.frame(0.0);
        }
        assert_eq!(rt.state.join_address.text, "h");
        assert_eq!(rt.state.join_port.text, "1", "port split out while typing");
    }

    #[test]
    fn join_popover_dials_and_refusal_shows_in_card() {
        let rec = RecordingLink::default();
        let mut state = State::default();
        state.join_address = rune::TextEdit::new("127.0.0.1");
        state.join_port = rune::TextEdit::new("18083");
        state.join_password = rune::TextEdit::new("probe-pw");
        state.inject_link = Some(Box::new(rec.clone()));
        state.settings.name = "Rune".to_owned();
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "strip-join");
        frames(&mut rt, 60);
        tap(&mut rt, "join-submit");
        let connects = rec.connects();
        assert_eq!(connects.len(), 1, "popover dialled once: {connects:?}");
        assert_eq!((connects[0].0.as_str(), connects[0].1), ("127.0.0.1", 18083));
        assert!(rt.find("join-cancel").is_some(), "busy: Connecting… + Cancel");

        rec.push(sync::link::LinkEvent::Refused {
            code: String::new(),
            message: "host offline — check address and port".to_owned(),
        });
        frames(&mut rt, 4);
        assert!(rt.find("join-error").is_some(), "refusal lands in the card");
        assert!(rt.find("join-retry").is_some(), "retry offered in the card");
        assert!(rt.state.join_open, "popover stays up on refusal");
        assert_eq!(rt.state.settings.recents.first().map(|r| r.address.as_str()), Some("127.0.0.1:18083"));
    }

    #[test]
    fn first_join_without_name_prompts_then_dials_with_it() {
        // No stored name, no env name: Join stops at the prompt.
        let rec = RecordingLink::default();
        let mut state = State::default();
        state.env_name = None;
        state.settings.name = String::new();
        state.home_name = rune::TextEdit::new("");
        state.join_address = rune::TextEdit::new("127.0.0.1");
        state.join_port = rune::TextEdit::new("18083");
        state.join_password = rune::TextEdit::new("pw");
        state.inject_link = Some(Box::new(rec.clone()));
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "strip-join");
        frames(&mut rt, 30);
        tap(&mut rt, "join-submit");
        frames(&mut rt, 3);
        assert!(rt.find("name-card").is_some(), "name prompt mounted");
        assert!(rt.find("name-card-name").is_some(), "name field mounted");
        assert!(rec.connects().is_empty(), "dial blocked until a name is given");
        // Empty name: OK does nothing (Dart disables it).
        rt.update(|s, _tx| {
            s.name_prompt_text = rune::TextEdit::new("");
        });
        tap(&mut rt, "name-card-ok");
        frames(&mut rt, 3);
        assert!(rt.find("name-card").is_some(), "empty OK keeps the prompt");
        assert!(rec.connects().is_empty(), "still not dialled");
        // Enter a name: OK saves it and the join dials with it.
        rt.update(|s, _tx| {
            s.name_prompt_text = rune::TextEdit::new("Ada");
        });
        tap(&mut rt, "name-card-ok");
        frames(&mut rt, 4);
        assert!(rt.find("name-card").is_none(), "prompt closes on OK");
        assert_eq!(rt.state.settings.name, "Ada", "name persisted to the profile");
        let connects = rec.connects();
        assert_eq!(connects.len(), 1, "dial went ahead after OK");
        match &connects[0].2 {
            starsync_core::ClientMsg::Hello(hello) => {
                assert_eq!(hello.user.name, "Ada", "hello carries the prompted name");
            }
            other => panic!("expected hello, got {other:?}"),
        }

        // STARSYNC_NAME wins: with an env name there is no prompt.
        let rec2 = RecordingLink::default();
        let mut state2 = State::default();
        state2.env_name = Some("EnvName".to_owned());
        state2.settings.name = String::new();
        state2.home_name = rune::TextEdit::new("");
        state2.join_address = rune::TextEdit::new("127.0.0.1");
        state2.join_port = rune::TextEdit::new("18084");
        state2.join_password = rune::TextEdit::new("");
        state2.inject_link = Some(Box::new(rec2.clone()));
        let mut rt2 = Runtime::new(state2, view::view, (1280.0, 720.0), Env { system_dark: true, scale: 2.0 });
        rt2.poll = Some(poll);
        rt2.frame(0.0);
        tap(&mut rt2, "strip-join");
        frames(&mut rt2, 30);
        tap(&mut rt2, "join-submit");
        frames(&mut rt2, 3);
        assert!(rt2.find("name-card").is_none(), "env name skips the prompt");
        assert_eq!(rec2.connects().len(), 1, "env-named join dials straight away");
    }

    #[test]
    fn recents_render_health_states_and_forget() {
        use state::health::RecentHealth;
        let mut state = State::default();
        state.settings.recents = vec![
            state::settings::Recent { name: "Bob".to_owned(), address: "example.org:9000".to_owned(), password: "pw".to_owned() },
            state::settings::Recent { name: String::new(), address: "offline.example:8080".to_owned(), password: String::new() },
        ];
        state.health_fake = Some(state::health::fake_health(&[(
            "example.org:9000",
            Ok(starsync_core::Health { ok: true, name: "Bob's server".to_owned(), version: "1.2.0".to_owned(), viewers: 2, ..Default::default() }),
        )]));
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "strip-join");
        frames(&mut rt, 60);
        assert!(rt.find("recent-0").is_some() && rt.find("recent-1").is_some(), "recent rows mounted");
        match rt.state.health_for("example.org", 9000) {
            RecentHealth::Online { name, viewers, .. } => {
                assert_eq!(name, "Bob's server", "health name wins the title");
                assert_eq!(viewers, 2);
            }
            other => panic!("expected Online, got {other:?}"),
        }
        assert_eq!(rt.state.health_for("offline.example", 8080), RecentHealth::Offline);
        // No fake, no prober: Checking is the pre-answer state.
        assert_eq!(rt.state.health_for("never.example", 1), RecentHealth::Checking);
        tap(&mut rt, "recent-forget-0");
        assert_eq!(rt.state.settings.recents.len(), 1, "forget drops the recent");
        assert_eq!(rt.state.settings.recents[0].address, "offline.example:8080");
    }

    #[test]
    fn invite_button_is_hidden_in_a_friends_server() {
        let mut rt = online_runtime(&RecordingLink::default());
        assert!(rt.find("strip-invite").is_none(), "Invite is own-server only");
        assert!(rt.find("strip-leave").is_some(), "Leave on a friend's server");
    }

    #[test]
    fn invite_button_alone_is_disabled_until_own_server_and_copies_shared_link() {
        // No own server yet: Invite stays mounted but disabled.
        let mut rt = runtime();
        tap(&mut rt, "strip-invite");
        assert!(!rt.state.join_open, "Invite never opens Join");
        assert!(rt.state.last_invite_uri.is_none(), "disabled: nothing copied");

        // Shared own server: Invite copies the invite link and toasts.
        let mut rt = runtime();
        rt.update(|s, _tx| {
            s.place = state::Place::Home;
            s.your_server.port = Some(18090);
            s.your_server.secret = "pw".to_owned();
            s.your_server.name = "Bob's server".to_owned();
            s.your_server.shared = Some(crate::your_server::Invite {
                host: "203.0.113.7".to_owned(),
                port: 8080,
                name: "Bob's server".to_owned(),
                password: true,
                version: sync::APP_VERSION.to_owned(),
                fp: None,
            });
        });
        rt.frame(0.0);
        tap(&mut rt, "strip-invite");
        let uri = rt.state.last_invite_uri.clone().expect("invite link built");
        assert_eq!(uri, "starsync://203.0.113.7:8080/?name=Bob%27s+server&pw=pw");
        frames(&mut rt, 2);
        let write = rt.take_copy_request().expect("copy queues a clipboard write");
        let payload = write.content().text().to_owned();
        assert_eq!(payload, uri, "the queued copy carries the invite link");
        let id = write.id().expect("completion id");
        assert!(rt.complete_copy(id, Ok(())));
        frames(&mut rt, 2);
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Invite link copied"),
            "toast after the copy settles"
        );
    }

    #[test]
    fn your_invite_shared_card_lists_addresses_picks_and_copies_own_link() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.update(|s, _tx| {
            s.place = state::Place::Home;
            s.your_server.port = Some(18090);
            s.your_server.secret = "pw".to_owned();
            s.your_server.name = "Bob's server".to_owned();
            s.your_server.shared = Some(crate::your_server::Invite {
                host: "203.0.113.7".to_owned(),
                port: 8080,
                name: "Bob's server".to_owned(),
                password: true,
                version: sync::APP_VERSION.to_owned(),
                fp: None,
            });
            s.your_server.reach = Some(crate::your_server::InviteReach::new(
                Some("203.0.113.7".to_owned()),
                vec!["192.168.1.20".to_owned(), "100.64.1.2".to_owned()],
                false,
            ));
            s.your_server.invite_pick = None;
            s.your_server.invite_others_open = false;
            s.your_server.busy = false;
            s.members_open = true;
        });
        frames(&mut rt, 3);
        for key in ["members-card", "your-invite", "copy-invite", "stop-sharing", "invite-other-addresses"] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        assert!(rt.find("invite-note").is_some(), "forwarding hint for the public address");
        assert!(
            rt.elements().iter().any(|e| e
                .text
                .as_deref()
                .is_some_and(|t| t.contains("need port 8080 forwarded to this computer"))),
            "forwarding note wording"
        );
        // Other addresses expands and lists each with its kind.
        tap(&mut rt, "invite-other-addresses");
        assert!(rt.state.your_server.invite_others_open);
        for host in ["203.0.113.7", "192.168.1.20", "100.64.1.2"] {
            assert!(rt.find(&format!("invite-address-{host}")).is_some(), "{host} row mounted");
        }
        let labels: Vec<String> = rt
            .elements()
            .into_iter()
            .filter_map(|e| e.text)
            .collect();
        assert!(labels.iter().any(|t| t == "Internet"));
        assert!(labels.iter().any(|t| t == "Home network"));
        assert!(labels.iter().any(|t| t == "VPN"));
        // Pick the home-network address: picked changes, forwarding hint goes.
        tap(&mut rt, "invite-address-192.168.1.20");
        assert_eq!(rt.state.your_server.invite_pick.as_deref(), Some("192.168.1.20"));
        assert!(rt.find("invite-note").is_none(), "no hint for a local address");
        // Copy invite link uses the picked address with the share secret.
        tap(&mut rt, "copy-invite");
        let uri = rt.state.last_invite_uri.clone().expect("invite link copied");
        assert_eq!(uri, "starsync://192.168.1.20:8080/?name=Bob%27s+server&pw=pw");
        let write = rt.take_copy_request().expect("copy queued");
        assert_eq!(write.content().text(), uri);
        let id = write.id().expect("completion id");
        assert!(rt.complete_copy(id, Ok(())));
        frames(&mut rt, 2);
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Invite link copied")
        );
        // Looking up the internet address shows the progress line, no note.
        rt.update(|s, _tx| {
            s.your_server.reach = Some(crate::your_server::InviteReach::new(
                None,
                vec!["192.168.1.20".to_owned()],
                true,
            ));
            s.your_server.invite_pick = None;
        });
        frames(&mut rt, 2);
        assert!(rt.find("invite-looking").is_some(), "looking line mounted");
        assert!(rt.find("invite-note").is_none(), "no note while looking");
        // Stop sharing clears the shared state (no runner: local clear path);
        // the card falls back to its not-shared Invite prompt.
        tap(&mut rt, "stop-sharing");
        assert!(rt.state.your_server.shared.is_none());
        assert!(rt.state.your_server.shared.is_none());
        frames(&mut rt, 2);
        assert!(rt.find("your-invite").is_some());
        assert!(rt.find("stop-sharing").is_none());
        assert!(rt.find("copy-invite").is_some(), "not-shared Invite button");
        assert!(
            rt.elements().iter().any(|e| e
                .text
                .as_deref()
                .is_some_and(|t| t.contains("Only you can reach it. Invite opens it to friends"))),
            "not-shared wording"
        );
    }

    fn jf_item(id: &str, name: &str, item_type: &str) -> starsync_core::JellyfinItem {
        let mut item = starsync_core::JellyfinItem::default();
        item.id = id.to_owned();
        item.name = name.to_owned();
        item.item_type = item_type.to_owned();
        item
    }

    fn library_runtime(fake: state::LibraryFake) -> Runtime<State> {
        let mut state = State::default();
        state.library_fake = Some(std::sync::Arc::new(fake));
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
        rt
    }

    fn seeded_library_runtime(state: State, w: f32, h: f32) -> Runtime<State> {
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(state, view::view, (w, h), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        frames(&mut rt, 6);
        rt
    }

    fn key_rect(rt: &Runtime<State>, key: &str) -> [f32; 4] {
        element_rect(rt, key).unwrap_or_else(|| panic!("{key} mounted"))
    }

    fn assert_inside(inner: [f32; 4], outer: [f32; 4], what: &str) {
        assert!(
            inner[0] >= outer[0] - 0.6
                && inner[1] >= outer[1] - 0.6
                && inner[0] + inner[2] <= outer[0] + outer[2] + 0.6
                && inner[1] + inner[3] <= outer[1] + outer[3] + 0.6,
            "{what}: {inner:?} inside {outer:?}"
        );
    }

    #[test]
    fn library_floating_bar_is_frosted_and_inset_clears_content() {
        let mut fake = fake_library();
        // A second Latest row gives the page scroll headroom to push cards
        // beneath the (now shorter) single-row bar.
        fake.home.latest.push((
            "view2".to_owned(),
            "More".to_owned(),
            vec![jf_item("movie2", "Second Film", "Movie")],
        ));
        let mut rt = library_runtime(fake);
        let screen = key_rect(&rt, "library-screen");
        let bar = key_rect(&rt, "library-floating-bar");
        assert_eq!(screen, [0.0, 60.0, 1280.0, 660.0]);
        assert!((bar[0] - 90.0).abs() <= 0.5, "bar capped at 1100 and centred at 1280: {bar:?}");
        assert!((bar[1] - 72.0).abs() <= 0.5, "bar top margin 12 below the strip: {bar:?}");
        assert!((bar[2] - 1100.0).abs() <= 0.5, "bar capped to the capsule width: {bar:?}");
        assert!((bar[3] - 56.0).abs() <= 0.5, "single-row Jellyfin glass bar: {bar:?}");
        let info = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("library-floating-bar"))
            .expect("bar element");
        assert_eq!(info.backdrop_blur, 16.0, "frosted glass sigma 16");
        let alpha = info.effective_fill.unwrap_or(info.fill).a;
        assert!((alpha - 0.80).abs() < 1e-3, "glass fill alpha ~0.80: {alpha}");
        assert!((info.radius - 20.0).abs() < 0.5, "rounded glass: radius {}", info.radius);
        for key in [
            "library-header", "library-source", "library-header-chips",
            "library-browser-header", "library-server", "library-search", "library-refresh",
        ] {
            assert_inside(key_rect(&rt, key), bar, key);
        }
        let search = key_rect(&rt, "library-search");
        assert!(search[2] <= 300.0, "wide search is capped, not a giant empty bar: {search:?}");
        assert!(search[2] >= 180.0, "wide search stays usable: {search:?}");
        // First content row starts clear below the bar at rest.
        let first_title = key_rect(&rt, "row-continue-title");
        let bar_bottom = bar[1] + bar[3];
        assert!(
            first_title[1] >= bar_bottom + 8.0,
            "Continue title clear of the floating bar: title {first_title:?} bar bottom {bar_bottom}"
        );
        let first_card = key_rect(&rt, "jf-card-ep9");
        assert!(
            first_card[1] >= bar_bottom + 8.0,
            "first card clear of the floating bar: card {first_card:?} bar bottom {bar_bottom}"
        );
        let continue_wrap = key_rect(&rt, "row-continue-cards-wrap");
        let latest_head = key_rect(&rt, "row-latest-view1-head");
        let latest_wrap = key_rect(&rt, "row-latest-view1-cards-wrap");
        assert!(continue_wrap[1] + continue_wrap[3] <= latest_head[1], "Continue and Latest do not overlap");
        assert!(latest_head[1] + latest_head[3] <= latest_wrap[1], "Latest head above its cards");
        // Scrolling moves content beneath the frosted glass.
        rt.set_wheel_glide(false);
        rt.wheel(120.0, 300.0, -64.0);
        frames(&mut rt, 12);
        let scrolled_card = key_rect(&rt, "jf-card-ep9");
        assert!(
            scrolled_card[1] < bar_bottom,
            "scrolled content passes beneath the glass: card {scrolled_card:?} bar bottom {bar_bottom}"
        );
        assert!((key_rect(&rt, "library-floating-bar")[1] - bar[1]).abs() <= 0.5, "bar stays pinned");
        // Link/Files use a compact shrink-wrapped pill centred over the pane.
        tap(&mut rt, "source-link");
        frames(&mut rt, 30);
        let link_bar = key_rect(&rt, "library-floating-bar");
        assert!((link_bar[3] - 56.0).abs() <= 0.5, "single-row pill for Link: {link_bar:?}");
        assert!(
            (200.0..=320.0).contains(&link_bar[2]),
            "Link pill hugs its source segment: {link_bar:?}"
        );
        assert!(
            ((link_bar[0] + link_bar[2] / 2.0) - 640.0).abs() <= 0.5,
            "Link pill centred over the pane: {link_bar:?}"
        );
        assert_inside(key_rect(&rt, "library-source"), link_bar, "library-source");
        let link_info = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("library-floating-bar"))
            .expect("link bar");
        assert_eq!(link_info.backdrop_blur, 16.0);
        assert!((link_info.effective_fill.unwrap_or(link_info.fill).a - 0.80).abs() < 1e-3);
        let link_title = key_rect(&rt, "link-title");
        assert!(
            link_title[1] >= link_bar[1] + link_bar[3] + 8.0,
            "Link content clear of its bar: title {link_title:?} bar {link_bar:?}"
        );
    }

    #[test]
    fn library_floating_bar_ultrawide_caps_and_narrow_stacks() {
        use state::library::{jellyfin_top_inset, LIBRARY_BAR_MAX_W};
        // Ultrawide 2048: one compact centred capsule; search capped.
        let mut state = State::default();
        scene_library_demo(&mut state);
        let mut rt = seeded_library_runtime(state, 2048.0, 720.0);
        let bar = key_rect(&rt, "library-floating-bar");
        assert!((bar[2] - LIBRARY_BAR_MAX_W).abs() <= 0.5, "ultrawide bar capped: {bar:?}");
        assert!(
            (bar[0] - (2048.0 - LIBRARY_BAR_MAX_W) / 2.0).abs() <= 0.5,
            "ultrawide bar centred over the pane: {bar:?}"
        );
        assert!((bar[1] - 72.0).abs() <= 0.5 && (bar[3] - 56.0).abs() <= 0.5, "single-row bar: {bar:?}");
        let search = key_rect(&rt, "library-search");
        assert!(search[2] <= 300.0 && search[2] >= 180.0, "search capped on ultrawide: {search:?}");
        for key in [
            "library-header", "library-source", "source-jellyfin", "source-link", "source-files",
            "library-header-chips", "library-view0", "library-view1", "library-view2",
            "library-browser-header", "library-server", "library-search", "library-refresh",
        ] {
            assert_inside(key_rect(&rt, key), bar, key);
        }
        let header = key_rect(&rt, "library-header");
        let browser = key_rect(&rt, "library-browser-header");
        assert!(
            browser[0] >= header[0] + header[2] - 0.5,
            "wide layout puts source/chips and browser controls side by side: {header:?} {browser:?}"
        );
        let title = key_rect(&rt, "row-continue-title");
        let card = key_rect(&rt, "jf-card-cont1");
        assert!(
            title[1] >= bar[1] + bar[3] + 8.0 && card[1] >= bar[1] + bar[3] + 8.0,
            "ultrawide first row clear of bar: title {title:?} card {card:?} bar {bar:?}"
        );
        // 720: two compact stacked rows filling the pane gutters; inset matches.
        let mut state = State::default();
        scene_library_demo(&mut state);
        let mut rt = seeded_library_runtime(state, 720.0, 720.0);
        let bar = key_rect(&rt, "library-floating-bar");
        assert_eq!(bar, [20.0, 72.0, 680.0, 98.0], "720 stacked bar");
        let header = key_rect(&rt, "library-header");
        let browser = key_rect(&rt, "library-browser-header");
        assert!(
            browser[1] >= header[1] + header[3] - 0.5,
            "720 stacks header and browser rows: {header:?} {browser:?}"
        );
        for key in [
            "library-source", "source-jellyfin", "source-link", "source-files",
            "library-header-chips", "library-server", "library-search", "library-refresh",
        ] {
            assert_inside(key_rect(&rt, key), bar, key);
        }
        let search = key_rect(&rt, "library-search");
        assert!(search[2] <= 420.0, "stacked search capped at 420: {search:?}");
        let title = key_rect(&rt, "row-continue-title");
        assert!(
            title[1] >= bar[1] + bar[3] + 8.0,
            "720 first row clears the stacked bar: title {title:?} bar {bar:?}"
        );
        let card = key_rect(&rt, "jf-card-cont1");
        assert!(
            (card[1] - (60.0 + jellyfin_top_inset(720.0) + 26.0 + 4.0)).abs() <= 0.6,
            "720 rows follow the stacked inset: {card:?}"
        );
        // 560: below 620 the source labels hide, all controls stay inside the bar.
        let mut state = State::default();
        scene_library_demo(&mut state);
        let mut rt = seeded_library_runtime(state, 560.0, 720.0);
        let bar = key_rect(&rt, "library-floating-bar");
        assert_eq!(bar, [20.0, 72.0, 520.0, 98.0], "560 stacked bar");
        let source = key_rect(&rt, "library-source");
        assert!(source[2] < 160.0, "icon-only source segment at 560: {source:?}");
        for key in [
            "source-jellyfin", "source-link", "source-files", "library-server",
            "library-search", "library-refresh",
        ] {
            assert_inside(key_rect(&rt, key), bar, key);
        }
        let title = key_rect(&rt, "row-continue-title");
        assert!(
            title[1] >= bar[1] + bar[3] + 8.0,
            "560 first row clears the stacked bar: title {title:?} bar {bar:?}"
        );
        // 360: ultra-narrow still keeps every control inside the bar.
        let mut state = State::default();
        scene_library_demo(&mut state);
        let mut rt = seeded_library_runtime(state, 360.0, 720.0);
        let bar = key_rect(&rt, "library-floating-bar");
        assert_eq!(bar, [20.0, 72.0, 320.0, 98.0], "360 stacked bar");
        for key in [
            "source-jellyfin", "source-link", "source-files", "library-server",
            "library-search", "library-refresh",
        ] {
            assert_inside(key_rect(&rt, key), bar, key);
        }
    }

    #[test]
    fn library_rows_with_chat_use_body_width_and_never_overlap() {
        use state::library::{jellyfin_top_inset, row_block_stride_h, ROW_BLOCK_GAP, ROW_HEADLINE_H};
        let mut state = State::default();
        scene_library_chat(&mut state);
        let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
        let chat = key_rect(&rt, "chat-panel");
        assert_eq!(chat, [940.0, 60.0, 340.0, 660.0]);
        let screen = key_rect(&rt, "library-screen");
        assert_eq!(screen, [0.0, 60.0, 940.0, 660.0], "Library body is window minus chat");
        let content_right = screen[0] + screen[2] - 20.0;
        let bar = key_rect(&rt, "library-floating-bar");
        assert_eq!(bar, [20.0, 72.0, 900.0, 98.0], "stacked bar fills the 940 pt pane gutter");
        assert!(bar[0] + bar[2] <= chat[0] + 0.5, "bar never covers chat");
        let bar_bottom = bar[1] + bar[3];
        // Horizontal rows use the pane content width (940 - 40 = 900).
        for key in [
            "row-continue-cards", "row-continue-cards-wrap",
            "row-latest-view0-cards", "row-latest-view0-head",
            "row-latest-view2-cards", "row-latest-view2-head",
        ] {
            let r = key_rect(&rt, key);
            assert!((r[0] - 20.0).abs() <= 0.5, "{key} starts at the 20 pt gutter: {r:?}");
            assert!((r[2] - 900.0).abs() <= 0.5, "{key} uses the 900 pt pane content width: {r:?}");
            assert!(r[0] + r[2] <= content_right + 0.5, "{key} inside the pane: {r:?}");
        }
        let row_clips = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("row-continue-cards"))
            .expect("row scroll");
        assert!(row_clips.clips, "horizontal row viewport clips at the content edge");
        // Rendered blocks follow the exact virtualization geometry.
        let start = 60.0 + jellyfin_top_inset(940.0);
        let continue_wrap = key_rect(&rt, "row-continue-cards-wrap");
        assert!((continue_wrap[1] - (start + ROW_HEADLINE_H + ROW_BLOCK_GAP)).abs() <= 0.6);
        let continue_title = key_rect(&rt, "row-continue-title");
        assert!(
            continue_title[1] >= bar_bottom + 8.0,
            "chat-open Continue title clear of the stacked bar: {continue_title:?} bar {bar:?}"
        );
        let v0_head = key_rect(&rt, "row-latest-view0-head");
        assert!((v0_head[1] - (start + row_block_stride_h(true))).abs() <= 0.6, "thumb row stride: {v0_head:?}");
        let v0_wrap = key_rect(&rt, "row-latest-view0-cards-wrap");
        assert!((v0_wrap[1] - (v0_head[1] + ROW_HEADLINE_H + ROW_BLOCK_GAP)).abs() <= 0.6);
        assert!(continue_wrap[1] + continue_wrap[3] <= v0_head[1], "Continue clear of Latest Home Videos");
        assert!(v0_wrap[1] + v0_wrap[3] <= key_rect(&rt, "row-latest-view2-head")[1], "Home Videos clear of Latest Movies");
        let v2_wrap = key_rect(&rt, "row-latest-view2-cards-wrap");
        assert!(v2_wrap[1] + v2_wrap[3] <= key_rect(&rt, "row-latest-view1-head")[1], "Movies clear of Latest Shows");
        // Grid of fully visible row cards fits inside the content box (no card crosses the right edge).
        for key in ["jf-card-ep1", "jf-card-cont1", "jf-card-cont2", "jf-card-hv1", "jf-card-hv2", "jf-card-hv3"] {
            let r = key_rect(&rt, key);
            assert!(r[0] + r[2] <= content_right + 0.5, "{key} fits the content right edge: {r:?}");
        }
        // Slight scroll puts content under the bar; blocks keep their spacing.
        rt.set_wheel_glide(false);
        rt.wheel(450.0, 400.0, -64.0);
        frames(&mut rt, 12);
        let (_, off_y) = rt.scroll_offset_f64("library-rows").unwrap_or((0.0, 0.0));
        let off_y = off_y as f32;
        assert!(off_y > 0.0, "wheel scrolled the pane rows");
        let scrolled_v0_head = key_rect(&rt, "row-latest-view0-head");
        assert!((scrolled_v0_head[1] - (v0_head[1] - off_y)).abs() <= 0.6, "virtualized blocks shift with scroll");
        let scrolled_cont = key_rect(&rt, "row-continue-cards-wrap");
        assert!(scrolled_cont[1] < bar[1] + bar[3], "content scrolls beneath the glass bar");
        assert!(scrolled_cont[1] + scrolled_cont[3] <= scrolled_v0_head[1], "no overlap while scrolled");
    }

    #[test]
    fn library_link_and_files_use_pane_width_with_chat() {
        // Link with chat: 940 pt pane, 780 column centered, 732 content.
        let mut state = State::default();
        scene_chat_activity(&mut state);
        scene_link_demo(&mut state);
        let rt = seeded_library_runtime(state, 1280.0, 720.0);
        let chat = key_rect(&rt, "chat-panel");
        let bar = key_rect(&rt, "library-floating-bar");
        assert!((bar[3] - 56.0).abs() <= 0.5, "compact Link pill: {bar:?}");
        assert!(
            (200.0..=320.0).contains(&bar[2]),
            "Link pill hugs its source segment instead of spanning the pane: {bar:?}"
        );
        assert!(
            ((bar[0] + bar[2] / 2.0) - 470.0).abs() <= 0.5,
            "Link pill centred over the 940 pt pane: {bar:?}"
        );
        assert!(bar[0] + bar[2] <= chat[0] + 0.5);
        let inner = key_rect(&rt, "link-inner");
        assert!((inner[0] - 80.0).abs() <= 0.5 && (inner[2] - 780.0).abs() <= 0.5, "centered 780 column in 940 pane: {inner:?}");
        let content_right = inner[0] + inner[2] - 24.0;
        for e in rt.elements() {
            if let Some(key) = &e.key {
                if key.starts_with("link-recent-") && !key.contains("thumb") && !key.contains("title") && !key.contains("remove") {
                    assert!(
                        e.rect[0] >= inner[0] + 24.0 - 0.5 && e.rect[0] + e.rect[2] <= content_right + 0.5,
                        "{key} inside the 732 pt content box: {:?} right {content_right}",
                        e.rect
                    );
                }
            }
        }
        // Files with chat: sidebar 260, main 680, content 648; grids fit.
        let mut state = State::default();
        scene_chat_activity(&mut state);
        scene_files_demo(&mut state);
        let rt = seeded_library_runtime(state, 1280.0, 720.0);
        let screen = key_rect(&rt, "library-screen");
        assert_eq!(screen, [0.0, 60.0, 940.0, 660.0]);
        let files_screen = key_rect(&rt, "files-screen");
        assert_eq!(files_screen, [0.0, 60.0, 940.0, 660.0], "files row is bounded by the pane");
        let main = key_rect(&rt, "files-main");
        assert_eq!(main, [260.0, 60.0, 680.0, 660.0], "main fills pane minus sidebar");
        let sidebar = key_rect(&rt, "files-sidebar");
        let bar = key_rect(&rt, "library-floating-bar");
        assert!((bar[3] - 56.0).abs() <= 0.5, "compact Files pill: {bar:?}");
        assert!(
            (200.0..=320.0).contains(&bar[2]) && ((bar[0] + bar[2] / 2.0) - 470.0).abs() <= 0.5,
            "Files pill is a compact centred capsule in the pane: {bar:?}"
        );
        let place_library = key_rect(&rt, "place-library");
        assert!(
            place_library[1] >= bar[1] + bar[3] + 8.0,
            "files sidebar starts below the bar: {place_library:?} bar {bar:?}"
        );
        let files_header = key_rect(&rt, "files-header");
        assert!(files_header[1] >= bar[1] + bar[3] + 8.0, "files header starts below the bar: {files_header:?}");
        assert!(sidebar[0] + sidebar[2] <= 260.5);
        let grid = key_rect(&rt, "files-shows-grid");
        assert!((grid[0] - 280.0).abs() <= 0.5 && (grid[2] - 640.0).abs() <= 0.5, "grid uses main content width with 20 pt gutters: {grid:?}");
        for e in rt.elements() {
            if let Some(key) = &e.key {
                if key.starts_with("showcard:") || key.starts_with("moviecard:") || key.starts_with("videocard:") {
                    assert!(e.rect[0] + e.rect[2] <= 920.5, "{key} fits the pane right gutter: {:?}", e.rect);
                }
            }
        }
    }

    #[test]
    fn virtual_grids_follow_the_viewport_without_changing_content_height() {
        for local in [true, false] {
            let mut state = State::default();
            let (viewport, content, first, prefix) = if local {
                scene_files_demo(&mut state);
                let videos: Vec<_> = (0..500).map(|i| {
                    starsync_core::library::LocalFile::new(format!("/demo/Film {i:05} (2023).mkv"), 123, 0)
                }).collect();
                state.files_libs.insert(state::files::LIBRARY_PLACE_KEY.to_owned(),
                    starsync_core::library::group_local(&videos, &["/demo".into()]));
                ("files-main", "files-movies-grid", "movie-grid-row-0", "movie-grid-row-")
            } else {
                scene_library_demo(&mut state);
                let fake = std::sync::Arc::make_mut(state.library_fake.as_mut().unwrap());
                fake.browse = (0..500).map(|i| jf_item(&format!("id{i}"), &format!("Film {i}"), "Movie")).collect();
                let view = fake.home.views[1].clone();
                state.open_top_library(view, Some("name"));
                ("browse-grid", "browse-content", "browse-row-0", "browse-row-")
            };
            let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
            rt.set_wheel_glide(false);
            let height = key_rect(&rt, content)[3];
            assert!(height > 10000.0);
            key_rect(&rt, first);
            let initial = rt.state.thumb_visible.clone();
            if local {
                assert!(!initial.is_empty());
            }
            for delta in [-2500.0, 2500.0] {
                rt.wheel(600.0, 410.0, delta);
                frames(&mut rt, 10);
                let y = rt.scroll_offset_f64(viewport).unwrap().1;
                assert_eq!(y > 1000.0, delta < 0.0, "{viewport} offset {y}");
                assert_eq!(element_rect(&rt, first).is_some(), delta > 0.0, "{viewport}");
                if local {
                    assert!(!rt.state.thumb_visible.is_empty());
                    assert_eq!(initial.is_disjoint(&rt.state.thumb_visible), delta < 0.0);
                }
                let rows: Vec<_> = rt.elements().into_iter()
                    .filter(|e| e.key.as_ref().is_some_and(|k| k.starts_with(prefix))).collect();
                assert!((1..10).contains(&rows.len()));
                assert!(rows.iter().any(|e| e.rect[1] < 720.0 && e.rect[1] + e.rect[3] > 200.0));
                assert!((key_rect(&rt, content)[3] - height).abs() < 1.0);
            }
        }
    }

    #[test]
    fn library_search_and_browse_grids_fit_pane_width_with_chat() {
        let mut state = State::default();
        scene_library_chat(&mut state);
        let mut search = Vec::new();
        for i in 0..12 {
            let mut m = jf_item(&format!("sr{i}"), &format!("Result {i}"), "Movie");
            m.run_time_ticks = Some(90 * 60 * 10_000_000);
            search.push(m);
        }
        state.library_search = rune::TextEdit::new("result");
        state.library_search_term = Some("result".to_owned());
        state.search_results = search;
        state.search_loading = false;
        let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
        let grid = key_rect(&rt, "search-grid");
        assert!((grid[0] - 20.0).abs() <= 0.5 && (grid[2] - 900.0).abs() <= 0.5, "search grid in pane content: {grid:?}");
        let mut cards = 0;
        for e in rt.elements() {
            if let Some(key) = &e.key {
                if key.starts_with("jf-card-sr") && !key.contains("title") && !key.contains("sub") {
                    cards += 1;
                    assert!(e.rect[0] >= 19.5 && e.rect[0] + e.rect[2] <= 920.5, "{key} fits pane content: {:?}", e.rect);
                }
            }
        }
        assert_eq!(cards, 12, "all search cards mounted");
        // Browse grid (movies view) with chat open: 5 columns of 150 in 900 pt.
        let mut state = State::default();
        scene_library_chat(&mut state);
        let view = state.library_fake.as_ref().expect("fake").home.views[1].clone();
        let mut pool = Vec::new();
        for i in 0..30 {
            let mut m = jf_item(&format!("bm{i}"), &format!("Browse {i}"), "Movie");
            m.run_time_ticks = Some(90 * 60 * 10_000_000);
            pool.push(m);
        }
        let mut fake = (**state.library_fake.as_ref().unwrap()).clone();
        fake.browse = pool;
        state.library_fake = Some(std::sync::Arc::new(fake));
        state.open_top_library(view, Some("name"));
        let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
        let body = key_rect(&rt, "library-browse");
        assert!((body[2] - 940.0).abs() <= 0.5);
        let grid = key_rect(&rt, "browse-grid");
        assert!((grid[0] - 20.0).abs() <= 0.5 && (grid[2] - 900.0).abs() <= 0.5, "browse grid content width: {grid:?}");
        for e in rt.elements() {
            if let Some(key) = &e.key {
                if key.starts_with("jf-card-bm") && !key.contains("title") && !key.contains("sub") {
                    // Virtualized rows only mount what intersects the viewport; each is a fixed 150 pt card.
                    assert!(e.rect[2] <= 150.5, "{key} poster card width: {:?}", e.rect);
                }
            }
        }
        for e in rt.elements() {
            if let Some(key) = &e.key {
                if key.starts_with("browse-row-") && key.chars().last().is_some_and(|c| c.is_ascii_digit()) {
                    let r = e.rect;
                    assert!(r[0] >= 19.5 && r[0] + r[2] <= 920.5, "{key} fits pane content: {r:?}");
                }
            }
        }
    }

    fn fake_library() -> state::LibraryFake {
        use starsync_core::UserData;
        let ticks = |mins: i64| mins * 60 * 10_000_000;
        let mut ep = jf_item("ep9", "The Ninth", "Episode");
        ep.series_id = Some("series1".to_owned());
        ep.series_name = Some("Star Show".to_owned());
        ep.season_id = Some("season2".to_owned());
        ep.parent_index_number = Some(2);
        ep.index_number = Some(9);
        ep.run_time_ticks = Some(ticks(24));
        ep.user_data = UserData { playback_position_ticks: ticks(12), ..UserData::default() };
        ep.overview = Some("The ninth hour arrives.".to_owned());
        ep.genres = vec!["Drama".to_owned(), "Sci-Fi".to_owned()];
        ep.premiere_date_ms = Some(1_733_011_200_000);
        ep.official_rating = Some("TV-14".to_owned());
        ep.community_rating = Some(8.4);
        ep.media_sources = vec![starsync_core::MediaSource {
            container: Some("mkv".to_owned()),
            size: Some(2_147_483_648),
            media_streams: vec![
                starsync_core::MediaStream { stream_type: starsync_core::StreamType::Video, codec: Some("hevc".to_owned()), ..Default::default() },
                starsync_core::MediaStream { stream_type: starsync_core::StreamType::Audio, display_title: Some("Japanese · E-AC3".to_owned()), ..Default::default() },
                starsync_core::MediaStream { stream_type: starsync_core::StreamType::Subtitle, display_title: Some("English".to_owned()), ..Default::default() },
            ],
            ..Default::default()
        }];

        let mut series = jf_item("series1", "Star Show", "Series");
        series.production_year = Some(2024);
        series.child_count = Some(2);
        series.recursive_item_count = Some(21);

        let mut season = jf_item("season2", "Season 2", "Season");
        season.child_count = Some(12);

        let mut movie = jf_item("movie1", "A Film", "Movie");
        movie.production_year = Some(2023);
        movie.run_time_ticks = Some(ticks(105));

        let mut view = jf_item("view1", "Shows", "CollectionFolder");
        view.collection_type = Some("tvshows".to_owned());

        let mut fake = state::LibraryFake::default();
        fake.home = crate::jellyfin::HomeData {
            views: vec![view],
            resume: vec![ep.clone()],
            next_up: vec![],
            recently_played: vec![ep.clone()],
            latest: vec![("view1".to_owned(), "Shows".to_owned(), vec![ep.clone(), movie])],
            series_created: std::collections::HashMap::new(),
            series_remaining: Default::default(),
            season_remaining: Default::default(),
        };
        fake.details = crate::jellyfin::DetailsData {
            item: series,
            series: None,
            seasons: vec![season],
            next: Some(ep.clone()),
        };
        let mut ep10 = ep.clone();
        ep10.id = "ep10".to_owned();
        ep10.name = "The Tenth".to_owned();
        ep10.index_number = Some(10);
        ep10.user_data = UserData { played: true, ..UserData::default() };
        fake.episodes = vec![ep, ep10];
        fake
    }

    #[test]
    fn library_next_up_shares_continue_and_opens_the_selected_episode() {
        let mut fake = fake_library();
        let mut next = fake.episodes[1].clone();
        next.user_data = Default::default();
        fake.home.next_up.push(next.clone());
        fake.episodes[1] = next;
        let mut rt = library_runtime(fake.clone());
        assert!(rt.find("row-continue-title").is_some());
        assert!(rt.find("row-next-up-title").is_none());
        tap(&mut rt, "jf-card-ep10");
        assert_eq!(rt.state.details_target().unwrap().id, "ep10");
        tap(&mut rt, "tab-library");
        frames(&mut rt, 6);
        assert!(rt.state.details.is_none());
        fake.home.resume.clear();
        fake.home.latest.clear();
        let rt = library_runtime(fake);
        assert!(rt.find("row-continue-title").is_some());
        assert!(rt.find("row-next-up-title").is_none());
        assert!(rt.find("jf-card-ep10").is_some());
    }

    #[test]
    fn library_rows_render_from_fake_data() {
        let mut rt = library_runtime(fake_library());
        assert!(rt.find("row-continue-title").is_some(), "Continue row mounted");
        assert!(rt.find("jf-card-ep9").is_some(), "continue card mounted");
        assert!(rt.find("row-latest-view1-title").is_some(), "Latest row mounted");
        assert!(rt.find("jf-card-movie1").is_some(), "latest movie card mounted");
        // Dart formats: series-first title, "S2E9 · 12 min left" subline.
        let items = rt.state.continue_items();
        assert_eq!(items.len(), 1);
        assert_eq!(state::library::card_title(&items[0], true), "Star Show");
        assert_eq!(state::library::card_subtitle(&items[0], false), "S2E9 · 12 min left");
        assert_eq!(state::library::format_runtime_secs(24.0 * 60.0), "24 min");
    }

    #[test]
    fn library_chip_opens_browse_and_show_all_sorts_added() {
        let mut fake = fake_library();
        fake.browse = vec![jf_item("bm1", "Browse Show", "Series")];
        let mut rt = library_runtime(fake);
        // LibraryStrip chip (home_page.dart LibraryStrip).
        assert!(rt.find("library-view1").is_some(), "strip chip mounted");
        tap(&mut rt, "library-view1");
        let page = rt.state.browse_page().expect("chip opened the library");
        assert_eq!(page.folder.id, "view1");
        assert_eq!(page.sort, state::library::LibrarySort::Name);
        assert!(rt.find("library-count").is_some(), "count in the toolbar");
        assert!(rt.find("jf-card-bm1").is_some(), "browse grid card mounted");
        // Esc goes back (browser.dart key handling).
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.browse_page().is_none(), "Esc popped to Home");
        // Show all opens the same library newest-first.
        tap(&mut rt, "show-all-view1");
        let page = rt.state.browse_page().expect("Show all opened the library");
        assert_eq!(page.sort, state::library::LibrarySort::Added);
        assert!(page.descending);
    }

    #[test]
    fn details_show_playable_title_resume_line_and_remove() {
        let mut rt = library_runtime(fake_library());
        // Series details (via the episode card, as the docked-panel
        // test opens it): playable title ("S2E9 · The Ninth") and the
        // resume line under the buttons (details_panel.dart:346-362).
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 60);
        assert!(rt.find("jf-details").is_some(), "panel mounted");
        assert!(rt.find("details-playable-title").is_some(), "playable title mounted");
        assert!(rt.find("details-resume").is_some(), "resume bar mounted");
        assert!(rt.find("details-time-left").is_some(), "time-left mounted");
        let target = rt.state.details_target().expect("playable episode");
        assert_eq!(state::library::time_left(&target).as_deref(), Some("12 min left"));
        // In Continue (its episode is the resume point): the remove
        // button is offered and clears that resume point.
        assert!(rt.state.details_in_continue());
        assert!(rt.find("details-remove-continue").is_some(), "remove button mounted");
        tap(&mut rt, "details-remove-continue");
        assert_eq!(rt.state.jf_cleared_resume, vec!["ep9".to_owned()]);
        assert!(rt.find("details-resume").is_none(), "resume line gone after clearing");
    }

    #[test]
    fn hide_rereleases_keeps_fresh_old_show_hides_late_episode_and_old_movie() {
        let mut fake = fake_library();
        let now = 1_767_225_600_000;
        // Kenichi-like freshly imported old show: series and episode
        // entered the library together (intentional divergence from
        // Flutter's old added-vs-aired heuristic).
        let mut kenichi = jf_item("kenichi1", "The Mightiest Disciple", "Episode");
        kenichi.series_id = Some("kenichi".to_owned());
        kenichi.series_name = Some("Kenichi: The Mightiest Disciple".to_owned());
        kenichi.parent_index_number = Some(1);
        kenichi.index_number = Some(1);
        kenichi.premiere_date_ms = Some(1_157_000_000_000);
        kenichi.date_created_ms = Some(now);
        fake.home.series_created.insert("kenichi".to_owned(), now - 60_000);
        fake.home.latest[0].2.push(kenichi);

        // Established show in the library, old season added now: hidden.
        let mut late = jf_item("late1", "Old Season", "Episode");
        late.series_id = Some("oldshow".to_owned());
        late.series_name = Some("Old Show".to_owned());
        late.parent_index_number = Some(2);
        late.index_number = Some(1);
        late.premiere_date_ms = Some(1_157_000_000_000);
        late.date_created_ms = Some(now);
        fake.home.series_created.insert("oldshow".to_owned(), now - 1000 * 86_400_000);
        fake.home.latest[0].2.push(late);

        // Old movie freshly added: a new library addition, not hidden.
        let mut old_movie = jf_item("oldmovie", "Old Film", "Movie");
        old_movie.premiere_date_ms = Some(1_157_000_000_000);
        old_movie.date_created_ms = Some(now);
        fake.home.latest[0].2.push(old_movie);

        let mut rt = library_runtime(fake);
        assert!(rt.find("jf-card-movie1").is_some(), "normal latest card shown");
        assert!(rt.find("jf-card-kenichi1").is_some(), "freshly imported old show visible with hide on");
        assert!(rt.find("jf-card-oldmovie").is_some(), "freshly added old movie visible");
        assert!(rt.find("jf-card-late1").is_none(), "late-added old episode hidden by default");
        let title = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("jf-card-title-kenichi1"))
            .and_then(|e| e.text.clone());
        assert_eq!(
            title.as_deref(),
            Some("Kenichi: The Mightiest Disciple"),
            "fresh old show card carries the series name"
        );
        tap(&mut rt, "hide-rereleases-view1");
        assert!(rt.find("jf-card-late1").is_some(), "toggle off shows late episodes");
        assert!(rt.find("jf-card-kenichi1").is_some());
        tap(&mut rt, "hide-rereleases-view1");
        assert!(rt.find("jf-card-late1").is_none(), "toggle on hides them again");
        assert!(rt.find("jf-card-kenichi1").is_some(), "fresh import stays");
    }

    #[test]
    fn library_server_switcher_menu_switches_and_manages() {
        let account = |id: &str, name: &str, user: &str, expired: bool| {
            crate::jellyfin::JellyfinAccount {
                server_id: id.to_owned(),
                server_name: name.to_owned(),
                server_version: "10.11.11".to_owned(),
                urls: vec![format!("http://{id}.local:8096")],
                user_id: format!("u-{id}"),
                user_name: user.to_owned(),
                user_image_tag: None,
                token: "tok".to_owned(),
                expired,
            }
        };
        let mut store = jellyfin::AccountsStore::ephemeral();
        store.upsert(account("s1", "Home", "alice", false));
        store.upsert(account("s2", "Anime", "bob", false));
        store.upsert(account("s3", "Old", "carol", true));
        let mut state = State::default();
        state.jellyfin_accounts = Some(std::sync::Arc::new(std::sync::Mutex::new(store)));
        state.library_account = Some("s1".to_owned());
        state.library_fake = Some(std::sync::Arc::new(fake_library()));
        let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
        assert_eq!(rt.state.library_account_id().as_deref(), Some("s1"));
        tap(&mut rt, "library-server");
        assert!(rt.find("servers-menu").is_some(), "server dropdown menu mounted");
        for key in ["server-s1", "server-s2", "server-s3", "server-manage"] {
            assert!(rt.find(key).is_some(), "{key} row mounted");
        }
        let s1 = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("server-s1"))
            .expect("s1 row");
        assert!(s1.label.as_deref().unwrap_or("").contains("Home"), "row label has server + user: {:?}", s1.label);
        tap(&mut rt, "server-s2");
        assert_eq!(rt.state.library_account_id().as_deref(), Some("s2"), "menu pick switches server");
        assert!(rt.find("servers-menu").is_none(), "menu closes on pick");
        assert_eq!(
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("library-server-name"))
                .and_then(|e| e.text.clone())
                .as_deref(),
            Some("Anime"),
            "header shows the new server"
        );
        // Manage servers… opens Settings → Library & accounts.
        tap(&mut rt, "library-server");
        tap(&mut rt, "server-manage");
        frames(&mut rt, 6);
        assert_eq!(rt.state.tab, state::ShellTab::Settings);
        assert_eq!(rt.state.settings_section, state::SettingsSection::Library);
        assert!(rt.find("settings-library-page").is_some(), "library settings page mounted");
    }

    #[test]
    fn library_search_scroll_mounts_distant_results() {
        let mut fake = fake_library();
        fake.search = (0..80).map(|i| jf_item(&format!("hit{i}"), "Found Movie", "Movie")).collect();
        let mut rt = library_runtime(fake);
        rt.update(|s, _| s.library_search = rune::TextEdit::new("found"));
        frames(&mut rt, 30);
        assert!(rt.find("jf-card-hit0").is_some());
        assert!(rt.find("jf-card-hit79").is_none());
        rt.update(|_, tx| tx.scroll_to_instant("search-grid", 0.0, 100_000.0));
        frames(&mut rt, 8);
        assert!(rt.find("jf-card-hit0").is_none());
        assert!(rt.find("jf-card-hit79").is_some());
    }

    #[test]
    fn library_search_type_ahead_groups_errors_and_retry() {
        let mut fake = fake_library();
        let mut show = jf_item("hitS", "Found Show", "Series");
        show.recursive_item_count = Some(12);
        let mut movie = jf_item("hitM", "Found Movie", "Movie");
        movie.run_time_ticks = Some(90 * 60 * 10_000_000);
        let mut ep = jf_item("hitE", "Found Episode", "Episode");
        ep.series_id = Some("hitS".to_owned());
        ep.series_name = Some("Found Show".to_owned());
        ep.index_number = Some(2);
        let season = jf_item("hitO", "Found Season", "Season");
        fake.search = vec![show, movie, ep, season];
        let mut rt = library_runtime(fake);
        assert!(rt.state.library_search_term.is_none());
        rt.update(|s, _| {
            s.library_search = rune::TextEdit::new("found");
        });
        frames(&mut rt, 16);
        assert!(rt.state.library_search_term.is_none(), "debounce holds before 300 ms");
        assert!(rt.find("search-results").is_none());
        frames(&mut rt, 4);
        assert_eq!(rt.state.library_search_term.as_deref(), Some("found"), "type-ahead fired after 300 ms");
        assert!(rt.find("search-results").is_some());
        for (slug, title) in [
            ("shows", "Shows"),
            ("movies", "Movies"),
            ("episodes", "Episodes"),
            ("other", "Other"),
        ] {
            let info = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(&format!("search-section-title-{slug}")))
                .unwrap_or_else(|| panic!("{slug} section mounted"));
            assert_eq!(info.text.as_deref(), Some(title));
            assert!(rt.find(&format!("search-count-{slug}")).is_some(), "{slug} count");
        }
        assert!(rt.find("jf-card-hitS").is_some());
        assert!(rt.find("jf-card-hitM").is_some());
        assert!(rt.find("jf-card-hitE").is_some());
        assert!(rt.find("jf-card-hitO").is_some(), "Other group card");
        // Clear suffix button returns to home rows.
        tap(&mut rt, "search-clear");
        assert!(rt.state.library_search_term.is_none());
        assert!(rt.state.library_search.text.is_empty());
        assert!(rt.find("row-continue-title").is_some());
        // Submit bypasses the debounce.
        rt.update(|s, _| {
            s.library_search = rune::TextEdit::new("found");
            s.submit_library_search();
        });
        assert_eq!(rt.state.library_search_term.as_deref(), Some("found"));
        frames(&mut rt, 2);
        assert!(rt.find("jf-card-hitS").is_some());
        // Empty results state (a server with no hits).
        let mut rt_empty = library_runtime(fake_library());
        rt_empty.update(|s, _| {
            s.library_search = rune::TextEdit::new("zzz");
            s.submit_library_search();
        });
        frames(&mut rt_empty, 2);
        assert!(rt_empty.find("search-empty").is_some(), "empty state mounted");
        assert_eq!(
            rt_empty.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("search-empty"))
                .and_then(|e| e.text.clone())
                .as_deref(),
            Some("Nothing found for \"zzz\"")
        );
        // Error + Retry: failed results show the error and retry re-runs.
        rt.update(|s, _| {
            s.library_search = rune::TextEdit::new("found");
            s.library_search_typed = "found".to_owned();
            s.library_search_term = Some("found".to_owned());
            s.library_search_debounce = None;
            s.search_results.clear();
            s.search_loading = false;
            s.search_error = Some("Jellyfin offline".to_owned());
        });
        rt.frame(0.0);
        assert!(rt.find("search-error").is_some(), "error row mounted");
        assert!(rt.find("search-retry").is_some(), "Retry button mounted");
        tap(&mut rt, "search-retry");
        frames(&mut rt, 3);
        assert!(rt.state.search_error.is_none());
        assert!(rt.find("jf-card-hitS").is_some(), "retry loaded results");
    }

    #[test]
    fn details_actions_busy_error_retry_and_selectable_title() {
        use crate::state::menu::JellyfinAction;
        let mut rt = library_runtime(fake_library());
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 20);
        assert!(rt.find("jf-details").is_some());
        // Play with no server: error + Retry under the buttons.
        tap(&mut rt, "details-play");
        frames(&mut rt, 2);
        assert!(rt.state.details_action_error.is_some());
        assert!(rt.state.details_action_retry.is_some());
        assert!(rt.find("details-hint").is_some());
        assert!(rt.find("details-retry").is_some(), "Retry offered for failed play");
        // Queue with unlinked server: error shown in the panel and Retry.
        rt.update(|s, _| {
            s.details_action_error = None;
            s.details_action_retry = None;
        });
        tap(&mut rt, "details-add-queue");
        frames(&mut rt, 2);
        assert!(
            rt.state.details_action_error.as_deref().is_some_and(|e| !e.is_empty()),
            "queue error surfaced: {:?}",
            rt.state.details_action_error
        );
        assert!(rt.find("details-retry").is_some());
        // Busy: spinner on the action's button, buttons disabled.
        rt.update(|s, _| {
            s.details_action_busy = Some(JellyfinAction::MarkWatched);
            s.details_action_error = None;
            s.details_action_retry = None;
        });
        frames(&mut rt, 1);
        assert!(rt.find("details-mark-busy").is_some(), "mark spinner mounted");
        let play = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("details-play"))
            .expect("play button");
        assert!(play.disabled, "play disabled while an action runs");
        assert!(rt.find("details-add-queue-busy").is_none(), "spinner is per action");
        rt.update(|s, _| s.details_action_busy = None);
        frames(&mut rt, 1);
        // Selectable title: drag across it selects the title text.
        let title_rect = element_rect(&rt, "details-title").expect("details title");
        let y = title_rect[1] + title_rect[3] * 0.5;
        rt.pointer_move(title_rect[0] + 2.0, y);
        rt.pointer_down(title_rect[0] + 2.0, y);
        rt.pointer_move(title_rect[0] + title_rect[2] - 2.0, y);
        rt.pointer_up(title_rect[0] + title_rect[2] - 2.0, y);
        rt.frame(0.0);
        assert_eq!(
            rt.selected_text().as_deref(),
            Some("Star Show"),
            "details title is selectable/copyable"
        );
        // A failed mark rolls the optimistic update back and offers Retry.
        rt.update(|s, _| {
            let subject = s.details_subject().expect("details subject");
            s.details_mark_pending = Some((subject.clone(), Default::default()));
            s.details_action_busy = Some(JellyfinAction::MarkWatched);
            s.mark_item("srv", &subject, true);
        });
        frames(&mut rt, 1);
        assert!(rt.state.details.as_ref().unwrap().item.user_data.played || rt.state.details_target().unwrap().user_data.played);
        rt.update(|s, _| {
            let changed = s.apply_mark_result("ep9", true, Err(crate::jellyfin::client::JellyfinError::new("server said no", None)));
            assert!(changed);
        });
        frames(&mut rt, 1);
        assert!(!rt.state.details_target().expect("target").user_data.played, "optimistic mark rolled back");
        assert_eq!(rt.state.details_action_error.as_deref(), Some("server said no"));
        assert_eq!(rt.state.details_action_retry.as_ref().unwrap().0, JellyfinAction::MarkWatched);
        assert!(rt.find("details-hint").is_some());
        assert!(rt.find("details-retry").is_some());
        // Load error offers Retry too (reloads the selected item).
        rt.update(|s, _| {
            s.details_action_error = None;
            s.details_action_retry = None;
            if let Some(d) = &mut s.details {
                d.error = Some("Jellyfin offline".to_owned());
            }
        });
        frames(&mut rt, 1);
        assert!(rt.find("details-retry").is_some(), "load error Retry mounted");
        tap(&mut rt, "details-retry");
        frames(&mut rt, 2);
        assert!(rt.state.details.as_ref().is_some_and(|d| d.error.is_none()), "Retry reloaded details");
    }

    #[test]
    fn room_probe_results_only_reach_current_requests() {
        let mut rt = online_runtime(&RecordingLink::default());
        let s = &mut rt.state;
        s.sync.as_mut().unwrap().opener = Box::new(media::FakeOpener::new()
            .outcome_probe_failed("https://example.org/latest", "current swap")
            .outcome_probe_failed("https://example.org/queue", "current queue"));
        for i in 0..32 {
            s.swap_url_text = rune::TextEdit::new(&format!("https://example.org/{i}"));
            s.submit_swap();
        }
        s.add_link_to_queue("https://example.org/queue", 0.).unwrap();
        s.swap_url_text = rune::TextEdit::new("https://example.org/latest");
        s.submit_swap();
        let queue = s.poll_link_probes();
        assert!(s.poll_queue_probes(0., queue));
        assert_eq!(s.queue_add_note.as_deref(), Some("current queue"));
        assert!(s.source_note.as_deref().unwrap().contains("current swap"));
        assert!(s.poll_link_probes().is_none());
        s.link_busy = true;
        s.link_open_pending = Some("https://example.org/old".into());
        s.error = Some("old error".into());
        s.player_panel_open = true;
        s.queue_panel_open = true;
        s.pending_track_pick = Some((Some(2), None, false));
        s.chapters.push(mpv_session::Chapter { title: "old".into(), time: 1. });
        s.volume = 45.;
        assert!(s.teardown_current_session());
        assert!(!s.link_busy && s.link_open_pending.is_none() && s.error.is_none());
        assert!(!s.any_overlay_open() && s.pending_track_pick.is_none() && s.chapters.is_empty());
        assert_eq!(s.volume, 45.);
    }

    #[test]
    fn link_open_before_poll_discards_previous_preview() {
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        rt.update(|s, _| {
            let old = "https://site/old";
            let new = "https://site/new";
            s.preview_opener = Some(Box::new(
                media::FakeOpener::new()
                    .outcome_probe_failed(old, "old problem")
                    .outcome_probe_failed(new, "new problem"),
            ));
            s.link_text = rune::TextEdit::new(old);
            s.retry_link_preview(0.0);
            s.link_text = rune::TextEdit::new(new);
            s.open_link_from_library_at(0.0);
            s.poll_link_preview(0.1);
            assert_eq!(s.link_note.as_deref(), Some("new problem"));
            assert!(!s.link_busy);
        });
    }

    #[test]
    fn link_tab_busy_probe_gate_retry_and_thumbnails() {
        use media::{ProbedLink, ProbedTrack};
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        tap(&mut rt, "source-link");
        let url = "https://site/watch";
        rt.update(|s, _| {
            s.link_text = rune::TextEdit::new(url);
            s.preview_opener = Some(Box::new(
                media::FakeOpener::new().outcome_probe_failed(url, "Sign-in required to watch this"),
            ));
        });
        // Open before the debounce finished: busy while the probe runs.
        rt.update(|s, _| {
            let now = s.ui_clock;
            s.open_link_from_library_at(now);
        });
        assert!(rt.state.link_busy, "Open waits for the preview probe");
        assert_eq!(rt.state.link_open_pending.as_deref(), Some(url));
        assert!(
            !rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(_))),
            "no swap before the probe answered"
        );
        // Render the busy state without polling (the probe is scripted to fail).
        let poll_fn = rt.poll.take();
        rt.frame(0.0);
        assert!(rt.find("link-open-busy").is_some(), "Open button spinner mounted");
        let open_btn = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("link-open"))
            .expect("open button");
        assert!(open_btn.disabled, "Open disabled while busy");
        assert!(rt.find("link-add-queue").is_some());
        rt.poll = poll_fn;
        frames(&mut rt, 3);
        assert!(!rt.state.link_busy, "busy clears when the probe answers");
        assert_eq!(rt.state.link_note.as_deref(), Some("Sign-in required to watch this"));
        assert!(rt.state.link_can_force, "anyway is offered after a refused probe");
        assert!(
            !rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(_))),
            "problem still refuses the put-up"
        );
        assert!(rt.find("link-put-up-anyway").is_some());
        assert!(rt.find("link-retry").is_some(), "Retry offered for the error");
        assert!(rt.find("link-preview-retry").is_some(), "preview problem offers Retry");
        // Retry the preview: it goes loading again.
        rt.update(|s, _| {
            let now = s.ui_clock;
            s.retry_link_preview(now);
        });
        assert!(rt.state.link_preview.is_none());
        assert!(rt.state.link_preview_loading);
        assert!(rt.state.link_preview_inflight);
        // Offline (no session) preview probes now run too (poll outside sync).
        let mut state = State::default();
        state.library_source = state::LibrarySource::Link;
        state.library_fake = Some(std::sync::Arc::new(fake_library()));
        state.preview_opener = Some(Box::new(
            media::FakeOpener::new().outcome_probed(
                "https://www.youtube.com/watch?v=off",
                ProbedLink {
                    title: "Offline Preview".to_owned(),
                    uploader: "Channel".to_owned(),
                    duration: Some(65.0),
                    is_live: false,
                    is_page: true,
                    thumbnail: None,
                    tracks: vec![ProbedTrack {
                        kind: "video".to_owned(),
                        url: "https://cdn.example/v.mp4".to_owned(),
                        headers: vec![],
                        chunk_size: None,
                        size: Some(10),
                        pieces: None,
                    }],
                },
            ),
        ));
        state.link_text = rune::TextEdit::new("https://www.youtube.com/watch?v=off");
        let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
        frames(&mut rt, 30);
        assert_eq!(
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("link-preview-title"))
                .and_then(|e| e.text.clone())
                .as_deref(),
            Some("Offline Preview"),
            "preview probes without a session"
        );
        // Preview and recent thumbnails go through the image pipeline.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("image server");
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_thread = std::sync::Arc::clone(&hits);
        let png = demo_art_png();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = std::sync::Arc::clone(&stop);
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            while !stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        use std::io::{Read, Write};
                        let mut buf = [0u8; 2048];
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.read(&mut buf);
                        hits_thread.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            png.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&png);
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
                }
            }
        });
        let thumb_url = format!("http://{addr}/thumb.png");
        let mut state = State::default();
        state.library_source = state::LibrarySource::Link;
        state.library_fake = Some(std::sync::Arc::new(fake_library()));
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        state.jellyfin_service = Some(crate::jellyfin::JellyfinService::new(waker.clone()));
        state.preview_opener = Some(Box::new(
            media::FakeOpener::new().outcome_probed(
                "https://www.youtube.com/watch?v=thumb",
                ProbedLink {
                    title: "Thumb Video".to_owned(),
                    uploader: "Channel".to_owned(),
                    duration: Some(65.0),
                    is_live: false,
                    is_page: true,
                    thumbnail: Some(thumb_url.clone()),
                    tracks: vec![ProbedTrack {
                        kind: "video".to_owned(),
                        url: "https://cdn.example/v.mp4".to_owned(),
                        headers: vec![],
                        chunk_size: None,
                        size: Some(10),
                        pieces: None,
                    }],
                },
            ),
        ));
        state.link_text = rune::TextEdit::new("https://www.youtube.com/watch?v=thumb");
        state.settings.recent_links.push(crate::state::settings::RecentLink {
            url: "https://other.example/one".to_owned(),
            title: "Recent One".to_owned(),
            thumb: Some(thumb_url.clone()),
            subtitle: None,
            at_ms: crate::sync::now_ms(),
        });
        let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            frames(&mut rt, 2);
            if rt.state.poster(&thumb_url).is_some() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "link thumbnails fetched through image pool");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 1, "thumbnail HTTP fetch happened");
        frames(&mut rt, 4);
        assert_eq!(rt.state.image_inflight.len(), 0, "no repeated requests once cached");
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn closing_dialogs_tolerate_edits_before_the_next_frame() {
        let (root, fake) = files_fixture();
        let mut rt = files_runtime(&root, fake);
        let show = rt.state.files_library().unwrap().show("showa").unwrap().clone();
        rt.update(|s, _| {
            s.identification.search_override = Some(vec![]);
            s.open_wrong_show_dialog(&show);
        });
        frames(&mut rt, 3);
        tap(&mut rt, "wrong-show-query");
        rt.state.identification.close_wrong_show();
        rt.key(rune::Key::Text("x".into()).into());
        frames(&mut rt, 2);
        assert!(rt.state.identification.wrong_show.is_none());

        rt.update(|s, _| s.open_episode_numbers_dialog(&show));
        frames(&mut rt, 3);
        let season = rt.state.identification.episode_numbers.as_ref().unwrap().rows[0].season;
        tap(&mut rt, &format!("offset:{}", season.map_or("null".into(), |n| n.to_string())));
        rt.state.identification.episode_numbers.as_mut().unwrap().rows.clear();
        rt.key(rune::Key::Text("1".into()).into());
        frames(&mut rt, 2);
        rt.update(|s, _| s.identification.close_episode_numbers());
        frames(&mut rt, 2);
        tap(&mut rt, "tab-settings");
        tap(&mut rt, "settings-library");
        tap(&mut rt, "jf-add-server");
        tap(&mut rt, "jf-address");
        rt.state.close_jf_add();
        rt.key(rune::Key::Text("x".into()).into());
        frames(&mut rt, 2);
        assert!(rt.state.jf_flow.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn files_wrong_show_episode_numbers_and_folder_pin() {
        let root = std::env::temp_dir().join(format!(
            "starsync-files-dialogs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for rel in [
            "ShowA/[Grp] ShowA - 01.mkv",
            "ShowA/[Grp] ShowA - 03.mkv",
            "Alt/[Grp] ShowA - 02.mkv",
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, vec![0u8; 10]).unwrap();
        }
        let scan = files::scan_folder_sync(&root.to_string_lossy());
        let mut fake = std::collections::HashMap::new();
        fake.insert(root.to_string_lossy().into_owned(), scan);
        let mut rt = files_runtime(&root, fake);
        let entry = |id: u64, title: &str, alias: &str| {
            files::anilist::Entry::parse(&serde_json::json!({
                "id": id,
                "format": "TV",
                "title": {"english": title, "romaji": format!("{title} Romaji")},
                "synonyms": [alias],
                "seasonYear": 2023,
                "episodes": 12,
                "streamingEpisodes": [{"title": "Episode 2 - Second"}]
            }))
            .unwrap()
        };
        rt.update(|s, _| {
            s.identification.search_override = Some(vec![
                entry(42, "Pinned One", "ShowA"),
                entry(43, "Pinned Two", "ShowA"),
            ]);
        });
        tap(&mut rt, "showcard:showa");
        for key in ["show-wrong-show", "show-episode-numbers", "show-match-line"] {
            assert!(rt.find(key).is_some(), "{key} mounted on the show page");
        }
        assert_eq!(
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("show-match-line"))
                .and_then(|e| e.text.clone())
                .as_deref(),
            Some("Not matched on AniList")
        );
        tap(&mut rt, "show-wrong-show");
        frames(&mut rt, 2);
        assert!(rt.find("wrong-show-dialog").is_some(), "Wrong show? dialog mounted");
        assert!(rt.find("wrong-show-query").is_some());
        assert_eq!(rt.state.identification.wrong_show.as_ref().unwrap().query.text, "ShowA");
        assert!(rt.find("hit:42").is_some() && rt.find("hit:43").is_some(), "search hits mounted");
        assert!(rt.find("wrong-show-folder").is_some(), "folder selector shown for 2 folders");
        assert!(rt.find("wrong-show-cancel").is_some());
        // Pick a folder-scoped pin.
        let first_folder = rt.state.identification.wrong_show.as_ref().unwrap().folders[0].clone();
        tap(&mut rt, "wrong-show-folder");
        assert!(rt.find("wrong-show-folders-menu").is_some(), "folder dropdown opens anchored menu");
        assert!(rt.find("wrong-show-folder-show").is_some(), "show-wide choice present");
        tap(&mut rt, "wrong-show-folder-0");
        assert_eq!(rt.state.identification.wrong_show.as_ref().unwrap().folder.as_deref(), Some(first_folder.as_str()));
        tap(&mut rt, "hit:42");
        frames(&mut rt, 2);
        assert!(rt.find("wrong-show-dialog").is_none(), "dialog closes on pick");
        let pinned = rt.state.identification.folder_pins.get(&first_folder).expect("folder pin stored");
        assert_eq!(pinned.id, 42);
        // Reopen: folder pin offers Unpin; pick a show-wide pin.
        tap(&mut rt, "show-wrong-show");
        frames(&mut rt, 2);
        assert!(rt.find("wrong-show-unpin-0").is_some(), "folder unpin offered");
        tap(&mut rt, "hit:43");
        frames(&mut rt, 2);
        assert_eq!(rt.state.identification.show_pins.get("showa").map(|e| e.id), Some(43));
        frames(&mut rt, 2);
        assert_eq!(
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("show-title"))
                .and_then(|e| e.text.clone())
                .as_deref(),
            Some("Pinned Two")
        );
        let pill = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("show-pin-pill-text"))
            .expect("pin pill");
        assert_eq!(pill.text.as_deref(), Some("pinned"));
        let match_line = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("show-match-line"))
            .and_then(|e| e.text.clone())
            .unwrap_or_default();
        assert!(match_line.starts_with("AniList: Pinned Two"), "match line: {match_line}");
        // Remove the show pin from the dialog.
        tap(&mut rt, "show-wrong-show");
        frames(&mut rt, 2);
        assert!(rt.find("wrong-show-remove-pin").is_some());
        tap(&mut rt, "wrong-show-remove-pin");
        frames(&mut rt, 2);
        assert!(rt.state.identification.show_pins.is_empty());
        // Unpin the folder pin too.
        tap(&mut rt, "show-wrong-show");
        frames(&mut rt, 2);
        tap(&mut rt, "wrong-show-unpin-0");
        frames(&mut rt, 2);
        assert!(rt.state.identification.folder_pins.is_empty());
        // Esc closes an open Files dialog (after any anchored menu).
        tap(&mut rt, "show-wrong-show");
        frames(&mut rt, 2);
        assert!(rt.find("wrong-show-dialog").is_some());
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(rt.find("wrong-show-dialog").is_none(), "Esc closes Wrong show?");
        // Episode numbers dialog: set the first file to episode 5.
        tap(&mut rt, "show-episode-numbers");
        frames(&mut rt, 2);
        assert!(rt.find("episode-numbers-dialog").is_some());
        let rows = &rt.state.identification.episode_numbers.as_ref().unwrap().rows;
        assert!(!rows.is_empty());
        let season = rows[0].season;
        let key = format!("offset:{}", season.map(|n| n.to_string()).unwrap_or_else(|| "null".to_owned()));
        assert!(rt.find(&key).is_some(), "season field {key} mounted");
        rt.update(|s, _| {
            let d = s.identification.episode_numbers.as_mut().unwrap();
            d.rows[0].field = rune::TextEdit::new("5");
        });
        tap(&mut rt, "episode-numbers-save");
        frames(&mut rt, 2);
        assert!(rt.find("episode-numbers-dialog").is_none());
        let first_ep = rt.state.files_library().unwrap().show("showa").unwrap().seasons[0].distinct()[0].clone();
        assert_eq!(rt.state.identification.offset_of(&first_ep), 4, "offset = 5 - 1");
        assert!(
            rt.elements().into_iter().any(|e| e.text.as_deref() == Some("Episode 5")),
            "show rows show the shifted episode number"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn files_auto_matching_waits_for_visible_show() {
        let (root, fake) = files_fixture();
        let mut state = State::default();
        state.settings.folders = vec![root.to_string_lossy().into_owned()];
        state.files_scan_fake = Some(std::sync::Arc::new(std::sync::Mutex::new(fake)));
        state.library_source = state::LibrarySource::Files;
        state.tab = state::ShellTab::Schedule;
        let alias = files::anilist::Entry::parse(&serde_json::json!({
            "id": 99,
            "format": "TV",
            "title": {"english": "Auto Title"},
            "synonyms": ["ShowA"]
        }))
        .unwrap();
        state.identification.search_override = Some(vec![alias]);
        let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
        frames(&mut rt, 6);
        assert!(rt.state.identification.matches.is_empty(), "off the Files tab nothing is looked up");
        tap(&mut rt, "tab-library");
        frames(&mut rt, 8);
        assert!(
            rt.state.identification.matches.values().any(|m| m.entry.id == 99),
            "shown show card auto-matches: {:?}",
            rt.state.identification.matches
        );
        assert!(
            rt.elements()
                .into_iter()
                .any(|e| e.key.as_deref() == Some("showcard-title-showa") && e.text.as_deref() == Some("Auto Title")),
            "show card title shows the match"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn files_recent_meta_async_and_starting_visuals() {
        let (root, fake) = files_fixture();
        let ep1 = root.join("ShowA/[Grp] ShowA - 01.mkv").to_string_lossy().into_owned();
        let missing = root.join("Gone - 01.mkv").to_string_lossy().into_owned();
        let clip = root.join("clip.mp4").to_string_lossy().into_owned();
        let mut state = State::default();
        state.settings.folders = vec![root.to_string_lossy().into_owned()];
        state.settings.recent_files = vec![ep1.clone(), missing.clone()];
        state.files_scan_fake = Some(std::sync::Arc::new(std::sync::Mutex::new(fake)));
        state.library_source = state::LibrarySource::Files;
        state.files_place = state::FilesPlace::Recent;
        let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
        frames(&mut rt, 3);
        assert!(!rt.state.files_recent_meta(&missing).exists, "missing recent file marked");
        assert!(rt.state.files_recent_meta(&ep1).exists);
        assert!(rt.state.files_recent_meta(&ep1).size > 0, "recent size cached from state poll");
        assert!(rt.find("files-recent").is_some());
        assert!(
            rt.elements().into_iter().any(|e| e.text.as_deref() == Some("File not found")),
            "missing recent row shows File not found"
        );
        // Tile states: starting spinner, then playing.
        rt.update(|s, _| s.select_files_place(state::FilesPlace::Library));
        frames(&mut rt, 3);
        tap(&mut rt, "showcard:showa");
        frames(&mut rt, 2);
        rt.update(|s, _| s.files_starting = Some(ep1.clone()));
        frames(&mut rt, 1);
        assert!(rt.find(&format!("row-starting:{ep1}")).is_some(), "row starting spinner");
        assert!(rt.find(&format!("row-play:{ep1}")).is_none());
        rt.update(|s, _| {
            s.files_starting = None;
            s.now_playing_file = Some(ep1.clone());
        });
        frames(&mut rt, 1);
        assert!(rt.find(&format!("row-play:{ep1}")).is_some(), "row playing glyph");
        // Video card overlays: starting then playing.
        rt.update(|s, _| s.close_files_show());
        frames(&mut rt, 2);
        rt.update(|s, _| {
            s.now_playing_file = None;
            s.files_starting = Some(clip.clone());
        });
        frames(&mut rt, 1);
        assert!(rt.find("video-starting-0").is_some(), "video tile starting overlay");
        rt.update(|s, _| {
            s.files_starting = None;
            s.now_playing_file = Some(clip.clone());
        });
        frames(&mut rt, 1);
        assert!(rt.find("video-playing-0").is_some(), "video tile playing overlay");
        // Missing folder state comes from the scan result, not a view stat.
        let scan = files::scan_folder_sync(&root.join("no-such-folder").to_string_lossy());
        assert!(scan.root_missing);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn files_thumbnails_visible_delay_in_runtime() {
        struct CountGrabber(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl files::thumbnails::ThumbGrabber for CountGrabber {
            fn grab(&mut self, _path: &str) -> Option<files::thumbnails::GrabbedPoster> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                None
            }
        }
        let (root, fake) = files_fixture();
        let dir = std::env::temp_dir().join(format!(
            "starsync-thumb-delay-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = State::default();
        state.settings.folders = vec![root.to_string_lossy().into_owned()];
        state.files_scan_fake = Some(std::sync::Arc::new(std::sync::Mutex::new(fake)));
        state.library_source = state::LibrarySource::Files;
        state.waker = Some(std::sync::Arc::new(|| {}));
        state.identification.search_override = Some(Vec::new());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        state.thumb_service = Some(files::ThumbService::new(
            dir.clone(),
            Box::new(CountGrabber(std::sync::Arc::clone(&calls))),
            std::sync::Arc::new(|| {}),
        ));
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        frames(&mut rt, 2);
        assert!(rt.state.thumb_observer_seen, "tile visibility observers fired");
        frames(&mut rt, 4);
        assert_eq!(
            rt.state.thumb_service.as_ref().unwrap().request_count(),
            0,
            "fast pass holds under 120 ms"
        );
        frames(&mut rt, 6);
        assert!(
            rt.state.thumb_service.as_ref().unwrap().request_count() >= 1,
            "visible tile requests after the 120 ms on-screen delay"
        );
        let requested = rt.state.thumb_service.as_ref().unwrap().request_count();
        frames(&mut rt, 6);
        assert_eq!(
            rt.state.thumb_service.as_ref().unwrap().request_count(),
            requested,
            "no re-request loop after the request"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn element_rect(rt: &Runtime<State>, key: &str) -> Option<[f32; 4]> {
        rt.elements().iter().find(|e| e.key.as_deref() == Some(key)).map(|e| e.rect)
    }

    #[test]
    fn settings_body_scrolls_at_small_window_height() {
        // 480pt window: the Player page is taller than the body —
        // the bottom (version line) must be reachable by wheel.
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 480.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "tab-settings");
        // Let the 360ms fade-through exit of the library body finish
        // (it overlays the settings body while exiting).
        frames(&mut rt, 40);
        let (_, max_y) = rt.scroll_max_f64("settings-scroll").expect("settings viewport");
        assert!(max_y > 40.0, "page overflows the small window (max {max_y})");
        let (_, y0) = rt.find("settings-version").expect("version line mounted");
        assert!(y0 > 480.0, "version starts below the fold: {y0}");
        // Wheel over the content's left/title area (some rows
        // consume the wheel themselves; the title block does not).
        rt.set_wheel_glide(false);
        for _ in 0..8 {
            rt.wheel(400.0, 150.0, -400.0);
            frames(&mut rt, 12);
            let (_, off_y) = rt.scroll_offset_f64("settings-scroll").unwrap_or((0.0, 0.0));
            if off_y >= max_y - 0.5 {
                break;
            }
        }
        let (_, off_y) = rt.scroll_offset_f64("settings-scroll").expect("offset reads");
        assert!(off_y > 0.0, "wheel scrolled the settings body");
        let (_, y1) = rt.find("settings-version").expect("version line mounted");
        assert!(y1 < 480.0 && y1 > 60.0, "version reachable inside the window: {y1}");
    }

    #[test]
    fn library_rows_scroll_at_small_window_height() {
        let mut state = State::default();
        state.library_fake = Some(std::sync::Arc::new(fake_library()));
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 480.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        frames(&mut rt, 6);
        let (_, max_y) = rt.scroll_max_f64("library-rows").expect("library viewport");
        assert!(max_y > 40.0, "rows overflow the small window (max {max_y})");
        rt.set_wheel_glide(false);
        for _ in 0..8 {
            rt.wheel(120.0, 300.0, -400.0);
            frames(&mut rt, 12);
            let (_, off_y) = rt.scroll_offset_f64("library-rows").unwrap_or((0.0, 0.0));
            if off_y >= max_y - 0.5 {
                break;
            }
        }
        let (_, off_y) = rt.scroll_offset_f64("library-rows").expect("offset reads");
        assert!(off_y > 0.0, "wheel scrolled the library rows");
    }

    #[test]
    fn settings_fold_glides_clipped_then_settles() {
        // Dart `SettingFold`: AnimatedSize 320ms. Closed = body
        // unmounted; mid-glide the wrapper clips to a fraction of
        // the measured height; settled-open it is full height and
        // inside the card panel (panel clips at r16 — the spill fix).
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 2000.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "tab-settings");
        frames(&mut rt, 2);
        let body_key = "settings-fold-body-picture-more";
        assert!(element_rect(&rt, body_key).is_none(), "settled closed: body unmounted");
        tap(&mut rt, "settings-fold-picture-more");
        // tap() already advanced ~0.1s of the 0.32s glide.
        let mid = element_rect(&rt, body_key).expect("body mounting during the glide");
        assert!(mid[3] > 0.0, "glide has started opening: {mid:?}");
        frames(&mut rt, 60);
        let full = element_rect(&rt, body_key).expect("body mounted when open");
        assert!(full[3] > mid[3], "settled taller than mid-glide: {full:?} vs {mid:?}");
        assert!(rt.state.settings_fold_open("picture-more"));
        // Closing glides back down and unmounts.
        tap(&mut rt, "settings-fold-picture-more");
        frames(&mut rt, 60);
        assert!(element_rect(&rt, body_key).is_none(), "settled closed again");
    }

    #[test]
    fn settings_player_look_and_feel_theme_dropdown() {
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 1000.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        tap(&mut rt, "tab-settings");
        frames(&mut rt, 2);
        assert!(rt.find("player-look").is_some(), "Look & Feel section mounted");
        assert_eq!(rt.state.settings.theme_mode, starsync_core::ThemeMode::System);
        // A side-button push-to-talk chord must not make the dropdown
        // open at the side button's press; it opens at the primary click.
        let (tx_x, tx_y) = rt.find("theme-select").expect("theme select mounted");
        rt.pointer_move(28.0, 420.0);
        rt.button_down(28.0, 420.0, rune::PointerButton::Back);
        rt.frame(0.0);
        rt.pointer_move(tx_x, tx_y);
        rt.pointer_down(tx_x, tx_y);
        rt.pointer_up(tx_x, tx_y);
        frames(&mut rt, 2);
        rt.button_up(28.0, 420.0, rune::PointerButton::Back);
        rt.frame(0.0);
        let menu = rt.state.context_menu.as_ref().expect("Theme dropdown opens during the chord");
        assert_eq!(
            (menu.x, menu.y),
            (tx_x, tx_y),
            "dropdown anchors at the primary click, not the side-button press"
        );
        tap(&mut rt, "theme-system");
        frames(&mut rt, 1);
        assert!(rt.find("theme-menu").is_none());
        tap(&mut rt, "theme-select");
        assert!(rt.find("theme-menu").is_some(), "Theme dropdown opens");
        for key in ["theme-system", "theme-light", "theme-dark"] {
            assert!(rt.find(key).is_some(), "Theme option {key} mounted");
        }
        tap(&mut rt, "theme-dark");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.theme_mode, starsync_core::ThemeMode::Dark);
        assert!(rt.state.settings.is_dark(false), "Dark forces the dark palette");
        assert!(rt.find("theme-menu").is_none(), "picking closes the dropdown");
        tap(&mut rt, "theme-select");
        tap(&mut rt, "theme-light");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.theme_mode, starsync_core::ThemeMode::Light);
        assert!(!rt.state.settings.is_dark(true), "Light forces the light palette");
        tap(&mut rt, "theme-select");
        tap(&mut rt, "theme-system");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.theme_mode, starsync_core::ThemeMode::System);
        assert!(rt.state.settings.is_dark(true), "System follows the appearance");
    }

    #[test]
    fn library_card_titles_elide_to_card_width() {
        // Dart MediaCard: title/sub maxLines 1 + ellipsis
        // (cards.dart). Long English and CJK titles must elide
        // inside the 150pt poster card, never overlap neighbors.
        let mut fake = fake_library();
        let mut en = jf_item("longen", "The Absolutely Unnecessarily Long English Title Of This Film", "Movie");
        en.run_time_ticks = Some(90 * 60 * 10_000_000);
        let mut cjk = jf_item("longcjk", "これはとても長い日本語のタイトルです横に広がって隣のカードと重なってはいけません", "Movie");
        cjk.run_time_ticks = Some(90 * 60 * 10_000_000);
        fake.home.resume = vec![];
        fake.home.latest = vec![("view1".to_owned(), "Shows".to_owned(), vec![en, cjk])];
        let mut rt = library_runtime(fake);
        for id in ["longen", "longcjk"] {
            let info = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(&format!("jf-card-title-{id}")))
                .unwrap_or_else(|| panic!("title {id} mounted"));
            assert!(info.rect[2] <= 150.0, "title {id} elides to card width: {:?}", info.rect);
            assert!(info.truncate, "title {id} is in truncate mode");
            assert!(info.text_cut, "title {id} actually elided: {:?}", info.rect);
        }
        // The card itself stays 150 wide (no neighbor overlap).
        let card = element_rect(&rt, "jf-card-longen").expect("card mounted");
        assert_eq!(card[2], 150.0);
    }

    #[test]
    fn library_card_click_opens_details_with_episodes() {
        let mut rt = library_runtime(fake_library());
        tap(&mut rt, "jf-card-ep9");
        let details = rt.state.details.as_ref().expect("details opened");
        assert_eq!(details.item.id, "ep9", "episode card selects the episode item");
        assert_eq!(details.series.as_ref().map(|s| s.id.as_str()), Some("series1"), "its series loaded too");
        assert_eq!(details.episodes.len(), 2, "episode list landed");
        assert_eq!(details.episodes[0].id, "ep9");
        assert!(details.season_id.is_some(), "a season is picked");
        assert_eq!(rt.state.details_target().map(|i| i.id), Some("ep9".to_string()));
    }

    #[test]
    fn library_search_submit_and_slash_focus() {
        let mut fake = fake_library();
        fake.search = vec![jf_item("hit1", "Found One", "Movie")];
        let mut rt = library_runtime(fake);
        // `/` focuses search (nothing focused, library jellyfin body).
        rt.key(rune::KeyEvent::from(rune::Key::Text("/".to_owned())));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.presented_focus_key(), Some("library-search"), "/ focuses search");
        rt.update(|s, _tx| {
            s.library_search = rune::TextEdit::new("found");
            s.submit_library_search();
        });
        frames(&mut rt, 3);
        assert!(rt.find("search-results").is_some(), "results mounted");
        assert!(rt.find("jf-card-hit1").is_some(), "hit card mounted");
        tap(&mut rt, "search-clear");
        assert!(rt.state.library_search_term.is_none(), "clear returns to home rows");
        assert!(rt.find("row-continue-title").is_some());
    }

    #[test]
    fn link_recents_rows_have_distinct_keys() {
        let mut s = State::default();
        scene_link_demo(&mut s);
        for i in 0..5 {
            s.settings.add_recent_link(&format!("https://example.org/{i}"), "Clip", None, None, i);
        }
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(s, view::view, (960., 900.), env);
        frames(&mut rt, 2);
        for i in 0..3 {
            assert!(rt.find(&format!("link-recents-row-{i}")).is_some());
        }
    }

    #[test]
    fn library_link_tab_opens_and_remembers_without_session_note() {
        let mut rt = library_runtime(fake_library());
        tap(&mut rt, "source-link");
        assert!(rt.find("link-url").is_some() && rt.find("link-open").is_some());
        rt.state.link_text = rune::TextEdit::new("https://example.org/watch?v=1");
        tap(&mut rt, "link-open");
        frames(&mut rt, 3);
        // Dart remembers a link only once it goes up (`_go` adds the
        // recent on success); with nowhere to put it up, the note
        // shows and no recent is kept.
        assert_eq!(rt.state.settings.recent_links.len(), 0, "not remembered until sent");
        assert!(rt.find("link-hint").is_some(), "no session: plain-words hint line (flagged deviation)");
        assert!(rt.find("link-recents").is_none(), "no recents grid while empty (Dart)");
    }

    #[test]
    fn link_preview_card_shows_probe_metadata_and_recents_capture_it() {
        use media::{ProbedLink, ProbedTrack};
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let page = ProbedLink {
            title: "A nice video".to_owned(),
            uploader: "Some Channel".to_owned(),
            duration: Some(187.0),
            is_live: false,
            is_page: true,
            thumbnail: Some("https://img.example/thumb.jpg".to_owned()),
            tracks: vec![ProbedTrack {
                kind: "video".to_owned(),
                url: "https://cdn.example/v.mp4".to_owned(),
                headers: vec![],
                chunk_size: None,
                size: Some(10),
                pieces: None,
            }],
        };
        rt.state.preview_opener = Some(Box::new(
            media::FakeOpener::new().outcome_probed("https://www.youtube.com/watch?v=x", page.clone()),
        ));
        rt.state.sync.as_mut().unwrap().opener =
            Box::new(media::FakeOpener::new().outcome_probed("https://www.youtube.com/watch?v=x", page));
        tap(&mut rt, "tab-library");
        frames(&mut rt, 6);
        tap(&mut rt, "source-link");
        rt.state.link_text = rune::TextEdit::new("https://www.youtube.com/watch?v=x");
        frames(&mut rt, 30);
        assert!(rt.find("link-preview").is_some(), "preview card mounted");
        let text_of = |rt: &Runtime<State>, key: &str| {
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .and_then(|e| e.text.as_deref())
                .unwrap_or_default()
                .to_owned()
        };
        assert_eq!(text_of(&rt, "link-preview-title"), "A nice video");
        assert_eq!(
            text_of(&rt, "link-preview-subtitle"),
            "youtube.com · Some Channel · 3:07",
            "host · uploader · clock"
        );
        // Putting it up captures the metadata on the recent.
        tap(&mut rt, "link-open");
        frames(&mut rt, 6);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(_))),
            "swap sent after probe: {:?}",
            rec.sent()
        );
        let recent = &rt.state.settings.recent_links[0];
        assert_eq!(recent.title, "A nice video");
        assert_eq!(recent.thumb.as_deref(), Some("https://img.example/thumb.jpg"));
        assert_eq!(recent.subtitle.as_deref(), Some("youtube.com · Some Channel · 3:07"));
        assert!(recent.at_ms > 0, "recent stamped");
        assert!(rt.state.settings.link_preview("https://www.youtube.com/watch?v=x").is_some(), "preview kept");
        // A recent card tap fills the field and shows its preview at once.
        rt.state.link_text = rune::TextEdit::new("");
        frames(&mut rt, 3);
        // The card sits below the fold: wheel the page to it (on
        // presented rects, not layout ones).
        rt.set_wheel_glide(false);
        for _ in 0..16 {
            let (r, _) = rt.presented("link-recent-0").expect("recent card presented");
            if r[1] >= 80.0 && r[1] + r[3] <= 560.0 {
                break;
            }
            rt.wheel(480.0, 300.0, -240.0);
            frames(&mut rt, 2);
        }
        let (r, _) = rt.presented("link-recent-0").expect("recent card presented");
        rt.pointer_down(r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        rt.pointer_up(r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        frames(&mut rt, 4);
        assert_eq!(rt.state.link_text.text, "https://www.youtube.com/watch?v=x", "tap fills the field");
        frames(&mut rt, 3);
        assert_eq!(text_of(&rt, "link-preview-title"), "A nice video", "kept preview shows at once");
        // Right-click opens the menu; Remove takes it off.
        let (x, y) = rt.find("link-recent-0").unwrap();
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        frames(&mut rt, 3);
        assert!(rt.find("link-menu").is_some(), "link menu mounted");
        assert!(rt.find("link-menu-put-up").is_some());
        assert!(rt.find("link-menu-queue").is_some());
        assert!(rt.find("link-menu-remove").is_some());
        tap(&mut rt, "link-menu-remove");
        frames(&mut rt, 3);
        assert!(rt.state.settings.recent_links.is_empty(), "menu Remove forgets the recent");
    }

    #[test]
    fn link_preview_problem_gates_put_up_until_anyway() {
        use media::{ProbedLink, ProbedTrack};
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.state.preview_opener = Some(Box::new(
            media::FakeOpener::new().outcome_probe_failed("https://site/watch", "Sign-in required to watch this"),
        ));
        rt.state.sync.as_mut().unwrap().opener = Box::new(media::FakeOpener::new().outcome_probed(
            "https://site/watch",
            ProbedLink {
                title: "Watch".to_owned(),
                uploader: String::new(),
                duration: None,
                is_live: false,
                is_page: true,
                thumbnail: None,
                tracks: vec![ProbedTrack {
                    kind: "video".to_owned(),
                    url: "https://cdn.example/v.mp4".to_owned(),
                    headers: vec![],
                    chunk_size: None,
                    size: Some(10),
                    pieces: None,
                }],
            },
        ));
        tap(&mut rt, "tab-library");
        frames(&mut rt, 6);
        tap(&mut rt, "source-link");
        rt.state.link_text = rune::TextEdit::new("https://site/watch");
        frames(&mut rt, 30);
        assert!(rt.find("link-preview").is_some(), "problem preview card mounted");
        assert!(rt.find("link-put-up-anyway").is_some(), "anyway offered on a problem preview");
        tap(&mut rt, "link-open");
        frames(&mut rt, 4);
        assert!(
            !rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(_))),
            "problem refuses the put-up: {:?}",
            rec.sent()
        );
        assert_eq!(
            rt.state.link_note.as_deref(),
            Some("Sign-in required to watch this"),
            "plain-words problem under the field"
        );
        tap(&mut rt, "link-put-up-anyway");
        frames(&mut rt, 6);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(_))),
            "anyway puts it up: {:?}",
            rec.sent()
        );
    }

    #[test]
    fn library_files_tab_adds_folder_via_dialog() {
        let mut rt = library_runtime(fake_library());
        tap(&mut rt, "source-files");
        assert!(rt.find("files-empty").is_some(), "honest empty state");
        tap(&mut rt, "files-add-folder");
        let (_, options) = rt.file_dialog().expect("the press asked for a folder dialog");
        assert_eq!(options.title, "Add folder");
        let dir = std::env::temp_dir().join("starsync-folder-test");
        rt.resolve_file_dialog(Some(dir.clone())).unwrap();
        frames(&mut rt, 3);
        assert_eq!(rt.state.settings.folders.len(), 1);
        assert!(rt.find("folder-0").is_some(), "folder row listed");
        tap(&mut rt, "folder-remove-0");
        assert!(rt.state.settings.folders.is_empty(), "remove drops the folder");
    }


    /// A real temp-dir fixture library (files on disk, scanned for
    /// real, injected through the synchronous fake-scan seam):
    /// ShowA episodes 1 and 3 (gap at 2), a standalone movie, a clip.
    fn files_fixture() -> (std::path::PathBuf, std::collections::HashMap<String, files::FolderScan>) {
        let root = std::env::temp_dir().join(format!(
            "starsync-files-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for rel in [
            "ShowA/[Grp] ShowA - 01.mkv",
            "ShowA/[Grp] ShowA - 03.mkv",
            "A Film (2023).mkv",
            "clip.mp4",
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, vec![0u8; 10]).unwrap();
        }
        let scan = files::scan_folder_sync(&root.to_string_lossy());
        let mut fake = std::collections::HashMap::new();
        fake.insert(root.to_string_lossy().into_owned(), scan);
        (root, fake)
    }

    fn files_runtime(root: &std::path::Path, fake: std::collections::HashMap<String, files::FolderScan>) -> Runtime<State> {
        let mut state = State::default();
        state.settings.folders = vec![root.to_string_lossy().into_owned()];
        state.files_scan_fake = Some(std::sync::Arc::new(std::sync::Mutex::new(fake)));
        state.library_source = state::LibrarySource::Files;
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
        rt
    }

    #[test]
    fn anilist_show_can_be_corrected_and_reset() {
        let (root, fake) = files_fixture();
        let mut rt = files_runtime(&root, fake);
        assert!(!rt.state.identification.busy());
        tap(&mut rt, "showcard:showa");
        tap(&mut rt, "anilist-edit");
        assert_eq!(rt.state.identification.query.text, "ShowA");
        rt.update(|s, _| {
            let entry = files::anilist::Entry::parse(&serde_json::json!({
                "id":42, "format":"TV", "title":{"english":"Another title"}
            })).unwrap();
            s.identification.results.push(entry);
        });
        frames(&mut rt, 2);
        tap(&mut rt, "anilist-pick-42");
        tap(&mut rt, "offset-1");
        let m = rt.state.identification.matches.values().next().unwrap();
        assert_eq!((m.entry.id, m.offset), (42, 1));
        tap(&mut rt, "anilist-edit");
        tap(&mut rt, "anilist-clear");
        assert!(rt.state.identification.matches.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn files_large_season_scroll_preserves_gap_and_file_keys() {
        let (root, mut fake) = files_fixture();
        for n in 4..=90 {
            std::fs::write(root.join(format!("ShowA/[Grp] ShowA - {n:02}.mkv")), [0; 10]).unwrap();
        }
        fake.insert(root.to_string_lossy().into_owned(), files::scan_folder_sync(&root.to_string_lossy()));
        let mut rt = files_runtime(&root, fake);
        tap(&mut rt, "showcard:showa");
        frames(&mut rt, 8);
        let last = format!("filerow:{}", root.join("ShowA/[Grp] ShowA - 90.mkv").display());
        let gap = "gap:2 isn't in your folders";
        assert!(rt.find(gap).is_some());
        assert!(rt.find(&last).is_none());
        rt.update(|_, tx| tx.scroll_to_instant("files-main", 0.0, 100_000.0));
        frames(&mut rt, 8);
        assert!(rt.find(gap).is_none());
        assert!(rt.find(&last).is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn files_tab_shows_sections_show_page_gap_and_details() {
        let (root, fake) = files_fixture();
        let mut rt = files_runtime(&root, fake);
        let ep1 = root.join("ShowA/[Grp] ShowA - 01.mkv").to_string_lossy().into_owned();
        // Sidebar places + sections from the real scan.
        for key in ["place-library", "place-recent", "folder-0", "files-add-folder", "files-browse", "files-shows-grid", "showcard:showa", "files-movies-grid", "files-other-grid"] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        assert!(rt.find("files-section-shows").is_some(), "Shows header");
        assert!(rt.find("files-summary-text").is_some(), "summary line");

        // Show card → the show page: banner, next button, gap row,
        // episode rows (Episode 1, gap, Episode 3).
        tap(&mut rt, "showcard:showa");
        assert!(rt.find("showpage:showa").is_some(), "show page opens");
        assert!(rt.find("show-next").is_some(), "next-episode button");
        assert!(rt.find("gap:2 isn't in your folders").is_some(), "gap row for missing ep 2");
        assert!(rt.find(&format!("filerow:{ep1}")).is_some(), "episode row mounted");

        // Right-click on an episode row: Dart's Files menu (Play,
        // Copy-free: Add to queue / Play next only in a server) —
        // no invented file-details panel.
        let (x, y) = rt.find(&format!("filerow:{ep1}")).unwrap();
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        frames(&mut rt, 3);
        assert!(rt.find("files-menu").is_some(), "files menu mounted");
        assert!(rt.find("files-action-play").is_some(), "Play row");
        assert!(rt.find("files-action-add-queue").is_none(), "no queue rows offline");
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(rt.find("files-menu").is_none(), "Esc closes menu");
        assert!(rt.find("file-details").is_none(), "no file details panel");

        // Back to the library sections; show card right-click offers
        // the next episode + Open the show page.
        tap(&mut rt, "show-back");
        assert!(rt.find("showcard:showa").is_some(), "back to sections");
        let (x, y) = rt.find("showcard:showa").unwrap();
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        frames(&mut rt, 3);
        assert!(rt.find("files-action-open-show").is_some(), "show card menu has Open the show page");
        tap(&mut rt, "files-action-open-show");
        assert!(rt.find("showpage:showa").is_some(), "menu opened the show page");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn files_narrow_show_and_inspected_episode_target() {
        let (root, fake) = files_fixture();
        let mut rt = files_runtime(&root, fake);
        rt.state.open_files_show("showa");
        let env = Env { system_dark: true, scale: 1.0 };
        let mut narrow = Runtime::new(std::mem::take(&mut rt.state), view::view, (600.0, 720.0), env);
        frames(&mut narrow, 3);
        assert!(narrow.find("showpage:showa").is_some());
        assert_eq!(narrow.elements().iter().filter(|e| e.key.as_deref() == Some("files-chips")).count(), 1);

        let s = &mut narrow.state;
        s.local_open_fake = Some(Default::default());
        s.play_file_path(&root.join("clip.mp4").to_string_lossy());
        s.open_file_details(&root.join("ShowA/[Grp] ShowA - 01.mkv").to_string_lossy());
        let env = Env { system_dark: true, scale: 1.0 };
        let mut panel = Runtime::new(std::mem::take(s),
            |s, _| view::details::file_details_panel(s, &view::theme(true), true, false),
            (480.0, 720.0), env);
        frames(&mut panel, 3);
        tap(&mut panel, "file-details-next");
        assert!(panel.state.local_play.as_ref().unwrap().path.ends_with("ShowA - 03.mkv"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn files_play_offline_is_local_only_and_checkpoints_watch() {
        let (root, fake) = files_fixture();
        let ep1 = root.join("ShowA/[Grp] ShowA - 01.mkv").to_string_lossy().into_owned();
        let rec = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut rt = files_runtime(&root, fake);
        rt.state.local_open_fake = Some(rec.clone());
        rt.state.error = Some("previous media".into());
        // Tap on a file row plays it (Dart files tap = play).
        tap(&mut rt, "showcard:showa");
        tap(&mut rt, &format!("filerow:{ep1}"));
        frames(&mut rt, 3);
        assert_eq!(
            rec.lock().unwrap().clone(),
            vec![ep1.clone()],
            "local session opened (fake sink)"
        );
        assert!(rt.state.local_play.is_some(), "local-only playback");
        assert!(rt.state.error.is_none());
        assert!(rt.find("session-screen").is_some(), "player body");
        assert!(
            rt.state.status.contains("local file — not in a room"),
            "honest status: {}",
            rt.state.status
        );
        assert!(rt.find("controls-more").is_some(), "back affordance lives in the ⋯ menu (Minimal)");
        assert!(rt.find("control-next").is_some(), "next affordance (ep 3 past the gap)");

        // Simulate 300 s in (injected clocks) at a 1 h runtime.
        // Park the shell's own sampler at the same spot, paused, so
        // its real-clock samples can't move the watch backwards.
        rt.update(|s, _tx| {
            let lp = s.local_play.as_mut().expect("local play");
            lp.runtime = 3600.0;
            for i in 0..300i64 {
                lp.watch.sample(i as f64, true, true, 1_700_000_000_000 + i * 1000);
            }
            s.position = 299.0;
            s.duration = 3600.0;
            s.paused = true;
        });
        frames(&mut rt, 2);
        tap(&mut rt, "controls-more");
        tap(&mut rt, "more-leave");
        frames(&mut rt, 2);
        assert!(rt.state.local_play.is_none(), "left local playback");
        assert!(rt.find("session-screen").is_none(), "back in the library");
        let entry = rt
            .state
            .watch_store
            .entry_for_path(&ep1)
            .expect("part watch saved on leave");
        assert!(!entry.played);
        assert!(entry.resume_at > 250.0, "resume at {}", entry.resume_at);
        assert_eq!(rt.state.settings.recent_files.first().map(|p| p.as_str()), Some(ep1.as_str()));

        // Tapping the row again plays it (local open recorded a
        // second time) with the resume point armed in the watch.
        tap(&mut rt, &format!("filerow:{ep1}"));
        frames(&mut rt, 2);
        assert_eq!(rec.lock().unwrap().len(), 2, "row tap plays again");
        assert!(rt.find("file-details").is_none(), "no file details panel");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn files_play_connected_swaps_file_and_next_episode() {
        let (root, fake) = files_fixture();
        let ep1 = root.join("ShowA/[Grp] ShowA - 01.mkv");
        let ep3 = root.join("ShowA/[Grp] ShowA - 03.mkv");
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        rt.state.settings.folders = vec![root.to_string_lossy().into_owned()];
        rt.state.files_scan_fake = Some(std::sync::Arc::new(std::sync::Mutex::new(fake)));
        rt.state.library_source = state::LibrarySource::Files;
        rt.state.files_lib_dirty = true;
        frames(&mut rt, 3);
        assert!(rt.find("showcard:showa").is_some(), "fixture library mounted");

        tap(&mut rt, "showcard:showa");
        // Tap plays directly (Dart Files tap).
        tap(&mut rt, &format!("filerow:{}", ep1.to_string_lossy()));
        frames(&mut rt, 3);
        let swaps: Vec<String> = rec
            .sent()
            .iter()
            .filter_map(|msg| match msg {
                starsync_core::ClientMsg::Swap(intent) => Some(intent.media.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(swaps, vec!["[Grp] ShowA - 01.mkv".to_owned()], "ep1 put up");
        assert_eq!(
            rt.state.now_playing_file.as_deref(),
            Some(ep1.to_string_lossy().as_ref())
        );

        // Next episode: put ep3 up directly. Its row center sits past
        // the 720pt test viewport fold (y=739) since the AniList panel
        // was inserted between the banner and the rows, and Runtime
        // wheel does not scroll this nested page; the row press is
        // proven on ep1 through the same file_row handler, so drive
        // that handler's entry point for the past-the-gap swap.
        rt.update(|s, _| s.play_file_path(&ep3.to_string_lossy()));
        frames(&mut rt, 3);
        let swaps: Vec<String> = rec
            .sent()
            .iter()
            .filter_map(|msg| match msg {
                starsync_core::ClientMsg::Swap(intent) => Some(intent.media.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            swaps,
            vec![
                "[Grp] ShowA - 01.mkv".to_owned(),
                "[Grp] ShowA - 03.mkv".to_owned()
            ],
            "next episode (past the gap) put up"
        );
        let _ = ep3;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Online idle: welcomed, but no media broadcast yet — the
    /// Library stays reachable (connected-but-idle interim model).
    fn online_idle_runtime(rec: &RecordingLink) -> Runtime<State> {
        use starsync_core::WelcomeMessage;
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        let mut side = SyncSide {
            link: Box::new(rec.clone()),
            conn: Connection::with_seed(
                ConnectParams { host: "127.0.0.1".to_owned(), port: 18083, secret: "pw".to_owned(), name: "Rune".to_owned() },
                IdentityStore::ephemeral(),
                3,
            ),
            coord: Coordinator::new(),
            waker: waker.clone(),
            audio: false,
            opener: Box::new(media::FakeOpener::new()),
            jellyfin: None,
        };
        side.conn.begin(0);
        let welcome = starsync_core::ServerMsg::Welcome(WelcomeMessage {
            token: "tok".to_owned(),
            member_id: "m1".to_owned(),
            instance: "boot".to_owned(),
            ..WelcomeMessage::default()
        });
        side.conn.on_event(&sync::link::LinkEvent::Frame(welcome.clone()), 10);
        let mut sink = sync::coordinator::FakePlayer::default();
        side.coord.on_server_msg(&welcome, 10, &mut sink);
        let mut state = State::default();
        state.waker = Some(waker);
        state.sync = Some(side);
        state.library_fake = Some(std::sync::Arc::new(fake_library()));
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
        rt
    }

    #[test]
    fn idle_heartbeat_keeps_wire_traffic_without_rebuilding_the_room() {
        use starsync_core::{ClientMsg, Member, ServerMsg, StateBroadcast, WelcomeMessage};
        use sync::link::LinkEvent::Frame;
        let rec = RecordingLink::default();
        let mut room = StateBroadcast {
            members: vec![Member { id: "m1".into(), name: "Rune".into(), ..Default::default() }],
            ..Default::default()
        };
        let welcome = ServerMsg::Welcome(WelcomeMessage {
            token: "tok".into(), member_id: "m1".into(), instance: "boot".into(),
            state: Some(Box::new(room.clone())), ..Default::default()
        });
        rec.push(Frame(welcome.clone()));
        let mut rt = online_idle_runtime(&rec);
        frames(&mut rt, 60);
        // Backdate the coordinator heartbeat without sleeping or aging
        // the socket. Ping and the empty report are both due on this poll.
        let side = rt.state.sync.as_mut().unwrap();
        side.coord.on_server_msg(&welcome, sync::now_ms() - 1100, &mut sync::coordinator::FakePlayer::default());
        rec.clear_sent();
        let commits = rt.stats.commits;
        rec.push(Frame(ServerMsg::State(room.clone())));
        rt.frame(1.0 / 60.0);
        assert!(rec.sent().iter().any(|m| matches!(m, ClientMsg::Ping(_))));
        assert!(rec.sent().iter().any(|m| matches!(m, ClientMsg::Report(r) if r.media_id == Some(0))));
        assert_eq!(rt.stats.commits, commits);

        // A late guest joins without changing eventId. A duplicate in
        // the same drain must not mask the update.
        room.members.push(Member { id: "m2".into(), name: "Guest".into(), ..Default::default() });
        rec.push(Frame(ServerMsg::State(room.clone())));
        rec.push(Frame(ServerMsg::State(room.clone())));
        rt.frame(1.0 / 60.0);
        assert!(rt.stats.commits > commits);
        assert_eq!(rt.state.sync.as_ref().unwrap().coord.member_count(), 2);
        let commits = rt.stats.commits;
        room.members[1].name = "Renamed".into();
        rec.push(Frame(ServerMsg::State(room.clone())));
        rt.frame(1.0 / 60.0);
        assert!(rt.stats.commits > commits);
        room.members[1].gone_since = Some("2026-01-01T00:00:00Z".into());
        assert!(!quiet_room(&room), "reconnect labels show elapsed time");
    }

    #[test]
    fn details_panel_docked_episodes_watched_tick_and_mark_played() {
        let mut rt = library_runtime(fake_library());
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 60);
        for key in ["jf-details", "details-dock", "details-title", "details-play", "details-mark-played", "details-episode-ep9", "details-episode-ep10", "details-episode-sub-ep10"] {
            assert!(rt.find(key).is_some(), "{key} mounted in the docked panel");
        }
        tap(&mut rt, "details-mark-played");
        frames(&mut rt, 3);
        // Opened from the episode card: the subject is the episode
        // (Dart details_panel.dart:268-274).
        assert_eq!(rt.state.jf_marks, vec![("ep9".to_owned(), true)], "an opened episode's mark is its own");
        assert!(rt.state.details.as_ref().unwrap().item.user_data.played, "mark shows at once");
        assert!(rt.find("details-mark-unplayed").is_some(), "button flips to unwatched");
    }

    #[test]
    fn details_large_season_mounts_the_tail_on_scroll() {
        let mut fake = fake_library();
        fake.episodes.extend((0..200).map(|i| jf_item(&format!("tail-{i}"), "Episode", "Episode")));
        let mut rt = library_runtime(fake);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 12);
        assert!(rt.find("details-episode-tail-199").is_none());
        rt.update(|_, tx| tx.scroll_to_instant("details-scroll", 0.0, 100_000.0));
        frames(&mut rt, 8);
        assert!(rt.find("details-episode-tail-199").is_some());
        assert!(rt.find("details-episode-ep9").is_none());
    }

    #[test]
    fn details_play_swaps_jellyfin_ref_and_opens_player() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        let mut room = starsync_core::StateBroadcast {
            members: vec![starsync_core::Member {
                id: "m1".into(), presence: "in".into(), ..Default::default()
            }],
            transport: "held".into(),
            ..Default::default()
        };
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(room.clone())));
        frames(&mut rt, 2);
        assert!(!rt.state.player_open(), "idle: library is the body");
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 60);
        assert!(rt.find("details-play").is_some());
        tap(&mut rt, "details-play");
        frames(&mut rt, 4);
        let sent = rec.sent();
        let swap = sent.iter().find_map(|m| match m {
            ClientMsg::Swap(s) if s.media.jellyfin.is_some() => Some(s),
            _ => None,
        }).expect("jellyfin ref swap sent");
        assert_eq!(swap.media.jellyfin.as_ref().unwrap().item_id, "ep9", "series Play targets the next-up episode");
        assert!(rt.state.media_opened, "player body opens");
        assert!(rt.find("session-screen").is_some(), "player is the body after Play");
        assert!(rt.state.details.is_none(), "panel closes into the player");
        assert!(!sent.iter().any(|m| matches!(m, ClientMsg::Seek(_))));
        room.media_id = 1;
        room.event_id = 1;
        let mut media = swap.media.clone();
        media.swap_by = Some("m1".into());
        room.media = Some(media);
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(room)));
        frames(&mut rt, 3);
        assert!(rec.sent().iter().any(|m| matches!(m, ClientMsg::Seek(s) if s.position == 720.0)));
    }

    #[test]
    fn episode_double_tap_puts_it_up() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 60);
        assert!(rt.find("jf-details").is_some());
        assert!(rt.find("details-episode-ep9").is_some());
        // Single click targets ep9 in the series panel; the list stays.
        tap(&mut rt, "details-episode-ep9");
        assert_eq!(rt.state.details.as_ref().and_then(|d| d.target_id.as_deref()), Some("ep9"), "first tap picks");
        assert!(rt.find("details-episode-ep9").is_some(), "series list stays visible (Dart _tapEpisode)");
        assert!(rt.find("details-playable-title").is_some());
        // Second press within the 350 ms window puts the episode up.
        tap(&mut rt, "details-episode-ep9");
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(s) if s.media.jellyfin.as_ref().is_some_and(|r| r.item_id == "ep9"))),
            "second tap (double-click) puts the episode up: {:?}",
            rec.sent()
        );
    }

    #[test]
    fn episode_double_tap_window_expires_with_fake_clock() {
        // Timing: same-episode second tap < 350 ms plays; a slower
        // second tap only re-targets; a different episode resets.
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 60);
        rt.update(|s, _tx| s.tap_episode("ep9", 10.0));
        rt.update(|s, _tx| s.tap_episode("ep9", 10.2));
        frames(&mut rt, 2);
        assert!(rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(_))), "10.2 - 10.0 < 0.35 plays");
        // Next pair: gap 0.35 exactly does not play (Dart `<`).
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 60);
        rt.update(|s, _tx| s.tap_episode("ep9", 20.0));
        rt.update(|s, _tx| s.tap_episode("ep9", 20.35));
        frames(&mut rt, 2);
        assert!(!rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(_))), "0.35 window expired");
        assert_eq!(rt.state.details.as_ref().and_then(|d| d.target_id.as_deref()), Some("ep9"));
    }

    #[test]
    fn episode_row_single_click_targets_and_mark_hits_subject() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 60);
        assert!(rt.find("details-episode-ep9").is_some(), "series list mounted");
        tap(&mut rt, "details-episode-ep9");
        assert_eq!(rt.state.details.as_ref().and_then(|d| d.target_id.as_deref()), Some("ep9"));
        assert!(rt.find("details-episode-ep9").is_some(), "list stays after select (no invented page)");
        assert!(rt.find("episode-details-page").is_none(), "no episode page");
        // Opened from the episode card, the panel subject is the
        // episode; its mark hits the episode id.
        tap(&mut rt, "details-mark-played");
        frames(&mut rt, 3);
        assert_eq!(rt.state.jf_marks.last(), Some(&("ep9".to_owned(), true)));
        // Esc on a 1-level stack does nothing (no internal page to pop).
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 3);
        assert!(rt.state.details.is_some());
        assert_eq!(rt.state.details.as_ref().and_then(|d| d.target_id.as_deref()), Some("ep9"));
        // Double-click on row Play: the second tap puts up ep9 once.
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 60);
        tap(&mut rt, "details-episode-ep9");
        tap(&mut rt, "details-episode-ep9");
        frames(&mut rt, 3);
        assert!(rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(s) if s.media.jellyfin.as_ref().is_some_and(|r| r.item_id == "ep9"))));
    }

    #[test]
    fn opened_episode_card_targets_episode_in_series_panel_and_marks_episode() {
        // Dart details_panel `_load`: an episode item loads its series
        // too; the panel is the series panel with the episode targeted
        // (no episode page), and its subject is the episode.
        let mut fake = fake_library();
        let ep = fake.episodes[0].clone();
        let series = fake.details.item.clone();
        fake.details = crate::jellyfin::DetailsData {
            item: ep.clone(),
            series: Some(series),
            seasons: fake.details.seasons.clone(),
            next: Some(ep.clone()),
        };
        let mut rt = library_runtime(fake);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 10);
        let d = rt.state.details.as_ref().expect("details opened");
        assert!(d.series.is_some(), "series loaded for an episode item");
        assert!(d.item.kind() == starsync_core::jellyfin::ItemKind::Episode);
        assert_eq!(rt.state.details_target().map(|i| i.id), Some("ep9".to_owned()), "opened episode is the target");
        assert!(rt.find("details-episode-ep9").is_some(), "series panel shows its episode list");
        assert!(rt.find("episode-details-page").is_none());
        assert!(rt.find("details-playable-title").is_some(), "S2E9 line");
        // Mark acts on the episode id (subject = target episode).
        tap(&mut rt, "details-mark-played");
        assert_eq!(rt.state.jf_marks.last(), Some(&("ep9".to_owned(), true)), "episode mark");
        assert!(rt.find("details-mark-unplayed").is_some(), "button flips");
    }

    #[test]
    fn episode_row_pointer_taps_select_target_at_every_hit_shape() {
        // Pointer down/up at real coordinates (center, thumb, jittered,
        // slow), docked and floating panels: every shape targets ep9
        // and leaves the series list mounted; a stray release opens
        // nothing (there is no page to race anymore).
        use starsync_core::ClientMsg;
        for variant in ["center", "thumb", "jitter8", "slow"] {
            let rec = RecordingLink::default();
            let mut rt = online_idle_runtime(&rec);
            tap(&mut rt, "jf-card-ep9");
            frames(&mut rt, 60);
            assert!(rt.find("details-episode-ep9").is_some(), "row mounted ({variant})");
            let (x, y) = match variant {
                "thumb" => {
                    let r = element_rect(&rt, "details-thumb-ep9").expect("thumb rect");
                    (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5)
                }
                _ => rt.find("details-episode-ep9").unwrap(),
            };
            match variant {
                "jitter8" => {
                    rt.pointer_down(x, y);
                    rt.pointer_move(x, y + 8.0);
                    rt.pointer_up(x, y + 8.0);
                }
                "slow" => {
                    rt.pointer_down(x, y);
                    frames(&mut rt, 8);
                    rt.pointer_move(x + 3.0, y + 3.0);
                    rt.pointer_up(x + 3.0, y + 3.0);
                }
                _ => {
                    rt.pointer_down(x, y);
                    rt.pointer_up(x, y);
                }
            }
            frames(&mut rt, 6);
            assert!(rt.find("details-episode-ep9").is_some(), "{variant} keeps series list");
            assert_eq!(
                rt.state.details.as_ref().and_then(|d| d.target_id.as_deref()),
                Some("ep9"),
                "{variant} tap targets ep9"
            );
            assert!(rt.state.diagnostics_text().contains("episode tap ep9"), "{variant} diag");
            let (px, py) = rt.find("details-episode-ep9").unwrap();
            rt.pointer_up(px, py);
            frames(&mut rt, 3);
            assert!(!rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(_))), "{variant}: stray release does not put ep9 up");
        }
        for (w, h, scale) in [(900.0f32, 720.0f32, 2.0f32), (900.0, 720.0, 1.0), (720.0, 600.0, 1.0)] {
            let mut state = State::default();
            state.library_fake = Some(std::sync::Arc::new(fake_library()));
            let env = Env { system_dark: true, scale };
            let mut rt = Runtime::new(state, view::view, (w, h), env);
            rt.poll = Some(poll);
            rt.on_key = Some(on_key);
            rt.frame(0.0);
            frames(&mut rt, 6);
            tap(&mut rt, "jf-card-ep9");
            frames(&mut rt, 60);
            assert!(rt.find("details-float").is_some(), "floating panel at {w}x{h}");
            tap(&mut rt, "details-episode-ep9");
            assert!(rt.find("details-episode-ep9").is_some(), "list stays at {w}x{h}@{scale}");
            assert_eq!(rt.state.details.as_ref().and_then(|d| d.target_id.as_deref()), Some("ep9"));
        }
    }

    fn series_fake_library() -> state::LibraryFake {
        use starsync_core::UserData;
        let ticks = |mins: i64| mins * 60 * 10_000_000;
        let mut fake = fake_library();
        let mut s1 = jf_item("season1", "Season 1", "Season");
        s1.series_id = Some("series1".to_owned());
        s1.index_number = Some(1);
        s1.user_data = UserData { unplayed_item_count: Some(1), ..UserData::default() };
        let mut s2 = fake.details.seasons[0].clone();
        s2.series_id = Some("series1".to_owned());
        s2.index_number = Some(2);
        s2.user_data = UserData { unplayed_item_count: Some(1), ..UserData::default() };
        fake.details.seasons = vec![s1.clone(), s2];
        let mut ep1 = jf_item("ep1", "Pilot", "Episode");
        ep1.series_id = Some("series1".to_owned());
        ep1.series_name = Some("Star Show".to_owned());
        ep1.season_id = Some("season1".to_owned());
        ep1.parent_index_number = Some(1);
        ep1.index_number = Some(1);
        ep1.run_time_ticks = Some(ticks(24));
        ep1.overview = Some("Where it starts.".to_owned());
        let mut ep2 = jf_item("ep2", "Second", "Episode");
        ep2.series_id = Some("series1".to_owned());
        ep2.season_id = Some("season1".to_owned());
        ep2.parent_index_number = Some(1);
        ep2.index_number = Some(2);
        ep2.run_time_ticks = Some(ticks(24));
        ep2.user_data = UserData { played: true, ..UserData::default() };
        fake.series_episodes.insert("season1".to_owned(), vec![ep1, ep2]);
        fake.details.item.recursive_item_count = Some(21);
        fake.details.item.production_year = Some(2024);
        fake.details.item.overview = Some("A crew charting the quiet routes between stars.".to_owned());
        fake
    }

    #[test]
    fn large_season_tracks_only_nearby_episode_thumbnails() {
        let mut fake = series_fake_library();
        let episodes = (0..600).map(|i| jf_item(&format!("long-{i}"), "Episode", "Episode")).collect();
        fake.series_episodes.insert("season2".to_owned(), episodes);
        let mut rt = library_runtime(fake);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 8);
        tap(&mut rt, "details-open-show");
        frames(&mut rt, 5);
        rt.set_wheel_glide(false);
        let visible = |rt: &Runtime<State>| {
            let page = rt.state.series_page().unwrap();
            assert_eq!(page.episodes.len(), 600);
            rt.state.series_thumbs.items(&page.episodes).map(|e| e.id.clone()).collect::<Vec<_>>()
        };
        let first = visible(&rt);
        assert!(rt.find("episode-long-599").is_none());
        assert!((1..50).contains(&first.len()), "initial count {}", first.len());
        let [x, y, w, h] = key_rect(&rt, "series-page");
        rt.wheel(x + w * 0.5, y + h * 0.9, -4500.0);
        frames(&mut rt, 6);
        let next = visible(&rt);
        assert!(rt.find("episode-long-0").is_none());
        assert!((1..50).contains(&next.len()), "scrolled count {}", next.len());
        assert!(first.iter().all(|id| !next.contains(id)));
    }

    #[test]
    fn series_page_opens_from_details_and_renders_dart_elements() {
        let fake = series_fake_library();
        let mut rt = library_runtime(fake);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 20);
        assert!(rt.find("details-open-show").is_some(), "Open the show page button in details");
        tap(&mut rt, "details-open-show");
        assert_eq!(rt.state.browse_stack.len(), 2, "series route pushed");
        assert!(rt.find("series-page").is_some(), "series page mounted");
        for key in [
            "series-header", "series-title", "series-meta", "series-overview",
            "series-next", "series-add-queue", "series-mark-watched",
            "series-seasons", "season-season1", "season-season2",
            "episode-ep9", "episode-title-ep9", "episode-meta-ep9", "episode-overview-ep9",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        assert!(rt.find("series-remove-continue").is_some(), "show is in Continue");
        let text_of = |rt: &Runtime<State>, key: &str| {
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .and_then(|e| e.text.as_deref())
                .unwrap_or_default()
                .to_owned()
        };
        let meta = text_of(&rt, "series-meta");
        assert!(meta.contains("2024") && meta.contains("2 seasons") && meta.contains("21 episodes"), "meta: {meta}");
        // ep9 is resumable (12 min left): Dart's smart button says Resume.
        assert_eq!(text_of(&rt, "series-next-label"), "Resume S2E9");
        // Selected season is next-up's season (season2), episodes loaded.
        assert_eq!(rt.state.series_page().and_then(|p| p.season_id.clone()), Some("season2".to_owned()));
        // Overview tap expands / collapses (_more).
        assert!(!rt.state.series_page().unwrap().overview_more);
        tap(&mut rt, "series-overview");
        assert!(rt.state.series_page().unwrap().overview_more, "overview expands on tap");
        // Season chip switches the list (season1 has ep1/ep2).
        tap(&mut rt, "season-season1");
        assert_eq!(rt.state.series_page().and_then(|p| p.season_id.clone()), Some("season1".to_owned()));
        assert!(rt.find("episode-ep1").is_some(), "season 1 episodes mounted");
        assert!(rt.find("episode-ep9").is_none(), "season 2 tiles gone");
        let title = text_of(&rt, "episode-title-ep1");
        assert_eq!(title, "1. Pilot");
        let emeta = text_of(&rt, "episode-meta-ep1");
        assert!(emeta.contains("S1E1") && emeta.contains("24 min"), "episode meta: {emeta}");
        // Played episode carries its check badge.
        assert!(rt.find("episode-badge-ep2").is_some(), "played check");
        // Season mark acts on the season id.
        tap(&mut rt, "season-mark-watched");
        assert_eq!(rt.state.jf_marks.last(), Some(&("season1".to_owned(), true)));
        // Show mark asks first (confirmShowMark), then marks the show.
        tap(&mut rt, "series-mark-watched");
        assert!(rt.find("jf-confirm-mark").is_some(), "show mark confirmation opens");
        assert_eq!(rt.state.confirm_show_mark.as_ref().map(|c| c.played), Some(true));
        tap(&mut rt, "jf-confirm-mark-ok");
        frames(&mut rt, 2);
        assert_eq!(rt.state.jf_marks.last(), Some(&("series1".to_owned(), true)));
        assert!(rt.state.series_page().unwrap().episodes.iter().all(|e| e.user_data.played));
        // Next button selects the next episode in the details panel.
        tap(&mut rt, "series-next");
        frames(&mut rt, 5);
        assert_eq!(rt.state.selected_item_id(), Some("ep9"), "next selects S2E9");
        assert!(rt.find("details-playable-title").is_some());
        // Back: Esc pops the series route.
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 3);
        assert_eq!(rt.state.browse_stack.len(), 1, "Esc leaves the series page");
        assert!(rt.find("series-page").is_none());
    }

    #[test]
    fn series_page_shows_browser_crumbs_and_back_to_home() {
        let text_of = |rt: &Runtime<State>, key: &str| {
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .and_then(|e| e.text.as_deref())
                .unwrap_or_default()
                .to_owned()
        };
        let mut rt = library_runtime(series_fake_library());
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 20);
        tap(&mut rt, "details-open-show");
        frames(&mut rt, 6);
        assert!(rt.find("series-page").is_some(), "series page mounted");
        for key in ["library-crumbs", "library-back", "crumb-0", "crumb-1"] {
            assert!(rt.find(key).is_some(), "{key} on series page");
        }
        assert_eq!(
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some("crumb-0"))
                .and_then(|e| e.label.as_deref()),
            Some("Home")
        );
        let series_label = rt.state.browse_stack.last().map(|r| r.label()).unwrap_or_default();
        assert_eq!(series_label, "Star Show");
        assert_eq!(text_of(&rt, "crumb-1"), series_label, "series crumb uses the route label");
        // Breadcrumbs sit above the banner at the scroll top, under the bar inset.
        let crumbs = element_rect(&rt, "library-crumbs").expect("crumbs rect");
        let banner = element_rect(&rt, "series-header").expect("banner rect");
        assert!(crumbs[1] + crumbs[3] <= banner[1] + 1.0, "crumbs above banner: {crumbs:?} {banner:?}");
        assert!(crumbs[1] >= 60.0, "crumbs below the title bar: {crumbs:?}");
        // The image width used for the backdrop matches the laid-out banner width.
        let series_id = rt.state.series_page().map(|p| p.series.id.clone()).unwrap_or_default();
        let content_w = state::library::series_content_width(&rt.state, &series_id);
        assert!(
            (content_w - banner[2]).abs() <= 1.0,
            "backdrop width {content_w} matches banner width {} (cell {:?})",
            banner[2],
            rt.state.scroll_values(&format!("series:{series_id}"))
        );
        // Home crumb pops all the way to the root page.
        tap(&mut rt, "crumb-0");
        frames(&mut rt, 4);
        assert_eq!(rt.state.browse_stack.len(), 1, "crumb-0 returns to root");
        assert!(matches!(rt.state.browse_stack[0], state::library::BrowseRoute::Home));
        assert!(rt.find("series-page").is_none());
        assert!(rt.find("library-rows").is_some(), "home rows mounted");
        // Back button pops the series route too.
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 20);
        tap(&mut rt, "details-open-show");
        frames(&mut rt, 4);
        assert!(rt.find("series-page").is_some());
        tap(&mut rt, "library-back");
        frames(&mut rt, 4);
        assert_eq!(rt.state.browse_stack.len(), 1, "back returns to root");
        assert!(rt.find("series-page").is_none());
    }

    #[test]
    fn active_library_tab_returns_to_library_main_page() {
        let mut rt = library_runtime(series_fake_library());
        // Open a series page with the details panel also up.
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 20);
        tap(&mut rt, "details-open-show");
        frames(&mut rt, 4);
        assert!(rt.find("series-page").is_some());
        assert!(rt.state.details.is_some());
        assert!(rt.state.browse_stack.len() >= 2);
        // Clicking the already-active Library tab opens the main page.
        tap(&mut rt, "tab-library");
        assert_eq!(rt.state.tab, state::ShellTab::Library);
        assert_eq!(rt.state.browse_stack.len(), 1);
        assert!(matches!(rt.state.browse_stack[0], state::library::BrowseRoute::Home));
        assert!(rt.state.details.is_none(), "details panel closed");
        assert!(rt.find("series-page").is_none());
        assert!(rt.find("library-rows").is_some(), "Library main page shown");
        // Schedule → Library still switches normally (keeps the open page).
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 20);
        tap(&mut rt, "details-open-show");
        frames(&mut rt, 4);
        assert!(rt.find("series-page").is_some());
        tap(&mut rt, "tab-schedule");
        frames(&mut rt, 3);
        assert_eq!(rt.state.tab, state::ShellTab::Schedule);
        assert!(rt.find("schedule-screen").is_some());
        tap(&mut rt, "tab-library");
        frames(&mut rt, 3);
        assert_eq!(rt.state.tab, state::ShellTab::Library);
        assert!(rt.state.browse_stack.len() >= 2, "tab switch does not reset navigation");
        assert!(rt.find("series-page").is_some(), "series page restored after tab switch");
        // Active-tab click from that page resets, then closes details/search.
        tap(&mut rt, "tab-library");
        assert_eq!(rt.state.browse_stack.len(), 1);
        assert!(rt.state.details.is_none());
        rt.update(|s, _| {
            s.library_search_term = Some("star".to_owned());
        });
        frames(&mut rt, 2);
        assert!(rt.find("search-results").is_some());
        tap(&mut rt, "tab-library");
        assert!(rt.state.library_search_term.is_none(), "search cleared");
        assert!(rt.find("search-results").is_none());
        assert!(rt.find("library-rows").is_some());
    }

    #[test]
    fn active_library_tab_while_full_player_shrinks_to_mini() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        assert_eq!(rt.state.tab, state::ShellTab::Library);
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Full);
        tap(&mut rt, "tab-library");
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Mini, "full shrinks to mini");
        assert!(rt.find("mini-player").is_some());
        assert_eq!(rt.state.tab, state::ShellTab::Library);
    }

    #[test]
    fn series_page_episode_tile_tap_targets_and_double_tap_puts_up() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        rt.update(|s, _tx| s.library_fake = Some(std::sync::Arc::new(series_fake_library())));
        frames(&mut rt, 4);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 10);
        tap(&mut rt, "details-open-show");
        assert!(rt.find("episode-ep9").is_some(), "series page");
        // Single click on the episode tile selects it (details panel
        // lands on the episode target; tile shows selected check).
        tap(&mut rt, "episode-ep9");
        frames(&mut rt, 4);
        assert_eq!(rt.state.selected_item_id(), Some("ep9"), "tile click selects episode");
        assert_eq!(rt.state.series_page().and_then(|p| p.season_id.clone()), Some("season2".to_owned()));
        assert!(rt.state.details.is_some(), "details opened by select");
        assert_eq!(rt.state.details_target().map(|i| i.id), Some("ep9".to_owned()));
        assert!(rt.find("episode-badge-ep9").is_some(), "selected check on tile");
        // Second click within 350 ms puts it up (swap sent).
        tap(&mut rt, "episode-ep9");
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(s) if s.media.jellyfin.as_ref().is_some_and(|r| r.item_id == "ep9"))),
            "double tap puts ep9 up: {:?}",
            rec.sent()
        );
        // Fake-clock expiry: a slow second tap only re-targets.
        let rec2 = RecordingLink::default();
        let mut rt2 = online_idle_runtime(&rec2);
        rt2.update(|s, _tx| s.library_fake = Some(std::sync::Arc::new(series_fake_library())));
        frames(&mut rt2, 4);
        tap(&mut rt2, "jf-card-ep9");
        frames(&mut rt2, 10);
        tap(&mut rt2, "details-open-show");
        rt2.update(|s, _tx| s.series_episode_tap("ep9", 5.0));
        rt2.update(|s, _tx| s.series_episode_tap("ep9", 5.4));
        frames(&mut rt2, 2);
        assert!(!rec2.sent().iter().any(|m| matches!(m, ClientMsg::Swap(_))), "0.4 s apart does not play");
    }

    #[test]
    fn series_page_header_add_queue_and_season_card_route() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        rt.update(|s, _tx| {
            let mut store = crate::jellyfin::AccountsStore::ephemeral();
            store.upsert(crate::jellyfin::JellyfinAccount {
                server_id: "srv1".to_owned(),
                server_name: "Server".to_owned(),
                server_version: String::new(),
                urls: vec!["http://jf.example:8096".to_owned()],
                user_id: "u".to_owned(),
                user_name: "me".to_owned(),
                user_image_tag: None,
                token: "T".to_owned(),
                expired: false,
            });
            s.jellyfin_accounts = Some(std::sync::Arc::new(std::sync::Mutex::new(store)));
            s.library_account = Some("srv1".to_owned());
            s.home_server = Some("srv1".to_owned());
            s.library_fake = Some(std::sync::Arc::new(series_fake_library()));
        });
        frames(&mut rt, 4);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 6);
        rt.update(|s, _tx| {
            if let Some(side) = &mut s.sync {
                let mut sink = sync::coordinator::FakePlayer::default();
                side.coord.on_server_msg(
                    &starsync_core::ServerMsg::State(starsync_core::StateBroadcast::default()),
                    10,
                    &mut sink,
                );
            }
        });
        tap(&mut rt, "details-open-show");
        tap(&mut rt, "series-add-queue");
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "add")),
            "series Add to queue queues the next episode: {:?}",
            rec.sent()
        );
        // A season card from activate opens the series route on that
        // season (Dart browse_scope.dart:449-455).
        let mut s = State::default();
        let mut season = jf_item("season2", "Season 2", "Season");
        season.series_id = Some("series1".to_owned());
        season.series_name = Some("Star Show".to_owned());
        s.activate_card_item("srv1", &season);
        let page = s.series_page().expect("season card opens series page");
        assert_eq!(page.season_id.as_deref(), Some("season2"));
        assert_eq!(page.series.id, "series1");
    }

    fn right_click(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} mounted"));
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        frames(rt, 3);
    }

    #[test]
    fn jellyfin_card_right_click_menu_and_double_click_put_up() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        right_click(&mut rt, "jf-card-ep9");
        assert!(rt.find("jellyfin-menu").is_some(), "anchored menu mounted");
        for key in [
            "jf-action-putUp", "jf-action-addToQueue", "jf-action-playNext",
            "jf-action-markWatched", "jf-action-removeFromContinue",
            "jf-action-openShow", "jf-action-copyTitle", "jf-action-openInJellyfin",
        ] {
            assert!(rt.find(key).is_some(), "{key} row");
        }
        // Esc closes the menu.
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(rt.find("jellyfin-menu").is_none());
        // Put up from the menu sends the Jellyfin swap.
        right_click(&mut rt, "jf-card-ep9");
        tap(&mut rt, "jf-action-putUp");
        frames(&mut rt, 3);
        assert!(rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(s) if s.media.jellyfin.as_ref().is_some_and(|r| r.item_id == "ep9"))));
        assert!(rt.find("jellyfin-menu").is_none(), "pick closes the menu");

        // Double-click on a card puts it up (Dart MediaCard._tap 350 ms).
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        let (x, y) = rt.find("jf-card-ep9").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        frames(&mut rt, 1);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(s) if s.media.jellyfin.as_ref().is_some_and(|r| r.item_id == "ep9"))),
            "second card click within 350 ms puts ep9 up: {:?}",
            rec.sent()
        );

        // Series card menu: mark asks for confirmation first.
        let mut fake = fake_library();
        fake.home.resume = vec![];
        fake.home.latest = vec![("view1".to_owned(), "Shows".to_owned(), vec![fake.details.item.clone()])];
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        rt.update(|s, _tx| {
            s.home = Some(fake.home.clone().into());
            s.home_server = Some(String::new());
            s.library_fake = Some(std::sync::Arc::new(fake));
        });
        frames(&mut rt, 4);
        right_click(&mut rt, "jf-card-series1");
        assert!(rt.find("jf-action-markWatched").is_some());
        tap(&mut rt, "jf-action-markWatched");
        assert!(rt.find("jf-confirm-mark").is_some(), "show mark confirmation");
        tap(&mut rt, "jf-confirm-mark-cancel");
        assert!(rt.state.jf_marks.is_empty(), "cancel marks nothing");
        right_click(&mut rt, "jf-card-series1");
        tap(&mut rt, "jf-action-markWatched");
        tap(&mut rt, "jf-confirm-mark-ok");
        frames(&mut rt, 2);
        assert_eq!(rt.state.jf_marks.last(), Some(&("series1".to_owned(), true)));
        // Series double-click resolves its next episode.
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        let mut fake = fake_library();
        fake.home.resume = vec![];
        fake.home.latest = vec![("view1".to_owned(), "Shows".to_owned(), vec![fake.details.item.clone()])];
        rt.update(|s, _tx| {
            s.home = Some(fake.home.clone().into());
            s.home_server = Some(String::new());
            s.library_fake = Some(std::sync::Arc::new(fake));
        });
        frames(&mut rt, 4);
        let (x, y) = rt.find("jf-card-series1").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        frames(&mut rt, 1);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(s) if s.media.jellyfin.as_ref().is_some_and(|r| r.item_id == "ep9"))),
            "series double-click puts up next episode: {:?}",
            rec.sent()
        );
        // Open the show page from the card menu.
        let mut rt = library_runtime(fake_library());
        right_click(&mut rt, "jf-card-ep9");
        tap(&mut rt, "jf-action-openShow");
        assert!(rt.find("series-page").is_some(), "Open the show page opens the series route");
    }

    #[test]
    fn episode_row_and_details_more_right_click_menus() {
        let mut rt = library_runtime(fake_library());
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 20);
        right_click(&mut rt, "details-episode-ep9");
        assert_eq!(rt.state.details.as_ref().and_then(|d| d.target_id.as_deref()), Some("ep9"), "right-click targets the row first");
        assert!(rt.find("jellyfin-menu").is_some());
        for key in ["jf-action-putUp", "jf-action-markWatched", "jf-action-copyTitle", "jf-action-openInJellyfin"] {
            assert!(rt.find(key).is_some(), "{key}");
        }
        tap(&mut rt, "jf-action-markWatched");
        frames(&mut rt, 2);
        assert_eq!(rt.state.jf_marks.last(), Some(&("ep9".to_owned(), true)), "mark hits the episode");
        // Details ⋮ opens the subject's full action list.
        let (x, y) = rt.find("details-more").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        frames(&mut rt, 3);
        assert!(rt.find("jellyfin-menu").is_some(), "⋮ menu mounted");
        assert!(rt.find("jf-action-copyTitle").is_some());
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(rt.find("jellyfin-menu").is_none());
    }

    #[test]
    fn series_page_season_and_tile_right_click_menus() {
        let mut rt = library_runtime(series_fake_library());
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 10);
        tap(&mut rt, "details-open-show");
        right_click(&mut rt, "season-season1");
        assert!(rt.find("jellyfin-menu").is_some(), "season chip menu");
        assert!(rt.find("jf-action-markWatched").is_some());
        assert!(rt.find("jf-action-putUp").is_none(), "season is not playable");
        assert!(rt.find("jf-action-openShow").is_none(), "already on the show page");
        assert!(rt.find("jf-action-copyTitle").is_some());
        tap(&mut rt, "jf-action-markWatched");
        frames(&mut rt, 2);
        assert_eq!(rt.state.jf_marks.last(), Some(&("season1".to_owned(), true)));
        right_click(&mut rt, "episode-ep9");
        assert!(rt.find("jellyfin-menu").is_some(), "episode tile menu");
        assert!(rt.find("jf-action-putUp").is_some());
        assert!(rt.find("jf-action-openShow").is_none(), "show page already open");
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        // Series header ⋮ and season ⋮ open menus.
        tap(&mut rt, "series-more");
        frames(&mut rt, 3);
        assert!(rt.find("jellyfin-menu").is_some(), "series more menu");
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
    }

    #[test]
    fn files_connected_menu_queue_chat_menus_fire() {
        use starsync_core::{ChatNotice, ClientMsg, FeedMessage, ServerMsg, StateBroadcast};
        // Files right-click menu in a server: Play, Add to queue, Play next.
        let (root, fake) = files_fixture();
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        rt.update(|s, _tx| {
            s.settings.folders = vec![root.to_string_lossy().into_owned()];
            s.files_scan_fake = Some(std::sync::Arc::new(std::sync::Mutex::new(fake)));
            s.library_source = state::LibrarySource::Files;
            s.files_lib_dirty = true;
            if let Some(side) = &mut s.sync {
                let mut sink = sync::coordinator::FakePlayer::default();
                side.coord.on_server_msg(&ServerMsg::State(StateBroadcast::default()), 10, &mut sink);
            }
        });
        frames(&mut rt, 3);
        tap(&mut rt, "showcard:showa");
        let ep1 = root.join("ShowA/[Grp] ShowA - 01.mkv").to_string_lossy().into_owned();
        right_click(&mut rt, &format!("filerow:{ep1}"));
        assert!(rt.find("files-menu").is_some());
        assert!(rt.find("files-action-play").is_some());
        assert!(rt.find("files-action-add-queue").is_some(), "server: queue rows");
        assert!(rt.find("files-action-play-next").is_some());
        tap(&mut rt, "files-action-add-queue");
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "add")),
            "files menu add queues: {:?}",
            rec.sent()
        );
        let _ = std::fs::remove_dir_all(&root);

        // Queue row right-click menu (Play now, Remove, Copy title,
        // Copy link + Open in browser for a direct link).
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(queue_state(vec![qdirect("q1", "m2")]))));
        frames(&mut rt, 4);
        tap(&mut rt, "up-next-button");
        right_click(&mut rt, "queue-row-q1");
        assert!(rt.find("queue-menu").is_some(), "queue menu mounted");
        for key in ["queue-menu-play", "queue-menu-remove", "queue-menu-copy-title", "queue-menu-copy-link", "queue-menu-open"] {
            assert!(rt.find(key).is_some(), "{key}");
        }
        assert!(rt.find("queue-menu-jellyfin").is_none(), "no Jellyfin ref on a direct link");
        tap(&mut rt, "queue-menu-remove");
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(q) if q.op == "remove" && q.id.as_deref() == Some("q1"))),
            "queue menu remove sent"
        );

        // Chat message right-click menu: Copy message (+ link rows).
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        tap(&mut rt, "strip-chat");
        {
            let coord = &mut rt.state.sync.as_mut().unwrap().coord;
            coord.on_server_msg(
                &ServerMsg::Chat(ChatNotice {
                    text: "watch https://example.org/video please".to_owned(),
                    from: "Bob".to_owned(),
                    from_id: "m2".to_owned(),
                    ..ChatNotice::default()
                }),
                1_700_000_060_000,
                &mut sync::coordinator::FakePlayer::default(),
            );
        }
        tap(&mut rt, "strip-chat");
        tap(&mut rt, "strip-chat");
        frames(&mut rt, 4);
        right_click(&mut rt, "feed-line-0");
        assert!(rt.find("chat-menu").is_some(), "chat menu mounted");
        assert!(rt.find("chat-menu-copy-message").is_some());
        assert!(rt.find("chat-menu-copy-link").is_some(), "message link row");
        assert!(rt.find("chat-menu-open").is_some());
        tap(&mut rt, "chat-menu-copy-message");
        frames(&mut rt, 3);
        assert!(rt.find("chat-menu").is_none(), "pick closes menu");
        // A message without a link offers only Copy message.
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        tap(&mut rt, "strip-chat");
        {
            let coord = &mut rt.state.sync.as_mut().unwrap().coord;
            coord.on_server_msg(
                &ServerMsg::Chat(ChatNotice {
                    text: "no link here".to_owned(),
                    from: "Bob".to_owned(),
                    from_id: "m2".to_owned(),
                    ..ChatNotice::default()
                }),
                1_700_000_060_000,
                &mut sync::coordinator::FakePlayer::default(),
            );
        }
        tap(&mut rt, "strip-chat");
        tap(&mut rt, "strip-chat");
        frames(&mut rt, 4);
        right_click(&mut rt, "feed-line-0");
        assert!(rt.find("chat-menu").is_some());
        assert!(rt.find("chat-menu-copy-link").is_none());
        let _ = FeedMessage::default();
    }

    #[test]
    fn library_header_chips_select_and_second_click_pops_home() {
        let mut rt = library_runtime(fake_library());
        assert!(rt.find("library-header-chips").is_some(), "header chips mounted");
        assert!(rt.find("library-strip").is_none(), "home strip hidden on Library tab (Dart libraryStrip:false)");
        tap(&mut rt, "library-view1");
        assert_eq!(rt.state.browse_stack.len(), 2, "chip opens library route");
        assert!(rt.state.browse_page().is_some());
        // Selected chip's second click pops to Home (Dart popTo(0)).
        tap(&mut rt, "library-view1");
        assert_eq!(rt.state.browse_stack.len(), 1, "second click pops to Home");
        assert!(rt.state.browse_page().is_none());
    }

    #[test]
    fn library_header_chips_mouse_drag_scrolls_without_opening() {
        let mut fake = fake_library();
        for i in 2..=14 {
            let mut view = jf_item(&format!("view{i}"), &format!("Library {i}"), "CollectionFolder");
            view.collection_type = Some("tvshows".to_owned());
            fake.home.views.push(view);
        }
        let mut rt = library_runtime(fake);
        frames(&mut rt, 4);
        let (max, _) = rt.scroll_max_f64("library-header-chips").expect("header chips scroll");
        assert!(max > 80.0, "header chips overflow: {max}");
        let before = rt.scroll_offset_f64("library-header-chips").expect("offset").0;
        let r = key_rect(&rt, "library-view1");
        let (cx, cy) = (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        rt.pointer_down(cx, cy);
        for step in 1..=5 {
            rt.pointer_move(cx - step as f32 * 24.0, cy);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(cx - 120.0, cy);
        frames(&mut rt, 3);
        let after = rt.scroll_offset_f64("library-header-chips").expect("offset").0;
        assert!(
            after > before + 20.0,
            "dragging a chip scrolled header chips: {before} -> {after}"
        );
        assert_eq!(rt.state.browse_stack.len(), 1, "drag did not open a library");
        assert!(rt.state.browse_page().is_none());
    }

    #[test]
    fn details_season_chips_mouse_drag_scrolls_and_still_selects() {
        let mut fake = fake_library();
        fake.details.seasons = (1..=16)
            .map(|i| {
                let mut season = jf_item(&format!("season{i}"), &format!("Season {i}"), "Season");
                season.series_id = Some("series1".to_owned());
                season.index_number = Some(i);
                season
            })
            .collect();
        let mut rt = library_runtime(fake);
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 8);
        assert!(rt.find("jf-details").is_some(), "details panel mounted");
        let (max, _) = rt.scroll_max_f64("details-seasons").expect("season chips scroll");
        assert!(max > 30.0, "season chips overflow: {max}");
        let selected_before = rt.state.details.as_ref().and_then(|d| d.season_id.clone());
        let before = rt.scroll_offset_f64("details-seasons").expect("offset").0;
        let r = key_rect(&rt, "details-season-season2");
        let (cx, cy) = (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        rt.pointer_down(cx, cy);
        for step in 1..=5 {
            rt.pointer_move(cx - step as f32 * 20.0, cy);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(cx - 100.0, cy);
        frames(&mut rt, 3);
        let after = rt.scroll_offset_f64("details-seasons").expect("offset").0;
        assert!(
            after > before + 20.0,
            "dragging a season chip scrolled the row: {before} -> {after}"
        );
        assert_eq!(
            rt.state.details.as_ref().and_then(|d| d.season_id.clone()),
            selected_before,
            "drag did not select a season"
        );
        rt.update(|_, tx| tx.stop_scroll("details-seasons"));
        frames(&mut rt, 2);
        tap(&mut rt, "details-season-season4");
        frames(&mut rt, 2);
        assert_eq!(
            rt.state.details.as_ref().and_then(|d| d.season_id.clone()),
            Some("season4".to_owned()),
            "plain season chip click still selects"
        );
    }

    #[test]
    fn no_account_panel_switches_sources_and_opens_inline_signin() {
        let mut rt = runtime();
        tap(&mut rt, "no-jf-files");
        assert_eq!(rt.state.library_source, state::LibrarySource::Files, "Files card switches source");
        tap(&mut rt, "source-jellyfin");
        tap(&mut rt, "jellyfin-link");
        assert!(rt.find("jf-sign-in").is_some(), "inline sign-in panel mounted");
        assert!(rt.find("jf-address").is_some(), "address field mounted");
        assert!(rt.find("jf-connect").is_some(), "Connect button mounted");
        assert_eq!(rt.state.tab, state::ShellTab::Library, "stays in the library (no Settings jump)");
        assert!(rt.state.jf_adding);
    }

    #[test]
    fn expired_and_offline_status_banners_reconnect_retry_and_esc() {
        fn account_state(expired: bool) -> State {
            let mut s = State::default();
            let mut store = crate::jellyfin::AccountsStore::ephemeral();
            store.upsert(crate::jellyfin::JellyfinAccount {
                server_id: "srv1".to_owned(),
                server_name: "My Server".to_owned(),
                server_version: String::new(),
                urls: vec!["http://jf.example:8096".to_owned()],
                user_id: "u".to_owned(),
                user_name: "me".to_owned(),
                user_image_tag: None,
                token: "T".to_owned(),
                expired,
            });
            s.jellyfin_accounts = Some(std::sync::Arc::new(std::sync::Mutex::new(store)));
            s.library_account = Some("srv1".to_owned());
            s.library_fake = Some(std::sync::Arc::new(fake_library()));
            s
        }
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(account_state(true), view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        frames(&mut rt, 6);
        assert!(rt.find("jf-status-banner").is_some(), "expired banner mounted");
        let bar = element_rect(&rt, "library-floating-bar").expect("floating bar");
        let banner_text = element_rect(&rt, "jf-status-text").expect("banner text rect");
        assert!(
            banner_text[1] >= bar[1] + bar[3],
            "expired banner sits uncovered below the floating bar: banner {banner_text:?} bar {bar:?}"
        );
        let text_of = |rt: &Runtime<State>| {
            rt.elements().iter().find(|e| e.key.as_deref() == Some("jf-status-text"))
                .and_then(|e| e.text.as_deref()).unwrap_or_default().to_owned()
        };
        assert!(text_of(&rt).contains("Sign-in to My Server expired. Reconnect to keep browsing."), "{}", text_of(&rt));
        tap(&mut rt, "jf-status-action");
        assert!(rt.find("jf-reconnect-layer").is_some(), "reconnect dialog opens");
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(rt.find("jf-reconnect-layer").is_none(), "Esc closes reconnect");

        // Offline: "Can't reach <name>: <error>" + Retry.
        let mut s = account_state(false);
        s.home = Some(s.library_fake.as_ref().unwrap().home.clone().into());
        s.home_server = Some("srv1".to_owned());
        s.library_offline_error = Some("connection refused".to_owned());
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(s, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        frames(&mut rt, 6);
        assert!(rt.find("jf-status-banner").is_some(), "offline banner mounted");
        let bar = element_rect(&rt, "library-floating-bar").expect("floating bar");
        let banner_text = element_rect(&rt, "jf-status-text").expect("banner text rect");
        assert!(
            banner_text[1] >= bar[1] + bar[3],
            "offline banner sits uncovered below the floating bar: banner {banner_text:?} bar {bar:?}"
        );
        assert_eq!(text_of(&rt), "Can't reach My Server: connection refused");
        tap(&mut rt, "jf-status-action");
        frames(&mut rt, 2);
        assert!(rt.state.library_offline_error.is_none(), "Retry clears the error (refresh)");
    }

    #[test]
    fn browse_location_persists_and_restores_per_server() {
        use crate::state::library::{decode_browse_stack, encode_browse_stack, BrowseRoute, LibrarySort};
        let mut s = State::default();
        let mut store = crate::jellyfin::AccountsStore::ephemeral();
        store.upsert(crate::jellyfin::JellyfinAccount {
            server_id: "srv1".to_owned(),
            server_name: "S".to_owned(),
            server_version: String::new(),
            urls: vec!["http://jf.example:8096".to_owned()],
            user_id: "u".to_owned(),
            user_name: "me".to_owned(),
            user_image_tag: None,
            token: "T".to_owned(),
            expired: false,
        });
        s.jellyfin_accounts = Some(std::sync::Arc::new(std::sync::Mutex::new(store)));
        s.library_account = Some("srv1".to_owned());
        s.library_fake = Some(std::sync::Arc::new(series_fake_library()));
        let mut folder = jf_item("view1", "Shows", "CollectionFolder");
        folder.collection_type = Some("tvshows".to_owned());
        folder.is_folder = true;
        s.open_top_library(folder.clone(), Some("added"));
        let series = s.library_fake.as_ref().unwrap().details.item.clone();
        s.push_series("srv1", series.clone(), Some("season1".to_owned()));
        assert_eq!(s.browse_stack.len(), 3);
        let saved = {
            let store = s.jellyfin_accounts.as_ref().unwrap().lock().unwrap();
            store.browse_location("srv1").cloned().expect("saved location")
        };
        let decoded = decode_browse_stack(&saved).expect("decodes");
        assert_eq!(decoded.len(), 3);
        assert!(matches!(&decoded[1], BrowseRoute::Library(p) if p.folder.id == "view1" && p.sort == LibrarySort::Added));
        assert!(matches!(&decoded[2], BrowseRoute::Series(p) if p.series.id == "series1" && p.season_id.as_deref() == Some("season1")));
        // Duplicate/unknown routes are skipped; decodes always start Home.
        let dirty = serde_json::json!([
            {"r": "home"},
            {"r": "lib", "id": "view1", "name": "Shows", "type": "CollectionFolder", "collectionType": "tvshows", "isFolder": true},
            {"r": "lib", "id": "view1", "name": "Shows", "type": "CollectionFolder", "collectionType": "tvshows"},
            {"r": "mystery", "id": "x"},
        ]);
        let decoded = decode_browse_stack(&dirty).unwrap();
        assert_eq!(decoded.len(), 2, "dupes and unknown skipped");
        // A fresh state on the same store restores the saved stack.
        let mut s2 = State::default();
        s2.jellyfin_accounts = s.jellyfin_accounts.clone();
        s2.library_account = Some("srv1".to_owned());
        s2.library_fake = Some(std::sync::Arc::new(series_fake_library()));
        s2.restore_browse_location();
        assert_eq!(s2.browse_stack.len(), 3);
        assert!(matches!(&s2.browse_stack[1], BrowseRoute::Library(p) if p.folder.id == "view1" && p.sort == LibrarySort::Added));
        let page = s2.series_page().expect("series route restored");
        assert_eq!(page.season_id.as_deref(), Some("season1"));
        assert_eq!(page.episodes.len(), 2, "restored series page loaded its episodes");
        let _ = encode_browse_stack(&s2.browse_stack);
    }

    fn heavy_library_rows() -> state::LibraryFake {
        use starsync_core::UserData;
        let ticks = |mins: i64| mins * 60 * 10_000_000;
        let mut fake = fake_library();
        let mut resume = Vec::new();
        for i in 0..24 {
            let mut item = jf_item(&format!("c{i}"), &format!("Continue {i}"), "Movie");
            item.run_time_ticks = Some(ticks(90));
            item.user_data = UserData {
                playback_position_ticks: ticks(30),
                ..UserData::default()
            };
            resume.push(item);
        }
        fake.home.resume = resume;
        fake.home.next_up.clear();
        let mut latest = Vec::new();
        for i in 0..24 {
            let mut item = jf_item(&format!("m{i}"), &format!("Film {i}"), "Movie");
            item.run_time_ticks = Some(ticks(100));
            latest.push(item);
        }
        fake.home.latest = vec![("view1".to_owned(), "Shows".to_owned(), latest)];
        fake
    }

    fn assert_row_cards_cover(
        rt: &Runtime<State>,
        row_key: &str,
        prefix: &str,
        count: usize,
        card_w: f32,
    ) {
        let row = key_rect(rt, row_key);
        let cell = rt.state.scroll_values(row_key);
        let gap = state::library::CARD_GAP;
        let pitch = card_w + gap;
        let first = (cell[0] / pitch).floor() as usize;
        let last = (((cell[0] + row[2]) / pitch).ceil() as usize).min(count);
        assert!(
            first < last,
            "{row_key}: visible range {first}..{last} at x={}",
            cell[0]
        );
        let mut spans = Vec::new();
        for i in first..last {
            let key = format!("jf-card-{prefix}{i}");
            let rect = element_rect(rt, &key)
                .unwrap_or_else(|| panic!("{row_key}: visible card {i} not mounted at x={}", cell[0]));
            spans.push((rect[0], rect[0] + rect[2]));
        }
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let first_x = spans[0].0;
        let last_r = spans.last().unwrap().1;
        assert!(
            first_x <= row[0] + 1.0,
            "{row_key}: first visible card starts inside row: card {first_x}, row left {}",
            row[0]
        );
        if last < count {
            assert!(
                last_r >= row[0] + row[2] - gap - 1.0,
                "{row_key}: mounted cards reach right edge: card right {last_r}, row right {}",
                row[0] + row[2]
            );
        }
        for w in spans.windows(2) {
            let between = w[1].0 - w[0].1;
            assert!(
                (between - gap).abs() <= 0.6,
                "{row_key}: blank gap {between} between mounted cards (expected {gap})"
            );
        }
    }

    fn drag_card(rt: &mut Runtime<State>, card_key: &str, total_dx: f32, steps: u32) {
        let r = key_rect(rt, card_key);
        let (cx, cy) = (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        rt.pointer_down(cx, cy);
        for step in 1..=steps {
            rt.pointer_move(cx + total_dx * step as f32 / steps as f32, cy);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(cx + total_dx, cy);
    }

    #[test]
    fn home_rows_remount_visible_cards_during_fast_scroll() {
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        for (row_key, prefix, card_w, count) in [
            ("row-continue-cards", "c", 260.0f32, 24usize),
            ("row-latest-view1-cards", "m", 150.0, 24),
        ] {
            frames(&mut rt, 4);
            assert_row_cards_cover(&rt, row_key, prefix, count, card_w);
            assert!(
                rt.find(&format!("jf-card-{prefix}23")).is_none(),
                "{row_key}: offscreen tail stays unmounted at x=0"
            );
            let (max_before, _) = rt.scroll_max_f64(row_key).expect("row scroll max");
            assert!(max_before > 500.0, "{row_key} overflows: {max_before}");
            // Jump far: the moving content observer must remount the new range.
            let mid = (max_before * 0.45) as f32;
            rt.update(|_, tx| tx.scroll_to_x(row_key, mid));
            frames(&mut rt, 4);
            let at_mid = rt.scroll_offset_f64(row_key).expect("offset").0;
            assert!(
                (at_mid - f64::from(mid)).abs() < 2.0,
                "{row_key} jump landed: {at_mid} vs {mid}"
            );
            assert_row_cards_cover(&rt, row_key, prefix, count, card_w);
            // Horizontal wheel notches scroll natively and keep the viewport mounted.
            let row_rect = key_rect(&rt, row_key);
            let before = at_mid;
            rt.set_wheel_glide(false);
            for _ in 0..3 {
                rt.wheel_event(
                    rune::WheelEvent::new(-120.0, 0.0)
                        .at(row_rect[0] + 100.0, row_rect[1] + 24.0)
                        .notch(true),
                );
                frames(&mut rt, 4);
                assert_row_cards_cover(&rt, row_key, prefix, count, card_w);
            }
            let after = rt.scroll_offset_f64(row_key).expect("offset").0;
            assert!(
                after > before + 30.0,
                "{row_key} horizontal wheel scrolled: {before} -> {after}"
            );
            let (max_after, _) = rt.scroll_max_f64(row_key).expect("row scroll max");
            assert!(
                (max_after - max_before).abs() < 0.5,
                "{row_key} extent unchanged by mounting: {max_before} -> {max_after}"
            );
        }
    }

    #[test]
    fn home_row_mouse_drag_coast_stop_bounds_and_clicks() {
        let row_key = "row-latest-view1-cards";
        // Plain click still opens the card.
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        tap(&mut rt, "jf-card-m0");
        frames(&mut rt, 20);
        assert!(rt.state.details.is_some(), "plain card click opens details");

        // Dragging a card scrolls the row and does not press it.
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        drag_card(&mut rt, "jf-card-m0", -120.0, 4);
        frames(&mut rt, 3);
        assert!(rt.state.details.is_none(), "drag must not press the card");
        assert!(
            rt.scroll_offset_f64(row_key).expect("offset").0 > 50.0,
            "drag scrolled the row"
        );

        // Dragging the gap/background of the row scrolls it too.
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        let row = key_rect(&rt, row_key);
        let gx = row[0] + 150.0 + state::library::CARD_GAP * 0.5;
        let gy = row[1] + 30.0;
        rt.pointer_down(gx, gy);
        for step in 1..=4 {
            rt.pointer_move(gx - step as f32 * 30.0, gy);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(gx - 120.0, gy);
        frames(&mut rt, 3);
        assert!(
            rt.scroll_offset_f64(row_key).expect("offset").0 > 50.0,
            "drag from row gap scrolled"
        );
        assert!(rt.state.details.is_none(), "gap drag did not press a card");

        // A pointer that stops before release does not fling.
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        let r = key_rect(&rt, "jf-card-m1");
        let (cx, cy) = (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        rt.pointer_down(cx, cy);
        for step in 1..=6 {
            rt.pointer_move(cx - step as f32 * 24.0, cy);
            rt.frame(1.0 / 60.0);
        }
        frames(&mut rt, 15);
        rt.pointer_up(cx - 144.0, cy);
        rt.frame(1.0 / 60.0);
        let released = rt.scroll_offset_f64(row_key).expect("offset").0;
        frames(&mut rt, 12);
        let settled = rt.scroll_offset_f64(row_key).expect("offset").0;
        assert!(
            (settled - released).abs() < 0.6,
            "stopped release does not coast: {released} -> {settled}"
        );

        // Quick release flings, decelerates and keeps cards mounted every frame.
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        let r = key_rect(&rt, "jf-card-m2");
        let (cx, cy) = (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        rt.pointer_down(cx, cy);
        for step in 1..=8 {
            rt.pointer_move(cx - step as f32 * 30.0, cy);
            rt.frame(1.0 / 60.0);
            assert_row_cards_cover(&rt, row_key, "m", 24, 150.0);
        }
        rt.pointer_up(cx - 240.0, cy);
        rt.frame(1.0 / 60.0);
        let release = rt.scroll_offset_f64(row_key).expect("offset").0;
        assert!(release > 150.0, "drag moved one-to-one: {release}");
        let mut prev = release;
        let mut deltas = Vec::new();
        for _ in 0..24 {
            rt.frame(1.0 / 60.0);
            let x = rt.scroll_offset_f64(row_key).expect("offset").0;
            deltas.push(x - prev);
            assert!(x >= prev - 0.01, "coast monotonic: {prev} -> {x}");
            assert_row_cards_cover(&rt, row_key, "m", 24, 150.0);
            prev = x;
        }
        assert!(
            prev > release + 20.0,
            "momentum coasted: release {release} -> {prev}"
        );
        let early: f64 = deltas[..3].iter().sum();
        let late: f64 = deltas[deltas.len() - 3..].iter().sum();
        assert!(
            early > 0.0 && late < early * 0.5,
            "coast decelerates: early {early}, late {late}"
        );

        // A fling toward the end stops at the row bound.
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        let (max, _) = rt.scroll_max_f64(row_key).expect("row scroll max");
        rt.update(|_, tx| tx.scroll_to_x(row_key, (max - 25.0) as f32));
        frames(&mut rt, 4);
        drag_card(&mut rt, "jf-card-m23", -160.0, 6);
        frames(&mut rt, 30);
        let landed = rt.scroll_offset_f64(row_key).expect("offset").0;
        assert!(
            (landed - max).abs() < 0.6,
            "fling stops at row bound: {landed} vs {max}"
        );
        frames(&mut rt, 10);
        let still = rt.scroll_offset_f64(row_key).expect("offset").0;
        assert!((still - landed).abs() < 0.6, "settled at bound: {landed} -> {still}");
    }

    #[test]
    fn home_row_declarative_drag_coasts_and_wheel_takes_over() {
        let row_key = "row-latest-view1-cards";
        // A fling runs on Rune's scroll physics and settles by itself.
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        drag_card(&mut rt, "jf-card-m1", -240.0, 8);
        rt.frame(1.0 / 60.0);
        let release = rt.scroll_offset_f64(row_key).expect("offset").0;
        let mut rest = release;
        let mut still = 0;
        for _ in 0..600 {
            rt.frame(1.0 / 60.0);
            let x = rt.scroll_offset_f64(row_key).expect("offset").0;
            if (x - rest).abs() < 0.01 {
                still += 1;
                if still >= 10 {
                    rest = x;
                    break;
                }
            } else {
                still = 0;
            }
            rest = x;
        }
        assert!(
            rest > release + 20.0,
            "release coasted: {release} -> {rest}"
        );
        frames(&mut rt, 30);
        let settled = rt.scroll_offset_f64(row_key).expect("offset").0;
        assert!(
            (settled - rest).abs() < 0.5,
            "fling settled: {rest} -> {settled}"
        );
        assert!(rt.find(row_key).is_some(), "row still mounted");

        // A wheel takes over from the coast (fling stops, no further coast).
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        drag_card(&mut rt, "jf-card-m1", -240.0, 8);
        rt.frame(1.0 / 60.0);
        let rr = key_rect(&rt, row_key);
        let before_wheel = rt.scroll_offset_f64(row_key).expect("offset").0;
        rt.wheel_event(
            rune::WheelEvent::new(60.0, 0.0)
                .at(rr[0] + 100.0, rr[1] + 24.0)
                .notch(true),
        );
        frames(&mut rt, 60);
        let after_wheel = rt.scroll_offset_f64(row_key).expect("offset").0;
        assert!(
            after_wheel <= before_wheel + 1.0,
            "opposite wheel took over (fling did not keep coasting right): {before_wheel} -> {after_wheel}"
        );
        frames(&mut rt, 20);
        let rest = rt.scroll_offset_f64(row_key).expect("offset").0;
        assert!(
            (rest - after_wheel).abs() < 0.5,
            "wheel-settled row at rest: {after_wheel} -> {rest}"
        );

        // Pressing a coasting row catches it (stops the coast) without pressing the card.
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        drag_card(&mut rt, "jf-card-m1", -240.0, 8);
        rt.frame(1.0 / 60.0);
        let r = key_rect(&rt, "jf-card-m1");
        let (cx, cy) = (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        rt.frame(1.0 / 60.0);
        let caught = rt.scroll_offset_f64(row_key).expect("offset").0;
        frames(&mut rt, 12);
        let settled = rt.scroll_offset_f64(row_key).expect("offset").0;
        assert!(
            (settled - caught).abs() < 0.6,
            "click-to-catch stopped the coast: {caught} -> {settled}"
        );
        assert!(
            rt.state.details.is_none(),
            "click-to-catch did not press the moving card"
        );

        // Leaving the tab unmounts the viewport; coming back has no stale coast.
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        drag_card(&mut rt, "jf-card-m1", -240.0, 8);
        rt.frame(1.0 / 60.0);
        tap(&mut rt, "tab-schedule");
        assert!(rt.find(row_key).is_none(), "tab switch unmounted row");
        tap(&mut rt, "tab-library");
        frames(&mut rt, 2);
        let offset = rt.scroll_offset_f64(row_key).expect("remounted offset").0;
        frames(&mut rt, 20);
        let later = rt.scroll_offset_f64(row_key).expect("remounted offset").0;
        assert!(
            (later - offset).abs() < 0.6,
            "no stale fling after remount: {offset} -> {later}"
        );

        // Source change unmounts the Jellyfin rows too.
        let mut rt = library_runtime(heavy_library_rows());
        frames(&mut rt, 4);
        drag_card(&mut rt, "jf-card-m1", -240.0, 8);
        rt.frame(1.0 / 60.0);
        tap(&mut rt, "source-link");
        assert!(rt.find(row_key).is_none(), "source switch unmounted row");
    }

    #[test]
    fn schedule_card_mouse_drag_tap_and_right_click_menu() {
        let rec = RecordingLink::default();
        let mut rt = online_idle_runtime(&rec);
        rt.poll = None;
        rt.update(|s, _| {
            let side = s.sync.as_mut().expect("sync side");
            let welcome = starsync_core::ServerMsg::Welcome(starsync_core::WelcomeMessage {
                token: "tok".to_owned(),
                member_id: "m1".to_owned(),
                instance: "boot".to_owned(),
                ..starsync_core::WelcomeMessage::default()
            });
            side.conn.on_event(&sync::link::LinkEvent::Frame(welcome), sync::now_ms());
            crate::schedule::demo(s);
        });
        rt.frame(0.0);
        frames(&mut rt, 4);
        rt.update(|s, tx| {
            let x = s.schedule_today_x();
            tx.scroll_to_instant("schedule-board", x, 0.0);
        });
        frames(&mut rt, 4);
        right_click(&mut rt, "card-1-7");
        assert!(rt.find("schedule-menu").is_some(), "right click opens schedule menu");
        tap(&mut rt, "schedule-menu-queue");
        frames(&mut rt, 2);
        assert!(rt.find("schedule-menu").is_none());
        let before = rt.scroll_offset_f64("schedule-board").expect("board offset").0;
        let (cx, cy) = rt.find("card-1-7").expect("card mounted");
        rt.pointer_down(cx, cy);
        for step in 1..=5 {
            rt.pointer_move(cx - step as f32 * 20.0, cy);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(cx - 100.0, cy);
        frames(&mut rt, 3);
        assert!(
            rt.scroll_offset_f64("schedule-board").expect("board offset").0 > before + 20.0,
            "dragging the card scrolls the board"
        );
        assert!(rt.find("schedule-menu").is_none(), "drag does not open the menu");
        rt.update(|s, tx| {
            tx.stop_scroll("schedule-board");
            let x = s.schedule_today_x();
            tx.scroll_to_instant("schedule-board", x, 0.0);
        });
        frames(&mut rt, 4);
        tap(&mut rt, "card-1-7");
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Demo: playing episode"),
            "plain card tap still plays after mouse drag"
        );
    }

    #[test]
    fn files_chips_drag_scrolls_with_native_momentum() {
        let mut state = State::default();
        scene_files_demo(&mut state);
        state.settings.folders = (0..12)
            .map(|i| format!("/demo/folder-{i:02}-with-a-long-name"))
            .collect();
        let mut rt = seeded_library_runtime(state, 520.0, 720.0);
        frames(&mut rt, 4);
        let (max, _) = rt.scroll_max_f64("files-chips").expect("chips scroll");
        assert!(max > 40.0, "files chips overflow: {max}");
        let before_place = rt.state.files_place.clone();
        let r = key_rect(&rt, "chip-library");
        let (cx, cy) = (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5);
        rt.pointer_down(cx, cy);
        for step in 1..=5 {
            rt.pointer_move(cx - step as f32 * 24.0, cy);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(cx - 120.0, cy);
        frames(&mut rt, 3);
        assert!(
            rt.scroll_offset_f64("files-chips").expect("offset").0 > 20.0,
            "dragging a chip scrolled the chips row"
        );
        assert_eq!(
            rt.state.files_place, before_place,
            "drag released the chip without pressing it"
        );
    }

    #[test]
    fn horizontal_row_mouse_drag_and_hover_arrows_scroll() {
        let mut fake = fake_library();
        let mut many: Vec<starsync_core::JellyfinItem> = Vec::new();
        for i in 0..12 {
            let mut m = jf_item(&format!("m{i}"), &format!("Film {i}"), "Movie");
            m.run_time_ticks = Some(90 * 60 * 10_000_000);
            many.push(m);
        }
        fake.home.latest = vec![("view1".to_owned(), "Shows".to_owned(), many)];
        let mut rt = library_runtime(fake);
        let (row_x, row_y) = rt.find("row-latest-view1-cards").expect("row mounted");
        let before = rt.scroll_offset_f64("row-latest-view1-cards").map(|(x, _)| x).unwrap_or(0.0);
        // Left-mouse drag left across the row moves the horizontal
        // viewport (Dart HScroll dragDevices all pointer kinds).
        rt.pointer_down(row_x + 200.0, row_y + 20.0);
        for step in 1..=6 {
            rt.pointer_move(row_x + 200.0 - step as f32 * 30.0, row_y + 20.0);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(row_x + 20.0, row_y + 20.0);
        frames(&mut rt, 3);
        let after = rt.scroll_offset_f64("row-latest-view1-cards").map(|(x, _)| x).unwrap_or(0.0);
        assert!(after > before + 10.0, "mouse drag scrolled the row: {before} -> {after}");
        // Hover shows the page arrows; Next pages further, Previous back.
        let (rx, ry) = rt.find("row-latest-view1-cards").unwrap();
        rt.pointer_move(rx + 50.0, ry + 30.0);
        frames(&mut rt, 3);
        assert!(rt.find("row-latest-view1-cards-next").is_some(), "hover arrows shown");
        let before_next = rt.scroll_offset_f64("row-latest-view1-cards").map(|(x, _)| x).unwrap_or(0.0);
        tap(&mut rt, "row-latest-view1-cards-next");
        frames(&mut rt, 8);
        let after_next = rt.scroll_offset_f64("row-latest-view1-cards").map(|(x, _)| x).unwrap_or(0.0);
        assert!(after_next > before_next, "Next arrow paged the row: {before_next} -> {after_next}");
        rt.pointer_move(rx + 50.0, ry + 30.0);
        frames(&mut rt, 3);
        tap(&mut rt, "row-latest-view1-cards-prev");
        frames(&mut rt, 8);
        let after_prev = rt.scroll_offset_f64("row-latest-view1-cards").map(|(x, _)| x).unwrap_or(0.0);
        assert!(after_prev < after_next, "Previous arrow paged back: {after_next} -> {after_prev}");
    }

    #[test]
    fn p0_chat_visible_beside_floating_details_at_small_widths() {
        // P0-6: at 960 and 720 the floating details card must never
        // cover the chat dock (its right edge stays inside the body
        // box, Dart `Positioned(right: 0)`), and the chat panel must
        // be mounted inside the window.
        for (w, h) in [(960.0f32, 720.0f32), (720.0, 600.0)] {
            let rec = RecordingLink::default();
            let mut seed = online_idle_runtime(&rec);
            let state = std::mem::replace(&mut seed.state, State::default());
            let env = Env { system_dark: true, scale: 1.0 };
            let mut rt = Runtime::new(state, view::view, (w, h), env);
            rt.poll = Some(poll);
            rt.on_key = Some(on_key);
            rt.frame(0.0);
            rt.update(|s, _tx| {
                s.chat_open = true;
            });
            frames(&mut rt, 6);
            tap(&mut rt, "jf-card-ep9");
            frames(&mut rt, 60);
            assert!(rt.find("details-float").is_some(), "floating details at {w}x{h}");
            let chat = element_rect(&rt, "chat-panel").expect("chat panel mounted");
            assert!(
                chat[0] >= 0.0 && chat[0] + chat[2] <= w + 1.0,
                "chat inside the window at {w}x{h}: {chat:?}"
            );
            let float = element_rect(&rt, "details-float").expect("float rect");
            assert!(
                float[0] + float[2] <= chat[0] + 1.0,
                "details float left of the chat dock at {w}x{h}: float={float:?} chat={chat:?}"
            );
        }
    }

    #[test]
    fn members_card_headroom_fill_tracks_available_width() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime_brb_w(&rec, true, 1280., 720.);
        let mut state = queue_state(vec![]);
        state.media.as_mut().unwrap().relay = Some(starsync_core::MediaRelay {
            source: "m2".into(), live: true, rate: 4_000_000, need: 1_000_000,
            ..Default::default()
        });
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(state)));
        frames(&mut rt, 6);
        tap(&mut rt, "server-label");
        frames(&mut rt, 20);
        let bar = element_rect(&rt, "headroom-bar").unwrap();
        let fill = element_rect(&rt, "headroom-fill").unwrap();
        assert!(bar[2] > 0. && (bar[2] - fill[2]).abs() < 1., "{bar:?} {fill:?}");
    }

    #[test]
    fn members_card_opens_from_strip_label_with_delivery_line() {
        use starsync_core::Presence;
        let rec = RecordingLink::default();
        let mut rt = online_runtime_brb_w(&rec, true, 1280.0, 720.0);
        frames(&mut rt, 6);
        assert!(rt.find("server-label").is_some(), "strip label mounted wide");
        let label = rt
            .elements()
            .iter()
            .find(|e| e.key.as_deref() == Some("server-ready"))
            .and_then(|e| e.text.as_deref())
            .unwrap_or_default()
            .to_owned();
        // The seeded connection reads retrying after the rebuild
        // frames (party_line itself is core-tested); either way the
        // second line is the party standing, not "ready x/y".
        assert!(
            label.contains("watching") || label == "reconnecting…",
            "party line under the server name: {label}"
        );
        assert!(!label.starts_with("ready"), "no ready-count wording: {label}");
        tap(&mut rt, "server-label");
        frames(&mut rt, 4);
        assert!(rt.state.members_open, "label opens the members card");
        assert!(rt.find("members-card").is_some(), "members card mounted");
        assert!(rt.find("members-title").is_some(), "server header mounted");
        assert!(rt.find("source-line").is_some(), "delivery source line mounted");
        // One tile per member (self m1 + Bob m2 in the seed).
        assert!(rt.find("member-m1").is_some(), "self tile");
        assert!(rt.find("member-m2").is_some(), "Bob tile");
        let standing = rt
            .elements()
            .iter()
            .find(|e| e.key.as_deref() == Some("member-standing-m2"))
            .and_then(|e| e.text.as_deref())
            .unwrap_or_default()
            .to_owned();
        assert!(standing.starts_with("BRB"), "Bob's standing: {standing}");
        assert!(rt.find("member-health-m2").is_some(), "buffer dot for a watching member");
        assert!(rt.find("copy-invite").is_some(), "invite line mounted");
        // Esc closes.
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 3);
        assert!(!rt.state.members_open, "Esc closes the card");
        let _ = Presence::In;
    }

    #[test]
    #[ignore = "requires FFmpeg and software mpv"]
    fn sit_out_releases_real_session_on_room_echo() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("playing.mkv");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "color=size=64x64:duration=10", "-c:v", "ffv1"])
            .arg(&clip).status().unwrap().success());
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let mut player = mpv_session::Session::open_sw(
            clip.to_string_lossy().into_owned(), Vec::new(), (64, 64),
            std::sync::Arc::new(|| {}), mpv_session::SessionOptions::silent(),
        ).unwrap();
        player.play();
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while player.position().unwrap_or_default() < 0.1 {
            player.poll();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        rt.state.session = Some(player);
        let mut room = rt.state.sync.as_ref().unwrap().coord.last_state().unwrap().clone();
        room.members[0].presence = "out".into();
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(room)));
        frames(&mut rt, 3);
        assert!(rt.state.session.is_none());
        assert!(rt.find("out-join").is_some());
    }

    #[test]
    fn out_scrim_and_card_mount_in_player_and_join_fires() {
        use starsync_core::{ClientMsg, Presence, PresenceIntent};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        assert!(rt.find("out-card").is_none(), "no card while in");
        // Sit out (the coordinator's own set-out path).
        rt.update(|s, _tx| {
            let side = s.sync.as_mut().unwrap();
            let msgs = side.coord.set_out_self(None);
            s.send_msgs(msgs);
        });
        let mut room = rt.state.sync.as_ref().unwrap().coord.last_state().unwrap().clone();
        room.members[0].presence = "out".into();
        rt.state.buffered = 12.0;
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(room)));
        frames(&mut rt, 4);
        assert_eq!((rt.state.duration, rt.state.position, rt.state.buffered), (0.0, 0.0, 0.0));
        assert!(rt.state.paused);
        assert!(rt.find("out-scrim").is_some(), "out scrim mounted");
        assert!(rt.find("out-card").is_some(), "out card mounted");
        assert!(rt.find("out-title").is_some(), "You're out title");
        assert!(rt.find("player-status-pill").is_none(), "status pill suppressed while out");
        tap(&mut rt, "out-join");
        frames(&mut rt, 4);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Presence(PresenceIntent { state: Presence::In, .. })
            )),
            "Join sends presence in: {:?}",
            rec.sent()
        );
        // Back in: card gone (presence state lands with our own
        // broadcast echo in the seed; the local flag flipped).
        assert!(!rt.state.self_is_out(), "join flips own presence back in");
        assert!(rt.find("out-card").is_none(), "card gone once in");
    }

    #[test]
    fn wait_card_variants_follow_the_setting() {
        use starsync_core::settings_schema::WaitDisplay;
        // Bob is BRB in this seed: a wait line is up.
        let mut rt = status_runtime(&RecordingLink::default());
        frames(&mut rt, 4);
        assert!(rt.find("session-screen").is_some(), "player up");
        assert!(rt.find("wait-card").is_none(), "pill is the default: no card");
        // Centre card: card mounts, pill drops the wait line.
        rt.update(|s, _tx| {
            s.settings.set_wait_display(WaitDisplay::Card);
        });
        frames(&mut rt, 3);
        assert!(rt.find("wait-card").is_some(), "centre card mounted");
        let title = rt
            .elements()
            .iter()
            .find(|e| e.key.as_deref() == Some("wait-card-title"))
            .and_then(|e| e.text.as_deref())
            .unwrap_or_default()
            .to_owned();
        assert!(title.contains("Bob"), "card names who is waited for: {title}");
        assert!(rt.find("player-status-pill").is_none(), "pill suppressed in card mode");
        // Fading card with controls up: also shown.
        rt.update(|s, _tx| {
            s.settings.set_wait_display(WaitDisplay::FadingCard);
            s.transport_visible = true;
        });
        frames(&mut rt, 3);
        assert!(rt.find("wait-card").is_some(), "fading card shown with controls up");
        // Controls hidden + no hold: the fading card is gone.
        // (Advance past the 3s auto-hide so poll's own visibility
        // clock settles hidden rather than re-showing.)
        rt.update(|s, tx| {
            s.paused = false;
            s.last_pointer_at = Some(tx.clock() - 10.0);
        });
        frames(&mut rt, 30);
        assert!(!rt.state.transport_visible, "controls settled hidden");
        assert!(rt.find("wait-card").is_none(), "fading card hides with the controls");
        // Back to Pill: pill speaks again, no card.
        rt.update(|s, _tx| {
            s.settings.set_wait_display(WaitDisplay::Pill);
            s.transport_visible = true;
        });
        frames(&mut rt, 3);
        assert!(rt.find("wait-card").is_none(), "pill mode: no card");
    }

    #[test]
    fn welcome_band_shows_for_newcomers_and_dismisses() {
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        frames(&mut rt, 6);
        assert!(rt.find("welcome-band").is_some(), "band for a newcomer (no account, no recents)");
        assert!(rt.find("way-join").is_some(), "Join a friend way");
        assert!(rt.find("way-invite").is_some(), "Invite friends way");
        assert!(rt.find("way-watch").is_some(), "Watch on your own way");
        tap(&mut rt, "welcome-dismiss");
        frames(&mut rt, 3);
        assert!(rt.state.settings.welcome_dismissed, "dismissal persisted");
        assert!(rt.find("welcome-band").is_none(), "band gone after dismissal");
    }

    #[test]
    fn whats_new_card_dismiss_persists_seen_version() {
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        rt.update(|s, _tx| {
            let notes = crate::update::ReleaseNotes {
                version: crate::sync::APP_VERSION.to_owned(),
                notes: "Fixes".to_owned(),
                changes: Some(crate::update::ReleaseChanges {
                    added: vec!["New".to_owned()],
                    ..Default::default()
                }),
                highlights: vec!["A highlight".to_owned()],
            };
            s.settings.set_whats_new_notes(&notes.to_json().to_string());
            s.settings.whats_new_seen = "0.0.1".to_owned();
            s.start_update_flow(true);
        });
        frames(&mut rt, 3);
        assert!(rt.find("whats-new-card").is_some(), "what's-new card mounted");
        assert!(rt.find("whats-new-close").is_some(), "close mounted");
        assert_eq!(
            rt.state.settings.whats_new_seen,
            crate::sync::APP_VERSION,
            "seen version recorded when the due card opens"
        );
        tap(&mut rt, "whats-new-close");
        frames(&mut rt, 3);
        assert!(!rt.state.whatsnew_open, "card closed");
        assert!(!rt.state.settings.whats_new_notes.is_empty(), "notes stored with the seen version");
    }

    #[test]
    fn settings_signin_fake_stores_account_and_remove_forgets() {
        use crate::jellyfin::client::AuthDone;
        use starsync_core::{AuthResult, JellyfinUser, ServerInfo};
        let mut rt = runtime();
        rt.update(|s, _tx| {
            s.settings_jf_url = rune::TextEdit::new("http://jelly.example.com");
            s.settings_jf_username = rune::TextEdit::new("alice");
            s.settings_jf_password = rune::TextEdit::new("secret");
            s.jf_signin_fake = Some(Ok(AuthDone {
                base_url: "http://jelly.example.com".to_owned(),
                server: ServerInfo { id: "srv1".to_owned(), name: "Home Jelly".to_owned(), version: "10.11.0".to_owned() },
                auth: AuthResult {
                    access_token: "tok1".to_owned(),
                    server_id: "srv1".to_owned(),
                    user: JellyfinUser { id: "u1".to_owned(), name: "alice".to_owned(), ..JellyfinUser::default() },
                },
            }));
        });
        // State-level fake sign-in (the Library & accounts UI flow
        // over this seam lands with 8a's accounts chunk and is
        // tested there through the page).
        rt.update(|s, _tx| s.submit_jellyfin_signin_form());
        frames(&mut rt, 3);
        let stored = rt.state.jellyfin_accounts.as_ref().unwrap().lock().unwrap();
        assert_eq!(stored.accounts().len(), 1, "account stored");
        assert_eq!(stored.accounts()[0].server_name, "Home Jelly");
        drop(stored);
        assert_eq!(rt.state.settings_jf_note.as_deref(), Some("Signed in to Home Jelly"));
        rt.update(|s, tx| s.remove_jellyfin_account_at("srv1", tx.clock()));
        frames(&mut rt, 3);
        let stored = rt.state.jellyfin_accounts.as_ref().unwrap().lock().unwrap();
        assert!(stored.accounts().is_empty(), "remove forgets the account");
    }

    #[test]
    fn settings_connection_lists_recents_and_current() {
        let mut state = State::default();
        state.settings.recents = vec![state::settings::Recent {
            name: "Bob".to_owned(),
            address: "example.org:9000".to_owned(),
            password: "pw".to_owned(),
        }];
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "tab-settings");
        // The six-page Settings shell mounts (Player first); the
        // recents list itself is asserted on the Party page (8a).
        for key in ["settings-title", "settings-player", "settings-party", "settings-notifications", "settings-library", "settings-updates", "settings-help", "video-volume", "sub-scale"] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        tap(&mut rt, "settings-updates");
        frames(&mut rt, 2);
        assert!(rt.find("updates-check-now").is_some(), "Updates page mounts");
        rt.state.config_address_text = rune::TextEdit::new("http://example.invalid/config");
        tap(&mut rt, "updates-check-now");
        assert!(
            rt.state
                .updater
                .last_check
                .as_deref()
                .unwrap_or("")
                .contains("HTTPS"),
            "invalid config address rejected: {:?}",
            rt.state.updater.last_check
        );
        assert!(!rt.state.updater.busy());
        assert_eq!(rt.state.settings.recents.len(), 1, "recents data untouched");
    }

    #[test]
    fn settings_player_rows_flip_and_persist() {
        // Tall window: every row of the long Player page is hit-testable.
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 2000.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "tab-settings");
        frames(&mut rt, 2);
        tap(&mut rt, "player-design");
        assert!(rt.state.standard_controls());
        tap(&mut rt, "player-design");
        assert!(!rt.state.standard_controls());
        // Lift-subtitles switch flips and stores.
        assert!(!rt.state.settings.lift_subtitles);
        tap(&mut rt, "lift-subtitles");
        frames(&mut rt, 2);
        assert!(rt.state.settings.lift_subtitles, "lift flipped");
        // Progress-line switch flips and stores.
        assert!(rt.state.settings.progress_line);
        tap(&mut rt, "progress-line");
        frames(&mut rt, 2);
        assert!(!rt.state.settings.progress_line, "progress line flipped");
        // Auto-advance switch flips and stores.
        assert!(rt.state.settings.auto_advance);
        tap(&mut rt, "auto-advance");
        frames(&mut rt, 2);
        assert!(!rt.state.settings.auto_advance, "auto-next flipped");
        // Shader preset cycles Off -> Mode A -> ... and stores.
        assert_eq!(rt.state.settings.shader_preset, starsync_core::ShaderPreset::Off);
        tap(&mut rt, "shader-preset");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.shader_preset, starsync_core::ShaderPreset::A);
        assert!(rt.find("shader-quality-hq").is_some(), "quality segmented under an Anime4K mode");
        // The picture fold opens first (custom files, sharp, hwdec).
        // Let the 320 ms fold glide settle before tapping inside it
        // (mid-glide the body is clipped, as in Dart's AnimatedSize).
        tap(&mut rt, "settings-fold-picture-more");
        frames(&mut rt, 30);
        assert!(rt.find("add-shaders").is_some(), "custom shader files row in More");
        assert!(rt.find("screen-res-video").is_some(), "sharp video switch in More");
        // Hwdec select cycles Auto -> Off -> Custom; the custom
        // field appears under Custom.
        tap(&mut rt, "hwdec");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.hwdec_mode, starsync_core::HwdecMode::Off);
        tap(&mut rt, "hwdec");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.hwdec_mode, starsync_core::HwdecMode::Custom);
        assert!(rt.find("hwdec-custom").is_some(), "custom hwdec field shows under Custom");
    }

    #[test]
    fn profile_name_env_precedence() {
        let mut s = State::default();
        assert_eq!(s.profile_name(), "Rune");
        s.home_name = rune::TextEdit::new("Typed");
        assert_eq!(s.profile_name(), "Typed");
        s.settings.name = "Stored".to_owned();
        assert_eq!(s.profile_name(), "Stored", "stored profile beats the typed home name");
        s.env_name = Some("Env".to_owned());
        assert_eq!(s.profile_name(), "Env", "STARSYNC_NAME wins over the stored profile");
        s.env_name = Some("   ".to_owned());
        assert_eq!(s.profile_name(), "Stored", "a blank env name does not win");
        // Colour: stored wins unless a valid env colour is set.
        assert_eq!(s.hello_color(), "#673ab7");
        s.env_color = Some("#E91E63".to_owned());
        assert_eq!(s.hello_color(), "#e91e63");
        s.env_color = Some("pink".to_owned());
        assert_eq!(s.hello_color(), "#673ab7", "invalid env colour ignored");
    }

    #[test]
    fn party_page_color_and_name_push_when_settled() {
        // UI on an offline runtime (online, the player owns the body
        // while media is open — the interim layer model): the page
        // mounts and a swatch tap applies at once.
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 2000.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "tab-settings");
        tap(&mut rt, "settings-party");
        frames(&mut rt, 2);
        assert!(rt.find("party-you").is_some(), "You panel mounted");
        assert!(rt.find("party-name").is_some(), "name field mounted");
        assert!(rt.find("party-color-2").is_some(), "swatches mounted");
        tap(&mut rt, "party-color-2");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.profile_color, "#009688", "colour applies immediately");
        assert!(rt.find("party-your-server").is_some());
        assert!(rt.find("party-recents").is_some());
        assert!(rt.find("host-port").is_some());
        assert!(rt.find("host-secret").is_some());
        assert!(rt.find("avatar-shape").is_some(), "How people look mounted");

        // Wire: the settled pushes go out as profile intents (online
        // runtime, state-level edits — the same methods the page's
        // handlers call).
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.update(|s, _tx| s.on_party_color_picked("#009688"));
        assert_eq!(rt.state.settings.profile_color, "#009688");
        rec.clear_sent();
        let later = state::wall_secs() + 1.0;
        rt.update(|s, _tx| { s.poll_profile_pushes_at(later); });
        frames(&mut rt, 3);
        let sent = rec.sent();
        assert!(
            sent.iter().any(|m| matches!(m, starsync_core::ClientMsg::Profile(p) if p.color.as_deref() == Some("#009688"))),
            "colour intent pushed after settle: {sent:?}"
        );
        rt.update(|s, _tx| {
            s.party_name = rune::TextEdit::new("  Bob  ");
            s.on_party_name_edited();
        });
        assert_eq!(rt.state.settings.name, "Bob");
        rec.clear_sent();
        let later = state::wall_secs() + 1.0;
        rt.update(|s, _tx| { s.poll_profile_pushes_at(later); });
        frames(&mut rt, 3);
        let sent = rec.sent();
        assert!(
            sent.iter().any(|m| matches!(m, starsync_core::ClientMsg::Profile(p) if p.name.as_deref() == Some("Bob"))),
            "name intent pushed after settle: {sent:?}"
        );
    }

    #[test]
    fn party_avatar_remove_clears_and_pushes_empty() {
        use image::ImageEncoder;
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([200u8, 30, 90, 255]));
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(img.as_raw(), 8, 8, image::ExtendedColorType::Rgba8)
            .unwrap();
        let b64 = state::settings::avatar_wire_base64(&png).unwrap();
        // UI on an offline runtime (see the colour test above).
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 2000.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        rt.update(|s, _tx| s.settings.set_avatar_b64(b64.clone()));
        tap(&mut rt, "tab-settings");
        tap(&mut rt, "settings-party");
        frames(&mut rt, 2);
        assert!(rt.find("profile-remove-picture").is_some(), "remove row shows with a picture");
        tap(&mut rt, "profile-remove-picture");
        frames(&mut rt, 3);
        assert!(rt.state.settings.avatar_png_b64.is_empty(), "stored avatar cleared");
        assert!(rt.find("profile-remove-picture").is_none(), "remove row gone");
        // Wire: removing online pushes avatar "".
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.update(|s, _tx| {
            s.settings.set_avatar_b64(b64.clone());
            s.remove_profile_picture();
        });
        frames(&mut rt, 3);
        assert!(rt.state.settings.avatar_png_b64.is_empty());
        let sent = rec.sent();
        assert!(
            sent.iter().any(|m| matches!(m, starsync_core::ClientMsg::Profile(p) if p.avatar.as_deref() == Some(""))),
            "avatar-clear intent pushed: {sent:?}"
        );
        assert!(rt.find("profile-remove-picture").is_none(), "remove row gone");
    }

    #[test]
    fn member_avatar_fetch_landing_inserts_into_cache() {
        use image::ImageEncoder;
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([10u8, 20, 30, 255]));
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(img.as_raw(), 8, 8, image::ExtendedColorType::Rgba8)
            .unwrap();
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.update(|s, tx| {
            s.avatar_inflight.insert(7, "hash1".to_owned());
            s.avatar_fake_results.push_back((7, Ok(png.clone())));
            s.poll_avatars(tx);
        });
        assert!(rt.state.member_avatars.contains_key("hash1"), "landed picture cached by hash");
        // A failure records the retry instant and keeps no entry.
        rt.update(|s, tx| {
            s.avatar_inflight.insert(8, "hash2".to_owned());
            s.avatar_fake_results.push_back((8, Err("boom".to_owned())));
            s.poll_avatars(tx);
        });
        assert!(!rt.state.member_avatars.contains_key("hash2"));
        assert!(rt.state.avatar_failed_at.contains_key("hash2"), "failure remembered for the 10 s retry");
    }

    fn profile_test_runtime(mut state: State) -> Runtime<State> {
        state.party_name = rune::TextEdit::new(&state.settings.name.clone());
        let mut rt = Runtime::new(
            state,
            view::view,
            (1280.0, 720.0),
            Env { system_dark: true, scale: 2.0 },
        );
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        rt
    }

    fn sample_png() -> Vec<u8> {
        use image::ImageEncoder;
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([200, 30, 90, 255]));
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(img.as_raw(), 8, 8, image::ExtendedColorType::Rgba8)
            .unwrap();
        png
    }

    /// Two-frame red/green 32x32 GIF (100 ms frames, loop forever).
    fn animated_test_gif() -> Vec<u8> {
        let mut enc = gif::Encoder::new(Vec::new(), 32, 32, &[]).unwrap();
        enc.set_repeat(gif::Repeat::Infinite).unwrap();
        for color in [[255u8, 0, 0], [0, 255, 0]] {
            let mut rgba = Vec::with_capacity(32 * 32 * 4);
            for _ in 0..(32 * 32) {
                rgba.extend_from_slice(&[color[0], color[1], color[2], 255]);
            }
            let mut frame = gif::Frame::from_rgba_speed(32, 32, &mut rgba, 10);
            frame.delay = 10;
            frame.dispose = gif::DisposalMethod::Background;
            enc.write_frame(&frame).unwrap();
        }
        enc.into_inner().unwrap()
    }

    fn image_quad_colors(rt: &Runtime<State>) -> Vec<[u8; 4]> {
        rt.instances
            .iter()
            .filter(|i| i.params[1] == rune::render::KIND_IMAGE)
            .map(|i| {
                let page = &rt.images.pages[i.params[0] as usize];
                let x = i.uv[0] as u32;
                let y = i.uv[1] as u32;
                let off = ((y * page.width + x) * 4) as usize;
                let data = page.data();
                [data[off], data[off + 1], data[off + 2], data[off + 3]]
            })
            .collect()
    }

    #[test]
    fn profile_card_opens_edits_and_footer_links() {
        let mut state = State::default();
        state.settings.name = "Bob".to_owned();
        state.settings.profile_color = "#009688".to_owned();
        let mut rt = profile_test_runtime(state);
        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        assert!(rt.state.profile_card_open, "strip avatar opens the profile card");
        assert!(rt.find("person-card").is_some());
        assert!(rt.find("profile-name").is_some(), "name edits in place");
        assert!(rt.find("profile-picture").is_some(), "picture edits in place");
        assert!(rt.find("profile-picture-add").is_some(), "no picture: add badge");
        assert!(rt.find("profile-color-0").is_some(), "swatches");
        assert!(rt.find("color-custom").is_some());
        assert!(rt.find("profile-link-library").is_some());
        assert!(rt.find("profile-link-settings").is_some());
        assert!(rt.find("profile-link-updates").is_some());
        assert!(rt.find("profile-link-help").is_some());
        assert!(rt.find("person-action-out").is_none(), "alone: no member actions");
        assert!(rt.find("person-everyone").is_none(), "alone: no members link");

        // Each footer link closes the card and opens its Settings page.
        tap(&mut rt, "profile-link-help");
        frames(&mut rt, 2);
        assert!(!rt.state.profile_card_open, "footer link closes the card");
        assert_eq!(rt.state.tab, state::ShellTab::Settings);
        assert_eq!(rt.state.settings_section, state::SettingsSection::Help);
        assert!(rt.find("settings-help-page").is_some());

        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        tap(&mut rt, "profile-link-settings");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings_section, state::SettingsSection::Party);
        assert!(rt.find("party-you").is_some());
        assert!(rt.find("party-name").is_some());

        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        tap(&mut rt, "profile-link-library");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings_section, state::SettingsSection::Library);
        assert!(rt.find("settings-library-page").is_some());

        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        tap(&mut rt, "profile-link-updates");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings_section, state::SettingsSection::Updates);
        assert!(rt.find("updates-panel").is_some());

        // Esc closes; a click outside closes too.
        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        assert!(rt.find("person-card").is_some());
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(!rt.state.profile_card_open, "Esc closes the profile card");
        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        rt.pointer_down(1200.0, 650.0);
        rt.pointer_up(1200.0, 650.0);
        frames(&mut rt, 2);
        assert!(!rt.state.profile_card_open, "click away closes the profile card");

        // Online own card: member facts, actions, and the members link.
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.update(|s, _tx| {
            s.settings.name = "Rune".to_owned();
            s.party_name = rune::TextEdit::new("Rune");
        });
        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        assert!(rt.find("person-action-out").is_some(), "online own card offers Out");
        assert!(rt.find("person-action-nudge").is_none(), "never nudge yourself");
        assert!(rt.find("person-everyone").is_some(), "link back to the members card");
        assert!(rt.find("person-card-hover").is_none());
        tap(&mut rt, "person-everyone");
        frames(&mut rt, 2);
        assert!(!rt.state.profile_card_open);
        assert!(!rt.state.selected_member.as_deref().is_some());
        assert!(rt.find("members-card").is_some(), "Everyone opens the members card");
    }

    #[test]
    fn profile_card_name_edits_in_place_and_restores_when_emptied() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.update(|s, _tx| {
            s.settings.name = "Alex".to_owned();
            s.party_name = rune::TextEdit::new("Alex");
        });
        rt.state.open_profile_card();
        frames(&mut rt, 2);
        rt.update(|_s, tx| tx.focus("profile-name", false));
        frames(&mut rt, 2);
        assert_eq!(rt.presented_focus_key(), Some("profile-name"));
        rt.key(rune::KeyEvent::from(rune::Key::Text("x".to_owned())));
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.name, "Alexx", "typing updates the profile live");
        rec.clear_sent();
        let later = state::wall_secs() + 1.0;
        rt.update(|s, _tx| {
            s.poll_profile_pushes_at(later);
        });
        frames(&mut rt, 2);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                starsync_core::ClientMsg::Profile(p) if p.name.as_deref() == Some("Alexx")
            )),
            "settled name pushes: {:?}",
            rec.sent()
        );
        // Esc while typing closes the pinned card (Dart ProfileName).
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(!rt.state.profile_card_open, "Esc closes the profile card even in the field");
        // Empty when left restores the stored name.
        rt.update(|s, _tx| {
            s.open_profile_card();
            s.on_profile_name_focus("profile-name", true);
            s.party_name = rune::TextEdit::new("   ");
            s.on_profile_name_focus("profile-name", false);
        });
        assert_eq!(rt.state.party_name.text, "Alexx", "emptied field shows the stored name on blur");
    }

    #[test]
    fn profile_color_hex_input_centres_on_prefix_and_box() {
        let mut state = State::default();
        state.settings.name = "Bob".to_owned();
        state.settings.profile_color = "#af7cb7".to_owned();
        let mut rt = profile_test_runtime(state);
        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        tap(&mut rt, "color-custom");
        frames(&mut rt, 2);
        rt.update(|s, _tx| s.party_hex = rune::TextEdit::new("af7cb7"));
        frames(&mut rt, 2);
        let snap = rt.frame_snapshot(1.0 / 60.0).snapshot;
        let mut runs: std::collections::HashMap<String, ([f32; 2], String, bool)> = std::collections::HashMap::new();
        for cmd in &snap.commands {
            if let rune::PaintCommand::Text(run) = cmd {
                if let Some(key) = run.key.as_deref() {
                    if key == "color-hex" || key == "color-hex-prefix" {
                        runs.insert(
                            key.to_owned(),
                            (run.baseline_origin, run.display.to_string(), run.placeholder),
                        );
                    }
                }
            }
        }
        let els = rt.elements();
        let by_key = |key: &str| {
            els.iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} mounted"))
        };
        let box_el = by_key("color-hex-box");
        let box_cy = box_el.rect[1] + box_el.rect[3] / 2.0;
        let prefix_el = by_key("color-hex-prefix");
        let field_el = by_key("color-hex");
        let prefix_cy = prefix_el.rect[1] + prefix_el.rect[3] / 2.0;
        let field_cy = field_el.rect[1] + field_el.rect[3] / 2.0;
        assert!((prefix_cy - box_cy).abs() <= 0.75, "prefix centred in box: {prefix_cy} vs {box_cy}");
        assert!((field_cy - box_cy).abs() <= 0.75, "field centred in box: {field_cy} vs {box_cy}");
        let (prefix_base, prefix_display, _) = runs.remove("color-hex-prefix").expect("prefix text run");
        assert_eq!(prefix_display, "#");
        let (field_base, field_display, placeholder) = runs.remove("color-hex").expect("hex text run");
        assert!(!placeholder, "typed hex is content, not placeholder");
        assert_eq!(field_display, "af7cb7");
        assert!(
            (prefix_base[1] - field_base[1]).abs() <= 0.5,
            "hex text baseline {} vs # baseline {}",
            field_base[1],
            prefix_base[1]
        );
    }

    #[test]
    fn profile_card_colour_picker_swatches_hex_and_drag() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        tap(&mut rt, "color-custom");
        frames(&mut rt, 2);
        assert!(rt.state.party_color_custom_open);
        assert!(rt.find("color-picker").is_some(), "opens in place");
        assert!(rt.find("color-area").is_some());
        assert!(rt.find("color-value").is_some());
        assert!(rt.find("color-hex").is_some());
        assert_eq!(rt.state.party_hex.text, "673ab7", "starts at the current colour");
        // A swatch applies at once and moves the picker along.
        tap(&mut rt, "profile-color-2");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.profile_color, "#009688");
        assert_eq!(rt.state.party_hex.text, "009688");
        // A typed hex code round-trips through the real field lens:
        // clear the 6 hex digits, then type 7e57c2; live on valid parses.
        rt.update(|_s, tx| tx.focus("color-hex", false));
        frames(&mut rt, 2);
        assert_eq!(rt.presented_focus_key(), Some("color-hex"));
        for _ in 0..6 {
            rt.key(rune::KeyEvent::from(rune::Key::Backspace));
        }
        for ch in "7e57c2".chars() {
            rt.key(rune::KeyEvent::from(rune::Key::Text(ch.to_string())));
        }
        frames(&mut rt, 2);
        assert_eq!(rt.state.party_hex.text, "7e57c2");
        assert_eq!(rt.state.settings.profile_color, "#7e57c2");
        assert!(rt.find("color-own").is_some(), "custom colour shows as your own");
        assert_eq!(rt.state.profile_color_hsv().0.round() as i32, 262, "purple hue");
        // Dragging the area changes hue/saturation (40% along = green hue).
        let ([ax, ay, aw, ah], _) = rt.presented("color-area").expect("area presented");
        rt.pointer_down(ax + aw * 0.4, ay + 2.0);
        rt.pointer_move(ax + aw * 0.4, ay + 2.0);
        rt.pointer_up(ax + aw * 0.4, ay + 2.0);
        frames(&mut rt, 2);
        let (h, s, _v) = rt.state.profile_color_hsv();
        assert!((h - 144.0).abs() < 4.0, "hue near green: {h}");
        assert!(s > 0.9, "near full saturation: {s}");
        // Dragging the brightness bar changes value with the hue kept.
        let ([bx, by, bw, bh], _) = rt.presented("color-value").expect("value bar presented");
        rt.pointer_down(bx + bw * 0.3, by + bh * 0.5);
        rt.pointer_move(bx + bw * 0.3, by + bh * 0.5);
        rt.pointer_up(bx + bw * 0.3, by + bh * 0.5);
        frames(&mut rt, 2);
        let (h2, _, v2) = rt.state.profile_color_hsv();
        assert!((v2 - 0.3).abs() < 0.06, "brightness 0.3: {v2}");
        assert!((h2 - h).abs() < 2.0, "hue stays across brightness drag");
        // Settled colour pushes once as #rrggbb.
        rec.clear_sent();
        let wire = rt.state.settings.profile_color.clone();
        let later = state::wall_secs() + 1.0;
        rt.update(|s, _tx| {
            s.poll_profile_pushes_at(later);
        });
        frames(&mut rt, 2);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                starsync_core::ClientMsg::Profile(p) if p.color.as_deref() == Some(wire.as_str())
            )),
            "colour intent pushed: {:?}",
            rec.sent()
        );
        // Closing the picker hides it; blur resets a rejected hex draft.
        tap(&mut rt, "color-custom");
        frames(&mut rt, 2);
        assert!(rt.find("color-picker").is_none());
        rt.update(|s, _tx| {
            s.on_profile_hex_focus(true);
            s.party_hex = rune::TextEdit::new("bad");
            s.on_profile_hex_focus(false);
        });
        assert_eq!(rt.state.party_hex.text, wire.trim_start_matches('#'));
    }

    fn finish_picture_crop(rt: &mut Runtime<State>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while rt.state.picker_use_busy {
            assert!(std::time::Instant::now() < deadline, "crop worker timed out");
            std::thread::sleep(Duration::from_millis(2));
            rt.frame(1.0 / 60.0);
        }
        frames(rt, 2);
    }

    #[test]
    fn closing_picker_discards_pending_static_crop() {
        let mut s = State::default();
        s.open_picture_picker();
        s.picker_load_bytes(sample_png());
        s.picker_use(1.);
        assert!(s.picker_use_busy);
        s.close_picture_picker();
        assert!(!s.poll_avatar_jobs());
        assert!(s.settings.avatar_png_b64.is_empty());
    }

    #[test]
    fn profile_card_animated_picture_picker_shrinks_on_worker_and_decodes_animated() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        tap(&mut rt, "profile-picture");
        frames(&mut rt, 2);
        let gif = animated_test_gif();
        rt.update(|s, _tx| s.picker_load_bytes(gif.clone()));
        frames(&mut rt, 2);
        assert!(
            matches!(rt.state.picker_animated, Some(state::avatar_image::PictureAnimation::Gif)),
            "animated GIF detected for picker note"
        );
        assert!(rt.find("picture-animated-note").is_some(), "animated note shown");
        for _ in 0..200 {
            if rt.state.picker_anim_preview.as_ref().is_some_and(|image| image.is_ready() && image.error().is_none()) {
                break;
            }
            rt.frame(1.0 / 60.0);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let preview = rt.state.picker_anim_preview.as_ref().expect("animated crop preview");
        assert!(preview.is_ready() && preview.error().is_none(), "animated preview decoded");
        assert!(preview.is_animated(), "picker preview keeps the animation");
        assert!(preview.frame_count() >= 2, "picker preview has every frame");
        assert!(rt.find("picture-use").is_some());
        tap(&mut rt, "picture-use");
        finish_picture_crop(&mut rt);
        assert!(!rt.state.picker_open, "worker result closed the picker");
        assert!(!rt.state.settings.avatar_png_b64.is_empty(), "animated avatar stored");
        let stored = state::settings::base64_decode(&rt.state.settings.avatar_png_b64).unwrap();
        assert!(stored.starts_with(b"GIF8"), "stored animated GIF bytes");
        let own = rt.state.own_avatar_image.as_ref().expect("own avatar image built");
        own.wait().expect("animated avatar decodes");
        assert!(own.is_animated(), "own avatar decodes animated");
        assert!(own.frame_count() >= 2);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                starsync_core::ClientMsg::Profile(p) if p.avatar.as_deref() == Some(rt.state.settings.avatar_png_b64.as_ref())
            )),
            "animated avatar pushed"
        );
    }

    #[test]
    fn member_animated_avatar_decodes_animated_and_plays_in_view() {
        let gif = animated_test_gif();
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.update(|s, tx| {
            s.avatar_inflight.insert(9, "h1".to_owned());
            s.avatar_fake_results.push_back((9, Ok(gif.clone())));
            s.poll_avatars(tx);
        });
        let img = rt.state.member_avatars.get("h1").expect("member avatar cached").clone();
        assert_eq!(img.wait(), Ok([32, 32]));
        assert!(img.is_animated(), "member avatar decode keeps animation");
        assert!(img.frame_count() >= 2);

        let mut state = State::default();
        scene_online_room(&mut state);
        let img = state
            .image_cache
            .as_ref()
            .unwrap()
            .load_scaled_with_limits(
                gif.clone(),
                96.0,
                1.0,
                rune::ImageLimits::new()
                    .with_stream_animations_over(state::AVATAR_ANIMATED_STREAM_BYTES),
            );
        assert_eq!(img.wait(), Ok([32, 32]));
        assert!(img.is_animated());
        state.member_avatars.insert("h1".to_owned(), img);
        if let Some(side) = &mut state.sync {
            if let Some(mut st) = side.coord.last_state().cloned() {
                st.event_id += 1;
                st.members[1].avatar_hash = Some("h1".to_owned());
                let mut sink = DemoSink::default();
                side.coord
                    .on_server_msg(&starsync_core::ServerMsg::State(st), sync::now_ms(), &mut sink);
            }
        }
        let mut rt = profile_test_runtime(state);
        // Reduced Motion lands the avatar's entrance fade at rest on the
        // next frame; the animated picture still plays under the wrapper.
        rt.set_system_reduced_motion(true);
        rt.frame(0.0);
        let before = image_quad_colors(&rt);
        assert!(
            before.iter().any(|c| c[0] > 200 && c[1] < 80),
            "red frame 0 drawn in the strip: {before:?}"
        );
        let deadline = rt.wake_deadline().expect("animated image arms a frame wake");
        assert!(deadline <= 0.11, "wake at the 100 ms frame boundary: {deadline}");
        rt.frame(0.12);
        let after = image_quad_colors(&rt);
        assert!(
            after.iter().any(|c| c[1] > 200 && c[0] < 80),
            "green frame 1 drawn after 100 ms without a vsync pump: {after:?}"
        );
    }

    #[test]
    fn profile_card_picture_picker_paste_use_and_remove() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        tap(&mut rt, "profile-picture");
        frames(&mut rt, 2);
        assert!(rt.state.picker_open, "the app's picker opens at once");
        assert!(rt.find("picture-picker").is_some());
        assert!(rt.find("picture-drop").is_some());
        assert!(rt.find("picture-paste").is_some());
        assert!(rt.find("picture-browse").is_some());
        assert!(rt.find("picture-cancel").is_some());
        assert!(rt.find("picture-use").is_some());
        // The picture picker owns Ctrl+V while it is open.
        ctrl_v(&mut rt);
        frames(&mut rt, 2);
        answer_clipboard(&mut rt, rune::ClipboardContent::new(""));
        frames(&mut rt, 2);
        assert!(rt.find("picture-error").is_some());
        assert!(rt.state.picker_preview.is_none());
        // Clipboard with a picture loads the editor with previews.
        let png = sample_png();
        tap(&mut rt, "picture-paste");
        frames(&mut rt, 2);
        let image = rune::ClipboardImage::from_png(png.clone()).unwrap();
        answer_clipboard(&mut rt, rune::ClipboardContent::new("").with_image(image));
        wait_picture_preview(&mut rt);
        assert!(rt.state.picker_preview.is_some(), "preview texture built");
        assert!(rt.find("picture-editor").is_some(), "editor replaces the drop square");
        assert!(rt.find("picture-drop").is_none());
        assert!(rt.find("picture-zoom").is_some(), "zoom slider shows");
        assert!(rt.find("picture-error").is_none());
        // Scroll zooms; drag pans; Use this applies the 256 px crop and closes.
        let (ix, iy) = rt.find("picture-editor").unwrap();
        rt.wheel_event(rune::WheelEvent::new(0.0, 100.0).at(ix, iy));
        rt.frame(0.0);
        assert!(rt.state.picker_zoom > 1.0, "wheel up zooms in");
        rt.pointer_down(ix, iy);
        rt.pointer_move(ix + 30.0, iy - 20.0);
        rt.pointer_up(ix + 30.0, iy - 20.0);
        frames(&mut rt, 2);
        assert!(rt.state.picker_pan.0 > 0.0 && rt.state.picker_pan.1 < 0.0, "drag pans: {:?}", rt.state.picker_pan);
        tap(&mut rt, "picture-use");
        finish_picture_crop(&mut rt);
        assert!(!rt.state.picker_open, "Use this closes the picker");
        assert!(!rt.state.settings.avatar_png_b64.is_empty(), "avatar stored");
        assert!(rt.find("profile-remove-picture").is_some(), "picture row appears");
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                starsync_core::ClientMsg::Profile(p) if p.avatar.as_deref().is_some_and(|a| !a.is_empty())
            )),
            "avatar pushed: {:?}",
            rec.sent()
        );
        // Remove picture clears it and brings the camera badge back.
        tap(&mut rt, "profile-remove-picture");
        frames(&mut rt, 3);
        assert!(rt.state.settings.avatar_png_b64.is_empty());
        assert!(rt.find("profile-remove-picture").is_none());
        assert!(rt.find("profile-picture-add").is_some());
        // Cancel and Esc close the picker without changing the picture.
        tap(&mut rt, "profile-picture");
        frames(&mut rt, 2);
        tap(&mut rt, "picture-cancel");
        frames(&mut rt, 2);
        assert!(!rt.state.picker_open);
        tap(&mut rt, "profile-picture");
        frames(&mut rt, 2);
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(!rt.state.picker_open, "Esc closes the picker");
        // Browse opens the chooser only when clicked, and loads the file.
        tap(&mut rt, "profile-picture");
        frames(&mut rt, 2);
        tap(&mut rt, "picture-browse");
        let (_, options) = rt.file_dialog().expect("Browse asked for a dialog");
        assert_eq!(options.title, "Pick a picture");
        let dir = std::env::temp_dir().join("starsync-profile-picker-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("me.png");
        std::fs::write(&file, &png).unwrap();
        rt.resolve_file_dialog(Some(file.clone())).unwrap();
        wait_picture_preview(&mut rt);
        assert!(rt.find("picture-editor").is_some(), "picked file loads into the editor");
        // Drop behaviour (Dart `_drop`): a picture path loads, anything
        // else says what it takes.
        rt.update(|s, _tx| s.picker_load_bytes(Vec::new()));
        assert_eq!(s_picker_error(&mut rt), "Couldn't read that picture");
        rt.update(|s, _tx| {
            s.picker_drop_paths(&[file.clone()]);
        });
        wait_picture_preview(&mut rt);
        assert!(rt.find("picture-editor").is_some(), "dropped picture loads");
        rt.update(|s, _tx| {
            s.picker_drop_paths(&[std::path::PathBuf::from("/tmp/notes.txt")]);
        });
        frames(&mut rt, 2);
        assert_eq!(
            s_picker_error(&mut rt),
            "That is not a picture (PNG, JPG, WebP, GIF or BMP)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_picture_preview(rt: &mut Runtime<State>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        frames(rt, 2);
        while rt.state.picker_use_busy {
            assert!(std::time::Instant::now() < deadline, "preview timed out");
            std::thread::sleep(Duration::from_millis(2));
            rt.frame(0.016);
        }
        frames(rt, 2);
    }

    #[test]
    fn picture_preview_replacement_and_close_discard_old_work() {
        let mut rt = online_runtime(&RecordingLink::default());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.png");
        std::fs::write(&file, sample_png()).unwrap();
        rt.state.open_picture_picker();
        rt.state.picker_load_file(&dir.path().join("missing.png"));
        rt.state.picker_load_file(&file);
        assert!(rt.state.picker_use_busy);
        wait_picture_preview(&mut rt);
        assert_eq!(rt.state.picker_dims, (8, 8));
        assert!(rt.state.picker_error.is_none());
        rt.state.picker_load_file(&file);
        rt.state.close_picture_picker();
        rt.state.open_picture_picker();
        frames(&mut rt, 3);
        assert!(!rt.state.picker_use_busy);
        assert!(rt.state.picker_preview.is_none());
    }

    fn s_picker_error(rt: &mut Runtime<State>) -> String {
        rt.state.picker_error.clone().unwrap_or_default()
    }

    #[test]
    fn person_hover_card_shows_on_rest_keeps_and_hides() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        frames(&mut rt, 3);
        let (x, y) = rt.find("member-m2").expect("Bob's strip avatar");
        rt.pointer_move(x, y);
        rt.frame(0.0);
        assert!(rt.state.hover_card.is_some(), "hover tracked");
        frames(&mut rt, 10);
        assert!(
            rt.find("person-card-hover").is_none(),
            "not shown on a passing mouse (before 450 ms)"
        );
        frames(&mut rt, 25);
        assert!(rt.find("person-card-hover").is_some(), "resting shows the card");
        assert!(rt.find("person-card").is_some(), "the card itself");
        assert!(rt.find("person-action-dontWaitFor").is_some(), "Bob BRB actions");
        // Into the card keeps it.
        let (cx, cy) = rt.find("person-card-hover").expect("hover card");
        rt.pointer_move(cx, cy);
        frames(&mut rt, 30);
        assert!(rt.find("person-card-hover").is_some(), "moving into the card keeps it");
        // Leaving both hides it after 220 ms.
        rt.pointer_move(5.0, 500.0);
        frames(&mut rt, 4);
        assert!(rt.find("person-card-hover").is_some(), "still there in the grace");
        frames(&mut rt, 20);
        assert!(rt.find("person-card-hover").is_none(), "hidden after the grace");
        // A click pins the person card (Esc closes).
        let (x, y) = rt.find("member-m2").unwrap();
        rt.pointer_move(x, y);
        rt.frame(0.0);
        frames(&mut rt, 40);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        frames(&mut rt, 4);
        assert!(rt.state.selected_member.as_deref() == Some("m2"));
        assert!(rt.find("person-card-hover").is_none(), "pin closes the hover card");
        rt.pointer_move(5.0, 500.0);
        frames(&mut rt, 30);
        assert!(rt.find("person-card").is_some(), "pinned stays");
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(rt.find("person-card").is_none(), "Esc closes the pinned card");
        // The members card's rows hover too (everyone link off), and the
        // hover card layers above the members card; clicking pins above.
        rt.update(|s, _tx| {
            s.members_open = true;
        });
        frames(&mut rt, 2);
        assert!(rt.find("members-card").is_some());
        let (nx, ny) = rt.find("member-tile-name-m2").expect("Bob's row name");
        rt.pointer_move(nx, ny);
        rt.frame(0.0);
        frames(&mut rt, 40);
        assert!(rt.find("person-card-hover").is_some(), "row hover card shows");
        assert!(rt.find("person-everyone").is_none(), "no link back to the members card");
        rt.pointer_move(nx, ny);
        rt.pointer_down(nx, ny);
        rt.pointer_up(nx, ny);
        frames(&mut rt, 4);
        assert_eq!(rt.state.selected_member.as_deref(), Some("m2"));
        assert!(rt.find("person-card").is_some(), "pinned card above the members card");
        assert!(rt.find("person-everyone").is_none(), "pinned from the members card: no link back");
    }

    #[test]
    fn person_card_facts_passing_picture_view_and_members() {
        let mut state = State::default();
        scene_online_room(&mut state);
        state.member_avatars.insert(
            "h1".to_owned(),
            state
                .image_cache
                .as_ref()
                .unwrap()
                .rgba(4, 4, std::sync::Arc::<[u8]>::from(vec![200u8; 4 * 4 * 4])),
        );
        if let Some(side) = &mut state.sync {
            if let Some(mut st) = side.coord.last_state().cloned() {
                st.members[1].app = Some("0.1.0".to_owned());
                st.members[1].avatar_hash = Some("h1".to_owned());
                let mut sink = DemoSink::default();
                side.coord
                    .on_server_msg(&starsync_core::ServerMsg::State(st), sync::now_ms(), &mut sink);
            }
        }
        let mut rt = profile_test_runtime(state);
        frames(&mut rt, 2);
        our_tap(&mut rt, "member-m2");
        frames(&mut rt, 2);
        assert!(rt.find("person-card").is_some());
        assert!(rt.find("person-passing").is_some(), "Bob passes the video on");
        assert!(rt.find("person-route").is_none(), "the passing fact replaces the route");
        assert!(rt.find("person-app").is_some(), "Starsync version fact");
        assert!(rt.find("person-host-pill").is_some() || rt.find("person-passing").is_some());
        // Picture opens full size; Esc closes the view, not the card.
        assert!(rt.find("person-picture").is_some(), "picture is clickable");
        our_tap(&mut rt, "person-picture");
        frames(&mut rt, 2);
        assert!(rt.find("person-picture-view").is_some(), "full-size picture view");
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        frames(&mut rt, 2);
        assert!(rt.find("person-picture-view").is_none(), "Esc closes the picture view");
        assert!(rt.find("person-card").is_some(), "card stays underneath");
        // Everyone in the server closes the card and opens the members card.
        our_tap(&mut rt, "person-everyone");
        frames(&mut rt, 2);
        assert!(rt.find("person-card").is_none());
        assert!(rt.find("members-card").is_some());
        assert!(rt.state.members_open);
        // Self card online: route fact + everyone, and the profile card matches.
        rt.update(|s, _tx| {
            s.members_open = false;
            s.open_profile_card();
        });
        frames(&mut rt, 2);
        assert!(rt.find("person-route").is_some(), "own delivery fact");
        assert!(rt.find("person-action-out").is_some());
        assert!(rt.find("person-everyone").is_some());
    }

    fn our_tap(rt: &mut Runtime<State>, key: &str) {
        tap(rt, key);
    }

    fn jf_auth_done() -> crate::jellyfin::client::AuthDone {
        use starsync_core::{AuthResult, JellyfinUser, ServerInfo};
        crate::jellyfin::client::AuthDone {
            base_url: "http://jelly.example.com".to_owned(),
            server: ServerInfo { id: "srv1".to_owned(), name: "Home Jelly".to_owned(), version: "10.11.0".to_owned() },
            auth: AuthResult {
                access_token: "tok1".to_owned(),
                server_id: "srv1".to_owned(),
                user: JellyfinUser { id: "u1".to_owned(), name: "alice".to_owned(), ..JellyfinUser::default() },
            },
        }
    }

    fn jf_probe_ok() -> Result<crate::jellyfin::ProbeDoneData, crate::jellyfin::client::JellyfinError> {
        use starsync_core::ServerInfo;
        Ok(crate::jellyfin::ProbeDoneData {
            base_url: "http://jelly.example.com".to_owned(),
            server: ServerInfo { id: "srv1".to_owned(), name: "Home Jelly".to_owned(), version: "10.11.0".to_owned() },
            quick_connect: true,
        })
    }

    #[test]
    fn jellyfin_quick_connect_poll_loop_success_cancel_expiry() {
        use starsync_core::QuickConnectSession;
        // --- success: probe -> initiate -> code -> approve -> linked
        let mut rt = runtime();
        rt.update(|s, _tx| {
            s.open_jf_add();
            if let Some(flow) = &mut s.jf_flow {
                flow.address = rune::TextEdit::new("jelly.example.com");
            }
            s.jf_probe_fake = Some(jf_probe_ok());
            s.jf_probe();
        });
        assert_eq!(rt.state.jf_flow.as_ref().unwrap().step, state::JfSignInStep::Method);
        assert!(rt.state.jf_flow.as_ref().unwrap().qc_available);
        rt.update(|s, _tx| s.start_qc());
        let generation = rt.state.jf_flow.as_ref().unwrap().generation;
        assert_eq!(rt.state.jf_flow.as_ref().unwrap().step, state::JfSignInStep::QcWaiting);
        rt.update(|s, tx| {
            s.jf_signin_fake_events.push_back(crate::jellyfin::SignInEvent::QcInitiated {
                generation,
                result: Ok(QuickConnectSession { code: "1234".to_owned(), secret: "s3cr3t".to_owned(), authenticated: false }),
            });
            s.poll_jellyfin_signin_at(100.0, tx);
        });
        let flow = rt.state.jf_flow.as_ref().unwrap();
        assert_eq!(flow.step, state::JfSignInStep::QcPolling);
        assert_eq!(flow.qc_code.as_deref(), Some("1234"));
        // Approved on the next check (due immediately at t=100).
        rt.update(|s, tx| {
            s.jf_signin_fake_events.push_back(crate::jellyfin::SignInEvent::QcChecked {
                generation,
                result: Ok(QuickConnectSession { code: "1234".to_owned(), secret: "s3cr3t".to_owned(), authenticated: true }),
            });
            s.poll_jellyfin_signin_at(100.0, tx);
            s.jf_signin_fake_events.push_back(crate::jellyfin::SignInEvent::QcAuthenticated {
                generation,
                result: Ok(jf_auth_done()),
            });
            s.poll_jellyfin_signin_at(100.0, tx);
        });
        assert!(rt.state.jf_flow.is_none(), "flow closes on link");
        assert!(!rt.state.jf_adding);
        let stored = rt.state.jellyfin_accounts.as_ref().unwrap().lock().unwrap();
        assert_eq!(stored.accounts().len(), 1, "QC sign-in stored the account");
        drop(stored);

        // --- cancel: late answers are dropped by generation.
        let mut rt = runtime();
        rt.update(|s, _tx| {
            s.open_jf_add();
            if let Some(flow) = &mut s.jf_flow {
                flow.address = rune::TextEdit::new("jelly.example.com");
            }
            s.jf_probe_fake = Some(jf_probe_ok());
            s.jf_probe();
            s.start_qc();
        });
        let generation = rt.state.jf_flow.as_ref().unwrap().generation;
        rt.update(|s, tx| {
            s.cancel_qc();
            s.jf_signin_fake_events.push_back(crate::jellyfin::SignInEvent::QcInitiated {
                generation,
                result: Ok(QuickConnectSession { code: "9999".to_owned(), secret: "late".to_owned(), authenticated: false }),
            });
            s.poll_jellyfin_signin_at(50.0, tx);
        });
        let flow = rt.state.jf_flow.as_ref().unwrap();
        assert_eq!(flow.step, state::JfSignInStep::Method, "cancel returns to method");
        assert_eq!(flow.qc_code, None, "late code dropped");

        // --- expiry: 10 minutes without approval.
        let mut rt = runtime();
        rt.update(|s, _tx| {
            s.open_jf_add();
            if let Some(flow) = &mut s.jf_flow {
                flow.address = rune::TextEdit::new("jelly.example.com");
            }
            s.jf_probe_fake = Some(jf_probe_ok());
            s.jf_probe();
            s.start_qc();
        });
        let generation = rt.state.jf_flow.as_ref().unwrap().generation;
        rt.update(|s, tx| {
            s.jf_signin_fake_events.push_back(crate::jellyfin::SignInEvent::QcInitiated {
                generation,
                result: Ok(QuickConnectSession { code: "1234".to_owned(), secret: "s3cr3t".to_owned(), authenticated: false }),
            });
            s.poll_jellyfin_signin_at(100.0, tx);
            // Past the 600 s deadline: the code expires.
            s.poll_jellyfin_signin_at(701.0, tx);
        });
        let flow = rt.state.jf_flow.as_ref().unwrap();
        assert_eq!(flow.step, state::JfSignInStep::Method);
        assert_eq!(flow.error.as_deref(), Some("The code expired. Try again."));

        // --- probe failure + QC-off error texts.
        let mut rt = runtime();
        rt.update(|s, _tx| {
            s.open_jf_add();
            if let Some(flow) = &mut s.jf_flow {
                flow.address = rune::TextEdit::new("nope.example.com");
            }
            s.jf_probe_fake = Some(Err(crate::jellyfin::client::JellyfinError::new("connect failed", Some(404))));
            s.jf_probe();
        });
        let flow = rt.state.jf_flow.as_ref().unwrap();
        assert_eq!(flow.step, state::JfSignInStep::Address);
        assert!(flow.error.as_deref().unwrap_or("").starts_with("No Jellyfin server at"), "{:?}", flow.error);
        rt.update(|s, _tx| {
            if let Some(flow) = &mut s.jf_flow {
                flow.address = rune::TextEdit::new("jelly.example.com");
            }
            s.jf_probe_fake = Some(jf_probe_ok());
            s.jf_probe();
            s.start_qc();
        });
        let generation = rt.state.jf_flow.as_ref().unwrap().generation;
        rt.update(|s, tx| {
            s.jf_signin_fake_events.push_back(crate::jellyfin::SignInEvent::QcInitiated {
                generation,
                result: Err(crate::jellyfin::client::JellyfinError::new("unauthorized", Some(401))),
            });
            s.poll_jellyfin_signin_at(10.0, tx);
        });
        let flow = rt.state.jf_flow.as_ref().unwrap();
        assert_eq!(flow.error.as_deref(), Some("Quick Connect is turned off on this server. Use your password."));
        assert_eq!(flow.step, state::JfSignInStep::Method);
    }

    #[test]
    fn jellyfin_library_page_password_flow_and_signout() {
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 2000.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "tab-settings");
        tap(&mut rt, "settings-library");
        frames(&mut rt, 2);
        assert!(rt.find("jf-accounts").is_some(), "accounts panel mounted");
        assert!(!rt.state.settings.guest_subtitles);
        tap(&mut rt, "jf-guest-subtitles");
        assert!(rt.state.settings.guest_subtitles);
        assert!(rt.find("jf-add-server").is_some());
        assert!(rt.find("web-links").is_some(), "Web links panel mounted");
        tap(&mut rt, "jf-add-server");
        frames(&mut rt, 2);
        assert!(rt.find("jf-address").is_some(), "address step mounted");
        rt.update(|s, _tx| {
            if let Some(flow) = &mut s.jf_flow {
                flow.address = rune::TextEdit::new("jelly.example.com");
            }
            s.jf_probe_fake = Some(jf_probe_ok());
        });
        tap(&mut rt, "jf-connect");
        frames(&mut rt, 2);
        assert!(rt.find("jf-quick-connect").is_some(), "method step offers Quick Connect");
        assert!(rt.find("jf-server-name").is_some(), "server line shows");
        tap(&mut rt, "jf-use-password");
        frames(&mut rt, 2);
        assert!(rt.find("jf-username").is_some());
        assert!(rt.find("jf-password").is_some());
        rt.update(|s, _tx| {
            s.settings_jf_username = rune::TextEdit::new("alice");
            s.settings_jf_password = rune::TextEdit::new("secret");
            s.jf_signin_fake = Some(Ok(jf_auth_done()));
        });
        tap(&mut rt, "jf-sign-in-submit");
        frames(&mut rt, 3);
        assert!(!rt.state.jf_adding, "panel closes on link");
        let stored = rt.state.jellyfin_accounts.as_ref().unwrap().lock().unwrap();
        assert_eq!(stored.accounts().len(), 1, "password sign-in stored");
        drop(stored);
        assert!(rt.find("jf-account-srv1").is_some(), "account tile mounted");
        // Sign out: first press arms the confirmation, confirm unlinks.
        tap(&mut rt, "jf-sign-out-srv1");
        frames(&mut rt, 2);
        assert!(rt.find("jf-sign-out-confirm").is_some(), "confirmation shown");
        tap(&mut rt, "jf-sign-out-confirm");
        frames(&mut rt, 3);
        let stored = rt.state.jellyfin_accounts.as_ref().unwrap().lock().unwrap();
        assert!(stored.accounts().is_empty(), "sign-out unlinked");
    }

    #[test]
    fn notifications_page_rows_and_sound_gating() {
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 2000.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "tab-settings");
        tap(&mut rt, "settings-notifications");
        frames(&mut rt, 2);
        assert!(rt.find("over-the-video").is_some());
        assert!(rt.find("notify-style").is_some());
        assert!(rt.find("chat-popups").is_some());
        assert!(rt.find("sound-volume").is_some());
        assert!(rt.find("sound-preset").is_some());
        // Danmaku is opt-in.
        tap(&mut rt, "notify-style");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.notify_style, starsync_core::settings_schema::NotifyStyle::Danmaku);
        // Each-sound fold: rows mount; nudge has no switch.
        tap(&mut rt, "settings-fold-sounds-each");
        frames(&mut rt, 2);
        assert!(rt.find("sound-on-join").is_some());
        assert!(rt.find("sound-on-nudge").is_none(), "a nudge always plays: no switch");
        assert!(rt.find("sound-play-join").is_some());
        // Sound gating: silent/headless and volume-0 never open a device.
        rt.update(|s, _tx| {
            s.audio_flag = false;
            s.preview_sfx("join");
            s.play_sfx("join");
        });
        assert!(rt.state.sfx_player.is_none());
        rt.update(|s, _tx| {
            s.audio_flag = true;
            s.settings.set_sound_volume(0.0);
            s.play_sfx("nudge");
            s.preview_sfx("join");
        });
        assert!(rt.state.sfx_player.is_none(), "volume 0 plays nothing");
    }

    #[test]
    fn help_page_mounts_marks_and_ctrl_shift_b_marks() {
        let env = Env { system_dark: true, scale: 2.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 2000.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        tap(&mut rt, "tab-settings");
        tap(&mut rt, "settings-help");
        frames(&mut rt, 2);
        assert!(rt.find("diagnostics-panel").is_some(), "Something wrong? panel mounted");
        assert!(rt.find("copy-diagnostics").is_some());
        assert!(rt.find("mark-problem").is_some());
        assert!(rt.find("open-logs-folder").is_some());
        assert!(rt.find("share-diagnostics").is_some());
        assert!(rt.find("shortcuts-panel").is_some());
        assert!(rt.find("about-panel").is_some());
        assert!(rt.find("open-source-licenses").is_some());
        // Mark a problem with a note: ring line + toast, field clears.
        rt.update(|s, _tx| s.diag_note = rune::TextEdit::new("the glitch at 12:03"));
        tap(&mut rt, "mark-problem");
        frames(&mut rt, 2);
        assert!(rt.state.diag_ring.text().contains("*** PROBLEM MARKED: the glitch at 12:03 ***"));
        assert_eq!(rt.state.diag_note.text, "");
        assert_eq!(rt.state.toasts.current().map(|t| t.text.as_str()), Some("Problem marked"));
        // Ctrl+Shift+B marks with no note.
        let mut ev = rune::KeyEvent::from(rune::Key::Text("B".to_owned()));
        ev.mods.ctrl = true;
        ev.mods.shift = true;
        rt.key(ev);
        rt.frame(0.0);
        assert!(rt.state.diag_ring.text().contains("*** PROBLEM MARKED ***"), "ctrl+shift+b marks");
        // Licenses expand.
        tap(&mut rt, "open-source-licenses");
        frames(&mut rt, 2);
        assert!(rt.find("licenses-block").is_some());
    }

    #[test]
    fn diagnostics_text_redacts_passwords_tokens_and_invites() {
        let mut s = State::default();
        s.audio_flag = false;
        s.settings.password = "hunter2secret".to_owned();
        s.settings.host_secret = "serverpw-1234".to_owned();
        s.settings.recents = vec![state::settings::Recent {
            name: "Bob".to_owned(),
            address: "example.org:9000".to_owned(),
            password: "recentpw99".to_owned(),
        }];
        // A linked Jellyfin token rides the literal scrub too.
        if let Some(store) = &s.jellyfin_accounts {
            store.lock().unwrap().upsert(crate::jellyfin::JellyfinAccount {
                server_id: "srv1".to_owned(),
                server_name: "Home".to_owned(),
                server_version: "10.11".to_owned(),
                urls: vec!["http://jelly.example.com".to_owned()],
                user_id: "u1".to_owned(),
                user_name: "alice".to_owned(),
                user_image_tag: None,
                token: "jellytoken-777".to_owned(),
                expired: false,
            });
        }
        s.diag("connecting with password=hunter2secret and pw=hunter2secret");
        s.diag("join starsync://example.org:9000/?pw=hunter2secret&name=Bob");
        s.diag("token jellytoken-777 at /a/default/0123456789abcdef0123456789abcdef/x.png");
        s.diag("server password is serverpw-1234, recent is recentpw99");
        s.diag("plain line stays");
        let text = s.diagnostics_text();
        for secret in ["hunter2secret", "serverpw-1234", "recentpw99", "jellytoken-777", "0123456789abcdef0123456789abcdef"] {
            assert!(!text.contains(secret), "diagnostics must not contain {secret}:\n{text}");
        }
        assert!(text.contains("plain line stays"));
        assert!(text.contains(&format!("Starsync {}", crate::sync::APP_VERSION)), "version header:\n{text}");
        assert!(text.contains("--- recent log ---"));
    }

    /// An online state over a recording link: welcomed as m1, group
    /// held at 10 s with Bob BRB and Ann loading, media opened (via a
    /// FakePlayer, so the coordinator's seek gate is armed).
    fn online_runtime(rec: &RecordingLink) -> Runtime<State> {
        online_runtime_brb(rec, true)
    }

    fn online_runtime_brb(rec: &RecordingLink, bob_brb: bool) -> Runtime<State> {
        use starsync_core::{HoldInfo, Member, StateBroadcast, WelcomeMessage};
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        let mut side = SyncSide {
            link: Box::new(rec.clone()),
            conn: Connection::with_seed(
                ConnectParams {
                    host: "127.0.0.1".to_owned(),
                    port: 18083,
                    secret: "pw".to_owned(),
                    name: "Rune".to_owned(),
                },
                IdentityStore::ephemeral(),
                3,
            ),
            coord: Coordinator::new(),
            waker: waker.clone(),
            audio: false,
            opener: Box::new(media::FakeOpener::new()),
            jellyfin: None,
        };
        side.conn.begin(0);
        let welcome = starsync_core::ServerMsg::Welcome(WelcomeMessage {
            token: "tok".to_owned(),
            member_id: "m1".to_owned(),
            instance: "boot".to_owned(),
            ..WelcomeMessage::default()
        });
        side.conn.on_event(&sync::link::LinkEvent::Frame(welcome.clone()), 10);
        let mut sink = sync::coordinator::FakePlayer::default();
        side.coord.on_server_msg(&welcome, 10, &mut sink);
        let member = |id: &str, name: &str, presence: &str, loading: bool| Member {
            id: id.to_owned(),
            name: name.to_owned(),
            presence: presence.to_owned(),
            loading,
            ..Member::default()
        };
        let mut st = StateBroadcast {
            event_id: 1,
            transport: "held".to_string(),
            position: 10.0,
            server_time: "2026-01-01T12:00:00Z".to_owned(),
            media_id: 1,
            wish: "pause".to_owned(),
            members: vec![
                member("m1", "Me", "in", false),
                member("m2", "Bob", if bob_brb { "brb" } else { "in" }, false),
                member("m3", "Ann", "in", true),
            ],
            hold: bob_brb.then(|| HoldInfo {
                brb: vec!["m2".to_owned()],
                ..HoldInfo::default()
            }),
            ..StateBroadcast::default()
        };
        st.media = Some(starsync_core::Media {
            name: "Ep 06.mkv".to_owned(),
            url: Some("https://example.org/ep06.mkv".to_owned()),
            duration: 100.0,
            ..starsync_core::Media::default()
        });
        side.coord
            .on_server_msg(&starsync_core::ServerMsg::State(st), 10, &mut sink);

        let mut state = State::default();
        state.waker = Some(waker);
        state.sync = Some(side);
        state.position = 10.0;
        state.duration = 100.0;
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(state, view::view, (960.0, 600.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        rt
    }

    /// `online_runtime_brb` rebuilt at a custom window size (the
    /// 1280-wide docked-details cases).
    fn online_runtime_brb_w(rec: &RecordingLink, bob_brb: bool, w: f32, h: f32) -> Runtime<State> {
        let mut rt = online_runtime_brb(rec, bob_brb);
        // Rebuild at the requested size with the same seeded state.
        let state = std::mem::replace(&mut rt.state, State::default());
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt2 = Runtime::new(state, view::view, (w, h), env);
        rt2.poll = Some(poll);
        rt2.on_key = Some(on_key);
        rt2.frame(0.0);
        rt2
    }

    /// A welcomed room watching a live stream: the coordinator
    /// seeded through a scripted fake player (stream start 42000,
    /// player at 550), the clock ponged so the server clock reads
    /// 2026-01-01T12:00 at seed time.
    fn live_runtime(rec: &RecordingLink, behind: f64, live_from: f64) -> Runtime<State> {
        use starsync_core::{Member, StateBroadcast, WelcomeMessage};
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        let mut side = SyncSide {
            link: Box::new(rec.clone()),
            conn: Connection::with_seed(
                ConnectParams {
                    host: "127.0.0.1".to_owned(),
                    port: 18083,
                    secret: "pw".to_owned(),
                    name: "Rune".to_owned(),
                },
                IdentityStore::ephemeral(),
                3,
            ),
            coord: Coordinator::new(),
            waker: waker.clone(),
            audio: false,
            opener: Box::new(media::FakeOpener::new()),
            jellyfin: None,
        };
        side.conn.begin(0);
        let welcome = starsync_core::ServerMsg::Welcome(WelcomeMessage {
            token: "tok".to_owned(),
            member_id: "m1".to_owned(),
            instance: "boot".to_owned(),
            ..WelcomeMessage::default()
        });
        side.conn.on_event(&sync::link::LinkEvent::Frame(welcome.clone()), 10);
        let mut sink = sync::coordinator::FakePlayer::default();
        sink.position_v = 550.0;
        sink.duration_v = 900.0;
        sink.buffered_v = 12.0;
        sink.stream_start_v = Some(42000.0);
        sink.cached_v = starsync_core::CachedRanges { ranges: vec![(0.0, 900.0)], to_end: false };
        side.coord.on_server_msg(&welcome, 10, &mut sink);
        let member = |id: &str, name: &str| Member {
            id: id.to_owned(),
            name: name.to_owned(),
            presence: "in".to_owned(),
            ..Member::default()
        };
        let st = StateBroadcast {
            event_id: 1,
            transport: "playing".to_string(),
            position: 42550.0,
            server_time: "2026-01-01T12:00:00Z".to_owned(),
            media_id: 1,
            wish: "play".to_owned(),
            media: Some(starsync_core::Media {
                name: "Live show".to_owned(),
                url: Some("https://example.org/live.m3u8".to_owned()),
                live: true,
                ..starsync_core::Media::default()
            }),
            members: vec![member("m1", "Me"), member("m2", "Bob")],
            live_from,
            behind,
            ..StateBroadcast::default()
        };
        side.coord.on_server_msg(&starsync_core::ServerMsg::State(st), 10, &mut sink);
        let t0 = starsync_core::parse_iso8601_utc_ms("2026-01-01T12:00:00Z").unwrap();
        let wall = sync::now_ms();
        let pong = starsync_core::ServerMsg::Pong(starsync_core::PongMessage {
            client_ms: wall,
            server_ms: t0,
        });
        side.conn.on_event(&sync::link::LinkEvent::Frame(pong.clone()), wall);
        side.coord.on_server_msg(&pong, wall, &mut sink);

        let mut state = State::default();
        state.waker = Some(waker);
        state.sync = Some(side);
        state.media_opened = true;
        state.position = 550.0;
        state.duration = 900.0;
        state.buffered = 12.0;
        state.cached_ranges =
            starsync_core::CachedRanges { ranges: vec![(300.0, 700.0)], to_end: false };
        state.chapters = vec![
            mpv_session::Chapter { title: "OP".to_owned(), time: 0.0 },
            mpv_session::Chapter { title: "Main".to_owned(), time: 120.0 },
        ];
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(state, view::view, (960.0, 600.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        rt
    }

    fn live_state_frame(transport: &str, position: f64, live_from: f64, behind: f64) -> starsync_core::StateBroadcast {
        use starsync_core::{Member, StateBroadcast};
        let member = |id: &str, name: &str| Member {
            id: id.to_owned(),
            name: name.to_owned(),
            presence: "in".to_owned(),
            ..Member::default()
        };
        StateBroadcast {
            event_id: 2,
            transport: transport.to_string(),
            position,
            server_time: "2026-01-01T12:00:00Z".to_owned(),
            media_id: 1,
            wish: if transport == "playing" { "play" } else { "pause" }.to_owned(),
            media: Some(starsync_core::Media {
                name: "Live show".to_owned(),
                url: Some("https://example.org/live.m3u8".to_owned()),
                live: true,
                ..starsync_core::Media::default()
            }),
            members: vec![member("m1", "Me"), member("m2", "Bob")],
            live_from,
            behind,
            ..StateBroadcast::default()
        }
    }

    #[test]
    fn live_ui_behind_shows_window_go_live_and_no_chapters_or_skip() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = live_runtime(&rec, 150.0, 42172.0);
        frames(&mut rt, 3);
        assert!(rt.state.is_live());
        assert!(rt.state.behind_live(), "150 s behind: Go live shows");
        let bar = rt.state.live_bar().expect("the rewound window");
        // Top ≈ group 42550 + behind 150 (plus sub-second run-on);
        // the window is top - liveFrom.
        assert!((bar.length - 528.0).abs() < 5.0, "bar length {}", bar.length);
        assert_eq!(bar.from, 42172.0);
        assert!(rt.find("live-seek-bar").is_some(), "live band with a window");
        assert!(rt.find("seek-bar").is_none(), "no VOD seek bar");
        assert!(rt.find("live-time").is_some(), "behind-live time at the right");
        assert!(rt.find("live-dot").is_none(), "no dot while behind");
        assert!(rt.find("control-go-live").is_some(), "Go live button");
        assert!(rt.find("control-chapter-next").is_none(), "no chapter buttons on live");
        assert!(rt.find("skip-pill").is_none(), "no skip pill on live");
        // Go live: the group seek past the top goes out at once.
        rec.clear_sent();
        tap(&mut rt, "control-go-live");
        frames(&mut rt, 3);
        let seeks: Vec<f64> = rec
            .sent()
            .iter()
            .filter_map(|m| match m {
                ClientMsg::Seek(s) => Some(s.position),
                _ => None,
            })
            .collect();
        assert!(
            seeks.iter().any(|p| *p > 42700.0 && *p < 42900.0),
            "go-live seek past the top (~42760): {seeks:?}"
        );
    }

    #[test]
    fn live_ui_at_live_shows_dot_and_no_go_live() {
        let rec = RecordingLink::default();
        let mut rt = live_runtime(&rec, 0.0, 42172.0);
        frames(&mut rt, 3);
        assert!(!rt.state.behind_live());
        assert!(rt.find("live-seek-bar").is_some());
        assert!(rt.find("live-time").is_some(), "LIVE at the right");
        assert!(rt.find("live-dot").is_some(), "the red dot at live");
        assert!(rt.find("control-go-live").is_none(), "no Go live at live");
    }

    #[test]
    fn live_ui_without_window_band_carries_only_the_time() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = live_runtime(&rec, 150.0, 0.0);
        frames(&mut rt, 3);
        assert!(rt.state.live_bar().is_none(), "no window: no bar");
        assert!(rt.find("live-band").is_some(), "the LIVE-only band");
        assert!(rt.find("live-seek-bar").is_none());
        assert!(rt.find("live-time").is_some());
        assert!(rt.find("control-go-live").is_some(), "Go live needs no window");
        rec.clear_sent();
        tap(&mut rt, "live-band");
        frames(&mut rt, 3);
        assert!(
            !rec.sent().iter().any(|m| matches!(m, ClientMsg::Seek(_))),
            "a press on the windowless band seeks nowhere: {:?}",
            rec.sent()
        );
    }

    #[test]
    fn live_status_paused_detail_and_silence_before_the_point() {
        let rec = RecordingLink::default();
        let mut rt = live_runtime(&rec, 150.0, 0.0);
        // Paused, nobody can rewind: the pill says where play goes.
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(
            live_state_frame("held", 42550.0, 0.0, 150.0),
        )));
        frames(&mut rt, 3);
        assert_eq!(
            rt.state.status_text_detail(),
            Some(("Paused".to_owned(), Some("This stream can't rewind: play goes back to live".to_owned())))
        );
        assert!(rt.find("player-status-detail").is_some(), "the detail line mounted");
        // Held at 0: nothing to say until the first report.
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(
            live_state_frame("held", 0.0, 0.0, 0.0),
        )));
        frames(&mut rt, 3);
        assert_eq!(rt.state.status_line(), None, "held at 0 says nothing");
    }

    fn frames(rt: &mut Runtime<State>, count: usize) {
        for _ in 0..count {
            rt.frame(1.0 / 60.0);
        }
    }

    #[test]
    fn strip_tab_and_volume_slider_are_vertically_centered() {
        // Centering report (measured defects): the tab stack sat
        // 17.75pt too high in the 60pt strip (cross-axis-only
        // centring), and the volume track sat 11pt above the
        // capsule centre with no thumb. Dart: Column centered in
        // the strip (party_strip.dart:416-448); volume thumb r5 at
        // (x(volume), height/2) in a 24pt box (volume.dart).
        let mut rt = session_runtime();
        frames(&mut rt, 4);
        let under = element_rect(&rt, "tab-library-underline").expect("underline mounted");
        let under_cy = under[1] + under[3] / 2.0;
        assert!(under_cy > 34.0 && under_cy < 52.0, "underline in the strip's lower half, not top-pinned: {under:?}");
        let thumb = element_rect(&rt, "volume-bar-thumb").expect("volume thumb mounted");
        let icon = element_rect(&rt, "volume-icon").expect("volume icon mounted");
        let bar = element_rect(&rt, "volume-bar").expect("volume bar mounted");
        assert_eq!(bar[3], 24.0, "Dart volume box is 24pt: {bar:?}");
        let thumb_cy = thumb[1] + thumb[3] / 2.0;
        let icon_cy = icon[1] + icon[3] / 2.0;
        assert!((thumb_cy - icon_cy).abs() <= 2.0, "thumb centred with icon: thumb {thumb_cy} icon {icon_cy}");
        assert!(thumb[0] >= bar[0] - 0.5 && thumb[0] + thumb[2] <= bar[0] + bar[2] + 0.5, "thumb inside the bar: thumb {thumb:?} bar {bar:?}");
        assert_eq!(thumb[2], 10.0, "r5 thumb is 10pt across");
        assert_eq!(thumb[3], 10.0);
    }

    #[test]
    fn transport_auto_hides_after_3s_of_still_pointer() {
        // Owner finding: controls never hid windowed. Static logic
        // was sound; synthetic root move deliveries re-stamped the
        // clock continuously. Re-stamps now require a >2pt real
        // move (note_pointer). Runtime proof: move -> advance 3.5s
        // of frames while playing -> hidden; repeated stationary
        // moves don't re-stamp; a real move shows again; paused
        // never hides.
        let mut rt = session_runtime();
        rt.state.paused = false;
        frames(&mut rt, 2);
        assert!(rt.state.transport_visible);
        rt.pointer_move(480.0, 300.0);
        rt.frame(0.0);
        assert!(rt.state.transport_visible, "move shows chrome");
        // Stationary synthetic re-deliveries at the same spot must
        // not extend the deadline.
        for _ in 0..10 {
            rt.frame(0.1);
            rt.pointer_move(480.0, 300.0);
            rt.frame(0.0);
        }
        assert!(rt.state.transport_visible, "still within 3s");
        for _ in 0..25 {
            rt.frame(0.1);
        }
        assert!(!rt.state.transport_visible, "hidden after 3.5s still");
        rt.pointer_move(500.0, 300.0);
        rt.frame(0.0);
        assert!(rt.state.transport_visible, "a real 20pt move shows chrome again");
        // Paused: chrome stays.
        rt.update(|s, _tx| s.paused = true);
        for _ in 0..40 {
            rt.frame(0.1);
        }
        assert!(rt.state.transport_visible, "paused keeps chrome up");
    }

    #[test]
    fn controls_hide_when_pointer_leaves_the_video_and_return_on_enter() {
        // Dart ControlsFrame onExit (frame.dart:182-186): leaving the
        // player frame hides the controls at once; re-entering wakes
        // them. Window-wide moves (root listener) must not wake them.
        let mut rt = session_runtime();
        rt.state.paused = false;
        frames(&mut rt, 2);
        let ([vx, vy, vw, vh], _) = rt.presented("video-area").expect("video area presented");
        rt.pointer_move(vx + vw * 0.5, vy + vh * 0.5);
        rt.frame(0.0);
        assert!(rt.state.transport_visible, "inside the player frame");
        // Move onto the strip above the player body.
        rt.pointer_move(10.0, 10.0);
        for _ in 0..3 {
            rt.frame(0.0);
        }
        assert!(!rt.state.transport_visible, "leaving the frame hides the controls");
        assert!(rt.find("play-toggle").is_none(), "controls unmounted");
        // Re-entering wakes them again.
        rt.pointer_move(vx + 30.0, vy + 30.0);
        rt.frame(0.0);
        assert!(rt.state.transport_visible, "returning shows the controls");
    }

    #[test]
    fn cursor_follows_visibility_and_region() {
        // Dart: player frame cursor basic/none with the controls
        // (frame.dart:179), click over the timeline with a
        // duration (timeline.dart:352) and over buttons
        // (minimal/style.dart:106). Pin Cursor::Hidden is the
        // `none`; Runtime::cursor() reads the resolved shape.
        let mut rt = session_runtime();
        rt.state.duration = 1200.0;
        rt.state.position = 100.0;
        frames(&mut rt, 2);
        assert!(rt.state.transport_visible);
        let (vx, vy) = rt.find("video-area").expect("video area");
        rt.pointer_move(vx, vy - 80.0);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), rune::Cursor::Default, "basic arrow over the picture");
        let (sx, sy) = rt.find("seek-bar").expect("seek bar");
        rt.pointer_move(sx, sy);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), rune::Cursor::Pointer, "click over the timeline");
        let (px, py) = rt.find("play-toggle").expect("play toggle");
        rt.pointer_move(px, py);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), rune::Cursor::Pointer, "click over a button");
        // Still pointer: chrome hides and the cursor with it —
        // no stuck pointer hand left over the picture.
        rt.pointer_move(vx, vy - 80.0);
        rt.frame(0.0);
        for _ in 0..40 {
            rt.frame(0.1);
        }
        assert!(!rt.state.transport_visible, "chrome auto-hid");
        assert_eq!(rt.cursor(), rune::Cursor::Hidden, "cursor hidden with the controls");
        // A real move brings both back (basic over the picture).
        rt.pointer_move(vx + 30.0, vy - 80.0);
        rt.frame(0.0);
        assert!(rt.state.transport_visible);
        assert_eq!(rt.cursor(), rune::Cursor::Default);
    }

    #[test]
    fn session_screen_shows_party_chips_and_transport() {
        let rec = RecordingLink::default();
        let rt = online_runtime(&rec);
        for key in [
            "party-strip",
            "strip-profile",
            "member-m1",
            "member-m2",
            "member-m3",
            "seek-bar",
            "play-toggle",
            "volume-bar",
            "volume-icon",
            "chat-toggle",
            "controls-more",
            "fullscreen-toggle",
            "strip-leave",
            "player-status",
            "video-area",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        assert!(rt.find("chat-panel").is_none(), "chat starts closed");
    }

    #[test]
    fn play_toggle_sends_the_group_intent() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        // Group wish is pause-side, so the button asks to play.
        tap(&mut rt, "play-toggle");
        frames(&mut rt, 4);
        assert!(
            rec.sent().contains(&ClientMsg::Play),
            "sent: {:?}",
            rec.sent()
        );
    }

    #[test]
    fn chat_unread_increments_and_panel_sends() {
        use starsync_core::{ClientMsg, ServerMsg};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::Chat(
            starsync_core::ChatNotice {
                text: "hi room".to_owned(),
                from: "Bob".to_owned(),
                from_id: "m2".to_owned(),
                ..starsync_core::ChatNotice::default()
            },
        )));
        frames(&mut rt, 6);
        assert_eq!(rt.state.unread_chat(), 1, "unread while closed");
        tap(&mut rt, "chat-toggle");
        assert!(rt.find("chat-panel").is_some());
        assert!(rt.find("chat-input").is_some());
        assert_eq!(rt.state.unread_chat(), 0, "opening resets unread");
        rt.state.chat_draft = rune::TextEdit::new("hello back");
        tap(&mut rt, "chat-send");
        frames(&mut rt, 4);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Chat(c) if c.text == "hello back")),
            "sent: {:?}",
            rec.sent()
        );
        assert!(rt.state.chat_draft.text.is_empty(), "draft cleared after send");
    }

    /// Snapshot-bordered element lookup: the painted `Border` command for
    /// the element with `key` (remapped snapshot index -> `elements()`).
    fn border_of(
        rt: &mut Runtime<State>,
        key: &str,
    ) -> Option<(rune::RoundedBox, [f32; 4], rune::Color, Option<[f32; 2]>)> {
        let snap = rt.frame_snapshot(0.0).snapshot;
        let elems = rt.elements();
        let idx = elems.iter().position(|e| e.key.as_deref() == Some(key))?;
        snap.commands.iter().find_map(|cmd| match cmd {
            rune::PaintCommand::Border { element_index, shape, widths, color, dash, .. }
                if *element_index == Some(idx) =>
            {
                Some((*shape, *widths, *color, *dash))
            }
            _ => None,
        })
    }

    #[test]
    fn avatar_edges_draw_loading_arc_progress_run_and_gone_arc() {
        use starsync_core::ServerMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let ann_rect = rt.elements().iter().find(|e| e.key.as_deref() == Some("member-m3"))
            .expect("Ann avatar").rect;
        // Loading with no known buffer yet: a 22% white arc on the edge,
        // no LOADER glyph text.
        let (shape, widths, color, dash) = border_of(&mut rt, "avatar-loading").expect("loading ring");
        assert_eq!(shape.rect, ann_rect, "ring sits on the avatar box");
        assert_eq!(shape.radii, [48.0 * 0.22; 4], "rounded-square outline");
        assert!(widths.iter().all(|w| (*w - 2.5).abs() < 0.01), "2.5 pt stroke: {widths:?}");
        assert!((color.a - 1.0).abs() < 0.01 && color.r > 0.99 && color.g > 0.99 && color.b > 0.99, "white arc");
        let [d, g] = dash.expect("dashed arc");
        assert!((d / (d + g) - 0.22).abs() < 0.005, "22% arc: {d} / {}", d + g);
        let (u_shape, u_widths, u_color, u_dash) =
            border_of(&mut rt, "avatar-loading-underlay").expect("ring underlay");
        assert!((u_shape.rect[0] - (ann_rect[0] - 0.75)).abs() < 0.01);
        assert!((u_shape.rect[2] - (ann_rect[2] + 1.5)).abs() < 0.01);
        assert!((u_shape.radii[0] - (48.0 * 0.22 + 0.75)).abs() < 0.01);
        assert!(u_widths.iter().all(|w| (*w - 4.0).abs() < 0.01), "4 pt halo: {u_widths:?}");
        assert!((u_color.a - 0.45).abs() < 0.02 && u_color.r < 0.01, "black 45% underlay");
        assert_eq!(u_dash, dash, "underlay shares the arc geometry");
        let phase_of = |rt: &Runtime<State>, key: &str| {
            rt.elements().into_iter().find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} mounted")).loop_phase
        };
        assert!(rt.elements().iter().find(|e| e.key.as_deref() == Some("avatar-loading")).unwrap().text.is_none(),
            "no loader glyph under the ring key");
        let p0 = phase_of(&rt, "avatar-loading").expect("loading arc turns");
        assert!(phase_of(&rt, "avatar-loading-underlay").is_some(), "halo turns with the arc");
        rt.frame(0.4);
        let p1 = phase_of(&rt, "avatar-loading").expect("still turning");
        assert!((p1 - p0).abs() > 1e-4, "arc phase advances: {p0} -> {p1}");
        // Known buffer (2 s of the 4 s need at 10 s of 100 s): a 50%
        // white run from the top, still at rest.
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().unwrap_or_default();
        st.event_id += 1;
        let ann = st.members.iter_mut().find(|m| m.id == "m3").unwrap();
        ann.buffered = 2.0;
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        frames(&mut rt, 4);
        let (_, _, _, dash) = border_of(&mut rt, "avatar-loading").expect("progress run");
        let [d, g] = dash.expect("progress dash");
        assert!((d / (d + g) - 0.5).abs() < 0.005, "50% buffered run: {d} / {}", d + g);
        // Circle setting: the same run follows the circle outline.
        rt.update(|s, _tx| s.settings.avatar_circle = true);
        frames(&mut rt, 60);
        let (shape, _, _, _) = border_of(&mut rt, "avatar-loading").expect("circle ring");
        assert!((shape.radii[0] - 24.0).abs() < 0.1, "circle outline: {:?}", shape.radii);
        // Reconnecting: Bob gone, Ann no longer loading -> amber 28% arc.
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().unwrap_or_default();
        st.event_id += 1;
        for m in &mut st.members {
            if m.id == "m3" {
                m.loading = false;
            }
            if m.id == "m2" {
                m.gone_since = Some("2026-01-01T11:59:00.000Z".to_owned());
            }
        }
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        frames(&mut rt, 4);
        let bob_rect = rt.elements().iter().find(|e| e.key.as_deref() == Some("member-m2"))
            .expect("Bob avatar").rect;
        let (shape, _, color, dash) = border_of(&mut rt, "avatar-loading").expect("gone ring");
        assert_eq!(shape.rect, bob_rect, "gone ring on Bob's avatar");
        assert!((shape.radii[0] - 24.0).abs() < 0.1, "circle outline: {:?}", shape.radii);
        assert!((color.r - 1.0).abs() < 0.01 && (color.g - 0.533).abs() < 0.02 && color.b < 0.01, "amber arc: {color:?}");
        let [d, g] = dash.expect("gone dash");
        assert!((d / (d + g) - 0.28).abs() < 0.005, "28% arc: {d} / {}", d + g);
        let q0 = phase_of(&rt, "avatar-loading").expect("gone arc turns");
        rt.frame(0.4);
        let q1 = phase_of(&rt, "avatar-loading").expect("still turning");
        assert!((q1 - q0).abs() > 1e-4, "gone arc advances: {q0} -> {q1}");
        let rings = rt.elements().iter().filter(|e| e.key.as_deref() == Some("avatar-loading")).count();
        assert_eq!(rings, 1, "only Bob's gone avatar has a ring");
    }

    #[test]
    fn person_popover_opens_on_chip_and_actions_send() {
        use starsync_core::{ClientMsg, Presence};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        // Strip marks: Bob's BRB tile, Ann's loading spinner.
        assert!(rt.find("state-brb").is_some(), "BRB badge tile on Bob's avatar");
        assert!(rt.find("avatar-loading").is_some(), "Ann is loading: spinner on her avatar");
        tap(&mut rt, "member-m2");
        assert!(rt.find("person-card").is_some(), "328px popover mounted");
        assert!(rt.find("person-name").is_some());
        assert!(rt.find("person-presence").is_some());
        assert!(
            rt.find("person-action-dontWaitFor").is_some(),
            "Bob is BRB: don't-wait offered"
        );
        assert!(rt.find("person-action-waitFor").is_none(), "no wait-for while waited on");
        assert!(rt.find("person-action-nudge").is_some());
        tap(&mut rt, "person-action-dontWaitFor");
        frames(&mut rt, 4);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Continue(c) if c.target.as_deref() == Some("m2")
            )),
            "continue sent: {:?}",
            rec.sent()
        );
        assert!(rt.find("person-card").is_none(), "an action closes the card");
        // Self card: Out offered, never nudge yourself; Esc closes.
        tap(&mut rt, "strip-profile");
        assert!(rt.find("person-card").is_some());
        assert!(rt.find("person-action-out").is_some());
        assert!(rt.find("person-action-nudge").is_none(), "never nudge yourself");
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        assert!(rt.find("person-card").is_none(), "Esc closes the card");
        assert!(rt.state.selected_member.is_none());
        let _ = Presence::In;
    }

    #[test]
    fn fullscreen_party_cards_hold_controls_and_restore() {
        let mut rt = online_runtime(&RecordingLink::default());
        assert!(rt.find("fullscreen-window-buttons").is_none());
        rt.update(|s, _| s.toggle_fullscreen());
        frames(&mut rt, 30);
        for key in ["fullscreen-party", "member-m1", "member-m2", "state-brb",
                    "window-minimize", "window-restore", "window-close"] {
            assert!(rt.find(key).is_some(), "{key}");
        }
        our_tap(&mut rt, "member-m2");
        assert!(rt.find("person-card").is_some());
        assert_eq!(rt.state.selected_member.as_deref(), Some("m2"));
        rt.state.paused = false;
        rt.state.last_pointer_at = Some(0.);
        rt.state.update_transport_visibility(8.);
        assert!(rt.state.transport_visible);
        rt.update(|s, _| {
            s.close_person();
            s.paused = true;
            s.player_panel_open = true;
        });
        frames(&mut rt, 30);
        let ([x, _, w, _], _) = rt.presented("fullscreen-party").unwrap();
        assert!(x >= 0. && x + w <= 960. - 324., "clear of player panel");
        rt.update(|s, _| s.player_panel_open = false);
        frames(&mut rt, 30);
        tap(&mut rt, "window-restore");
        frames(&mut rt, 30);
        assert!(!rt.state.fullscreen);
        assert!(rt.find("party-strip").is_some());
        assert!(rt.find("fullscreen-party").is_none());
    }

    #[test]
    fn fullscreen_party_window_close_uses_normal_shell_request() {
        let mut rt = online_runtime_brb_w(&RecordingLink::default(), false, 480., 420.);
        rt.update(|s, _| s.toggle_fullscreen());
        frames(&mut rt, 30);
        let ([x, _, w, _], _) = rt.presented("window-close").unwrap();
        assert!(x >= 0. && x + w <= 480.);
        tap(&mut rt, "window-close");
        assert!(rt.take_shell_request().is_some());
    }

    #[test]
    fn party_stack_shows_self_and_own_member_card_stats() {
        use starsync_core::ServerMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        frames(&mut rt, 2);
        assert!(rt.find("member-m1").is_some(), "self appears in the party stack");
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().unwrap();
        st.event_id += 1;
        st.members[0].app = Some("0.1.0".to_owned());
        let mut sink = sync::coordinator::FakePlayer::default();
        rt.state.sync.as_mut().unwrap().coord.on_server_msg(&ServerMsg::State(st), 10, &mut sink);
        rt.frame(0.05);
        our_tap(&mut rt, "member-m1");
        frames(&mut rt, 2);
        assert_eq!(rt.state.selected_member.as_deref(), Some("m1"), "self avatar opens the member card");
        assert!(rt.find("person-card").is_some());
        assert!(rt.find("person-app").is_some(), "own member facts are shown");
        assert!(rt.find("person-action-out").is_some());
    }

    #[test]
    fn person_popover_host_crown_and_words_badges() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        // Bob hosts this room: crown on the strip avatar, pill in the card.
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().unwrap();
        st.members[1].host = true;
        let mut sink = sync::coordinator::FakePlayer::default();
        rt.state.sync.as_mut().unwrap().coord.on_server_msg(
            &starsync_core::ServerMsg::State(st),
            sync::now_ms(),
            &mut sink,
        );
        // The stack reorders host-first with a glide; let it settle.
        frames(&mut rt, 20);
        assert!(rt.find("host-crown").is_some(), "host crown on Bob's strip avatar");
        tap(&mut rt, "member-m2");
        assert!(rt.find("person-host-pill").is_some(), "host pill in the card header");
        // Words badges (Settings → Party): the tile reads BRB as a word.
        rt.state.selected_member = None;
        rt.state.settings.badge_style = starsync_core::settings_schema::BadgeStyle::Words;
        rt.frame(0.05);
        let ([_, _, w, h], _) = rt.presented("state-brb").expect("words tile presented");
        assert!(h < 20.0 && w >= h, "words tile keeps the badge height {w}x{h}");
    }

    #[test]
    fn focus_loss_cancels_space_and_radial_before_release() {
        use starsync_core::ClientMsg;
        for away in [false, true] {
            let rec = RecordingLink::default();
            let mut rt = online_runtime_brb(&rec, away);
            let space = || rune::KeyEvent::from(rune::Key::Text(" ".into()));
            rec.clear_sent();
            rt.key(space());
            rt.frame(0.0);
            assert!(rt.state.space.down());
            rt.update(|s, tx| s.on_focus_clock(false, tx.clock()));
            assert!(!rt.state.space.down());
            for _ in 0..23 {
                rt.frame(0.1);
            }
            rt.key_up(space());
            frames(&mut rt, 3);
            assert!(!rec.sent().iter().any(|m| matches!(m, ClientMsg::Presence(_) | ClientMsg::Play | ClientMsg::Pause)));
        }
        let mut rt = online_runtime(&RecordingLink::default());
        let (x, y) = rt.find("video-area").unwrap();
        rt.secondary_down(x, y);
        frames(&mut rt, 12);
        assert!(rt.state.radial.is_some());
        rt.update(|s, tx| s.on_focus_clock(false, tx.clock()));
        rt.secondary_up(x, y - 80.);
        frames(&mut rt, 3);
        assert!(rt.state.radial.is_none());
        assert_eq!(rt.state.sync.as_ref().unwrap().coord.own_presence(), starsync_core::Presence::In);
    }

    #[test]
    fn space_tap_plays_and_hold_goes_brb() {
        use starsync_core::{ClientMsg, Presence};
        let rec = RecordingLink::default();
        let mut rt = online_runtime_brb(&rec, false);
        let space = || rune::KeyEvent::from(rune::Key::Text(" ".to_owned()));
        // Tap while the group is paused-side: play on key-up.
        rt.key(space());
        rt.frame(1.0 / 60.0);
        assert!(rt.key_up(space()));
        frames(&mut rt, 4);
        assert!(
            rec.sent().contains(&ClientMsg::Play),
            "tap played: {:?}",
            rec.sent()
        );
        // Hold ≥600 ms: BRB (keep-pause, group was paused-side).
        rt.key(space());
        for _ in 0..8 {
            rt.frame(0.1);
        }
        frames(&mut rt, 4);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Presence(p) if p.state == Presence::Brb && !p.resume
            )),
            "hold went BRB: {:?}",
            rec.sent()
        );
        // The release is eaten by the focused control here (Rune
        // routing); the Done press is dropped by poll past 3 s.
        let _ = rt.key_up(space());
        for _ in 0..25 {
            rt.frame(0.1);
        }
        assert!(!rt.state.space.down(), "orphaned Done press recovered");
    }

    #[test]
    fn space_while_others_brb_tap_is_brb_too_and_long_hold_continues() {
        use starsync_core::{ClientMsg, Presence};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec); // Bob BRB
        let space = || rune::KeyEvent::from(rune::Key::Text(" ".to_owned()));
        rt.key(space());
        rt.frame(1.0 / 60.0);
        assert!(rt.key_up(space()));
        frames(&mut rt, 4);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Presence(p) if p.state == Presence::Brb
            )),
            "tap while Bob BRB: BRB too: {:?}",
            rec.sent()
        );
        // Hold ≥2 s: continue without them.
        rt.key(space());
        for _ in 0..23 {
            rt.frame(0.1);
        }
        frames(&mut rt, 4);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Continue(_))),
            "long hold continues without: {:?}",
            rec.sent()
        );
        assert!(rt.key_up(space()));
    }

    /// Dart parity (app_keys.dart:10-19, session_player.dart:325-380):
    /// playback keys are claimed ahead of the focused control, so a
    /// focused button never re-presses on Space and a focused slider
    /// never eats the arrows; Tab toggles chat with a button focused.
    /// Typing in a field still blocks every playback key.
    #[test]
    fn playback_keys_win_over_focused_button_and_slider() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime_brb(&rec, false);
        let space = || rune::KeyEvent::from(rune::Key::Text(" ".to_owned()));
        // Clicking the mute button presses it once (and must not leave
        // it holding Space focus): a Space tap then plays the group
        // (paused-side tap) without un-muting.
        tap(&mut rt, "volume-icon");
        assert!(rt.state.muted, "button press muted");
        rt.key(space());
        rt.frame(1.0 / 60.0);
        assert!(rt.key_up(space()), "Space release reaches the gesture, not the button");
        frames(&mut rt, 4);
        assert!(rt.state.muted, "Space did not re-press the focused button");
        assert!(
            rec.sent().contains(&ClientMsg::Play),
            "Space tap still played: {:?}",
            rec.sent()
        );
        // Focus the volume slider: arrows seek, they do not step volume.
        rt.state.position = 50.0;
        let volume = rt.state.volume;
        rt.update(|_s, tx| tx.focus("volume-bar", false));
        rt.frame(0.0);
        rt.key(rune::KeyEvent::from(rune::Key::Right));
        rt.frame(0.0);
        assert_eq!(rt.state.position, 60.0, "→ seeks 10 s past the focused slider");
        assert_eq!(rt.state.volume, volume, "slider did not take the arrow");
        // Tab with the slider focused toggles chat (no focus cycle).
        rt.key(rune::KeyEvent::from(rune::Key::Tab));
        rt.frame(0.0);
        assert!(rt.state.chat_open, "Tab toggled chat past the focused slider");
        // Typing in the chat field blocks playback keys: Space types,
        // arrows move the caret (no seek).
        tap(&mut rt, "chat-input");
        rt.key(rune::KeyEvent::from(rune::Key::Text("x".to_owned())));
        rt.frame(0.0);
        rt.key(space());
        rt.frame(0.0);
        assert!(!rt.state.space.down(), "Space in a field starts no gesture");
        assert!(
            rt.state.chat_draft.text.contains('x'),
            "field kept the typing: {:?}",
            rt.state.chat_draft.text
        );
        rt.key(rune::KeyEvent::from(rune::Key::Right));
        rt.frame(0.0);
        assert_eq!(rt.state.position, 60.0, "arrows in a field do not seek");
    }

    /// Dart `DoubleClickListener` (frame.dart:228-248): two primary
    /// presses on the picture <400 ms/<24 pt apart toggle fullscreen;
    /// one press does nothing; presses in the bars do not count.
    #[test]
    fn radial_right_uses_opening_then_fixed_skip_and_disables_missing_next() {
        let mut rt = session_runtime();
        rt.state.duration = 1400.;
        rt.state.chapters = vec![
            mpv_session::Chapter { title: "OP".into(), time: 0. },
            mpv_session::Chapter { title: "Main".into(), time: 120. },
            mpv_session::Chapter { title: "ED".into(), time: 1250. },
        ];
        let (x, y) = rt.find("video-area").unwrap();
        for (position, expected) in [(60., 120.), (220., 310.), (1260., 1260.)] {
            rt.state.position = position;
            rt.secondary_down(x, y);
            rt.pointer_move(x + 80., y);
            rt.frame(0.);
            assert!(rt.find("player-radial").is_some());
            rt.secondary_up(x + 80., y);
            rt.frame(0.);
            assert_eq!(rt.state.position, expected);
        }
    }

    #[test]
    fn radial_hold_flick_cancel_and_blank() {
        use starsync_core::Presence;
        let mut rt = online_runtime(&RecordingLink::default());
        let (x, y) = rt.find("video-area").unwrap();
        let me = |rt: &Runtime<State>| rt.state.sync.as_ref().unwrap().coord.own_presence();
        rt.secondary_down(x, y);
        frames(&mut rt, 3);
        assert!(rt.find("player-radial").is_none());
        rt.secondary_up(x, y);
        frames(&mut rt, 12);
        assert!(rt.find("player-radial").is_none());
        rt.secondary_down(x, y);
        frames(&mut rt, 12);
        assert!(rt.find("player-radial").is_some());
        rt.pointer_move(x, y - 80.);
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.secondary_up(x, y - 80.);
        frames(&mut rt, 2);
        assert!(rt.find("player-radial").is_none());
        assert_eq!(me(&rt), Presence::In);
        for (dx, dy, expected) in [
            (-80., 0., Presence::In), (0., 15., Presence::In),
            (0., -80., Presence::Brb), (0., -80., Presence::In),
            (0., 80., Presence::Out), (0., -80., Presence::Out), (0., 80., Presence::In),
        ] {
            rt.secondary_down(x, y);
            rt.pointer_move(x + dx, y + dy);
            rt.frame(0.);
            rt.secondary_up(x + dx, y + dy);
            rt.frame(0.);
            assert_eq!(me(&rt), expected);
        }
    }

    /// Windowed player: LMB drag anywhere on the picture past the 8 pt
    /// slop starts a native window move, while a stationary click still
    /// reaches the double-click fullscreen toggle.
    #[test]
    fn video_lmb_drag_starts_window_move_past_slop() {
        let mut rt = online_runtime(&RecordingLink::default());
        let ([x, y, w, h], _) = rt.presented("video-area").expect("video area presented");
        let (cx, cy) = (x + w * 0.5, y + h * 0.5);
        rt.pointer_move(cx, cy);
        rt.pointer_down(cx, cy);
        rt.frame(0.0);
        assert_eq!(rt.take_titlebar_action(), None, "press alone does not move the window");
        rt.pointer_move(cx + 4.0, cy);
        rt.frame(0.0);
        assert_eq!(rt.take_titlebar_action(), None, "below the drag slop");
        rt.pointer_move(cx + 12.0, cy);
        rt.frame(0.0);
        assert_eq!(
            rt.take_titlebar_action(),
            Some(rune::TitlebarAction::Drag),
            "LMB drag past slop moves the window"
        );
        rt.pointer_up(cx + 12.0, cy);
        rt.frame(0.0);
    }

    /// The window-move drag respects its setting, never fires for
    /// touch, and never starts from the control bars.
    #[test]
    fn video_drag_window_respects_option_touch_and_bars() {
        let mut rt = online_runtime(&RecordingLink::default());
        let ([x, y, w, h], _) = rt.presented("video-area").expect("video area presented");
        let (cx, cy) = (x + w * 0.5, y + h * 0.5);
        // Option off: no window move.
        rt.update(|s, _| s.settings.drag_video_moves_window = false);
        frames(&mut rt, 3);
        rt.pointer_move(cx, cy);
        rt.pointer_down(cx, cy);
        rt.frame(0.0);
        rt.pointer_move(cx + 12.0, cy);
        rt.frame(0.0);
        assert_eq!(rt.take_titlebar_action(), None, "option off: no window move");
        rt.pointer_up(cx + 12.0, cy);
        rt.frame(0.0);
        // Touch drag never moves the window.
        rt.update(|s, _| s.settings.drag_video_moves_window = true);
        frames(&mut rt, 3);
        rt.touch(1, rune::TouchPhase::Started, cx, cy, 0.0);
        rt.frame(0.0);
        rt.touch(1, rune::TouchPhase::Moved, cx + 12.0, cy, 0.0);
        rt.frame(0.0);
        assert_eq!(rt.take_titlebar_action(), None, "touch drag: no window move");
        rt.touch(1, rune::TouchPhase::Ended, cx + 12.0, cy, 0.0);
        rt.frame(0.0);
        // Drag starting on the top bar does not move the window.
        let ty = y + 10.0;
        rt.pointer_move(cx, ty);
        rt.pointer_down(cx, ty);
        rt.frame(0.0);
        rt.pointer_move(cx + 12.0, ty);
        rt.frame(0.0);
        assert_eq!(rt.take_titlebar_action(), None, "drag from top bar: no window move");
        rt.pointer_up(cx + 12.0, ty);
        rt.frame(0.0);
    }

    #[test]
    fn double_click_video_toggles_fullscreen() {
        let mut rt = online_runtime(&RecordingLink::default());
        let ([x, y, w, h], _) = rt.presented("video-area").expect("video area presented");
        let press_at = |rt: &mut Runtime<State>, px: f32, py: f32| {
            rt.pointer_down(px, py);
            rt.pointer_up(px, py);
            rt.frame(0.0);
        };
        press_at(&mut rt, x + w * 0.5, y + h * 0.5);
        assert!(!rt.state.fullscreen, "single press on the picture does nothing");
        press_at(&mut rt, x + w * 0.5 + 4.0, y + h * 0.5);
        assert!(rt.state.fullscreen, "double press toggles fullscreen");
        // Let the 360 ms body fade-through settle before measuring.
        frames(&mut rt, 30);
        // Dart AppShell hides the strip in fullscreen: the player body
        // fills the window from y=0.
        assert!(rt.find("party-strip").is_none(), "strip hidden in fullscreen");
        let ([sx, sy, sw, sh], _) = rt.presented("shell").expect("shell presented");
        let ([vx, vy, vw, vh], _) = rt.presented("video-area").expect("video area presented");
        assert_eq!((sx, sy, sw, sh), (0.0, 0.0, 960.0, 600.0), "runtime window");
        // The 360 ms scale transition leaves a sub-pixel tail after 30
        // frames; allow 0.5 pt.
        assert!(
            vx.abs() < 0.5 && vy.abs() < 0.5 && (vw - sw).abs() < 0.5 && (vh - sh).abs() < 0.5,
            "video area fills the window: {:?} vs {:?}",
            (vx, vy, vw, vh),
            (sx, sy, sw, sh)
        );
        // Double press again (fresh timing now the last tap aged out).
        press_at(&mut rt, x + w * 0.5, y + h * 0.5);
        press_at(&mut rt, x + w * 0.5, y + h * 0.5);
        assert!(!rt.state.fullscreen, "another double press leaves fullscreen");
        frames(&mut rt, 30);
        assert!(rt.find("party-strip").is_some(), "strip returns after fullscreen");
        // In the bottom bar band a double press is the bars', not the
        // picture's (the seek drag runs instead; no fullscreen).
        press_at(&mut rt, x + w * 0.5, y + h - 10.0);
        press_at(&mut rt, x + w * 0.5, y + h - 10.0);
        assert!(!rt.state.fullscreen, "double press in the bottom bar does not toggle");
    }

    /// Dart `VolumeWheel` over the video (session_player.dart:514):
    /// a wheel notch steps volume ±5; small deltas accumulate.
    #[test]
    fn wheel_over_video_steps_volume() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.state.volume = 80.0;
        let ([x, y, w, _h], _) = rt.presented("video-area").expect("video area presented");
        let (cx, cy) = (x + 60.0, y + 140.0);
        let _ = w;
        let wheel = |rt: &mut Runtime<State>, dy: f32| {
            rt.wheel_event(rune::WheelEvent::new(0.0, dy).at(cx, cy));
        };
        wheel(&mut rt, 100.0);
        rt.frame(0.0);
        assert_eq!(rt.state.volume, 85.0, "wheel up (Rune dy>0) steps volume up 5");
        assert!(rt.state.volume_flash_at.is_some(), "a volume step flashes the readout");
        assert!(rt.find("volume-readout").is_some(), "readout pill mounted");
        wheel(&mut rt, -100.0);
        rt.frame(0.0);
        assert_eq!(rt.state.volume, 80.0, "wheel down notch steps volume down 5");
        wheel(&mut rt, 25.0);
        rt.frame(0.0);
        assert_eq!(rt.state.volume, 80.0, "sub-notch delta accumulates");
        wheel(&mut rt, 25.0);
        rt.frame(0.0);
        assert_eq!(rt.state.volume, 85.0, "accumulated 50pt reaches the notch: one step");
        for _ in 0..13 {
            rt.frame(0.1);
        }
        assert!(rt.state.volume_flash_at.is_none(), "readout expires after its 1s hold");
        assert!(rt.find("volume-readout").is_none(), "readout unmounted");
        // Dart VolumeWheel wraps the controls too: wheel over the
        // timeline and over the volume bar steps the volume.
        let (sx, sy) = rt.find("seek-bar").expect("seek bar mounted");
        rt.wheel_event(rune::WheelEvent::new(0.0, 100.0).at(sx, sy));
        rt.frame(0.0);
        assert_eq!(rt.state.volume, 90.0, "wheel over the timeline steps volume up");
        let (wx, wy) = rt.find("volume-bar").expect("volume bar mounted");
        rt.wheel_event(rune::WheelEvent::new(0.0, -100.0).at(wx, wy));
        rt.frame(0.0);
        assert_eq!(rt.state.volume, 85.0, "wheel over the volume bar steps volume down");
    }

    #[test]
    fn minimal_clock_and_chapter_presses_do_not_start_scrubs() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let duration = rt.state.effective_duration();
        assert!(duration > 0.);
        rt.state.chapters = vec![mpv_session::Chapter { title: "OP".into(), time: duration / 2. }];
        let ([x, y, w, h], _) = rt.presented("seek-bar").unwrap();
        let before = rt.state.settings.time_remaining;
        rec.clear_sent();
        rt.pointer_down(x + w - 5., y + h / 2.);
        rt.pointer_move(x + w - 25., y + h / 2.);
        rt.pointer_up(x + w - 25., y + h / 2.);
        frames(&mut rt, 4);
        assert_eq!(rt.state.settings.time_remaining, !before);
        let seeks = || rec.sent().into_iter().filter_map(|m| match m {
            starsync_core::ClientMsg::Seek(s) => Some(s.position),
            _ => None,
        }).collect::<Vec<_>>();
        std::thread::sleep(std::time::Duration::from_millis(350));
        rt.frame(0.0);
        assert!(seeks().is_empty());
        rt.pointer_down(x + w / 2. + 4., y + 3.);
        rt.pointer_up(x + w / 2. + 4., y + 3.);
        frames(&mut rt, 4);
        std::thread::sleep(std::time::Duration::from_millis(350));
        rt.frame(0.0);
        assert_eq!(seeks(), vec![duration / 2.]);
    }

    /// Dart timeline.dart:351-357: the hover tip follows the pointer
    /// over the band and clears on exit (it stuck because our hover
    /// only updated on moves inside the band).
    #[test]
    fn seek_hover_tip_clears_when_pointer_leaves() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.state.duration = 1200.0;
        rt.state.position = 100.0;
        let ([x, y, w, h], _) = rt.presented("seek-bar").expect("seek bar presented");
        rt.pointer_move(x + w * 0.5, y + h * 0.5);
        rt.frame(0.0);
        assert!(rt.state.timeline_hover.is_some(), "hover over the band");
        assert!(rt.find("minimal-hover-tip").is_some(), "tip up over the band");
        // Leave the band upward, over the picture.
        rt.pointer_move(x + w * 0.5, y - 60.0);
        rt.frame(0.0);
        rt.frame(0.0);
        assert_eq!(rt.state.timeline_hover, None, "hover cleared on exit");
        assert!(rt.find("minimal-hover-tip").is_none(), "tip gone after exit");
    }

    fn status_runtime(rec: &RecordingLink) -> Runtime<State> {
        // The recording fixture's welcome predates the real poll clock.
        let now = sync::now_ms();
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::Pong(
            starsync_core::PongMessage { client_ms: now, server_ms: now },
        )));
        let mut rt = online_runtime(rec);
        rt.state.no_player = true;
        rt
    }

    #[test]
    fn player_status_retry_cancel_and_reload() {
        use sync::link::LinkEvent;
        let rec = RecordingLink::default();
        let mut rt = status_runtime(&rec);
        rt.state.page_request.fault = Some("Expired URL".into());
        rt.update(|_, _| {});
        frames(&mut rt, 2);
        tap(&mut rt, "player-status-reload");
        frames(&mut rt, 2);
        assert!(rt.state.page_request.fault.is_none());
        rec.push(LinkEvent::Refused { code: "version".into(), message: "Incompatible".into() });
        frames(&mut rt, 3);
        tap(&mut rt, "player-status-retry");
        assert!(rt.state.sync.as_ref().unwrap().conn.state().retrying());
        tap(&mut rt, "player-status-cancel");
        assert!(rt.state.sync.is_none());
        assert!(!rt.state.player_open());
    }

    #[test]
    fn player_status_self_brb_and_afk_are_tappable() {
        use starsync_core::{ClientMsg, Presence, ServerMsg};
        for presence in ["brb", "afk"] {
            let rec = RecordingLink::default();
            let mut rt = status_runtime(&rec);
            let mut room = rt.state.sync.as_ref().unwrap().coord.last_state().unwrap().clone();
            room.members[0].presence = presence.into();
            room.hold.as_mut().unwrap().brb.push("m1".into());
            rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(room)));
            frames(&mut rt, 3);
            tap(&mut rt, "player-status-pill");
            assert!(rec.sent().iter().any(|m| matches!(m, ClientMsg::Presence(p) if p.state == Presence::In)));
        }
    }

    /// Long URL-shaped strings (relay error, chapter title, toast
    /// label) stay inside their Dart bounds instead of overflowing
    /// the window at the bottom edge: tip ≤360 (timeline.dart:414),
    /// status pill ≤560 text (player_status.dart:198), toast label
    /// elides inside its pill (toasts.dart:299).
    #[test]
    fn long_url_texts_stay_bounded() {
        let long_url = "http://192.168.1.50:8080/r/default/abcdef0123456789token/%E5%90%8D%E5%89%8D%E3%81%AF%E3%83%86%E3%82%B9%E3%83%88%E3%81%A7%E3%81%99/segment-000123-deadbeefcafe.ts".to_owned();
        let mut rt = online_runtime(&RecordingLink::default());
        rt.state.duration = 1200.0;
        rt.state.position = 100.0;
        rt.state.chapters = vec![mpv_session::Chapter {
            title: long_url.clone(),
            time: 90.0,
        }];
        rt.state.timeline_hover = Some(0.5);
        rt.state.error = Some(long_url.clone());
        rt.update(|s, _tx| {
            s.toasts.show_text(long_url.clone(), 0.0);
        });
        rt.frame(0.0);
        rt.frame(0.0);
        // Let the toast's slide-in entrance settle (it starts 24 pt
        // left of its slot, like Dart's).
        frames(&mut rt, 30);
        let (tip, _) = rt.presented("minimal-hover-tip").expect("hover tip presented");
        assert!(tip[2] <= 360.0, "tip capped at Dart's 360: w={}", tip[2]);
        assert!(tip[0] >= 0.0 && tip[0] + tip[2] <= 960.0, "tip inside the window: {tip:?}");
        let (pill, _) = rt.presented("player-status-pill").expect("status pill presented");
        assert!(pill[0] >= 0.0 && pill[0] + pill[2] <= 960.0, "status pill inside the window: {pill:?}");
        assert!(pill[2] <= 600.0, "status pill near Dart's 560 cap + padding: w={}", pill[2]);
        let seq = rt.state.toasts.seq();
        let (toast, _) = rt
            .presented(&format!("toast-{seq}"))
            .expect("toast presented");
        assert!(toast[0] >= 0.0 && toast[0] + toast[2] <= 960.0, "toast inside the window: {toast:?}");
        assert!(toast[2] <= 380.0, "toast card bounded by its 380 max width: w={}", toast[2]);
    }

    /// The toast column stacks (new toasts push older ones up, the
    /// stack capped at Dart's six), newest at the bottom, and every card
    /// still expires on its own clock (PartyToasts/ToastColumn).
    #[test]
    fn toast_cards_stack_cap_at_six_and_expire() {
        let mut rt = session_runtime();
        frames(&mut rt, 2);
        let mut seqs = Vec::new();
        rt.update(|s, tx| {
            let now = tx.clock();
            for i in 0..8 {
                seqs.push(s.toasts.show_text(format!("toast number {i}"), now));
            }
        });
        frames(&mut rt, 30);
        assert!(rt.find("toasts").is_some(), "the toast column mounts");
        for (i, seq) in seqs.iter().enumerate() {
            if i < 2 {
                assert!(rt.find(&format!("toast-{seq}")).is_none(), "toast {i} is beyond the six-card cap");
            } else {
                assert!(rt.find(&format!("toast-{seq}")).is_some(), "toast {i} is on screen");
                assert!(rt.find(&format!("toast-card-{seq}")).is_some(), "toast {i} renders its card");
            }
        }
        // Oldest shown card on top, newest at the bottom.
        let top = rt.presented(&format!("toast-{}", seqs[2])).expect("third toast presented").0[1];
        let bottom = rt.presented(&format!("toast-{}", seqs[7])).expect("newest presented").0[1];
        assert!(top < bottom, "stack order top {top} < bottom {bottom}");
        // Expiry: 1.8 s plain-toast life plus the exit transition.
        frames(&mut rt, 150);
        assert!(rt.state.toasts.current().is_none(), "the stack emptied");
        assert!(rt.find(&format!("toast-{}", seqs[7])).is_none(), "the newest card unmounted");
        assert!(rt.find("toasts").is_none(), "the column unmounts with no toasts");
    }

    /// Over the full player the column sits above the bottom control
    /// bar while the transport shows and drops to the 16 pt inset
    /// when it hides (app_shell.dart `_toasts`).
    #[test]
    fn toast_column_lifts_above_controls_and_drops_back() {
        let mut rt = session_runtime();
        rt.state.paused = false;
        frames(&mut rt, 2);
        assert!(rt.state.transport_visible, "chrome up at rest");
        rt.update(|s, tx| {
            let now = tx.clock();
            s.toasts.show_notice("lift me", None, String::new(), false, String::new(), 30.0, now);
        });
        let seq = rt.state.toasts.seq();
        let bar = rt.state.controls_height();
        // Shown: still inside the 3 s wake window after this move.
        rt.pointer_move(480.0, 300.0);
        rt.frame(0.0);
        frames(&mut rt, 30);
        assert!(rt.state.transport_visible, "chrome still up");
        let (rect, _) = rt.presented(&format!("toast-{seq}")).expect("toast presented");
        let shown_bottom = rect[1] + rect[3];
        assert!(
            (shown_bottom - (600.0 - bar - 16.0)).abs() <= 2.0,
            "lifted above the bar: bottom {shown_bottom}, bar {bar}"
        );
        // Hidden: 3.5 s of still pointer while playing.
        for _ in 0..35 {
            rt.frame(0.1);
        }
        assert!(!rt.state.transport_visible, "chrome auto-hid");
        let (rect, _) = rt.presented(&format!("toast-{seq}")).expect("toast still presented");
        let dropped_bottom = rect[1] + rect[3];
        assert!(
            (dropped_bottom - (600.0 - 16.0)).abs() <= 2.0,
            "dropped to the inset: bottom {dropped_bottom}"
        );
        assert!(shown_bottom < dropped_bottom - bar + 2.0, "the lift clears the bar");
    }

    /// An actor toast splits into the sender's avatar + bold name
    /// over the rest (shellToastFor): a chat toast shows no kind
    /// icon, a join shows one, and clicking the chat card opens the
    /// chat panel and takes the toast down.
    #[test]
    fn actor_toast_splits_sender_and_chat_click_opens_chat() {
        use state::notify::NoticeEvent;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.state.audio_flag = false;
        rt.state.toasts.clear();
        let chat = NoticeEvent::Chat(starsync_core::ChatNotice {
            text: "hello room".to_owned(),
            from: "Bob".to_owned(),
            from_id: "m2".to_owned(),
            ..Default::default()
        });
        rt.update(|s, tx| {
            s.handle_notice(&chat, tx.clock());
        });
        frames(&mut rt, 30);
        let seq = rt.state.toasts.seq();
        assert!(rt.find(&format!("toast-person-{seq}")).is_some(), "sender avatar mounts");
        assert!(rt.find(&format!("toast-name-{seq}")).is_some(), "sender name line mounts");
        assert!(rt.find(&format!("toast-kind-{seq}")).is_none(), "chat toasts carry no kind icon");
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(texts.iter().any(|t| t == "Bob"), "name shown on its own line: {texts:?}");
        assert!(texts.iter().any(|t| t == "hello room"), "body split from the sender: {texts:?}");
        assert!(
            !texts.iter().any(|t| t == "Bob: hello room"),
            "the whole notice is not one line any more: {texts:?}"
        );
        // Resting on the sender's avatar shows their hover card
        // (PersonHover over the avatar, toasts.dart:195-208).
        let (x, y) = rt.find(&format!("toast-person-{seq}")).expect("sender avatar");
        rt.pointer_move(x, y);
        rt.frame(0.0);
        assert!(rt.state.hover_card.is_some(), "avatar hover tracked");
        frames(&mut rt, 35);
        assert!(rt.find("person-card-hover").is_some(), "resting shows the sender's card");
        rt.pointer_move(5.0, 500.0);
        frames(&mut rt, 20);

        tap(&mut rt, &format!("toast-open-chat-{seq}"));
        assert!(rt.state.chat_open, "clicking a chat toast opens the chat");
        assert!(rt.state.toasts.current().is_none(), "the clicked toast comes down");

        // A join: same sender split plus the login kind icon, body
        // reduced to the rest.
        rt.state.toasts.clear();
        rt.update(|s, tx| {
            let now = tx.clock();
            s.toasts.show_notice(
                "Bob joined",
                Some("Bob".to_owned()),
                "m2".to_owned(),
                false,
                String::new(),
                5.0,
                now,
            );
        });
        frames(&mut rt, 30);
        let seq = rt.state.toasts.seq();
        assert!(rt.find(&format!("toast-person-{seq}")).is_some(), "join sender avatar");
        assert!(rt.find(&format!("toast-kind-{seq}")).is_some(), "join kind icon");
        // The join card is click-through, but its sender overlay
        // still tracks hover (Dart's PersonHover over IgnorePointer),
        // sitting in the card's avatar slot (inset 10,10).
        let (card, _) = rt.presented(&format!("toast-card-{seq}")).expect("join card presented");
        let (person, _) = rt.presented(&format!("toast-person-{seq}")).expect("sender overlay presented");
        assert!(
            (person[0] - card[0] - 10.0).abs() <= 2.0 && (person[1] - card[1] - 10.0).abs() <= 2.0,
            "overlay in the avatar slot: card {card:?} person {person:?}"
        );
        assert!((person[2] - 38.0).abs() <= 2.0 && (person[3] - 38.0).abs() <= 2.0, "38px avatar: {person:?}");
        let (x, y) = rt.find(&format!("toast-person-{seq}")).expect("join sender avatar");
        rt.pointer_move(x, y);
        rt.frame(0.0);
        assert!(rt.state.hover_card.is_some(), "click-through card's avatar still hovers");
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(texts.iter().any(|t| t == "joined"), "join body is the rest: {texts:?}");
    }

    /// A queue-add toast carries its item's thumb at the right of
    /// the card (ToastCard's trailing _Thumb) under the playlist
    /// kind icon.
    #[test]
    fn queue_add_toast_shows_thumb_at_right() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let cache = rune::ImageCache::new(std::sync::Arc::new(|| {}));
        let img = cache.load_scaled(solid_png(64, 36, [60, 170, 90, 255]), 68.0, 1.0);
        img.wait().expect("thumb decodes");
        rt.update(|s, tx| {
            s.art_images.insert("qthumb9".to_owned(), img.clone());
            s.note_image_shown(&img);
            let now = tx.clock();
            s.toasts.show_notice(
                "Bob added The Absolutely Incredibly Long Episode Title Of The Christmas Special To Up next",
                Some("Bob".to_owned()),
                "m2".to_owned(),
                false,
                "qthumb9".to_owned(),
                5.0,
                now,
            );
        });
        frames(&mut rt, 30);
        let seq = rt.state.toasts.seq();
        assert!(rt.find(&format!("toast-kind-{seq}")).is_some(), "added shows the playlist icon");
        let (card, _) = rt.presented(&format!("toast-card-{seq}")).expect("card presented");
        let (thumb, _) = rt.presented(&format!("toast-thumb-{seq}")).expect("thumb presented");
        assert!((thumb[2] - 68.0).abs() <= 2.0 && (thumb[3] - 38.0).abs() <= 2.0, "68x38 thumb: {thumb:?}");
        assert!(
            thumb[0] > card[0] + card[2] * 0.5 && thumb[0] + thumb[2] <= card[0] + card[2] - 10.0,
            "thumb rides at the card's right edge: card {card:?} thumb {thumb:?}"
        );
        assert!(
            card[2] <= 380.5,
            "long title keeps the card within its max width: card {card:?}"
        );
    }

    /// A screenshot's toast shows its picture and a click runs its
    /// action: the same frame reopens in the area selection
    /// (ToastCard picture + crop, `_editShot`).
    #[test]
    fn screenshot_toast_picture_click_reopens_the_frame() {
        use state::screenshots::{FrameData, Shot};
        let mut rt = session_runtime();
        frames(&mut rt, 2);
        let shot = Shot {
            clean: FrameData { width: 4, height: 2, rgba: vec![200u8; 4 * 2 * 4].into() },
            subs: None,
            name: "x".to_owned(),
        };
        rt.state.show_screenshot_toast(
            "Saved and copied",
            rt.state.ui_clock,
            1.0,
            solid_png(64, 48, [255, 0, 0, 255]),
            shot,
        );
        let seq = rt.state.toasts.seq();
        rt.frame(0.0);
        frames(&mut rt, 30);
        assert!(rt.find(&format!("toast-picture-{seq}")).is_some(), "the toast shows its picture");
        assert!(rt.state.shot.is_none(), "no overlay before the click");
        tap(&mut rt, &format!("toast-tap-{seq}"));
        assert!(rt.state.shot.is_some(), "clicking reopens the frame to edit");
        assert!(rt.find("shot-area").is_some(), "the area selection is up");
        assert!(rt.state.toasts.current().is_none(), "the clicked toast comes down");
    }

    /// A toast with no action of its own lets pointer events
    /// through (Flutter's IgnorePointer card): moving over the card
    /// still reaches the video frame, whose wake clock brings the
    /// chrome back — the same wake a move over the bare picture
    /// gives (control first, card second).
    #[test]
    fn non_action_toast_lets_pointer_through_to_the_picture() {
        let mut rt = session_runtime();
        rt.state.paused = false;
        frames(&mut rt, 2);
        rt.update(|s, tx| {
            let now = tx.clock();
            s.toasts.show_notice("plain", None, String::new(), false, String::new(), 30.0, now);
        });
        let seq = rt.state.toasts.seq();
        let hide_chrome = |rt: &mut Runtime<State>| {
            rt.pointer_move(480.0, 300.0);
            rt.frame(0.0);
            for _ in 0..35 {
                rt.frame(0.1);
            }
            assert!(!rt.state.transport_visible, "chrome auto-hid");
        };
        // Control: a move over the bare picture wakes the chrome.
        hide_chrome(&mut rt);
        rt.pointer_move(480.0, 300.0);
        rt.frame(0.0);
        assert!(rt.state.transport_visible, "control: picture move wakes the chrome");
        // The same move over the card (which dropped to the inset
        // over the picture alone) wakes it too.
        hide_chrome(&mut rt);
        let (x, y) = rt.find(&format!("toast-card-{seq}")).expect("card mounted");
        rt.pointer_move(x, y);
        rt.frame(0.0);
        assert!(rt.state.transport_visible, "the move reached the picture through the card");
    }

    /// FPS evidence (windowed findings addendum #2): declarative
    /// transitions and scroll glides are engine-driven — `frame()`
    /// keeps reporting animating with no further input, so the host
    /// ticks them at vsync without poll wakes. What poll pacing DID
    /// quantize was poll-driven state (position sampling, the Space
    /// hold tick); those now run at vsync pace while active.
    #[test]
    fn transitions_and_glides_self_drive_frames() {
        // Tab switch: the body fade-through (360 ms) is declarative.
        let mut rt = library_runtime(fake_library());
        frames(&mut rt, 10);
        tap(&mut rt, "tab-settings");
        let mut animating_frames = 0;
        for _ in 0..40 {
            if rt.frame(1.0 / 60.0) {
                animating_frames += 1;
            }
        }
        assert!(
            animating_frames > 3,
            "declarative transition self-drives frames: {animating_frames}/40 animating"
        );
        // Wheel glide in the library scroll (engine-driven glide).
        tap(&mut rt, "tab-library");
        frames(&mut rt, 10);
        rt.wheel(200.0, 300.0, -300.0);
        let mut glide_frames = 0;
        let mut last_off = 0.0f64;
        for _ in 0..40 {
            if rt.frame(1.0 / 60.0) {
                glide_frames += 1;
            }
            let (_, off_y) = rt.scroll_offset_f64("library-rows").unwrap_or((0.0, 0.0));
            last_off = off_y;
        }
        assert!(glide_frames > 3, "scroll glide self-drives frames: {glide_frames}/40");
        assert!(last_off > 0.0, "glide moved the offset: {last_off}");
    }

    #[test]
    fn cold_local_meter_unblocks_on_video_error_or_audio_only_deadline() {
        let deadline = 10.25;
        assert_eq!(local_meter_wait(deadline, 10., false, false), Some(Duration::from_millis(250)));
        assert_eq!(local_meter_wait(deadline, 10.1, true, false), None);
        assert_eq!(local_meter_wait(deadline, 10.1, false, true), None);
        assert_eq!(local_meter_wait(deadline, 10.25, false, false), None);
    }

    #[test]
    fn hidden_progress_only_moves_at_pixel_boundaries() {
        assert!(!progress_pixel_changed(10.0, 10.25, 3600.0, 1920));
        assert!(progress_pixel_changed(10.0, 12.0, 3600.0, 1920));
        assert!(progress_pixel_changed(12.0, 10.0, 3600.0, 1920));
        assert!(!progress_pixel_changed(0.0, 1.0, 0.0, 1920));
    }

    #[test]
    fn hidden_live_band_does_not_schedule_position_frames() {
        let mut rt = live_runtime(&RecordingLink::default(), 150., 42172.);
        for skin in [starsync_core::settings_schema::ControlsSkin::Minimal,
            starsync_core::settings_schema::ControlsSkin::Standard] {
            rt.update(|s, _| {
                s.settings.controls_skin = skin;
                s.settings.progress_line = true;
                s.transport_visible = false;
                assert_eq!(position_ui(s), (false, false));
                s.transport_visible = true;
                assert!(position_ui(s).0);
                s.transport_visible = false;
                s.player_mode_field = state::PlayerMode::Mini;
                assert!(position_ui(s).0);
                s.player_mode_field = state::PlayerMode::Full;
            });
        }
    }

    #[test]
    fn playing_position_sampling_reports_each_move() {
        let mut s = State::default();
        assert!(s.note_position_sample(Some(10.0), Some(100.0)), "first sample lands");
        assert!(!s.note_position_sample(Some(10.0), Some(100.0)), "unchanged sample: no repaint");
        assert!(s.note_position_sample(Some(10.5), None), "playing move reports");
        assert_eq!(s.position, 10.5);
        assert!(!s.note_position_sample(None, Some(100.0)), "duration steady");
    }

    #[test]
    fn space_hold_wakes_at_vsync_pace() {
        let mut rt = online_runtime_brb(&RecordingLink::default(), false);
        let space = rune::KeyEvent::from(rune::Key::Text(" ".to_owned()));
        rt.key(space);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.space.down(), "gesture is down");
        let now = rt.state.ui_clock;
        let deadline = rt.wake_deadline().expect("hold arms a wake");
        assert!(
            deadline - now <= 0.02,
            "hold wake at vsync pace (was 50 ms): deadline-now={:.3}s",
            deadline - now
        );
        // Idle (paused, nothing held) must not busy-loop at vsync:
        // a fresh settled runtime's poll commits nothing over 2 s of
        // frames (the engine's animating flag may stay set in the
        // harness for an unsettled layout track — pin behavior, not
        // poll cadence; commits are the poll-driven signal).
        let mut rt = online_runtime_brb(&RecordingLink::default(), false);
        frames(&mut rt, 30);
        let commits = rt.stats.commits;
        for _ in 0..120 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            rt.stats.commits - commits <= 1,
            "settled idle runtime commits ~nothing (delta {})",
            rt.stats.commits - commits
        );
    }

    /// Manual frame-cost probe (ignored; runebooru `profile_harness`
    /// pattern): wall time of headless frames on the session screen,
    /// debug vs release. Run:
    /// `scripts/cargo.sh test --release -p starsync -- --ignored frame_time_probe --nocapture`
    #[test]
    #[ignore]
    fn frame_time_probe() {
        let mut rt = online_runtime(&RecordingLink::default());
        frames(&mut rt, 10);
        let start = std::time::Instant::now();
        let n = 120;
        for _ in 0..n {
            rt.frame(1.0 / 60.0);
        }
        let per = start.elapsed().as_secs_f64() * 1000.0 / f64::from(n);
        eprintln!("frame_time_probe: {per:.2} ms/frame (headless, debug_assertions={})", cfg!(debug_assertions));
    }

    /// Centering victim #3 (rect-measured): every Minimal capsule
    /// child shares one centre line (the per-container items_center
    /// rule), and the mini time label centres on its play button.
    /// Layout boxes measure exact; residual ink-vs-line-box offset
    /// at fractional scales is the known tree blind spot.
    #[test]
    fn standard_bar_scrubs_to_the_end_and_clock_switches_independently() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.update(|s, _| {
            s.settings.controls_skin = starsync_core::settings_schema::ControlsSkin::Standard
        });
        frames(&mut rt, 15);
        let ([x, y, w, h], _) = rt.presented("seek-bar").unwrap();
        let ([_, by, _, bh], _) = rt.presented("standard-buttons").unwrap();
        assert!((y + h - by).abs() < 1.0 && (bh - 56.).abs() < 1.0);
        assert!(rt.find("seek-elapsed").is_none() && rt.find("seek-total").is_none());
        let before = rt.state.settings.time_remaining;
        tap(&mut rt, "standard-clock");
        assert_eq!(rt.state.settings.time_remaining, !before);
        rt.pointer_down(x + w * 0.99, y + h / 2.);
        rt.frame(0.);
        assert!(rt.state.scrub_pos.unwrap() > 97.);
        rt.pointer_up(x + w * 0.99, y + h / 2.);
        rt.frame(0.);
        assert!(rt.state.scrub_pos.is_none());
        assert_eq!(rt.state.settings.time_remaining, !before);
        tap(&mut rt, "standard-collapse");
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Mini);
    }

    #[test]
    fn standard_live_offers_go_live_without_vod_clock() {
        let mut rt = live_runtime(&RecordingLink::default(), 150., 42172.);
        rt.update(|s, _| {
            s.settings.controls_skin = starsync_core::settings_schema::ControlsSkin::Standard
        });
        frames(&mut rt, 10);
        for key in [
            "live-time",
            "live-seek-bar",
            "control-go-live",
            "standard-buttons",
        ] {
            assert!(rt.find(key).is_some(), "{key}");
        }
        for key in ["seek-elapsed", "standard-clock", "control-chapter-next"] {
            assert!(rt.find(key).is_none(), "{key}");
        }
    }

    #[test]
    fn standard_compacts_in_small_players_and_keeps_actions_in_bounds() {
        let mut rt = online_runtime_brb_w(&RecordingLink::default(), false, 480., 420.);
        rt.update(|s, _| {
            s.settings.controls_skin = starsync_core::settings_schema::ControlsSkin::Standard;
            s.settings.controls_size = starsync_core::settings_schema::ControlsSize::Large;
        });
        frames(&mut rt, 10);
        assert!(rt.find("volume-bar").is_none());
        let mut right = 0.;
        for key in [
            "play-toggle",
            "volume-icon",
            "standard-clock",
            "control-subtitles",
            "control-audio",
            "control-settings",
            "chat-toggle",
            "fullscreen-toggle",
        ] {
            let ([x, _, w, _], _) = rt.presented(key).unwrap_or_else(|| panic!("{key}"));
            assert!(
                x >= right - 1. && w > 0. && x + w <= 481.,
                "{key} {x} {w} after {right}"
            );
            right = x + w;
        }
    }

    #[test]
    fn standard_auto_hide_honours_progress_setting() {
        let mut rt = session_runtime();
        rt.update(|s, _| {
            s.settings.controls_skin = starsync_core::settings_schema::ControlsSkin::Standard;
            s.paused = false;
        });
        rt.pointer_move(480.0, 300.0);
        rt.frame(0.0);
        for _ in 0..40 {
            rt.frame(0.1);
        }
        assert!(rt.find("standard-buttons").is_none());
        assert!(rt.find("progress-line-standard").is_some());
        rt.update(|s, _| s.settings.progress_line = false);
        rt.frame(0.);
        assert!(rt.find("progress-line-standard").is_none());
    }

    #[test]
    fn minimal_capsule_children_share_centre_line() {
        let cy = |rt: &Runtime<State>, key: &str| {
            let (r, _) = rt.presented(key).unwrap_or_else(|| panic!("{key} presented"));
            r[1] + r[3] / 2.0
        };
        let rt = online_runtime(&RecordingLink::default());
        let play = cy(&rt, "play-toggle");
        for key in ["volume-icon", "volume-bar"] {
            let got = cy(&rt, key);
            assert!((got - play).abs() <= 0.6, "{key} cy {got} vs play-toggle cy {play}");
        }
        // Parity-1 (owner crop): the GLYPH boxes themselves share
        // the centre line — play/volume icons inside their buttons,
        // the volume thumb inside its bar, and the band time labels
        // centred in the 36pt band (the 9b box-centring), all ≤0.5pt.
        for (key, anchor) in [
            ("play-toggle-icon", "play-toggle"),
            ("volume-icon-icon", "volume-icon"),
            ("volume-bar-thumb", "volume-bar"),
            ("seek-elapsed", "seek-bar"),
            ("seek-total", "seek-bar"),
        ] {
            let got = cy(&rt, key);
            let want = cy(&rt, anchor);
            assert!((got - want).abs() <= 0.5, "{key} cy {got} vs {anchor} cy {want}");
        }
        // Every mounted Minimal capsule child shares the play cy.
        for key in [
            "control-subtitles",
            "control-audio",
            "control-settings",
            "chat-toggle",
            "fullscreen-toggle",
            "control-subtitles-icon",
            "control-settings-icon",
        ] {
            if rt.find(key).is_some() {
                let got = cy(&rt, key);
                assert!((got - play).abs() <= 0.5, "{key} cy {got} vs play-toggle cy {play}");
            }
        }
        // A count badge's text centres in the badge (when shown).
        for key in ["control-subtitles-badge", "control-audio-badge", "chat-toggle-badge"] {
            if rt.find(key).is_some() {
                let text_key = format!("{key}-text");
                let got = cy(&rt, &text_key);
                let want = cy(&rt, key);
                assert!((got - want).abs() <= 0.5, "{text_key} cy {got} vs {key} cy {want}");
            }
        }
        // Mini: shrink, then the time label centres on the play button.
        let mut rt = online_runtime(&RecordingLink::default());
        rt.update(|s, _tx| s.collapse_player());
        rt.frame(0.0);
        rt.frame(0.0);
        let play = cy(&rt, "mini-play");
        let time = cy(&rt, "mini-time");
        assert!((time - play).abs() <= 0.6, "mini-time cy {time} vs mini-play cy {play}");
        // The mini play GLYPH centres in its button (the crop defect:
        // mini_button had no .center()).
        let glyph = cy(&rt, "mini-play-icon");
        assert!((glyph - play).abs() <= 0.5, "mini-play-icon cy {glyph} vs mini-play cy {play}");
        let time = cy(&rt, "mini-time");
        assert!((time - play).abs() <= 0.5, "mini-time cy {time} vs mini-play cy {play}");
    }

    /// Strip buttons icon-for-icon vs Dart party_strip.dart: chat is
    /// icon-only (38 pt box, not the old text pill); non-compact
    /// Join/Invite carry their icons (rect widens past the text).
    #[test]
    fn strip_buttons_match_dart_icons() {
        // In-session (chat icon-only at any width).
        let rt = online_runtime(&RecordingLink::default());
        let (r, _) = rt.presented("strip-chat").expect("chat button presented");
        assert!(r[2] <= 44.0, "icon-only chat box, not a text pill: w={}", r[2]);
        assert!(rt.find("strip-leave").is_some(), "Leave text pill stays (friend server)");
        // Non-compact alone branch at 1280: Join a friend + Invite icons.
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        let (join, _) = rt.presented("strip-join").expect("join presented");
        let (invite, _) = rt.presented("strip-invite").expect("invite presented");
        assert!(join[2] > 110.0, "Join a friend carries its login icon: w={}", join[2]);
        assert!(invite[2] > 72.0, "Invite carries its user-plus icon: w={}", invite[2]);
        // Compact (960): text-only, narrower.
        let mut rt = Runtime::new(State::default(), view::view, (960.0, 600.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        let (join, _) = rt.presented("strip-join").expect("join presented");
        let (invite, _) = rt.presented("strip-invite").expect("invite presented");
        assert!(join[2] < 100.0, "compact Join is text-only: w={}", join[2]);
        assert!(invite[2] < 72.0, "compact Invite is text-only: w={}", invite[2]);
    }

    fn solid_png(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
        use image::ImageEncoder as _;
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(px));
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn now_playing_cover_shows_relayed_art_and_queue_thumb() {
        // Owner finding: the Minimal chip showed the generic film
        // placeholder while Flutter shows the media art. Dart:
        // state.media.art hashes -> /i/ bytes -> ArtCover
        // (now_playing_title.dart:123); queue thumbs ride the
        // same cache by hash.
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let png = solid_png(120, 180, [200, 90, 40, 255]);
        // The headless cache normally has a no-op waker. Forward decode
        // notifications to the runtime like the desktop event loop does.
        let (wake, decoded) = std::sync::mpsc::channel();
        rt.update(|s, _tx| {
            s.image_cache = Some(rune::ImageCache::new(std::sync::Arc::new(move || {
                let _ = wake.send(());
            })));
            let img = s
                .image_cache
                .as_ref()
                .expect("image cache")
                .load_scaled(png.clone(), 320.0, 1.0);
            s.art_images.insert("posterhash".to_owned(), img);
            s.art_bytes.insert("posterhash".to_owned(), png);
        });
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 1;
        st.media.as_mut().expect("media").art = Some(serde_json::json!({
            "poster": "posterhash",
            "banner": "bannerhash",
        }));
        let mut qitem = starsync_core::QueueItem::default();
        qitem.id = "qart".to_owned();
        qitem.title = "Queued art".to_owned();
        qitem.thumb = "posterhash".to_owned();
        st.queue = vec![qitem];
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(st)));
        frames(&mut rt, 3);
        let now = rt.state.now_playing().expect("now playing");
        assert_eq!(now.poster_hash, "posterhash");
        assert_eq!(now.banner_hash, "bannerhash");
        assert!(!now.thumbnail);
        // Decode is on the cache worker: wait (bounded) for ready.
        let mut shown = false;
        for _ in 0..100 {
            if decoded.try_recv().is_ok() {
                rt.update(|_, _| {});
            }
            rt.frame(1.0 / 60.0);
            if rt.find("now-playing-cover-img").is_some() {
                shown = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(shown, "cover shows the relayed art image");
        assert!(
            rt.find("now-playing-cover-placeholder").is_some(),
            "placeholder tile stays behind the fading art instead of popping out"
        );
        // Queue thumb rides the same cache.
        rt.update(|s, _tx| s.queue_panel_open = true);
        frames(&mut rt, 3);
        assert!(rt.find("queue-thumb-qart").is_some(), "queue thumb shows the art");
    }

    #[test]
    fn image_landing_poll_is_animated_and_crossfades_swapped_art() {
        use starsync_core::ServerMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.core_mut().enable_motion_needs_cause();
        let cache = rune::ImageCache::new(std::sync::Arc::new(|| {}));
        let old = cache.load_scaled(solid_png(8, 12, [200, 40, 30, 255]), 320.0, 1.0);
        old.wait().expect("old art decodes");
        let old_wrap = leaf_ui::image_fade_key("now-playing-cover-img", &old);
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 1;
        st.media.as_mut().expect("media").art = Some(serde_json::json!({"poster": "oldhash"}));
        rt.update(|s, tx| {
            s.art_images.insert("oldhash".to_owned(), old.clone());
            s.note_image_shown(&old);
            tx.animated();
        });
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        for _ in 0..24 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.find(&old_wrap).is_some(), "old cover layer mounted and settled");

        let new = cache.load_scaled(solid_png(8, 12, [30, 80, 220, 255]), 320.0, 1.0);
        new.wait().expect("new art decodes");
        let new_wrap = leaf_ui::image_fade_key("now-playing-cover-img", &new);
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 1;
        st.media.as_mut().expect("media").art = Some(serde_json::json!({"poster": "newhash"}));
        rt.update(|s, _tx| {
            s.art_images.insert("newhash".to_owned(), new.clone());
            s.note_image_shown(&new);
        });
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        rt.frame(1.0 / 60.0);
        let els = rt.elements();
        let old_layer = els
            .iter()
            .find(|e| e.key.as_deref() == Some(old_wrap.as_str()))
            .expect("landing poll marked the swap commit animated: old art exits instead of popping");
        assert!(old_layer.exiting || old_layer.opacity < 0.99);
        let new_layer = els
            .iter()
            .find(|e| e.key.as_deref() == Some(new_wrap.as_str()))
            .expect("new art layer mounted");
        assert!(new_layer.opacity < 0.99, "new art fades in, opacity {}", new_layer.opacity);
        for _ in 0..24 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.find(&old_wrap).is_none(), "old art leaves after the crossfade");
        let settled = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(new_wrap.as_str()))
            .expect("new art stays");
        assert!(settled.opacity > 0.99, "new art settles opaque: {}", settled.opacity);
    }

    #[test]
    fn queue_thumb_remount_replays_fade() {
        use starsync_core::ServerMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let cache = rune::ImageCache::new(std::sync::Arc::new(|| {}));
        let img = cache.load_scaled(solid_png(16, 9, [60, 170, 90, 255]), 160.0, 1.0);
        img.wait().expect("thumb decodes");
        let wrap_key = leaf_ui::image_fade_key("queue-thumb-img-qart", &img);
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 1;
        let mut qitem = starsync_core::QueueItem::default();
        qitem.id = "qart".to_owned();
        qitem.title = "Queued art".to_owned();
        qitem.thumb = "qthumb".to_owned();
        st.queue = vec![qitem];
        rt.update(|s, tx| {
            s.art_images.insert("qthumb".to_owned(), img.clone());
            s.note_image_shown(&img);
            s.queue_panel_open = true;
            tx.animated();
        });
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        for _ in 0..24 {
            rt.frame(1.0 / 60.0);
        }
        let thumb_layers = |rt: &Runtime<State>| -> Vec<rune::ElementInfo> {
            rt.elements()
                .into_iter()
                .filter(|e| e.key.as_deref() == Some(wrap_key.as_str()))
                .collect()
        };
        // The same head thumb also rides the NEXT chip, so the queue
        // panel's copy is one of several layers sharing the image key.
        let before_close = thumb_layers(&rt);
        assert!(before_close.len() >= 2, "queue panel + NEXT chip thumb layers mounted");
        assert!(
            before_close.iter().all(|e| e.opacity > 0.99),
            "first mount settles"
        );

        rt.update(|s, tx| {
            s.queue_panel_open = false;
            tx.instant();
        });
        rt.frame(1.0 / 60.0);
        let after_close = thumb_layers(&rt);
        assert_eq!(
            after_close.len(),
            before_close.len() - 1,
            "closing the panel unmounts its thumb layer"
        );
        rt.update(|s, _tx| s.queue_panel_open = true);
        rt.frame(1.0 / 60.0);
        let after_open = thumb_layers(&rt);
        assert_eq!(after_open.len(), before_close.len(), "reopening remounts the thumb layer");
        assert!(
            after_open.iter().any(|e| e.opacity < 0.99),
            "a scroll/panel remount replays the image fade: {:?}",
            after_open.iter().map(|e| e.opacity).collect::<Vec<_>>()
        );
    }

    #[test]
    fn image_shown_tracking_marks_fade_dirty_once() {
        let mut state = State::default();
        let cache = rune::ImageCache::new(std::sync::Arc::new(|| {}));
        let img = cache.load_scaled(solid_png(4, 4, [10, 20, 30, 255]), 64.0, 1.0);
        img.wait().expect("image decodes");
        assert!(!state.take_image_fade_dirty());
        state.note_image_shown(&img);
        assert!(state.take_image_fade_dirty(), "landing marks the next poll animated");
        assert!(!state.take_image_fade_dirty(), "the flag is consumed once");
        assert!(state.pending_image_wakes.is_empty(), "ready images need no wake watch");
    }

    #[test]
    fn own_swap_sends_art_when_our_state_lands() {
        // Dart `_maybeSendArt`: pending art goes out only when the
        // state shows OUR swap (mediaId advanced, swapBy == us).
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let png = solid_png(8, 8, [255, 0, 0, 255]);
        let server_png = png.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    server_png.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&server_png);
                let _ = stream.flush();
            }
        });
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.update(|s, _tx| {
            s.art_fetcher = Some(state::avatars::AvatarFetcher::start(std::sync::Arc::new(|| {})));
            s.note_pending_art(state::art::ArtKind::Urls {
                poster: Some(format!("http://127.0.0.1:{port}/poster.png")),
                banner: Some(format!("http://127.0.0.1:{port}/banner.png")),
            });
        });
        rec.clear_sent();
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 1;
        st.media_id = 2;
        st.media.as_mut().unwrap().swap_by = Some("m1".to_owned());
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(st)));
        let mut art: Option<starsync_core::ArtMessage> = None;
        for _ in 0..100 {
            frames(&mut rt, 4);
            if let Some(starsync_core::ClientMsg::Art(msg)) =
                rec.sent().into_iter().find(|m| matches!(m, starsync_core::ClientMsg::Art(_)))
            {
                art = Some(msg);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let art = art.expect("Art sent after our swap landed");
        assert_eq!(art.media_id, 2);
        let poster = state::settings::base64_decode(art.poster.as_deref().unwrap_or_default())
            .expect("poster b64");
        assert_eq!(poster, png, "poster bytes are the fetched art");
        assert!(art.banner.is_some(), "banner slot sent too");
        server.join().unwrap();
        // Guard: someone else's swap sends nothing.
        rt.update(|s, _tx| {
            s.note_pending_art(state::art::ArtKind::Given(vec![1, 2, 3]));
        });
        rec.clear_sent();
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 1;
        st.media_id = 3;
        st.media.as_mut().unwrap().swap_by = Some("m2".to_owned());
        rec.push(sync::link::LinkEvent::Frame(starsync_core::ServerMsg::State(st)));
        frames(&mut rt, 10);
        assert!(
            !rec.sent().iter().any(|m| matches!(m, starsync_core::ClientMsg::Art(_))),
            "no Art for another member's swap"
        );
    }

    #[test]
    fn jellyfin_episode_cover_without_art_shows_placeholder() {
        use starsync_core::{JellyfinRef, ServerMsg};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 2;
        st.media_id = 2;
        st.position = 0.0;
        st.transport = "held".to_owned();
        st.queue.clear();
        st.media = Some(starsync_core::Media {
            name: "Show - S01E01".to_owned(),
            jellyfin: Some(JellyfinRef {
                server_id: "srv1".to_owned(),
                item_id: "ep1".to_owned(),
                title: "Show - S01E01".to_owned(),
                subtitle: Some("Show · S01E01".to_owned()),
                ..JellyfinRef::default()
            }),
            swap_by: Some("m2".to_owned()),
            ..starsync_core::Media::default()
        });
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        frames(&mut rt, 4);
        assert!(rt.find("now-playing-cover-placeholder").is_some(), "top bar cover placeholder");
        assert!(rt.find("now-playing-cover-img").is_none(), "no fallback screenshot in cover shape");
        assert!(rt.find("start-card-cover-placeholder").is_some(), "start card cover placeholder");
    }

    #[test]
    fn jellyfin_queue_swap_sends_series_poster_art() {
        use std::collections::BTreeMap;
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use starsync_core::{ClientMsg, JellyfinRef, QueueHow, QueueItem, ServerMsg};
        let poster_png = solid_png(16, 24, [10, 120, 220, 255]);
        let banner_png = solid_png(32, 18, [220, 120, 10, 255]);
        let still_png = solid_png(16, 9, [255, 0, 0, 255]);
        let paths: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let paths_srv = Arc::clone(&paths);
        let stop_srv = Arc::clone(&stop);
        let poster_srv = poster_png.clone();
        let banner_srv = banner_png.clone();
        let still_srv = still_png.clone();
        let server = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        let _ = reader.read_line(&mut line);
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                                break;
                            }
                        }
                        let target = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                        let path = target.split('?').next().unwrap_or("").to_owned();
                        paths_srv.lock().unwrap().push(path.clone());
                        let (ctype, body): (&str, Vec<u8>) = match path.as_str() {
                            "/Items/ep1" => (
                                "application/json",
                                r#"{"Id":"ep1","Name":"Ep 1","Type":"Episode","SeriesId":"show1","SeriesName":"Show","SeriesPrimaryImageTag":"seriesTag","ImageTags":{"Primary":"stillTag"},"BackdropImageTags":["backdropTag"],"IndexNumber":1,"ParentIndexNumber":1}"#.as_bytes().to_vec(),
                            ),
                            "/Items/show1/Images/Primary" => ("image/png", poster_srv.clone()),
                            "/Items/ep1/Images/Backdrop/0" => ("image/png", banner_srv.clone()),
                            "/Items/ep1/Images/Primary" => ("image/png", still_srv.clone()),
                            _ => ("application/json", b"{}".to_vec()),
                        };
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(2)),
                    Err(_) => break,
                }
            }
        });
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        let service = jellyfin::JellyfinService::new(waker);
        let base_url = format!("http://{addr}");
        rt.update(|s, _tx| {
            s.art_fetcher = Some(state::avatars::AvatarFetcher::start(std::sync::Arc::new(|| {})));
            s.jellyfin_service = Some(service.clone());
            if let Some(store) = &s.jellyfin_accounts {
                store.lock().unwrap().upsert(jellyfin::JellyfinAccount {
                    server_id: "srv1".to_owned(),
                    server_name: "Home Jelly".to_owned(),
                    server_version: "10.11.0".to_owned(),
                    urls: vec![base_url.clone()],
                    user_id: "u1".to_owned(),
                    user_name: "me".to_owned(),
                    user_image_tag: None,
                    token: "T".to_owned(),
                    expired: false,
                });
            }
            s.art_bytes.insert("stillhash".to_owned(), still_png.clone());
        });
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 1;
        for m in &mut st.members {
            if m.id == "m1" {
                m.jf = Some(BTreeMap::from([("srv1".to_owned(), true)]));
            }
        }
        let ref_ = JellyfinRef {
            server_id: "srv1".to_owned(),
            item_id: "ep1".to_owned(),
            title: "Ep 1".to_owned(),
            subtitle: Some("Show - S01E01".to_owned()),
            ..JellyfinRef::default()
        };
        let mut qitem = QueueItem::default();
        qitem.id = "qjf".to_owned();
        qitem.how = QueueHow::Jellyfin;
        qitem.title = "Ep 1".to_owned();
        qitem.by = "m1".to_owned();
        qitem.by_name = "Me".to_owned();
        qitem.thumb = "stillhash".to_owned();
        qitem.media.name = "Ep 1".to_owned();
        qitem.media.jellyfin = Some(ref_.clone());
        st.queue = vec![qitem];
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st.clone())));
        frames(&mut rt, 4);
        rec.clear_sent();
        rt.update(|s, _tx| s.play_queue_item("qjf"));
        frames(&mut rt, 3);
        assert!(
            rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(s) if s.queue_id.as_deref() == Some("qjf"))),
            "jellyfin queue item swap sent: {:?}",
            rec.sent()
        );
        assert!(rt.state.pending_art.is_none(), "no queue-thumb Given art for a Jellyfin item");
        assert!(
            !rec.sent().iter().any(|m| matches!(m, ClientMsg::Art(_))),
            "no Art before our swap lands"
        );
        let mut landed = st.clone();
        landed.event_id += 1;
        landed.media_id = 2;
        landed.queue.clear();
        landed.media = Some(starsync_core::Media {
            name: "Ep 1".to_owned(),
            jellyfin: Some(ref_.clone()),
            swap_by: Some("m1".to_owned()),
            ..starsync_core::Media::default()
        });
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(landed)));
        let mut art = None;
        for _ in 0..300 {
            frames(&mut rt, 2);
            if let Some(msg) = rec.sent().into_iter().find_map(|m| match m {
                ClientMsg::Art(a) => Some(a),
                _ => None,
            }) {
                art = Some(msg);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let art = art.expect("jellyfin art sent after our queue swap landed");
        frames(&mut rt, 4);
        assert!(rt.state.jf_art_fetch.is_none());
        assert!(rt.state.art_send_jobs.is_empty());
        assert_eq!(rec.sent().iter().filter(|m| matches!(m, ClientMsg::Art(_))).count(), 1);
        assert_eq!(art.media_id, 2);
        let poster = state::settings::base64_decode(art.poster.as_deref().unwrap_or_default())
            .expect("poster b64");
        let banner = state::settings::base64_decode(art.banner.as_deref().unwrap_or_default())
            .expect("banner b64");
        let poster_img = image::load_from_memory(&poster).expect("poster decodes");
        let banner_img = image::load_from_memory(&banner).expect("banner decodes");
        assert_eq!((poster_img.width(), poster_img.height()), (16, 24), "poster is the series poster shape");
        assert_eq!((banner_img.width(), banner_img.height()), (32, 18), "banner is the item backdrop shape");
        let poster_px = poster_img.to_rgba8().get_pixel(8, 12).0;
        let banner_px = banner_img.to_rgba8().get_pixel(16, 9).0;
        assert!(poster_px[2] > 180 && poster_px[0] < 80, "poster is the series poster, not the queue still: {poster_px:?}");
        assert!(banner_px[0] > 180 && banner_px[2] < 80, "banner is the item backdrop: {banner_px:?}");
        let _ = (poster_png, banner_png);
        let paths = paths.lock().unwrap().clone();
        assert!(paths.iter().any(|p| p == "/Items/ep1"), "item fetched: {paths:?}");
        assert!(
            paths.iter().any(|p| p == "/Items/show1/Images/Primary"),
            "series poster requested: {paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p == "/Items/ep1/Images/Primary"),
            "episode own still never requested for the cover: {paths:?}"
        );
        stop.store(true, Ordering::Release);
        let _ = server.join();
    }

    /// Mini placement matrix vs Dart `_playerLayer`/`_cornerPos`
    /// (app_shell.dart): the mini snaps in the body-minus-chat area
    /// (margin 16) and overlays a docked details panel; only an
    /// actually-open chat reserves its width (340 =
    /// `ChatPanel.width`, the CHAT_PANEL_WIDTH constant). A stored
    /// drag position never freezes it against an old body width.
    #[test]
    fn mini_positions_by_chat_and_details_matrix() {
        let right_edge = |rt: &Runtime<State>| {
            let (r, _) = rt.presented("mini-player").expect("mini presented");
            r[0] + r[2]
        };
        let mut rt = online_runtime_brb_w(&RecordingLink::default(), false, 1280.0, 720.0);
        rt.state.library_fake = Some(std::sync::Arc::new(fake_library()));
        rt.state.library_source = state::LibrarySource::Jellyfin;
        frames(&mut rt, 10);
        // Tab to Library: full player shrinks to the mini.
        tap(&mut rt, "tab-library");
        frames(&mut rt, 40);
        let edge = right_edge(&rt);
        assert!((edge - (1280.0 - 16.0)).abs() <= 2.0, "chat closed: mini at body right corner, edge={edge}");
        // Details dock opens: the mini overlays it (no reserve).
        tap(&mut rt, "jf-card-ep9");
        frames(&mut rt, 40);
        assert!(rt.find("details-dock").is_some(), "details docked at 1280");
        let edge = right_edge(&rt);
        assert!((edge - (1280.0 - 16.0)).abs() <= 2.0, "details docked: mini still at window corner, edge={edge}");
        // Chat actually open: reserve the panel width (340, the one
        // CHAT_PANEL_WIDTH constant — Dart ChatPanel.width).
        rt.update(|s, _tx| s.toggle_chat());
        frames(&mut rt, 40);
        assert!(rt.find("chat-panel").is_some(), "chat panel open");
        let edge = right_edge(&rt);
        let reserve = view::chat::CHAT_PANEL_WIDTH;
        assert!(
            (edge - (1280.0 - reserve - 16.0)).abs() <= 2.0,
            "chat open: mini avoids the chat dock, edge={edge}"
        );
        // Chat closed again: back to the window corner.
        rt.update(|s, _tx| s.toggle_chat());
        frames(&mut rt, 40);
        let edge = right_edge(&rt);
        assert!((edge - (1280.0 - 16.0)).abs() <= 2.0, "chat closed again: mini back at corner, edge={edge}");
    }

    /// Multi-track lavfi fixture: video + jpn/eng audio + embedded
    /// eng subs + external sidecar .srt (spa). None when ffmpeg
    /// or the software backend is unavailable (smoke pattern).
    fn multi_track_fixture() -> Option<std::path::PathBuf> {
        let dir = std::env::temp_dir().join(format!("starsync-tracks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        let srt = dir.join("fixture.srt");
        std::fs::write(
            &srt,
            "1\n00:00:00,500 --> 00:00:02,500\nExternal subtitle line\n\n2\n00:00:02,600 --> 00:00:03,000\nSecond line\n",
        )
        .ok()?;
        let clip = dir.join("fixture.mkv");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc=size=640x360:rate=12:duration=3",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=3",
                "-f", "lavfi", "-i", "sine=frequency=220:duration=3",
                "-i",
            ])
            .arg(&srt)
            .args([
                "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s",
                "-metadata:s:a:0", "language=jpn",
                "-metadata:s:a:1", "language=eng",
                "-metadata:s:s:0", "language=eng",
                "-c:v", "libx264", "-preset", "ultrafast",
                "-c:a", "aac", "-c:s", "srt", "-shortest",
            ])
            .arg(&clip)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if !matches!(status, Ok(s) if s.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }
        Some(clip)
    }

    use std::sync::atomic::{AtomicBool, Ordering};
    static TRACK_FIXTURE_SKIP: AtomicBool = AtomicBool::new(false);

    #[test]
    fn track_switching_end_to_end_with_prefs_and_pending_reapply() {
        // Owner-flagged track switching, verified headlessly end to
        // end: real silent mpv session on a multi-track fixture,
        // Minimal subs/audio menus drive pick_track into mpv
        // (aid/sid read back), the waitForTracks pending pick
        // re-applies after open, and the choice persists global +
        // per-series. Skips (not fails) when ffmpeg/mpv absent.
        if TRACK_FIXTURE_SKIP.load(Ordering::SeqCst) {
            return;
        }
        let Some(clip) = multi_track_fixture() else {
            eprintln!("skipping: ffmpeg fixture unavailable");
            TRACK_FIXTURE_SKIP.store(true, Ordering::SeqCst);
            return;
        };
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        let session = match mpv_session::Session::open_sw(
            clip.to_string_lossy().into_owned(),
            Vec::new(),
            (640, 360),
            waker,
            mpv_session::SessionOptions::silent(),
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("skipping: software mpv session unavailable: {e}");
                TRACK_FIXTURE_SKIP.store(true, Ordering::SeqCst);
                let _ = std::fs::remove_dir_all(clip.parent().unwrap());
                return;
            }
        };
        let mut rt = session_runtime();
        // Per-series save wiring: session_runtime has no sync
        // side; attach a minimal one whose JellyfinPlayback
        // claims series s1 (the prefs path only needs it).
        if rt.state.sync.is_none() {
            let waker2: rune::Waker = std::sync::Arc::new(|| {});
            let service = crate::jellyfin::JellyfinService::new(waker2);
            let accounts = std::sync::Arc::new(std::sync::Mutex::new(crate::jellyfin::AccountsStore::ephemeral()));
            let prefs = rt.state.jellyfin_prefs.clone().expect("prefs store");
            let mut playback = sync::session_sink::JellyfinPlayback::new(service, accounts, prefs);
            playback.set_series_for_test(Some("s1".to_owned()));
            let side = SyncSide {
                link: Box::new(sync::link::FakeLink::new()),
                conn: sync::Connection::new(
                    sync::ConnectParams { host: "127.0.0.1".into(), port: 9, secret: String::new(), name: "T".into() },
                    sync::IdentityStore::ephemeral(),
                ),
                coord: sync::coordinator::Coordinator::new(),
                waker: std::sync::Arc::new(|| {}),
                audio: false,
                opener: Box::new(media::FakeOpener::new()),
                jellyfin: Some(playback),
            };
            rt.state.sync = Some(side);
        }
        rt.update(|s, _tx| s.session = Some(session));
        // Immediate pending pick (the open-time waitForTracks path):
        // applied by poll once tracks settle, cleared after.
        rt.update(|s, _tx| {
            let eng_audio = s
                .session
                .as_ref()
                .map(|se| se.tracks())
                .unwrap_or_default()
                .into_iter()
                .find(|t| t.ty == mpv_session::TrackKind::Audio && t.lang == "eng")
                .map(|t| t.id);
            if let Some(aid) = eng_audio {
                s.pending_track_pick = Some((Some(aid), None, false));
            }
        });
        // Wait (real demux on mpv's thread) for the sampler to
        // land >=2 audio + >=2 subs (embedded + external sidecar).
        let mut tracks_ok = false;
        for _ in 0..300 {
            rt.frame(1.0 / 60.0);
            let audios = rt.state.tracks.iter().filter(|t| t.ty == mpv_session::TrackKind::Audio).count();
            let subs = rt.state.tracks.iter().filter(|t| t.ty == mpv_session::TrackKind::Sub).count();
            if audios >= 2 && subs >= 2 {
                tracks_ok = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(tracks_ok, "multi-track fixture demuxed: {:?}", rt.state.tracks);
        let find_track = |rt: &Runtime<State>, ty: mpv_session::TrackKind, lang: &str| {
            rt.state
                .tracks
                .iter()
                .find(|t| t.ty == ty && t.lang == lang)
                .map(|t| t.id)
                .unwrap_or_else(|| panic!("{lang:?} {:?} track present", ty))
        };
        let jpn_a = find_track(&rt, mpv_session::TrackKind::Audio, "jpn");
        let eng_a = find_track(&rt, mpv_session::TrackKind::Audio, "eng");
        let eng_s = find_track(&rt, mpv_session::TrackKind::Sub, "eng");
        let spa_s = rt
            .state
            .tracks
            .iter()
            .find(|t| t.ty == mpv_session::TrackKind::Sub && t.external)
            .map(|t| t.id)
            .expect("external sidecar sub");
        let track_ids = |rt: &Runtime<State>| rt.state.session.as_ref().map(|s| s.current_track_ids());
        // The pending open-time pick landed (aid == eng) and cleared.
        assert_eq!(track_ids(&rt).map(|(a, _)| a), Some(Some(eng_a)), "pending pick applied after ready");
        assert!(rt.state.pending_track_pick.is_none(), "pending cleared after apply");
        let _ = jpn_a;
        // Subtitle switch to the external track via the menu.
        tap(&mut rt, "control-subtitles");
        assert!(rt.find("subtitles-menu").is_some());
        tap(&mut rt, &format!("track-sub-{spa_s}"));
        for _ in 0..100 {
            rt.frame(1.0 / 60.0);
            if track_ids(&rt).map(|(_, s)| s) == Some(Some(spa_s)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(track_ids(&rt).map(|(_, s)| s), Some(Some(spa_s)), "sid switched to external sub");
        // Audio switch via the menu.
        tap(&mut rt, "control-audio");
        assert!(rt.find("audio-menu").is_some());
        tap(&mut rt, &format!("track-audio-{jpn_a}"));
        for _ in 0..100 {
            rt.frame(1.0 / 60.0);
            if track_ids(&rt).map(|(a, _)| a) == Some(Some(jpn_a)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(track_ids(&rt).map(|(a, _)| a), Some(Some(jpn_a)), "aid switched to jpn");
        // Subtitles off.
        tap(&mut rt, "control-subtitles");
        tap(&mut rt, "track-off");
        for _ in 0..100 {
            rt.frame(1.0 / 60.0);
            if track_ids(&rt).map(|(_, s)| s) == Some(None) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(track_ids(&rt).map(|(_, s)| s), Some(None), "subs off");
        // Subtitle render diff: at a cue moment, sid=eng paints
        // text pixels the sid=off frame lacks (lower band).
        {
            let session = rt.state.session.as_mut().expect("session");
            session.seek(1.2);
            session.set_subtitle_track(None);
            let mut off_rgba: Vec<u8> = Vec::new();
            for _ in 0..100 {
                session.poll();
                if let Some(p) = session.pixels() {
                    let rgba = p.rgba();
                    if !rgba.is_empty() {
                        off_rgba = rgba;
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            session.set_subtitle_track(Some(eng_s));
            session.seek(1.2);
            let mut on_rgba: Vec<u8> = Vec::new();
            for _ in 0..100 {
                session.poll();
                if let Some(p) = session.pixels() {
                    let rgba = p.rgba();
                    if !rgba.is_empty() && rgba != off_rgba {
                        on_rgba = rgba;
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(!on_rgba.is_empty(), "a frame painted with subs on");
            let w = 640usize;
            let diff = on_rgba
                .chunks_exact(4)
                .zip(off_rgba.chunks_exact(4))
                .enumerate()
                .filter(|(i, (a, b))| a != b && (*i / w) >= 300)
                .count();
            assert!(diff > 20, "subtitle text pixels differ in the lower band: {diff}");
        }
        // Prefs: the last picks saved global + per-series.
        let store = rt.state.jellyfin_prefs.clone().expect("prefs");
        let saved = store.lock().unwrap_or_else(|e| e.into_inner()).choice_for(Some("s1")).expect("per-series choice saved");
        assert_eq!(saved.audio.as_ref().map(|a| a.language.as_deref()), Some(Some("jpn")));
        assert!(saved.subtitles_off, "subs-off choice saved");
        assert!(store.lock().unwrap_or_else(|e| e.into_inner()).choice_for(None).is_some(), "global choice saved too");
        let _ = std::fs::remove_dir_all(clip.parent().unwrap());
    }

    #[test]
    fn seek_bar_drag_previews_then_commits_on_release() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let ([x, y, w, h], _) = rt.presented("seek-bar").expect("seek bar presented");
        assert!(w > 100.0, "seek bar has width {w}");
        let before = rt.state.toasts.seq();
        rt.pointer_down(x + w * 0.5, y + h * 0.5);
        rt.frame(0.0);
        rt.pointer_move(x + w * 0.75, y + h * 0.5);
        rt.frame(0.0);
        let preview = rt.state.scrub_pos.expect("scrub preview");
        assert_eq!(rt.state.toasts.seq(), before, "no intermediate seek notices");
        assert!((preview - 75.0).abs() < 5.0, "preview at {preview}");
        rt.pointer_up(x + w * 0.75, y + h * 0.5);
        rt.frame(0.0);
        assert!(rt.state.scrub_pos.is_none(), "preview cleared on release");
        assert_eq!(rt.state.toasts.seq(), before + 1, "one notice on release");
        // The gate settles after 300 ms of quiet (wall clock in poll).
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(900);
        while std::time::Instant::now() < deadline
            && !rec.sent().iter().any(|m| matches!(m, starsync_core::ClientMsg::Seek(_)))
        {
            rt.frame(1.0 / 60.0);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                starsync_core::ClientMsg::Seek(s) if (s.position - 75.0).abs() < 5.0
            )),
            "settled group seek sent: {:?}",
            rec.sent()
        );
    }

    #[test]
    fn leave_from_connecting_online_and_reconnecting_closes_without_redial() {
        // Owner finding class: leaving must be terminal from every
        // connection state (the stuck-at-Reconnecting symptom).
        // Connecting: dial in flight, no welcome yet.
        {
            let rec = RecordingLink::default();
            let mut rt = runtime();
            rt.update(|s, _tx| {
                s.inject_link = Some(Box::new(rec.clone()));
                s.home_address = rune::TextEdit::new("example.org:9000");
                s.home_name = rune::TextEdit::new("Bob");
                s.connect_from_home();
            });
            frames(&mut rt, 2);
            assert_eq!(rec.connects().len(), 1, "dial started");
            let state = rt.state.sync.as_ref().map(|side| side.conn.state().clone());
            assert!(matches!(state, Some(sync::ConnState::Connecting)), "connecting: {state:?}");
            rt.update(|s, _tx| s.leave_session());
            assert!(rt.state.sync.is_none(), "leave drops the sync side");
            frames(&mut rt, 30);
            assert_eq!(rec.connects().len(), 1, "no redial after leave from Connecting");
        }
        // Online: bye goes out, then nothing redials.
        {
            let rec = RecordingLink::default();
            let mut rt = online_runtime(&rec);
            rec.clear_sent();
            let dials = rec.connects().len();
            rt.update(|s, _tx| s.leave_session());
            assert!(rt.state.sync.is_none());
            assert!(
                rec.sent().iter().any(|m| matches!(m, starsync_core::ClientMsg::Bye)),
                "bye sent on leave from Online: {:?}",
                rec.sent()
            );
            frames(&mut rt, 30);
            assert_eq!(rec.connects().len(), dials, "no redial after leave from Online");
        }
        // Reconnecting: socket lost, backoff elapsed, redial in
        // flight — leave still terminates (no further attempts).
        {
            let rec = RecordingLink::default();
            let mut rt = online_runtime(&rec);
            rec.push(sync::link::LinkEvent::Closed { detail: "lost".to_owned(), code: None });
            frames(&mut rt, 3);
            rt.update(|s, _tx| {
                if let Some(side) = &mut s.sync {
                    let intents = side.conn.tick(crate::sync::now_ms() + 60_000, false);
                    for intent in intents {
                        state::apply_conn_intent(side, intent);
                    }
                }
            });
            frames(&mut rt, 2);
            let state = rt.state.sync.as_ref().map(|side| side.conn.state().clone());
            assert!(
                matches!(state, Some(sync::ConnState::Reconnecting { .. })),
                "reconnecting: {state:?}"
            );
            let dials = rec.connects().len();
            rt.update(|s, _tx| s.leave_session());
            assert!(rt.state.sync.is_none(), "leave from Reconnecting drops the side");
            frames(&mut rt, 30);
            assert_eq!(rec.connects().len(), dials, "no redial after leave from Reconnecting");
        }
    }

    #[test]
    fn volume_bar_drag_sets_volume_and_leave_returns_home() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let ([x, y, w, h], _) = rt.presented("volume-bar").expect("volume bar presented");
        rt.pointer_down(x + w * 0.2, y + h * 0.5);
        rt.frame(0.0);
        assert!(
            (rt.state.volume - 30.0).abs() < 12.0,
            "drag set volume {}",
            rt.state.volume
        );
        rt.pointer_up(x + w * 0.2, y + h * 0.5);
        tap(&mut rt, "strip-leave");
        assert!(rt.state.leave_confirm_open, "Leave asks first on a friend's server");
        assert!(rt.find("confirm-leave").is_some());
        tap(&mut rt, "confirm-leave");
        frames(&mut rt, 4);
        assert!(rec.sent().contains(&ClientMsg::Bye), "bye sent: {:?}", rec.sent());
        assert!(rt.state.sync.is_none());
        assert!(rt.find("library-screen").is_some(), "back on the library body");
        assert!(rt.find("strip-join").is_some(), "alone branch: Join a friend returns");
        assert!(rt.find("party-strip").is_some(), "the strip is persistent (shell)");
        assert!(rt.find("strip-leave").is_none(), "leave goes away with the session");
    }

    #[test]
    fn keyboard_arrows_mute_and_chat_key() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.state.position = 50.0;
        rt.key(rune::KeyEvent::from(rune::Key::Left));
        rt.frame(0.0);
        assert_eq!(rt.state.position, 40.0, "← seeks back 10s (Dart nudge(-10))");
        rt.frame(0.36);
        rt.key(rune::KeyEvent::from(rune::Key::Right));
        rt.frame(0.0);
        assert_eq!(rt.state.position, 50.0, "→ seeks forward 10s (Dart nudge(10))");
        // Shift+→: Skip 1:30 (+90 s), clamped to the known duration.
        rt.frame(0.36);
        let mut shift_right = rune::KeyEvent::from(rune::Key::Right);
        shift_right.mods.shift = true;
        rt.key(shift_right);
        rt.frame(0.0);
        assert_eq!(rt.state.position, 100.0, "Shift+→ skips 1:30, clamped to duration");
        // Shift+← has no Dart binding: it is the plain -10 s nudge.
        rt.frame(0.36);
        let mut shift_left = rune::KeyEvent::from(rune::Key::Left);
        shift_left.mods.shift = true;
        rt.key(shift_left);
        rt.frame(0.0);
        assert_eq!(rt.state.position, 90.0, "Shift+← is just the -10s nudge");
        rt.frame(0.36);
        rt.key(rune::KeyEvent::from(rune::Key::Text("m".to_owned())));
        rt.frame(0.0);
        assert!(rt.state.muted, "M mutes");
        assert!(rt.state.volume > 0.);
        assert_eq!(element_text(&rt, "volume-readout-percent").as_deref(), Some("0 %"));
        rt.frame(0.36);
        rt.key(rune::KeyEvent::from(rune::Key::Text("c".to_owned())));
        rt.frame(0.0);
        assert!(!rt.state.chat_open, "C no longer toggles chat");
        rt.key(rune::KeyEvent::from(rune::Key::Tab));
        rt.frame(0.0);
        assert!(rt.state.chat_open, "Tab opens chat (GUIDE)");
        assert!(rt.find("chat-panel").is_some());
        rt.key(rune::KeyEvent::from(rune::Key::Tab));
        rt.frame(0.0);
        assert!(!rt.state.chat_open, "Tab closes chat again");
        rt.key(rune::KeyEvent::from(rune::Key::Tab));
        rt.frame(0.0);
        assert!(rt.state.chat_open);
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        assert!(!rt.state.chat_open, "Esc closes chat");
    }

    fn wait_for_shot_copy(rt: &mut Runtime<State>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while rt.state.shot_writer.as_ref().is_some_and(|writer| writer.pending > 0) {
            assert!(std::time::Instant::now() < deadline, "screenshot writer stalled");
            std::thread::sleep(Duration::from_millis(2));
            rt.frame(0.0);
        }
        frames(rt, 2);
    }

    #[test]
    #[ignore = "requires FFmpeg and software mpv"]
    fn screenshot_worker_handles_real_mpv_preview_cancel_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("clip.mkv");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "color=red:size=96x64:duration=10", "-c:v", "ffv1"])
            .arg(&clip).status().unwrap().success());
        let mut rt = session_runtime();
        let mut player = mpv_session::Session::open_sw(
            clip.to_string_lossy().into_owned(), Vec::new(), (96, 64),
            std::sync::Arc::new(|| {}), mpv_session::SessionOptions::silent(),
        ).unwrap();
        player.play();
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while !player.has_frame() {
            player.poll();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        rt.state.session = Some(player);
        rt.state.shot_folder_override = Some(dir.path().join("shots"));
        rt.state.open_shot_area(0.);
        assert!(rt.state.shot_preview.is_some());
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        wait_for_shot_copy(&mut rt);
        assert!(rt.state.shot.is_none());
        rt.state.open_shot_area(0.);
        wait_for_shot_copy(&mut rt);
        let frame = rt.state.shot.as_ref().expect("preview").shown_frame();
        assert_eq!((frame.width, frame.height), (96, 64));
        assert!(frame.rgba[0] > 200);
        rt.state.shot_cancel();
        rt.update(|s, tx| s.shot_whole_frame(tx));
        wait_for_shot_copy(&mut rt);
        assert!(rt.take_copy_request().is_some());
        assert_eq!(std::fs::read_dir(dir.path().join("shots")).unwrap().count(), 1);
    }

    #[test]
    fn screenshot_overlay_drag_pick_saves_and_copies() {
        use state::screenshots::FrameData;
        let mut rt = session_runtime();
        let dir = std::env::temp_dir().join(format!("starsync-shot-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        rt.state.shot_folder_override = Some(dir.clone());
        let solid = |v: u8| FrameData {
            width: 160,
            height: 90,
            rgba: (0..160 * 90).flat_map(|_| [v, 0, 0, 255]).collect(),
        };
        rt.state.shot_fake = Some((solid(200), Some(solid(90))));
        rt.key(rune::KeyEvent::from(rune::Key::Text("s".to_owned())));
        rt.frame(0.0);
        assert!(rt.state.shot.is_some(), "S opens the area selection");
        assert!(rt.find("shot-area").is_some(), "overlay mounted");
        assert!(rt.find("shot-subtitles").is_some());
        assert!(rt.state.shot.as_ref().unwrap().subtitles_on, "starts with subs on");
        // T switches the subtitles variant.
        rt.key(rune::KeyEvent::from(rune::Key::Text("t".to_owned())));
        rt.frame(0.0);
        assert!(!rt.state.shot.as_ref().unwrap().subtitles_on, "T toggles subtitles off");
        // Esc with nothing drawn cancels.
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        assert!(rt.state.shot.is_none(), "Esc cancels the selection");
        assert!(rt.take_copy_request().is_none(), "cancel copies nothing");

        // Again (past Dart's 350 ms player-key debounce): drag a
        // selection and let go — pick, save, copy.
        rt.frame(0.4);
        rt.key(rune::KeyEvent::from(rune::Key::Text("s".to_owned())));
        rt.frame(0.0);
        let ([x, y, w, h], _) = rt.presented("shot-area").expect("overlay presented");
        assert!(w > 100.0 && h > 100.0, "overlay fills the video area {w}x{h}");
        // The fake frame is 160x90 and the video area keeps the
        // default 880x480 seed, so the picture is letterboxed
        // inside it; drag within the middle band.
        rt.pointer_down(x + w * 0.25, y + h * 0.35);
        rt.frame(0.0);
        rt.pointer_move(x + w * 0.5, y + h - 2.0);
        rt.frame(0.0);
        let ([_, badge_y, _, _], _) = rt.presented("shot-size").unwrap();
        assert!(badge_y > y + h * 0.75 && badge_y < y + h - 2.0);
        rt.pointer_move(x + w * 0.5, y + h * 0.65);
        rt.frame(0.0);
        assert!(rt.state.shot.as_ref().unwrap().selection().is_some(), "drag draws a selection");
        assert!(rt.find("shot-selection").is_some(), "selection outline mounted");
        assert!(rt.find("shot-size").is_some(), "live crop size mounted");
        rt.pointer_up(x + w * 0.5, y + h * 0.65);
        rt.frame(0.0);
        assert!(rt.state.shot.is_none(), "release picks and closes the overlay");
        wait_for_shot_copy(&mut rt);
        let write = rt.take_copy_request().expect("the PNG is queued for the clipboard");
        let content = write.content().clone();
        let png = content.image().expect("copied as an image").png().to_vec();
        let decoded = image::load_from_memory(&png).expect("copied payload is a PNG");
        assert!(decoded.width() > 0 && decoded.height() > 0, "PNG has size");
        assert!(decoded.width() < 160, "crop is smaller than the frame: {}x{}", decoded.width(), decoded.height());
        let id = write.id().expect("completion id");
        assert!(rt.complete_copy(id, Ok(())));
        frames(&mut rt, 2);
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Saved and copied"),
            "toast after save+copy settle"
        );
        let saved: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).collect();
        assert_eq!(saved.len(), 1, "one file saved under the folder: {saved:?}");
        let name = saved[0].file_name().to_string_lossy().into_owned();
        assert!(name.ends_with(".png"), "saved as PNG: {name}");
        let _ = std::fs::remove_dir_all(&dir);
        // Enter picks the whole frame; a failed copy still saves.
        rt.frame(0.4);
        rt.state.shot_fake = Some((solid(200), None));
        rt.key(rune::KeyEvent::from(rune::Key::Text("s".to_owned())));
        rt.frame(0.0);
        assert!(rt.state.shot.is_some());
        rt.key(rune::KeyEvent::from(rune::Key::Enter));
        rt.frame(0.0);
        assert!(rt.state.shot.is_none(), "Enter picks");
        wait_for_shot_copy(&mut rt);
        let write = rt.take_copy_request().expect("whole-frame copy queued");
        let id = write.id().expect("completion id");
        assert!(rt.complete_copy(id, Err(rune::CopyError::Failed("no clipboard".to_owned()))));
        frames(&mut rt, 2);
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Saved (couldn't copy it)"),
            "saved-but-not-copied toast"
        );
    }

    #[test]
    fn shader_choice_problems_mirror_dart() {
        use starsync_core::settings_schema::ShaderPreset;
        let mut s = State::default();
        // Custom with no files picked.
        s.settings.set_shader_preset(ShaderPreset::Custom);
        let (paths, problem) = state::shader_choice(&s.settings);
        assert!(paths.is_empty());
        assert_eq!(problem.as_deref(), Some("no custom shader files picked"));
        assert!(state::install_shaders(&s.settings, |value| {
            assert_eq!(value, "", "problem -> off value");
            None
        }).is_some());
        // A missing custom file.
        s.settings
            .set_custom_shaders(vec!["/nonexistent-dir-xyz/gone.glsl".to_owned()]);
        let (paths, problem) = state::shader_choice(&s.settings);
        assert!(paths.is_empty());
        assert_eq!(problem.as_deref(), Some("\"gone.glsl\" not found"));
        let dir = std::env::temp_dir()
            .join(format!("starsync-shader-choice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A path holding the list separator (':' off Windows): mpv
        // would split it into different files.
        if !cfg!(windows) {
            let colon = dir.join("a:b.glsl");
            std::fs::write(&colon, "//").unwrap();
            s.settings
                .set_custom_shaders(vec![colon.to_string_lossy().into_owned()]);
            let (paths, problem) = state::shader_choice(&s.settings);
            assert!(paths.is_empty());
            assert_eq!(problem.as_deref(), Some("\"a:b.glsl\" has \":\" in its path"));
        }
        // A good custom file passes through untouched.
        let good = dir.join("ok.glsl");
        std::fs::write(&good, "//").unwrap();
        let good_s = good.to_string_lossy().into_owned();
        s.settings.set_custom_shaders(vec![good_s.clone()]);
        let (paths, problem) = state::shader_choice(&s.settings);
        assert_eq!(problem, None);
        assert_eq!(paths, vec![good_s.clone()]);
        assert_eq!(state::install_shaders(&s.settings, |value| {
            assert_eq!(value, good_s);
            Some(value.to_owned())
        }), None);
        // A rejected chain is cleared before playback continues.
        let mut writes = Vec::new();
        let problem = state::install_shaders(&s.settings, |value| {
            writes.push(value.to_owned());
            Some(String::new())
        });
        assert_eq!(problem.as_deref(), Some("mpv did not take them"));
        assert_eq!(writes, vec![good_s, String::new()]);
        // Off is empty with no problem.
        s.settings.set_shader_preset(ShaderPreset::Off);
        let (paths, problem) = state::shader_choice(&s.settings);
        assert!(paths.is_empty() && problem.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shader_failure_at_open_turns_off_with_dart_toast() {
        use starsync_core::settings_schema::ShaderPreset;
        let mut s = State::default();
        s.settings.set_shader_preset(ShaderPreset::Custom);
        s.settings
            .set_custom_shaders(vec!["/nonexistent-dir-xyz/gone.glsl".to_owned()]);
        assert!(!s.shader_failure_at_open(9.0), "poll alone must not resolve shaders");
        s.shader_open_problem = state::install_shaders(&s.settings, |_| None);
        assert!(s.shader_failure_at_open(10.0), "bad saved choice reported");
        assert_eq!(s.settings.shader_preset, ShaderPreset::Off, "saved off");
        assert_eq!(
            s.toasts.current().map(|t| t.text.as_str()),
            Some("Custom shaders failed: \"gone.glsl\" not found — turned off")
        );
        assert!(!s.shader_failure_at_open(11.0), "already off: nothing to report");
    }

    #[test]
    fn shader_log_failure_turns_off_with_dart_toast() {
        use starsync_core::settings_schema::ShaderPreset;
        let mut s = State::default();
        s.settings.set_shader_preset(ShaderPreset::A);
        s.shader_log_failed("fragment shader source:", 10.0);
        assert_eq!(s.settings.shader_preset, ShaderPreset::Off, "saved off");
        assert_eq!(
            s.toasts.current().map(|t| t.text.as_str()),
            Some("Shaders failed in mpv (fragment shader source:) — turned off")
        );
        // Already off: later render-error lines do not re-toast.
        s.shader_log_failed("again", 11.0);
        assert_eq!(
            s.toasts.current().map(|t| t.text.as_str()),
            Some("Shaders failed in mpv (fragment shader source:) — turned off")
        );
    }

    #[test]
    fn shader_live_change_without_player_only_stores() {
        // Dart `_applyShaders` returns early with no player: the
        // choice is saved, nothing is verified or announced (the
        // open-time check reports a bad choice once media opens).
        use starsync_core::settings_schema::ShaderPreset;
        let mut s = State::default();
        s.set_shader_preset_live(ShaderPreset::Custom, 10.0);
        assert_eq!(s.settings.shader_preset, ShaderPreset::Custom);
        assert!(s.toasts.current().is_none(), "no player, no toast");
    }

    #[test]
    fn afk_minimised_while_playing_sends_out_minimised() {
        // The AppSpec hooks (main.rs `on_visibility`/`on_focus`) land
        // in `on_visibility_clock`, which stamps the watch; the poll
        // tick turns minimised-while-playing into Out (`minimised`).
        // This drives that adapter + tick in the app (not just the
        // core watch): playing room, company present, own presence In.
        use starsync_core::{ClientMsg, Presence, PresenceReason, AFK_MINIMISED_MS};
        let rec = RecordingLink::default();
        let mut rt = live_runtime(&rec, 0.0, 0.0);
        fn refresh_online(rt: &mut Runtime<State>) {
            let wall = sync::now_ms();
            let welcome = starsync_core::ServerMsg::Welcome(starsync_core::WelcomeMessage {
                token: "tok".to_owned(),
                member_id: "m1".to_owned(),
                instance: "boot".to_owned(),
                resumed: true,
                ..starsync_core::WelcomeMessage::default()
            });
            let pong = starsync_core::ServerMsg::Pong(starsync_core::PongMessage {
                client_ms: wall,
                server_ms: wall,
            });
            let mut sink = sync::coordinator::FakePlayer::default();
            let side = rt.state.sync.as_mut().unwrap();
            side.conn.on_event(&sync::link::LinkEvent::Frame(welcome.clone()), wall);
            side.coord.on_server_msg(&welcome, wall, &mut sink);
            side.conn.on_event(&sync::link::LinkEvent::Frame(pong.clone()), wall);
            side.coord.on_server_msg(&pong, wall, &mut sink);
            assert!(side.conn.state().online(), "re-welcomed online");
        }
        refresh_online(&mut rt);
        rt.frame(0.5);
        // The visibility hook's adapter: not visible = minimised.
        rt.state.on_visibility_clock(false, 100.0);
        assert_eq!(
            rt.state.window_activity,
            starsync_core::WindowActivity::Minimised,
            "hook adapter stamps the window activity"
        );
        refresh_online(&mut rt);
        // One guard-short tick: no step yet.
        assert!(
            !rt.state.tick_afk_at(100_000 + AFK_MINIMISED_MS - 1_000),
            "minimised guard not reached"
        );
        // At the guard while the group plays: Out (`minimised`).
        assert!(
            rt.state.tick_afk_at(100_000 + AFK_MINIMISED_MS),
            "minimised while playing steps out"
        );
        assert_eq!(
            rt.state.sync.as_ref().unwrap().coord.own_presence(),
            Presence::Out
        );
        rt.frame(0.0);
        let sent = rec.sent();
        assert!(
            sent.iter().any(|m| matches!(
                m, ClientMsg::Presence(p) if p.state == Presence::Out
                    && p.reason == Some(PresenceReason::Minimised)
            )),
            "out/minimised presence sent: {sent:?}"
        );
        // Coming visible again does not by itself rejoin or resend
        // (Space/Join does): the watch stays quiet while Out.
        rt.state.on_visibility_clock(true, 800.0);
        refresh_online(&mut rt);
        assert!(!rt.state.tick_afk_at(800_000), "no step while out");
        rt.frame(0.0);
        let resent = rec
            .sent()
            .iter()
            .filter(|m| matches!(m, ClientMsg::Presence(p) if p.state == Presence::Out))
            .count();
        assert_eq!(resent, 1, "exactly one out presence went out");
    }

    #[test]
    fn afk_idle_sends_afk_then_input_after_guard_sends_back() {
        use starsync_core::{ClientMsg, Member, Presence, StateBroadcast};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let afk_sent = |rt: &Runtime<State>| {
            rt.state
                .sync
                .as_ref()
                .map(|side| side.coord.own_presence() == Presence::Afk)
                .unwrap_or(false)
        };
        assert!(!afk_sent(&rt), "starts watching");
        // Re-welcome at wall time: the harness was seeded at t=10,
        // so the first poll tick already read the connection Lost
        // (a welcome restores Online; the 601 fast frames then stay
        // inside the silence window in real time).
        {
            let wall = sync::now_ms();
            let welcome = starsync_core::ServerMsg::Welcome(starsync_core::WelcomeMessage {
                token: "tok".to_owned(),
                member_id: "m1".to_owned(),
                instance: "boot".to_owned(),
                resumed: true,
                ..starsync_core::WelcomeMessage::default()
            });
            let pong = starsync_core::ServerMsg::Pong(starsync_core::PongMessage {
                client_ms: wall,
                server_ms: wall,
            });
            let mut sink = sync::coordinator::FakePlayer::default();
            let side = rt.state.sync.as_mut().unwrap();
            side.conn.on_event(&sync::link::LinkEvent::Frame(welcome.clone()), wall);
            side.coord.on_server_msg(&welcome, wall, &mut sink);
            side.conn.on_event(&sync::link::LinkEvent::Frame(pong.clone()), wall);
            side.coord.on_server_msg(&pong, wall, &mut sink);
            assert!(side.conn.state().online(), "re-welcomed online");
        }
        // Held transport, company present: 10 min without input
        // sends `afk` (stepped 1 s frames on the Tx clock). The
        // connection clock is wall-based, so refresh it as we go
        // (under parallel test load 601 frames can pass the 15 s
        // silence window in real time and read Lost).
        for i in 0..601 {
            rt.frame(1.0);
            if i % 20 == 19 {
                let wall = sync::now_ms();
                let side = rt.state.sync.as_mut().unwrap();
                if !side.conn.state().online() {
                    let welcome = starsync_core::ServerMsg::Welcome(starsync_core::WelcomeMessage {
                        token: "tok".to_owned(),
                        member_id: "m1".to_owned(),
                        instance: "boot".to_owned(),
                        resumed: true,
                        ..starsync_core::WelcomeMessage::default()
                    });
                    side.conn.on_event(&sync::link::LinkEvent::Frame(welcome.clone()), wall);
                    let mut sink = sync::coordinator::FakePlayer::default();
                    side.coord.on_server_msg(&welcome, wall, &mut sink);
                } else {
                    let pong = starsync_core::ServerMsg::Pong(starsync_core::PongMessage {
                        client_ms: wall,
                        server_ms: wall,
                    });
                    side.conn.on_event(&sync::link::LinkEvent::Frame(pong.clone()), wall);
                    let mut sink = sync::coordinator::FakePlayer::default();
                    side.coord.on_server_msg(&pong, wall, &mut sink);
                }
            }
        }
        frames(&mut rt, 2);
        let sent = rec.sent();
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Presence(p) if p.state == Presence::Afk)),
            "afk presence sent after idle: {sent:?}"
        );
        // The server echoes the AFK standing back.
        let mut echo = StateBroadcast {
            event_id: 2,
            transport: "held".to_string(),
            position: 10.0,
            server_time: "2026-01-01T12:00:00Z".to_owned(),
            media_id: 1,
            wish: "pause".to_owned(),
            members: vec![
                Member { id: "m1".to_owned(), name: "Me".to_owned(), presence: "afk".to_owned(), ..Member::default() },
                Member { id: "m2".to_owned(), name: "Bob".to_owned(), presence: "in".to_owned(), ..Member::default() },
            ],
            ..StateBroadcast::default()
        };
        echo.media = Some(starsync_core::Media { name: "Ep 06.mkv".to_owned(), ..starsync_core::Media::default() });
        let mut sink = sync::coordinator::FakePlayer::default();
        rt.state.sync.as_mut().unwrap().coord.on_server_msg(
            &starsync_core::ServerMsg::State(echo),
            sync::now_ms(),
            &mut sink,
        );
        rt.frame(0.5);
        // Input inside the guard does not end it; after the guard
        // it sends `in` at once (markInput's immediate tick).
        rt.key(rune::KeyEvent::from(rune::Key::Text("c".to_owned())));
        rt.frame(0.0);
        let before = rec.sent().len();
        assert!(
            !rec.sent()[before.saturating_sub(1)..].iter().any(|m| matches!(m, ClientMsg::Presence(p) if p.state == Presence::In)),
            "guard-window input does not bring back yet"
        );
        rt.frame(2.0);
        rt.key(rune::KeyEvent::from(rune::Key::Text("c".to_owned())));
        rt.frame(0.0);
        frames(&mut rt, 2);
        let sent = rec.sent();
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Presence(p) if p.state == Presence::In)),
            "input after the guard sends back `in`: {sent:?}"
        );
    }

    #[test]
    fn danmaku_respects_chat_policy_and_falls_back_in_mini() {
        use state::notify::NoticeEvent;
        let mut rt = online_runtime(&RecordingLink::default());
        rt.state.audio_flag = false;
        rt.frame(0.01); // Allow video-area on_layout to report its size.
        assert!(rt.state.video_size.0 > 0.);
        rt.state.settings.notify_style = starsync_core::settings_schema::NotifyStyle::Danmaku;
        let chat = NoticeEvent::Chat(starsync_core::ChatNotice {
            text: "hello room".to_owned(),
            from: "Bob".to_owned(),
            from_id: "m2".to_owned(),
            ..Default::default()
        });
        rt.state.toasts.clear();
        rt.state.toggle_chat();
        assert!(!rt.state.handle_notice(&chat, 0.));
        rt.state.toggle_chat();
        assert!(rt.state.handle_notice(&chat, 0.));
        rt.frame(0.05);
        // The first frame starts just outside the right edge.
        assert!(danmaku::view(&rt.state, true).is_some());
        rt.frame(1.0);
        assert!(rt.find("danmaku-0").is_some());
        assert!(rt.state.toasts.current().is_none());
        rt.state.handle_notice(&NoticeEvent::ActionFailed("Oops".into()), 0.1);
        assert!(rt.state.toasts.current().is_some());
        tap(&mut rt, "tab-settings");
        assert!(rt.find("danmaku").is_none());
        rt.state.toasts.clear();
        assert!(rt.state.handle_notice(&chat, 0.2));
        assert_eq!(rt.state.toasts.current().unwrap().text, "Bob: hello room");
    }

    #[test]
    fn danmaku_suppressed_while_self_out_or_afk_and_falls_back_to_toasts() {
        use starsync_core::ChatNotice;
        use state::notify::NoticeEvent;
        let mut rt = online_runtime(&RecordingLink::default());
        rt.state.audio_flag = false;
        rt.frame(0.01);
        assert!(rt.state.video_size.0 > 0.0);
        rt.state.settings.notify_style = starsync_core::settings_schema::NotifyStyle::Danmaku;
        let chat = |text: &str| {
            NoticeEvent::Chat(ChatNotice {
                text: text.to_owned(),
                from: "Bob".to_owned(),
                from_id: "m2".to_owned(),
                ..Default::default()
            })
        };
        assert!(rt.state.handle_notice(&chat("still here"), 0.0));
        rt.frame(0.05);
        rt.frame(1.0);
        assert!(rt.find("danmaku-0").is_some(), "full player flies while watching");
        assert!(rt.state.toasts.current().is_none(), "no toast while flying");
        // Set out: the layer clears and eligible notices fall back to toasts.
        rt.update(|s, _tx| {
            s.sync.as_mut().unwrap().coord.set_out_self(None);
        });
        rt.frame(0.05);
        assert!(rt.find("danmaku").is_none(), "lines gone once out");
        assert!(rt.state.toasts.current().is_none());
        assert!(rt.state.handle_notice(&chat("while out"), 0.2));
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Bob: while out"),
            "out falls back to the toast column"
        );
        rt.frame(0.05);
        assert!(rt.find("danmaku").is_none());
        // AFK counts as not watching too (Dart Presence.isOut = afk || out).
        rt.state.toasts.clear();
        rt.update(|s, _tx| {
            let side = s.sync.as_mut().unwrap();
            side.coord.join_self();
            side.coord.set_afk_self();
        });
        rt.frame(0.05);
        assert!(rt.state.handle_notice(&chat("while afk"), 0.3));
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Bob: while afk"),
            "AFK also suppresses danmaku and shows the toast"
        );
        rt.frame(0.05);
        assert!(rt.find("danmaku").is_none());
        // Back in: the full player flies again and skips the toast column.
        rt.state.toasts.clear();
        rt.update(|s, _tx| {
            s.sync.as_mut().unwrap().coord.join_self();
        });
        rt.frame(0.05);
        assert!(rt.state.handle_notice(&chat("back in"), 0.4));
        rt.frame(0.05);
        rt.frame(1.0);
        assert!(rt.find("danmaku-0").is_some(), "flies after joining back in");
        assert!(rt.state.toasts.current().is_none());
    }

    #[test]
    fn danmaku_preview_strip_plays_knobs_reset_and_rests() {
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(State::default(), view::view, (1280.0, 1400.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "tab-settings");
        tap(&mut rt, "settings-notifications");
        frames(&mut rt, 2);
        tap(&mut rt, "settings-fold-notifications-more");
        frames(&mut rt, 4);
        assert!(rt.find("danmaku-preview-strip").is_some());
        assert!(rt.find("danmaku-standin").is_some());
        assert!(rt.find("danmaku-mock-top").is_some());
        assert!(rt.find("danmaku-mock-bottom").is_some());
        let label = |rt: &Runtime<State>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .and_then(|e| e.label)
        };
        assert_eq!(label(&rt, "danmaku-cross").as_deref(), Some("Crossing time"));
        assert_eq!(label(&rt, "danmaku-cap").as_deref(), Some("At once"));
        assert_eq!(label(&rt, "danmaku-band").as_deref(), Some("Lanes"));
        assert_eq!(label(&rt, "danmaku-opacity").as_deref(), Some("Opacity"));
        assert_eq!(label(&rt, "danmaku-size").as_deref(), Some("Size"));
        assert_eq!(label(&rt, "danmaku-weight").as_deref(), Some("Boldness"));
        assert_eq!(label(&rt, "danmaku-outline").as_deref(), Some("Outline"));
        assert_eq!(label(&rt, "danmaku-avatars").as_deref(), Some("Avatars before the lines"));
        assert_eq!(label(&rt, "danmaku-own").as_deref(), Some("Frame my own lines"));
        assert_eq!(label(&rt, "danmaku-reset").as_deref(), Some("Reset look"));
        assert_eq!(label(&rt, "danmaku-preview-play").as_deref(), Some("Play preview"));
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        for readout in ["8.0 s", "12 lines", "10–45 %", "92 %", "×1.00", "Semibold", "1.4 px"] {
            assert!(texts.iter().any(|t| t == readout), "readout {readout} shown: {texts:?}");
        }
        let probe = rt.state.danmaku_preview_probe();
        assert!(probe.0 && probe.1, "strip starts playing on mount");
        assert!(probe.2 >= 1, "strip sent its opening sample");
        rt.frame(0.05);
        let probe = rt.state.danmaku_preview_probe();
        assert!(probe.3 > 0, "sample lines fly in the strip");
        assert!(rt.find("danmaku-preview-0").is_some());
        assert!(rt.elements().iter().any(|e| e.key.as_deref() == Some("danmaku-reset") && e.disabled));
        // Moving a knob updates the look and replays the preview.
        let ([sx, sy, sw, sh], _) = rt.presented("danmaku-size").expect("size knob presented");
        rt.pointer_down(sx + sw * 0.5, sy + sh * 0.5);
        rt.pointer_move(sx + sw * 0.8, sy + sh * 0.5);
        rt.pointer_up(sx + sw * 0.8, sy + sh * 0.5);
        frames(&mut rt, 2);
        let moved = danmaku::DanmakuStyle::read(&rt.state.settings.danmaku_style);
        assert!(moved.size > 1.2, "drag moved the Size knob: {}", moved.size);
        assert!(!rt.elements().iter().any(|e| e.key.as_deref() == Some("danmaku-reset") && e.disabled));
        assert!(rt.state.danmaku_preview_probe().1);
        // The Lanes range handle moves the nearest edge and keeps the band.
        let ([bx, by, bw, bh], _) = rt.presented("danmaku-band").expect("band knob presented");
        let px = bx + 7.0 + (bw - 14.0) * 0.7;
        rt.pointer_down(px, by + bh * 0.5);
        rt.pointer_move(px, by + bh * 0.5);
        rt.pointer_up(px, by + bh * 0.5);
        frames(&mut rt, 2);
        let band = danmaku::DanmakuStyle::read(&rt.state.settings.danmaku_style);
        assert!(band.band_bottom > 0.55, "band bottom dragged: {}", band.band_bottom);
        assert!(band.band_bottom - band.band_top >= 0.05);
        // Reset look restores every default and disables itself again.
        tap(&mut rt, "danmaku-reset");
        frames(&mut rt, 2);
        assert_eq!(
            danmaku::DanmakuStyle::read(&rt.state.settings.danmaku_style),
            danmaku::DanmakuStyle::default()
        );
        assert!(rt.elements().iter().any(|e| e.key.as_deref() == Some("danmaku-reset") && e.disabled));
        // Resting (the 16 s timer is covered in the danmaku unit tests)
        // shows Play preview, which resumes the sample stream.
        rt.update(|s, _tx| s.danmaku_preview_force_rest());
        frames(&mut rt, 1);
        assert!(!rt.state.danmaku_preview_probe().1, "resting shows Play preview");
        let before_play = rt.state.danmaku_preview_probe().2;
        tap(&mut rt, "danmaku-preview-play");
        let after = rt.state.danmaku_preview_probe();
        assert!(after.1, "Play preview plays again");
        assert!(after.2 > before_play, "Play preview sends a line at once");
    }

    #[test]
    fn feed_chat_and_nudge_pop_toasts_through_the_policy() {
        use starsync_core::{ChatNotice, FeedMessage, NudgeNotice};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.state.audio_flag = false;
        let mut sink = sync::coordinator::FakePlayer::default();
        let mut feed = |rt: &mut Runtime<State>, msg: starsync_core::ServerMsg| {
            rt.state
                .sync
                .as_mut()
                .unwrap()
                .coord
                .on_server_msg(&msg, sync::now_ms(), &mut sink);
        };
        // A join pops a toast (and would play the join sound with audio on).
        feed(
            &mut rt,
            starsync_core::ServerMsg::Feed(FeedMessage {
                seq: 9,
                actor: "Zed".to_owned(),
                actor_id: Some("m9".to_owned()),
                action: "join".to_owned(),
                ..FeedMessage::default()
            }),
        );
        rt.frame(0.05);
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Zed joined"),
            "join toast through the drain"
        );
        // Incoming chat pops up as a toast (All mode, panel closed).
        feed(
            &mut rt,
            starsync_core::ServerMsg::Chat(ChatNotice {
                text: "hello room".to_owned(),
                from: "Bob".to_owned(),
                from_id: "m2".to_owned(),
                ..ChatNotice::default()
            }),
        );
        rt.frame(0.05);
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Bob: hello room"),
            "chat popup toast"
        );
        // With the panel open (focused window) chat does not pop up.
        rt.state.toggle_chat();
        rt.state.toasts.clear();
        feed(
            &mut rt,
            starsync_core::ServerMsg::Chat(ChatNotice {
                text: "read in the panel".to_owned(),
                from: "Bob".to_owned(),
                from_id: "m2".to_owned(),
                ..ChatNotice::default()
            }),
        );
        rt.frame(0.05);
        assert!(rt.state.toasts.current().is_none(), "open chat suppresses the pop-up");
        // A nudge pops a toast even with chat open.
        feed(
            &mut rt,
            starsync_core::ServerMsg::Nudge(NudgeNotice {
                name: "Bob".to_owned(),
                ..NudgeNotice::default()
            }),
        );
        rt.frame(0.05);
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Bob nudged you"),
            "nudge toast + sound + attention path"
        );
        // MemberCantPlay detector: once per new error.
        rt.state.toasts.clear();
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().unwrap();
        st.members[1].error = Some("Not allowed (403)".to_owned());
        rt.state.sync.as_mut().unwrap().coord.on_server_msg(
            &starsync_core::ServerMsg::State(st.clone()),
            sync::now_ms(),
            &mut sink,
        );
        rt.frame(0.05);
        assert_eq!(
            rt.state.toasts.current().map(|t| t.text.as_str()),
            Some("Bob can't play this: Not allowed (403)"),
            "member error detector toasts once"
        );
        rt.state.toasts.clear();
        rt.state.sync.as_mut().unwrap().coord.on_server_msg(
            &starsync_core::ServerMsg::State(st),
            sync::now_ms(),
            &mut sink,
        );
        rt.frame(0.05);
        assert!(rt.state.toasts.current().is_none(), "same error does not re-toast");
    }

    #[test]
    fn start_card_title_is_bounded_and_truncated() {
        use starsync_core::{Media, ServerMsg};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let long_title = "The Very Long Series Title That Keeps Going Well Past The Card Edge ".repeat(4);
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 10;
        st.media_id += 1;
        st.position = 0.0;
        st.transport = "held".to_owned();
        st.media = Some(Media {
            name: "Ep 06.mkv".to_owned(),
            url: Some("https://example.org/ep06.mkv".to_owned()),
            duration: 100.0,
            ref_: Some(serde_json::json!({
                "kind": "episode",
                "title": long_title,
                "season": 1,
                "ep": 1,
            })),
            ..Media::default()
        });
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        frames(&mut rt, 5);
        assert!(rt.state.start_card_showing(), "start card visible before playback");
        let ([bx, by, bw, bh], _) = rt.presented("start-banner").expect("start banner");
        let els = rt.elements();
        let title = els
            .iter()
            .find(|e| e.key.as_deref() == Some("start-card-title"))
            .expect("start card title");
        let title_right = title.rect[0] + title.rect[2];
        let card_right = bx + bw;
        assert!(
            title.rect[0] >= bx - 0.5 && title_right <= card_right + 0.5,
            "title inside card: title {:?} card {:?}",
            title.rect,
            [bx, by, bw, bh]
        );
        let style = title.text_style.as_ref().expect("title style");
        assert!(title.wrap, "title wraps");
        assert!(title.truncate, "max_lines marks truncate");
        assert!(title.text_cut, "long title ellipsized");
        let max_h = style.line_height * 2.0 + 0.75;
        assert!(
            title.rect[3] <= max_h,
            "title clamped to 2 lines: rect {:?} max {max_h}",
            title.rect
        );
        let ep = els
            .iter()
            .find(|e| e.key.as_deref() == Some("start-card-episode"))
            .expect("start card episode");
        assert!(
            ep.rect[0] >= bx - 0.5 && ep.rect[0] + ep.rect[2] <= card_right + 0.5,
            "episode inside card: {:?}",
            ep.rect
        );
        assert!(ep.truncate, "episode is single-line truncated");
        assert!(rt.find("start-card-backdrop-hgrad").is_some(), "left title gradient layer");
        assert!(rt.find("start-card-backdrop-vgrad").is_some(), "vertical scrim layer");
    }

    #[test]
    fn mini_player_backdrop_before_first_frame_and_art_choice() {
        use starsync_core::ServerMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        tap(&mut rt, "tab-library");
        frames(&mut rt, 30);
        assert!(rt.find("mini-player").is_some(), "mini mounted");
        assert!(rt.find("mini-video").is_none(), "no decoded frame yet");
        let cache = rune::ImageCache::new(std::sync::Arc::new(|| {}));
        let poster = cache.load_scaled(solid_png(8, 12, [220, 20, 20, 255]), 320.0, 1.0);
        poster.wait().expect("poster decodes");
        rt.update(|s, _tx| {
            s.art_images.insert("posterhash".to_owned(), poster);
        });
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 20;
        st.media.as_mut().expect("media").art = Some(serde_json::json!({"poster": "posterhash"}));
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        frames(&mut rt, 20);
        assert!(rt.find("mini-backdrop").is_some(), "start-card backdrop behind mini");
        let els = rt.elements();
        let poster_layer = els
            .iter()
            .find(|e| e.key.as_deref() == Some("mini-backdrop-img"))
            .expect("poster backdrop layer");
        assert!(
            (poster_layer.opacity - 0.5).abs() <= 0.02,
            "poster backdrop dimmed 0.5: {}",
            poster_layer.opacity
        );
        let ([mx, my, mw, mh], _) = rt.presented("mini-player").expect("mini");
        let mini_contains = |r: [f32; 4]| {
            r[0] >= mx - 1.0
                && r[1] >= my - 1.0
                && r[0] + r[2] <= mx + mw + 1.0
                && r[1] + r[3] <= my + mh + 1.0
        };
        let snap = rt.frame_snapshot(1.0 / 60.0).snapshot;
        let poster_pixels = snap.commands.iter().any(|cmd| {
            matches!(
                cmd,
                rune::PaintCommand::Image { rect, size_px, rgba8, .. }
                    if mini_contains(*rect)
                        && size_px[0] > 0
                        && size_px[1] > 0
                        && rgba8.starts_with(&[220, 20, 20, 255])
            )
        });
        assert!(poster_pixels, "poster pixels present inside the mini box");

        let banner = cache.load_scaled(solid_png(16, 9, [20, 220, 20, 255]), 320.0, 1.0);
        banner.wait().expect("banner decodes");
        rt.update(|s, _tx| {
            s.art_images.insert("bannerhash".to_owned(), banner);
        });
        let mut st = rt.state.sync.as_ref().unwrap().coord.last_state().cloned().expect("state");
        st.event_id += 1;
        st.media.as_mut().expect("media").art = Some(serde_json::json!({
            "poster": "posterhash",
            "banner": "bannerhash",
        }));
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        frames(&mut rt, 20);
        let els = rt.elements();
        let banner_layer = els
            .iter()
            .find(|e| e.key.as_deref() == Some("mini-backdrop-img"))
            .expect("banner backdrop layer");
        assert!(
            (banner_layer.opacity - 1.0).abs() <= 0.02,
            "banner backdrop at full opacity: {}",
            banner_layer.opacity
        );
        let snap = rt.frame_snapshot(1.0 / 60.0).snapshot;
        let banner_pixels = snap.commands.iter().any(|cmd| {
            matches!(
                cmd,
                rune::PaintCommand::Image { rect, rgba8, .. }
                    if mini_contains(*rect)
                        && rgba8.starts_with(&[20, 220, 20, 255])
            )
        });
        assert!(banner_pixels, "banner pixels replace poster inside the mini box");
    }

    #[test]
    fn mini_player_seek_bar_stays_steady_on_hover_paint_only() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.check_live_only(false);
        tap(&mut rt, "tab-library");
        frames(&mut rt, 30);
        rt.poll = None;
        frames(&mut rt, 4);
        let opacity = |rt: &Runtime<State>, key: &str| -> f32 {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} mounted"))
                .opacity
        };
        let ([mx, my, mw, mh], _) = rt.presented("mini-player").expect("mini");
        let seek_rect = rt.presented("mini-seek").expect("seek").0;
        let track_rect = rt.presented("mini-seek-track").expect("track").0;
        let thin_rect = rt.presented("mini-thin-bar").expect("thin bar").0;
        assert!((seek_rect[3] - 16.0).abs() <= 0.5, "seek drag box kept 16pt: {seek_rect:?}");
        assert!((track_rect[3] - 3.0).abs() <= 0.5, "hover seek bar 3px (no height jump): {track_rect:?}");
        assert!(
            (track_rect[1] + track_rect[3] - (my + mh)).abs() <= 1.0,
            "hover seek bar sits on the bottom edge: {track_rect:?} mini {my}+{mh}"
        );
        assert!(
            track_rect[0] <= mx + 0.5 && track_rect[0] + track_rect[2] >= mx + mw - 0.5,
            "hover seek bar full width: {track_rect:?} mini {mx}+{mw}"
        );
        assert!((thin_rect[3] - 3.0).abs() <= 0.5, "thin bar 3px: {thin_rect:?}");
        rt.pointer_move(4.0, 300.0);
        frames(&mut rt, 20);
        assert!((opacity(&rt, "mini-thin-bar") - 1.0).abs() <= 0.02, "thin line at rest");
        let seek_rest = opacity(&rt, "mini-seek");
        assert!(seek_rest <= 0.02, "hover seek bar hidden at rest: {seek_rest}");
        rt.pointer_move(mx + mw * 0.5, my + mh * 0.5);
        frames(&mut rt, 30);
        let thin_hover = opacity(&rt, "mini-thin-bar");
        let seek_hover = opacity(&rt, "mini-seek");
        assert!((thin_hover - 1.0).abs() <= 0.02, "played fill stays visible under the hover bar: {thin_hover}");
        assert!((seek_hover - 1.0).abs() <= 0.02, "hover seek bar shown: {seek_hover}");
        let commits = rt.stats.commits;
        rt.pointer_move(mx + mw * 0.42, my + mh * 0.6);
        frames(&mut rt, 6);
        assert_eq!(rt.stats.commits, commits, "hover bar state stays paint-only");
        rt.pointer_move(4.0, 300.0);
        frames(&mut rt, 30);
        assert!(opacity(&rt, "mini-thin-bar") > 0.98, "thin line returns at rest");
        assert!(opacity(&rt, "mini-seek") < 0.02, "hover seek bar hides again");
    }

    #[test]
    fn mini_drag_tracks_banner_and_expansion_clears_drag() {
        let mut rt = online_runtime(&RecordingLink::default());
        tap(&mut rt, "tab-settings");
        rt.update(|s, _| {
            s.updater.status = demo_available_status(false);
            s.chat_open = true;
        });
        frames(&mut rt, 30);
        assert!(rt.find("settings-nav-chips").is_some());
        let ([x, y, _, _], _) = rt.presented("mini-player").unwrap();
        let ([_, top, _, _], _) = rt.presented("shell-body").unwrap();
        assert!(top > 60.);
        rt.pointer_down(x + 50., y + 60.);
        rt.frame(0.);
        rt.pointer_move(125., top + 100.);
        rt.frame(0.);
        let (_, drag_y) = rt.state.mini_pos.unwrap();
        assert!((drag_y - 40.).abs() < 1., "body-relative y {drag_y}");
        rt.pointer_up(125., top + 100.);
        frames(&mut rt, 30);
        let ([x, y, _, _], _) = rt.presented("mini-player").unwrap();
        for _ in 0..2 {
            rt.pointer_down(x + 50., y + 60.);
            rt.pointer_up(x + 50., y + 60.);
            rt.frame(0.);
        }
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Full);
        assert!(!rt.state.mini_dragging && rt.state.mini_pos.is_none());
    }

    #[test]
    fn mini_player_tab_expand_drag_close_and_leave_confirm() {
        use starsync_core::{ClientMsg, Presence, PresenceReason};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Full, "media opens full");
        assert!(rt.find("session-screen").is_some(), "full player body");
        // Tab switch while playing: the player shrinks to the mini.
        tap(&mut rt, "tab-library");
        frames(&mut rt, 30);
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Mini);
        assert!(rt.find("library-screen").is_some(), "library reachable under the mini");
        assert!(rt.find("mini-player").is_some(), "mini floats over the body");
        assert!(rt.find("mini-expand").is_some() && rt.find("mini-close").is_some());
        let ([mx, my, mw, mh], _) = rt.presented("mini-player").expect("mini presented");
        assert!((mw - 384.0).abs() < 2.0 && (mh - 216.0).abs() < 2.0, "mini is 384x216: {mw}x{mh}");
        // Drag it toward the top-left; release snaps to that corner.
        rt.pointer_down(mx + mw * 0.5, my + mh * 0.5);
        rt.frame(0.0);
        rt.pointer_move(mx - 260.0, my - 130.0);
        rt.frame(0.0);
        assert!(rt.state.mini_pos.is_some(), "dragging holds a free position");
        rt.pointer_up(mx - 260.0, my - 130.0);
        rt.frame(0.0);
        assert!(rt.state.mini_snap_from.is_some(), "release animates to the corner");
        let ([sx0, sy0, _, _], _) = rt.presented("mini-player").expect("mini presented");
        frames(&mut rt, 8);
        let ([sx1, sy1, _, _], _) = rt.presented("mini-player").expect("mini presented");
        assert!(
            (sx1 - sx0).abs() + (sy1 - sy0).abs() > 1.0,
            "mini moves during the snap: {sx0},{sy0} -> {sx1},{sy1}"
        );
        frames(&mut rt, 30);
        assert!(rt.state.mini_pos.is_none(), "release snaps");
        assert!(rt.state.mini_snap_from.is_none(), "snap animation settled");
        assert_eq!(rt.state.mini_corner, (false, false), "snapped top-left by centre");
        // Expand restores the full player.
        tap(&mut rt, "mini-expand");
        frames(&mut rt, 3);
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Full);
        assert!(rt.find("session-screen").is_some(), "full player again");
        assert!(rt.find("mini-player").is_none());
        // Back to mini, then ×: out{closed}, player closes, library stays.
        tap(&mut rt, "tab-library");
        frames(&mut rt, 3);
        tap(&mut rt, "mini-close");
        frames(&mut rt, 3);
        assert_eq!(rt.state.player_mode(), state::PlayerMode::None);
        assert!(rt.find("mini-player").is_none());
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Presence(p) if p.state == Presence::Out && p.reason == Some(PresenceReason::Closed)
            )),
            "close goes out{{closed}}: {:?}",
            rec.sent()
        );
        // Reopen via a new media (swap by another member while closed
        // would come mini; ours is close enough to check the layer
        // logic only through expand): shrink path again.
        rt.state.expand_player();
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Full);
        tap(&mut rt, "tab-settings");
        frames(&mut rt, 3);
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Mini);
        // Esc in mini asks to leave; Cancel keeps the session.
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        assert!(rt.state.leave_confirm_open, "mini Esc asks to leave");
        assert!(rt.find("confirm-leave").is_some());
        tap(&mut rt, "leave-cancel");
        assert!(!rt.state.leave_confirm_open);
        assert!(rt.state.sync.is_some(), "cancel keeps the session");
        // Esc again + Leave: bye sent, sync gone.
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        tap(&mut rt, "confirm-leave");
        frames(&mut rt, 3);
        assert!(rec.sent().contains(&ClientMsg::Bye), "leave sent bye: {:?}", rec.sent());
        assert!(rt.state.sync.is_none());
    }

    #[test]
    fn problem_prompt_cancel_and_escape_discard_only_the_player_draft() {
        let mut rt = session_runtime();
        rt.state.diag_note = rune::TextEdit::new("Settings draft");
        for cancel in [true, false] {
            tap(&mut rt, "controls-more");
            tap(&mut rt, "more-mark-problem");
            rt.key(rune::KeyEvent::from(rune::Key::Text("x".repeat(240))));
            rt.frame(0.);
            assert_eq!(rt.state.problem_draft.text.len(), 200);
            if cancel {
                tap(&mut rt, "mark-problem-cancel");
            } else {
                rt.key(rune::KeyEvent::from(rune::Key::Escape));
                frames(&mut rt, 2);
            }
            assert!(!rt.state.problem_open);
            assert!(rt.state.problem_draft.text.is_empty());
            assert_eq!(rt.state.diag_note.text, "Settings draft");
            assert!(!rt.state.diag_ring.text().contains("PROBLEM MARKED"));
            assert!(rt.find("video-area").is_some());
        }
    }

    #[test]
    fn diag_upload_posts_gzip_batch_to_loopback_stub() {
        use std::io::{Read as _, Write as _};
        // One-shot HTTP stub: capture the request, answer 204.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<(String, Vec<u8>)>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut raw: Vec<u8> = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "stub got no request bytes");
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let len: usize = head
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                .unwrap();
            while raw.len() < header_end + len {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "stub body truncated");
                raw.extend_from_slice(&buf[..n]);
            }
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
            let _ = stream.flush();
            tx.send((head, raw[header_end..header_end + len].to_vec())).unwrap();
        });

        let mut rt = online_runtime(&RecordingLink::default());
        rt.state.settings.share_diagnostics = true;
        rt.state.diag("connecting with password=hunter2secret");
        tap(&mut rt, "controls-more");
        tap(&mut rt, "more-mark-problem");
        for ch in "  the glitch  ".chars() {
            rt.key(rune::KeyEvent::from(rune::Key::Text(ch.to_string())));
        }
        rt.key(rune::KeyEvent::from(rune::Key::Enter));
        frames(&mut rt, 2);
        let s = &mut rt.state;
        assert!(!s.problem_open);
        assert!(s.diag_ring.text().contains("*** PROBLEM MARKED: the glitch ***"));
        let target = state::diag::DiagTarget {
            base: format!("http://127.0.0.1:{port}"),
            token: "tok123".to_owned(),
            offset_ms: 0,
        };
        let now = sync::now_ms();
        let ok = s
            .diag_uploader
            .flush(now, Some(&target), &mut |url, body| state::diag::post_diag(url, body));
        assert!(ok, "stub accepted the batch");
        let (head, body) = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        server.join().unwrap();
        assert!(head.starts_with("POST /l/default/tok123"), "request line: {head}");
        assert!(head.to_ascii_lowercase().contains("content-type: application/gzip"), "gzip content type: {head}");
        let json: serde_json::Value =
            serde_json::from_str(&state::diag::gunzip_batch(&body)).expect("gzip of JSON");
        assert!(json["lines"].as_array().unwrap().iter().any(|line|
            line["m"].as_str().is_some_and(|m| m.contains("password=***"))
        ), "redacted on the wire");
        assert!(!json.to_string().contains("hunter2secret"), "secret never sent");
        assert_eq!(json["marks"][0]["note"], "the glitch");
        assert!(json["v"].as_str().unwrap().starts_with("Starsync "), "version sent: {json}");
    }

    #[test]
    fn zen_browser_can_be_selected_in_settings() {
        // Fresh settings window so playback from the video picker does
        // not leave a floating mini player over the profile controls.
        let mut rt = library_runtime(fake_library());
        let profile = tempfile::tempdir().unwrap();
        rt.state.settings = state::settings::ConnectSettings::load(profile.path().join("settings.txt"));
        tap(&mut rt, "tab-settings");
        tap(&mut rt, "settings-library");
        frames(&mut rt, 40);
        tap(&mut rt, "ytdlp-cookies-browser");
        // The expanded picker may extend below the 720pt viewport,
        // especially with linked accounts or extra Jellyfin settings.
        rt.set_wheel_glide(false);
        for _ in 0..6 {
            if rt.find("cookies-browser-use").is_some_and(|(_,y)| y < 690.0) {
                break;
            }
            rt.wheel(400.0, 150.0, -180.0);
            frames(&mut rt, 12);
        }
        tap(&mut rt, "cookies-browser-pick");
        assert_eq!(rt.state.cookies_browser_pick, "zen");
        rt.state.cookies_profile_text = rune::TextEdit::new(profile.path().to_str().unwrap());
        tap(&mut rt, "cookies-browser-use");
        assert_eq!(rt.state.settings.ytdlp_cookies_browser, "zen");
        assert!(rt.state.settings.ytdlp_cookies_file.is_empty());
        state::settings::flush_persist_worker();
        let saved = state::settings::ConnectSettings::load(profile.path().join("settings.txt"));
        assert_eq!(saved.ytdlp_cookies_browser, "zen");
        let store = crate::media::cookies::YtDlpCookies::new(profile.path().join("yt-dlp"));
        assert!(matches!(store.read(), Some(starsync_core::cookies::CookieSource::Browser(b)) if b.browser == "zen"));
        let source = profile.path().join("export.txt");
        std::fs::write(&source, "example.test\tFALSE\t/\tTRUE\t0\tlang\tfr\n").unwrap();
        rt.state.on_cookies_file_picked(&source);
        rt.state.wait_cookie_import();
        rt.state.save_cookies_browser("zen", profile.path().join("missing").to_str().unwrap());
        assert!(rt.state.cookies_error.is_some());
        assert!(matches!(store.read(), Some(starsync_core::cookies::CookieSource::File(_))));
    }

    /// Parity-1 file-dialog audit: every picker button must ask for
    /// a dialog through its real press handler and apply the answer
    /// (the windowed failure was the missing `native-file-dialog`
    /// feature: the pin presenter answered Err and the callbacks
    /// swallowed it silently).
    #[test]
    fn file_dialog_buttons_drive_state_through_real_presses() {
        // Files → Browse… plays the picked file.
        let mut rt = library_runtime(fake_library());
        tap(&mut rt, "source-files");
        tap(&mut rt, "files-browse");
        assert!(
            rt.state.diagnostics_text().contains("file dialog request: Pick a video"),
            "dialog request leaves a diag line (P0-2)"
        );
        let (kind, options) = rt.file_dialog().expect("Browse asked for a file dialog");
        assert_eq!(format!("{kind:?}"), "Open");
        assert_eq!(options.title, "Pick a video");
        let dir = std::env::temp_dir().join("starsync-parity-dialog-test");
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("picked.mkv");
        std::fs::write(&video, b"not really a video").unwrap();

        // A second request while one is open answers Err (the pin's
        // busy rule) — the callback toasts instead of dying silent.
        tap(&mut rt, "files-browse");
        assert!(rt.file_dialog().is_some(), "first dialog open");
        tap(&mut rt, "files-browse");
        frames(&mut rt, 4);
        let toast = rt.state.toasts.current().map(|t| t.text.clone()).unwrap_or_default();
        assert!(toast.contains("Couldn't open the file picker"), "busy dialog toasts: {toast}");
        // Cancel is silent (Dart): resolve the open one with None,
        // then pick for real on a fresh press.
        rt.resolve_file_dialog(None).unwrap();
        frames(&mut rt, 3);
        tap(&mut rt, "files-browse");
        rt.resolve_file_dialog(Some(video.clone())).unwrap();
        frames(&mut rt, 4);
        assert!(
            rt.state.settings.recent_files.iter().any(|p| p == &video.to_string_lossy().into_owned()),
            "picked file plays (recent recorded): {:?}",
            rt.state.settings.recent_files
        );
        assert!(rt.state.files_error.is_none(), "no error note: {:?}", rt.state.files_error);

        // Settings → Party → Change picture sets the avatar.
        {
            use image::ImageEncoder;
            let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([200, 30, 90, 255]));
            let mut png = Vec::new();
            image::codecs::png::PngEncoder::new(&mut png)
                .write_image(img.as_raw(), 8, 8, image::ExtendedColorType::Rgba8)
                .unwrap();
            let pic = dir.join("me.png");
            std::fs::write(&pic, png).unwrap();
            tap(&mut rt, "tab-settings");
            tap(&mut rt, "settings-party");
            tap(&mut rt, "profile-picture");
            assert!(rt.find("picture-picker").is_some(), "the app's crop picker opens at once");
            tap(&mut rt, "picture-browse");
            let (_, options) = rt.file_dialog().expect("Browse asked for a dialog");
            assert_eq!(options.title, "Pick a picture");
            rt.resolve_file_dialog(Some(pic)).unwrap();
            wait_picture_preview(&mut rt);
            assert!(rt.find("picture-editor").is_some(), "picked picture loads into the crop editor");
            tap(&mut rt, "picture-use");
            finish_picture_crop(&mut rt);
            assert!(!rt.state.settings.avatar_png_b64.is_empty(), "avatar stored from the picked file");
            assert!(rt.find("profile-remove-picture").is_some(), "picture row now offers Remove");
        }

        // Settings → Library & accounts → cookies From a file… imports
        // into the private store and shows the site-grouped summary.
        rt.state.cookies_dir = Some(dir.join("data").join("yt-dlp"));
        tap(&mut rt, "settings-library");
        tap(&mut rt, "ytdlp-cookies-file");
        let (_, options) = rt.file_dialog().expect("cookies press asked for a dialog");
        assert!(options.title.contains("cookies"), "cookies dialog: {}", options.title);
        let cookies = dir.join("cookies.txt");
        std::fs::write(
            &cookies,
            "# Netscape HTTP Cookie File\n.bilibili.com\tTRUE\t/\tTRUE\t1893456000\tSESSDATA\ts\n.accounts.google.com\tTRUE\t/\tFALSE\t1893456000\tSID\tg\n",
        )
        .unwrap();
        rt.resolve_file_dialog(Some(cookies.clone())).unwrap();
        frames(&mut rt, 4);
        let private = dir.join("data").join("yt-dlp").join("cookies.txt");
        assert_eq!(rt.state.settings.ytdlp_cookies_file, private.to_string_lossy().into_owned());
        assert_eq!(
            rt.state.cookies_summary,
            "2 cookies for bilibili.com, youtube.com",
            "site-grouped summary from the private copy"
        );
        assert!(private.exists(), "picked file converted to private copy");
        assert!(rt.state.cookies_error.is_none());
        // A bad export shows Dart's error line and keeps the old source.
        let bad = dir.join("bad-cookies.json");
        std::fs::write(&bad, "[{").unwrap();
        tap(&mut rt, "ytdlp-cookies-file");
        rt.resolve_file_dialog(Some(bad)).unwrap();
        frames(&mut rt, 4);
        assert_eq!(
            rt.state.cookies_error.as_deref(),
            Some("Can't read that file: not valid JSON")
        );
        assert!(rt.find("ytdlp-cookies-error").is_some(), "error row rendered");
        assert_eq!(rt.state.cookies_summary, "2 cookies for bilibili.com, youtube.com");

        // Settings → Player → Picture → More → Add .glsl files.
        // (Rebuild taller: the page scroll offset carried from the
        // Party page can leave the fold below the 720pt viewport.)
        let state = std::mem::replace(&mut rt.state, State::default());
        let env2 = Env { system_dark: true, scale: 1.0 };
        let mut rt2 = Runtime::new(state, view::view, (1600.0, 1100.0), env2);
        rt2.poll = Some(poll);
        rt2.on_key = Some(on_key);
        rt2.frame(0.0);
        let mut rt = rt2;
        tap(&mut rt, "settings-player");
        assert!(rt.find("settings-fold-picture-more").is_some(), "picture More fold header mounted");
        tap(&mut rt, "settings-fold-picture-more");
        frames(&mut rt, 60);
        assert!(rt.find("add-shaders").is_some(), "shader add button mounted after unfolding");
        tap(&mut rt, "add-shaders");
        let (_, options) = rt.file_dialog().expect("shader press asked for a dialog");
        assert_eq!(options.title, "Pick mpv GLSL shaders");
        assert!(rt.file_dialog_multiple(), "shader dialog is multi-select");
        let glsl = dir.join("mine.glsl");
        std::fs::write(&glsl, "// shader\n").unwrap();
        rt.resolve_file_dialog_files(Some(vec![glsl.clone()])).unwrap();
        frames(&mut rt, 4);
        assert!(
            rt.state.settings.custom_shaders.iter().any(|p| p == &glsl.to_string_lossy().into_owned()),
            "custom shader recorded: {:?}",
            rt.state.settings.custom_shaders
        );
    }

    #[test]
    fn quick_chat_enter_opens_and_ctrl_r_reloads() {
        let mut rt = online_runtime(&RecordingLink::default());
        // Enter opens the quick-chat box focused.
        rt.key(rune::KeyEvent::from(rune::Key::Enter));
        rt.frame(0.0);
        assert!(rt.state.quick_chat_open);
        assert!(rt.find("quick-chat-input").is_some(), "quick chat box mounted");
        // Esc closes it (preview path, field focused or not).
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        assert!(!rt.state.quick_chat_open, "Esc closes quick chat");
        // Ctrl+R reloads (no session here: a safe no-op, no panic).
        rt.state.last_player_key_at = None;
        rt.key(native_ctrl('r'));
        rt.frame(0.0);
        assert!(rt.state.last_player_key_at.is_some(), "Ctrl+R reached the reload handler");
        // '>' with nothing next: play_next is false (Dart/`<` leave
        // the key unhandled), so nothing happens.
        assert!(!rt.state.play_next(), "no next here");
        rt.key(rune::KeyEvent::from(rune::Key::Text(">".to_owned())));
        rt.frame(0.0);
    }

    #[test]
    fn skip_forward_90_needs_a_known_duration() {
        let mut rt = session_runtime();
        rt.state.position = 10.0;
        rt.state.duration = 0.0;
        rt.state.skip_forward_90(1.0);
        assert_eq!(rt.state.position, 10.0, "no known duration: no skip");
        rt.state.duration = 200.0;
        rt.state.skip_forward_90(1.0);
        assert_eq!(rt.state.position, 100.0, "+90s once the duration is known");
    }

    #[test]
    fn open_file_button_mounts_and_file_swap_sends_relay_shape() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        // The ⋯ Change video row now opens the Library tab (Dart); the
        // inline swap bar remains reachable through its state for the
        // file-swap path.
        rt.update(|s, _| s.swap_open = true);
        frames(&mut rt, 2);
        assert!(rt.find("swap-url").is_some());
        assert!(rt.find("open-file").is_some(), "the sanctioned Open file button in the swap row");
        tap(&mut rt, "open-file");
        let (_, options) = rt.file_dialog().expect("the press asked for a file dialog");
        assert_eq!(options.title, "Open file");
        rt.resolve_file_dialog(None).unwrap();
        frames(&mut rt, 2);

        let path = std::env::temp_dir().join(format!("starsync-open-file-test-{}", std::process::id()));
        std::fs::write(&path, b"clip-bytes").unwrap();
        rt.state.swap_file_path(&path);
        frames(&mut rt, 4);
        let _ = std::fs::remove_file(&path);
        let sent = rec.sent();
        let swap = sent.iter().find_map(|m| match m {
            ClientMsg::Swap(s) if s.media.name == format!("starsync-open-file-test-{}", std::process::id()) => Some(s),
            _ => None,
        });
        let swap = swap.expect("file swap sent");
        assert_eq!(swap.media.size, 10);
        assert_eq!(
            serde_json::to_value(swap.media.relay.as_ref().unwrap()).unwrap(),
            serde_json::json!({})
        );
        assert!(swap.media.url.is_none(), "a relayed file swap carries no url");
    }

    #[test]
    fn env_put_up_file_fires_once_online() {
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        // Not online/tokenless: nothing fires (a fresh State).
        let mut bare = State::default();
        bare.put_up_pending = Some("/media/clip.mp4".to_owned());
        bare.swap_file_path(std::path::Path::new("/media/clip.mp4"));
        assert!(bare.put_up_pending.is_some(), "still pending without a session");
        bare.put_up_file_if_ready();
        assert!(bare.put_up_pending.is_some(), "not fired before welcome");

        let path = std::env::temp_dir().join(format!("starsync-putup-test-{}", std::process::id()));
        std::fs::write(&path, b"putup").unwrap();
        rt.state.put_up_pending = Some(path.to_string_lossy().into_owned());
        rt.state.put_up_file_if_ready();
        assert!(rt.state.put_up_pending.is_none(), "fired once");
        frames(&mut rt, 4);
        let _ = std::fs::remove_file(&path);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Swap(s) if s.media.relay.is_some() && s.media.url.is_none()
            )),
            "relayed put-up swap sent: {:?}",
            rec.sent()
        );
    }

    #[test]
    fn change_video_with_others_present_probes_and_swaps_relayed() {
        // Others are present in online_runtime, so Dart's picker
        // default applies: through me. The link is probed first
        // (scripted here), then goes up relayed with no url.
        use media::{ProbedLink, ProbedTrack};
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.state.sync.as_mut().unwrap().opener = Box::new(media::FakeOpener::new().outcome_probed(
            "https://example.org/new-ep.mkv",
            ProbedLink {
                title: "new-ep.mkv".to_owned(),
                uploader: String::new(),
                duration: None,
                is_live: false,
                is_page: true,
                thumbnail: None,
                tracks: vec![ProbedTrack {
                    kind: String::new(),
                    url: "https://example.org/new-ep.mkv".to_owned(),
                    headers: vec![],
                    chunk_size: None,
                    size: Some(10),
                    pieces: None,
                }],
            },
        ));
        rt.update(|s, _| s.swap_open = true);
        frames(&mut rt, 2);
        assert!(rt.find("swap-url").is_some());
        rt.state.swap_url_text = rune::TextEdit::new("https://example.org/new-ep.mkv");
        tap(&mut rt, "swap-open");
        frames(&mut rt, 6);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Swap(s)
                    if s.media.url.is_none()
                        && s.media.relay.is_some()
                        && s.media.name == "new-ep.mkv"
                        && s.media.size == 10
            )),
            "relayed swap sent after the probe: {:?}",
            rec.sent()
        );
    }

    #[test]
    fn probe_failure_sends_no_swap_and_live_goes_direct() {
        use media::{ProbedLink, ProbedTrack};
        use starsync_core::ClientMsg;
        // Failure: no swap, plain-words note (Dart returns the error).
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.state.sync.as_mut().unwrap().opener = Box::new(
            media::FakeOpener::new()
                .outcome_probe_failed("https://site/watch", "Not a video page yt-dlp knows"),
        );
        rt.state.swap_url_text = rune::TextEdit::new("https://site/watch");
        rt.state.submit_swap();
        frames(&mut rt, 4);
        assert!(
            !rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(_))),
            "no swap on probe failure: {:?}",
            rec.sent()
        );
        assert!(
            rt.state
                .source_note
                .as_deref()
                .is_some_and(|n| n.contains("cannot pass this on")),
            "note: {:?}",
            rt.state.source_note
        );

        // Live: direct swap with the URL, never relayed.
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.state.sync.as_mut().unwrap().opener = Box::new(media::FakeOpener::new().outcome_probed(
            "https://site/live",
            ProbedLink {
                title: "Live".to_owned(),
                uploader: String::new(),
                duration: None,
                is_live: true,
                is_page: true,
                thumbnail: None,
                tracks: vec![ProbedTrack {
                    kind: "video".to_owned(),
                    url: "https://cdn/live".to_owned(),
                    headers: vec![],
                    chunk_size: None,
                    size: None,
                    pieces: None,
                }],
            },
        ));
        rt.state.swap_url_text = rune::TextEdit::new("https://site/live");
        rt.state.submit_swap();
        frames(&mut rt, 4);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Swap(s) if s.media.url.as_deref() == Some("https://site/live")
            )),
            "live went direct: {:?}",
            rec.sent()
        );
    }

    #[test]
    fn link_mode_picker_and_swap_shapes_per_mode() {
        use media::{ProbedLink, ProbedTrack};
        use starsync_core::{ClientMsg, LinkRelay};
        // Picker mounts in the Link tab with others present; Other
        // ways reveals Direct/Server; picking Server selects it.
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        tap(&mut rt, "tab-library");
        frames(&mut rt, 6);
        tap(&mut rt, "source-link");
        assert!(rt.find("link-mode-me").is_some(), "Through me card mounted");
        assert!(rt.find("link-mode-direct").is_none(), "others folded away");
        tap(&mut rt, "link-other-ways");
        frames(&mut rt, 3);
        assert!(rt.find("link-mode-direct").is_some(), "Everyone fetches it card");
        assert!(rt.find("link-mode-server").is_some(), "Server fetches it card");
        tap(&mut rt, "link-mode-direct");
        assert_eq!(rt.state.link_relay, LinkRelay::Direct, "picker selects Direct");
        // The mini player overlays the card's centre in this
        // runtime; tap its visible left strip.
        let r = element_rect(&rt, "link-mode-server").expect("server card rect");
        rt.pointer_down(r[0] + 16.0, r[1] + r[3] * 0.5);
        rt.pointer_up(r[0] + 16.0, r[1] + r[3] * 0.5);
        frames(&mut rt, 4);
        assert_eq!(rt.state.link_relay, LinkRelay::Server, "picker selects Server");
        assert!(rt.find("link-mode-help").is_some(), "mode help line mounted");

        let probed = |rt: &mut Runtime<State>| {
            rt.state.sync.as_mut().unwrap().opener = Box::new(media::FakeOpener::new().outcome_probed(
                "https://example.org/clip.mkv",
                ProbedLink {
                    title: "clip.mkv".to_owned(),
                    uploader: String::new(),
                    duration: None,
                    is_live: false,
                    is_page: true,
                    thumbnail: None,
                    tracks: vec![ProbedTrack {
                        kind: "video".to_owned(),
                        url: "https://example.org/clip.mkv".to_owned(),
                        headers: vec![],
                        chunk_size: None,
                        size: Some(42),
                        pieces: None,
                    }],
                },
            ));
        };
        // Direct: the URL goes up as-is, no relay.
        let mut rt = online_runtime(&rec);
        probed(&mut rt);
        rt.state.link_relay = LinkRelay::Direct;
        rt.state.swap_url_text = rune::TextEdit::new("https://example.org/clip.mkv");
        rt.state.submit_swap();
        frames(&mut rt, 4);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Swap(s) if s.media.url.as_deref() == Some("https://example.org/clip.mkv") && s.media.relay.is_none()
            )),
            "direct swap shape: {:?}",
            rec.sent()
        );
        // Server: url + relay:{fetch:true}, probed name/size.
        let mut rt = online_runtime(&rec);
        probed(&mut rt);
        rt.state.link_relay = LinkRelay::Server;
        rt.state.swap_url_text = rune::TextEdit::new("https://example.org/clip.mkv");
        rt.state.submit_swap();
        frames(&mut rt, 4);
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Swap(s)
                    if s.media.url.as_deref() == Some("https://example.org/clip.mkv")
                        && s.media.relay.as_ref().is_some_and(|r| r.fetch && !r.live)
                        && s.media.name == "clip.mkv"
                        && s.media.size == 42
            )),
            "server-fetch swap shape: {:?}",
            rec.sent()
        );
    }

    #[test]
    fn server_fetch_queue_add_refused_on_open_server() {
        use media::{ProbedLink, ProbedTrack};
        use starsync_core::{ClientMsg, LinkRelay};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        // Open server: no password on the dial.
        rt.state.sync.as_mut().unwrap().conn.set_secret_for_test("");
        assert!(!rt.state.server_has_password());
        rt.state.sync.as_mut().unwrap().opener = Box::new(media::FakeOpener::new().outcome_probed(
            "https://example.org/clip.mkv",
            ProbedLink {
                title: "clip.mkv".to_owned(),
                uploader: String::new(),
                duration: None,
                is_live: false,
                is_page: true,
                thumbnail: None,
                tracks: vec![ProbedTrack {
                    kind: "video".to_owned(),
                    url: "https://example.org/clip.mkv".to_owned(),
                    headers: vec![],
                    chunk_size: None,
                    size: Some(42),
                    pieces: None,
                }],
            },
        ));
        let now = 100.0;
        rt.state
            .add_link_to_queue_mode("https://example.org/clip.mkv", false, now, LinkRelay::Server)
            .unwrap();
        frames(&mut rt, 4);
        assert_eq!(
            rt.state.queue_add_note.as_deref(),
            Some("server fetch needs a server password"),
            "plain-words refusal on the panel"
        );
        assert!(
            !rec.sent().iter().any(|m| matches!(m, ClientMsg::Queue(_))),
            "nothing queued to the open server: {:?}",
            rec.sent()
        );
        // With a password the same add queues as Server-fetch.
        rt.state.sync.as_mut().unwrap().conn.set_secret_for_test("pw");
        rt.state
            .add_link_to_queue_mode("https://example.org/clip.mkv", false, now, LinkRelay::Server)
            .unwrap();
        frames(&mut rt, 4);
        assert!(rt.state.queue_add_note.is_none(), "no refusal with a password");
        assert!(
            rec.sent().iter().any(|m| matches!(
                m,
                ClientMsg::Queue(q) if q.op == "add" && q.item.as_ref().is_some_and(|i| i.how == starsync_core::QueueHow::Server && i.media.url.as_deref() == Some("https://example.org/clip.mkv"))
            )),
            "server-fetch queue item sent: {:?}",
            rec.sent()
        );
    }

    // -- Jellyfin link swaps + env-seeded auth ---------------------------

    const JF_SID: &str = "a3c3646f1fc722c7a34e0e47e5450b05";
    const JF_ITEM: &str = "a43e1cfa5013da4ea9323c2ebdc22c3c";

    #[test]
    fn jellyfin_link_with_server_id_goes_up_as_ref_not_url() {
        // Dart mediaForLink: a recognised Jellyfin link with its
        // ServerId in the URL becomes a ref swap (relayed by this
        // member), never the URL — even with others present (the
        // through-me probe would run for a plain link).
        use starsync_core::ClientMsg;
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.state.swap_url_text = rune::TextEdit::new(&format!(
            "https://jelly.example.com/web/#/details?id={JF_ITEM}&serverId={JF_SID}"
        ));
        rt.state.submit_swap();
        frames(&mut rt, 4);
        let sent = rec.sent();
        let swap = sent
            .iter()
            .find_map(|m| match m {
                ClientMsg::Swap(s) if s.media.jellyfin.is_some() => Some(s),
                _ => None,
            })
            .expect("jellyfin ref swap sent");
        let ref_ = swap.media.jellyfin.as_ref().unwrap();
        assert_eq!(ref_.server_id, JF_SID);
        assert_eq!(ref_.item_id, JF_ITEM);
        assert_eq!(swap.media.url, None, "the link itself never goes up");
        assert!(swap.media.relay.is_some(), "relayed by this member");
        assert!(
            !sent.iter().any(|m| matches!(m, ClientMsg::Swap(s) if s.media.url.is_some())),
            "no plain-link swap: {sent:?}"
        );
    }

    /// One-route loopback stub for the probe/auth tests: answers
    /// every request with [status]/[payload], recording heads.
    fn jf_test_stub(status: u16, payload: &'static str) -> (String, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        use std::io::{BufRead, BufReader, Read as _, Write as _};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            while !thread_stop.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut head = String::new();
                        loop {
                            let mut line = String::new();
                            match reader.read_line(&mut line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let done = line == "\r\n" || line == "\n";
                                    head.push_str(&line);
                                    if done {
                                        break;
                                    }
                                }
                            }
                        }
                        let mut length = 0usize;
                        for line in head.lines() {
                            if line.to_ascii_lowercase().starts_with("content-length:") {
                                length = line.split(':').nth(1).unwrap_or("0").trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; length.min(1 << 16)];
                        if !body.is_empty() {
                            let _ = reader.read_exact(&mut body);
                        }
                        let response = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}"), stop)
    }

    #[test]
    fn jellyfin_failed_unwatched_restores_season_children() {
        use crate::state::library::{BrowseRoute, SeriesPageState};
        use crate::state::menu::JellyfinAction;
        use starsync_core::JellyfinItem;

        let mut s = State::default();
        let season = JellyfinItem {
            item_type: "Season".into(),
            id: "season".into(),
            ..Default::default()
        };
        let mut episode = JellyfinItem {
            id: "ep".into(),
            season_id: Some(season.id.clone()),
            ..Default::default()
        };
        episode.user_data.play_count = 3;
        episode.user_data.played = true;
        episode.user_data.playback_position_ticks = 55;
        let mut page = SeriesPageState::new("srv".into(), Default::default(), None);
        page.episodes.push(episode);
        s.browse_stack.push(BrowseRoute::Series(page));
        s.details_mark_pending = Some((season.clone(), Default::default()));
        s.mark_item("srv", &season, false);
        assert!(!s.series_page().unwrap().episodes[0].user_data.played);
        let error = crate::jellyfin::client::JellyfinError::new("failed", None);
        assert!(s.apply_mark_result("season", false, Err(error)));
        let data = &s.series_page().unwrap().episodes[0].user_data;
        assert!(data.played);
        assert_eq!(data.play_count, 3);
        assert_eq!(data.playback_position_ticks, 55);
        assert_eq!(s.details_action_retry.unwrap().0, JellyfinAction::MarkUnwatched);
    }

    #[test]
    fn jellyfin_uncached_series_queue_resolves_episode_and_preserves_placement() {
        use crate::state::menu::JellyfinAction;
        use starsync_core::ClientMsg;
        let (base, stop) = jf_test_stub(200, r#"{"Id":"series1","Type":"Series","Items":[{"Id":"ep9","Name":"Pilot","Type":"Episode"}]}"#);
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.update(|s, tx| {
            s.library_fake = None;
            s.details = None;
            let mut store = jellyfin::AccountsStore::ephemeral();
            store.upsert(jellyfin::JellyfinAccount {
                server_id: "srv1".into(), server_name: "Test".into(), server_version: String::new(),
                urls: vec![base], user_id: "u".into(), user_name: "test".into(),
                user_image_tag: None, token: "T".into(), expired: false,
            });
            s.jellyfin_accounts = Some(std::sync::Arc::new(std::sync::Mutex::new(store)));
            s.jellyfin_service = Some(jellyfin::JellyfinService::new(std::sync::Arc::new(|| {})));
            let series = fake_library().details.item;
            for action in [JellyfinAction::AddToQueue, JellyfinAction::PlayNext] {
                s.run_jellyfin_action("srv1", &series, action, tx.clock(), tx);
            }
            assert_eq!(s.jf_playable.len(), 2);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !rt.state.jf_playable.is_empty() && std::time::Instant::now() < deadline {
            frames(&mut rt, 2);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        frames(&mut rt, 2);
        stop.store(true, std::sync::atomic::Ordering::Release);
        let picks: Vec<_> = rec.sent().into_iter().filter_map(|m| match m {
            ClientMsg::Queue(q) => Some((q.item?.media.jellyfin?.item_id, q.at?)),
            _ => None,
        }).collect();
        assert_eq!(picks, vec![("ep9".into(), "end".into()), ("ep9".into(), "next".into())]);
    }

    #[test]
    fn jellyfin_link_without_server_id_probes_public_info() {
        // Dart mediaForLink: no ServerId in the link -> probe
        // /System/Info/Public on the link's host (6 s timeout),
        // then swap as a ref with the probed id.
        use starsync_core::ClientMsg;
        let (base, stop) = jf_test_stub(
            200,
            "{\"Id\":\"a3c3646f1fc722c7a34e0e47e5450b05\",\"ServerName\":\"Example Server\",\"Version\":\"10.11.11\"}",
        );
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        rt.state.jellyfin_service = Some(jellyfin::JellyfinService::new(waker));
        rt.state.swap_url_text = rune::TextEdit::new(&format!("{base}/web/#/details?id={JF_ITEM}"));
        rt.state.submit_swap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while std::time::Instant::now() < deadline
            && !rec.sent().iter().any(|m| matches!(m, ClientMsg::Swap(s) if s.media.jellyfin.is_some()))
        {
            rt.frame(1.0 / 60.0);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let sent = rec.sent();
        let swap = sent
            .iter()
            .find_map(|m| match m {
                ClientMsg::Swap(s) if s.media.jellyfin.is_some() => Some(s),
                _ => None,
            })
            .expect("ref swap after probe");
        assert_eq!(swap.media.jellyfin.as_ref().unwrap().server_id, JF_SID);
        assert_eq!(swap.media.jellyfin.as_ref().unwrap().item_id, JF_ITEM);
        stop.store(true, std::sync::atomic::Ordering::Release);
    }

    #[test]
    fn jellyfin_link_probe_failure_falls_through_to_plain_link() {
        // Dart mediaForLink: a server that does not answer leaves
        // the plain link swap in place.
        use starsync_core::ClientMsg;
        let (base, stop) = jf_test_stub(404, "");
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        rt.state.jellyfin_service = Some(jellyfin::JellyfinService::new(waker));
        let url = format!("{base}/web/#/details?id={JF_ITEM}");
        rt.state.swap_url_text = rune::TextEdit::new(&url);
        rt.state.submit_swap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while std::time::Instant::now() < deadline && rt.state.probe_url.is_none() {
            rt.frame(1.0 / 60.0);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            rt.state.probe_url.as_deref(),
            Some(url.as_str()),
            "fell through to the through-me probe with the original URL"
        );
        assert!(
            !rec.sent()
                .iter()
                .any(|m| matches!(m, ClientMsg::Swap(s) if s.media.jellyfin.is_some())),
            "no ref swap on probe failure"
        );
        stop.store(true, std::sync::atomic::Ordering::Release);
    }

    #[test]
    fn env_seeded_sign_in_stores_the_account() {
        // The STARSYNC_JELLYFIN path minus the env read (env
        // parsing is covered in accounts tests): authenticate on
        // the worker, land the account in the store.
        // One-route stub: the auth job's follow-up public-info
        // probe gets the same body (its Id is absent, so the
        // account keys off the auth result's ServerId).
        let (base, stop) = jf_test_stub(
            200,
            "{\"User\":{\"Name\":\"alice\",\"ServerId\":\"srv-env\",\"Id\":\"u9\",\"Policy\":{\"IsAdministrator\":false}},\"AccessToken\":\"ENVTOK\",\"ServerId\":\"srv-env\"}",
        );
        let mut s = State::default();
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        let service = jellyfin::JellyfinService::new(waker);
        s.jellyfin_service = Some(service.clone());
        service.start_authenticate(1, &base, "alice", "pw", s.jellyfin_accounts.as_ref().unwrap().lock().unwrap().client_info());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while std::time::Instant::now() < deadline
            && s.jellyfin_accounts.as_ref().unwrap().lock().unwrap().account("srv-env").is_none()
        {
            s.poll_jellyfin_auth();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let store = s.jellyfin_accounts.as_ref().unwrap().lock().unwrap();
        let account = store.account("srv-env").expect("account stored");
        assert_eq!(account.user_name, "alice");
        assert_eq!(account.token, "ENVTOK");
        assert!(store.own_jellyfin("srv-env"));
        assert!(!format!("{store:?}").contains("ENVTOK"), "token never in Debug");
        drop(store);
        stop.store(true, std::sync::atomic::Ordering::Release);
    }

    #[test]
    fn hover_cursor_feedback_covers_scrims_fields_and_avatars() {
        let mut rt = library_runtime(fake_library());
        // Clickable avatars rely on the view-wide press cursor now.
        let (px, py) = rt.find("strip-profile").expect("profile avatar");
        rt.pointer_move(px, py);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), rune::Cursor::Pointer, "avatar click shows a hand");
        // Text fields keep the pin's I-beam cursor.
        let (sx, sy) = rt.find("library-search").expect("search field");
        rt.pointer_move(sx, sy);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), rune::Cursor::Text, "text field shows an I-beam");
        // Click-away scrims stay the arrow; their card buttons are hands.
        tap(&mut rt, "strip-join");
        frames(&mut rt, 2);
        assert!(rt.state.join_open, "join popover open");
        let ([jx, jy, _, _], _) = rt.presented("join-scrim").expect("join scrim");
        rt.pointer_move(jx + 6.0, jy + 6.0);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), rune::Cursor::Default, "scrim is not a button");
        let (bx, by) = rt.find("join-submit").expect("join submit");
        rt.pointer_move(bx, by);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), rune::Cursor::Pointer, "join button shows a hand");
    }

    #[test]
    fn hover_is_paint_only_and_shot_overlay_uses_crosshair() {
        let mut rt = library_runtime(fake_library());
        rt.poll = None;
        frames(&mut rt, 30);
        // First pointer entry settles its bookkeeping; later hover moves
        // stay on paint-only tracks (no view commit).
        rt.pointer_move(4.0, 300.0);
        frames(&mut rt, 4);
        let commits = rt.stats.commits;
        let (bx, by) = rt.find("library-refresh").expect("refresh button");
        rt.pointer_move(bx, by);
        frames(&mut rt, 4);
        assert_eq!(rt.stats.commits, commits, "hover must not commit a view build");
        assert!(rt.live_only_warnings().is_empty(), "{:?}", rt.live_only_warnings());

        let mut rt = session_runtime();
        rt.update(|s, _tx| {
            s.duration = 1200.0;
            s.position = 10.0;
            let solid = |v: u8| state::screenshots::FrameData {
                width: 160,
                height: 90,
                rgba: (0..160 * 90).flat_map(|_| [v, 0, 0, 255]).collect(),
            };
            s.shot_fake = Some((solid(200), Some(solid(90))));
            s.open_shot_area(0.0);
        });
        frames(&mut rt, 2);
        let ([x, y, w, h], _) = rt.presented("shot-area").expect("shot area");
        rt.pointer_move(x + w * 0.5, y + h * 0.75);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), rune::Cursor::Crosshair, "selection uses the crosshair");
        let (cx, cy) = rt.find("shot-cancel").expect("toolbar cancel");
        rt.pointer_move(cx, cy);
        rt.frame(0.0);
        assert_eq!(rt.cursor(), rune::Cursor::Pointer, "toolbar button keeps the hand");
    }

    #[test]
    fn press_feedback_engages_while_held_and_clears_on_release() {
        let sample = |rt: &Runtime<State>, key: &str| -> (f32, Option<rune::Color>) {
            let info = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} mounted"));
            (info.press, info.effective_fill)
        };
        let hold = |rt: &mut Runtime<State>, key: &str, release_inside: bool| -> (f32, Option<rune::Color>) {
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} findable"));
            rt.pointer_move(x, y);
            frames(rt, 4);
            assert!(sample(rt, key).0 < 0.01, "{key}: rest press is 0");
            rt.pointer_down(x, y);
            // Pointer-down may focus the control once; the held press itself is paint-only.
            frames(rt, 2);
            let commits = rt.stats.commits;
            frames(rt, 10);
            let (held_press, held_fill) = sample(rt, key);
            assert!(held_press > 0.8, "{key}: press visual engaged while held ({held_press})");
            assert_eq!(rt.stats.commits, commits, "{key}: press stays paint-only while held");
            if release_inside {
                rt.pointer_up(x, y);
            } else {
                rt.pointer_up(4.0, 300.0);
            }
            frames(rt, 24);
            let (rest_press, _) = sample(rt, key);
            assert!(rest_press < 0.05, "{key}: press clears on release ({rest_press})");
            (held_press, held_fill)
        };

        // Icon button: hover overlay -> pressed overlay changes the fill.
        let mut rt = library_runtime(fake_library());
        rt.poll = None;
        rt.check_live_only(false);
        frames(&mut rt, 30);
        let (_, rest_icon) = sample(&rt, "library-refresh");
        let (_, held_icon) = hold(&mut rt, "library-refresh", false);
        assert_ne!(held_icon, rest_icon, "icon button pressed wash changes its effective fill");
        // Top-strip tab (hover overlay -> press overlay).
        hold(&mut rt, "tab-library", true);
        // Media card (press brightness on the whole card) and the details
        // filled CTA it opens.
        let (card_press, _) = hold(&mut rt, "jf-card-ep9", true);
        assert!(card_press > 0.8);
        frames(&mut rt, 30);
        assert!(rt.find("details-play").is_some(), "card click still opens details");
        let (_, rest_cta) = sample(&rt, "details-play");
        let (_, held_cta) = hold(&mut rt, "details-play", false);
        assert_ne!(held_cta, rest_cta, "filled CTA pressed wash changes its effective fill");
        // Disabled controls show no press feedback.
        rt.update(|s, _| {
            s.details_action_busy = Some(crate::state::menu::JellyfinAction::PutUp);
        });
        frames(&mut rt, 2);
        let (px, py) = rt.find("details-play").expect("disabled play mounted");
        rt.pointer_down(px, py);
        frames(&mut rt, 12);
        assert!(sample(&rt, "details-play").0 < 0.01, "disabled CTA stays unpressed");
        rt.pointer_up(px, py);
        frames(&mut rt, 4);

        // Menu row (press_fill replacement + press motion).
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.check_live_only(false);
        tap(&mut rt, "controls-more");
        frames(&mut rt, 4);
        let (_, rest_menu) = sample(&rt, "more-copy-link");
        let (_, held_menu) = hold(&mut rt, "more-copy-link", false);
        assert_ne!(held_menu, rest_menu, "menu row press fill changes its effective fill");
    }

    #[test]
    fn more_menu_rows_order_change_video_and_mark_problem() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        tap(&mut rt, "controls-more");
        for key in [
            "more-change-video",
            "more-copy-link",
            "more-screenshot",
            "more-reload",
            "more-skip-forward",
            "more-mark-problem",
            "more-leave",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted in Dart order set");
        }
        // Dart order is the y order top to bottom.
        let row_y = |key: &str| rt.presented(key).unwrap_or_else(|| panic!("{key} presented")).0[1];
        let order = [
            "more-change-video",
            "more-copy-link",
            "more-screenshot",
            "more-reload",
            "more-skip-forward",
            "more-mark-problem",
            "more-leave",
        ];
        let ys: Vec<f32> = order.iter().map(|k| row_y(k)).collect();
        assert!(ys.windows(2).all(|w| w[0] < w[1]), "Dart order top-to-bottom: {ys:?}");
        // Labels / hints (a11y text is the exact Dart label).
        let el = |rt: &Runtime<State>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} element"))
        };
        assert_eq!(el(&rt, "more-change-video").label.as_deref(), Some("Change video"));
        assert_eq!(el(&rt, "more-mark-problem").label.as_deref(), Some("Mark a problem"));
        assert_eq!(el(&rt, "more-leave").label.as_deref(), Some("Leave server"));
        // Opening the prompt alone never marks the log.
        tap(&mut rt, "more-mark-problem");
        assert!(!rt.state.diag_ring.text().contains("PROBLEM MARKED"));
        tap(&mut rt, "mark-problem-go");
        assert!(rt.state.diag_ring.text().contains("*** PROBLEM MARKED ***"));
        assert_eq!(rt.state.toasts.current().map(|t| t.text.as_str()), Some("Problem marked"));
        assert!(!rt.state.more_menu_open);

        // Change video opens the Library tab (mini player), not the swap bar.
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        tap(&mut rt, "controls-more");
        tap(&mut rt, "more-change-video");
        assert_eq!(rt.state.tab, state::ShellTab::Library);
        assert_eq!(rt.state.library_source, state::LibrarySource::Jellyfin);
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Mini, "shrinks to mini");
        assert!(rt.find("swap-url").is_none(), "no inline swap bar");
        assert!(!rt.state.more_menu_open);
    }

    #[test]
    fn full_player_key_debounce_matches_dart() {
        let mut rt = online_runtime(&RecordingLink::default());
        let v0 = rt.state.volume;
        rt.state.position = 50.0;
        rt.key(rune::KeyEvent::from(rune::Key::Left));
        rt.frame(0.0);
        assert_eq!(rt.state.position, 40.0);
        // Within 350 ms the next player key is dropped (Dart _lastKeyAt).
        rt.key(rune::KeyEvent::from(rune::Key::Right));
        rt.frame(0.0);
        assert_eq!(rt.state.position, 40.0, "→ debounced inside 350 ms");
        rt.key(rune::KeyEvent::from(rune::Key::Up));
        rt.frame(0.0);
        assert_eq!(rt.state.volume, v0, "↑ also gated by the shared 350 ms gate");
        rt.frame(0.36);
        // ↑ / ↓ step volume without stamping _lastKeyAt themselves.
        rt.key(rune::KeyEvent::from(rune::Key::Up));
        rt.frame(0.0);
        assert_eq!(rt.state.volume, (v0 + 5.0).min(150.0), "first ↑ after 350 ms");
        rt.key(rune::KeyEvent::from(rune::Key::Up));
        rt.frame(0.0);
        assert_eq!(rt.state.volume, (v0 + 10.0).min(150.0), "↑ is not debounced against itself");
        rt.frame(0.36);
        // PgUp stamps even with no chapters (Dart stamps before stepChapter).
        rt.key(rune::KeyEvent::from(rune::Key::PageUp));
        rt.frame(0.0);
        rt.key(rune::KeyEvent::from(rune::Key::Left));
        rt.frame(0.0);
        assert_eq!(rt.state.position, 40.0, "PgUp stamped the debounce even unhandled");
        // Enter is read before the debounce and does not stamp.
        rt.key(rune::KeyEvent::from(rune::Key::Enter));
        rt.frame(0.0);
        assert!(rt.state.quick_chat_open, "Enter opens quick chat despite debounce");
    }

    #[test]
    fn screenshot_keys_work_only_in_the_full_player() {
        let mut rt = online_runtime(&RecordingLink::default());
        let solid = |v: u8| state::screenshots::FrameData {
            width: 160,
            height: 90,
            rgba: (0..160 * 90).flat_map(|_| [v, 0, 0, 255]).collect(),
        };
        let dir = std::env::temp_dir().join(format!("starsync-shot-key-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        rt.update(|s, _| {
            s.shot_fake = Some((solid(200), Some(solid(90))));
            s.shot_folder_override = Some(dir.clone());
            s.collapse_player();
        });
        frames(&mut rt, 2);
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Mini);
        rt.key(rune::KeyEvent::from(rune::Key::Text("s".to_owned())));
        rt.frame(0.0);
        assert!(rt.state.shot.is_none(), "S ignored in the mini player (Dart full only)");
        let mut shift_s = rune::KeyEvent::from(rune::Key::Text("S".to_owned()));
        shift_s.mods.shift = true;
        rt.key(shift_s.clone());
        rt.frame(0.0);
        assert!(rt.state.shot.is_none(), "Shift+S ignored in the mini player");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing saved from mini");
        // Full player: S opens the area selection; Shift+S saves the whole frame.
        rt.update(|s, _| s.expand_player());
        frames(&mut rt, 2);
        rt.key(rune::KeyEvent::from(rune::Key::Text("s".to_owned())));
        rt.frame(0.0);
        assert!(rt.state.shot.is_some(), "S opens the area selection in full");
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        assert!(rt.state.shot.is_none());
        frames(&mut rt, 22); // > 350 ms debounce
        rt.key(shift_s);
        rt.frame(0.0);
        assert!(rt.state.shot.is_none(), "Shift+S saves at once (no overlay)");
        wait_for_shot_copy(&mut rt);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "whole frame saved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_dialogs_block_shortcuts_and_escape_closes_one_layer() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.update(|s, _| s.open_profile_card());
        frames(&mut rt, 4);
        let before = (rt.state.tab, rt.state.muted, rt.state.fullscreen, rt.state.volume);
        for key in [rune::Key::Text(" ".into()), rune::Key::Text("m".into()),
            rune::Key::Text("f".into()), rune::Key::Up, rune::Key::Tab] {
            rt.key(key.into());
            rt.frame(0.);
        }
        rt.key(native_ctrl(','));
        frames(&mut rt, 2);
        assert_eq!((rt.state.tab, rt.state.muted, rt.state.fullscreen, rt.state.volume), before);
        assert!(!rt.state.space.down() && !rt.state.chat_open);
        rt.update(|s, _| s.open_picture_picker());
        frames(&mut rt, 3);
        rt.key(rune::Key::Escape.into());
        frames(&mut rt, 3);
        assert!(!rt.state.picker_open && rt.state.profile_card_open);
        rt.key(rune::Key::Escape.into());
        frames(&mut rt, 3);
        assert!(!rt.state.profile_card_open);
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Full);
        rt.update(|s, _| {
            schedule::demo(s);
            s.select_tab(state::ShellTab::Schedule);
            s.schedule.chooser = Some(schedule::Chooser { key: "series:1".into(), title: "Test".into(), hits: vec![] });
            s.schedule_open_menu(0, 10., 10.);
        });
        frames(&mut rt, 2);
        rt.key(rune::Key::Escape.into());
        frames(&mut rt, 2);
        assert!(rt.state.schedule.menu.is_none() && rt.state.schedule.chooser.is_some());
        rt.key(rune::Key::Escape.into());
        frames(&mut rt, 2);
        assert!(rt.state.schedule.chooser.is_none());
    }

    #[test]
    fn ctrl_comma_and_mark_problem_stay_live_in_a_text_field() {
        let mut rt = online_runtime(&RecordingLink::default());
        tap(&mut rt, "chat-toggle");
        frames(&mut rt, 4);
        tap(&mut rt, "chat-input");
        frames(&mut rt, 2);
        let focused = rt.elements().into_iter().find(|e| e.focused).and_then(|e| e.key);
        assert_eq!(focused.as_deref(), Some("chat-input"), "chat field has focus");
        rt.key(native_ctrl(','));
        rt.frame(0.0);
        assert_eq!(rt.state.tab, state::ShellTab::Settings, "Ctrl+, opens Settings with a field focused");
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Mini, "full shrinks to mini");

        // Ctrl+Shift+B marks a problem while typing (Dart AppKeys check before text gate).
        let mut rt = online_runtime(&RecordingLink::default());
        tap(&mut rt, "chat-toggle");
        frames(&mut rt, 4);
        tap(&mut rt, "chat-input");
        frames(&mut rt, 2);
        assert_eq!(
            rt.elements().into_iter().find(|e| e.focused).and_then(|e| e.key).as_deref(),
            Some("chat-input")
        );
        let mut mark = native_ctrl('b');
        mark.mods.shift = true;
        rt.key(mark);
        rt.frame(0.0);
        assert!(rt.state.diag_ring.text().contains("*** PROBLEM MARKED ***"));
        assert!(rt.state.chat_open, "typing context kept");
    }

    #[test]
    fn more_menu_keyboard_navigation_and_player_keys_off() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.state.position = 50.0;
        let v = rt.state.volume;
        tap(&mut rt, "controls-more");
        frames(&mut rt, 2);
        assert_eq!(
            rt.elements().into_iter().find(|e| e.focused).and_then(|e| e.key).as_deref(),
            Some("more-change-video"),
            "Dart autofocuses the first enabled row"
        );
        // Space/Tab are quiet behind the popup route (Dart DoNothing
        // shortcuts + AppKeys blocked by the modal route).
        rt.key(rune::KeyEvent::from(rune::Key::Text(" ".to_owned())));
        rt.frame(0.0);
        rt.key(rune::KeyEvent::from(rune::Key::Tab));
        rt.frame(0.0);
        assert!(rt.state.more_menu_open, "Space/Tab do not dismiss or activate the menu");
        assert!(!rt.state.space.down(), "Space is not the gesture behind the menu");
        assert!(!rt.state.chat_open, "Tab does not toggle chat behind the menu");
        assert_eq!(
            rt.elements().into_iter().find(|e| e.focused).and_then(|e| e.key).as_deref(),
            Some("more-change-video"),
            "Tab does not move focus inside the menu (Dart DoNothing)"
        );
        rt.key(rune::KeyEvent::from(rune::Key::Right));
        rt.frame(0.0);
        assert_eq!(rt.state.position, 50.0, "arrows do not seek while a menu is open");
        rt.key(rune::KeyEvent::from(rune::Key::Up));
        rt.frame(0.0);
        assert_eq!(rt.state.volume, v, "arrows do not step volume while a menu is open");
        // Down moves focus to the next enabled row; Up returns; Enter picks.
        rt.key(rune::KeyEvent::from(rune::Key::Down));
        rt.frame(0.0);
        let second = rt.elements().into_iter().find(|e| e.focused).and_then(|e| e.key);
        assert_eq!(second.as_deref(), Some("more-copy-link"), "Down moves menu focus");
        rt.key(rune::KeyEvent::from(rune::Key::Up));
        rt.frame(0.0);
        assert_eq!(
            rt.elements().into_iter().find(|e| e.focused).and_then(|e| e.key).as_deref(),
            Some("more-change-video")
        );
        rt.key(rune::KeyEvent::from(rune::Key::Enter));
        rt.frame(0.0);
        assert!(!rt.state.quick_chat_open, "Enter picks the row, not quick chat");
        assert_eq!(rt.state.tab, state::ShellTab::Library);
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Mini);

        // Track menu opens focused on the checked row (Off with no tracks).
        let mut rt = online_runtime(&RecordingLink::default());
        tap(&mut rt, "control-subtitles");
        frames(&mut rt, 2);
        assert_eq!(
            rt.elements().into_iter().find(|e| e.focused).and_then(|e| e.key).as_deref(),
            Some("track-off")
        );
        rt.key(rune::KeyEvent::from(rune::Key::Enter));
        rt.frame(0.0);
        assert!(rt.state.track_menu.is_none(), "Enter picks Off and closes");
    }

    #[test]
    fn video_right_click_does_nothing_and_title_menu_copies() {
        let mut rt = online_runtime(&RecordingLink::default());
        let ([vx, vy, vw, vh], _) = rt.presented("video-area").expect("video area");
        rt.secondary_down(vx + vw * 0.5, vy + vh * 0.4);
        rt.secondary_up(vx + vw * 0.5, vy + vh * 0.4);
        frames(&mut rt, 2);
        assert!(!rt.state.more_menu_open, "plain right-click on the video shows nothing (Dart)");
        assert!(rt.find("controls-more-menu").is_none());

        right_click(&mut rt, "now-playing-title");
        assert!(rt.find("now-playing-menu").is_some(), "now-playing right-click menu");
        assert!(rt.find("now-menu-copy-title").is_some());
        assert!(rt.find("now-menu-copy-link").is_some());
        assert!(rt.find("now-menu-open").is_some());
        let now = rt.state.now_playing().expect("now playing");
        let expected = match &now.episode {
            Some(ep) if !ep.is_empty() => format!("{} · {ep}", now.title),
            _ => now.title.clone(),
        };
        tap(&mut rt, "now-menu-copy-title");
        let write = rt.take_copy_request().expect("copy title queued");
        assert_eq!(write.content().text(), expected);
        assert!(rt.state.context_menu.is_none());
    }

    #[test]
    fn standard_seek_hover_tip_and_live_drag_seek() {
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.update(|s, _| {
            s.settings.controls_skin = starsync_core::settings_schema::ControlsSkin::Standard;
        });
        frames(&mut rt, 15);
        let ([x, y, w, h], _) = rt.presented("seek-bar").expect("standard seek bar");
        rt.pointer_move(x + w * 0.5, y + h * 0.5);
        rt.frame(0.0);
        assert!(rt.state.timeline_hover.is_some());
        assert!(rt.find("seek-hover-tip").is_some(), "Standard hover tip mounted");
        assert!(rt.find("seek-hover-time").is_some(), "time row always shown");
        rt.pointer_move(x + w * 0.5, y - 80.0);
        rt.frame(0.0);
        assert!(rt.state.timeline_hover.is_none(), "Standard hover clears on exit");
        assert!(rt.find("seek-hover-tip").is_none());

        // Standard drag: down does not seek, move seeks the local player
        // at once (Dart ChapterSeekBar onPointerMove), release seeks too.
        rt.state.position = 10.0;
        rt.pointer_down(x + w * 0.25, y + h * 0.5);
        rt.frame(0.0);
        assert!(rt.state.scrub_pos.is_some());
        assert_eq!(rt.state.position, 10.0, "Standard down only starts the drag");
        rt.pointer_move(x + w * 0.6, y + h * 0.5);
        rt.frame(0.0);
        assert!((rt.state.position - 60.0).abs() < 5.0, "local player followed the drag: {}", rt.state.position);
        rt.pointer_up(x + w * 0.6, y + h * 0.5);
        rt.frame(0.0);
        assert!(rt.state.scrub_pos.is_none());
        assert!((rt.state.position - 60.0).abs() < 5.0);

        // Minimal drag sends on down as well (Dart MinimalTimeline._send).
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.state.position = 10.0;
        let ([x, y, w, h], _) = rt.presented("seek-bar").expect("minimal seek bar");
        rt.pointer_down(x + w * 0.4, y + h * 0.5);
        rt.frame(0.0);
        assert!((rt.state.position - 40.0).abs() < 5.0, "Minimal seeks on down: {}", rt.state.position);
        rt.pointer_up(x + w * 0.4, y + h * 0.5);
        rt.frame(0.0);
    }

    #[test]
    fn quick_chat_closes_after_8s_idle_and_typing_extends_timer() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.key(rune::KeyEvent::from(rune::Key::Enter));
        rt.frame(0.0);
        assert!(rt.state.quick_chat_open);
        for _ in 0..79 {
            rt.frame(0.1);
        }
        assert!(rt.state.quick_chat_open, "still open at 7.9 s");
        // Typing re-arms the 8 s idle timer.
        rt.update(|s, _| s.chat_draft = rune::TextEdit::new("hi".to_owned()));
        rt.frame(0.1);
        assert!(rt.state.quick_chat_open, "typing at 8.0 s keeps it open");
        for _ in 0..79 {
            rt.frame(0.1);
        }
        assert!(rt.state.quick_chat_open, "8 s from the last edit: still open at 7.9 s");
        rt.frame(0.2);
        assert!(!rt.state.quick_chat_open, "idle close at 8 s");
        assert_eq!(rt.state.chat_draft.text, "hi", "draft stays after idle close");
    }

    #[test]
    fn keep_awake_only_while_playing_in_player() {
        let mut rt = session_runtime();
        rt.state.paused = false;
        rt.frame(0.0);
        assert!(rt.state.keep_awake(), "playing in the player keeps awake");
        rt.state.paused = true;
        rt.frame(0.0);
        assert!(!rt.state.keep_awake(), "paused releases");
        rt.state.paused = false;
        rt.state.local_clip_mode = false;
        rt.frame(0.0);
        assert!(!rt.state.keep_awake(), "no player, no keep-awake");
    }

    #[test]
    fn wheel_over_video_steps_volume_with_player_panel_open() {
        let mut rt = online_runtime(&RecordingLink::default());
        rt.state.volume = 80.0;
        rt.update(|s, _| s.player_panel_open = true);
        rt.frame(0.0);
        let ([vx, vy, _vw, _vh], _) = rt.presented("video-area").expect("video area");
        // Left side of the picture, clear of the docked panel.
        rt.wheel_event(rune::WheelEvent::new(0.0, 100.0).at(vx + 60.0, vy + 140.0));
        rt.frame(0.0);
        assert_eq!(rt.state.volume, 85.0, "panel open still steps over bare video (Dart)");
    }

    #[test]
    fn full_esc_closes_panel_and_clicking_picture_keeps_it_open() {
        let mut rt = online_runtime(&RecordingLink::default());
        tap(&mut rt, "control-settings");
        frames(&mut rt, 3);
        assert!(rt.state.player_panel_open, "panel open");
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        assert!(!rt.state.player_panel_open, "full-player Esc closes the panel");
        assert_eq!(rt.state.player_mode(), state::PlayerMode::Full, "still full after closing panel");

        // Dart: the panel is not modal (outside clicks leave it open).
        tap(&mut rt, "control-settings");
        frames(&mut rt, 3);
        let ([vx, vy, vw, vh], _) = rt.presented("video-area").expect("video area");
        rt.pointer_down(vx + vw * 0.3, vy + vh * 0.4);
        rt.pointer_up(vx + vw * 0.3, vy + vh * 0.4);
        frames(&mut rt, 2);
        assert!(rt.state.player_panel_open, "click on the picture does not close the panel");
        frames(&mut rt, 22);
        rt.key(rune::KeyEvent::from(rune::Key::Escape));
        rt.frame(0.0);
        assert!(!rt.state.player_panel_open);
    }

    #[test]
    fn live_band_drag_seeks_on_down_and_move_like_dart() {
        let rec = RecordingLink::default();
        let mut rt = live_runtime(&rec, 150.0, 42172.0);
        frames(&mut rt, 3);
        let ([x, y, w, h], _) = rt.presented("live-seek-bar").expect("live seek bar");
        rt.pointer_down(x + w * 0.2, y + h * 0.5);
        rt.frame(0.0);
        let first = rt.state.live_scrub.expect("Minimal live drag keeps the preview from down");
        rt.pointer_move(x + w * 0.5, y + h * 0.5);
        rt.frame(0.0);
        let second = rt.state.live_scrub.expect("preview follows the drag");
        assert!((second - first).abs() > 1.0, "preview moved: {first} -> {second}");
        rt.pointer_up(x + w * 0.5, y + h * 0.5);
        rt.frame(0.0);
        assert!(rt.state.live_scrub.is_none(), "release clears the preview");
    }

    // -- Update flow (Dart UpdateController/UpdateBar/WhatsNew) ---------

    fn update_test_release(
        version: &str,
        protocol: u64,
        notes: &str,
        changes: Option<crate::update::ReleaseChanges>,
        highlights: &[&str],
    ) -> crate::update::Release {
        crate::update::Release {
            version: version.parse().unwrap(),
            protocol,
            notes: notes.to_owned(),
            changes,
            highlights: highlights.iter().map(|h| (*h).to_owned()).collect(),
            url: format!("https://example.org/starsync-rs-{version}"),
            digest: "ab".repeat(32),
            bytes: 64,
            bundle: None,
        }
    }

    fn update_runtime(state: State) -> Runtime<State> {
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        rt
    }

    fn wait_update_rt(rt: &mut Runtime<State>, what: &str, mut pred: impl FnMut(&Runtime<State>) -> bool) {
        for _ in 0..400 {
            if pred(rt) {
                return;
            }
            rt.frame(1.0 / 60.0);
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("update wait timed out: {what}");
    }

    fn element_text(rt: &Runtime<State>, key: &str) -> Option<String> {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .and_then(|e| e.text)
    }

    fn element_label(rt: &Runtime<State>, key: &str) -> Option<String> {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .and_then(|e| e.label)
    }

    fn any_text(rt: &Runtime<State>, needle: &str) -> bool {
        rt.elements()
            .into_iter()
            .filter_map(|e| e.text)
            .any(|text| text.contains(needle))
    }

    #[test]
    fn update_auto_check_periodic_and_manual_check_work() {
        use std::sync::{Arc, Mutex};
        let checks = Arc::new(Mutex::new(Vec::<(crate::update::UpdateChannel, String)>::new()));
        let log = checks.clone();
        let mut state = State::default();
        state.updater.current_version = Some("1.0.0".to_owned());
        state.updater.exe = Some("/tmp/starsync-rs".to_owned());
        state.updater.root_override = Some(Some(std::path::PathBuf::from("/tmp/starsync-root")));
        state.updater.periodic_every = 120.0;
        state.updater.auto_check_enabled = true;
        state.updater.test_check = Some(Arc::new(move |channel, mirror| {
            log.lock().unwrap().push((channel, mirror.to_owned()));
            Ok(update_test_release(
                "1.1.0",
                17,
                "Notes line",
                Some(crate::update::ReleaseChanges {
                    added: vec!["One".to_owned()],
                    ..Default::default()
                }),
                &[],
            ))
        }));
        let mut rt = update_runtime(state);
        wait_update_rt(&mut rt, "auto check lands", |rt| {
            rt.state.updater.status.phase == crate::update::UpdatePhase::Available
        });
        assert_eq!(checks.lock().unwrap().len(), 1, "one check on open");
        assert_eq!(rt.state.updater.last_check.as_deref(), Some("Update v1.1.0 available"));
        assert_eq!(rt.state.updater.latest.as_ref().unwrap().version.to_string(), "1.1.0");
        assert!(rt.state.updater.status.can_install, "packaged root detected");
        assert_eq!(rt.state.updater.check_state, crate::update::UpdateCheckState::Done);

        // Manual Check now runs another check.
        rt.update(|s, _tx| s.check_now_update());
        wait_update_rt(&mut rt, "manual check lands", |rt| {
            checks.lock().unwrap().len() == 2
                && rt.state.updater.check_state == crate::update::UpdateCheckState::Done
        });

        // The four-hour timer wakes the next check on the frame clock.
        rt.frame(130.0);
        wait_update_rt(&mut rt, "periodic check lands", |rt| {
            checks.lock().unwrap().len() == 3
                && rt.state.updater.check_state == crate::update::UpdateCheckState::Done
        });
    }

    #[test]
    fn update_channel_switch_drops_stale_results() {
        use std::sync::{Arc, Mutex};
        let checks = Arc::new(Mutex::new(Vec::<crate::update::UpdateChannel>::new()));
        let log = checks.clone();
        let mut state = State::default();
        state.updater.current_version = Some("1.0.0".to_owned());
        state.settings.update_channel = "dev".to_owned();
        state.updater.exe = Some("/tmp/starsync-rs".to_owned());
        state.updater.root_override = Some(Some(std::path::PathBuf::from("/tmp/starsync-root")));
        state.updater.test_check = Some(Arc::new(move |channel, _mirror| {
            log.lock().unwrap().push(channel);
            if channel == crate::update::UpdateChannel::Dev {
                std::thread::sleep(Duration::from_millis(120));
                Ok(update_test_release("2.0.0-dev.1", 17, "dev", None, &[]))
            } else {
                Ok(update_test_release("2.0.0", 17, "stable", None, &[]))
            }
        }));
        let mut rt = update_runtime(state);
        // Start the dev check and immediately switch channel: reset drops
        // the dev receiver so its late result cannot land.
        rt.update(|s, _tx| {
            s.check_updates();
            s.choose_update_channel("stable");
        });
        wait_update_rt(&mut rt, "stable check lands", |rt| {
            rt.state.updater.latest.as_ref().is_some_and(|r| r.version.to_string() == "2.0.0")
        });
        std::thread::sleep(Duration::from_millis(180));
        frames(&mut rt, 3);
        assert_eq!(rt.state.settings.update_channel, "stable");
        assert_eq!(
            rt.state.updater.latest.as_ref().unwrap().version.to_string(),
            "2.0.0",
            "stale dev result dropped"
        );
        assert_eq!(
            rt.state.updater.status.manifest.as_ref().unwrap().version.to_string(),
            "2.0.0"
        );
        assert_eq!(checks.lock().unwrap().len(), 2, "both workers ran; only the new one landed");
    }

    #[test]
    fn update_stable_behind_asks_before_going_back_and_installs_on_confirm() {
        use std::sync::{Arc, Mutex};
        let installs = Arc::new(Mutex::new(Vec::<String>::new()));
        let installs_log = installs.clone();
        let mut state = State::default();
        state.updater.current_version = Some("1.4.0-dev.3".to_owned());
        state.settings.update_channel = "dev".to_owned();
        state.updater.exe = Some("/tmp/starsync-rs".to_owned());
        state.updater.root_override = Some(Some(std::path::PathBuf::from("/tmp/starsync-root")));
        state.updater.test_stable = Some(Arc::new(|| {
            Some(update_test_release("1.3.2", 17, "Stable release", None, &[]))
        }));
        state.updater.test_check = Some(Arc::new(|_ch, _mirror| {
            Ok(update_test_release("1.3.2", 17, "Stable release", None, &[]))
        }));
        state.updater.test_install = Some(Arc::new(move |release, _root, _exe, _progress| {
            installs_log.lock().unwrap().push(release.version.to_string());
            Ok(crate::update::Installed { bundle: true, backup: None })
        }));
        let mut rt = update_runtime(state);
        rt.update(|s, _tx| s.choose_update_channel("stable"));
        wait_update_rt(&mut rt, "go-back dialog", |rt| {
            rt.state.updater.go_back_confirm.is_some()
        });
        frames(&mut rt, 3);
        assert!(rt.find("update-go-back-dialog").is_some());
        assert_eq!(
            element_text(&rt, "update-go-back-title").as_deref(),
            Some("Go back to stable 1.3.2?")
        );
        assert!(rt.find("stay-on-test-build").is_some());
        assert!(rt.find("go-back-to-stable").is_some());
        assert_eq!(rt.state.settings.update_channel, "stable");

        // Stay: dialog closes and the normal check runs (nothing offered).
        tap(&mut rt, "stay-on-test-build");
        wait_update_rt(&mut rt, "stay runs check", |rt| {
            rt.state.updater.go_back_confirm.is_none()
                && rt.state.updater.check_state == crate::update::UpdateCheckState::Done
                && rt
                    .state
                    .updater
                    .last_check
                    .as_deref()
                    .unwrap_or("")
                    .contains("older than this test build")
        });
        assert_eq!(rt.state.updater.status.phase, crate::update::UpdatePhase::Idle);
        assert!(installs.lock().unwrap().is_empty());

        // Ask again and go back: installs the older stable release.
        rt.update(|s, _tx| {
            s.settings.update_channel = "dev".to_owned();
            s.choose_update_channel("stable");
        });
        wait_update_rt(&mut rt, "second go-back dialog", |rt| {
            rt.state.updater.go_back_confirm.is_some()
        });
        frames(&mut rt, 2);
        tap(&mut rt, "go-back-to-stable");
        wait_update_rt(&mut rt, "go-back installs", |rt| {
            rt.state.updater.status.phase == crate::update::UpdatePhase::Restarting
        });
        assert_eq!(installs.lock().unwrap().as_slice(), ["1.3.2"]);
        assert!(
            rt.state.settings.whats_new_notes.contains("Stable release"),
            "notes kept for the first start after restart"
        );
    }

    #[test]
    fn update_band_states_actions_and_whats_new_offer() {
        let mut state = State::default();
        state.updater.current_version = Some("0.1.0".to_owned());
        state.updater.status = demo_available_status(false);
        let mut rt = update_runtime(state);
        frames(&mut rt, 2);
        assert!(rt.find("update-bar").is_some(), "band mounted");
        assert_eq!(
            element_text(&rt, "update-title").as_deref(),
            Some("Starsync RS 0.2.0 is ready")
        );
        assert!(rt.find("whats-new-preview").is_some(), "highlights preview instead of notes");
        assert!(rt.find("update-whats-new").is_some());
        assert!(rt.find("update-later").is_some());
        assert_eq!(
            element_label(&rt, "update-install").as_deref(),
            Some("Update and restart")
        );
        tap(&mut rt, "update-whats-new");
        frames(&mut rt, 2);
        assert!(rt.find("whats-new-card").is_some(), "band What's new card");
        assert_eq!(
            element_text(&rt, "whats-new-title").as_deref(),
            Some("What's new in 0.2.0")
        );
        assert!(rt.find("whats-new-install").is_some(), "offered version installs from the card");
        assert!(rt.find("whats-new-all").is_some());
        tap(&mut rt, "whats-new-close");
        frames(&mut rt, 2);
        assert!(rt.find("whats-new-card").is_none());
        tap(&mut rt, "update-later");
        frames(&mut rt, 2);
        assert_eq!(rt.state.updater.status.phase, crate::update::UpdatePhase::Idle);
        assert!(rt.find("update-bar").is_none(), "Later hides until next check");

        // Required update: no Later, cannot dismiss.
        rt.update(|s, _tx| s.updater.status = demo_available_status(true));
        frames(&mut rt, 2);
        assert!(rt.find("update-bar").is_some());
        assert!(rt.find("update-later").is_none(), "required update has no Later");
        assert_eq!(
            element_text(&rt, "update-title").as_deref(),
            Some("Starsync RS 0.2.0 is required to join servers on it")
        );
        assert!(rt.find("update-whats-new").is_some());
        assert!(rt.find("update-install").is_some());

        // Failed install: error text and Retry.
        rt.update(|s, _tx| {
            s.updater.status = crate::update::UpdateStatus {
                phase: crate::update::UpdatePhase::Failed,
                manifest: demo_available_status(false).manifest,
                progress: None,
                error: Some("Update refused: the download does not match its checksum".to_owned()),
                refused: true,
                can_install: true,
            };
        });
        frames(&mut rt, 2);
        assert_eq!(
            element_text(&rt, "update-title").as_deref(),
            Some("Update to Starsync RS 0.2.0 failed")
        );
        let detail = element_text(&rt, "update-detail").unwrap_or_default();
        assert!(detail.contains("does not match its checksum"), "{detail}");
        assert_eq!(element_label(&rt, "update-install").as_deref(), Some("Retry"));
        assert!(rt.find("update-later").is_some());

        // Not a packaged install: the band explains manual update, no button.
        rt.update(|s, _tx| {
            s.updater.status = crate::update::UpdateStatus {
                phase: crate::update::UpdatePhase::Available,
                manifest: demo_available_status(false).manifest,
                can_install: false,
                ..Default::default()
            };
        });
        frames(&mut rt, 2);
        assert_eq!(
            element_text(&rt, "update-title").as_deref(),
            Some("This copy of Starsync RS is older than the latest release (0.2.0)")
        );
        assert!(rt.find("update-install").is_none());
        assert!(rt.find("update-later").is_some());
    }

    #[test]
    fn update_band_never_over_full_player_while_video_plays() {
        let mut rt = session_runtime();
        rt.frame(0.0);
        rt.update(|s, _tx| {
            s.updater.status = demo_available_status(false);
            s.local_play = Some(state::files::LocalPlay {
                path: "/demo/anime/ShowA/Ep01.mkv".to_owned(),
                title: "Ep01".to_owned(),
                watch: starsync_core::WatchSession::new(),
                runtime: 100.0,
                resume_pending: None,
                at_end: false,
            });
            s.player_mode_field = state::PlayerMode::Full;
        });
        frames(&mut rt, 2);
        assert!(rt.find("update-bar").is_none(), "off the full player while playing");
        // Minimised: the band is back.
        rt.update(|s, _tx| s.player_mode_field = state::PlayerMode::Mini);
        frames(&mut rt, 2);
        assert!(rt.find("update-bar").is_some(), "mini player shows the band");
        // Full player, video finished: the band is back too.
        rt.update(|s, _tx| {
            s.player_mode_field = state::PlayerMode::Full;
            s.position = 100.0;
            if let Some(play) = s.local_play.as_mut() {
                play.at_end = true;
            }
        });
        frames(&mut rt, 2);
        assert!(rt.find("update-bar").is_some(), "finished video shows the band");
        // Fullscreen hides it with the strip.
        rt.update(|s, _tx| {
            s.position = 0.0;
            if let Some(play) = s.local_play.as_mut() {
                play.at_end = false;
            }
            s.fullscreen = true;
        });
        frames(&mut rt, 2);
        assert!(rt.find("update-bar").is_none(), "fullscreen hides the band");
    }

    #[test]
    fn whats_new_card_manifest_sections_all_changes_and_about() {
        let mut state = State::default();
        state.settings.whats_new_notes = demo_update_notes().to_json().to_string();
        state.show_whats_new(demo_update_notes(), Some("Starsync RS · updated".to_owned()), false);
        let mut rt = update_runtime(state);
        frames(&mut rt, 2);
        assert!(rt.find("whats-new-card").is_some());
        assert_eq!(
            element_text(&rt, "whats-new-title"),
            Some(format!("What's new in {}", sync::APP_VERSION))
        );
        assert_eq!(
            element_text(&rt, "whats-new-overline").as_deref(),
            Some("STARSYNC RS · UPDATED")
        );
        assert!(any_text(&rt, "Danmaku over the video"), "highlight shown first");
        assert!(rt.find("whats-new-all").is_some(), "All changes folded");
        assert!(rt.find("whats-new-added").is_none());
        assert!(rt.find("whats-new-fixed").is_none());
        tap(&mut rt, "whats-new-all");
        frames(&mut rt, 2);
        assert!(rt.find("whats-new-all").is_none());
        assert!(rt.find("whats-new-added").is_some());
        assert!(rt.find("whats-new-changed").is_some());
        assert!(rt.find("whats-new-fixed").is_some());
        assert!(any_text(&rt, "Optimized relay"));
        assert_eq!(element_label(&rt, "whats-new-close").as_deref(), Some("Nice"));
        tap(&mut rt, "whats-new-close");
        frames(&mut rt, 2);
        assert!(rt.find("whats-new-card").is_none());

        // Notes-only old manifest: one paragraph, no sections or All changes.
        rt.update(|s, _tx| {
            s.show_whats_new(
                crate::update::ReleaseNotes {
                    version: sync::APP_VERSION.to_owned(),
                    notes: "Fixes Windows closing by itself.".to_owned(),
                    changes: None,
                    highlights: Vec::new(),
                },
                None,
                false,
            );
        });
        frames(&mut rt, 2);
        assert!(any_text(&rt, "Fixes Windows closing by itself."));
        assert!(rt.find("whats-new-all").is_none());
        assert!(rt.find("whats-new-added").is_none());
        rt.update(|s, _tx| s.dismiss_whats_new());

        // No highlights, many items: first four, then All changes.
        let many = crate::update::ReleaseChanges {
            fixed: (0..6).map(|i| format!("Fix number {i}")).collect(),
            ..Default::default()
        };
        rt.update(move |s, _tx| {
            s.show_whats_new(
                crate::update::ReleaseNotes {
                    version: sync::APP_VERSION.to_owned(),
                    notes: String::new(),
                    changes: Some(many),
                    highlights: Vec::new(),
                },
                None,
                false,
            );
        });
        frames(&mut rt, 2);
        rt.frame(0.35);
        assert!(any_text(&rt, "Fix number 0"));
        assert!(!any_text(&rt, "Fix number 5"), "past the first four while folded");
        assert!(rt.find("whats-new-all").is_some());
        tap(&mut rt, "whats-new-all");
        frames(&mut rt, 2);
        assert!(any_text(&rt, "Fix number 5"));
        assert!(rt.find("whats-new-fixed").is_some());
        rt.update(|s, _tx| s.dismiss_whats_new());

        // About shows the current version's kept notes button.
        let env = Env { system_dark: true, scale: 1.0 };
        let mut state = State::default();
        state.settings.whats_new_notes = demo_update_notes().to_json().to_string();
        state.tab = state::ShellTab::Settings;
        state.settings_section = state::SettingsSection::Help;
        let mut rt = Runtime::new(state, view::view, (1280.0, 1600.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        frames(&mut rt, 2);
        assert_eq!(
            element_label(&rt, "about-whats-new"),
            Some(format!("What's new in {}", sync::APP_VERSION))
        );
    }

    #[test]
    fn settings_actions_channel_checks_main_without_config_mirror() {
        let mut state = State::default();
        state.updater.current_version = Some("0.1.0-dev.1".to_owned());
        let root = tempfile::tempdir().unwrap();
        state.updater.root_override = Some(Some(root.path().to_path_buf()));
        state.tab = state::ShellTab::Settings;
        state.settings_section = state::SettingsSection::Updates;
        state.settings_open_folds.push("updates-more");
        state.updater.test_check = Some(std::sync::Arc::new(|channel, _| {
            assert_eq!(channel, crate::update::UpdateChannel::Actions);
            Ok(update_test_release("0.1.0-dev.2", 17, "Unsigned GitHub Actions build", None, &[]))
        }));
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(state, view::view, (960.0, 720.0), env);
        rt.poll = Some(poll);
        frames(&mut rt, 3);
        tap(&mut rt, "update-channel-actions");
        wait_update_rt(&mut rt, "Actions offer", |rt| rt.state.updater.status.phase == crate::update::UpdatePhase::Available);
        assert_eq!(rt.state.settings.update_channel, "actions");
        assert!(rt.find("config-address").is_none());
        assert!(any_text(&rt, "Unsigned builds from main"));
        tap(&mut rt, "updates-show");
        frames(&mut rt, 3);
        assert!(rt.find("update-banner-later").is_some());
        tap(&mut rt, "update-banner-later");
        frames(&mut rt, 3);
        assert_eq!(rt.state.updater.status.phase, crate::update::UpdatePhase::Idle);
    }

    #[test]
    fn settings_updates_page_show_dialog_channel_and_config_help() {
        use std::sync::{Arc, Mutex};
        let checks = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = checks.clone();
        let mut state = State::default();
        state.updater.current_version = Some("1.0.0".to_owned());
        state.updater.exe = Some("/tmp/starsync-rs".to_owned());
        state.updater.root_override = Some(Some(std::path::PathBuf::from("/tmp/starsync-root")));
        state.updater.status = crate::update::UpdateStatus {
            phase: crate::update::UpdatePhase::Available,
            manifest: Some(update_test_release("2.0.0", 17, "Release notes", None, &[])),
            can_install: true,
            ..Default::default()
        };
        state.updater.test_check = Some(Arc::new(move |_ch, mirror| {
            log.lock().unwrap().push(mirror.to_owned());
            Ok(update_test_release("1.0.0", 17, "", None, &[]))
        }));
        state.tab = state::ShellTab::Settings;
        state.settings_section = state::SettingsSection::Updates;
        state.settings_open_folds.push("updates-more");
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 1200.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        frames(&mut rt, 2);
        assert!(rt.find("updates-panel").is_some());
        assert_eq!(element_text(&rt, "update-status").as_deref(), Some("Update v2.0.0 available"));
        assert!(rt.find("updates-show").is_some(), "Show update offered");
        assert!(rt.find("updates-check-now").is_some());
        assert!(any_text(&rt, "Checked when the app opens and every few hours; nothing installs without asking."));
        assert!(any_text(&rt, "A mirror of where Starsync finds its updates, tried first."));
        assert!(rt.find("update-channel-stable").is_some());
        assert!(rt.find("update-channel-dev").is_some());
        assert!(rt.find("config-address").is_some());

        // Show update dialog: UpdateBanner card with Later/Update and restart.
        tap(&mut rt, "updates-show");
        frames(&mut rt, 2);
        assert!(rt.find("update-dialog-layer").is_some());
        assert!(rt.find("update-banner").is_some());
        assert_eq!(
            element_text(&rt, "update-banner-title").as_deref(),
            Some("Update available: v2.0.0")
        );
        assert!(any_text(&rt, "Release notes"));
        assert!(rt.find("update-banner-later").is_some());
        assert!(rt.find("update-banner-install").is_some());
        tap(&mut rt, "update-banner-later");
        frames(&mut rt, 2);
        assert!(rt.find("update-dialog-layer").is_none(), "dialog closes when card goes idle");
        assert_eq!(rt.state.updater.status.phase, crate::update::UpdatePhase::Idle);
        assert!(rt.find("updates-show").is_none());
        assert_eq!(element_text(&rt, "update-status").as_deref(), Some("Not checked yet"));

        // Channel buttons change the setting and re-check.
        tap(&mut rt, "update-channel-dev");
        frames(&mut rt, 2);
        assert_eq!(rt.state.settings.update_channel, "dev");
        wait_update_rt(&mut rt, "dev channel check", |rt| {
            rt.state.updater.last_check.as_deref() == Some("Up to date")
        });
        assert_eq!(checks.lock().unwrap().len(), 1);
        tap(&mut rt, "update-channel-stable");
        wait_update_rt(&mut rt, "stable channel check", |rt| {
            checks.lock().unwrap().len() == 2
        });
        assert_eq!(rt.state.settings.update_channel, "stable");
        // Check now works and invalid config address is rejected with HTTPS wording.
        rt.update(|s, _tx| {
            s.config_address_text = rune::TextEdit::new("http://example.invalid/config");
        });
        tap(&mut rt, "updates-check-now");
        frames(&mut rt, 2);
        assert!(
            rt.state.updater.last_check.as_deref().unwrap_or("").contains("HTTPS"),
            "{:?}",
            rt.state.updater.last_check
        );
        assert!(!rt.state.updater.busy());
    }

    #[test]
    fn update_install_progress_error_retry_and_restart_state() {
        use std::sync::{Arc, Mutex};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in = calls.clone();
        let mut state = State::default();
        state.updater.current_version = Some("1.0.0".to_owned());
        state.updater.exe = Some("/tmp/starsync-rs".to_owned());
        state.updater.root_override = Some(Some(std::path::PathBuf::from("/tmp/starsync-root")));
        state.updater.status = crate::update::UpdateStatus {
            phase: crate::update::UpdatePhase::Available,
            manifest: Some(update_test_release("2.0.0", 17, "New notes", None, &[])),
            can_install: true,
            ..Default::default()
        };
        let progress_seen = Arc::new(Mutex::new(Vec::<u8>::new()));
        let progress_log = progress_seen.clone();
        state.updater.test_install = Some(Arc::new(move |_m, _root, _exe, progress| {
            let call = calls_in.fetch_add(1, Ordering::SeqCst);
            progress(10);
            progress_log.lock().unwrap().push(10);
            std::thread::sleep(Duration::from_millis(60));
            progress(100);
            progress_log.lock().unwrap().push(100);
            std::thread::sleep(Duration::from_millis(60));
            if call == 0 {
                Err("Update refused: the download does not match its checksum")
            } else {
                Ok(crate::update::Installed { bundle: true, backup: None })
            }
        }));
        let mut rt = update_runtime(state);
        rt.update(|s, _tx| s.install_update());
        wait_update_rt(&mut rt, "download progress", |rt| {
            rt.state.updater.status.phase == crate::update::UpdatePhase::Downloading
                && rt.state.updater.status.progress == Some(0.1)
        });
        wait_update_rt(&mut rt, "applying phase", |rt| {
            rt.state.updater.status.phase == crate::update::UpdatePhase::Applying
        });
        wait_update_rt(&mut rt, "failed phase", |rt| {
            rt.state.updater.status.phase == crate::update::UpdatePhase::Failed
        });
        assert!(rt.state.updater.status.refused);
        assert!(rt
            .state
            .updater
            .status
            .error
            .as_deref()
            .unwrap_or("")
            .contains("does not match its checksum"));
        frames(&mut rt, 2);
        assert_eq!(element_label(&rt, "update-install").as_deref(), Some("Retry"));
        assert!(rt.find("update-bar").is_some(), "error band stays for retry");

        // Retry succeeds, keeps the notes and reaches Restarting.
        tap(&mut rt, "update-install");
        wait_update_rt(&mut rt, "restarting phase", |rt| {
            rt.state.updater.status.phase == crate::update::UpdatePhase::Restarting
        });
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(rt.state.settings.whats_new_notes.contains("New notes"));
        assert_eq!(progress_seen.lock().unwrap().as_slice(), &[10, 100, 10, 100]);
        frames(&mut rt, 2);
        assert_eq!(
            element_text(&rt, "update-title").as_deref(),
            Some("Restarting into Starsync RS 2.0.0…")
        );
    }

    #[test]
    fn update_check_now_joins_one_already_in_flight() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in = calls.clone();
        let mut state = State::default();
        state.updater.current_version = Some("1.0.0".to_owned());
        state.updater.exe = Some("/tmp/starsync-rs".to_owned());
        state.updater.root_override = Some(None);
        state.updater.test_check = Some(Arc::new(move |_ch, _mirror| {
            calls_in.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(60));
            Ok(update_test_release("1.1.0", 17, "notes", None, &[]))
        }));
        let mut rt = update_runtime(state);
        rt.update(|s, _tx| {
            s.check_now_update();
            s.check_now_update();
        });
        wait_update_rt(&mut rt, "joined check lands", |rt| {
            rt.state.updater.status.phase == crate::update::UpdatePhase::Available
                && rt.state.updater.check_state == crate::update::UpdateCheckState::Done
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1, "second Check now joins the flight");
    }

    #[test]
    fn profile_footer_update_label_uses_updater_state() {
        let mut state = State::default();
        state.settings.name = "Bob".to_owned();
        state.settings.profile_color = "#009688".to_owned();
        state.updater.status = crate::update::UpdateStatus {
            phase: crate::update::UpdatePhase::Available,
            manifest: Some(update_test_release("2.0.0", 17, "", None, &[])),
            can_install: true,
            ..Default::default()
        };
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        tap(&mut rt, "strip-profile");
        frames(&mut rt, 2);
        assert_eq!(
            element_label(&rt, "profile-link-updates").as_deref(),
            Some("Update to 2.0.0")
        );
        assert!(any_text(&rt, "new"), "new pill on the update link");
    }

    #[test]
    fn join_version_gate_you_update_offers_check_for_the_update() {
        use std::sync::{Arc, Mutex};
        let rec = RecordingLink::default();
        let mut state = State::default();
        state.join_address = rune::TextEdit::new("127.0.0.1");
        state.join_port = rune::TextEdit::new("18083");
        state.settings.name = "Rune".to_owned();
        state.settings.profile_color = "#673ab7".to_owned();
        state.inject_link = Some(Box::new(rec.clone()));
        let checked = Arc::new(Mutex::new(0usize));
        let checked_in = checked.clone();
        state.updater.current_version = Some("1.0.0".to_owned());
        state.updater.exe = Some("/tmp/starsync-rs".to_owned());
        state.updater.root_override = Some(Some(std::path::PathBuf::from("/tmp/starsync-root")));
        state.updater.test_check = Some(Arc::new(move |_ch, _mirror| {
            *checked_in.lock().unwrap() += 1;
            Ok(update_test_release("2.0.0", 17, "Update", None, &[]))
        }));
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), env);
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        tap(&mut rt, "strip-join");
        frames(&mut rt, 4);
        tap(&mut rt, "join-submit");
        frames(&mut rt, 6);
        rec.push(sync::link::LinkEvent::Refused {
            code: "version".to_owned(),
            message: "The server runs Starsync 2.0.0 — you need to update".to_owned(),
        });
        frames(&mut rt, 4);
        assert!(rt.find("join-error").is_some());
        assert!(rt.find("join-update").is_some(), "offer to check for the update");
        tap(&mut rt, "join-update");
        wait_update_rt(&mut rt, "version gate check runs", |rt| {
            rt.state.updater.status.phase == crate::update::UpdatePhase::Available
        });
        assert_eq!(*checked.lock().unwrap(), 1);
        assert!(rt.find("update-bar").is_some(), "band appears with the update");
    }

    #[test]
    fn image_lab_scene_renders_every_decode_method_with_decoded_dims() {
        let mut state = State::default();
        scene_image_lab(&mut state);
        let (wake, decoded) = std::sync::mpsc::channel();
        state.image_cache = Some(rune::ImageCache::new(std::sync::Arc::new(move || {
            let _ = wake.send(());
        })));
        let env = Env { system_dark: true, scale: 1.0 };
        let mut rt = Runtime::new(state, view::view, (1440.0, 1200.0), env);
        rt.poll = Some(poll);
        rt.frame(0.0);
        assert!(rt.state.image_lab.is_some(), "scene seeds lab state");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut t = 0.0f64;
        loop {
            let ready = rt
                .state
                .image_lab
                .as_ref()
                .is_some_and(|lab| {
                    !lab.rows.is_empty()
                        && lab.rows.iter().flat_map(|r| r.variants.iter()).all(|v| {
                            v.image.is_ready() && v.image.error().is_none()
                        })
                });
            while decoded.try_recv().is_ok() {}
            t += 1.0 / 60.0;
            rt.frame(t);
            if ready {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "image lab variants decode");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        t += 1.0 / 60.0;
        rt.frame(t);
        for key in [
            "image-lab",
            "image-lab-title",
            "lab-row-poster-title",
            "lab-row-thumb-title",
            "lab-row-detail-title",
            "lab-row-backdrop-title",
            "lab-poster-current",
            "lab-poster-exact",
            "lab-poster-exact-nearest",
            "lab-poster-source",
            "lab-poster-next-step",
            "lab-thumb-current",
            "lab-thumb-exact",
            "lab-thumb-oversample",
            "lab-thumb-source",
            "lab-thumb-next-step",
            "lab-detail-current",
            "lab-detail-exact",
            "lab-detail-oversample",
            "lab-detail-raw-linear",
            "lab-detail-raw-nearest",
            "lab-detail-exact-nearest",
            "lab-backdrop-current",
            "lab-backdrop-exact",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        let dims = |key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .and_then(|e| e.text)
                .unwrap_or_default()
        };
        assert!(
            dims("lab-poster-current-dims").contains("decoded 160×240 px"),
            "current poster decoded dims: {}",
            dims("lab-poster-current-dims")
        );
        assert!(
            dims("lab-poster-exact-dims").contains("decoded 150×225 px"),
            "exact poster decoded dims: {}",
            dims("lab-poster-exact-dims")
        );
        assert!(
            dims("lab-thumb-current-dims").contains("decoded 320×180 px"),
            "current thumb decoded dims: {}",
            dims("lab-thumb-current-dims")
        );
        assert!(
            dims("lab-thumb-exact-dims").contains("decoded 260×146 px"),
            "exact thumb decoded dims: {}",
            dims("lab-thumb-exact-dims")
        );
        let raw_near = dims("lab-detail-raw-nearest-dims");
        assert!(raw_near.contains("Nearest") && raw_near.contains("1600×900"), "{raw_near}");
        assert!(
            dims("lab-backdrop-current-dims").contains("decoded 1280×720 px"),
            "current backdrop dims: {}",
            dims("lab-backdrop-current-dims")
        );
        assert!(
            dims("lab-backdrop-exact-dims").contains("decoded 1410×793 px"),
            "exact backdrop dims: {}",
            dims("lab-backdrop-exact-dims")
        );
    }

    #[test]
    fn pop_layers_fade_and_scale_on_open_and_close() {
        let mut state = State::default();
        scene_context_menu(&mut state);
        let menu = state.context_menu.clone().expect("seeded context menu");
        let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
        assert!(rt.find("jellyfin-menu").is_some(), "menu seeded on first frame");

        rt.update(|s, tx| {
            s.context_menu = None;
            tx.instant();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("jellyfin-menu").is_none(), "menu unmounted");

        rt.update(|s, tx| {
            s.context_menu = Some(menu);
            tx.animated();
        });
        rt.frame(1.0 / 60.0);
        let entering = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("jellyfin-menu"))
            .expect("menu reopens");
        assert!(
            entering.opacity < 0.99 && entering.scale < 0.999,
            "pop layer fades and scales in: opacity {} scale {}",
            entering.opacity,
            entering.scale
        );
        rt.frame(0.35);
        let settled = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("jellyfin-menu"))
            .expect("menu stays");
        assert!((settled.opacity - 1.0).abs() < 1e-3, "pop settles opaque: {}", settled.opacity);
        assert!((settled.scale - 1.0).abs() < 1e-3, "pop settles at scale 1: {}", settled.scale);

        rt.update(|s, tx| {
            s.close_context_menu();
            tx.animated();
        });
        rt.frame(1.0 / 60.0);
        let exiting = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("jellyfin-menu"))
            .expect("closing menu stays for its exit fade");
        assert!(exiting.exiting || exiting.opacity < 0.99, "pop fades out on close");
        rt.frame(0.35);
        assert!(rt.find("jellyfin-menu").is_none(), "menu unmounts after the exit");
    }

    #[test]
    fn poll_driven_update_band_fades_in() {
        use std::sync::Arc;
        let mut state = State::default();
        state.updater.current_version = Some("1.0.0".to_owned());
        state.updater.exe = Some("/tmp/starsync-rs".to_owned());
        state.updater.root_override = Some(Some(std::path::PathBuf::from("/tmp/starsync-root")));
        state.updater.auto_check_enabled = true;
        state.updater.test_check = Some(Arc::new(|_, _| {
            Ok(update_test_release("2.0.0", 17, "Notes line", None, &[]))
        }));
        let mut rt = Runtime::new(state, view::view, (1280.0, 720.0), Env { system_dark: true, scale: 1.0 });
        rt.poll = Some(poll);
        rt.on_key = Some(on_key);
        rt.core_mut().enable_motion_needs_cause();
        rt.frame(0.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut landed = false;
        while !landed {
            rt.frame(1.0 / 60.0);
            landed = rt.state.updater.status.phase == crate::update::UpdatePhase::Available;
            assert!(std::time::Instant::now() < deadline, "update check lands");
            if !landed {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        let bar = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("update-bar"))
            .expect("update bar mounts when the polled check lands");
        assert!(
            bar.opacity < 0.99,
            "poll-driven update bar fades in instead of popping: {}",
            bar.opacity
        );
        rt.frame(0.35);
        let settled = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("update-bar"))
            .expect("update bar stays");
        assert!((settled.opacity - 1.0).abs() < 1e-3, "update bar settles opaque: {}", settled.opacity);
    }

    #[test]
    fn virtualized_files_grid_remount_replays_poster_fade() {
        let mut state = State::default();
        scene_files_demo(&mut state);
        let videos: Vec<_> = (0..160)
            .map(|i| {
                starsync_core::library::LocalFile::new(
                    format!("/demo/Film {i:05} (2023).mkv"),
                    123,
                    0,
                )
            })
            .collect();
        state.files_libs.insert(
            state::files::LIBRARY_PLACE_KEY.to_owned(),
            starsync_core::library::group_local(&videos, &["/demo".into()]),
        );
        let cache = rune::ImageCache::new(std::sync::Arc::new(|| {}));
        let thumb = cache.rgba(8, 12, vec![90u8, 140, 200, 255].repeat(8 * 12));
        assert_eq!(thumb.wait(), Ok([8, 12]));
        for video in &videos {
            state.thumbs.insert(
                video.path.clone(),
                state::files::ThumbEntry {
                    version: (video.size, video.modified_ms),
                    duration_ms: 60_000,
                    image: Some(thumb.clone()),
                    failed: false,
                },
            );
        }
        let mut rt = seeded_library_runtime(state, 1280.0, 720.0);
        rt.set_wheel_glide(false);
        for _ in 0..24 {
            rt.frame(1.0 / 60.0);
        }
        let initial: Vec<String> = rt
            .elements()
            .into_iter()
            .filter_map(|e| e.key)
            .filter(|k| k.starts_with("files-poster-img:"))
            .collect();
        assert!(!initial.is_empty(), "virtualized files grid mounts posters");
        assert!(
            rt.elements()
                .iter()
                .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with("files-poster-img:")))
                .all(|e| e.opacity > 0.99),
            "initial poster fade settles"
        );

        rt.wheel(600.0, 410.0, -2500.0);
        let mut fresh = None;
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
            fresh = rt.elements().into_iter().find(|e| {
                e.key.as_deref().is_some_and(|k| {
                    k.starts_with("files-poster-img:") && !initial.iter().any(|old| old == k)
                })
            });
            if fresh.is_some() {
                break;
            }
        }
        let fresh = fresh.expect("scrolling mounts a new virtualized movie row");
        assert!(
            fresh.opacity < 0.99,
            "a scroll-remounted poster fades in instead of popping: {}",
            fresh.opacity
        );
    }
    #[test]
    fn bundled_lucide_font_keeps_centred_glyph_metrics() {
        // Guards the hmtx fix (lsb = xMin, advance = xMin + xMax): the
        // 2026-12-20 regen silently dropped it and every icon shifted
        // inside its box (#202). Regenerate only via
        // `python3 src/assets/subset-lucide.py <pinned lucide.ttf>`.
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(include_bytes!("assets/lucide.ttf"));
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "4f3984688fb73870585134a61df408df341db8c5c583f3ba3cea34b5305f5e26",
            "lucide.ttf changed: check hmtx lsb/advance centering and update this pin"
        );
    }

    #[test]
    fn strip_avatar_hides_host_badge_when_alone() {
        use starsync_core::{Member, ServerMsg, StateBroadcast};
        let rec = RecordingLink::default();
        let mut rt = online_runtime(&rec);
        rt.state.place = state::Place::Home;
        let st = StateBroadcast {
            event_id: 2,
            transport: "held".to_owned(),
            position: 10.0,
            server_time: "2026-01-01T12:00:00Z".to_owned(),
            media_id: 1,
            wish: "pause".to_owned(),
            members: vec![Member {
                id: "m1".to_owned(),
                name: "Me".to_owned(),
                presence: "in".to_owned(),
                host: true,
                ..Member::default()
            }],
            ..StateBroadcast::default()
        };
        rec.push(sync::link::LinkEvent::Frame(ServerMsg::State(st)));
        frames(&mut rt, 3);
        assert!(rt.find("host-crown").is_none(), "solo playback has no host medal on own avatar");
    }

}
