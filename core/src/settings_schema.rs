//! The settings schema as pure data: enum choices, labels, ranges and
//! defaults, ported from Dart `apps/desktop/lib/src/state/settings.dart`
//! (+ `shaders/shader_presets.dart`, `controls/model/controls_prefs.dart`,
//! `session/notice_prefs.dart`, `shell/color_picker.dart`).
//!
//! Dart keeps the schema in its settings.dart (signals + Hive box);
//! here the values are split Rust-style: this module owns the closed
//! vocabularies and their bounds (no IO, no UI), the app-side store in
//! `src/state/settings.rs` owns persistence and live application. A
//! stored value that names none of these falls back to the Dart default
//! at load, exactly as Dart's `firstOrNull ?? default` reads do.

use crate::protocol::clean_member_color;

/// The Space hold to BRB (settings.dart `brbHoldRange`): (min, max, initial) ms.
pub const BRB_HOLD_RANGE: (i64, i64, i64) = (400, 800, 600);
/// The Space hold to continue without whoever is BRB
/// (`continueHoldRange`): (min, max, initial) ms.
pub const CONTINUE_HOLD_RANGE: (i64, i64, i64) = (1500, 3000, 2000);
/// Subtitle size range, mpv `sub-scale` (settings.dart).
pub const SUB_SCALE_MIN: f64 = 0.5;
pub const SUB_SCALE_MAX: f64 = 2.0;
pub const SUB_SCALE_DEFAULT: f64 = 1.0;
/// The video volume's ceiling (mpv `volume-max`); every start begins
/// at the stored value, 100 by default (settings.dart `playerVolume`).
pub const PLAYER_VOLUME_MAX: f64 = 150.0;
pub const PLAYER_VOLUME_DEFAULT: f64 = 100.0;

/// The swatches offered on your card (identity.dart `profileColors`);
/// the first is the default. Wire forms (`#rrggbb`).
pub const PROFILE_COLORS: [&str; 6] = [
    "#673ab7", // deepPurple
    "#3f51b5", // indigo
    "#009688", // teal
    "#e91e63", // pink
    "#ff9800", // orange
    "#607d8b", // blueGrey
];
pub const DEFAULT_PROFILE_COLOR: &str = PROFILE_COLORS[0];

/// `#rrggbb` (or `rrggbb`, `#rgb`) typed by someone as a colour; null
/// while it is not one (color_picker.dart `colorFromHex`).
pub fn color_from_hex(text: &str) -> Option<String> {
    let mut t = text.trim();
    if let Some(rest) = t.strip_prefix('#') {
        t = rest;
    }
    let expanded: String;
    let t = if t.len() == 3 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        expanded = t.bytes().flat_map(|b| [b, b]).map(char::from).collect();
        &expanded
    } else {
        t
    };
    if t.len() == 6 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        let wire = format!("#{}", t.to_ascii_lowercase());
        let cleaned = clean_member_color(&wire);
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    } else {
        None
    }
}

/// mpv's `hwdec` for Auto (settings.dart `autoHwdec`): 'auto-copy' on
/// Windows (media_kit/ANGLE cannot use plain auto's dxva2 interop),
/// 'auto' elsewhere.
pub fn auto_hwdec() -> &'static str {
    if cfg!(target_os = "windows") {
        "auto-copy"
    } else {
        "auto"
    }
}

/// How to pick the decoder (settings `HwdecMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HwdecMode {
    #[default]
    Auto,
    Off,
    Custom,
}

impl HwdecMode {
    /// Stored name (Dart `mode.name`).
    pub fn wire(self) -> &'static str {
        match self {
            HwdecMode::Auto => "auto",
            HwdecMode::Off => "off",
            HwdecMode::Custom => "custom",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "off" => HwdecMode::Off,
            "custom" => HwdecMode::Custom,
            _ => HwdecMode::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            HwdecMode::Auto => "Auto",
            HwdecMode::Off => "Off",
            HwdecMode::Custom => "Custom",
        }
    }

    /// The mpv `hwdec` value for this mode + custom text (settings.dart
    /// `hwdec`): autoHwdec, 'no', or the trimmed custom value
    /// (autoHwdec when custom is blank).
    pub fn value(self, custom: &str) -> String {
        match self {
            HwdecMode::Auto => auto_hwdec().to_owned(),
            HwdecMode::Off => "no".to_owned(),
            HwdecMode::Custom => {
                let trimmed = custom.trim();
                if trimmed.is_empty() {
                    auto_hwdec().to_owned()
                } else {
                    trimmed.to_owned()
                }
            }
        }
    }

    pub const ALL: [HwdecMode; 3] = [HwdecMode::Auto, HwdecMode::Off, HwdecMode::Custom];
}

/// How notifications show over the full player (`NotifyStyle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NotifyStyle {
    #[default]
    Toasts,
    Danmaku,
}

impl NotifyStyle {
    pub fn wire(self) -> &'static str {
        match self {
            NotifyStyle::Toasts => "toasts",
            NotifyStyle::Danmaku => "danmaku",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "danmaku" => NotifyStyle::Danmaku,
            _ => NotifyStyle::Toasts,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            NotifyStyle::Toasts => "Toasts",
            NotifyStyle::Danmaku => "Danmaku",
        }
    }

    pub const ALL: [NotifyStyle; 2] = [NotifyStyle::Toasts, NotifyStyle::Danmaku];
}

/// How the group waiting for someone's BRB shows over the paused
/// picture (`WaitDisplay`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WaitDisplay {
    #[default]
    Pill,
    Card,
    FadingCard,
}

impl WaitDisplay {
    pub fn wire(self) -> &'static str {
        match self {
            WaitDisplay::Pill => "pill",
            WaitDisplay::Card => "card",
            WaitDisplay::FadingCard => "fadingCard",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "card" => WaitDisplay::Card,
            "fadingCard" => WaitDisplay::FadingCard,
            _ => WaitDisplay::Pill,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WaitDisplay::Pill => "Pill",
            WaitDisplay::Card => "Centre card",
            WaitDisplay::FadingCard => "Card that fades with the controls",
        }
    }

    pub const ALL: [WaitDisplay; 3] = [WaitDisplay::Pill, WaitDisplay::Card, WaitDisplay::FadingCard];
}

/// How an avatar's standing badge shows (`BadgeStyle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BadgeStyle {
    #[default]
    Icons,
    Words,
}

impl BadgeStyle {
    pub fn wire(self) -> &'static str {
        match self {
            BadgeStyle::Icons => "icons",
            BadgeStyle::Words => "words",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "words" => BadgeStyle::Words,
            _ => BadgeStyle::Icons,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            BadgeStyle::Icons => "Icons",
            BadgeStyle::Words => "Words (BRB, AFK, Out)",
        }
    }

    pub const ALL: [BadgeStyle; 2] = [BadgeStyle::Icons, BadgeStyle::Words];
}

/// When chat messages pop up as toasts (`ChatPopups`, notice_prefs.dart).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatPopups {
    #[default]
    All,
    Paused,
    Off,
}

impl ChatPopups {
    pub fn wire(self) -> &'static str {
        match self {
            ChatPopups::All => "all",
            ChatPopups::Paused => "paused",
            ChatPopups::Off => "off",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "paused" => ChatPopups::Paused,
            "off" => ChatPopups::Off,
            _ => ChatPopups::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ChatPopups::All => "All",
            ChatPopups::Paused => "Only when paused",
            ChatPopups::Off => "Off",
        }
    }

    /// Whether a chat message pops up now ([playing]: the video plays).
    pub fn shows(self, playing: bool) -> bool {
        match self {
            ChatPopups::All => true,
            ChatPopups::Paused => !playing,
            ChatPopups::Off => false,
        }
    }

    pub const ALL: [ChatPopups; 3] = [ChatPopups::All, ChatPopups::Paused, ChatPopups::Off];
}

/// The controls' look (`ControlsSkin`, controls_prefs.dart). Dart's
/// default is Standard; the Rust port ships Minimal only (Standard is
/// a deferred design), so the app store defaults to Minimal — a
/// flagged deviation, see the slice report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ControlsSkin {
    #[default]
    Standard,
    Minimal,
}

impl ControlsSkin {
    pub fn wire(self) -> &'static str {
        match self {
            ControlsSkin::Standard => "standard",
            ControlsSkin::Minimal => "minimal",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "minimal" => ControlsSkin::Minimal,
            _ => ControlsSkin::Standard,
        }
    }

    /// A stored name; the old `mpvControls` flag (true: the uosc
    /// design, now Minimal) when there is none.
    pub fn from_stored(name: Option<&str>, legacy_mpv_controls: Option<bool>) -> Self {
        if let Some(name) = name {
            if name == "standard" {
                return ControlsSkin::Standard;
            }
            if name == "minimal" {
                return ControlsSkin::Minimal;
            }
        }
        if legacy_mpv_controls == Some(true) {
            ControlsSkin::Minimal
        } else {
            ControlsSkin::Standard
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ControlsSkin::Standard => "Standard",
            ControlsSkin::Minimal => "Minimal",
        }
    }

    pub const ALL: [ControlsSkin; 2] = [ControlsSkin::Standard, ControlsSkin::Minimal];
}

/// Bar and button size (`ControlsSize`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ControlsSize {
    #[default]
    Normal,
    Large,
}

impl ControlsSize {
    pub fn wire(self) -> &'static str {
        match self {
            ControlsSize::Normal => "normal",
            ControlsSize::Large => "large",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "large" => ControlsSize::Large,
            _ => ControlsSize::Normal,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ControlsSize::Normal => "Normal",
            ControlsSize::Large => "Large",
        }
    }

    /// Dart's scale (Large: a quarter bigger).
    pub fn scale(self) -> f32 {
        match self {
            ControlsSize::Normal => 1.0,
            ControlsSize::Large => 1.25,
        }
    }

    pub const ALL: [ControlsSize; 2] = [ControlsSize::Normal, ControlsSize::Large];
}

/// Bar buttons the user may hide; hidden ones are in the top bar's ⋯
/// (`OptionalControl`, controls_prefs.dart).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionalControl {
    Chapters,
    Subtitles,
    Audio,
    Chat,
}

impl OptionalControl {
    pub fn wire(self) -> &'static str {
        match self {
            OptionalControl::Chapters => "chapters",
            OptionalControl::Subtitles => "subtitles",
            OptionalControl::Audio => "audio",
            OptionalControl::Chat => "chat",
        }
    }

    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "chapters" => Some(OptionalControl::Chapters),
            "subtitles" => Some(OptionalControl::Subtitles),
            "audio" => Some(OptionalControl::Audio),
            "chat" => Some(OptionalControl::Chat),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            OptionalControl::Chapters => "Chapter buttons",
            OptionalControl::Subtitles => "Subtitles",
            OptionalControl::Audio => "Audio",
            OptionalControl::Chat => "Chat",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            OptionalControl::Chapters => "Previous / next chapter (PgDn / PgUp)",
            OptionalControl::Subtitles => "The subtitle track list",
            OptionalControl::Audio => "The audio track list",
            OptionalControl::Chat => "Chat & activity (Tab)",
        }
    }

    pub const ALL: [OptionalControl; 4] = [
        OptionalControl::Chapters,
        OptionalControl::Subtitles,
        OptionalControl::Audio,
        OptionalControl::Chat,
    ];
}

/// Anime4K release the shipped files come from (shader_presets.dart).
pub const ANIME4K_VERSION: &str = "4.0.1";

/// The upscaling shader choice (`ShaderPreset`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShaderPreset {
    #[default]
    Off,
    A,
    B,
    C,
    Aa,
    Bb,
    Ca,
    Custom,
}

impl ShaderPreset {
    pub fn wire(self) -> &'static str {
        match self {
            ShaderPreset::Off => "off",
            ShaderPreset::A => "a",
            ShaderPreset::B => "b",
            ShaderPreset::C => "c",
            ShaderPreset::Aa => "aa",
            ShaderPreset::Bb => "bb",
            ShaderPreset::Ca => "ca",
            ShaderPreset::Custom => "custom",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "a" => ShaderPreset::A,
            "b" => ShaderPreset::B,
            "c" => ShaderPreset::C,
            "aa" => ShaderPreset::Aa,
            "bb" => ShaderPreset::Bb,
            "ca" => ShaderPreset::Ca,
            "custom" => ShaderPreset::Custom,
            _ => ShaderPreset::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ShaderPreset::Off => "Off",
            ShaderPreset::A => "Mode A",
            ShaderPreset::B => "Mode B",
            ShaderPreset::C => "Mode C",
            ShaderPreset::Aa => "Mode A+A",
            ShaderPreset::Bb => "Mode B+B",
            ShaderPreset::Ca => "Mode C+A",
            ShaderPreset::Custom => "Custom shaders",
        }
    }

    /// The six Anime4K modes, in Ctrl+1..Ctrl+6 order.
    pub const MODES: [ShaderPreset; 6] = [
        ShaderPreset::A,
        ShaderPreset::B,
        ShaderPreset::C,
        ShaderPreset::Aa,
        ShaderPreset::Bb,
        ShaderPreset::Ca,
    ];

    pub fn is_anime4k(self) -> bool {
        ShaderPreset::MODES.contains(&self)
    }

    pub const ALL: [ShaderPreset; 8] = [
        ShaderPreset::Off,
        ShaderPreset::A,
        ShaderPreset::B,
        ShaderPreset::C,
        ShaderPreset::Aa,
        ShaderPreset::Bb,
        ShaderPreset::Ca,
        ShaderPreset::Custom,
    ];
}

/// HQ (high-end GPU set) or Fast (index low-end set) under an Anime4K mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShaderQuality {
    #[default]
    Hq,
    Fast,
}

impl ShaderQuality {
    pub fn wire(self) -> &'static str {
        match self {
            ShaderQuality::Hq => "hq",
            ShaderQuality::Fast => "fast",
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "fast" => ShaderQuality::Fast,
            _ => ShaderQuality::Hq,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ShaderQuality::Hq => "HQ",
            ShaderQuality::Fast => "Fast",
        }
    }

    pub const ALL: [ShaderQuality; 2] = [ShaderQuality::Hq, ShaderQuality::Fast];
}

/// "Mode A (HQ)", "Off", "Custom shaders" (shader_presets.dart `shaderLabel`).
pub fn shader_label(preset: ShaderPreset, quality: ShaderQuality) -> String {
    if preset.is_anime4k() {
        format!("{} ({})", preset.label(), quality.label())
    } else {
        preset.label().to_owned()
    }
}

const CLAMP: &str = "Anime4K_Clamp_Highlights.glsl";
const DOWN: [&str; 2] = ["Anime4K_AutoDownscalePre_x2.glsl", "Anime4K_AutoDownscalePre_x4.glsl"];

/// Anime4K file names of [preset] in mpv order; empty for off/custom
/// (shader_presets.dart `anime4kFiles`, file for file).
pub fn anime4k_files(preset: ShaderPreset, quality: ShaderQuality) -> Vec<&'static str> {
    let hq = quality == ShaderQuality::Hq;
    // Big/small network sizes: HQ uses VL then M, Fast uses M then S.
    let big = if hq { "VL" } else { "M" };
    let small = if hq { "M" } else { "S" };
    // The names are a closed set (14 files); leak-free via match tables.
    fn restore(size: &str) -> &'static str {
        match size {
            "VL" => "Anime4K_Restore_CNN_VL.glsl",
            "M" => "Anime4K_Restore_CNN_M.glsl",
            _ => "Anime4K_Restore_CNN_S.glsl",
        }
    }
    fn soft(size: &str) -> &'static str {
        match size {
            "VL" => "Anime4K_Restore_CNN_Soft_VL.glsl",
            "M" => "Anime4K_Restore_CNN_Soft_M.glsl",
            _ => "Anime4K_Restore_CNN_Soft_S.glsl",
        }
    }
    fn up(size: &str) -> &'static str {
        match size {
            "VL" => "Anime4K_Upscale_CNN_x2_VL.glsl",
            "M" => "Anime4K_Upscale_CNN_x2_M.glsl",
            _ => "Anime4K_Upscale_CNN_x2_S.glsl",
        }
    }
    fn denoise(size: &str) -> &'static str {
        match size {
            "VL" => "Anime4K_Upscale_Denoise_CNN_x2_VL.glsl",
            _ => "Anime4K_Upscale_Denoise_CNN_x2_M.glsl",
        }
    }
    match preset {
        ShaderPreset::Off | ShaderPreset::Custom => Vec::new(),
        ShaderPreset::A => vec![CLAMP, restore(big), up(big), DOWN[0], DOWN[1], up(small)],
        ShaderPreset::B => vec![CLAMP, soft(big), up(big), DOWN[0], DOWN[1], up(small)],
        ShaderPreset::C => vec![CLAMP, denoise(big), DOWN[0], DOWN[1], up(small)],
        ShaderPreset::Aa => vec![CLAMP, restore(big), up(big), restore(small), DOWN[0], DOWN[1], up(small)],
        ShaderPreset::Bb => vec![CLAMP, soft(big), up(big), DOWN[0], DOWN[1], soft(small), up(small)],
        ShaderPreset::Ca => vec![CLAMP, denoise(big), DOWN[0], DOWN[1], restore(small), up(small)],
    }
}

/// Every file some preset needs: exactly what the vendored
/// `assets/shaders/anime4k` directory holds (sorted).
pub fn anime4k_all_files() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for p in ShaderPreset::MODES {
        for q in ShaderQuality::ALL {
            for f in anime4k_files(p, q) {
                if !out.contains(&f) {
                    out.push(f);
                }
            }
        }
    }
    out.sort_unstable();
    out
}

/// mpv's path-list separator: ';' on Windows, ':' elsewhere.
pub fn shader_list_separator() -> char {
    if cfg!(target_os = "windows") {
        ';'
    } else {
        ':'
    }
}

/// The `glsl-shaders` value for [paths] (shader_presets.dart `joinShaderPaths`).
pub fn join_shader_paths(paths: &[String]) -> String {
    paths.join(&shader_list_separator().to_string())
}

/// Whether mpv's read-back of `glsl-shaders` is the list [paths]
/// (recent mpv joins with ':'/';', older with ',').
pub fn shader_list_matches(paths: &[String], got: Option<&str>) -> bool {
    match got {
        None => false,
        Some(got) => [',', ';', ':'].iter().any(|sep| paths.join(&sep.to_string()) == got),
    }
}

/// mpv `sub-pos` (100 = where the file puts them) that lifts bottom
/// subtitles clear of what covers the bottom of the view (video_view.dart
/// `subtitleLiftPos`): only as far as the letterbox under the picture
/// does not already make room. [controls]: covered height in logical
/// px (0: nothing); the Dart callers add an 8 px gap.
pub fn subtitle_lift_pos(
    view_w: f64,
    view_h: f64,
    video_w: f64,
    video_h: f64,
    controls: f64,
    gap: f64,
) -> f64 {
    if view_h <= 0.0 || view_w <= 0.0 {
        return 100.0;
    }
    let mut pic_h = view_h;
    if video_w > 0.0 && video_h > 0.0 {
        pic_h = view_h.min(view_w * video_h / video_w);
    }
    let bar = (view_h - pic_h) / 2.0;
    let shift = (controls + gap - bar).max(0.0);
    (100.0 - shift / pic_h * 100.0).clamp(50.0, 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hwdec_values_mirror_dart() {
        assert_eq!(HwdecMode::Auto.value(""), auto_hwdec());
        assert_eq!(HwdecMode::Off.value("ignored"), "no");
        assert_eq!(HwdecMode::Custom.value(""), auto_hwdec());
        assert_eq!(HwdecMode::Custom.value(" vaapi "), "vaapi");
        assert_eq!(HwdecMode::from_wire("bogus"), HwdecMode::Auto);
    }

    #[test]
    fn enum_wires_round_trip_and_defaults() {
        for mode in HwdecMode::ALL {
            assert_eq!(HwdecMode::from_wire(mode.wire()), mode);
        }
        for style in NotifyStyle::ALL {
            assert_eq!(NotifyStyle::from_wire(style.wire()), style);
        }
        for d in WaitDisplay::ALL {
            assert_eq!(WaitDisplay::from_wire(d.wire()), d);
        }
        for b in BadgeStyle::ALL {
            assert_eq!(BadgeStyle::from_wire(b.wire()), b);
        }
        for c in ChatPopups::ALL {
            assert_eq!(ChatPopups::from_wire(c.wire()), c);
        }
        for s in ShaderPreset::ALL {
            assert_eq!(ShaderPreset::from_wire(s.wire()), s);
        }
        for q in ShaderQuality::ALL {
            assert_eq!(ShaderQuality::from_wire(q.wire()), q);
        }
        // Unknown stored names take the Dart defaults.
        assert_eq!(NotifyStyle::from_wire(""), NotifyStyle::Toasts);
        assert_eq!(WaitDisplay::from_wire("x"), WaitDisplay::Pill);
        assert_eq!(BadgeStyle::from_wire("x"), BadgeStyle::Icons);
        assert_eq!(ChatPopups::from_wire("x"), ChatPopups::All);
        assert_eq!(ShaderPreset::from_wire("x"), ShaderPreset::Off);
        assert_eq!(ShaderQuality::from_wire("x"), ShaderQuality::Hq);
        assert_eq!(ControlsSkin::from_stored(None, Some(true)), ControlsSkin::Minimal);
        assert_eq!(ControlsSkin::from_stored(None, None), ControlsSkin::Standard);
        assert_eq!(ControlsSkin::from_stored(Some("minimal"), None), ControlsSkin::Minimal);
    }

    #[test]
    fn chat_popups_shows_rules() {
        assert!(ChatPopups::All.shows(true));
        assert!(ChatPopups::All.shows(false));
        assert!(!ChatPopups::Paused.shows(true));
        assert!(ChatPopups::Paused.shows(false));
        assert!(!ChatPopups::Off.shows(false));
    }

    #[test]
    fn anime4k_file_lists_match_dart_templates() {
        // Mode A HQ (shader_presets.dart:59).
        assert_eq!(
            anime4k_files(ShaderPreset::A, ShaderQuality::Hq),
            vec![
                "Anime4K_Clamp_Highlights.glsl",
                "Anime4K_Restore_CNN_VL.glsl",
                "Anime4K_Upscale_CNN_x2_VL.glsl",
                "Anime4K_AutoDownscalePre_x2.glsl",
                "Anime4K_AutoDownscalePre_x4.glsl",
                "Anime4K_Upscale_CNN_x2_M.glsl",
            ]
        );
        // Mode C Fast: denoise M, downscale, upscale S.
        assert_eq!(
            anime4k_files(ShaderPreset::C, ShaderQuality::Fast),
            vec![
                "Anime4K_Clamp_Highlights.glsl",
                "Anime4K_Upscale_Denoise_CNN_x2_M.glsl",
                "Anime4K_AutoDownscalePre_x2.glsl",
                "Anime4K_AutoDownscalePre_x4.glsl",
                "Anime4K_Upscale_CNN_x2_S.glsl",
            ]
        );
        assert!(anime4k_files(ShaderPreset::Off, ShaderQuality::Hq).is_empty());
        assert!(anime4k_files(ShaderPreset::Custom, ShaderQuality::Hq).is_empty());
        // The vendored set: exactly the 14 files in assets/shaders/anime4k.
        assert_eq!(anime4k_all_files().len(), 14);
        assert_eq!(shader_label(ShaderPreset::A, ShaderQuality::Hq), "Mode A (HQ)");
        assert_eq!(shader_label(ShaderPreset::Off, ShaderQuality::Hq), "Off");
    }

    #[test]
    fn shader_join_and_match() {
        let paths = vec!["/a/b.glsl".to_owned(), "/c.glsl".to_owned()];
        let joined = join_shader_paths(&paths);
        assert!(shader_list_matches(&paths, Some(&joined)));
        assert!(shader_list_matches(&paths, Some("/a/b.glsl,/c.glsl")));
        assert!(!shader_list_matches(&paths, Some("/a/b.glsl")));
        assert!(!shader_list_matches(&paths, None));
    }

    #[test]
    fn color_from_hex_rules() {
        assert_eq!(color_from_hex("#673AB7").as_deref(), Some("#673ab7"));
        assert_eq!(color_from_hex("673ab7").as_deref(), Some("#673ab7"));
        assert_eq!(color_from_hex("#abc").as_deref(), Some("#aabbcc"));
        assert_eq!(color_from_hex(" #FFF ").as_deref(), Some("#ffffff"));
        assert_eq!(color_from_hex("#12"), None);
        assert_eq!(color_from_hex("#gggggg"), None);
        assert_eq!(color_from_hex(""), None);
        assert_eq!(color_from_hex("#1234567"), None);
    }

    #[test]
    fn subtitle_lift_matches_dart_formula() {
        // No letterbox, 90 px of controls + 8 gap over a 720 picture.
        let pos = subtitle_lift_pos(1280.0, 720.0, 1280.0, 720.0, 90.0, 8.0);
        assert!((pos - (100.0 - 98.0 / 720.0 * 100.0)).abs() < 1e-9);
        // Letterbox already covers it.
        assert_eq!(subtitle_lift_pos(1280.0, 720.0, 1280.0, 360.0, 90.0, 8.0), 100.0);
        // Nothing covering (and no gap): 100; the gap alone still lifts.
        assert_eq!(subtitle_lift_pos(1280.0, 720.0, 640.0, 360.0, 0.0, 0.0), 100.0);
        let gapped = subtitle_lift_pos(1280.0, 720.0, 640.0, 360.0, 0.0, 8.0);
        assert!((gapped - (100.0 - 8.0 / 720.0 * 100.0)).abs() < 1e-9);
        // Clamped at 50.
        assert_eq!(subtitle_lift_pos(800.0, 600.0, 800.0, 600.0, 5000.0, 8.0), 50.0);
        assert_eq!(subtitle_lift_pos(0.0, 0.0, 0.0, 0.0, 90.0, 8.0), 100.0);
    }

    #[test]
    fn ranges_match_dart() {
        assert_eq!(BRB_HOLD_RANGE, (400, 800, 600));
        assert_eq!(CONTINUE_HOLD_RANGE, (1500, 3000, 2000));
        assert_eq!(DEFAULT_PROFILE_COLOR, "#673ab7");
    }
}
