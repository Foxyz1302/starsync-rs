//! UI-free Starsync wire protocol (proto 17) and shared client rules.
//!
//! Ported from the Flutter app's `sync_relay_core` package
//! (`protocol.dart`, `constants.dart`, `clock_sync.dart`, `presence.dart`)
//! plus the desktop `InviteLink` parser. Wire-compatible: additive fields
//! only, unknown fields are tolerated (and captured where a struct carries
//! an `extra` map).

pub mod clock_sync;
pub mod constants;
pub mod invite;
pub mod presence;
pub mod protocol;
pub mod space_gesture;
pub mod state_diff;
pub mod sync_rules;
pub mod time;
pub mod user_seek;
pub mod watch_session;
pub mod whats_next;

pub use clock_sync::ClockSync;
pub use invite::InviteLink;
pub use presence::{Presence, PresencePolicy, PresenceReason, Purpose};
pub use space_gesture::{HoldKind, HoldView, SpaceAction, SpaceGesture, SpaceTiming};
pub use state_diff::{PlayerAction, StateDiff};
pub use sync_rules::{Correction, DriftAction, DriftTracker};
pub use time::{parse_iso8601_utc_ms, parse_iso8601_utc_us};
pub use user_seek::{SeekRetry, SettledSeek, UserSeekGate};
pub use watch_session::{WatchOutcome, WatchSession, WatchVerdict};
pub use whats_next::{QueueHow, QueuePerformer};
pub use protocol::{
    ArtMessage, Caps, ChatMessage, ChatNotice, ClientMsg, ContinueIntent, ErrCode, ErrorFrame,
    FeedMessage, Health, HelloMessage, HoldInfo, Media, Member, NudgeIntent, NudgeNotice,
    PingMessage, PongMessage, PresenceIntent, ProfileIntent, QueueAdvance, QueueIntent,
    ReportMessage, SeekIntent, ServerMsg, StateBroadcast, SwapIntent, SwapRestore, User,
    WelcomeMessage,
};
