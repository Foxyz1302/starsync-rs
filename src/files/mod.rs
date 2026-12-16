//! The local-files pipeline: folder scanning (`scanner`), the
//! watch-history store (`store`) and thumbnails (`thumbnails`).
//! Placement: `state/files.rs` owns the model that drives this
//! (places, scans in flight, the grouped library cache);
//! `view/library.rs` builds the Files tab from it. Logic here never
//! builds `El`s.

pub mod scanner;
pub mod store;
pub mod thumbnails;

pub use scanner::{FolderScan, scan_folder_sync};
pub use store::WatchStore;
pub use thumbnails::{ThumbOutcome, ThumbResult, ThumbService};
