//! Debug Image Lab (`--scene image-lab`): side-by-side comparison of
//! the Rune picture decode/sampling methods the library and room
//! artwork use. Synthetic detailed charts only, generated locally on
//! the first build; never part of normal navigation.

use rune::{Image, ImageCache, SurfaceFit};

use crate::state::art::decode_art_backdrop;
use crate::state::library::{
    IMAGE_WIDTH_STEPS, ImageBox, POSTER_CARD_BOX, THUMB_CARD_BOX, image_width_step,
    load_image_scaled,
};

/// Tallest StartCard backdrop comparison panel (logical points); its
/// width follows the window width up to the owner's ~1410px window so
/// it fits any window/DPI and still exercises the >1280 cap.
pub(crate) const LAB_BACKDROP_MAX_W: f32 = 1410.0;
pub(crate) const LAB_BACKDROP_H: f32 = 420.0;

pub(crate) struct LabVariant {
    pub key: String,
    pub label: String,
    pub note: String,
    pub image: Image,
    pub nearest: bool,
}

pub(crate) struct LabRow {
    pub key: String,
    pub title: String,
    pub detail: String,
    pub box_size: [f32; 2],
    pub variants: Vec<LabVariant>,
    /// Full-width backdrop row (stacked 1410-wide panels).
    pub full_width: bool,
}

#[derive(Default)]
pub(crate) struct ImageLab {
    built_scale: Option<f32>,
    built_backdrop_w: Option<f32>,
    observed_w: f32,
    pub rows: Vec<LabRow>,
    pub error: Option<String>,
    pub built: bool,
    ready_count: usize,
}

impl ImageLab {
    /// Window width observed by the lab root layout (logical points).
    pub(crate) fn observe_width(&mut self, width: f32) {
        if width.is_finite() && width > 0.0 {
            self.observed_w = width;
        }
    }

    fn backdrop_width(&self) -> f32 {
        let w = if self.observed_w > 0.0 {
            self.observed_w
        } else {
            LAB_BACKDROP_MAX_W
        };
        w.clamp(640.0, LAB_BACKDROP_MAX_W)
    }

    /// Build the comparison images once per device scale / backdrop
    /// width; returns true when a build happened (so the view refreshes).
    pub(crate) fn ensure_built(&mut self, cache: &ImageCache, scale: f32) -> bool {
        let scale = scale.max(0.01);
        let backdrop_w = self.backdrop_width();
        if self.built
            && self.built_scale == Some(scale)
            && self
                .built_backdrop_w
                .is_some_and(|w| (w - backdrop_w).abs() < 1.0)
        {
            return false;
        }
        self.built = true;
        self.built_scale = Some(scale);
        self.built_backdrop_w = Some(backdrop_w);
        self.rows.clear();
        self.error = None;
        self.ready_count = 0;
        match build_rows(cache, scale, backdrop_w) {
            Ok(rows) => self.rows = rows,
            Err(error) => self.error = Some(error),
        }
        true
    }
}

/// Previous decode path (before exact-box resizing): square longest
/// side = URL width step × 1.5 at scale 1.
fn old_load_scaled(cache: &ImageCache, bytes: &[u8], box_: ImageBox, scale: f32) -> Image {
    let step = image_width_step(box_.width * scale.max(0.01)) as f32;
    cache.load_scaled(bytes.to_vec(), step * 1.5, 1.0)
}

fn encode_png(img: &image::RgbImage) -> Vec<u8> {
    use image::ImageEncoder as _;
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgb8)
        .expect("lab png encodes");
    out
}

fn encode_jpeg(img: &image::RgbImage, quality: u8) -> Vec<u8> {
    use image::ImageEncoder as _;
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(img)
        .expect("lab jpeg encodes");
    out
}

fn resize_rgb(img: &image::RgbImage, w: u32, h: u32) -> image::RgbImage {
    image::imageops::resize(img, w, h, image::imageops::FilterType::Triangle)
}

/// Deterministic detailed test chart: gradients, fine checker patches
/// at 1/2/3/5px periods, radial spokes + rings, 1-2px diagonal lines,
/// tiny text-like bars and a deterministic noise patch.
fn detail_chart(w: u32, h: u32) -> image::RgbImage {
    let wf = w as f32;
    let hf = h as f32;
    image::RgbImage::from_fn(w, h, |x, y| {
        let xf = x as f32;
        let yf = y as f32;
        let mut r = (xf / wf * 205.0) as i32;
        let mut g = (yf / hf * 185.0) as i32 + 25;
        let mut b = 60 + (((x / 8 + y / 8) % 32) as i32) * 4;
        // Spokes + rings disc.
        let cx = 0.76 * wf;
        let cy = 0.30 * hf;
        let dx = xf - cx;
        let dy = yf - cy;
        let dist = (dx * dx + dy * dy).sqrt();
        let rad = wf.min(hf) * 0.24;
        if dist < rad {
            let angle = dy.atan2(dx);
            let spokes = (angle * 36.0 / std::f32::consts::PI).sin() > 0.0;
            let rings = (dist * 0.20).sin() > 0.0;
            let on = spokes ^ rings;
            let v = if on { 252 } else { 16 };
            r = v;
            g = v;
            b = if on { 226 } else { 28 };
        }
        // Checker patches in four period bands.
        if yf > 0.62 * hf
            && yf < 0.92 * hf
            && xf > 0.05 * wf
            && xf < 0.58 * wf
        {
            let cell = ((xf - 0.05 * wf) / (0.53 * wf) * 4.0).floor() as usize;
            let period = [1.0f32, 2.0, 3.0, 5.0][cell.min(3)];
            let px = ((xf / period).floor() as i32 + (yf / period).floor() as i32) & 1;
            let v = if px == 0 { 250 } else { 8 };
            r = v;
            g = v;
            b = v;
        }
        // Thin diagonal lines.
        if ((x as i32) * 3 + (y as i32) * 5).rem_euclid(53) < 2 {
            r = 255;
            g = 228;
            b = 86;
        }
        // Text-like tiny bars in the top band.
        if yf > 0.05 * hf && yf < 0.14 * hf && xf > 0.04 * wf && xf < 0.62 * wf {
            let col = ((xf - 0.04 * wf) / 5.0).floor() as i32;
            let bar = ((col * 7 + (col / 3) * 11) % 13) < 8;
            if bar {
                r = 246;
                g = 246;
                b = 246;
            }
        }
        // Deterministic noise patch.
        if yf > 0.72 * hf && xf > 0.72 * wf {
            let n = x.wrapping_mul(2654435761) ^ y.wrapping_mul(2246822519);
            r = (n & 255) as i32;
            g = ((n >> 8) & 255) as i32;
            b = ((n >> 16) & 255) as i32;
        }
        image::Rgb([
            r.clamp(0, 255) as u8,
            g.clamp(0, 255) as u8,
            b.clamp(0, 255) as u8,
        ])
    })
}

fn variant(
    key: &str,
    label: &str,
    note: &str,
    image: Image,
    nearest: bool,
) -> LabVariant {
    LabVariant {
        key: key.to_owned(),
        label: label.to_owned(),
        note: note.to_owned(),
        image,
        nearest,
    }
}

fn next_step(step: i64) -> i64 {
    IMAGE_WIDTH_STEPS
        .iter()
        .copied()
        .find(|&s| s > step)
        .unwrap_or(step)
}

fn build_rows(cache: &ImageCache, scale: f32, backdrop_w: f32) -> Result<Vec<LabRow>, String> {
    let base = detail_chart(1600, 900);
    let banner_chart = detail_chart(2560, 1440);

    // Simulated Jellyfin sources at the active scale's URL width steps.
    let poster_step_i = image_width_step(POSTER_CARD_BOX.width * scale);
    let poster_step = poster_step_i as u32;
    let poster_dims = (poster_step, (poster_step as f32 * 1.5).round() as u32);
    let poster_img = resize_rgb(&base, poster_dims.0, poster_dims.1);
    let poster_jpeg = encode_jpeg(&poster_img, 85);
    let poster_next_step = next_step(poster_step_i) as u32;
    let poster_next_dims = (
        poster_next_step,
        (poster_next_step as f32 * 1.5).round() as u32,
    );
    let poster_next_jpeg = encode_jpeg(
        &resize_rgb(&base, poster_next_dims.0, poster_next_dims.1),
        85,
    );

    let thumb_step_i = image_width_step(THUMB_CARD_BOX.width * scale);
    let thumb_step = thumb_step_i as u32;
    let thumb_dims = (thumb_step, (thumb_step as f32 * 9.0 / 16.0).round() as u32);
    let thumb_img = resize_rgb(&base, thumb_dims.0, thumb_dims.1);
    let thumb_jpeg = encode_jpeg(&thumb_img, 85);
    let thumb_next_step = next_step(thumb_step_i) as u32;
    let thumb_next_dims = (
        thumb_next_step,
        (thumb_next_step as f32 * 9.0 / 16.0).round() as u32,
    );
    let thumb_next_jpeg = encode_jpeg(
        &resize_rgb(&base, thumb_next_dims.0, thumb_next_dims.1),
        85,
    );

    let hi_png = encode_png(&base);
    let banner_jpeg = encode_jpeg(&banner_chart, 85);

    let mut rows = Vec::new();

    // 1. Poster card (160×240 source at 1x → 150×225 box).
    let poster_exact = load_image_scaled(cache, poster_jpeg.clone(), POSTER_CARD_BOX, scale);
    let poster_variants = vec![
        variant(
            "lab-poster-current",
            "Current: load_scaled(step × 1.5)",
            "old decode, GPU bilinear minify",
            old_load_scaled(cache, &poster_jpeg, POSTER_CARD_BOX, scale),
            false,
        ),
        variant(
            "lab-poster-exact",
            "Exact box: load_resized [150×225]",
            "new decode, area resample → 1:1 draw",
            poster_exact.clone(),
            false,
        ),
        variant(
            "lab-poster-exact-nearest",
            "Exact box + Nearest",
            "1:1 texels, point sampled",
            poster_exact,
            true,
        ),
        variant(
            "lab-poster-source",
            "Raw source JPEG",
            "cache.load (no pre-resize)",
            cache.load(poster_jpeg),
            false,
        ),
        variant(
            "lab-poster-next-step",
            &format!("Next URL step: {}×{} source → exact box", poster_next_dims.0, poster_next_dims.1),
            "source-resolution ceiling check (needs a higher maxWidth)",
            load_image_scaled(cache, poster_next_jpeg, POSTER_CARD_BOX, scale),
            false,
        ),
    ];
    rows.push(LabRow {
        key: "poster".to_owned(),
        title: "Show card poster — box 150×225 pt".to_owned(),
        detail: format!(
            "Fetched source: {}×{} JPEG q85 (Jellyfin maxWidth={} at {:.2}×). Current = square step×1.5 load_scaled; new = load_resized exact physical box. The last panel fetches the next Jellyfin step ({}×{}) to show the source-resolution ceiling: the fixed decode removes resampling softening; only a higher URL step adds pixels.",
            poster_dims.0, poster_dims.1, poster_step, scale, poster_next_dims.0, poster_next_dims.1
        ),
        box_size: [POSTER_CARD_BOX.width, POSTER_CARD_BOX.height],
        variants: poster_variants,
        full_width: false,
    });

    // 2. Home thumb card (320×180 source at 1x → 260×146 box).
    let thumb_exact = load_image_scaled(cache, thumb_jpeg.clone(), THUMB_CARD_BOX, scale);
    let thumb_oversample = cache.load_resized(
        thumb_jpeg.clone(),
        [THUMB_CARD_BOX.width * 1.25, THUMB_CARD_BOX.height * 1.25],
        scale,
        SurfaceFit::Fill,
    );
    let thumb_variants = vec![
        variant(
            "lab-thumb-current",
            "Current: load_scaled(step × 1.5)",
            "old decode, GPU bilinear minify",
            old_load_scaled(cache, &thumb_jpeg, THUMB_CARD_BOX, scale),
            false,
        ),
        variant(
            "lab-thumb-exact",
            "Exact box: load_resized [260×146]",
            "new decode, area resample → 1:1 draw",
            thumb_exact.clone(),
            false,
        ),
        variant(
            "lab-thumb-oversample",
            "Oversample 1.25× box",
            "no-op when source is smaller than target",
            thumb_oversample,
            false,
        ),
        variant(
            "lab-thumb-exact-nearest",
            "Exact box + Nearest",
            "1:1 texels, point sampled",
            thumb_exact,
            true,
        ),
        variant(
            "lab-thumb-source",
            "Raw source JPEG",
            "cache.load (no pre-resize)",
            cache.load(thumb_jpeg),
            false,
        ),
        variant(
            "lab-thumb-next-step",
            &format!("Next URL step: {}×{} source → exact box", thumb_next_dims.0, thumb_next_dims.1),
            "source-resolution ceiling check (needs a higher maxWidth)",
            load_image_scaled(cache, thumb_next_jpeg, THUMB_CARD_BOX, scale),
            false,
        ),
    ];
    rows.push(LabRow {
        key: "thumb".to_owned(),
        title: "Home thumb — box 260×146 pt".to_owned(),
        detail: format!(
            "Fetched source: {}×{} JPEG q85 (Jellyfin maxWidth={} at {:.2}×). Current GPU-bilinear minifies {}→260; exact box area-resamples to 260×146 and draws 1:1; 1.25× oversample cannot upscale a smaller source; last panel shows the next Jellyfin step ({}×{}).",
            thumb_dims.0, thumb_dims.1, thumb_step, scale, thumb_dims.0, thumb_next_dims.0, thumb_next_dims.1
        ),
        box_size: [THUMB_CARD_BOX.width, THUMB_CARD_BOX.height],
        variants: thumb_variants,
        full_width: false,
    });

    // 3. High-resolution detailed chart (1600×900 PNG) into the same
    // thumb card box: isolates decode/sampling from server source limits.
    let detail_current = old_load_scaled(cache, &hi_png, THUMB_CARD_BOX, scale);
    let detail_exact = load_image_scaled(cache, hi_png.clone(), THUMB_CARD_BOX, scale);
    let detail_oversample = cache.load_resized(
        hi_png.clone(),
        [THUMB_CARD_BOX.width * 1.5, THUMB_CARD_BOX.height * 1.5],
        scale,
        SurfaceFit::Fill,
    );
    let detail_variants = vec![
        variant(
            "lab-detail-current",
            "Current: load_scaled(step × 1.5)",
            "480px square-bound decode at 1×",
            detail_current,
            false,
        ),
        variant(
            "lab-detail-exact",
            "Exact box [260×146] Linear",
            "area resample → 1:1 draw",
            detail_exact.clone(),
            false,
        ),
        variant(
            "lab-detail-oversample",
            "Oversample 1.5× [390×219] Linear",
            "texture > box, bilinear minify",
            detail_oversample,
            false,
        ),
        variant(
            "lab-detail-raw-linear",
            "Full-res 1600×900 Linear",
            "Rune mip selection + bilinear",
            cache.load(hi_png.clone()),
            false,
        ),
        variant(
            "lab-detail-raw-nearest",
            "Full-res 1600×900 Nearest",
            "mip 0 point-sampled: aliasing",
            cache.load(hi_png.clone()),
            true,
        ),
        variant(
            "lab-detail-exact-nearest",
            "Exact box [260×146] Nearest",
            "1:1 texels, point sampled",
            detail_exact,
            true,
        ),
    ];
    rows.push(LabRow {
        key: "detail".to_owned(),
        title: "Detail chart — box 260×146 pt from a 1600×900 PNG".to_owned(),
        detail: "Same detailed chart through every Rune path: watch the thin diagonal lines, 1–3px checker patches, star spokes and text-like bars. Linear picks prefiltered mips; Nearest samples mip 0; exact box lands 1:1; oversampling bilinearly minifies.".to_owned(),
        box_size: [THUMB_CARD_BOX.width, THUMB_CARD_BOX.height],
        variants: detail_variants,
        full_width: false,
    });

    // 4. StartCard backdrop (room banner): old 1280 decode cap vs the
    // new exact physical-box decode. Panel fixed 1410 wide to match the
    // owner window; scroll sideways if narrower.
    let backdrop_box = (backdrop_w, LAB_BACKDROP_H);
    let backdrop_current = cache.load_scaled(banner_jpeg.clone(), 1280.0, scale.max(1.0));
    let backdrop_exact = decode_art_backdrop(cache, banner_jpeg, backdrop_box, scale);
    let backdrop_variants = vec![
        variant(
            "lab-backdrop-current",
            "Current: load_scaled(1280, scale)",
            "old receiver cap; upscales on >1280px windows at 1×",
            backdrop_current,
            false,
        ),
        variant(
            "lab-backdrop-exact",
            &format!("Exact box: load_resized [{:.0}×{:.0}] (new)", backdrop_w, LAB_BACKDROP_H),
            "window box decode, capped at 2560 longest side",
            backdrop_exact,
            false,
        ),
    ];
    rows.push(LabRow {
        key: "backdrop".to_owned(),
        title: format!("StartCard room backdrop — box {:.0}×{:.0} pt at {:.2}×", backdrop_w, LAB_BACKDROP_H, scale),
        detail: "Room banner source: 2560×1440 JPEG q85. Panel matches the window width up to 1410pt (where the old 1280pt×scale decode starts upscaling); the new path decodes the exact physical backdrop box, bounded to 2560 longest side and the source.".to_owned(),
        box_size: [backdrop_w, LAB_BACKDROP_H],
        variants: backdrop_variants,
        full_width: true,
    });

    Ok(rows)
}

impl crate::state::State {
    /// Per-poll debug lab build: decode the comparison set once the
    /// image cache exists (scenes run before `setup()` swaps the cache).
    pub(crate) fn poll_image_lab(&mut self, scale: f32) -> bool {
        let Some(cache) = self.image_cache.as_ref() else {
            return false;
        };
        let Some(lab) = self.image_lab.as_mut() else {
            return false;
        };
        if lab.observed_w <= 0.0 {
            return false;
        }
        let built = lab.ensure_built(cache, scale);
        let ready = lab
            .rows
            .iter()
            .flat_map(|r| r.variants.iter())
            .filter(|v| v.image.is_ready())
            .count();
        let changed = ready != lab.ready_count;
        if changed {
            lab.ready_count = ready;
        }
        if changed && ready > 0 {
            self.image_fade_dirty = true;
        }
        built || changed
    }
}
