//! One-session libmpv player: exported DMA-BUF frames from mpv's hidden
//! GL render thread into a Rune `NativeSurface` (GPU-resident, no CPU
//! pixel copies). Adapted from the feat/player-spike software session's
//! transport/UI shape; the frame transport here is `ExportedFrame` ->
//! `DmabufBuffer` -> `push_dmabuf` instead of RGBA `Pixels`.

mod session;
mod size;

pub use session::Session;
pub use size::fit_render_size;

/// Streams (http/https) get the demuxer cache; local files do not.
pub fn is_stream_source(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}
