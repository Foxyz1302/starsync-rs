//! Shared hover and cursor feedback matching Flutter's Material defaults
//! and the app's custom MouseRegion/InkWell overrides.
//!
//! All hover styles are paint-only Rune primitives (`hover`, `hover_fill`,
//! `hover_border`, `hover_scale`, `hover_group`/`group_*`), so hover never
//! commits a view build.

use rune::{Color, El};

/// Flutter dark `ThemeData()` Material InkWell/button hover overlay:
/// `colorScheme.onSurface` at 8% (white ~0x14FFFFFF) on dark surfaces.
pub(crate) const HOVER: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 20.0 / 255.0 };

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

/// `AnimatedContainer` 120 ms hover fade (Minimal buttons, queue rows).
pub(crate) fn motion_120() -> rune::Curve {
    rune::Curve::tween(0.12, rune::Easing::EASE_OUT)
}

/// `AnimatedOpacity` 160 ms hover reveal (mini player overlay).
pub(crate) fn motion_160() -> rune::Curve {
    rune::Curve::tween(0.16, rune::Easing::EASE_OUT)
}

/// Dart `Color.lerp(a, b, t)` over Rune's colour channels.
pub(crate) fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    Color {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

/// Standard Material hover overlay on a pressable element.
pub(crate) fn hoverable(el: El) -> El {
    el.hover(HOVER)
}

/// Standard Material hover overlay with the app's 120 ms fade.
pub(crate) fn hoverable_120(el: El) -> El {
    el.hover(HOVER)
        .hover_motion(motion_120(), motion_120())
}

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
