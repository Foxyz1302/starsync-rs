//! Render-target sizing: cap the software texture and keep even dimensions.

pub const MAX_RENDER_WIDTH: u32 = 1920;
pub const MAX_RENDER_HEIGHT: u32 = 1080;

pub fn fit_render_size(destination: (u32, u32), source: Option<(u32, u32)>) -> (u32, u32) {
    fit_render_size_capped(destination, source, true)
}

/// [`fit_render_size`] with the 1080p-class cap optional: uncapped
/// ("sharp video", Dart's screen-resolution rendering in
/// `ScreenResSetting`, player_settings.dart:246-268) renders at the
/// destination size, still never upscaling the source and still even
/// dimensions.
pub fn fit_render_size_capped(
    destination: (u32, u32),
    source: Option<(u32, u32)>,
    capped: bool,
) -> (u32, u32) {
    let (dest_w, dest_h) = destination;
    if dest_w == 0 || dest_h == 0 {
        return (0, 0);
    }
    let dest_w = dest_w as f32;
    let dest_h = dest_h as f32;
    let cap = if capped {
        (MAX_RENDER_WIDTH as f32 / dest_w)
            .min(MAX_RENDER_HEIGHT as f32 / dest_h)
            .min(1.0)
    } else {
        1.0
    };
    let mut width = dest_w * cap;
    let mut height = dest_h * cap;
    if let Some((source_w, source_h)) = source {
        if source_w > 0 && source_h > 0 {
            let source_cap = (source_w as f32 / width)
                .min(source_h as f32 / height)
                .min(1.0);
            width *= source_cap;
            height *= source_cap;
        }
    }
    let max_w = if capped { MAX_RENDER_WIDTH } else { u32::MAX };
    let max_h = if capped { MAX_RENDER_HEIGHT } else { u32::MAX };
    (
        even_dimension(width, max_w),
        even_dimension(height, max_h),
    )
}

fn even_dimension(value: f32, max: u32) -> u32 {
    let rounded = ((value / 2.0).round() as u32).saturating_mul(2);
    rounded.clamp(2, max.max(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_size_never_upscales_the_source_and_stays_even() {
        assert_eq!(fit_render_size((1280, 720), Some((640, 360))), (640, 360));
        assert_eq!(
            fit_render_size((3840, 2160), Some((3840, 2160))),
            (1920, 1080)
        );
        assert_eq!(fit_render_size((0, 720), None), (0, 0));
        let (w, h) = fit_render_size((1001, 701), None);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        // Uncapped renders at screen size (never past the source).
        assert_eq!(
            fit_render_size_capped((3840, 2160), Some((3840, 2160)), false),
            (3840, 2160)
        );
        assert_eq!(
            fit_render_size_capped((3840, 2160), Some((1280, 720)), false),
            (1280, 720)
        );
        assert_eq!(fit_render_size_capped((0, 720), None, false), (0, 0));
    }
}
