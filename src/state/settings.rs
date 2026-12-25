//! App settings persistence: the connect form (last-used
//! name/address/password + recents), library folders/recents, and the
//! full Dart settings schema (settings.dart / settings_schema.dart
//! keys and defaults; the closed vocabularies live in
//! `core/src/settings_schema.rs`), in one plain `key=value` file next
//! to the identity file (`settings.txt` beside `identity.txt`), unix
//! 0600, written atomically (temp file + rename) — the same pattern
//! as `IdentityStore`. Values are percent-escaped (`%`, tab, CR, LF)
//! so passwords with `=` or tabs survive; the file never leaves the
//! machine and passwords are never logged or shown in status text.
//!
//! Large avatar payloads live beside the settings file. Legacy inline
//! profiles migrate on their next successful save.
//!
//! Format notes:
//! - Keys are Dart's Hive key names where a Dart key exists
//!   (`hwdecMode`, `subScale`, `playerVolume`, ...) so a stored file
//!   reads like the Flutter app's box; the pre-settings connect-form
//!   keys (`name`, `address`, `recent`, `folder`, ...) are kept and
//!   migrated in place (Pic 8a: `sharp-video` feeds `screenResVideo`
//!   when the new key is absent — the old Rust default was capped,
//!   Dart's is screen-resolution, so an old file keeps its owner's
//!   choice and a fresh install takes Dart's).
//! - Unknown keys are preserved verbatim (raw value, in order) and
//!   written back untouched: a newer build's keys survive this build,
//!   exactly the forward-compat the Hive box gets for free in Dart.
//! - `danmakuStyle` / `whatsNewNotes` are Dart maps; here they are
//!   stored as escaped strings. Danmaku reads its JSON on demand.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use starsync_core::settings_schema::{
    BadgeStyle, ChatPopups, ControlsSize, ControlsSkin, HwdecMode, NotifyStyle, OptionalControl,
    ShaderPreset, ShaderQuality, ThemeMode, WaitDisplay, BRB_HOLD_RANGE, CONTINUE_HOLD_RANGE,
    PLAYER_VOLUME_DEFAULT, PLAYER_VOLUME_MAX, SUB_SCALE_DEFAULT, SUB_SCALE_MAX, SUB_SCALE_MIN,
};
use starsync_core::SpaceTiming;
use starsync_core::protocol::clean_member_color;

use crate::sync::{APP_VERSION, IdentityStore};

/// Recents kept (task scope: "max ~8").
pub const RECENTS_CAP: usize = 8;

/// Our file format's layout version (`schemaVersion` key). Dart's Hive
/// migrations (settings_schema.dart) rewrite typed box values; this
/// file's upgrades are the read-side mappings in `load` (legacy
/// `sharp-video`), so the version only marks the format.
pub const SETTINGS_FILE_VERSION: i64 = 1;

#[derive(Debug, Clone, PartialEq)]
pub struct Recent {
    pub name: String,
    pub address: String,
    pub password: String,
}

/// Identity of a recent server row: lowercase host + numeric port
/// (Dart `RecentServer.key`), so "Host:8080" and "host:8080" are one.
fn recent_key(address: &str) -> String {
    match super::parse_address(address) {
        Some((host, port)) => format!("{}:{port}", host.to_lowercase()),
        None => address.trim().to_lowercase(),
    }
}

/// A link put up before, newest first (Dart `RecentLink`,
/// library_link.dart:23-57): what it showed when put up — title,
/// thumbnail URL, the preview's second line — and when.
#[derive(Debug, Clone, PartialEq)]
pub struct RecentLink {
    pub url: String,
    pub title: String,
    pub thumb: Option<String>,
    pub subtitle: Option<String>,
    /// Put up at (epoch ms); 0 for entries kept before it was.
    pub at_ms: i64,
}

/// What a link turned out to be, kept by URL (Dart `LinkPreview` +
/// `StoredLinkPreview`, library_link.dart:126-148): display text
/// only, never a resolved stream URL or cookie.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredLinkPreview {
    pub title: String,
    pub subtitle: String,
    pub thumb: Option<String>,
    /// Found at (epoch ms).
    pub at_ms: i64,
}

/// Kept link previews at most (Dart `LinkPreviewStore.maxEntries`).
pub const LINK_PREVIEW_CAP: usize = 200;
/// A kept preview shows as-is this long; older, it refreshes
/// quietly behind it (Dart `linkPreviewFreshFor`, 1 day).
pub const LINK_PREVIEW_FRESH_MS: i64 = 86_400_000;

/// Recent links kept (Dart `maxRecentLinks`).
pub const RECENT_LINKS_CAP: usize = 12;

/// Seen-invite fingerprints kept (Dart `maxSeenInvites`).
pub const SEEN_INVITES_CAP: usize = 30;

/// Local files played last (Dart folder_store.dart `maxRecentFiles`,
/// most recent first, no duplicates).
pub const RECENT_FILES_CAP: usize = 30;

/// Dart's default update channel for a running version: dev for a test
/// build (`1.1.3-dev.4`, core `isDevBuild`), else stable.
pub fn default_update_channel(running_version: &str) -> &'static str {
    if running_version.contains("-dev.") {
        "dev"
    } else {
        "stable"
    }
}

#[derive(Debug, Clone)]
pub struct ConnectSettings {
    pub name: String,
    pub address: String,
    pub password: String,
    pub recents: Vec<Recent>,
    /// Library Files folders, in the order they were added (Dart
    /// `FolderStore.folders`; the shell slice put them here — the
    /// local-library slice keeps that shape and adds recents).
    pub folders: Vec<String>,
    /// Local files played last, most recent first (Dart
    /// `FolderStore.recent`).
    pub recent_files: Vec<String>,
    pub recent_links: Vec<RecentLink>,
    /// Kept link previews by URL, oldest first (Dart
    /// `LinkPreviewStore` in the same box).
    pub link_previews: Vec<(String, StoredLinkPreview)>,
    /// An episode this install puts up is continued by the next one
    /// (Dart `autoAdvance`, settings.dart:159; default on).
    pub auto_advance: bool,
    pub queue_simultaneous: bool,
    /// Prepare a complete Matroska file before guests start playing.
    pub guest_subtitles: bool,
    /// The timeline's right-hand time counts down instead of
    /// showing the total (Dart `timeDisplay`, default elapsed).
    pub time_remaining: bool,
    // -- Dart schema (settings.dart signals, same defaults) ----------
    /// The video's volume as last set (0..150): every start begins
    /// there (`playerVolume`, default 100).
    pub player_volume: f64,
    /// Subtitle size, mpv `sub-scale` (0.5..2, default 1).
    pub sub_scale: f64,
    /// Bottom subtitles also move up above the control bar while it
    /// is up (`liftSubtitles`, default off).
    pub lift_subtitles: bool,
    /// Dragging the picture moves the window (`dragVideoMovesWindow`,
    /// default on).
    pub drag_video_moves_window: bool,
    /// The video output renders at the player's size on screen
    /// (`screenResVideo`, Dart default ON; the pre-8a Rust key
    /// `sharp-video` defaulted off and migrates when present).
    pub screen_res_video: bool,
    pub inverse_tone_mapping: bool,
    pub hwdec_mode: HwdecMode,
    pub hwdec_custom: String,
    pub shader_preset: ShaderPreset,
    pub shader_quality: ShaderQuality,
    /// `.glsl` files of the Custom choice, in mpv order.
    pub custom_shaders: Vec<String>,
    /// People's pictures as circles instead of rounded squares
    /// (`avatarShape`; stored wire 'circle'/'rounded').
    pub avatar_circle: bool,
    pub wait_display: WaitDisplay,
    pub badge_style: BadgeStyle,
    /// A row of avatars overlapping or side by side (`avatarRow`:
    /// 'overlap'/'side'); None until picked — follows the shape.
    pub avatar_overlap: Option<bool>,
    /// Held this long, Space is BRB (400..800 ms, default 600).
    pub brb_hold_ms: i64,
    /// Held this long while someone else is BRB, Space continues
    /// without them (1500..3000 ms, default 2000).
    pub continue_hold_ms: i64,
    /// Fresh installs use Minimal. Respect Standard when selected or imported.
    pub controls_skin: ControlsSkin,
    pub controls_size: ControlsSize,
    /// Optional bar buttons switched off in both designs.
    pub hidden_controls: Vec<OptionalControl>,
    /// Leave out of "Latest" what was added long after it aired
    /// (stored; set from the library's Latest menu in Dart).
    pub hide_re_releases: bool,
    /// A 2 px progress line at the bottom while controls are hidden
    /// (default on; gates the Minimal collapsed line).
    pub progress_line: bool,
    /// Send this app's log lines to the server's session log while
    /// in a session (default on; sending is the 8b diagnostics depth).
    pub share_diagnostics: bool,
    /// How notifications show over the full player (default toasts).
    pub notify_style: NotifyStyle,
    /// Look & Feel: follow the system colour scheme or force light/dark
    /// (Rune-port setting; defaults to System).
    pub theme_mode: ThemeMode,
    /// How danmaku lines look, as a JSON object.
    pub danmaku_style: String,
    pub chat_popups: ChatPopups,
    /// Joins and leaves also notify while out/backgrounded
    /// (default off).
    pub notify_people: bool,
    pub seek_popups: bool,
    /// App sounds volume 0..1 (default 1; stored and applied to the
    /// app's own cues, never the video).
    pub sound_volume: f64,
    /// `SfxKind` names switched off one by one.
    pub sounds_off: Vec<String>,
    /// The sound set every sound uses unless overridden per sound
    /// (Dart signal default 'cosmic').
    pub sound_preset: String,
    /// `SfxKind` name -> preset name, per-sound overrides.
    pub sound_preset_for: Vec<(String, String)>,
    /// The offline welcome band's × was pressed.
    pub welcome_dismissed: bool,
    /// Signed stable/dev feeds or the explicitly selected GitHub Actions channel.
    pub update_channel: String,
    /// An extra address for the signed config (a mirror); '' none.
    pub config_address: String,
    /// The AnimeFlow address a server offered ('' none; the Schedule
    /// is a deferred extra).
    pub anime_flow_address: String,
    /// What's new: the version whose card was shown ('' none).
    pub whats_new_seen: String,
    /// What's new notes as JSON (Dart `whatsNewNotes` map preserved as
    /// text; `ReleaseNotes` from the signed manifest).
    pub whats_new_notes: String,
    /// The settings file was missing/empty at load: a fresh install
    /// (Dart `AppSettings.freshInstall`); in-memory only.
    pub fresh_install: bool,
    // -- profile (identity.dart Profile) ------------------------------
    /// Your colour as sent in hello/profile updates (`#rrggbb`;
    /// default the first swatch, deepPurple).
    pub profile_color: String,
    /// Your cropped picture as sent in hello/profile updates:
    /// base64 PNG ('' shows the initial on [profile_color]).
    /// Replace on change so the decoded image can track allocation identity.
    pub avatar_png_b64: Arc<str>,
    // -- your server (connect_prefs.dart ConnectForm) -----------------
    /// Where friends reach your server once you Invite (default
    /// '8080'); stored only — embedded hosting is post-MVP here.
    pub host_port: String,
    /// Asked of every friend joining your server; blank lets in
    /// anyone who reaches the port. Stored only, same reason.
    pub host_secret: String,
    // -- web links (yt-dlp cookies) ------------------------------------
    /// A cookies.txt / JSON export picked in Settings ('' none).
    pub ytdlp_cookies_file: String,
    /// Cookies from a browser ('' with empty profile = none set).
    pub ytdlp_cookies_browser: String,
    pub ytdlp_cookies_profile: String,
    /// Invite fingerprints the join prompt already asked about
    /// (joined or dismissed), newest last, capped
    /// ([`SEEN_INVITES_CAP`]); the links themselves are never stored
    /// (Dart `ConnectStore.seenInvite`/`rememberInvite`).
    pub seen_invites: Vec<String>,
    /// Unknown keys preserved verbatim: (key, raw value as written),
    /// in file order. Written back untouched on every save.
    extra: Vec<(String, String)>,
    path: Option<PathBuf>,
    // Shared between snapshots. Only the FIFO writer takes this lock after load.
    stored_avatar: Arc<Mutex<Option<StoredAvatar>>>,
    // Per snapshot, so an explicit clear cannot affect an earlier queued save.
    unavailable_avatar: Option<String>,
}

impl Default for ConnectSettings {
    fn default() -> Self {
        Self::ephemeral()
    }
}

fn parse_bool(value: &str) -> bool {
    value == "1"
}

fn parse_f64(value: &str) -> Option<f64> {
    let v: f64 = value.trim().parse().ok()?;
    v.is_finite().then_some(v)
}

impl ConnectSettings {
    /// Empty settings with no file behind them (`State::default` and
    /// tests must not touch the disk). Defaults are Dart's
    /// (settings.dart signals), except `controls_skin` (Minimal here;
    /// Dart Standard — see the field doc).
    pub fn ephemeral() -> Self {
        Self {
            name: String::new(),
            address: String::new(),
            password: String::new(),
            recents: Vec::new(),
            folders: Vec::new(),
            recent_files: Vec::new(),
            recent_links: Vec::new(),
            link_previews: Vec::new(),
            queue_simultaneous: false,
            auto_advance: true,
            guest_subtitles: false,
            time_remaining: false,
            player_volume: PLAYER_VOLUME_DEFAULT,
            sub_scale: SUB_SCALE_DEFAULT,
            lift_subtitles: false,
            drag_video_moves_window: true,
            screen_res_video: true,
            inverse_tone_mapping: false,
            hwdec_mode: HwdecMode::Auto,
            hwdec_custom: String::new(),
            shader_preset: ShaderPreset::Off,
            shader_quality: ShaderQuality::Hq,
            custom_shaders: Vec::new(),
            avatar_circle: false,
            wait_display: WaitDisplay::Pill,
            badge_style: BadgeStyle::Icons,
            avatar_overlap: None,
            brb_hold_ms: BRB_HOLD_RANGE.2,
            continue_hold_ms: CONTINUE_HOLD_RANGE.2,
            controls_skin: ControlsSkin::Minimal,
            controls_size: ControlsSize::Normal,
            hidden_controls: Vec::new(),
            hide_re_releases: true,
            progress_line: true,
            share_diagnostics: true,
            notify_style: NotifyStyle::Toasts,
            theme_mode: ThemeMode::System,
            danmaku_style: String::new(),
            chat_popups: ChatPopups::All,
            notify_people: false,
            seek_popups: true,
            sound_volume: 1.0,
            sounds_off: Vec::new(),
            sound_preset: "cosmic".to_owned(),
            sound_preset_for: Vec::new(),
            welcome_dismissed: false,
            update_channel: default_update_channel(APP_VERSION).to_owned(),
            config_address: String::new(),
            anime_flow_address: String::new(),
            whats_new_seen: String::new(),
            whats_new_notes: String::new(),
            fresh_install: false,
            profile_color: starsync_core::settings_schema::DEFAULT_PROFILE_COLOR.to_owned(),
            avatar_png_b64: Arc::from(""),
            host_port: "8080".to_owned(),
            host_secret: String::new(),
            ytdlp_cookies_file: String::new(),
            ytdlp_cookies_browser: String::new(),
            ytdlp_cookies_profile: String::new(),
            seen_invites: Vec::new(),
            extra: Vec::new(),
            path: None,
            stored_avatar: Arc::default(),
            unavailable_avatar: None,
        }
    }

    pub fn load(path: PathBuf) -> Self {
        let mut settings = Self {
            path: Some(path.clone()),
            ..Self::ephemeral()
        };
        let mut screen_res: Option<bool> = None;
        let mut legacy_sharp: Option<bool> = None;
        let mut legacy_mpv_controls: Option<bool> = None;
        let mut avatar_id = None;
        let mut stored_skin: Option<String> = None;
        let text = std::fs::read_to_string(&path).ok();
        settings.fresh_install = text
            .as_deref()
            .is_none_or(|text| text.trim().is_empty());
        if let Some(text) = text {
            for line in text.lines() {
                let Some((key, raw_value)) = line.split_once('=') else {
                    continue;
                };
                let key = key.trim();
                if key.is_empty() {
                    continue;
                }
                // Split composite records before decoding escaped tabs. Empty
                // trailing fields are significant, even for title-only previews.
                let value = match key {
                    // Files imported by older builds escaped the whole
                    // composite, leaving %09 separators instead of tabs.
                    "recent" | "link" | "linkpreview" if !raw_value.contains('\t') => {
                        raw_value.replace("%09", "\t")
                    }
                    "recent" | "link" | "linkpreview" => raw_value.to_owned(),
                    _ => unescape(raw_value.trim()),
                };
                match key {
                    "name" => settings.name = value,
                    "address" => settings.address = value,
                    "password" => settings.password = value,
                    "recent" => {
                        let mut parts = value.splitn(3, '\t');
                        let (Some(name), Some(address), Some(password)) =
                            (parts.next(), parts.next(), parts.next())
                        else {
                            continue;
                        };
                        let recent = Recent {
                            name: unescape(name),
                            address: unescape(address),
                            password: unescape(password),
                        };
                        // Older builds kept a row per profile name; one per
                        // server now (first is newest).
                        if !settings.recents.iter().any(|r| recent_key(&r.address) == recent_key(&recent.address)) {
                            settings.recents.push(recent);
                        }
                    }
                    "folder" => {
                        if !value.is_empty() && !settings.folders.contains(&value) {
                            settings.folders.push(value);
                        }
                    }
                    "recentfile" => {
                        if !value.is_empty() && !settings.recent_files.contains(&value) {
                            settings.recent_files.push(value);
                        }
                    }
                    "link" => {
                        // url \t title [\t thumb [\t subtitle [\t at_ms]]]
                        // (older 2-field lines read with defaults).
                        let mut parts = value.splitn(5, '\t');
                        if let Some(url) = parts.next() {
                            let title = unescape(parts.next().unwrap_or(""));
                            let thumb = parts.next().filter(|s| !s.is_empty()).map(unescape);
                            let subtitle = parts.next().filter(|s| !s.is_empty()).map(unescape);
                            let at_ms = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                            if !url.is_empty() {
                                settings.recent_links.push(RecentLink {
                                    url: unescape(url),
                                    title,
                                    thumb,
                                    subtitle,
                                    at_ms,
                                });
                            }
                        }
                    }
                    "linkpreview" => {
                        // url \t at_ms \t title \t subtitle [\t thumb]
                        let mut parts = value.splitn(5, '\t');
                        if let (Some(url), Some(at), Some(title), Some(sub)) =
                            (parts.next(), parts.next(), parts.next(), parts.next())
                        {
                            if !url.is_empty() && !title.is_empty() {
                                settings.link_previews.push((
                                    unescape(url),
                                    StoredLinkPreview {
                                        title: unescape(title),
                                        subtitle: unescape(sub),
                                        thumb: parts.next().filter(|s| !s.is_empty()).map(unescape),
                                        at_ms: at.parse().unwrap_or(0),
                                    },
                                ));
                            }
                        }
                    }
                    "guestSubtitles" => settings.guest_subtitles = parse_bool(&value),
                    "queueSimultaneous" => settings.queue_simultaneous = value == "1",
                    "auto-advance" | "autoAdvance" => settings.auto_advance = value != "0",
                    "sharp-video" => legacy_sharp = Some(parse_bool(&value)),
                    "screenResVideo" => screen_res = Some(parse_bool(&value)),
                    "inverseToneMapping" => settings.inverse_tone_mapping = parse_bool(&value),
                    "time-remaining" | "timeDisplay" => {
                        settings.time_remaining = if key == "timeDisplay" {
                            value == "remaining"
                        } else {
                            parse_bool(&value)
                        }
                    }
                    "schemaVersion" => {}
                    "playerVolume" => {
                        if let Some(v) = parse_f64(&value) {
                            settings.player_volume = v.clamp(0.0, PLAYER_VOLUME_MAX);
                        }
                    }
                    "subScale" => {
                        if let Some(v) = parse_f64(&value) {
                            settings.sub_scale = v.clamp(SUB_SCALE_MIN, SUB_SCALE_MAX);
                        }
                    }
                    "liftSubtitles" => settings.lift_subtitles = parse_bool(&value),
                    "dragVideoMovesWindow" => {
                        settings.drag_video_moves_window = parse_bool(&value)
                    }
                    "hwdecMode" => settings.hwdec_mode = HwdecMode::from_wire(&value),
                    "hwdecCustom" => settings.hwdec_custom = value,
                    "shaderPreset" => settings.shader_preset = ShaderPreset::from_wire(&value),
                    "shaderQuality" => settings.shader_quality = ShaderQuality::from_wire(&value),
                    "customShaders" => {
                        if !value.is_empty() {
                            settings.custom_shaders.push(value);
                        }
                    }
                    "avatarShape" => settings.avatar_circle = value == "circle",
                    "waitDisplay" => settings.wait_display = WaitDisplay::from_wire(&value),
                    "badgeStyle" => settings.badge_style = BadgeStyle::from_wire(&value),
                    "avatarRow" => {
                        settings.avatar_overlap = match value.as_str() {
                            "overlap" => Some(true),
                            "side" => Some(false),
                            _ => None,
                        }
                    }
                    "brbHoldMs" => {
                        if let Ok(v) = value.trim().parse::<i64>() {
                            settings.brb_hold_ms = v.clamp(BRB_HOLD_RANGE.0, BRB_HOLD_RANGE.1);
                        }
                    }
                    "continueHoldMs" => {
                        if let Ok(v) = value.trim().parse::<i64>() {
                            settings.continue_hold_ms = v.clamp(CONTINUE_HOLD_RANGE.0, CONTINUE_HOLD_RANGE.1);
                        }
                    }
                    "controlsSkin" => stored_skin = Some(value),
                    "mpvControls" => legacy_mpv_controls = Some(parse_bool(&value)),
                    "controlsSize" => settings.controls_size = ControlsSize::from_wire(&value),
                    "hiddenControls" => {
                        settings.hidden_controls = value
                            .split(',')
                            .filter_map(|name| OptionalControl::from_wire(name.trim()))
                            .collect();
                    }
                    "hideReReleases" => settings.hide_re_releases = parse_bool(&value),
                    "progressLine" => settings.progress_line = parse_bool(&value),
                    "shareDiagnostics" => settings.share_diagnostics = parse_bool(&value),
                    "notifyStyle" => settings.notify_style = NotifyStyle::from_wire(&value),
                    "themeMode" => settings.theme_mode = ThemeMode::from_wire(&value),
                    "danmakuStyle" => settings.danmaku_style = value,
                    "chatPopups" => settings.chat_popups = ChatPopups::from_wire(&value),
                    "seekPopups" => settings.seek_popups = parse_bool(&value),
                    "notifyPeople" => settings.notify_people = parse_bool(&value),
                    "soundVolume" => {
                        if let Some(v) = parse_f64(&value) {
                            settings.sound_volume = v.clamp(0.0, 1.0);
                        }
                    }
                    "soundsOff" => {
                        settings.sounds_off =
                            value.split(',').filter(|k| !k.trim().is_empty()).map(|k| k.trim().to_owned()).collect();
                    }
                    "soundPreset" => {
                        if !value.is_empty() {
                            settings.sound_preset = value;
                        }
                    }
                    "soundPresetFor" => {
                        settings.sound_preset_for = value
                            .split(';')
                            .filter_map(|pair| {
                                let (kind, preset) = pair.split_once('=')?;
                                let kind = kind.trim();
                                let preset = preset.trim();
                                if kind.is_empty() || preset.is_empty() {
                                    None
                                } else {
                                    Some((kind.to_owned(), preset.to_owned()))
                                }
                            })
                            .collect();
                    }
                    "welcomeDismissed" => settings.welcome_dismissed = parse_bool(&value),
                    "updateChannel" => {
                        if crate::update::UpdateChannel::from_setting(&value).is_some() {
                            settings.update_channel = value;
                        }
                    }
                    "configAddress" => settings.config_address = value,
                    "animeFlowAddress" => settings.anime_flow_address = value,
                    "whatsNewSeen" => settings.whats_new_seen = value,
                    "whatsNewNotes" => settings.whats_new_notes = value,
                    "profileColor" => {
                        let cleaned = clean_member_color(&value);
                        if !cleaned.is_empty() {
                            settings.profile_color = cleaned;
                        }
                    }
                    "avatarPng" => settings.avatar_png_b64 = value.into(),
                    "avatarSha256" if valid_avatar_id(&value) => avatar_id = Some(value),
                    "hostPort" => {
                        if !value.trim().is_empty() {
                            settings.host_port = value;
                        }
                    }
                    "hostSecret" => settings.host_secret = value,
                    "ytdlpCookiesFile" => settings.ytdlp_cookies_file = value,
                    "ytdlpCookiesBrowser" => settings.ytdlp_cookies_browser = value,
                    "ytdlpCookiesProfile" => settings.ytdlp_cookies_profile = value,
                    "seenInvite" => {
                        if !value.is_empty() && !settings.seen_invites.contains(&value) {
                            settings.seen_invites.push(value);
                        }
                    }
                    // Forward compat: a key this build does not know is
                    // kept byte-for-byte and written back untouched.
                    _ => settings.extra.push((key.to_owned(), raw_value.to_owned())),
                }
            }
        }
        if settings.avatar_png_b64.is_empty() && let Some(id) = avatar_id {
            let mut payload = String::new();
            if let Ok(file) = std::fs::File::open(avatar_path(&path, &id))
                && file.take(AVATAR_LIMIT as u64 + 1).read_to_string(&mut payload).is_ok()
                && payload.len() <= AVATAR_LIMIT
                && avatar_digest(&payload) == id
            {
                settings.avatar_png_b64 = payload.into();
            } else {
                // The sidecar may be temporarily inaccessible or restored
                // separately from settings.txt. Keep its reference until the
                // user explicitly removes or replaces the avatar.
                settings.unavailable_avatar = Some(id.clone());
            }
            settings.stored_avatar = Arc::new(Mutex::new(Some(StoredAvatar {
                id, payload: settings.avatar_png_b64.clone(),
            })));
        }
        // Migration 8a: the pre-schema `sharp-video` key (Rust default
        // off) feeds `screenResVideo` only when the schema key is
        // absent; a fresh install takes Dart's default (on).
        if screen_res.is_none() {
            if let Some(sharp) = legacy_sharp {
                settings.screen_res_video = sharp;
            }
        } else {
            settings.screen_res_video = screen_res.expect("checked is_some");
        }
        // Controls skin: stored name, else the legacy mpvControls flag
        // (Dart fromStored). A fresh file (neither key) keeps this
        // build's Minimal default rather than Dart's Standard.
        if stored_skin.is_some() || legacy_mpv_controls.is_some() {
            settings.controls_skin =
                ControlsSkin::from_stored(stored_skin.as_deref(), legacy_mpv_controls);
        }
        settings.recents.truncate(RECENTS_CAP);
        settings.recent_links.truncate(RECENT_LINKS_CAP);
        settings.recent_files.truncate(RECENT_FILES_CAP);
        while settings.seen_invites.len() > SEEN_INVITES_CAP {
            settings.seen_invites.remove(0);
        }
        settings
    }

    /// `settings.txt` beside the identity file (same data dir).
    pub fn load_default() -> Self {
        let path = crate::platform::paths::data_dir_current().join("settings.txt");
        Self::load(path)
    }

    /// The data directory the settings file lives in (shader
    /// extraction, logs folder); `None` for ephemeral settings.
    pub fn dir(&self) -> Option<&Path> {
        self.path.as_deref().and_then(Path::parent)
    }

    /// Record a connect attempt as the last-used values and the newest
    /// recent (one row per server, newest first like Dart's
    /// `RecentServer.key`), then persist.
    pub fn record(&mut self, name: &str, address: &str, password: &str) {
        self.name = name.to_owned();
        self.address = address.to_owned();
        self.password = password.to_owned();
        let key = recent_key(address);
        self.recents.retain(|r| recent_key(&r.address) != key);
        self.recents.insert(
            0,
            Recent {
                name: name.to_owned(),
                address: address.to_owned(),
                password: password.to_owned(),
            },
        );
        self.recents.truncate(RECENTS_CAP);
        self.persist();
    }

    /// Add a Library folder (deduped), then persist.
    pub fn add_folder(&mut self, path: &str) {
        let path = path.trim();
        if path.is_empty() || self.folders.iter().any(|f| f == path) {
            return;
        }
        self.folders.push(path.to_owned());
        self.persist();
    }

    pub fn remove_folder(&mut self, index: usize) {
        if index < self.folders.len() {
            self.folders.remove(index);
            self.persist();
        }
    }

    pub fn remove_folder_path(&mut self, path: &str) {
        self.folders.retain(|f| f != path);
        self.persist();
    }

    /// Moves [path] to the top of the recent files (Dart
    /// `FolderStore.addRecent`).
    pub fn add_recent_file(&mut self, path: &str) {
        self.recent_files.retain(|p| p != path);
        self.recent_files.insert(0, path.to_owned());
        self.recent_files.truncate(RECENT_FILES_CAP);
        self.persist();
    }

    pub fn remove_recent_file(&mut self, path: &str) {
        self.recent_files.retain(|p| p != path);
        self.persist();
    }

    /// Persist the player toggles (auto-advance / sharp video /
    /// remaining-time) probed by the Minimal player's panel.
    pub fn set_player_toggles(&mut self, auto_advance: bool, screen_res_video: bool, time_remaining: bool) {
        self.auto_advance = auto_advance;
        self.screen_res_video = screen_res_video;
        self.time_remaining = time_remaining;
        self.persist();
    }

    /// Remember a just-put-up link with what it showed (newest
    /// first, deduped by URL, capped at 12 — Dart `pushRecentLink` +
    /// `recentLinkFor`), then persist. [at_ms] is epoch ms.
    pub fn add_recent_link(
        &mut self,
        url: &str,
        title: &str,
        thumb: Option<String>,
        subtitle: Option<String>,
        at_ms: i64,
    ) {
        let url = url.trim();
        if url.is_empty() {
            return;
        }
        self.recent_links.retain(|l| l.url != url);
        self.recent_links.insert(
            0,
            RecentLink {
                url: url.to_owned(),
                title: title.to_owned(),
                thumb,
                subtitle,
                at_ms,
            },
        );
        self.recent_links.truncate(RECENT_LINKS_CAP);
        self.persist();
    }

    /// A kept preview for [url] (Dart `LinkPreviewStore.lookup`).
    pub fn link_preview(&self, url: &str) -> Option<&StoredLinkPreview> {
        self.link_previews.iter().rev().find(|(u, _)| u == url).map(|(_, p)| p)
    }

    /// Keep what [url] turned out to be (Dart `LinkPreviewStore.put`):
    /// a put moves the entry to the newest end; at most
    /// [`LINK_PREVIEW_CAP`], oldest go. Display text only.
    pub fn put_link_preview(&mut self, url: &str, preview: StoredLinkPreview) {
        self.link_previews.retain(|(u, _)| u != url);
        self.link_previews.push((url.to_owned(), preview));
        while self.link_previews.len() > LINK_PREVIEW_CAP {
            self.link_previews.remove(0);
        }
        self.persist();
    }

    /// Forget a kept preview (a probe with a problem forgets what
    /// was kept, Dart `put` with problem != null).
    pub fn forget_link_preview(&mut self, url: &str) {
        let before = self.link_previews.len();
        self.link_previews.retain(|(u, _)| u != url);
        if self.link_previews.len() != before {
            self.persist();
        }
    }

    pub fn remove_recent_link(&mut self, index: usize) {
        if index < self.recent_links.len() {
            self.recent_links.remove(index);
            self.persist();
        }
    }

    /// Forget one recent by index (the popover's ×; Dart
    /// `forms.forget`), then persist.
    pub fn forget_recent(&mut self, index: usize) {
        if index < self.recents.len() {
            self.recents.remove(index);
            self.persist();
        }
    }

    /// Clear every recent (Party → Recent servers has no clear-all in
    /// Dart — only per-row forget; kept for parity of the store API).
    pub fn clear_recents(&mut self) {
        self.recents.clear();
        self.persist();
    }

    pub fn set_guest_subtitles(&mut self, on: bool) {
        self.guest_subtitles = on;
        self.persist();
    }

    pub fn set_queue_simultaneous(&mut self, on: bool) {
        self.queue_simultaneous = on;
        self.persist();
    }

    pub fn set_auto_advance(&mut self, on: bool) {
        self.auto_advance = on;
        self.persist();
    }

    // -- schema setters (Dart AppSettings setters: clamp, store) -----

    pub fn set_player_volume(&mut self, volume: f64) {
        self.player_volume = volume.clamp(0.0, PLAYER_VOLUME_MAX);
        self.queue_save(true);
    }

    pub fn set_sub_scale(&mut self, value: f64) {
        self.sub_scale = value.clamp(SUB_SCALE_MIN, SUB_SCALE_MAX);
        self.queue_save(true);
    }

    pub fn set_lift_subtitles(&mut self, on: bool) {
        self.lift_subtitles = on;
        self.persist();
    }

    pub fn set_drag_video_moves_window(&mut self, on: bool) {
        self.drag_video_moves_window = on;
        self.persist();
    }

    pub fn set_screen_res_video(&mut self, on: bool) {
        self.screen_res_video = on;
        self.persist();
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn set_inverse_tone_mapping(&mut self, on: bool) {
        self.inverse_tone_mapping = on;
        self.persist();
    }

    pub fn set_hwdec_mode(&mut self, mode: HwdecMode) {
        self.hwdec_mode = mode;
        self.persist();
    }

    pub fn set_hwdec_custom(&mut self, value: &str) {
        self.hwdec_custom = value.to_owned();
        self.persist();
    }

    /// The mpv `hwdec` value to use: `SYNC_RELAY_HWDEC` wins when set
    /// (Dart `applyHwdecLive` and player start), else the setting's.
    pub fn effective_hwdec(&self) -> String {
        if let Ok(env) = std::env::var("SYNC_RELAY_HWDEC") {
            if !env.trim().is_empty() {
                return env.trim().to_owned();
            }
        }
        self.hwdec_mode.value(&self.hwdec_custom)
    }

    pub fn set_shader_preset(&mut self, preset: ShaderPreset) {
        self.shader_preset = preset;
        self.persist();
    }

    pub fn set_shader_quality(&mut self, quality: ShaderQuality) {
        self.shader_quality = quality;
        self.persist();
    }

    pub fn set_custom_shaders(&mut self, paths: Vec<String>) {
        self.custom_shaders = paths;
        self.persist();
    }

    /// Add shader files not already listed (Dart `CustomShaderFiles._addFiles`).
    pub fn add_custom_shaders(&mut self, paths: &[String]) {
        let mut added = false;
        for path in paths {
            if !self.custom_shaders.contains(path) {
                self.custom_shaders.push(path.clone());
                added = true;
            }
        }
        if added {
            self.persist();
        }
    }

    pub fn remove_custom_shader(&mut self, index: usize) {
        if index < self.custom_shaders.len() {
            self.custom_shaders.remove(index);
            self.persist();
        }
    }

    pub fn set_avatar_circle(&mut self, circle: bool) {
        self.avatar_circle = circle;
        self.persist();
    }

    pub fn set_wait_display(&mut self, display: WaitDisplay) {
        self.wait_display = display;
        self.persist();
    }

    pub fn set_badge_style(&mut self, style: BadgeStyle) {
        self.badge_style = style;
        self.persist();
    }

    pub fn set_avatar_overlap(&mut self, overlap: bool) {
        self.avatar_overlap = Some(overlap);
        self.persist();
    }

    /// Whether a row of avatars overlaps: the picked value, else the
    /// shape's (circles overlap, rounded squares side by side).
    pub fn overlap_avatars(&self) -> bool {
        self.avatar_overlap.unwrap_or(self.avatar_circle)
    }

    pub fn set_brb_hold(&mut self, ms: i64) {
        self.brb_hold_ms = ms.clamp(BRB_HOLD_RANGE.0, BRB_HOLD_RANGE.1);
        self.queue_save(true);
    }

    pub fn set_continue_hold(&mut self, ms: i64) {
        self.continue_hold_ms = ms.clamp(CONTINUE_HOLD_RANGE.0, CONTINUE_HOLD_RANGE.1);
        self.queue_save(true);
    }

    /// The Space gesture's timings from these settings (the tap/words
    /// constants stay Dart's).
    pub fn space_timing(&self) -> SpaceTiming {
        SpaceTiming {
            brb_hold_ms: self.brb_hold_ms,
            continue_hold_ms: self.continue_hold_ms,
            ..SpaceTiming::default()
        }
    }

    pub fn set_controls_skin(&mut self, skin: ControlsSkin) {
        self.controls_skin = skin;
        self.persist();
    }

    pub fn set_controls_size(&mut self, size: ControlsSize) {
        self.controls_size = size;
        self.persist();
    }

    pub fn set_control_shown(&mut self, control: OptionalControl, shown: bool) {
        if shown {
            self.hidden_controls.retain(|c| *c != control);
        } else if !self.hidden_controls.contains(&control) {
            self.hidden_controls.push(control);
        }
        self.persist();
    }

    pub fn set_progress_line(&mut self, on: bool) {
        self.progress_line = on;
        self.persist();
    }

    pub fn set_hide_re_releases(&mut self, on: bool) {
        self.hide_re_releases = on;
        self.persist();
    }

    pub fn set_share_diagnostics(&mut self, on: bool) {
        self.share_diagnostics = on;
        self.persist();
    }

    pub fn set_danmaku_style(&mut self, style: crate::danmaku::DanmakuStyle) {
        self.danmaku_style = style.to_json().to_string();
        self.queue_save(true);
    }

    pub fn set_notify_style(&mut self, style: NotifyStyle) {
        self.notify_style = style;
        self.persist();
    }

    pub fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.theme_mode = mode;
        self.persist();
    }

    /// Whether to paint the dark palette for [system_dark].
    pub fn is_dark(&self, system_dark: bool) -> bool {
        self.theme_mode.is_dark(system_dark)
    }

    pub fn set_chat_popups(&mut self, mode: ChatPopups) {
        self.chat_popups = mode;
        self.persist();
    }

    pub fn set_seek_popups(&mut self, on: bool) {
        self.seek_popups = on;
        self.persist();
    }

    pub fn set_notify_people(&mut self, on: bool) {
        self.notify_people = on;
        self.persist();
    }

    pub fn set_sound_volume(&mut self, value: f64) {
        self.sound_volume = value.clamp(0.0, 1.0);
        self.queue_save(true);
    }

    pub fn set_sound_on(&mut self, kind: &str, on: bool) {
        if on {
            self.sounds_off.retain(|k| k != kind);
        } else if !self.sounds_off.iter().any(|k| k == kind) {
            self.sounds_off.push(kind.to_owned());
        }
        self.persist();
    }

    pub fn sound_on(&self, kind: &str) -> bool {
        !self.sounds_off.iter().any(|k| k == kind)
    }

    pub fn set_sound_preset(&mut self, preset: &str) {
        self.sound_preset = preset.to_owned();
        self.persist();
    }

    /// [preset] None: the sound follows the overall set again.
    pub fn set_sound_preset_for(&mut self, kind: &str, preset: Option<&str>) {
        match preset {
            None => self.sound_preset_for.retain(|(k, _)| k != kind),
            Some(preset) => {
                if let Some(slot) = self.sound_preset_for.iter_mut().find(|(k, _)| k == kind) {
                    slot.1 = preset.to_owned();
                } else {
                    self.sound_preset_for.push((kind.to_owned(), preset.to_owned()));
                }
            }
        }
        self.persist();
    }

    pub fn sound_preset_for_kind(&self, kind: &str) -> Option<&str> {
        self.sound_preset_for
            .iter()
            .find(|(k, _)| k == kind)
            .map(|(_, v)| v.as_str())
    }

    pub fn dismiss_welcome(&mut self) {
        self.welcome_dismissed = true;
        self.persist();
    }

    /// Record the version whose What's-new card was shown (or installed
    /// fresh), keeping the notes it carried.
    pub fn set_whats_new_seen_only(&mut self, version: &str) {
        if self.whats_new_seen == version {
            return;
        }
        self.whats_new_seen = version.to_owned();
        self.persist();
    }

    /// Keep notes for an installed or current version (`WhatsNew` notes).
    pub fn set_whats_new_notes(&mut self, notes: &str) {
        if self.whats_new_notes == notes {
            return;
        }
        self.whats_new_notes = notes.to_owned();
        self.persist();
    }

    pub fn set_update_channel(&mut self, channel: &str) {
        if crate::update::UpdateChannel::from_setting(channel).is_some() {
            self.update_channel = channel.to_owned();
            self.persist();
        }
    }

    pub fn set_config_address(&mut self, url: &str) {
        self.config_address = url.trim().to_owned();
        self.persist();
    }

    /// Keeps [url] as the AnimeFlow address (a server offered it);
    /// empty or the same changes nothing (Dart `rememberAnimeFlow`).
    pub fn remember_anime_flow(&mut self, url: &str) {
        let url = url.trim();
        if url.is_empty() || url == self.anime_flow_address {
            return;
        }
        self.anime_flow_address = url.to_owned();
        self.persist();
    }

    pub fn set_host_port(&mut self, port: &str) {
        self.host_port = port.trim().to_owned();
        self.persist();
    }

    pub fn set_host_secret(&mut self, secret: &str) {
        self.host_secret = secret.to_owned();
        self.persist();
    }

    pub fn set_ytdlp_cookies_file(&mut self, path: &str) {
        self.ytdlp_cookies_file = path.trim().to_owned();
        self.ytdlp_cookies_browser.clear();
        self.ytdlp_cookies_profile.clear();
        self.persist();
    }

    pub fn set_ytdlp_cookies_browser(&mut self, browser: &str, profile: &str) {
        self.ytdlp_cookies_browser = browser.trim().to_owned();
        self.ytdlp_cookies_profile = profile.trim().to_owned();
        self.ytdlp_cookies_file.clear();
        self.persist();
    }

    pub fn clear_ytdlp_cookies(&mut self) {
        self.ytdlp_cookies_file.clear();
        self.ytdlp_cookies_browser.clear();
        self.ytdlp_cookies_profile.clear();
        self.persist();
    }

    /// Whether this invite fingerprint was already asked about
    /// (Dart `seenInvite`).
    pub fn seen_invite(&self, fingerprint: &str) -> bool {
        self.seen_invites.iter().any(|f| f == fingerprint)
    }

    /// Remember an invite fingerprint (newest last, deduped, capped
    /// at [`SEEN_INVITES_CAP`]), then persist (Dart
    /// `rememberInvite`).
    pub fn remember_invite(&mut self, fingerprint: &str) {
        self.seen_invites.retain(|f| f != fingerprint);
        self.seen_invites.push(fingerprint.to_owned());
        while self.seen_invites.len() > SEEN_INVITES_CAP {
            self.seen_invites.remove(0);
        }
        self.persist();
    }

    // -- profile (identity.dart Profile) ------------------------------

    /// Your display name (the connect form's name is the profile's).
    /// Trims and caps at 32 chars (Dart's field maxLength); empty
    /// changes nothing (Dart `setName` ignores empties). Returns
    /// whether the stored name changed.
    pub fn set_profile_name(&mut self, value: &str) -> bool {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return false;
        }
        let capped: String = trimmed.chars().take(32).collect();
        if capped == self.name {
            return false;
        }
        self.name = capped;
        self.persist();
        true
    }

    /// Your colour wire (`#rrggbb`); an invalid value changes nothing.
    pub fn set_profile_color_wire(&mut self, wire: &str) -> bool {
        let cleaned = clean_member_color(wire);
        if cleaned.is_empty() || cleaned == self.profile_color {
            return false;
        }
        self.profile_color = cleaned;
        self.queue_save(true);
        true
    }

    /// Store the avatar picture's base64 PNG ('' = none, as sent in
    /// hello/profile updates).
    pub fn set_avatar_b64(&mut self, b64: String) {
        if b64 != self.avatar_png_b64.as_ref() || self.unavailable_avatar.is_some() {
            self.unavailable_avatar = None;
            self.avatar_png_b64 = b64.into();
            self.persist();
        }
    }

    pub fn clear_avatar(&mut self) {
        self.set_avatar_b64(String::new());
    }

    /// The avatar PNG bytes behind the stored base64, if any.
    pub fn avatar_png_bytes(&self) -> Option<Vec<u8>> {
        if self.avatar_png_b64.is_empty() {
            None
        } else {
            base64_decode(&self.avatar_png_b64)
        }
    }

    /// Picker output already fits the wire. Preserve the legacy path for
    /// whitespace, malformed input, noncanonical padding and oversized files.
    pub(crate) fn avatar_for_hello(&self) -> Arc<str> {
        let raw = self.avatar_png_b64.as_ref();
        if raw.len() <= starsync_core::constants::MAX_AVATAR_BYTES as usize
            && canonical_avatar(raw)
        {
            return self.avatar_png_b64.clone();
        }
        self.avatar_png_bytes()
            .and_then(|png| avatar_wire_base64(&png).ok())
            .unwrap_or_default()
            .into()
    }

    /// Decoded byte length of the stored avatar PNG without decoding
    /// the base64 (Dart `Profile.picture.value.length` for the card's
    /// "Picture · N KB" row).
    pub fn avatar_png_len(&self) -> usize {
        let raw = self.avatar_png_b64.as_ref();
        if raw.is_empty() {
            return 0;
        }
        let bytes = raw.bytes().filter(|b| !b.is_ascii_whitespace());
        let len = bytes.clone().count();
        if len % 4 != 0 {
            return 0;
        }
        let pad = bytes.rev().take(2).take_while(|&b| b == b'=').count();
        len / 4 * 3 - pad
    }

    /// `(png.length / 1024).toStringAsFixed(0)` for the card row.
    pub fn avatar_kb(&self) -> usize {
        (self.avatar_png_len() as f64 / 1024.0).round() as usize
    }

    /// The vendored Anime4K files extracted beside the settings file
    /// (`<data dir>/shaders/anime4k/`), mpv order for the current
    /// preset+quality. Missing extractions are (re)written from the
    /// bundled bytes; `None` dir (ephemeral) uses the temp dir.
    pub fn anime4k_paths(&self) -> Vec<PathBuf> {
        self.anime4k_paths_checked().unwrap_or_default()
    }

    /// Like [`anime4k_paths`](Self::anime4k_paths) but `None` when
    /// any preset file cannot be extracted — Dart's unpack failure
    /// (a problem that turns shaders off; a silently shortened list
    /// would run a different, wrong preset).
    pub fn anime4k_paths_checked(&self) -> Option<Vec<PathBuf>> {
        let files = starsync_core::settings_schema::anime4k_files(self.shader_preset, self.shader_quality);
        let dir = self
            .dir()
            .map(|d| d.join("shaders").join("anime4k"))
            .unwrap_or_else(|| std::env::temp_dir().join("starsync-shaders").join("anime4k"));
        let mut out = Vec::with_capacity(files.len());
        for name in &files {
            out.push(ensure_anime4k_file(&dir, name)?);
        }
        Some(out)
    }

    fn persist(&self) {
        self.queue_save(false);
    }

    fn queue_save(&self, debounce: bool) {
        if self.path.is_some() {
            // The avatar is shared. Escape and serialize only the snapshot
            // that survives a drag, on the worker that writes it.
            let _ = persist_sender().send(PersistJob::Save {
                settings: Box::new(self.clone()),
                debounce,
            });
        }
    }

    fn persist_body(&self, avatar_id: Option<&str>) -> String {
        let mut body = format!(
            "name={}\naddress={}\npassword={}\n",
            escape(&self.name),
            escape(&self.address),
            escape(&self.password)
        );
        for recent in &self.recents {
            body.push_str(&format!(
                "recent={}\t{}\t{}\n",
                escape(&recent.name),
                escape(&recent.address),
                escape(&recent.password)
            ));
        }
        for folder in &self.folders {
            body.push_str(&format!("folder={}\n", escape(folder)));
        }
        for file in &self.recent_files {
            body.push_str(&format!("recentfile={}\n", escape(file)));
        }
        for link in &self.recent_links {
            body.push_str(&format!(
                "link={}\t{}\t{}\t{}\t{}\n",
                escape(&link.url),
                escape(&link.title),
                escape(link.thumb.as_deref().unwrap_or("")),
                escape(link.subtitle.as_deref().unwrap_or("")),
                link.at_ms
            ));
        }
        for (url, preview) in &self.link_previews {
            body.push_str(&format!(
                "linkpreview={}\t{}\t{}\t{}\t{}\n",
                escape(url),
                preview.at_ms,
                escape(&preview.title),
                escape(&preview.subtitle),
                escape(preview.thumb.as_deref().unwrap_or(""))
            ));
        }
        let flag = |on: bool| if on { 1 } else { 0 };
        body.push_str(&format!("queueSimultaneous={}\n", flag(self.queue_simultaneous)));
        body.push_str(&format!("guestSubtitles={}\n", flag(self.guest_subtitles)));
        body.push_str(&format!(
            "auto-advance={}\nsharp-video={}\ntime-remaining={}\n",
            flag(self.auto_advance),
            flag(self.screen_res_video),
            flag(self.time_remaining),
        ));
        // The Dart schema keys (settings.dart), in Dart's declaration
        // order where practical. Legacy keys above stay for downgrade
        // readability; `screenResVideo` is authoritative on load.
        body.push_str(&format!("schemaVersion={}\n", SETTINGS_FILE_VERSION));
        body.push_str(&format!("playerVolume={}\n", self.player_volume));
        body.push_str(&format!("subScale={}\n", self.sub_scale));
        body.push_str(&format!("liftSubtitles={}\n", flag(self.lift_subtitles)));
        body.push_str(&format!(
            "dragVideoMovesWindow={}\n",
            flag(self.drag_video_moves_window)
        ));
        body.push_str(&format!("screenResVideo={}\n", flag(self.screen_res_video)));
        body.push_str(&format!("inverseToneMapping={}\n", flag(self.inverse_tone_mapping)));
        body.push_str(&format!("hwdecMode={}\n", self.hwdec_mode.wire()));
        body.push_str(&format!("hwdecCustom={}\n", escape(&self.hwdec_custom)));
        body.push_str(&format!("shaderPreset={}\n", self.shader_preset.wire()));
        body.push_str(&format!("shaderQuality={}\n", self.shader_quality.wire()));
        for shader in &self.custom_shaders {
            body.push_str(&format!("customShaders={}\n", escape(shader)));
        }
        body.push_str(&format!(
            "avatarShape={}\n",
            if self.avatar_circle { "circle" } else { "rounded" }
        ));
        body.push_str(&format!("waitDisplay={}\n", self.wait_display.wire()));
        body.push_str(&format!("badgeStyle={}\n", self.badge_style.wire()));
        if let Some(overlap) = self.avatar_overlap {
            body.push_str(&format!("avatarRow={}\n", if overlap { "overlap" } else { "side" }));
        }
        body.push_str(&format!("brbHoldMs={}\ncontinueHoldMs={}\n", self.brb_hold_ms, self.continue_hold_ms));
        body.push_str(&format!("controlsSkin={}\n", self.controls_skin.wire()));
        body.push_str(&format!("controlsSize={}\n", self.controls_size.wire()));
        if !self.hidden_controls.is_empty() {
            let names: Vec<&str> = self.hidden_controls.iter().map(|c| c.wire()).collect();
            body.push_str(&format!("hiddenControls={}\n", names.join(",")));
        }
        body.push_str(&format!("hideReReleases={}\n", flag(self.hide_re_releases)));
        body.push_str(&format!("progressLine={}\n", flag(self.progress_line)));
        body.push_str(&format!("shareDiagnostics={}\n", flag(self.share_diagnostics)));
        body.push_str(&format!("notifyStyle={}\n", self.notify_style.wire()));
        body.push_str(&format!("themeMode={}\n", self.theme_mode.wire()));
        body.push_str(&format!("danmakuStyle={}\n", escape(&self.danmaku_style)));
        body.push_str(&format!("chatPopups={}\n", self.chat_popups.wire()));
        body.push_str(&format!("seekPopups={}\n", flag(self.seek_popups)));
        body.push_str(&format!("notifyPeople={}\n", flag(self.notify_people)));
        body.push_str(&format!("soundVolume={}\n", self.sound_volume));
        if !self.sounds_off.is_empty() {
            body.push_str(&format!("soundsOff={}\n", escape(&self.sounds_off.join(","))));
        }
        body.push_str(&format!("soundPreset={}\n", escape(&self.sound_preset)));
        if !self.sound_preset_for.is_empty() {
            let pairs: Vec<String> =
                self.sound_preset_for.iter().map(|(k, v)| format!("{k}={v}")).collect();
            body.push_str(&format!("soundPresetFor={}\n", escape(&pairs.join(";"))));
        }
        body.push_str(&format!("welcomeDismissed={}\n", flag(self.welcome_dismissed)));
        body.push_str(&format!("updateChannel={}\n", self.update_channel));
        body.push_str(&format!("configAddress={}\n", escape(&self.config_address)));
        body.push_str(&format!("animeFlowAddress={}\n", escape(&self.anime_flow_address)));
        body.push_str(&format!("whatsNewSeen={}\n", escape(&self.whats_new_seen)));
        body.push_str(&format!("whatsNewNotes={}\n", escape(&self.whats_new_notes)));
        body.push_str(&format!("profileColor={}\n", escape(&self.profile_color)));
        if let Some(id) = avatar_id {
            body.push_str(&format!("avatarSha256={id}\n"));
        } else {
            body.push_str(&format!("avatarPng={}\n", escape(&self.avatar_png_b64)));
        }
        body.push_str(&format!("hostPort={}\n", escape(&self.host_port)));
        body.push_str(&format!("hostSecret={}\n", escape(&self.host_secret)));
        body.push_str(&format!("ytdlpCookiesFile={}\n", escape(&self.ytdlp_cookies_file)));
        body.push_str(&format!("ytdlpCookiesBrowser={}\n", escape(&self.ytdlp_cookies_browser)));
        body.push_str(&format!("ytdlpCookiesProfile={}\n", escape(&self.ytdlp_cookies_profile)));
        for seen in &self.seen_invites {
            body.push_str(&format!("seenInvite={}\n", escape(seen)));
        }
        // Unknown keys, verbatim (forward compat).
        for (key, raw) in &self.extra {
            body.push_str(&format!("{key}={raw}\n"));
        }
        body
    }
}

const AVATAR_LIMIT: usize = starsync_core::constants::MAX_AVATAR_BYTES as usize;
const INLINE_AVATAR_LIMIT: usize = 16 * 1024;

#[derive(Debug)]
struct StoredAvatar {
    id: String,
    payload: Arc<str>,
}

fn valid_avatar_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn avatar_digest(payload: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(payload.as_bytes()))
}

fn avatar_path(path: &Path, id: &str) -> PathBuf {
    debug_assert!(valid_avatar_id(id));
    let mut file = path.as_os_str().to_owned();
    file.push(format!(".avatar-{id}"));
    file.into()
}

fn write_profile(settings: &ConnectSettings, mut write: impl FnMut(&Path, &str) -> bool) {
    let Some(path) = &settings.path else { return };
    if let Some(id) = &settings.unavailable_avatar {
        write(path, &settings.persist_body(Some(id)));
        return;
    }
    let mut stored = settings.stored_avatar.lock().unwrap_or_else(|e| e.into_inner());
    let payload = &settings.avatar_png_b64;
    // Publish immutable bytes before committing the pointer. If the sidecar
    // cannot be created, fall back to the original inline format.
    let mut next = None;
    if (INLINE_AVATAR_LIMIT + 1..=AVATAR_LIMIT).contains(&payload.len()) {
        if let Some(old) = stored.as_ref()
            && Arc::ptr_eq(payload, &old.payload)
            && std::fs::metadata(avatar_path(path, &old.id)).is_ok_and(|m| m.len() == payload.len() as u64)
        {
            write(path, &settings.persist_body(Some(&old.id)));
            return;
        }
        let id = avatar_digest(payload);
        if write(&avatar_path(path, &id), payload) {
            next = Some(StoredAvatar { id, payload: payload.clone() });
        }
    }
    let id = next.as_ref().map(|avatar| avatar.id.as_str());
    if write(path, &settings.persist_body(id)) {
        if let Some(old) = stored.as_ref() && Some(old.id.as_str()) != id {
            let _ = std::fs::remove_file(avatar_path(path, &old.id));
        }
        *stored = next;
    }
}

enum PersistJob {
    Corrections(PathBuf, super::identification::PendingCorrections),
    Browse(crate::jellyfin::accounts::BrowseWrite),
    WindowBounds(PathBuf, crate::platform::window_memory::SavedBounds),
    Save { settings: Box<ConnectSettings>, debounce: bool },
    History(PathBuf, crate::files::store::PendingHistory),
    Identity(crate::sync::IdentityStore, tokio::sync::oneshot::Sender<bool>),
    Flush(std::sync::mpsc::Sender<()>),
}

fn persist_loop(
    rx: std::sync::mpsc::Receiver<PersistJob>,
    mut write: impl FnMut(&Path, &str) -> bool,
) {
    use std::time::Duration;
    let mut pending: Option<Box<ConnectSettings>> = None;
    let mut save = |settings: Box<ConnectSettings>| {
        write_profile(&settings, &mut write);
    };
    loop {
        let waiting_for_drag = pending.is_some();
        let job = if waiting_for_drag {
            rx.recv_timeout(Duration::from_millis(400)).ok()
        } else {
            rx.recv().ok()
        };
        // Only a newer snapshot of the same profile supersedes a drag.
        // Timeouts, shutdown, barriers and profile changes flush it first.
        if let Some(old) = pending.take() {
            if !matches!(&job, Some(PersistJob::Save { settings, .. }) if settings.path == old.path) {
                save(old);
            }
        }
        match job {
            Some(PersistJob::Corrections(path, pending)) => pending.write_latest(path),
            Some(PersistJob::History(path, pending)) => pending.write_latest(path),
            Some(PersistJob::Save { settings, debounce: true }) => pending = Some(settings),
            Some(PersistJob::Save { settings, debounce: false }) => save(settings),
            Some(PersistJob::WindowBounds(path, bounds)) => {
                if let Err(error) = crate::platform::window_memory::save_file(&path, &bounds) {
                    eprintln!("starsync: window memory: cannot write {}: {error}", path.display());
                }
            }
            Some(PersistJob::Browse(job)) => job.run(),
            Some(PersistJob::Identity(snapshot, ack)) => {
                // A retired dial drops its receiver, never its reserved sequence.
                let persisted = snapshot.persist().is_ok();
                let _ = ack.send(persisted);
            }
            Some(PersistJob::Flush(ack)) => { let _ = ack.send(()); }
            None if !waiting_for_drag => break,
            None => {}
        }
    }
}

pub(super) fn persist_corrections(path: PathBuf, pending: super::identification::PendingCorrections) {
    if let Err(err) = persist_sender().send(PersistJob::Corrections(path, pending))
        && let PersistJob::Corrections(path, pending) = err.0
    {
        pending.write_latest(path);
    }
}

pub(crate) fn persist_history(path: PathBuf, pending: crate::files::store::PendingHistory) {
    if let Err(err) = persist_sender().send(PersistJob::History(path, pending))
        && let PersistJob::History(path, pending) = err.0
    {
        pending.write_latest(path);
    }
}

static PERSIST_SENDER: std::sync::OnceLock<std::sync::mpsc::Sender<PersistJob>> =
    std::sync::OnceLock::new();


fn persist_sender() -> std::sync::mpsc::Sender<PersistJob> {
    PERSIST_SENDER
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<PersistJob>();
            let _ = std::thread::Builder::new()
                .name("starsync-settings".to_owned())
                .spawn(move || persist_loop(rx, write_settings_file));
            tx
        })
        .clone()
}

/// Resize events are already debounced by RuntimeWindowMemory. Keep the
/// final close snapshot ordered with earlier writes and the exit barrier.
pub(crate) fn persist_bounds(path: PathBuf, bounds: crate::platform::window_memory::SavedBounds) -> bool {
    persist_sender().send(PersistJob::WindowBounds(path, bounds)).is_ok()
}

pub(crate) fn persist_browse(job: crate::jellyfin::accounts::BrowseWrite) {
    if let Err(err) = persist_sender().send(PersistJob::Browse(job))
        && let PersistJob::Browse(job) = err.0
    {
        job.run();
    }
}

/// A per-dial FIFO barrier, never coalesced with a newer identity.
pub(crate) fn persist_identity(snapshot: crate::sync::IdentityStore) -> tokio::sync::oneshot::Receiver<bool> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // A failed send drops the acknowledgement, failing the dial closed.
    let _ = persist_sender().send(PersistJob::Identity(snapshot, tx));
    rx
}

/// Drain every queued write (FIFO barrier): called at exit so the
/// last toggle before quit is not lost, and by tests before they
/// reload the file.
pub fn flush_persist_worker() {
    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    if persist_sender().send(PersistJob::Flush(ack_tx)).is_ok() {
        let _ = ack_rx.recv();
    }
}

/// The atomic write itself (temp file + fsync + rename, unix 0600),
/// now always on the persist worker thread.
fn write_settings_file(path: &Path, body: &str) -> bool {
    let Some(parent) = path.parent() else { return false };
    (|| -> std::io::Result<()> {
        std::fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(body.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    })().is_ok()
}

/// The vendored Anime4K v4.0.1 files (MIT, bloc97 — see
/// `src/assets/shaders/anime4k/LICENSE`, copied file-for-file from
/// the Flutter app's assets), extracted on demand so mpv can read
/// them by path.
const ANIME4K_BUNDLED: &[(&str, &[u8])] = &[
    ("Anime4K_AutoDownscalePre_x2.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_AutoDownscalePre_x2.glsl")),
    ("Anime4K_AutoDownscalePre_x4.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_AutoDownscalePre_x4.glsl")),
    ("Anime4K_Clamp_Highlights.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Clamp_Highlights.glsl")),
    ("Anime4K_Restore_CNN_M.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Restore_CNN_M.glsl")),
    ("Anime4K_Restore_CNN_S.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Restore_CNN_S.glsl")),
    ("Anime4K_Restore_CNN_Soft_M.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Restore_CNN_Soft_M.glsl")),
    ("Anime4K_Restore_CNN_Soft_S.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Restore_CNN_Soft_S.glsl")),
    ("Anime4K_Restore_CNN_Soft_VL.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Restore_CNN_Soft_VL.glsl")),
    ("Anime4K_Restore_CNN_VL.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Restore_CNN_VL.glsl")),
    ("Anime4K_Upscale_CNN_x2_M.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Upscale_CNN_x2_M.glsl")),
    ("Anime4K_Upscale_CNN_x2_S.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Upscale_CNN_x2_S.glsl")),
    ("Anime4K_Upscale_CNN_x2_VL.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Upscale_CNN_x2_VL.glsl")),
    ("Anime4K_Upscale_Denoise_CNN_x2_M.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Upscale_Denoise_CNN_x2_M.glsl")),
    ("Anime4K_Upscale_Denoise_CNN_x2_VL.glsl", include_bytes!("../assets/shaders/anime4k/Anime4K_Upscale_Denoise_CNN_x2_VL.glsl")),
];

/// The bundled files with Dart's highp rewrite applied
/// (`highpAnime4k`, core), computed once: extraction runs per open
/// and per live apply, and the transform over ~0.5 MB of GLSL must
/// not repeat per frame. Desktop GL ignores the qualifiers; on the
/// OpenGL ES fallback they are the difference between the network
/// running at full precision and posterised output (measured).
fn bundled_transformed() -> &'static [(&'static str, Vec<u8>)] {
    static CACHE: std::sync::OnceLock<Vec<(&'static str, Vec<u8>)>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        ANIME4K_BUNDLED
            .iter()
            .map(|(name, bytes)| {
                let text = String::from_utf8_lossy(bytes);
                (
                    *name,
                    starsync_core::settings_schema::highp_anime4k(&text).into_bytes(),
                )
            })
            .collect()
    })
}

/// Write bundled shader [name] (highp-rewritten) into [dir] when
/// missing (or size differs) and return its path; `None` for an
/// unknown name (the closed set in `anime4k_files` never produces
/// one). An extraction written by a pre-highp build differs in size
/// for every file with network defines and is rewritten; define-free
/// files transform to themselves, so size-equal is content-equal.
fn ensure_anime4k_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let (_, bytes) = bundled_transformed().iter().find(|(n, _)| *n == name)?;
    let bytes: &[u8] = bytes;
    let path = dir.join(name);
    let fresh = std::fs::metadata(&path).is_ok_and(|m| m.len() == bytes.len() as u64);
    if !fresh {
        if std::fs::create_dir_all(dir).is_err() {
            return None;
        }
        std::fs::write(&path, bytes).ok()?;
    }
    Some(path)
}

pub(crate) fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\t' => out.push_str("%09"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            let hi = chars.next();
            let lo = chars.next();
            match (hi, lo) {
                (Some('2'), Some('5')) => out.push('%'),
                (Some('0'), Some('9')) => out.push('\t'),
                (Some('0'), Some('D')) => out.push('\r'),
                (Some('0'), Some('A')) => out.push('\n'),
                (Some(a), Some(b)) => {
                    out.push('%');
                    out.push(a);
                    out.push(b);
                }
                (Some(a), None) => {
                    out.push('%');
                    out.push(a);
                }
                _ => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

// -- base64 (avatar wire; no crate dependency for two call sites) ----

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn canonical_avatar(text: &str) -> bool {
    if text.len() % 4 != 0 {
        return false;
    }
    let body = text.trim_end_matches('=');
    let pad = text.len() - body.len();
    if pad > 2 || !body.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/')) {
        return false;
    }
    // Each '=' leaves two unused low bits in the preceding sextet.
    pad == 0 || body.as_bytes().last()
        .and_then(|last| B64_ALPHABET.iter().position(|b| b == last))
        .is_some_and(|value| value & ((1 << (2 * pad)) - 1) == 0)
}

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(B64_ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64_ALPHABET[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64_ALPHABET[n as usize & 63] as char } else { '=' });
    }
    out
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some((byte - b'A') as u32),
            b'a'..=b'z' => Some((byte - b'a' + 26) as u32),
            b'0'..=b'9' => Some((byte - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            b'=' => Some(0),
            _ => None,
        }
    }
    let bytes: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().filter(|b| **b == b'=').count();
        let n = chunk
            .iter()
            .try_fold(0u32, |acc, b| value(*b).map(|v| (acc << 6) | v))?;
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

// -- avatar pipeline (widgets/avatar_pipeline.dart) -------------------

/// Any image's bytes shrunk to fit 128x128 as base64 PNG, or an
/// animated GIF/WebP re-encoded as a looping GIF up to 256 px, shrunk
/// adaptively to fit the wire cap (avatar-sized originals stay
/// untouched); the Dart error strings, user-facing.
pub fn encode_avatar_bytes(raw: &[u8]) -> Result<String, String> {
    crate::state::avatar_image::encode_avatar_bytes(raw)
}

/// An image file shrunk to avatar size as base64 ('' for an empty
/// path). The read is bounded (32 MiB+1): generous for large GIFs,
/// while an endless file must not grow without bound.
pub fn encode_avatar_file(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let file = std::fs::File::open(trimmed)
        .map_err(|_| "avatar file not found — pick it again".to_owned())?;
    let mut raw = Vec::new();
    file.take(MAX_PICTURE_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|_| "could not read that avatar file — pick it again".to_owned())?;
    if raw.is_empty() {
        return Err("that avatar file is empty — pick a PNG, JPG, GIF or WebP photo".to_owned());
    }
    if raw.len() > MAX_PICTURE_BYTES {
        return Err("that picture is too large — pick a smaller one".to_owned());
    }
    encode_avatar_bytes(&raw)
}

/// The profile's PNG as sent to the server: as is when it fits the
/// cap, else shrunk like [encode_avatar_bytes] (`avatarWireBase64`).
pub fn avatar_wire_base64(png: &[u8]) -> Result<String, String> {
    let b64 = base64_encode(png);
    if b64.len() <= starsync_core::constants::MAX_AVATAR_BYTES as usize {
        Ok(b64)
    } else {
        encode_avatar_bytes(png)
    }
}

// -- profile colour picker (color_picker.dart / identity.dart) --------

/// Hue, saturation, value (Dart `HSVColor`).
pub(crate) type Hsv = (f32, f32, f32);

/// `#rrggbb` wire -> sRGB bytes; None unless valid.
pub(crate) fn wire_rgb(wire: &str) -> Option<(u8, u8, u8)> {
    let cleaned = clean_member_color(wire);
    if cleaned.len() != 7 {
        return None;
    }
    let hex = u32::from_str_radix(&cleaned[1..], 16).ok()?;
    Some(((hex >> 16) as u8, (hex >> 8) as u8, hex as u8))
}

/// `HSVColor.fromColor` over sRGB channels in 0..1.
pub(crate) fn rgb_to_hsv(r: f32, g: f32, b: f32) -> Hsv {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let hue = if delta == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / delta) % 6.0)
    } else if max == g {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    let hue = if hue < 0.0 { hue + 360.0 } else { hue };
    let saturation = if max == 0.0 { 0.0 } else { delta / max };
    (hue, saturation, max)
}

/// `HSVColor.toColor` over sRGB channels in 0..1.
pub(crate) fn hsv_to_rgb(hue: f32, saturation: f32, value: f32) -> (f32, f32, f32) {
    let h = ((hue % 360.0) + 360.0) % 360.0;
    let s = saturation.clamp(0.0, 1.0);
    let v = value.clamp(0.0, 1.0);
    let h = h / 60.0;
    let sector = h.floor();
    let f = h - sector;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    match sector as i32 {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    }
}

pub(crate) fn hsv_from_wire(wire: &str) -> Option<Hsv> {
    let (r, g, b) = wire_rgb(wire)?;
    Some(rgb_to_hsv(
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
    ))
}

/// Dart `Color.toARGB32() & 0xFFFFFF` for an HSV colour, as `#rrggbb`.
pub(crate) fn wire_from_hsv(hsv: Hsv) -> String {
    let (r, g, b) = hsv_to_rgb(hsv.0, hsv.1, hsv.2);
    let to = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", to(r), to(g), to(b))
}

/// Dart `ColorPicker.didUpdateWidget` / `_typed`: a new colour keeps
/// the hue of a grey or black one.
pub(crate) fn hsv_from_wire_keep_hue(prev: Option<Hsv>, wire: &str) -> Option<Hsv> {
    let next = hsv_from_wire(wire)?;
    if let Some((hue, _, _)) = prev
        && (next.1 == 0.0 || next.2 == 0.0)
    {
        return Some((hue, next.1, next.2));
    }
    Some(next)
}

// -- picture picker (picture_picker.dart) -----------------------------

/// The file types the picker takes.
pub const PICTURE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "webp", "gif", "bmp"];

/// Need a small crop preview; bounds the picker's decoded source.
pub const MAX_PICTURE_BYTES: usize = 32 * 1024 * 1024;
/// Long side of the crop picker's decoded preview raster.
pub const PICTURE_PREVIEW_MAX_SIDE: u32 = 1600;

/// `isPicturePath`: an accepted picture by extension.
pub fn is_picture_path(path: &str) -> bool {
    let Some(dot) = path.rfind('.') else {
        return false;
    };
    let ext = path[dot + 1..].to_ascii_lowercase();
    PICTURE_EXTENSIONS.contains(&ext.as_str())
}

/// Decode bytes into a bounded preview RGBA (max side 1600) for the
/// crop editor. Returns the original dimensions and the scaled RGBA.
pub fn picture_preview_rgba(raw: &[u8]) -> Result<(u32, u32, u32, u32, Vec<u8>), String> {
    if crate::state::avatar_image::animated_source_too_large(raw) {
        return Err("that picture is too large — pick a smaller one".to_owned());
    }
    let decoded = image::load_from_memory(raw).map_err(|_| "Couldn't read that picture".to_owned())?;
    let (w, h) = (decoded.width(), decoded.height());
    let max_side = PICTURE_PREVIEW_MAX_SIDE;
    let preview = if w > max_side || h > max_side {
        decoded.thumbnail(max_side, max_side)
    } else {
        decoded
    };
    let rgba = preview.to_rgba8();
    Ok((w, h, rgba.width(), rgba.height(), rgba.into_raw()))
}

/// The crop picker's "Use this": a 256 px PNG of the 300 px crop
/// viewport at `zoom` (1..6) and `pan` (viewport pixels), matching
/// Dart's CropPainter mapping.
pub fn crop_avatar_png(raw: &[u8], zoom: f32, pan: (f32, f32)) -> Result<Vec<u8>, String> {
    crate::state::avatar_image::crop_static_png(raw, zoom, pan)
}

/// The crop picker's "Use this" for any accepted picture: static
/// images render the 256 px PNG, animated GIF/WebP/APNG crops every
/// frame with the same zoom/pan into an adaptive-size animated GIF.
pub fn crop_avatar_for_picker(raw: &[u8], zoom: f32, pan: (f32, f32)) -> Result<Vec<u8>, String> {
    crate::state::avatar_image::crop_for_picker(raw, zoom, pan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::constants::MAX_AVATAR_BYTES;

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("starsync-settings-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn slider_writes_coalesce_per_profile_and_flush_in_order() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (ack, received) = std::sync::mpsc::channel();
        let mut settings = ConnectSettings::ephemeral();
        let mut expected = Vec::new();
        for (path, volume, debounce) in [("a", 1., true), ("a", 2., true),
            ("b", 3., true), ("b", 4., false), ("a", 5., true)] {
            settings.path = Some(path.into());
            settings.player_volume = volume;
            if matches!(volume, 2. | 4. | 5.) {
                expected.push((PathBuf::from(path), settings.persist_body(None)));
            }
            tx.send(PersistJob::Save { settings: Box::new(settings.clone()), debounce }).unwrap();
        }
        tx.send(PersistJob::Flush(ack)).unwrap();
        drop(tx);
        let mut written = Vec::new();
        persist_loop(rx, |path, body| {
            written.push((path.to_owned(), body.to_owned()));
            true
        });
        received.try_recv().unwrap();
        assert_eq!(written, expected);
    }

    #[test]
    fn seen_invites_remember_cap_and_round_trip() {
        let dir = test_dir("seeninvites");
        let path = dir.join("settings.txt");
        let mut s = ConnectSettings::load(path.clone());
        assert!(!s.seen_invite("fp1"));
        s.remember_invite("fp1");
        s.remember_invite("fp2");
        // Re-remembering dedups and moves to newest-last.
        s.remember_invite("fp1");
        assert_eq!(s.seen_invites, vec!["fp2".to_owned(), "fp1".to_owned()]);
        // Cap: the oldest drops first (Dart maxSeenInvites = 30).
        for i in 0..40 {
            s.remember_invite(&format!("cap{i}"));
        }
        assert_eq!(s.seen_invites.len(), SEEN_INVITES_CAP);
        assert!(!s.seen_invite("fp1"), "oldest evicted past the cap");
        assert!(s.seen_invite("cap39"));
        // Round-trip through the file (persist is on the worker now).
        flush_persist_worker();
        let reloaded = ConnectSettings::load(path);
        assert_eq!(reloaded.seen_invites, s.seen_invites);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_round_trip_cap_and_dedup() {
        let dir = test_dir("roundtrip");
        let path = dir.join("settings.txt");
        let mut s = ConnectSettings::load(path.clone());
        s.record("Bob", "example.org:8080", "pw\ttab=%x");
        for i in 1..10 {
            s.record(
                &format!("N{i}"),
                &format!("h{i}:9000"),
                &format!("p{i}"),
            );
        }
        assert_eq!(s.recents.len(), RECENTS_CAP, "recents capped");
        // Re-recording the oldest kept entry moves it to the front.
        let front = s.recents[0].clone();
        s.record(&front.name, &front.address, &front.password);
        assert_eq!(s.recents.len(), RECENTS_CAP, "dedup keeps the cap");

        flush_persist_worker();
        let reloaded = ConnectSettings::load(path.clone());
        assert_eq!(reloaded.name, s.name);
        assert_eq!(reloaded.address, s.address);
        assert_eq!(reloaded.password, s.password);
        assert_eq!(reloaded.recents, s.recents);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "settings file is 0600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folders_and_recent_files_round_trip_dedup_and_cap() {
        let dir = test_dir("files");
        let path = dir.join("settings.txt");
        let mut s = ConnectSettings::load(path.clone());
        s.add_folder("/lib/Anime");
        s.add_folder("/lib/Anime");
        assert_eq!(s.folders, ["/lib/Anime".to_owned()], "folders deduped");
        s.add_recent_file("/lib/Anime/[Grp] Show - 01.mkv");
        s.add_recent_file("/lib/Anime/[Grp] Show - 02.mkv");
        s.add_recent_file("/lib/Anime/[Grp] Show - 01.mkv");
        assert_eq!(
            s.recent_files,
            [
                "/lib/Anime/[Grp] Show - 01.mkv".to_owned(),
                "/lib/Anime/[Grp] Show - 02.mkv".to_owned()
            ],
            "recent moves to front, no duplicates"
        );
        for i in 0..40 {
            s.add_recent_file(&format!("/lib/f{i}.mkv"));
        }
        assert_eq!(s.recent_files.len(), RECENT_FILES_CAP);
        flush_persist_worker();
        let mut reloaded = ConnectSettings::load(path.clone());
        assert_eq!(reloaded.folders, s.folders);
        assert_eq!(reloaded.recent_files, s.recent_files);
        reloaded.remove_recent_file("/lib/f39.mkv");
        flush_persist_worker();
        let mut again = ConnectSettings::load(path.clone());
        assert!(!again.recent_files.contains(&"/lib/f39.mkv".to_owned()));
        again.remove_folder_path("/lib/Anime");
        flush_persist_worker();
        assert!(ConnectSettings::load(path).folders.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_round_trips_password_characters() {
        for value in ["", "plain", "a%b", "tab\there", "nl\nhere", "%09"] {
            assert_eq!(unescape(&escape(value)), value);
        }
    }

    #[test]
    fn schema_defaults_match_dart() {
        let s = ConnectSettings::ephemeral();
        assert!(s.auto_advance);
        assert_eq!(s.player_volume, 100.0);
        assert_eq!(s.sub_scale, 1.0);
        assert!(!s.lift_subtitles);
        assert!(s.drag_video_moves_window, "drag-to-move defaults on");
        assert!(s.screen_res_video, "Dart screenResVideo defaults on");
        assert!(!s.inverse_tone_mapping);
        assert_eq!(s.hwdec_mode, HwdecMode::Auto);
        assert_eq!(s.shader_preset, ShaderPreset::Off);
        assert_eq!(s.shader_quality, ShaderQuality::Hq);
        assert!(!s.avatar_circle);
        assert_eq!(s.wait_display, WaitDisplay::Pill);
        assert_eq!(s.badge_style, BadgeStyle::Icons);
        assert_eq!(s.avatar_overlap, None);
        assert!(!s.overlap_avatars(), "rounded squares sit side by side");
        assert_eq!(s.brb_hold_ms, 600);
        assert_eq!(s.continue_hold_ms, 2000);
        assert_eq!(s.controls_skin, ControlsSkin::Minimal, "flagged: Dart defaults Standard");
        assert_eq!(s.controls_size, ControlsSize::Normal);
        assert!(s.progress_line);
        assert!(s.hide_re_releases);
        assert!(s.share_diagnostics);
        assert_eq!(s.notify_style, NotifyStyle::Toasts);
        assert_eq!(s.theme_mode, ThemeMode::System);
        assert_eq!(s.chat_popups, ChatPopups::All);
        assert!(!s.notify_people);
        assert_eq!(s.sound_volume, 1.0);
        assert_eq!(s.sound_preset, "cosmic");
        assert_eq!(s.update_channel, default_update_channel(APP_VERSION));
        assert_eq!(s.profile_color, "#673ab7");
        assert_eq!(s.host_port, "8080");
        let timing = s.space_timing();
        assert_eq!((timing.brb_hold_ms, timing.continue_hold_ms, timing.tap_max_ms), (600, 2000, 300));
    }

    #[test]
    fn composite_fields_keep_escaped_tabs_and_empty_preview_metadata() {
        let dir = test_dir("empty-preview");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.txt");
        let mut s = ConnectSettings::ephemeral();
        s.recents.push(Recent {
            name: "First\tLast".into(), address: "localhost".into(), password: String::new(),
        });
        s.add_recent_link("https://example.org", "A\tB", None, Some("C\tD".into()), 42);
        s.put_link_preview("https://example.org", StoredLinkPreview {
            title: "A\tB".into(), subtitle: String::new(), thumb: None, at_ms: 42,
        });
        std::fs::write(&path, s.persist_body(None)).unwrap();
        let loaded = ConnectSettings::load(path);
        assert_eq!(loaded.recents[0].name, "First\tLast");
        assert_eq!(loaded.recents[0].address, "localhost");
        assert!(loaded.recents[0].password.is_empty());
        assert_eq!(loaded.recent_links[0].title, "A\tB");
        assert_eq!(loaded.recent_links[0].subtitle.as_deref(), Some("C\tD"));
        assert_eq!(loaded.recent_links[0].at_ms, 42);
        let preview = loaded.link_preview("https://example.org").unwrap();
        assert_eq!(preview.title, "A\tB");
        assert!(preview.subtitle.is_empty() && preview.thumb.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recent_links_and_previews_round_trip_with_metadata() {
        let dir = test_dir("linkmeta");
        let path = dir.join("settings.txt");
        let mut s = ConnectSettings::load(path.clone());
        s.add_recent_link(
            "https://www.youtube.com/watch?v=x",
            "A nice video",
            Some("https://img.example/t.jpg".to_owned()),
            Some("youtube.com · Some Channel · 3:07".to_owned()),
            1_700_000_000_000,
        );
        s.put_link_preview(
            "https://www.youtube.com/watch?v=x",
            StoredLinkPreview {
                title: "A nice video".to_owned(),
                subtitle: "youtube.com · Some Channel · 3:07".to_owned(),
                thumb: Some("https://img.example/t.jpg".to_owned()),
                at_ms: 1_700_000_000_000,
            },
        );
        // Older 2-field link lines still read (title only).
        flush_persist_worker();
        let reloaded = ConnectSettings::load(path.clone());
        assert_eq!(reloaded.recent_links.len(), 1);
        let recent = &reloaded.recent_links[0];
        assert_eq!(recent.thumb.as_deref(), Some("https://img.example/t.jpg"));
        assert_eq!(recent.subtitle.as_deref(), Some("youtube.com · Some Channel · 3:07"));
        assert_eq!(recent.at_ms, 1_700_000_000_000);
        let preview = reloaded.link_preview("https://www.youtube.com/watch?v=x").expect("preview kept");
        assert_eq!(preview.title, "A nice video");
        assert_eq!(preview.at_ms, 1_700_000_000_000);
        // Cap: 200 previews, oldest go.
        let mut s2 = ConnectSettings::ephemeral();
        for i in 0..205 {
            s2.link_previews.push((
                format!("https://x/{i}"),
                StoredLinkPreview { title: format!("t{i}"), subtitle: "x".to_owned(), thumb: None, at_ms: i },
            ));
        }
        s2.put_link_preview(
            "https://x/new",
            StoredLinkPreview { title: "new".to_owned(), subtitle: "x".to_owned(), thumb: None, at_ms: 999 },
        );
        assert_eq!(s2.link_previews.len(), LINK_PREVIEW_CAP);
        assert_eq!(s2.link_previews[0].0, "https://x/6", "oldest dropped past the cap");
    }

    #[test]
    fn standard_controls_round_trip_and_import_legacy_choice() {
        let dir = test_dir("standard");
        let path = dir.join("settings.txt");
        let mut settings = ConnectSettings::load(path.clone());
        assert_eq!(settings.controls_skin, ControlsSkin::Minimal);
        settings.set_controls_skin(ControlsSkin::Standard);
        flush_persist_worker();
        assert_eq!(ConnectSettings::load(path.clone()).controls_skin, ControlsSkin::Standard);
        std::fs::write(&path, "mpvControls=0\n").unwrap();
        assert_eq!(ConnectSettings::load(path).controls_skin, ControlsSkin::Standard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn simultaneous_picks_are_opt_in_and_persist() {
        let dir = test_dir("simultaneous");
        let path = dir.join("settings.txt");
        let mut settings = ConnectSettings::load(path.clone());
        assert!(!settings.queue_simultaneous);
        settings.set_queue_simultaneous(true);
        flush_persist_worker();
        assert!(ConnectSettings::load(path).queue_simultaneous);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn actions_update_channel_is_opt_in_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.txt");
        let mut settings = ConnectSettings::load(path.clone());
        assert_ne!(settings.update_channel, "actions");
        settings.set_update_channel("actions");
        flush_persist_worker();
        assert_eq!(ConnectSettings::load(path).update_channel, "actions");
    }

    #[test]
    fn schema_round_trip_and_clamps() {
        let dir = test_dir("schema");
        let path = dir.join("settings.txt");
        let mut s = ConnectSettings::load(path.clone());
        s.set_player_volume(137.5);
        s.set_sub_scale(5.0);
        assert_eq!(s.sub_scale, 2.0, "sub-scale clamped to Dart's range");
        s.set_sub_scale(1.25);
        s.set_lift_subtitles(true);
        s.set_drag_video_moves_window(false);
        s.set_screen_res_video(false);
        s.set_inverse_tone_mapping(true);
        s.set_hwdec_mode(HwdecMode::Custom);
        s.set_hwdec_custom("vaapi");
        s.set_shader_preset(ShaderPreset::Bb);
        s.set_shader_quality(ShaderQuality::Fast);
        s.add_custom_shaders(&["/x/a.glsl".to_owned(), "/x/b.hook".to_owned(), "/x/a.glsl".to_owned()]);
        s.set_avatar_circle(true);
        s.set_badge_style(BadgeStyle::Words);
        s.set_avatar_overlap(false);
        s.set_brb_hold(10_000);
        s.set_continue_hold(0);
        s.set_wait_display(WaitDisplay::FadingCard);
        s.set_controls_size(ControlsSize::Large);
        s.set_control_shown(OptionalControl::Chat, false);
        s.set_progress_line(false);
        s.set_notify_style(NotifyStyle::Danmaku);
        s.set_theme_mode(ThemeMode::Dark);
        s.set_chat_popups(ChatPopups::Paused);
        s.set_notify_people(true);
        s.set_seek_popups(false);
        s.set_sound_volume(0.25);
        s.set_sound_on("join", false);
        s.set_sound_preset("abyss");
        s.set_sound_preset_for("nudge", Some("woodAndGlass"));
        s.set_update_channel("stable");
        s.set_config_address("https://cfg.example/x.json");
        s.set_profile_color_wire("#E91E63");
        s.set_avatar_b64("aGVsbG8=".to_owned());
        s.set_host_port("9090");
        s.set_host_secret("s3cret");

        flush_persist_worker();
        let r = ConnectSettings::load(path.clone());
        assert_eq!(r.player_volume, 137.5);
        assert_eq!(r.sub_scale, 1.25);
        assert!(r.lift_subtitles);
        assert!(!r.drag_video_moves_window);
        assert!(!r.screen_res_video);
        assert!(r.inverse_tone_mapping);
        assert_eq!(r.hwdec_mode, HwdecMode::Custom);
        assert_eq!(r.effective_hwdec(), "vaapi");
        assert_eq!(r.shader_preset, ShaderPreset::Bb);
        assert_eq!(r.shader_quality, ShaderQuality::Fast);
        assert_eq!(r.custom_shaders, ["/x/a.glsl", "/x/b.hook"]);
        assert!(r.avatar_circle);
        assert_eq!(r.badge_style, BadgeStyle::Words);
        assert_eq!(r.avatar_overlap, Some(false));
        assert!(!r.overlap_avatars());
        assert_eq!(r.brb_hold_ms, 800, "clamped to range max");
        assert_eq!(r.continue_hold_ms, 1500, "clamped to range min");
        assert_eq!(r.wait_display, WaitDisplay::FadingCard);
        assert_eq!(r.controls_size, ControlsSize::Large);
        assert_eq!(r.hidden_controls, [OptionalControl::Chat]);
        assert!(!r.progress_line);
        assert_eq!(r.notify_style, NotifyStyle::Danmaku);
        assert_eq!(r.theme_mode, ThemeMode::Dark);
        assert!(r.is_dark(false), "forced dark ignores the system");
        assert!(!ThemeMode::Light.is_dark(true));
        assert!(ThemeMode::System.is_dark(true));
        assert!(!ThemeMode::System.is_dark(false));
        assert_eq!(r.chat_popups, ChatPopups::Paused);
        assert!(r.notify_people);
        assert!(!r.seek_popups);
        assert_eq!(r.sound_volume, 0.25);
        assert!(!r.sound_on("join"));
        assert!(r.sound_on("leave"));
        assert_eq!(r.sound_preset, "abyss");
        assert_eq!(r.sound_preset_for_kind("nudge"), Some("woodAndGlass"));
        assert_eq!(r.sound_preset_for_kind("join"), None);
        assert_eq!(r.update_channel, "stable");
        assert_eq!(r.config_address, "https://cfg.example/x.json");
        assert_eq!(r.profile_color, "#e91e63");
        assert_eq!(r.avatar_png_b64.as_ref(), "aGVsbG8=");
        assert_eq!(r.avatar_png_bytes().as_deref(), Some(b"hello".as_slice()));
        assert_eq!(r.host_port, "9090");
        assert_eq!(r.host_secret, "s3cret");
        // Clearing the per-sound preset returns to the overall set.
        let mut r2 = r;
        r2.set_sound_preset_for("nudge", None);
        assert_eq!(r2.sound_preset_for_kind("nudge"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_from_pre_schema_shape_and_unknown_keys_preserved() {
        let dir = test_dir("migrate");
        let path = dir.join("settings.txt");
        std::fs::create_dir_all(&dir).unwrap();
        // The pre-8a file shape (what the shell/local slices wrote),
        // plus a future key this build must not drop.
        std::fs::write(
            &path,
            "name=Bob\naddress=example.org:9000\npassword=pw\nrecent=Bob\texample.org:9000\tpw\n\
             auto-advance=0\nsharp-video=1\ntime-remaining=1\nfutureKey=hello%25world\nanotherFuture=x\ty\n",
        )
        .unwrap();
        let mut s = ConnectSettings::load(path.clone());
        assert_eq!(s.name, "Bob");
        assert!(!s.auto_advance);
        assert!(s.screen_res_video, "legacy sharp-video=1 migrates");
        assert!(s.time_remaining);
        assert_eq!(s.recents.len(), 1);
        // Saving (any setter) keeps the unknown keys verbatim.
        s.set_progress_line(false);
        flush_persist_worker();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("futureKey=hello%25world\n"), "unknown key verbatim:\n{text}");
        assert!(text.contains("anotherFuture=x\ty\n"), "raw tab preserved:\n{text}");
        assert!(text.contains("screenResVideo=1\n"));
        let again = ConnectSettings::load(path.clone());
        assert_eq!(again.extra, s.extra);
        assert_eq!(again.extra.len(), 2);

        // sharp-video=0 migrates to capped (the old Rust default).
        // (Drain the worker first so no queued write overwrites the
        // hand-written files below.)
        flush_persist_worker();
        std::fs::write(&path, "sharp-video=0\n").unwrap();
        assert!(!ConnectSettings::load(path.clone()).screen_res_video);
        // No sharp key at all: Dart's default (on).
        std::fs::write(&path, "name=Bob\n").unwrap();
        assert!(ConnectSettings::load(path.clone()).screen_res_video);
        // The schema key beats the legacy one when both are present.
        std::fs::write(&path, "sharp-video=0\nscreenResVideo=1\n").unwrap();
        assert!(ConnectSettings::load(path).screen_res_video);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_setters_trim_cap_and_validate() {
        let mut s = ConnectSettings::ephemeral();
        assert!(s.set_profile_name("  Alice Liddell  "));
        assert_eq!(s.name, "Alice Liddell");
        assert!(!s.set_profile_name(""), "empty ignored like Dart");
        assert!(!s.set_profile_name("Alice Liddell"), "unchanged is a no-op");
        let long = "x".repeat(40);
        assert!(s.set_profile_name(&long));
        assert_eq!(s.name.chars().count(), 32);
        assert!(s.set_profile_color_wire("#00FF00"));
        assert_eq!(s.profile_color, "#00ff00");
        assert!(!s.set_profile_color_wire("not-a-color"));
        assert_eq!(s.profile_color, "#00ff00", "invalid keeps the old colour");
        assert!(!s.set_profile_color_wire(""));
    }

    #[test]
    fn avatar_for_hello_shares_picker_output_and_normalizes_legacy_settings() {
        let mut settings = ConnectSettings::ephemeral();
        for raw in ["", "Zg==", "Zm8=", "Zm9v", "AA+/"] {
            settings.avatar_png_b64 = raw.into();
            assert!(Arc::ptr_eq(&settings.avatar_png_b64, &settings.avatar_for_hello()));
            assert_eq!(settings.avatar_png_len(), base64_decode(raw).unwrap().len());
        }
        for (raw, expected) in [(" Zh== ", "Zg=="), ("Zh==", "Zg=="), ("Zm9=", "Zm8="), ("!!!!", "")] {
            settings.avatar_png_b64 = raw.into();
            assert_eq!(settings.avatar_for_hello().as_ref(), expected);
        }
        settings.avatar_png_b64 = " Zg= = ".into();
        assert_eq!(settings.avatar_png_len(), 1);
    }

    #[test]
    fn base64_round_trips() {
        for raw in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar", &[0u8, 255, 128, 7][..]] {
            assert_eq!(base64_decode(&base64_encode(raw)).as_deref(), Some(raw), "{raw:?}");
        }
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_decode("aGVsbG8="), Some(b"hello".to_vec()));
        assert_eq!(base64_decode("aGVsbG8"), None, "missing padding rejected");
        assert_eq!(base64_decode("!!!!"), None);
    }

    fn png_bytes(width: u32, height: u32, pixel: (u8, u8, u8, u8)) -> Vec<u8> {
        use image::ImageEncoder;
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba([pixel.0, pixel.1, pixel.2, pixel.3]));
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn large_avatar_migrates_once_survives_failed_replacement_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.txt");
        let payload = "AQID".repeat(8192);
        let sidecar = avatar_path(&path, &avatar_digest(&payload));
        std::fs::write(&path, format!("avatarPng={payload}\nfuture=opaque\n")).unwrap();
        let settings = ConnectSettings::load(path.clone());
        settings.persist();
        flush_persist_worker();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("future=opaque"));
        assert!(body.contains("avatarSha256="));
        assert!(!body.contains(&payload));
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), payload);
        #[cfg(unix)]
        for file in [&path, &sidecar] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o600);
        }

        let mut settings = ConnectSettings::load(path.clone());
        assert_eq!(settings.avatar_png_b64.as_ref(), payload);
        let mut writes = 0;
        write_profile(&settings.clone(), |file, _| {
            assert_eq!(file, path);
            writes += 1;
            true
        });
        assert_eq!(writes, 1, "unchanged payload must not be written again");
        settings.avatar_png_b64 = "BAUG".repeat(8192).into();
        write_profile(&settings, |file, body| file != path && write_settings_file(file, body));
        assert_eq!(ConnectSettings::load(path.clone()).avatar_png_b64.as_ref(), payload);
        settings.persist();
        flush_persist_worker();
        assert!(!sidecar.exists());
        let next = avatar_path(&path, &avatar_digest(&settings.avatar_png_b64));
        assert_eq!(ConnectSettings::load(path.clone()).avatar_png_b64, settings.avatar_png_b64);
        settings.clear_avatar();
        flush_persist_worker();
        assert!(!next.exists());
        assert!(ConnectSettings::load(path).avatar_png_b64.is_empty());
    }

    #[test]
    fn missing_or_invalid_avatar_survives_unrelated_saves_until_replaced_or_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.txt");
        let payload = "AQID".repeat(8192);
        let id = avatar_digest(&payload);
        let sidecar = avatar_path(&path, &id);
        std::fs::write(&path, format!("avatarSha256={id}\n")).unwrap();
        for corrupt in [false, true] {
            if corrupt {
                std::fs::write(&sidecar, "BAUG".repeat(8192)).unwrap();
            }
            let mut settings = ConnectSettings::load(path.clone());
            assert!(settings.avatar_png_b64.is_empty());
            settings.set_profile_name(if corrupt { "Second" } else { "First" });
            flush_persist_worker();
            assert!(std::fs::read_to_string(&path).unwrap().contains(&format!("avatarSha256={id}")));
        }
        std::fs::write(&sidecar, &payload).unwrap();
        assert_eq!(ConnectSettings::load(path.clone()).avatar_png_b64.as_ref(), payload);
        std::fs::remove_file(&sidecar).unwrap();
        let mut settings = ConnectSettings::load(path.clone());
        settings.clear_avatar();
        flush_persist_worker();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("avatarSha256="));

        std::fs::write(&path, format!("avatarSha256={id}\n")).unwrap();
        let mut settings = ConnectSettings::load(path.clone());
        settings.set_avatar_b64("BAUG".to_owned());
        flush_persist_worker();
        assert_eq!(ConnectSettings::load(path).avatar_png_b64.as_ref(), "BAUG");
    }

    #[test]
    fn large_avatar_falls_back_to_inline_when_sidecar_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.txt");
        let mut settings = ConnectSettings::load(path.clone());
        settings.avatar_png_b64 = "AQID".repeat(8192).into();
        write_profile(&settings, |file, body| file == path && write_settings_file(file, body));
        assert_eq!(ConnectSettings::load(path).avatar_png_b64, settings.avatar_png_b64);
    }

    #[test]
    fn avatar_identity_changes_only_on_replacement_or_clear() {
        let mut settings = ConnectSettings::default();
        settings.set_avatar_b64("AQID".to_owned());
        let saved = settings.clone();
        settings.set_avatar_b64("AQID".to_owned());
        assert!(Arc::ptr_eq(&settings.avatar_png_b64, &saved.avatar_png_b64));
        settings.set_avatar_b64("BAUG".to_owned());
        assert!(!Arc::ptr_eq(&settings.avatar_png_b64, &saved.avatar_png_b64));
        assert_eq!(settings.avatar_png_bytes(), Some(vec![4, 5, 6]));
        settings.clear_avatar();
        assert!(settings.avatar_png_bytes().is_none());
    }

    #[test]
    fn avatar_pipeline_downscales_caps_and_errors_like_dart() {
        // A 512x256 photo shrinks to fit 128x128 as PNG (magic bytes).
        let b64 = encode_avatar_bytes(&png_bytes(512, 256, (200, 30, 90, 255))).unwrap();
        let png = base64_decode(&b64).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "PNG magic");
        let decoded = image::load_from_memory(&png).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (128, 64));
        assert!(b64.len() <= MAX_AVATAR_BYTES as usize);

        // Raised from Dart's 256 KiB to 4 MiB of base64 for high-res animated avatars.
        assert_eq!(MAX_AVATAR_BYTES, 4 * 1024 * 1024);

        // Non-image and empty inputs carry Dart's messages.
        assert_eq!(
            encode_avatar_bytes(b"not an image").unwrap_err(),
            "could not read that image — pick a PNG, JPG, GIF or WebP photo"
        );
        assert_eq!(encode_avatar_file("").unwrap(), "");
        assert_eq!(
            encode_avatar_file("/nonexistent/starsync-avatar.png").unwrap_err(),
            "avatar file not found — pick it again"
        );
        let dir = test_dir("avatarfile");
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.png");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            encode_avatar_file(empty.to_str().unwrap()).unwrap_err(),
            "that avatar file is empty — pick a PNG, JPG, GIF or WebP photo"
        );
        let good = dir.join("me.png");
        std::fs::write(&good, png_bytes(64, 64, (10, 20, 30, 255))).unwrap();
        let from_file = encode_avatar_file(good.to_str().unwrap()).unwrap();
        assert!(from_file.starts_with("iVBOR"), "small PNG stays under the cap as-is");

        // avatar_wire_base64: as-is under the cap (the cropped PNG).
        let small = png_bytes(32, 32, (1, 2, 3, 255));
        let wire = avatar_wire_base64(&small).unwrap();
        assert_eq!(base64_decode(&wire).unwrap(), small);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_colour_hsv_matches_dart_rules() {
        // Round-trip every swatch through HSV -> wire.
        for wire in starsync_core::settings_schema::PROFILE_COLORS {
            let hsv = hsv_from_wire(wire).expect("valid wire");
            assert_eq!(wire_from_hsv(hsv), wire, "swatch round-trips {wire}");
        }
        // Typed #rgb expands; hex parsing lives in settings_schema.
        assert_eq!(
            starsync_core::settings_schema::color_from_hex("#fa0").as_deref(),
            Some("#ffaa00")
        );
        // A grey/black pick keeps the previous hue (didUpdateWidget).
        let green = hsv_from_wire("#7e57c2").unwrap();
        let (hue, _, _) = hsv_from_wire("#00ff00").unwrap();
        let kept = hsv_from_wire_keep_hue(Some((hue, 0.0, 0.0)), "#808080").unwrap();
        assert!((kept.0 - hue).abs() < 0.01, "grey keeps hue");
        assert!(kept.1 == 0.0, "grey saturation zero");
        let kept_black = hsv_from_wire_keep_hue(Some((hue, 0.5, 0.5)), "#000000").unwrap();
        assert!((kept_black.0 - hue).abs() < 0.01, "black keeps hue");
        // A chromatic colour takes its own hue.
        let switched = hsv_from_wire_keep_hue(Some((hue, 0.0, 0.0)), "#7e57c2").unwrap();
        assert!((switched.0 - green.0).abs() < 0.01);
        // HSV -> wire matches Dart's rounding: 40% along the hue area (green).
        let hsv = (0.4 * 359.999, 1.0, 1.0);
        let wire = wire_from_hsv(hsv);
        assert_eq!(wire, "#00ff66", "40% hue is green: {wire}");
    }

    #[test]
    fn picture_picker_paths_and_crop_like_dart() {
        use image::ImageEncoder as _;
        assert!(is_picture_path("/a/b.JPG"));
        assert!(is_picture_path("/a/b.webp"));
        assert!(!is_picture_path("/a/b.mkv"));
        assert!(!is_picture_path("/a/b"));
        assert_eq!(
            PICTURE_EXTENSIONS,
            ["png", "jpg", "jpeg", "webp", "gif", "bmp"]
        );
        // 400x200: cover scale 1.5, viewport shows source x 100..300.
        let img = image::RgbaImage::from_fn(400, 200, |x, _| {
            if x < 200 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 255, 255])
            }
        });
        let mut raw = Vec::new();
        image::codecs::png::PngEncoder::new(&mut raw)
            .write_image(img.as_raw(), 400, 200, image::ExtendedColorType::Rgba8)
            .unwrap();
        let (w, h, pw, ph, rgba) = picture_preview_rgba(&raw).unwrap();
        assert_eq!((w, h), (400, 200));
        assert_eq!((pw, ph), (400, 200));
        assert_eq!(rgba.len(), 400 * 200 * 4);
        let png = crop_avatar_png(&raw, 1.0, (0.0, 0.0)).unwrap();
        let out = image::load_from_memory(&png).unwrap();
        assert_eq!((out.width(), out.height()), (256, 256), "256 square");
        // Center x=128 maps to source x=200.4: blue side.
        let p = out.to_rgba8();
        let px = p.get_pixel(128, 128);
        assert!(px[2] > 180 && px[0] < 80, "center is blue side: {px:?}");
        // Far left edge maps inside source x≈104: red side.
        let left = p.get_pixel(4, 128);
        assert!(left[0] > 180 && left[2] < 80, "left edge is red side: {left:?}");
        // Bad bytes should not decode.
        assert_eq!(
            crop_avatar_png(b"nope", 1.0, (0.0, 0.0)).unwrap_err(),
            "Couldn't read that picture"
        );
    }

    #[test]
    fn anime4k_extraction_writes_the_bundled_set() {
        // Every name in Dart's file lists is bundled here (14 files).
        let dir = test_dir("shaders");
        for name in starsync_core::settings_schema::anime4k_all_files() {
            let path = ensure_anime4k_file(&dir, name).unwrap_or_else(|| panic!("{name} bundled"));
            assert!(path.is_file(), "{name} extracted");
            assert!(path.metadata().unwrap().len() > 0);
        }
        // Re-extraction is a no-op (same size kept).
        let before = std::fs::read(dir.join("Anime4K_Clamp_Highlights.glsl")).unwrap();
        ensure_anime4k_file(&dir, "Anime4K_Clamp_Highlights.glsl").unwrap();
        assert_eq!(std::fs::read(dir.join("Anime4K_Clamp_Highlights.glsl")).unwrap(), before);
        assert!(ensure_anime4k_file(&dir, "Nope.glsl").is_none());
        // Extraction writes the highp-rewritten bytes (Dart
        // `extractAnime4k`): a network file gains the helper and
        // every define read goes through it.
        let raw = ANIME4K_BUNDLED
            .iter()
            .find(|(n, _)| *n == "Anime4K_Restore_CNN_VL.glsl")
            .map(|(_, b)| *b)
            .expect("bundled");
        let written = std::fs::read(dir.join("Anime4K_Restore_CNN_VL.glsl")).unwrap();
        let expect = starsync_core::settings_schema::highp_anime4k(&String::from_utf8_lossy(raw))
            .into_bytes();
        assert_eq!(written, expect, "extracted bytes are the highp rewrite");
        assert!(written.len() > raw.len(), "rewrite grows the file (helper + wraps)");
        let text = String::from_utf8_lossy(&written);
        for line in text.lines().filter(|l| {
            l.starts_with("#define g_") || l.starts_with("#define go_")
        }) {
            assert!(line.contains("starsync_hp("), "unwrapped define read: {line}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
