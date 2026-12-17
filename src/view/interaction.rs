//! Shared hover, press and cursor feedback matching Flutter's Material
//! defaults and the app's custom MouseRegion/InkWell overrides.
//!
//! All hover and press styles are paint-only Rune primitives (`hover`,
//! `hover_fill`, `press`, `press_fill`, `press_color`, `press_border`,
//! `press_brightness`, `hover_group`/`group_*`, `press_motion`), so neither
//! hover nor press ever commits a view build.

use rune::Color;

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

/// Flutter Material InkWell/button pressed highlight on dark surfaces:
/// `AppMenuStyle.focus` (0x24FFFFFF, 14%) — the app's InkWell
/// `highlightColor`; composited over the 8% hover wash it reads ~21% like
/// Material's dark `highlightColor` (0x40CCCCCC effective). M3 state layers
/// use 10–12%; this keeps the app's own highlight constant.
pub(crate) const PRESS: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 36.0 / 255.0 };

/// Pressed highlight fade-in: 120 ms ease-out, matching the app's hover
/// fades while staying snappier than Flutter's 200 ms InkHighlight ramp.
pub(crate) fn press_down() -> rune::Curve {
    rune::Curve::tween(0.12, rune::Easing::EASE_OUT)
}

/// Pressed highlight release: 200 ms ease-out (`InkHighlight`'s
/// `_kDefaultHighlightFadeDuration` reverse, eased like the app's hovers).
pub(crate) fn press_up() -> rune::Curve {
    rune::Curve::tween(0.2, rune::Easing::EASE_OUT)
}

/// InkWell-style press feedback for a pressable element: the Material
/// pressed overlay plus the down/up curves. Rune handles press purely as
/// paint tracks (no view commits), skips disabled/inert elements, and under
/// Reduce Motion turns press scale/offset off and reduces these curves.
pub(crate) trait PressFeedback: Sized {
    fn pressable(self) -> Self;
}

impl PressFeedback for rune::El {
    fn pressable(self) -> Self {
        self.press(PRESS).press_motion(press_down(), press_up())
    }
}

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
