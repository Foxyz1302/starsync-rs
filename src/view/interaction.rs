//! Shared hover, press and cursor feedback matching Flutter's Material
//! defaults and the app's custom MouseRegion/InkWell overrides.
//!
//! Generic Material state-layer colours, press curves and the
//! [`PressFeedback`] helper live in `leaf-ui`; the app-specific overlay
//! constants (menu, strip, cards, player buttons) stay here.
//!
//! All hover and press styles are paint-only Rune primitives (`hover`,
//! `hover_fill`, `press`, `press_fill`, `press_color`, `press_border`,
//! `press_brightness`, `hover_group`/`group_*`, `press_motion`), so neither
//! hover nor press ever commits a view build.

use rune::Color;

pub(crate) use leaf_ui::{
    HOVER, PRESS, PressFeedback, lerp_color, motion_120, motion_160, press_down, press_up,
};

/// `AppMenuStyle.hover` (0x14FFFFFF): menu rows, queue rows.
pub(crate) const MENU_HOVER: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 20.0 / 255.0 };

/// `AppMenuStyle.focus` (0x24FFFFFF): menu row press/highlight.
pub(crate) const MENU_FOCUS: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 36.0 / 255.0 };

/// `MinimalStyle.hover` (0x1FFFFFFF): Minimal player button hover fill.
pub(crate) const MIN_HOVER: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 31.0 / 255.0 };

/// Queue `_RoundIcon` hover fill (0x24FFFFFF).
pub(crate) const ROUND_ICON_HOVER: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 36.0 / 255.0 };

/// Jellyfin `MediaCard` hover overlay over the picture (0x22FFFFFF).
pub(crate) const CARD_HOVER: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 34.0 / 255.0 };

/// Party strip server-label InkWell hover (white 6%).
pub(crate) const STRIP_LABEL_HOVER: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 15.0 / 255.0 };

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_colours_match_flutter_argb() {
        let check = |c: Color, alpha: u8| {
            assert_eq!((c.r, c.g, c.b), (1.0, 1.0, 1.0));
            assert!((c.a - f32::from(alpha) / 255.0).abs() < 1e-6);
        };
        check(HOVER, 0x14);
        check(MENU_HOVER, 0x14);
        check(MENU_FOCUS, 0x24);
        check(MIN_HOVER, 0x1F);
        check(ROUND_ICON_HOVER, 0x24);
        check(CARD_HOVER, 0x22);
        check(STRIP_LABEL_HOVER, 0x0F);
        check(PRESS, 0x24);
    }

    #[test]
    fn press_curves_match_inkwell_feel() {
        assert_eq!(press_down(), rune::Curve::tween(0.12, rune::Easing::EASE_OUT));
        assert_eq!(press_up(), rune::Curve::tween(0.2, rune::Easing::EASE_OUT));
    }

    #[test]
    fn lerp_moves_channels_and_alpha() {
        let a = Color { r: 0.2, g: 0.4, b: 0.6, a: 1.0 };
        let out = lerp_color(a, Color::WHITE, 0.18);
        assert!((out.r - (0.2 + 0.8 * 0.18)).abs() < 1e-6);
        assert!((out.g - (0.4 + 0.6 * 0.18)).abs() < 1e-6);
        assert!((out.b - (0.6 + 0.4 * 0.18)).abs() < 1e-6);
        assert!((out.a - 1.0).abs() < 1e-6);
    }
}
