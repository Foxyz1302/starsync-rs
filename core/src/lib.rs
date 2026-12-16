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

pub use clock_sync::ClockSync;
pub use invite::InviteLink;
pub use presence::{Presence, PresencePolicy, PresenceReason, Purpose};
pub use protocol::{
    ArtMessage, Caps, ChatMessage, ChatNotice, ClientMsg, ContinueIntent, ErrCode, ErrorFrame,
    FeedMessage, Health, HelloMessage, HoldInfo, Media, Member, NudgeIntent, NudgeNotice,
    PingMessage, PongMessage, PresenceIntent, ProfileIntent, QueueAdvance, QueueIntent,
    ReportMessage, SeekIntent, ServerMsg, StateBroadcast, SwapIntent, SwapRestore, User,
    WelcomeMessage,
};
