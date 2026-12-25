//! UI-free Starsync wire protocol (proto 17) and shared client rules.
//!
//! Ported from the Flutter app's `sync_relay_core` package
//! (`protocol.dart`, `constants.dart`, `clock_sync.dart`, `presence.dart`)
//! plus the desktop `InviteLink` parser. Wire-compatible: additive fields
//! only, unknown fields are tolerated (and captured where a struct carries
//! an `extra` map).

pub mod afk_watch;
pub mod clock_sync;
pub mod constants;
pub mod cookies;
pub mod delivery;
pub mod invite;
pub mod jellyfin;
pub mod library;
pub mod link_probe;
pub mod live_follow;
pub mod live_window;
pub mod media_marks;
pub mod media_plan;
pub mod presence;
pub mod relay;
pub mod relay_pieces;
#[path = "../../shared/captions.rs"]
pub mod captions;
pub mod protocol;
pub mod settings_schema;
pub mod space_gesture;
pub mod state_diff;
pub mod sync_rules;
pub mod time;
pub mod user_seek;
pub mod watch_session;
pub mod whats_next;
pub mod yt_dlp;

pub use afk_watch::{AFK_GUARD_MS, AFK_IDLE_MS, AFK_MINIMISED_MS, AfkStep, AfkWatch, WindowActivity};
pub use clock_sync::ClockSync;
pub use settings_schema::{
    ANIME4K_VERSION, BadgeStyle, ChatPopups, ControlsSize, ControlsSkin, HwdecMode, NotifyStyle,
    OptionalControl, ShaderPreset, ShaderQuality, ThemeMode, WaitDisplay, anime4k_all_files, anime4k_files,
    auto_hwdec, color_from_hex, highp_anime4k, join_shader_paths, shader_label, shader_list_matches,
    subtitle_lift_pos,
};
pub use invite::{
    InviteLink, OpenLink, OPEN_LINK_MAX_URL_BYTES, address_in, invite_fingerprint, invite_in,
    looks_like_open_link,
};
pub use presence::{Presence, PresencePolicy, PresenceReason, Purpose};
pub use space_gesture::{HoldKind, HoldView, SpaceAction, SpaceGesture, SpaceTiming};
pub use state_diff::{PlayerAction, StateDiff};
pub use sync_rules::{Correction, DriftAction, DriftTracker};
pub use time::{ago_text, clock_text, format_iso8601_utc_ms, parse_iso8601_utc_ms, parse_iso8601_utc_us};
pub use user_seek::{SeekRetry, SettledSeek, UserSeekGate};
pub use watch_session::{WatchOutcome, WatchSession, WatchVerdict};
pub use media_marks::{
    CachedRanges, MarkedChapter, SkipKind, SkipOffer, SkipRange, cached_spans,
    chapter_index_at, chapter_step_target, chapters_from_starts, ending_range, format_clock,
    is_ending_title, is_opening_title, opening_range, skip_offer_at, uncached_spans,
};
pub use live_follow::{
    AT_LIVE_SECS, LiveBar, LiveFollow, LiveStep, behind_live, clamp_live_seek, grows_like_live,
    live_time_text, live_top_of, seek_goes_live,
};
pub use live_window::{
    HlsWindow, LIVE_OPEN_SEGMENTS, LiveWindow, hls_variant_of, live_start_option, parse_hls_window,
    playlist_url_of,
};
pub use whats_next::{QueueHow, QueuePerformer};
pub use link_probe::{
    has_media_extension, html_title, is_page_url, looks_like_media_file, may_need_sign_in, play_error_text,
    with_cookie_note,
};
pub use yt_dlp::{
    cookie_header_of, mpv_edl, pick_pieces, pick_single_file, pick_split, pick_tracks, yt_dlp_error_text, ResolvedMedia,
    YtDlpFormat, YtDlpInfo, YtDlpPlay, YtDlpSubtitle, YtDlpTrack,
};
pub use protocol::{
    ArtMessage, Caps, ChatMessage, ChatNotice, ClientMsg, ContinueIntent, ErrCode, ErrorFrame,
    FeedMessage, Health, HelloMessage, HoldInfo, JellyfinRef, Media, MediaRelay, Member,
    NudgeIntent, NudgeNotice, PingMessage, PongMessage, PresenceIntent, ProfileIntent,
    QueueAdvance, QueueIntent, QueueItem, RelayTrackSpec, ReportMessage, SeekIntent, ServerMsg,
    StateBroadcast, SwapIntent, SwapRestore, User, WelcomeMessage, clean_queue_text,
    valid_queue_key,
};
pub use media_plan::{
    LinkTrackSource, LinkRelay, MediaOrigin, ServerEndpoint, SwapDecision, ViewerPlanInput,
    ViewerSource, alone_in, file_swap_decision, link_swap_decision, plan_viewer_media,
    relay_waits_for_source,
};
pub use relay::{
    DEFAULT_SID, RELAY_STOP_CODES, SourceFrame, SourceInfo, SourceTrackInfo, decode_binary_frame,
    encode_binary_frame, encode_component, hosted_file_url, is_relay_stop_code, jellyfin_relay_url,
    parse_source_frame, relay_track_url, relay_url, relay_url_name, relay_viewer_url,
    source_frame_json, source_frame_text,
};
pub use library::{
    EpisodeGap, FileKind, FolderHint, LocalEpisode, LocalFile, LocalKind, LocalLibrary, LocalNext,
    LocalSeason, LocalShow, MatchCandidate, ParsedName, ReleaseKind, VIDEO_EXTENSIONS,
    SUBTITLE_EXTENSIONS, group_local, kind_of, match_key, movie_match_key, next_after_path,
    normalize_series, parse_folder_name, parse_release_name, pick_match, read_local_file,
    score_match, season_marker, title_similarity,
};
pub use jellyfin::{
    AuthResult, ImageRef, ImageType, ItemKind, ItemPage, ItemQuery, JellyfinClientInfo, JellyfinItem,
    JellyfinLink, JellyfinUser, MediaSegment, MediaSource, MediaStream, PlaybackInfo, PlaybackReport,
    QuickConnectSession, SegmentType, ServerInfo, StreamType, TICKS_PER_SECOND, TrackPreference,
    TrackSelection, UserData, episode_after, episode_before, jellyfin_web_url, match_track,
    match_tracks, normalize_item_id, normalize_language, normalize_server_url, parse_jellyfin_link,
    sanitize_jf_access, secs_to_ticks, ticks_to_secs,
};
