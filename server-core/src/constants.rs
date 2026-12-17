// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/constants.rs
//! Port of `packages/core/lib/src/constants.dart`.
//!
//! [`RelayConstants`] mirrors the Dart `RelayConstants` class: every constant
//! is available both as an associated constant on [`RelayConstants`] and as a
//! module-level alias with the same name, so downstream modules can use either
//! style.
//!
//! The app/update identity constants at the bottom come from
//! `packages/core/lib/src/updater.dart` (`appVersion`, the update manifest
//! URLs and the binary names); they are kept here so every crate can read the
//! stamped version without depending on the updater module.
//!
//! `ErrCode` and `CloseCodes` are defined in `protocol.dart` and therefore
//! live in [`crate::protocol`], not here.

/// Relay protocol constants and limits (`RelayConstants` in Dart).
pub struct RelayConstants;

impl RelayConstants {
    /// The wire version this build speaks best (`hello.proto`,
    /// `welcome.proto`); always [`RelayConstants::PROTO_MAX`].
    pub const PROTO_VERSION: i32 = Self::PROTO_MAX;

    /// The range of wire versions this build accepts (`hello.protoMin` ..
    /// `hello.proto` on a client, `/health.protoMin` .. `protoMax` on a
    /// server). Additions within a version family raise [`PROTO_MAX`] only.
    pub const PROTO_MIN: i32 = 17;
    pub const PROTO_MAX: i32 = 17;

    // Relay (`/r/...`): a member's bytes through the server's buffer.
    pub const RELAY_SLICE_BYTES: usize = 256 * 1024;
    pub const RELAY_FRAME_BYTES: usize = 64 * 1024;

    /// Defaults for the buffer; they mirror a viewer's mpv buffer (150 s /
    /// 256 MiB ahead, 64 MiB back), so whatever a viewer may seek to soon is
    /// already on the server.
    pub const RELAY_AHEAD_BYTES: usize = 256 << 20;
    pub const RELAY_BACK_BYTES: usize = 64 << 20;

    /// Kept regardless of position: containers keep their index at the start
    /// or the end, and players read both on open and on seeks.
    pub const RELAY_PIN_BYTES: usize = 2 << 20;

    /// A relayed media of several tracks splits the buffer by bitrate; no
    /// track gets less than this ahead or behind.
    pub const RELAY_TRACK_FLOOR_BYTES: usize = 8 << 20;

    /// Upstream GETs are split into ranges of at most this (yt-dlp's
    /// `http_chunk_size` when it gives one): YouTube throttles longer ones to
    /// about twice the bitrate.
    pub const RELAY_UPSTREAM_CHUNK_BYTES: usize = 10 << 20;
    pub const RELAY_MIN_WINDOW_BYTES: usize = 256 * 1024;
    pub const RELAY_MAX_WINDOW_BYTES: usize = 8 << 20;

    /// A viewer request waits this long for its bytes (source away) before
    /// the server gives up on it.
    pub const RELAY_WAIT_SECS: u64 = 60;

    /// Failed pulls in a row back off: 250 ms doubling up to this, back to
    /// none once bytes come again.
    pub const RELAY_RETRY_MAX_MS: u64 = 8000;

    /// A relay viewer's response headers wait at most this long for its
    /// first bytes, under mpv's 5 s `network-timeout`: a header that never
    /// comes in time costs ffmpeg the file's size for good.
    pub const RELAY_HEADER_WAIT_MS: u64 = 4000;

    /// The source's own buffer of a link it reads once for its player and
    /// the upload (`SharedSource`), all tracks together besides the pins:
    /// the two read within [`SHARED_AHEAD_BYTES`] of each other.
    pub const SHARED_AHEAD_BYTES: usize = 64 << 20;
    pub const SHARED_BACK_BYTES: usize = 16 << 20;

    /// The warm relay (Up next's first relayed item, before it goes up)
    /// keeps this much ahead of and behind its viewers' preloads, besides
    /// the pins: about what a preload player reads ahead (48 MiB), never the
    /// whole media.
    pub const RELAY_WARM_AHEAD_BYTES: usize = 32 << 20;
    pub const RELAY_WARM_BACK_BYTES: usize = 8 << 20;

    pub const SEEK_DEBOUNCE_MS: u64 = 300;
    pub const DRIFT_SEEK_THRESHOLD_SECS: f64 = 5.0;
    pub const SLOW_DOWN_THRESHOLD_SECS: f64 = 1.5;
    pub const SLOW_DOWN_RATE: f64 = 0.95;
    pub const MIN_BUFFER_SECS: f64 = 4.0;

    /// Near the end the buffer requirement is what is left minus this, so a
    /// client slightly ahead of the clock (or whose last packet ends a bit
    /// early) still passes.
    pub const END_SLACK_SECS: f64 = 2.0;
    pub const RESUME_HYSTERESIS_SECS: f64 = 4.0;

    pub const STATE_HEARTBEAT_SECS: u64 = 1;
    pub const PING_INTERVAL_SECS: u64 = 5;

    /// Server liveness defaults (`Liveness`, PROTOCOL.md "Presence"): a
    /// socket without a frame for [`SILENCE_SECS`] is closed and its member
    /// is `gone`; a `gone` member is kept [`GRACE_SECS`] (`welcome.grace`),
    /// then it leaves; the feed says `gone` only after [`GONE_NOTICE_SECS`]
    /// (a quick return says nothing). A joiner holds a HELD gate at most
    /// [`JOINER_HOLD_SECS`] (D2) and stays `joining` at most
    /// [`JOINING_TIMEOUT_SECS`].
    pub const SILENCE_SECS: u64 = 15;
    pub const GRACE_SECS: u64 = 600;
    pub const GONE_NOTICE_SECS: u64 = 10;
    pub const JOINER_HOLD_SECS: u64 = 15;
    pub const JOINING_TIMEOUT_SECS: u64 = 60;

    /// Feed lines the server keeps for `hello.feedAfter` (the replay in
    /// `welcome.feed`).
    pub const FEED_REPLAY_LINES: usize = 50;

    /// `hello.client`: an opaque per-install id, base64url, this long.
    pub const MIN_CLIENT_ID_LENGTH: usize = 16;
    pub const MAX_CLIENT_ID_LENGTH: usize = 64;

    /// `media.ref` (`MediaRef`) as JSON: at most this many bytes.
    pub const MAX_MEDIA_REF_BYTES: usize = 2048;

    /// Base64-char count of the avatar string, enforced at hello and
    /// profile. 256 KiB leaves wide headroom over any 128x128 pipeline PNG
    /// (raw bitmap <= 64 KiB, worst-case base64 ~95 KiB chars) — deliberate
    /// over-size for private-server use. PNG keeps transparency; JPEG did
    /// not. Only the hash rides in `state`; the bytes are fetched once.
    pub const MAX_AVATAR_BYTES: usize = 256 * 1024;

    /// Decoded-byte caps of the current media's art (`art` message).
    pub const MAX_POSTER_BYTES: usize = 256 * 1024;
    pub const MAX_BANNER_BYTES: usize = 768 * 1024;
    pub const MAX_NAME_LENGTH: usize = 32;
    pub const MAX_CHAT_LENGTH: usize = 500;

    /// Characters of `report.error` the server keeps.
    pub const MAX_MEMBER_ERROR_LENGTH: usize = 120;

    /// Nudges one member may send: at most this many per second and per
    /// minute; the server drops the rest silently.
    pub const NUDGES_PER_SEC: u32 = 3;
    pub const NUDGES_PER_MIN: u32 = 20;

    /// Up next (`queue`): at most this many items; a title or second line
    /// is cut to [`MAX_QUEUE_TEXT_LENGTH`] characters; an item's picture is
    /// capped like a poster ([`MAX_POSTER_BYTES`]). A play request nobody
    /// acts on ends after [`QUEUE_PLAY_TIMEOUT_SECS`]. The countdown to the
    /// first item at the end of the media (`state.advance`) runs
    /// [`ADVANCE_SECS`].
    pub const MAX_QUEUE_ITEMS: usize = 100;
    pub const MAX_QUEUE_TEXT_LENGTH: usize = 200;
    pub const QUEUE_PLAY_TIMEOUT_SECS: u64 = 30;
    pub const ADVANCE_SECS: u64 = 10;

    /// Diagnostics sharing (`/l/...`, ARCHITECTURE "Logging"): a member's
    /// batch carries at most [`DIAG_BATCH_BYTES`] of lines (gzip on the
    /// wire, at most [`DIAG_BATCH_BYTES`] compressed and
    /// [`DIAG_DECODED_BYTES`] unpacked); it keeps up to
    /// [`DIAG_BUFFER_BYTES`] while it cannot send (oldest dropped) and sends
    /// every [`DIAG_INTERVAL_SECS`]. The server takes at most
    /// [`DIAG_POSTS_PER_MIN`] posts and [`DIAG_BYTES_PER_MIN`] unpacked bytes
    /// per member and minute (429 beyond). A "Mark a problem" note is cut to
    /// [`MAX_PROBLEM_NOTE_LENGTH`] characters.
    pub const DIAG_BATCH_BYTES: usize = 256 * 1024;
    pub const DIAG_DECODED_BYTES: usize = 1 << 20;
    pub const DIAG_BUFFER_BYTES: usize = 2 << 20;
    pub const DIAG_INTERVAL_SECS: u64 = 10;
    pub const DIAG_POSTS_PER_MIN: u32 = 30;
    pub const DIAG_BYTES_PER_MIN: usize = 4 << 20;
    pub const MAX_PROBLEM_NOTE_LENGTH: usize = 200;
}

// Module-level aliases for callers that prefer `constants::PROTO_MIN` over
// `constants::RelayConstants::PROTO_MIN`.

pub const PROTO_VERSION: i32 = RelayConstants::PROTO_VERSION;
pub const PROTO_MIN: i32 = RelayConstants::PROTO_MIN;
pub const PROTO_MAX: i32 = RelayConstants::PROTO_MAX;

pub const RELAY_SLICE_BYTES: usize = RelayConstants::RELAY_SLICE_BYTES;
pub const RELAY_FRAME_BYTES: usize = RelayConstants::RELAY_FRAME_BYTES;
pub const RELAY_AHEAD_BYTES: usize = RelayConstants::RELAY_AHEAD_BYTES;
pub const RELAY_BACK_BYTES: usize = RelayConstants::RELAY_BACK_BYTES;
pub const RELAY_PIN_BYTES: usize = RelayConstants::RELAY_PIN_BYTES;
pub const RELAY_TRACK_FLOOR_BYTES: usize = RelayConstants::RELAY_TRACK_FLOOR_BYTES;
pub const RELAY_UPSTREAM_CHUNK_BYTES: usize = RelayConstants::RELAY_UPSTREAM_CHUNK_BYTES;
pub const RELAY_MIN_WINDOW_BYTES: usize = RelayConstants::RELAY_MIN_WINDOW_BYTES;
pub const RELAY_MAX_WINDOW_BYTES: usize = RelayConstants::RELAY_MAX_WINDOW_BYTES;
pub const RELAY_WAIT_SECS: u64 = RelayConstants::RELAY_WAIT_SECS;
pub const RELAY_RETRY_MAX_MS: u64 = RelayConstants::RELAY_RETRY_MAX_MS;
pub const RELAY_HEADER_WAIT_MS: u64 = RelayConstants::RELAY_HEADER_WAIT_MS;
pub const SHARED_AHEAD_BYTES: usize = RelayConstants::SHARED_AHEAD_BYTES;
pub const SHARED_BACK_BYTES: usize = RelayConstants::SHARED_BACK_BYTES;
pub const RELAY_WARM_AHEAD_BYTES: usize = RelayConstants::RELAY_WARM_AHEAD_BYTES;
pub const RELAY_WARM_BACK_BYTES: usize = RelayConstants::RELAY_WARM_BACK_BYTES;

pub const SEEK_DEBOUNCE_MS: u64 = RelayConstants::SEEK_DEBOUNCE_MS;
pub const DRIFT_SEEK_THRESHOLD_SECS: f64 = RelayConstants::DRIFT_SEEK_THRESHOLD_SECS;
pub const SLOW_DOWN_THRESHOLD_SECS: f64 = RelayConstants::SLOW_DOWN_THRESHOLD_SECS;
pub const SLOW_DOWN_RATE: f64 = RelayConstants::SLOW_DOWN_RATE;
pub const MIN_BUFFER_SECS: f64 = RelayConstants::MIN_BUFFER_SECS;
pub const END_SLACK_SECS: f64 = RelayConstants::END_SLACK_SECS;
pub const RESUME_HYSTERESIS_SECS: f64 = RelayConstants::RESUME_HYSTERESIS_SECS;

pub const STATE_HEARTBEAT_SECS: u64 = RelayConstants::STATE_HEARTBEAT_SECS;
pub const PING_INTERVAL_SECS: u64 = RelayConstants::PING_INTERVAL_SECS;
pub const SILENCE_SECS: u64 = RelayConstants::SILENCE_SECS;
pub const GRACE_SECS: u64 = RelayConstants::GRACE_SECS;
pub const GONE_NOTICE_SECS: u64 = RelayConstants::GONE_NOTICE_SECS;
pub const JOINER_HOLD_SECS: u64 = RelayConstants::JOINER_HOLD_SECS;
pub const JOINING_TIMEOUT_SECS: u64 = RelayConstants::JOINING_TIMEOUT_SECS;
pub const FEED_REPLAY_LINES: usize = RelayConstants::FEED_REPLAY_LINES;
pub const MIN_CLIENT_ID_LENGTH: usize = RelayConstants::MIN_CLIENT_ID_LENGTH;
pub const MAX_CLIENT_ID_LENGTH: usize = RelayConstants::MAX_CLIENT_ID_LENGTH;
pub const MAX_MEDIA_REF_BYTES: usize = RelayConstants::MAX_MEDIA_REF_BYTES;

pub const MAX_AVATAR_BYTES: usize = RelayConstants::MAX_AVATAR_BYTES;
pub const MAX_POSTER_BYTES: usize = RelayConstants::MAX_POSTER_BYTES;
pub const MAX_BANNER_BYTES: usize = RelayConstants::MAX_BANNER_BYTES;
pub const MAX_NAME_LENGTH: usize = RelayConstants::MAX_NAME_LENGTH;
pub const MAX_CHAT_LENGTH: usize = RelayConstants::MAX_CHAT_LENGTH;
pub const MAX_MEMBER_ERROR_LENGTH: usize = RelayConstants::MAX_MEMBER_ERROR_LENGTH;
pub const NUDGES_PER_SEC: u32 = RelayConstants::NUDGES_PER_SEC;
pub const NUDGES_PER_MIN: u32 = RelayConstants::NUDGES_PER_MIN;

pub const MAX_QUEUE_ITEMS: usize = RelayConstants::MAX_QUEUE_ITEMS;
pub const MAX_QUEUE_TEXT_LENGTH: usize = RelayConstants::MAX_QUEUE_TEXT_LENGTH;
pub const QUEUE_PLAY_TIMEOUT_SECS: u64 = RelayConstants::QUEUE_PLAY_TIMEOUT_SECS;
pub const ADVANCE_SECS: u64 = RelayConstants::ADVANCE_SECS;

pub const DIAG_BATCH_BYTES: usize = RelayConstants::DIAG_BATCH_BYTES;
pub const DIAG_DECODED_BYTES: usize = RelayConstants::DIAG_DECODED_BYTES;
pub const DIAG_BUFFER_BYTES: usize = RelayConstants::DIAG_BUFFER_BYTES;
pub const DIAG_INTERVAL_SECS: u64 = RelayConstants::DIAG_INTERVAL_SECS;
pub const DIAG_POSTS_PER_MIN: u32 = RelayConstants::DIAG_POSTS_PER_MIN;
pub const DIAG_BYTES_PER_MIN: usize = RelayConstants::DIAG_BYTES_PER_MIN;
pub const MAX_PROBLEM_NOTE_LENGTH: usize = RelayConstants::MAX_PROBLEM_NOTE_LENGTH;

// App/update identity constants (from `updater.dart`; `APP_VERSION` is
// stamped at compile time, defaulting to `0.0.0-dev`).

/// Default version for builds that did not stamp `APP_VERSION`
/// (`String.fromEnvironment('APP_VERSION', defaultValue: '0.0.0-dev')`).
pub const DEFAULT_APP_VERSION: &str = "0.0.0-dev";

/// The app and dedicated server version, stamped from the `APP_VERSION`
/// compile-time environment variable when present.
pub const APP_VERSION: &str = match option_env!("APP_VERSION") {
    Some(version) => version,
    None => DEFAULT_APP_VERSION,
};

pub const UPDATE_MANIFEST_URL: &str =
    "https://git.senkochan.moe/Foxyz/sync_replay_project/raw/branch/main/updates/manifest.json";
pub const DEV_MANIFEST_URL: &str =
    "https://git.senkochan.moe/Foxyz/sync_replay_project/releases/download/dev/manifest.json";

/// The app's binary in a release bundle (`.exe` on Windows).
pub const APP_BINARY_NAME: &str = "starsync";
/// The dedicated server's binary next to it (`.exe` on Windows).
pub const SERVER_BINARY_NAME: &str = "starsync-server";

/// The names up to 1.2.x. The archive still carries launchers by these
/// names; launchers and copies with an old name give way to the new binary
/// next to them.
pub const LEGACY_APP_BINARY_NAME: &str = "watch_together";
pub const LEGACY_SERVER_BINARY_NAME: &str = "watch-together-server";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proto_version_constants_match_dart() {
        assert_eq!(RelayConstants::PROTO_MIN, 17);
        assert_eq!(RelayConstants::PROTO_MAX, 17);
        assert_eq!(RelayConstants::PROTO_VERSION, RelayConstants::PROTO_MAX);
        assert_eq!(RelayConstants::PROTO_VERSION, 17);
    }

    #[test]
    fn relay_buffer_constants_match_dart() {
        assert_eq!(RelayConstants::RELAY_SLICE_BYTES, 262_144);
        assert_eq!(RelayConstants::RELAY_FRAME_BYTES, 65_536);
        assert_eq!(RelayConstants::RELAY_AHEAD_BYTES, 268_435_456);
        assert_eq!(RelayConstants::RELAY_BACK_BYTES, 67_108_864);
        assert_eq!(RelayConstants::RELAY_PIN_BYTES, 2_097_152);
        assert_eq!(RelayConstants::RELAY_TRACK_FLOOR_BYTES, 8_388_608);
        assert_eq!(RelayConstants::RELAY_UPSTREAM_CHUNK_BYTES, 10_485_760);
        assert_eq!(RelayConstants::RELAY_MIN_WINDOW_BYTES, 262_144);
        assert_eq!(RelayConstants::RELAY_MAX_WINDOW_BYTES, 8_388_608);
        assert_eq!(RelayConstants::RELAY_WAIT_SECS, 60);
        assert_eq!(RelayConstants::RELAY_RETRY_MAX_MS, 8_000);
        assert_eq!(RelayConstants::RELAY_HEADER_WAIT_MS, 4_000);
        assert_eq!(RelayConstants::SHARED_AHEAD_BYTES, 67_108_864);
        assert_eq!(RelayConstants::SHARED_BACK_BYTES, 16_777_216);
        assert_eq!(RelayConstants::RELAY_WARM_AHEAD_BYTES, 33_554_432);
        assert_eq!(RelayConstants::RELAY_WARM_BACK_BYTES, 8_388_608);
    }

    #[test]
    fn playback_and_presence_constants_match_dart() {
        assert_eq!(RelayConstants::SEEK_DEBOUNCE_MS, 300);
        assert_eq!(RelayConstants::DRIFT_SEEK_THRESHOLD_SECS, 5.0);
        assert_eq!(RelayConstants::SLOW_DOWN_THRESHOLD_SECS, 1.5);
        assert_eq!(RelayConstants::SLOW_DOWN_RATE, 0.95);
        assert_eq!(RelayConstants::MIN_BUFFER_SECS, 4.0);
        assert_eq!(RelayConstants::END_SLACK_SECS, 2.0);
        assert_eq!(RelayConstants::RESUME_HYSTERESIS_SECS, 4.0);
        assert_eq!(RelayConstants::STATE_HEARTBEAT_SECS, 1);
        assert_eq!(RelayConstants::PING_INTERVAL_SECS, 5);
        assert_eq!(RelayConstants::SILENCE_SECS, 15);
        assert_eq!(RelayConstants::GRACE_SECS, 600);
        assert_eq!(RelayConstants::GONE_NOTICE_SECS, 10);
        assert_eq!(RelayConstants::JOINER_HOLD_SECS, 15);
        assert_eq!(RelayConstants::JOINING_TIMEOUT_SECS, 60);
        assert_eq!(RelayConstants::FEED_REPLAY_LINES, 50);
        assert_eq!(RelayConstants::MIN_CLIENT_ID_LENGTH, 16);
        assert_eq!(RelayConstants::MAX_CLIENT_ID_LENGTH, 64);
        assert_eq!(RelayConstants::MAX_MEDIA_REF_BYTES, 2048);
    }

    #[test]
    fn caps_limits_and_diagnostics_match_dart() {
        assert_eq!(RelayConstants::MAX_AVATAR_BYTES, 262_144);
        assert_eq!(RelayConstants::MAX_POSTER_BYTES, 262_144);
        assert_eq!(RelayConstants::MAX_BANNER_BYTES, 786_432);
        assert_eq!(RelayConstants::MAX_NAME_LENGTH, 32);
        assert_eq!(RelayConstants::MAX_CHAT_LENGTH, 500);
        assert_eq!(RelayConstants::MAX_MEMBER_ERROR_LENGTH, 120);
        assert_eq!(RelayConstants::NUDGES_PER_SEC, 3);
        assert_eq!(RelayConstants::NUDGES_PER_MIN, 20);
        assert_eq!(RelayConstants::MAX_QUEUE_ITEMS, 100);
        assert_eq!(RelayConstants::MAX_QUEUE_TEXT_LENGTH, 200);
        assert_eq!(RelayConstants::QUEUE_PLAY_TIMEOUT_SECS, 30);
        assert_eq!(RelayConstants::ADVANCE_SECS, 10);
        assert_eq!(RelayConstants::DIAG_BATCH_BYTES, 262_144);
        assert_eq!(RelayConstants::DIAG_DECODED_BYTES, 1_048_576);
        assert_eq!(RelayConstants::DIAG_BUFFER_BYTES, 2_097_152);
        assert_eq!(RelayConstants::DIAG_INTERVAL_SECS, 10);
        assert_eq!(RelayConstants::DIAG_POSTS_PER_MIN, 30);
        assert_eq!(RelayConstants::DIAG_BYTES_PER_MIN, 4_194_304);
        assert_eq!(RelayConstants::MAX_PROBLEM_NOTE_LENGTH, 200);
    }

    #[test]
    fn module_aliases_match_associated_constants() {
        macro_rules! assert_alias {
            ($name:ident) => {
                assert_eq!(super::$name, RelayConstants::$name, stringify!($name));
            };
        }

        assert_alias!(PROTO_VERSION);
        assert_alias!(PROTO_MIN);
        assert_alias!(PROTO_MAX);
        assert_alias!(RELAY_SLICE_BYTES);
        assert_alias!(RELAY_FRAME_BYTES);
        assert_alias!(RELAY_AHEAD_BYTES);
        assert_alias!(RELAY_BACK_BYTES);
        assert_alias!(RELAY_PIN_BYTES);
        assert_alias!(RELAY_TRACK_FLOOR_BYTES);
        assert_alias!(RELAY_UPSTREAM_CHUNK_BYTES);
        assert_alias!(RELAY_MIN_WINDOW_BYTES);
        assert_alias!(RELAY_MAX_WINDOW_BYTES);
        assert_alias!(RELAY_WAIT_SECS);
        assert_alias!(RELAY_RETRY_MAX_MS);
        assert_alias!(RELAY_HEADER_WAIT_MS);
        assert_alias!(SHARED_AHEAD_BYTES);
        assert_alias!(SHARED_BACK_BYTES);
        assert_alias!(RELAY_WARM_AHEAD_BYTES);
        assert_alias!(RELAY_WARM_BACK_BYTES);
        assert_alias!(SEEK_DEBOUNCE_MS);
        assert_alias!(DRIFT_SEEK_THRESHOLD_SECS);
        assert_alias!(SLOW_DOWN_THRESHOLD_SECS);
        assert_alias!(SLOW_DOWN_RATE);
        assert_alias!(MIN_BUFFER_SECS);
        assert_alias!(END_SLACK_SECS);
        assert_alias!(RESUME_HYSTERESIS_SECS);
        assert_alias!(STATE_HEARTBEAT_SECS);
        assert_alias!(PING_INTERVAL_SECS);
        assert_alias!(SILENCE_SECS);
        assert_alias!(GRACE_SECS);
        assert_alias!(GONE_NOTICE_SECS);
        assert_alias!(JOINER_HOLD_SECS);
        assert_alias!(JOINING_TIMEOUT_SECS);
        assert_alias!(FEED_REPLAY_LINES);
        assert_alias!(MIN_CLIENT_ID_LENGTH);
        assert_alias!(MAX_CLIENT_ID_LENGTH);
        assert_alias!(MAX_MEDIA_REF_BYTES);
        assert_alias!(MAX_AVATAR_BYTES);
        assert_alias!(MAX_POSTER_BYTES);
        assert_alias!(MAX_BANNER_BYTES);
        assert_alias!(MAX_NAME_LENGTH);
        assert_alias!(MAX_CHAT_LENGTH);
        assert_alias!(MAX_MEMBER_ERROR_LENGTH);
        assert_alias!(NUDGES_PER_SEC);
        assert_alias!(NUDGES_PER_MIN);
        assert_alias!(MAX_QUEUE_ITEMS);
        assert_alias!(MAX_QUEUE_TEXT_LENGTH);
        assert_alias!(QUEUE_PLAY_TIMEOUT_SECS);
        assert_alias!(ADVANCE_SECS);
        assert_alias!(DIAG_BATCH_BYTES);
        assert_alias!(DIAG_DECODED_BYTES);
        assert_alias!(DIAG_BUFFER_BYTES);
        assert_alias!(DIAG_INTERVAL_SECS);
        assert_alias!(DIAG_POSTS_PER_MIN);
        assert_alias!(DIAG_BYTES_PER_MIN);
        assert_alias!(MAX_PROBLEM_NOTE_LENGTH);
    }

    #[test]
    fn app_identity_constants_match_dart() {
        assert_eq!(DEFAULT_APP_VERSION, "0.0.0-dev");
        assert_eq!(
            APP_VERSION,
            option_env!("APP_VERSION").unwrap_or(DEFAULT_APP_VERSION)
        );
        assert_eq!(
            UPDATE_MANIFEST_URL,
            "https://git.senkochan.moe/Foxyz/sync_replay_project/raw/branch/main/updates/manifest.json"
        );
        assert_eq!(
            DEV_MANIFEST_URL,
            "https://git.senkochan.moe/Foxyz/sync_replay_project/releases/download/dev/manifest.json"
        );
        assert_eq!(APP_BINARY_NAME, "starsync");
        assert_eq!(SERVER_BINARY_NAME, "starsync-server");
        assert_eq!(LEGACY_APP_BINARY_NAME, "watch_together");
        assert_eq!(LEGACY_SERVER_BINARY_NAME, "watch-together-server");
    }
}
