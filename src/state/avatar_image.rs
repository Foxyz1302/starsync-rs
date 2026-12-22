//! Avatar picture processing: static PNG shrink/crop plus animated
//! GIF, WebP and APNG frame decode, resize/crop, adaptive shrink to the
//! wire cap and GIF encode (delays and loop count preserved).

use std::io::Cursor;

use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, ImageDecoder, RgbaImage};

use super::settings::base64_encode;

pub(super) enum PreviewSource {
    File(std::path::PathBuf),
    Bytes(Vec<u8>),
}

pub(super) struct Preview {
    pub raw: std::sync::Arc<[u8]>,
    pub pixels: (u32, u32, u32, u32, Vec<u8>),
    pub animated: Option<PictureAnimation>,
}

impl PreviewSource {
    pub fn decode(self) -> Result<Preview, String> {
        use std::io::Read as _;
        use super::settings::{MAX_PICTURE_BYTES, picture_preview_rgba};
        let raw = match self {
            Self::Bytes(raw) => raw,
            Self::File(path) => {
                let mut bytes = Vec::new();
                std::fs::File::open(path)
                    .and_then(|file| file.take(MAX_PICTURE_BYTES as u64 + 1).read_to_end(&mut bytes))
                    .map_err(|_| "Couldn't read that file".to_owned())?;
                bytes
            }
        };
        if raw.len() > MAX_PICTURE_BYTES {
            return Err("Couldn't read that file".into());
        }
        let pixels = picture_preview_rgba(&raw)?;
        let animated = animated_upload_kind(&raw);
        Ok(Preview { raw: raw.into(), pixels, animated })
    }
}

pub(super) struct PreviewJob {
    pub rx: std::sync::mpsc::Receiver<Result<Preview, String>>,
    pub next: Option<PreviewSource>,
}

/// Avatar crop/animated target long side, matching the crop picker's
/// 256 px static output (Dart `CropPicker`). The larger wire cap lets
/// animated GIF/WebP keep this resolution.
pub(crate) const AVATAR_TARGET_PX: u32 = 256;
/// Direct static imports keep Dart's 128 px `encodeAvatarBytes` size.
const STATIC_AVATAR_TARGET_PX: u32 = 128;
const CROP_STATIC_OUT: u32 = 256;
const CROP_ANIMATED_OUT: u32 = AVATAR_TARGET_PX;
/// Stored downscaled frames cap (256x256 RGBA is 256 KiB each).
const MAX_ANIMATED_FRAMES: usize = 600;
/// Hard stop for absurd frame counts; remaining time folds into the
/// last stored frame.
const MAX_SOURCE_FRAMES: usize = 2400;
/// Bounded source decode: one RGBA frame is at most 64 MiB.
const MAX_SOURCE_SIDE: u32 = 8192;
const MAX_SOURCE_PIXELS: u64 = 16 * 1024 * 1024;
/// Base64 chars available for raw avatar bytes.
const MAX_RAW_AVATAR_BYTES: usize = (starsync_core::constants::MAX_AVATAR_BYTES as usize / 4) * 3;
/// NeuQuant speed (1 = best/slowest, 30 = fastest).
const GIF_SPEED: i32 = 10;
/// Shrink resolution down to this before dropping animation frames.
const MIN_SIZE_BEFORE_FRAME_DROP: u32 = 48;

const READ_ERROR: &str = "could not read that image — pick a PNG, JPG, GIF or WebP photo";
const CROP_READ_ERROR: &str = "Couldn't read that picture";
const TOO_LARGE_ERROR: &str = "that picture is too large — pick a smaller one";
const STILL_TOO_LARGE_ERROR: &str = "that photo is still too large after shrinking — pick a smaller one";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PictureAnimation {
    Gif,
    WebP,
    Apng,
}

impl PictureAnimation {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Gif => "Animated GIF",
            Self::WebP => "Animated WebP",
            Self::Apng => "Animated APNG",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AvatarImageError {
    Decode,
    TooLarge,
    StillTooLarge,
}

impl AvatarImageError {
    fn avatar_message(self) -> &'static str {
        match self {
            Self::Decode => READ_ERROR,
            Self::TooLarge => TOO_LARGE_ERROR,
            Self::StillTooLarge => STILL_TOO_LARGE_ERROR,
        }
    }

    fn crop_message(self) -> &'static str {
        match self {
            Self::Decode => CROP_READ_ERROR,
            Self::TooLarge => TOO_LARGE_ERROR,
            Self::StillTooLarge => STILL_TOO_LARGE_ERROR,
        }
    }
}

struct AnimFrame {
    rgba: RgbaImage,
    delay_ms: u32,
}

// -- animation sniffing -------------------------------------------------

pub(crate) fn picture_animation_kind(raw: &[u8]) -> Option<PictureAnimation> {
    if raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a") {
        return gif_is_animated(raw).then_some(PictureAnimation::Gif);
    }
    if raw.len() >= 12 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WEBP" && webp_has_anmf(raw) {
        return Some(PictureAnimation::WebP);
    }
    if raw.starts_with(b"\x89PNG\r\n\x1a\n")
        && let Some(actl) = png_chunk(raw, b"acTL")
        && actl.len() >= 8
    {
        let frames = u32::from_be_bytes(actl[0..4].try_into().expect("4 bytes"));
        if frames > 1 {
            return Some(PictureAnimation::Apng);
        }
    }
    None
}

/// Animated uploads we convert: GIF (multi-frame) and animated WebP.
/// APNG stays a still upload (the image crate's APNG frame reader
/// rejects some valid files), while received APNG avatars still play
/// through Rune's decoder.
pub(crate) fn animated_upload_kind(raw: &[u8]) -> Option<PictureAnimation> {
    match picture_animation_kind(raw)? {
        PictureAnimation::Gif => Some(PictureAnimation::Gif),
        PictureAnimation::WebP => Some(PictureAnimation::WebP),
        PictureAnimation::Apng => None,
    }
}

/// Walk GIF block headers (no LZW decode) to see whether a second
/// frame exists.
fn gif_is_animated(raw: &[u8]) -> bool {
    if raw.len() < 13 {
        return false;
    }
    let packed = raw[10];
    let mut pos = 13usize;
    if packed & 0x80 != 0 {
        pos += 3 * (1usize << ((packed & 0x07) + 1));
    }
    let mut frames = 0usize;
    while pos < raw.len() {
        match raw[pos] {
            0x3B => return false,
            0x21 => {
                if pos + 2 > raw.len() {
                    return false;
                }
                pos += 2;
                loop {
                    let Some(&len) = raw.get(pos) else { return false };
                    pos += 1;
                    if len == 0 {
                        break;
                    }
                    let Some(next) = pos.checked_add(len as usize) else { return false };
                    if next > raw.len() {
                        return false;
                    }
                    pos = next;
                }
            }
            0x2C => {
                frames += 1;
                if frames >= 2 {
                    return true;
                }
                if pos + 10 > raw.len() {
                    return false;
                }
                let ipacked = raw[pos + 9];
                pos += 10;
                if ipacked & 0x80 != 0 {
                    pos += 3 * (1usize << ((ipacked & 0x07) + 1));
                }
                // LZW minimum code size, then image data sub-blocks.
                if pos >= raw.len() {
                    return false;
                }
                pos += 1;
                loop {
                    let Some(&len) = raw.get(pos) else { return false };
                    pos += 1;
                    if len == 0 {
                        break;
                    }
                    let Some(next) = pos.checked_add(len as usize) else { return false };
                    if next > raw.len() {
                        return false;
                    }
                    pos = next;
                }
            }
            _ => return false,
        }
    }
    false
}

fn webp_chunks(raw: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut offset = 12usize;
    std::iter::from_fn(move || {
        if offset.checked_add(8)? > raw.len() {
            return None;
        }
        let id: [u8; 4] = raw[offset..offset + 4].try_into().ok()?;
        let size = u32::from_le_bytes(raw[offset + 4..offset + 8].try_into().ok()?) as usize;
        let start = offset.checked_add(8)?;
        let end = start.checked_add(size)?;
        if end > raw.len() {
            return None;
        }
        let padded = end.checked_add(size & 1)?;
        offset = if padded <= raw.len() { padded } else { raw.len() };
        Some((id, &raw[start..end]))
    })
}

fn webp_has_anmf(raw: &[u8]) -> bool {
    webp_chunks(raw).any(|(id, _)| &id == b"ANMF")
}

fn webp_loop_count(raw: &[u8]) -> Option<u16> {
    webp_chunks(raw)
        .find(|(id, _)| id == b"ANIM")
        .and_then(|(_, data)| (data.len() >= 6).then(|| u16::from_le_bytes([data[4], data[5]])))
}

fn png_chunk<'a>(raw: &'a [u8], want: &[u8; 4]) -> Option<&'a [u8]> {
    if raw.len() < 8 || &raw[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut offset = 8usize;
    while offset.checked_add(12)? <= raw.len() {
        let len = u32::from_be_bytes(raw[offset..offset + 4].try_into().ok()?) as usize;
        let kind = &raw[offset + 4..offset + 8];
        let start = offset + 8;
        let end = start.checked_add(len)?;
        if end.checked_add(4)? > raw.len() {
            return None;
        }
        if kind == want {
            return Some(&raw[start..end]);
        }
        offset = end + 4;
    }
    None
}

fn apng_repeat(raw: &[u8]) -> gif::Repeat {
    let Some(actl) = png_chunk(raw, b"acTL").filter(|c| c.len() >= 8) else {
        return gif::Repeat::Finite(0);
    };
    let plays = u32::from_be_bytes(actl[4..8].try_into().expect("4 bytes"));
    match plays {
        0 => gif::Repeat::Infinite,
        n => gif::Repeat::Finite(n.saturating_sub(1).min(u16::MAX as u32) as u16),
    }
}

fn webp_repeat(raw: &[u8]) -> gif::Repeat {
    match webp_loop_count(raw) {
        Some(0) | None => gif::Repeat::Infinite,
        Some(n) => gif::Repeat::Finite(n.saturating_sub(1)),
    }
}

fn gif_repeat(raw: &[u8]) -> gif::Repeat {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    options
        .read_info(Cursor::new(raw))
        .map(|decoder| decoder.repeat())
        .unwrap_or(gif::Repeat::Finite(0))
}

// -- animation decode/collect ------------------------------------------

fn dimensions_ok((width, height): (u32, u32)) -> bool {
    width > 0
        && height > 0
        && width <= MAX_SOURCE_SIDE
        && height <= MAX_SOURCE_SIDE
        && u64::from(width) * u64::from(height) <= MAX_SOURCE_PIXELS
}

fn delay_ms(delay: image::Delay) -> u32 {
    let (numer, denom) = delay.numer_denom_ms();
    if denom == 0 {
        return 0;
    }
    ((u64::from(numer) + u64::from(denom) / 2) / u64::from(denom)).min(u64::from(u32::MAX)) as u32
}

fn collect_animation_frames<I, F>(
    frames: I,
    source_dims: (u32, u32),
    mut process: F,
) -> Result<Vec<AnimFrame>, AvatarImageError>
where
    I: Iterator<Item = image::ImageResult<image::Frame>>,
    F: FnMut(&RgbaImage) -> RgbaImage,
{
    if !dimensions_ok(source_dims) {
        return Err(AvatarImageError::TooLarge);
    }
    let mut out: Vec<AnimFrame> = Vec::new();
    for (index, frame) in frames.enumerate() {
        let frame = frame.map_err(|_| AvatarImageError::Decode)?;
        let delay = delay_ms(frame.delay());
        if index >= MAX_SOURCE_FRAMES {
            if let Some(last) = out.last_mut() {
                last.delay_ms = last.delay_ms.saturating_add(delay);
            }
            break;
        }
        if out.len() >= MAX_ANIMATED_FRAMES {
            if let Some(last) = out.last_mut() {
                last.delay_ms = last.delay_ms.saturating_add(delay);
            }
            continue;
        }
        let rgba = frame.into_buffer();
        let processed = process(&rgba);
        if let Some(last) = out.last_mut()
            && last.rgba.as_raw() == processed.as_raw()
        {
            last.delay_ms = last.delay_ms.saturating_add(delay);
        } else {
            out.push(AnimFrame { rgba: processed, delay_ms: delay });
        }
    }
    Ok(out)
}

fn source_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
}

/// True when an animated source declares dimensions beyond the
/// bounded decode guard (header-only; static pictures are untouched).
pub(crate) fn animated_source_too_large(raw: &[u8]) -> bool {
    if picture_animation_kind(raw).is_none() {
        return false;
    }
    source_dimensions(raw).is_some_and(|dims| !dimensions_ok(dims))
}

fn decode_animation<F>(
    raw: &[u8],
    kind: PictureAnimation,
    process: F,
) -> Result<(Vec<AnimFrame>, gif::Repeat), AvatarImageError>
where
    F: FnMut(&RgbaImage) -> RgbaImage,
{
    match kind {
        PictureAnimation::Gif => {
            let repeat = gif_repeat(raw);
            let decoder = GifDecoder::new(Cursor::new(raw)).map_err(|_| AvatarImageError::Decode)?;
            let dims = decoder.dimensions();
            let frames = collect_animation_frames(decoder.into_frames(), dims, process)?;
            Ok((frames, repeat))
        }
        PictureAnimation::WebP => {
            let decoder = WebPDecoder::new(Cursor::new(raw)).map_err(|_| AvatarImageError::Decode)?;
            let dims = decoder.dimensions();
            let repeat = webp_repeat(raw);
            let frames = collect_animation_frames(decoder.into_frames(), dims, process)?;
            Ok((frames, repeat))
        }
        PictureAnimation::Apng => {
            let decoder = PngDecoder::new(Cursor::new(raw)).map_err(|_| AvatarImageError::Decode)?;
            let dims = decoder.dimensions();
            let repeat = apng_repeat(raw);
            let apng = decoder.apng().map_err(|_| AvatarImageError::Decode)?;
            let frames = collect_animation_frames(apng.into_frames(), dims, process)?;
            Ok((frames, repeat))
        }
    }
}

// -- geometry: fit / crop ----------------------------------------------

fn fit_dims(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    if width <= max_side && height <= max_side {
        return (width.max(1), height.max(1));
    }
    let ratio = (f64::from(max_side) / f64::from(width))
        .min(f64::from(max_side) / f64::from(height));
    (
        ((f64::from(width) * ratio).round() as u32).max(1).min(max_side),
        ((f64::from(height) * ratio).round() as u32).max(1).min(max_side),
    )
}

fn fit_frame(img: &RgbaImage) -> RgbaImage {
    let (w, h) = fit_dims(img.width(), img.height(), AVATAR_TARGET_PX);
    if (w, h) == (img.width(), img.height()) {
        img.clone()
    } else {
        image::imageops::thumbnail(img, w, h)
    }
}

/// Bilinear crop of [src] (same mapping as Dart's CropPainter) into an
/// [out] square.
fn crop_rgba(src: &RgbaImage, zoom: f32, pan: (f32, f32), out: u32) -> RgbaImage {
    let (iw, ih) = (src.width() as f32, src.height() as f32);
    let view = 300.0f32;
    let zoom = zoom.clamp(1.0, 6.0);
    let scale = (view / iw).max(view / ih) * zoom;
    let left = (view - iw * scale) / 2.0 + pan.0;
    let top = (view - ih * scale) / 2.0 + pan.1;
    let out = out as usize;
    let mut pixels = vec![0u8; out * out * 4];
    let raw = src.as_raw();
    let sw = src.width() as i32;
    let sh = src.height() as i32;
    let sample = |x: i32, y: i32, c: usize| -> f32 {
        let x = x.clamp(0, sw - 1);
        let y = y.clamp(0, sh - 1);
        f32::from(raw[((y * sw + x) as usize) * 4 + c])
    };
    for oy in 0..out {
        let vy = (oy as f32 + 0.5) * view / out as f32;
        let uy = (vy - top) / scale - 0.5;
        let y0 = uy.floor();
        let fy = uy - y0;
        let y0i = y0 as i32;
        for ox in 0..out {
            let vx = (ox as f32 + 0.5) * view / out as f32;
            let ux = (vx - left) / scale - 0.5;
            let x0 = ux.floor();
            let fx = ux - x0;
            let x0i = x0 as i32;
            let dst = (oy * out + ox) * 4;
            for c in 0..4 {
                let v00 = sample(x0i, y0i, c);
                let v10 = sample(x0i + 1, y0i, c);
                let v01 = sample(x0i, y0i + 1, c);
                let v11 = sample(x0i + 1, y0i + 1, c);
                let v = v00 + (v10 - v00) * fx + (v01 - v00) * fy + (v00 - v10 - v01 + v11) * fx * fy;
                pixels[dst + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    RgbaImage::from_raw(out as u32, out as u32, pixels).expect("crop buffer size")
}

fn encode_png(img: &RgbaImage) -> Result<Vec<u8>, String> {
    use image::ImageEncoder as _;
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgba8)
        .map_err(|_| "Couldn't make that picture".to_owned())?;
    Ok(png)
}

pub(crate) fn crop_static_png(raw: &[u8], zoom: f32, pan: (f32, f32)) -> Result<Vec<u8>, String> {
    let decoded = image::load_from_memory(raw).map_err(|_| CROP_READ_ERROR.to_owned())?;
    let rgba = decoded.to_rgba8();
    if rgba.width() == 0 || rgba.height() == 0 {
        return Err(CROP_READ_ERROR.to_owned());
    }
    encode_png(&crop_rgba(&rgba, zoom, pan, CROP_STATIC_OUT))
}

// -- adaptive GIF encode -----------------------------------------------

fn encode_gif_with(
    frames: &[AnimFrame],
    size: u32,
    step: usize,
    repeat: gif::Repeat,
) -> Result<Vec<u8>, AvatarImageError> {
    let first = &frames[0].rgba;
    let (base_w, base_h) = (first.width(), first.height());
    let base_max = base_w.max(base_h).max(1);
    let scale = (size as f32 / base_max as f32).min(1.0);
    let width = ((base_w as f32 * scale).round() as u32).max(1).min(size);
    let height = ((base_h as f32 * scale).round() as u32).max(1).min(size);

    let mut out_frames: Vec<(Vec<u8>, u32)> = Vec::new();
    let step = step.max(1);
    for chunk in frames.chunks(step) {
        let delay = chunk
            .iter()
            .fold(0u32, |acc, frame| acc.saturating_add(frame.delay_ms));
        let frame = &chunk[0].rgba;
        let resized = if (width, height) == (frame.width(), frame.height()) {
            frame.clone()
        } else {
            image::imageops::thumbnail(frame, width, height)
        };
        if let Some((last, last_delay)) = out_frames.last_mut()
            && last.as_slice() == resized.as_raw().as_slice()
        {
            *last_delay = last_delay.saturating_add(delay);
        } else {
            out_frames.push((resized.into_raw(), delay));
        }
    }
    let width_u16 = u16::try_from(width).map_err(|_| AvatarImageError::StillTooLarge)?;
    let height_u16 = u16::try_from(height).map_err(|_| AvatarImageError::StillTooLarge)?;
    let mut encoder = gif::Encoder::new(Vec::new(), width_u16, height_u16, &[])
        .map_err(|_| AvatarImageError::Decode)?;
    encoder.set_repeat(repeat).map_err(|_| AvatarImageError::Decode)?;
    for (mut rgba, delay) in out_frames {
        let mut frame = gif::Frame::from_rgba_speed(width_u16, height_u16, &mut rgba, GIF_SPEED);
        frame.delay = (delay.saturating_add(5) / 10).min(u32::from(u16::MAX)) as u16;
        frame.dispose = gif::DisposalMethod::Background;
        encoder.write_frame(&frame).map_err(|_| AvatarImageError::Decode)?;
    }
    encoder.into_inner().map_err(|_| AvatarImageError::Decode)
}

fn encode_fitted_gif(frames: &[AnimFrame], repeat: gif::Repeat) -> Result<String, AvatarImageError> {
    if frames.is_empty() {
        return Err(AvatarImageError::Decode);
    }
    let base_max = frames[0].rgba.width().max(frames[0].rgba.height()).max(1);
    let mut size = base_max.min(AVATAR_TARGET_PX);
    let mut step = 1usize;
    for attempt in 0..16 {
        let raw = encode_gif_with(frames, size, step, repeat)?;
        if raw.len() <= MAX_RAW_AVATAR_BYTES {
            return Ok(base64_encode(&raw));
        }
        let b64_len = raw.len().div_ceil(3) * 4;
        let ratio = (b64_len as f64 / starsync_core::constants::MAX_AVATAR_BYTES as f64).max(1.0);
        let max_step = (frames.len() / 2).max(1);
        let can_drop_frames = frames.len() > 2 && step < max_step;
        if size > MIN_SIZE_BEFORE_FRAME_DROP && attempt < 10 {
            let factor = 1.0 / ratio.sqrt();
            let next = (size as f64 * factor).floor() as u32;
            let next = next
                .min(size.saturating_sub(8))
                .max(MIN_SIZE_BEFORE_FRAME_DROP)
                .min(size.saturating_sub(1));
            if next >= MIN_SIZE_BEFORE_FRAME_DROP && next < size {
                size = next;
                continue;
            }
        }
        if can_drop_frames {
            let next = ((step as f64 * ratio.ceil().max(2.0)).ceil() as usize)
                .max(step + 1)
                .min(max_step);
            if next > step {
                step = next;
                continue;
            }
        }
        if size > 16 {
            size = (size / 2).max(16);
            continue;
        }
        break;
    }
    Err(AvatarImageError::StillTooLarge)
}

fn animated_to_gif<F>(
    raw: &[u8],
    kind: PictureAnimation,
    process: F,
) -> Result<Option<Vec<u8>>, AvatarImageError>
where
    F: FnMut(&RgbaImage) -> RgbaImage,
{
    let (frames, repeat) = decode_animation(raw, kind, process)?;
    if frames.len() <= 1 {
        return Ok(None);
    }
    let b64 = encode_fitted_gif(&frames, repeat)?;
    let bytes = super::settings::base64_decode(&b64).ok_or(AvatarImageError::Decode)?;
    Ok(Some(bytes))
}

// -- public entry points -----------------------------------------------

pub(crate) fn encode_avatar_bytes(raw: &[u8]) -> Result<String, String> {
    if let Some(kind) = animated_upload_kind(raw) {
        // Already avatar-sized and inside the wire cap: keep the
        // original bytes (delays, loop count and format untouched).
        if raw.len() <= MAX_RAW_AVATAR_BYTES
            && source_dimensions(raw).is_some_and(|(w, h)| w <= AVATAR_TARGET_PX && h <= AVATAR_TARGET_PX)
        {
            return Ok(base64_encode(raw));
        }
        match animated_to_gif(raw, kind, fit_frame) {
            Ok(Some(gif)) => return Ok(base64_encode(&gif)),
            Ok(None) => {}
            Err(error) => return Err(error.avatar_message().to_owned()),
        }
    }
    use image::ImageEncoder as _;
    let decoded = image::load_from_memory(raw).map_err(|_| READ_ERROR.to_owned())?;
    let resized = decoded.thumbnail(STATIC_AVATAR_TARGET_PX, STATIC_AVATAR_TARGET_PX);
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            resized.as_bytes(),
            resized.width(),
            resized.height(),
            resized.color().into(),
        )
        .map_err(|_| READ_ERROR.to_owned())?;
    let b64 = base64_encode(&png);
    if b64.len() > starsync_core::constants::MAX_AVATAR_BYTES as usize {
        return Err(STILL_TOO_LARGE_ERROR.to_owned());
    }
    Ok(b64)
}

pub(crate) fn crop_for_picker(raw: &[u8], zoom: f32, pan: (f32, f32)) -> Result<Vec<u8>, String> {
    if let Some(kind) = animated_upload_kind(raw) {
        match animated_to_gif(raw, kind, |frame| crop_rgba(frame, zoom, pan, CROP_ANIMATED_OUT)) {
            Ok(Some(gif)) => return Ok(gif),
            Ok(None) => {}
            Err(error) => return Err(error.crop_message().to_owned()),
        }
    }
    crop_static_png(raw, zoom, pan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_b64(b64: &str) -> Vec<u8> {
        super::super::settings::base64_decode(b64).expect("valid base64")
    }

    fn encode_test_gif(
        width: u16,
        height: u16,
        frames: &[([u8; 3], u16)],
        repeat: gif::Repeat,
    ) -> Vec<u8> {
        let mut encoder = gif::Encoder::new(Vec::new(), width, height, &[]).unwrap();
        encoder.set_repeat(repeat).unwrap();
        for (color, delay) in frames {
            let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
            for _ in 0..(width as usize * height as usize) {
                rgba.extend_from_slice(&[color[0], color[1], color[2], 255]);
            }
            let mut frame =
                gif::Frame::from_rgba_speed(width, height, &mut rgba, 10);
            frame.delay = *delay;
            frame.dispose = gif::DisposalMethod::Background;
            encoder.write_frame(&frame).unwrap();
        }
        encoder.into_inner().unwrap()
    }

    fn gif_info(bytes: &[u8]) -> (u16, u16, usize, gif::Repeat, Vec<u32>) {
        let mut options = gif::DecodeOptions::new();
        options.set_color_output(gif::ColorOutput::RGBA);
        let decoder = options.read_info(Cursor::new(bytes)).unwrap();
        let repeat = decoder.repeat();
        let decoder = GifDecoder::new(Cursor::new(bytes)).unwrap();
        let (w, h) = decoder.dimensions();
        let frames: Vec<_> = decoder.into_frames().collect::<Result<_, _>>().unwrap();
        let delays = frames
            .iter()
            .map(|frame| {
                let (n, d) = frame.delay().numer_denom_ms();
                (n + d / 2) / d
            })
            .collect();
        (w as u16, h as u16, frames.len(), repeat, delays)
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn merged_gif_delays_saturate_before_rounding() {
        let frames = [u32::MAX - 1, 100].map(|delay_ms| AnimFrame {
            rgba: RgbaImage::new(2, 2),
            delay_ms,
        });
        let gif = encode_gif_with(&frames, 2, 1, gif::Repeat::Infinite).unwrap();
        assert_eq!(gif_info(&gif).4, vec![u32::from(u16::MAX) * 10]);
    }

    #[test]
    fn animated_gif_resizes_preserves_delays_and_loop_and_fits_cap() {
        let gif = encode_test_gif(
            256,
            128,
            &[([255, 0, 0], 10), ([0, 255, 0], 25), ([0, 0, 255], 10)],
            gif::Repeat::Finite(3),
        );
        assert_eq!(picture_animation_kind(&gif), Some(PictureAnimation::Gif));
        let b64 = encode_avatar_bytes(&gif).expect("animated gif encodes");
        assert!(b64.len() <= starsync_core::constants::MAX_AVATAR_BYTES as usize);
        let out = decode_b64(&b64);
        assert!(out.starts_with(b"GIF89a") || out.starts_with(b"GIF87a"));
        let (w, h, frames, repeat, delays) = gif_info(&out);
        assert_eq!((w, h), (256, 128), "fit within 256 preserving aspect");
        assert_eq!(frames, 3, "distinct frames kept");
        assert_eq!(repeat, gif::Repeat::Finite(3), "loop count preserved");
        assert_eq!(delays, vec![100, 250, 100], "frame delays preserved");
    }

    #[test]
    fn large_animated_gif_input_is_accepted_and_shrunk_under_wire_cap() {
        // 400x400 noise frames: larger than the 256 px avatar target and
        // under the raised wire cap; it must still fit and keep motion.
        let width = 400u16;
        let height = 400u16;
        let mut encoder = gif::Encoder::new(Vec::new(), width, height, &[]).unwrap();
        encoder.set_repeat(gif::Repeat::Infinite).unwrap();
        let mut seed = 0x1234_5678u32;
        for frame_index in 0..10u32 {
            let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
            for _ in 0..(width as usize * height as usize) {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let r = (seed >> 16) as u8 ^ (frame_index * 37) as u8;
                let g = (seed >> 8) as u8;
                let b = seed as u8;
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
            let mut frame = gif::Frame::from_rgba_speed(width, height, &mut rgba, 10);
            frame.delay = 8;
            frame.dispose = gif::DisposalMethod::Background;
            encoder.write_frame(&frame).unwrap();
        }
        let input = encoder.into_inner().unwrap();
        assert!(
            input.len() > 192 * 1024,
            "synthetic source larger than the raw wire budget: {} bytes",
            input.len()
        );
        let b64 = encode_avatar_bytes(&input).expect("large animated gif still accepted");
        assert!(
            b64.len() <= starsync_core::constants::MAX_AVATAR_BYTES as usize,
            "shrunk under base64 wire cap: {}",
            b64.len()
        );
        let out = decode_b64(&b64);
        let (w, h, frames, repeat, _) = gif_info(&out);
        assert!(w <= 256 && h <= 256, "resized to avatar size: {w}x{h}");
        assert!(frames >= 2, "motion kept: {frames} frames");
        assert_eq!(repeat, gif::Repeat::Infinite, "loop count preserved");
    }

    #[test]
    fn animated_webp_decodes_to_animated_gif_and_apng_is_detected() {
        const ANIMATED_WEBP_HEX: &str = "524946461801000057454250565038580a000000020000000f00000b0000414e494d06000000000000000000414e4d464a0000000000000000000f00000b00006400000256503820320000003001009d012a10000c0001402625a000037000fef2eb7ffff9b03ff6f3ff047a01ffffd2e0fffe9707fff4b83ff4a4000000414e4d464c0000000000000000000f00000b00006400000056503820340000003401009d012a10000c0000002625a000037000fee9221ffff79f3fffb9f3fffb9f3fe8cfffff29fbfff238ffff238ffe50200000414e4d46460000000000000000000f00000b000064000000565038202e0000003401009d012a10000c0000002625a000037000fefb55e3ffff4b83fffa5c1fffd2e0ffd2e0fffad5e557acaba000";
        const ANIMATED_APNG_HEX: &str = "89504e470d0a1a0a0000000d49484452000000100000000c08060000006be73d81000000086163544c0000000300000000ceedbac00000001a6663544c00000000000000100000000c00000000000000000001000a020050e79b0c0000002249444154789c63fccfc0f09f8102c04489e651032080898142c0346a0003c561000034e3021654ade42b0000001a6663544c00000001000000100000000c00000000000000000001000a0200cb9471d8000000266664415400000002789c6364f8cff09f8102c04489e651032080898142c0346a0003c561000033e40216ed146b5a0000001a6663544c00000003000000100000000c00000000000000000001000a02002602a231000000266664415400000004789c636460f8ff9f8102c04489e651032080898142c0346a000032e502164a4c51a20000000049454e44ae426082";
        let raw = hex_bytes(ANIMATED_WEBP_HEX);
        assert_eq!(picture_animation_kind(&raw), Some(PictureAnimation::WebP));
        let b64 = encode_avatar_bytes(&raw).expect("animated webp encodes");
        assert!(b64.len() <= starsync_core::constants::MAX_AVATAR_BYTES as usize);
        let out = decode_b64(&b64);
        // Avatar-sized original bytes stay as raw WebP; larger inputs
        // become GIF. Either way it must still be animated.
        match picture_animation_kind(&out) {
            Some(PictureAnimation::WebP) => {
                assert_eq!(out, raw, "small animated WebP kept byte-identical");
                let decoder = WebPDecoder::new(Cursor::new(&out)).unwrap();
                let frames: Vec<_> = decoder.into_frames().collect::<Result<_, _>>().unwrap();
                assert!(frames.len() >= 2, "WebP keeps motion: {} frames", frames.len());
            }
            _ => {
                let (w, h, frames, _, _) = gif_info(&out);
                assert!(w <= 256 && h <= 256, "WebP size {w}x{h}");
                assert!(frames >= 2, "WebP keeps motion: {frames} frames");
            }
        }

        let apng = hex_bytes(ANIMATED_APNG_HEX);
        assert_eq!(picture_animation_kind(&apng), Some(PictureAnimation::Apng));
        assert_eq!(animated_upload_kind(&apng), None, "APNG upload stays still");
        let b64 = encode_avatar_bytes(&apng).expect("apng upload still accepted");
        let out = decode_b64(&b64);
        assert!(out.starts_with(b"\x89PNG"), "APNG upload stores first frame PNG");

        // A single-frame GIF is static too (no animated note/path).
        let single = encode_test_gif(8, 8, &[([10, 20, 30], 10)], gif::Repeat::Infinite);
        assert_eq!(picture_animation_kind(&single), None);
        assert_eq!(animated_upload_kind(&single), None);
        let b64 = encode_avatar_bytes(&single).unwrap();
        assert!(decode_b64(&b64).starts_with(b"\x89PNG"));
    }

    #[test]
    fn static_picture_path_is_unchanged_and_crop_preserves_256_png() {
        use image::ImageEncoder as _;
        let img = image::RgbaImage::from_fn(400, 200, |x, _| {
            if x < 200 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 255, 255])
            }
        });
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(img.as_raw(), 400, 200, image::ExtendedColorType::Rgba8)
            .unwrap();
        assert_eq!(picture_animation_kind(&png), None);
        let b64 = encode_avatar_bytes(&png).unwrap();
        let out = decode_b64(&b64);
        let decoded = image::load_from_memory(&out).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (128, 64), "static PNG fit");
        let cropped = crop_for_picker(&png, 1.0, (0.0, 0.0)).unwrap();
        let decoded = image::load_from_memory(&cropped).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (256, 256), "static crop 256");
    }

    #[test]
    fn animated_crop_applies_zoom_and_pan_to_every_frame() {
        // Two frames: left half red/right blue, then left blue/right red.
        let make_frame = |left: [u8; 3], right: [u8; 3]| {
            let mut rgba = Vec::new();
            for _y in 0..200 {
                for x in 0..400 {
                    let color = if x < 200 { left } else { right };
                    rgba.extend_from_slice(&[color[0], color[1], color[2], 255]);
                }
            }
            rgba
        };
        let mut encoder = gif::Encoder::new(Vec::new(), 400, 200, &[]).unwrap();
        encoder.set_repeat(gif::Repeat::Infinite).unwrap();
        for (i, mut rgba) in [
            make_frame([255, 0, 0], [0, 0, 255]),
            make_frame([0, 0, 255], [255, 0, 0]),
        ]
        .into_iter()
        .enumerate()
        {
            let mut frame = gif::Frame::from_rgba_speed(400, 200, &mut rgba, 10);
            frame.delay = 10 + i as u16;
            frame.dispose = gif::DisposalMethod::Background;
            encoder.write_frame(&frame).unwrap();
        }
        let raw = encoder.into_inner().unwrap();
        assert_eq!(picture_animation_kind(&raw), Some(PictureAnimation::Gif));
        let gif = crop_for_picker(&raw, 1.0, (0.0, 0.0)).expect("animated crop");
        let decoder = GifDecoder::new(Cursor::new(&gif)).unwrap();
        let (w, h) = decoder.dimensions();
        assert_eq!((w, h), (256, 256), "animated crop matches the 256 px static crop");
        let frames: Vec<_> = decoder.into_frames().collect::<Result<_, _>>().unwrap();
        assert_eq!(frames.len(), 2, "both frames kept");
        let center = |frame: &image::Frame| {
            let px = frame.buffer().get_pixel(128, 128).0;
            if px[2] > 180 && px[0] < 80 { "blue" } else if px[0] > 180 && px[2] < 80 { "red" } else { "other" }
        };
        assert_eq!(center(&frames[0]), "blue", "frame 0 center blue");
        assert_eq!(center(&frames[1]), "red", "frame 1 center red (crop per frame)");
    }
}
