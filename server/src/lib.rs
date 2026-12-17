// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/lib.rs
//! Starsync HTTP + WebSocket server.
#![forbid(unsafe_code)]
#![allow(clippy::all)]

pub mod assets;
pub mod diagnostics;
pub mod handlers;
pub mod hub;
pub mod jellyfin_relay;
pub mod media_endpoint;
pub mod piece_buffer;
pub mod queue_ops;
pub mod relay_buffer;
pub mod relay_fetch;
pub mod relay_routes;
pub mod relay_stats;
pub mod serve;
pub mod session;
pub mod session_log;
pub mod shared_source;
pub mod state;
pub mod sync_server;
