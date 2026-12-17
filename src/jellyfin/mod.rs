//! The app-side Jellyfin stack: the ureq REST client and its
//! worker service (`client`), linked-account storage
//! (`accounts`), the playback progress reporter (`progress`) and
//! per-viewer track carry-over (`track_prefs`). Pure data types
//! live in `starsync-core::jellyfin`; the player sink that plays
//! resolved items lives in `sync::session_sink`.

pub mod accounts;
pub mod client;
pub mod guest;
pub mod progress;
pub mod subtitles;
pub mod track_prefs;

pub use accounts::{AccountsStore, JellyfinAccount, env_accounts};
pub use client::{
    AccountSnap, AdjacentData, AuthDone, AuthEvent, BrowseEvent, DetailsData, HomeData,
    JellyfinService, ProbeDoneData, ReportEvent, ResolveEvent, SignInEvent,
};
pub use progress::{PlayerSnapshot, Reporter};
pub use track_prefs::{TrackChoice, TrackPrefsStore, choose_tracks};
