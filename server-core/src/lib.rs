// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/lib.rs
//! Pure-Rust Starsync core: protocol, sync rules, media/relay/Jellyfin/library logic.
#![forbid(unsafe_code)]
#![allow(clippy::all)]

pub mod clock_sync;
pub mod config;
pub mod constants;
pub mod cookies;
pub mod diag_share;
pub mod errors;
pub mod jellyfin;
pub mod library;
pub mod link_probe;
pub mod logging;
pub mod media_source;
pub mod presence;
#[path = "../../shared/captions.rs"]
pub mod captions;
pub mod protocol;
pub mod queue;
pub mod range;
pub mod relay;
pub mod relay_pieces;
pub mod sync_engine;
pub mod testing;
pub mod transport_v17;
pub mod updater;
pub mod watch_session;
pub mod whats_next;
pub mod yt_dlp;
