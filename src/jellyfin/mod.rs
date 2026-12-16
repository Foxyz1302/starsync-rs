//! The app-side Jellyfin stack: the ureq REST client and its
//! worker service (`client`), linked-account storage
//! (`accounts`), the playback progress reporter (`progress`) and
//! per-viewer track carry-over (`track_prefs`). Pure data types
//! live in `starsync-core::jellyfin`; the player sink that plays
//! resolved items lives in `sync::session_sink`.

pub mod accounts;
pub mod client;
pub mod progress;
pub mod track_prefs;

pub use accounts::{AccountsStore, EnvAccount, JellyfinAccount, env_accounts};
pub use client::{
    AccountSnap, AuthDone, AuthEvent, JellyfinClient, JellyfinError, JellyfinService, ReportEvent,
    ResolveEvent, ResolvedOwn, ValidateDone, LIST_FIELDS,
};
pub use progress::{PlayerSnapshot, ReportKind, ReportOutcome, Reporter};
pub use track_prefs::{TrackChoice, TrackPrefsStore, choose_tracks};
