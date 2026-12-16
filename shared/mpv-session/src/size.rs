//! Render-target sizing: cap the software texture and keep even dimensions.

pub const MAX_RENDER_WIDTH: u32 = 1920;
pub const MAX_RENDER_HEIGHT: u32 = 1080;

pub fn fit_render_size(destination: (u32, u32), source: Option<(u32, u32)>) -> (u32, u32) {
    let (dest_w, dest_h) = destination;
    if dest_w == 0 || dest_h == 0 {
        return (0, 0);
    }
    let dest_w = dest_w as f32;
    let dest_h = dest_h as f32;
    let cap = (MAX_RENDER_WIDTH as f32 / dest_w)
        .min(MAX_RENDER_HEIGHT as f32 / dest_h)
        .min(1.0);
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
    (
        even_dimension(width, MAX_RENDER_WIDTH),
        even_dimension(height, MAX_RENDER_HEIGHT),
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
    }
}
