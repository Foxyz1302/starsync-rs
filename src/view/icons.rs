//! Lucide icon glyphs (private-use codepoints in the bundled subset
//! font `src/assets/lucide.ttf`, registered via `AppSpec::fonts` —
//! the runebooru pattern; subset of lucide-static 0.469.0, ISC,
//! see `src/assets/LUCIDE-LICENSE.txt`).

use rune::{Color, El, Family, TextStyle, text};

pub(crate) mod glyphs {
    pub const LOCK: &str = "\u{e10e}";
    pub const HISTORY: &str = "\u{e1f4}";
    pub const LOG_IN: &str = "\u{e110}";
    pub const CLOSE: &str = "\u{e1b1}";
    pub const LINK: &str = "\u{e107}";
    pub const MESSAGE: &str = "\u{e119}";
    pub const SEARCH: &str = "\u{e154}";
    pub const CHECK: &str = "\u{e070}";
    pub const PLAY: &str = "\u{e13f}";
    pub const PAUSE: &str = "\u{e131}";
    pub const USER_PLUS: &str = "\u{e1a1}";
    pub const SETTINGS: &str = "\u{e157}";
    pub const FOLDER: &str = "\u{e0dc}";
    pub const REFRESH: &str = "\u{e147}";
    pub const CHEVRON_DOWN: &str = "\u{e071}";
    pub const CHEVRON_LEFT: &str = "\u{e072}";
    pub const CHEVRON_RIGHT: &str = "\u{e073}";
    pub const CLOCK: &str = "\u{e08b}";
    pub const EYE_OFF: &str = "\u{e0bf}";
    pub const COFFEE: &str = "\u{e09a}";
    pub const CROWN: &str = "\u{e1d5}";
    pub const VOLUME_ON: &str = "\u{e1aa}";
    pub const VOLUME_OFF: &str = "\u{e1ab}";
    pub const MAXIMIZE: &str = "\u{e115}";
    pub const MINIMIZE: &str = "\u{e11d}";
    pub const CAPTIONS: &str = "\u{e3a7}";
    pub const SKIP_FORWARD: &str = "\u{e163}";
    pub const SKIP_BACK: &str = "\u{e162}";
    pub const FILM: &str = "\u{e0d4}";
    pub const CLAPPERBOARD: &str = "\u{e29a}";
    pub const EYE: &str = "\u{e0be}";
    pub const MOON: &str = "\u{e121}";
    pub const HARD_DRIVE: &str = "\u{e0f0}";
    pub const GLOBE: &str = "\u{e0eb}";
    pub const SERVER: &str = "\u{e156}";
    pub const COPY: &str = "\u{e0a2}";
    pub const EXTERNAL_LINK: &str = "\u{e0bd}";
    pub const PLUS: &str = "\u{e140}";
    pub const HOUSE: &str = "\u{e0f8}";
    pub const ARROW_RIGHT: &str = "\u{e04d}";
    pub const LIST_VIDEO: &str = "\u{e2e1}";
    pub const MONITOR_PLAY: &str = "\u{e489}";
    pub const LOADER: &str = "\u{e10d}";
    pub const ALERT: &str = "\u{e07b}";
    pub const INFO: &str = "\u{e0fe}";
    pub const IMAGE: &str = "\u{e0f9}";
    pub const FILE_VIDEO: &str = "\u{e32b}";
    pub const TRASH: &str = "\u{e18d}";
    pub const PENCIL: &str = "\u{e1f8}";
    pub const AUDIO: &str = "\u{e55e}";
    pub const LANGUAGES: &str = "\u{e103}";
    pub const LIBRARY: &str = "\u{e105}";
    pub const BOOK_OPEN: &str = "\u{e063}";
    pub const VIDEO: &str = "\u{e1a4}";
    pub const USERS: &str = "\u{e1a3}";
    pub const USER: &str = "\u{e19e}";
    pub const LIST: &str = "\u{e10b}";
    // Added 2026-12-17 (Jellyfin completeness: library chips, browse
    // toolbar, activity-feed styles) via src/assets/subset-lucide.py
    // — see src/assets/README.md. Codepoints are lucide-static
    // 0.469.0's own.
    pub const LOG_OUT: &str = "\u{e111}";
    /// Lucide `hand` (Dart feed `back` uses Material waving_hand).
    pub const HAND: &str = "\u{e1d6}";
    pub const FAST_FORWARD: &str = "\u{e0c1}";
    /// Lucide `arrow-right-left` (Dart feed `swap`).
    pub const SWAP_HORIZ: &str = "\u{e41b}";
    pub const CLOUD_OFF: &str = "\u{e091}";
    /// Lucide `redo-2` (Dart feed `queue-skip`).
    pub const REDO: &str = "\u{e29f}";
    /// Lucide `circle-x` (Dart feed `advance-cancel`).
    pub const CANCEL: &str = "\u{e088}";
    /// Lucide `circle-stop` (Dart server feed `finished`).
    pub const STOP_CIRCLE: &str = "\u{e087}";
    pub const TV: &str = "\u{e194}";
    pub const ARROW_DOWN: &str = "\u{e046}";
    pub const ARROW_UP: &str = "\u{e04e}";
    pub const ARROW_LEFT: &str = "\u{e04c}";
    pub const SHUFFLE: &str = "\u{e161}";
    /// Lucide `arrow-up-down` (the browse page's sort button).
    pub const SORT: &str = "\u{e380}";
    pub const LIST_PLUS: &str = "\u{e23e}";
    pub const LIST_MINUS: &str = "\u{e23d}";
    pub const CIRCLE_MINUS: &str = "\u{e083}";
    pub const SEND: &str = "\u{e155}";
}

/// One Lucide glyph as a text element in the bundled icon font.
pub(crate) fn icon_text(glyph: &str, size: f32, color: Color) -> El {
    text(glyph.to_owned())
        .font(TextStyle::new(size, 400.0).family(Family::Named("lucide")))
        .color(color)
        .a11y_hidden()
}
