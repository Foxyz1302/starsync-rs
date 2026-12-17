//! Render-target sizing: cap the software texture and keep even dimensions.

pub const MAX_RENDER_WIDTH: u32 = 1920;
pub const MAX_RENDER_HEIGHT: u32 = 1080;

pub fn fit_render_size(destination: (u32, u32), source: Option<(u32, u32)>) -> (u32, u32) {
    fit_render_size_capped(destination, source, true)
}

/// [`fit_render_size`] with the 1080p-class cap optional: uncapped
/// ("sharp video", Dart's screen-resolution rendering in
/// `ScreenResSetting`, player_settings.dart:246-268) renders at the
/// destination size — mpv itself scales (upscaling a low-res source
/// there beats texture-scaling a source-sized export, and renders
/// subtitles at display resolution). Capped mode keeps the source
/// bound as well (never upscale) and the 1080p-class ceiling. Both
/// keep even dimensions.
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
    if capped {
        if let Some((source_w, source_h)) = source {
            if source_w > 0 && source_h > 0 {
                let source_cap = (source_w as f32 / width)
                    .min(source_h as f32 / height)
                    .min(1.0);
                width *= source_cap;
                height *= source_cap;
            }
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
        // Uncapped ("sharp video") renders at the destination size,
        // upscaling the source inside mpv (the measured blur fix:
        // a 480x248 source was exported at source size and texture-
        // stretched soft; sharp mode renders at display size).
        assert_eq!(
            fit_render_size_capped((3840, 2160), Some((3840, 2160)), false),
            (3840, 2160)
        );
        assert_eq!(
            fit_render_size_capped((3840, 2160), Some((1280, 720)), false),
            (3840, 2160),
            "sharp mode: destination size, source upscaled by mpv"
        );
        assert_eq!(
            fit_render_size_capped((1920, 1080), Some((480, 248)), false),
            (1920, 1080),
            "sharp mode: the owner's portrait-relay case"
        );
        // Capped keeps the source bound (never upscale; aspect
        // preserved by the limiting dimension).
        assert_eq!(
            fit_render_size_capped((1920, 1080), Some((480, 248)), true),
            (440, 248)
        );
        assert_eq!(fit_render_size_capped((0, 720), None, false), (0, 0));
    }
}
