//! Relay constants (`RelayConstants` in Dart `constants.dart`) and socket
//! close codes (`CloseCodes` in Dart `protocol.dart`).
//!
//! Names are the Dart names in Rust screaming-snake case; integer values
//! keep Dart's signed 64-bit semantics (`i64`), fractional seconds `f64`.

pub const PROTO_VERSION: i64 = PROTO_MAX;
pub const PROTO_MIN: i64 = 17;
pub const PROTO_MAX: i64 = 17;

pub const RELAY_SLICE_BYTES: i64 = 256 * 1024;
pub const RELAY_FRAME_BYTES: i64 = 64 * 1024;
pub const RELAY_AHEAD_BYTES: i64 = 256 << 20;
pub const RELAY_BACK_BYTES: i64 = 64 << 20;
pub const RELAY_PIN_BYTES: i64 = 2 << 20;
pub const RELAY_TRACK_FLOOR_BYTES: i64 = 8 << 20;
pub const RELAY_UPSTREAM_CHUNK_BYTES: i64 = 10 << 20;
pub const RELAY_MIN_WINDOW_BYTES: i64 = 256 * 1024;
pub const RELAY_MAX_WINDOW_BYTES: i64 = 8 << 20;
pub const RELAY_WAIT_SECS: i64 = 60;
pub const RELAY_RETRY_MAX_MS: i64 = 8000;
pub const RELAY_HEADER_WAIT_MS: i64 = 4000;
pub const SHARED_AHEAD_BYTES: i64 = 64 << 20;
pub const SHARED_BACK_BYTES: i64 = 16 << 20;
pub const RELAY_WARM_AHEAD_BYTES: i64 = 32 << 20;
pub const RELAY_WARM_BACK_BYTES: i64 = 8 << 20;

pub const SEEK_DEBOUNCE_MS: i64 = 300;
pub const DRIFT_SEEK_THRESHOLD_SECS: f64 = 5.0;
pub const SLOW_DOWN_THRESHOLD_SECS: f64 = 1.5;
pub const SLOW_DOWN_RATE: f64 = 0.95;
pub const MIN_BUFFER_SECS: f64 = 4.0;
pub const END_SLACK_SECS: f64 = 2.0;
pub const RESUME_HYSTERESIS_SECS: f64 = 4.0;

pub const STATE_HEARTBEAT_SECS: i64 = 1;
pub const PING_INTERVAL_SECS: i64 = 5;
pub const SILENCE_SECS: i64 = 15;
pub const GRACE_SECS: i64 = 600;
pub const GONE_NOTICE_SECS: i64 = 10;
pub const MISSED_NOTICE_SECS: i64 = 10;
pub const FEED_REPLAY_LINES: i64 = 50;
pub const MIN_CLIENT_ID_LENGTH: i64 = 16;
pub const MAX_CLIENT_ID_LENGTH: i64 = 64;
pub const MAX_MEDIA_REF_BYTES: i64 = 2048;

// Deliberate extension over Dart's 256 KiB: high-res animated GIF/WebP
// avatars need room; all Starsync RS peers and the Rust server agree.
pub const MAX_AVATAR_BYTES: i64 = 4 * 1024 * 1024;
pub const MAX_POSTER_BYTES: i64 = 256 * 1024;
pub const MAX_BANNER_BYTES: i64 = 768 * 1024;
pub const MAX_NAME_LENGTH: i64 = 32;
pub const MAX_CHAT_LENGTH: i64 = 500;
pub const MAX_MEMBER_ERROR_LENGTH: i64 = 120;
pub const NUDGES_PER_SEC: i64 = 3;
pub const NUDGES_PER_MIN: i64 = 20;

pub const MAX_QUEUE_ITEMS: i64 = 100;
pub const MAX_QUEUE_TEXT_LENGTH: i64 = 200;
pub const QUEUE_PLAY_TIMEOUT_SECS: i64 = 30;
pub const ADVANCE_SECS: i64 = 10;

pub const LIVE_MARGIN_SECS: f64 = 3.0;
pub const LIVE_MAX_LAG_SECS: f64 = 60.0;
pub const LIVE_FALLBACK_LAG_SECS: f64 = 10.0;
pub const LIVE_STALL_SECS: f64 = 3.0;
pub const LIVE_MIN_WINDOW_SECS: f64 = 60.0;
pub const LIVE_SEEK_SETTLE_SECS: f64 = 15.0;
pub const LIVE_MIN_BUFFER_SECS: f64 = 1.0;
pub const LIVE_RESUME_MARGIN_SECS: f64 = 10.0;

pub const DIAG_BATCH_BYTES: i64 = 256 * 1024;
pub const DIAG_DECODED_BYTES: i64 = 1 << 20;
pub const DIAG_BUFFER_BYTES: i64 = 2 << 20;
pub const DIAG_INTERVAL_SECS: i64 = 10;
pub const DIAG_POSTS_PER_MIN: i64 = 30;
pub const DIAG_BYTES_PER_MIN: i64 = 4 << 20;
pub const MAX_PROBLEM_NOTE_LENGTH: i64 = 200;

/// The Dart `CloseCodes` class: the server's socket close codes.
pub struct CloseCodes;

impl CloseCodes {
    /// Relay channel: not (or no longer) the source; the source stops.
    pub const RELAY_NOT_SOURCE: i64 = 4001;
    /// Relay channel: its `info` differs from the media's first one.
    pub const RELAY_OTHER_MEDIA: i64 = 4002;
    /// Relay channel: a newer channel for the same relay replaced it.
    pub const RELAY_REPLACED: i64 = 4003;
    /// `/sync`: refused at hello, `err` `version`.
    pub const VERSION: i64 = 4010;
    /// `/sync`: refused at hello, `err` `secret`.
    pub const SECRET: i64 = 4011;
    /// `/sync`: refused at hello, `err` `rejected` or `bad`.
    pub const REFUSED: i64 = 4012;
    /// `/sync`: another hello took the member over (`err` `replaced`).
    pub const REPLACED: i64 = 4013;
    /// `/sync`: an older hello than the member's (`err` `stale`).
    pub const STALE: i64 = 4014;
    /// `/sync`: no frame for the silence limit; the member is `gone`.
    pub const SILENT: i64 = 4015;
    /// `/sync`: the hosting app stopped sharing its server; left `closed`.
    pub const CLOSED: i64 = 4016;
    /// `/sync`: the member left (`bye`, or grace over).
    pub const LEFT: i64 = 1000;
}

pub const CLOSE_RELAY_NOT_SOURCE: i64 = CloseCodes::RELAY_NOT_SOURCE;
pub const CLOSE_RELAY_OTHER_MEDIA: i64 = CloseCodes::RELAY_OTHER_MEDIA;
pub const CLOSE_RELAY_REPLACED: i64 = CloseCodes::RELAY_REPLACED;
pub const CLOSE_VERSION: i64 = CloseCodes::VERSION;
pub const CLOSE_SECRET: i64 = CloseCodes::SECRET;
pub const CLOSE_REFUSED: i64 = CloseCodes::REFUSED;
pub const CLOSE_REPLACED: i64 = CloseCodes::REPLACED;
pub const CLOSE_STALE: i64 = CloseCodes::STALE;
pub const CLOSE_SILENT: i64 = CloseCodes::SILENT;
pub const CLOSE_CLOSED: i64 = CloseCodes::CLOSED;
pub const CLOSE_LEFT: i64 = CloseCodes::LEFT;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn proto_is_17() {
        assert_eq!(PROTO_VERSION, 17);
        assert_eq!(PROTO_MIN, 17);
        assert_eq!(PROTO_MAX, 17);
    }

    #[test]
    fn liveness_and_ping_secs() {
        assert_eq!(SILENCE_SECS, 15);
        assert_eq!(GRACE_SECS, 600);
        assert_eq!(GONE_NOTICE_SECS, 10);
        assert_eq!(PING_INTERVAL_SECS, 5);
        assert_eq!(STATE_HEARTBEAT_SECS, 1);
    }

    #[test]
    fn close_codes_are_distinct() {
        let codes = [
            CloseCodes::RELAY_NOT_SOURCE,
            CloseCodes::RELAY_OTHER_MEDIA,
            CloseCodes::RELAY_REPLACED,
            CloseCodes::VERSION,
            CloseCodes::SECRET,
            CloseCodes::REFUSED,
            CloseCodes::REPLACED,
            CloseCodes::STALE,
            CloseCodes::SILENT,
            CloseCodes::CLOSED,
            CloseCodes::LEFT,
        ];
        assert_eq!(codes.iter().collect::<HashSet<_>>().len(), codes.len());
        assert_eq!(CloseCodes::SILENT, 4015);
        assert_eq!(CloseCodes::LEFT, 1000);
        assert_eq!(CLOSE_VERSION, CloseCodes::VERSION);
    }
}
