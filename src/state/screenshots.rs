//! Screenshots of the session's video (Dart `screenshot/`):
//! S grabs the frame on screen back to back — with subtitles drawn
//! in and clean (`mpv_frame_grab.dart`'s two `screenshot-raw`
//! modes; here mpv `screenshot-to-file` with modes `subtitles` /
//! `video`, the brief's chosen mechanism — the exact pixels mpv
//! presents, either backend) — then Shift+S saves+cops at once and
//! S opens the frozen-frame selection (`shot_overlay.dart`).
//!
//! Saves go to Pictures/Starsync (`shot_files.dart`'s scheme:
//! "<title> <episode> <clock>.png", unique-ified) and the PNG is
//! copied to the clipboard; the toast says what worked
//! (`screenshots.dart:154-165`). Dart's hidden-player fallback for
//! GPU frames mpv ≤0.41 cannot hand over (`StillFrames`) is not
//! ported: a failed grab is an ActionFailed toast (flagged).

use std::io::Read as _;
use std::path::PathBuf;

use rune::Tx;

use crate::state::State;

/// Whole pixels in the frame (Dart `PixelRect`, shot_crop.dart:8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// A view-space rectangle (Dart `Rect` stand-in).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RectF {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl RectF {
    pub fn right(&self) -> f32 {
        self.x + self.width
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }
}

/// Below this size (logical px, either side) a drag is a click:
/// the whole frame (shot_crop.dart:12).
pub(crate) const MIN_SELECTION: f32 = 4.0;

/// Where a `frame_w`×`frame_h` picture sits fitted whole in a
/// `view_w`×`view_h` view, centred (shot_crop.dart:17-24).
pub(crate) fn picture_rect(view_w: f32, view_h: f32, frame_w: u32, frame_h: u32) -> RectF {
    if frame_w == 0 || frame_h == 0 || view_w <= 0.0 || view_h <= 0.0 {
        return RectF { x: 0.0, y: 0.0, width: view_w.max(0.0), height: view_h.max(0.0) };
    }
    let scale = (view_w / frame_w as f32).min(view_h / frame_h as f32);
    let w = frame_w as f32 * scale;
    let h = frame_h as f32 * scale;
    RectF { x: (view_w - w) / 2.0, y: (view_h - h) / 2.0, width: w, height: h }
}

/// `p` kept inside `picture` (shot_crop.dart:27-28).
pub(crate) fn clamp_to_picture(p: (f32, f32), picture: RectF) -> (f32, f32) {
    (
        p.0.clamp(picture.x, picture.right()),
        p.1.clamp(picture.y, picture.bottom()),
    )
}

fn intersect(a: RectF, b: RectF) -> RectF {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    RectF { x, y, width: (right - x).max(0.0), height: (bottom - y).max(0.0) }
}

/// The frame pixels under `selection` when the frame is shown in
/// `picture`; `None` for the whole frame — a click, a selection
/// under [`MIN_SELECTION`], or one covering everything
/// (shot_crop.dart:34-44; edges round outward).
pub(crate) fn crop_for(selection: RectF, picture: RectF, width: u32, height: u32) -> Option<PixelRect> {
    if width == 0 || height == 0 || picture.width <= 0.0 || picture.height <= 0.0 {
        return None;
    }
    let s = intersect(selection, picture);
    if s.width < MIN_SELECTION || s.height < MIN_SELECTION {
        return None;
    }
    let sx = width as f32 / picture.width;
    let sy = height as f32 / picture.height;
    let left = (((s.x - picture.x) * sx).floor() as i64).clamp(0, width as i64 - 1);
    let top = (((s.y - picture.y) * sy).floor() as i64).clamp(0, height as i64 - 1);
    let right = (((s.right() - picture.x) * sx).ceil() as i64).clamp(left + 1, width as i64);
    let bottom = (((s.bottom() - picture.y) * sy).ceil() as i64).clamp(top + 1, height as i64);
    if left == 0 && top == 0 && right == width as i64 && bottom == height as i64 {
        return None;
    }
    Some(PixelRect {
        x: left as u32,
        y: top as u32,
        width: (right - left) as u32,
        height: (bottom - top) as u32,
    })
}

/// The overlay's keys (shot_overlay.dart:19-26): Esc cancels (or
/// drops the rectangle being drawn), Enter picks, T toggles the
/// subtitles — fresh presses without Ctrl/Alt/Meta only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShotKey {
    Pick,
    Subtitles,
    Cancel,
}

pub(crate) fn shot_key_for(esc: bool, enter: bool, t: bool, modified: bool) -> Option<ShotKey> {
    if modified {
        return None;
    }
    if esc {
        Some(ShotKey::Cancel)
    } else if enter {
        Some(ShotKey::Pick)
    } else if t {
        Some(ShotKey::Subtitles)
    } else {
        None
    }
}

// -- file names (shot_files.dart) ------------------------------------

/// The Pictures subfolder screenshots go to.
pub(crate) const SCREENSHOT_FOLDER_NAME: &str = "Starsync";

/// A screenshot's file name without extension: title (the show,
/// else the media's title; "Starsync" when none), episode tag and
/// the moment, made safe for Linux and Windows (shot_files.dart:13-17).
pub(crate) fn screenshot_name(title: Option<&str>, episode: Option<&str>, at_secs: f64) -> String {
    let t = title.unwrap_or("").trim();
    let parts: Vec<String> = vec![
        if t.is_empty() { "Starsync".to_owned() } else { t.to_owned() },
        episode_tag(episode),
        clock_tag(at_secs),
    ];
    let joined = parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join(" ");
    safe_file_name(&joined, 150)
}

/// The episode line as a tag: "S1 E6 · Name" → "S01E06", "E25" →
/// "E25", an extra keeps its marker ("NCOP1"); '' without one
/// (shot_files.dart:25-34).
pub(crate) fn episode_tag(episode: Option<&str>) -> String {
    let e = episode.unwrap_or("").split(" · ").next().unwrap_or("").trim();
    if e.is_empty() {
        return String::new();
    }
    let two = |n: &str| -> String {
        if n.contains('.') {
            format!("{n:0>4}")
        } else {
            format!("{n:0>2}")
        }
    };
    let digits = |s: &str| -> String { s.chars().take_while(|c| c.is_ascii_digit()).collect() };
    let lower = e.to_ascii_lowercase();
    if lower.starts_with('s') {
        let rest = &lower[1..];
        let season = digits(rest);
        let after = rest.strip_prefix(&season).unwrap_or("").trim_start();
        if !season.is_empty() {
            if let Some(ep_rest) = after.strip_prefix('e') {
                let ep = digits(ep_rest);
                if !ep.is_empty() {
                    // \b after the number: a following digit/dot-digit
                    // is still part of it; anything else ends the tag.
                    return format!("S{}E{}", two(&season), two(&ep));
                }
            }
        }
        return e.to_owned();
    }
    if lower.starts_with('e') {
        let ep = digits(&lower[1..]);
        if !ep.is_empty() {
            return format!("E{}", two(&ep));
        }
    }
    e.to_owned()
}

/// `at` as "12m34s", "1h02m03s" or "0m05s" (shot_files.dart:37-42).
pub(crate) fn clock_tag(at_secs: f64) -> String {
    let s = if at_secs < 0.0 { 0 } else { at_secs as i64 };
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    if h > 0 {
        format!("{h}h{m:02}m{sec:02}s")
    } else {
        format!("{m}m{sec:02}s")
    }
}

/// A name both Linux and Windows take (shot_files.dart:51-58).
pub(crate) fn safe_file_name(name: &str, max_length: usize) -> String {
    let mut s = String::with_capacity(name.len());
    let mut last_was_space = false;
    for ch in name.chars() {
        let unsafe_ch = matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || (ch as u32) < 0x20
            || (ch as u32) == 0x7f;
        let ch = if unsafe_ch { ' ' } else { ch };
        if ch.is_whitespace() {
            if last_was_space {
                continue;
            }
            last_was_space = true;
            s.push(' ');
        } else {
            last_was_space = false;
            s.push(ch);
        }
    }
    let s = s.trim_matches(|c| c == ' ' || c == '.');
    let mut s: String = s.chars().take(max_length).collect();
    while s.ends_with(' ') || s.ends_with('.') {
        s.pop();
    }
    if s.is_empty() {
        return "Screenshot".to_owned();
    }
    let upper = s.to_ascii_uppercase();
    let reserved = matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
    ) || (upper.len() == 4
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper.as_bytes()[3].is_ascii_digit()
        && upper.as_bytes()[3] != b'0')
        || upper.split('.').next().is_some_and(|head| {
            matches!(head, "CON" | "PRN" | "AUX" | "NUL")
                || (head.len() == 4
                    && (head.starts_with("COM") || head.starts_with("LPT"))
                    && head.as_bytes()[3].is_ascii_digit()
                    && head.as_bytes()[3] != b'0')
        });
    if reserved {
        format!("_{s}")
    } else {
        s
    }
}

/// The first of "base.ext", "base (2).ext", … whose `exists` is
/// false (shot_files.dart:62-69).
pub(crate) fn unique_path(dir: &str, base: &str, ext: &str, exists: &dyn Fn(&str) -> bool) -> String {
    let sep = if dir.ends_with('/') || dir.ends_with('\\') { "" } else { "/" };
    let mut path = format!("{dir}{sep}{base}.{ext}");
    let mut n = 2u32;
    while exists(&path) {
        path = format!("{dir}{sep}{base} ({n}).{ext}");
        n += 1;
    }
    path
}

/// Pictures/Starsync (shot_files.dart:97-116): the Pictures
/// folder from the platform resolver (`platform::paths` — Linux
/// reads `user-dirs.dirs` under the config dir, capped; Windows
/// is `%USERPROFILE%\Pictures`), plus the app subfolder.
pub(crate) fn screenshot_folder() -> PathBuf {
    let os = crate::platform::paths::current();
    let user_dirs = if os == crate::platform::paths::Os::Linux {
        let config = crate::platform::paths::config_dir(os, crate::platform::paths::env());
        read_capped_string(&config.join("user-dirs.dirs"), 64 * 1024)
    } else {
        None
    };
    let pictures = crate::platform::paths::pictures_dir(
        os,
        crate::platform::paths::env(),
        user_dirs.as_deref(),
    );
    pictures.join(SCREENSHOT_FOLDER_NAME)
}

/// Read a small regular file capped at `cap` bytes (never
/// unbounded); `None` when missing/unreadable.
pub(crate) fn read_capped(path: &std::path::Path, cap: usize) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(cap as u64).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn read_capped_string(path: &std::path::Path, cap: usize) -> Option<String> {
    read_capped(path, cap).map(|b| String::from_utf8_lossy(&b).into_owned())
}

// -- frames ------------------------------------------------------------

/// One grabbed frame: tight RGBA at the size mpv handed over.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FrameData {
    pub width: u32,
    pub height: u32,
    pub rgba: std::sync::Arc<[u8]>,
}

/// One press's catch (Dart `Shot`): the clean frame, the
/// with-subtitles copy when subtitles were on, and the file name.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Shot {
    pub clean: FrameData,
    pub subs: Option<FrameData>,
    pub name: String,
}

impl Shot {
    pub fn has_subs(&self) -> bool {
        self.subs.is_some()
    }
    pub fn frame(&self, subtitles: bool) -> &FrameData {
        if subtitles {
            self.subs.as_ref().unwrap_or(&self.clean)
        } else {
            &self.clean
        }
    }
}

/// Width of the toast's picture (Dart `shotThumbWidth`); shown at
/// the head of the screenshot toast's card.
pub(crate) const SHOT_THUMB_WIDTH: u32 = 136;

/// `frame` (cropped to `crop`) as PNG bytes, plus the small
/// one for the toast (Dart `encodeShotSync`: RGB rows copied out
/// of the crop, PNG, thumb resized when wider than 136).
pub(crate) fn encode_shot(frame: &FrameData, crop: Option<PixelRect>) -> Result<(Vec<u8>, Vec<u8>), String> {
    use image::{DynamicImage, ImageEncoder as _};
    let c = crop.unwrap_or(PixelRect { x: 0, y: 0, width: frame.width, height: frame.height });
    if c.width == 0 || c.height == 0 || c.x + c.width > frame.width || c.y + c.height > frame.height {
        return Err("crop outside the frame".to_owned());
    }
    let mut rgb = Vec::with_capacity(c.width as usize * c.height as usize * 3);
    for y in c.y..c.y + c.height {
        let row = ((y * frame.width + c.x) * 4) as usize;
        for x in 0..c.width as usize {
            let i = row + x * 4;
            rgb.extend_from_slice(&frame.rgba[i..i + 3]);
        }
    }
    let buffer = image::ImageBuffer::<image::Rgb<u8>, Vec<u8>>::from_raw(c.width, c.height, rgb)
        .ok_or_else(|| "frame buffer size mismatch".to_owned())?;
    let dyn_img = DynamicImage::ImageRgb8(buffer);
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(dyn_img.as_bytes(), dyn_img.width(), dyn_img.height(), dyn_img.color().into())
        .map_err(|e| format!("PNG encode: {e}"))?;
    let thumb_img = if c.width > SHOT_THUMB_WIDTH {
        let h = (c.height * SHOT_THUMB_WIDTH / c.width).max(1);
        dyn_img.resize_exact(SHOT_THUMB_WIDTH, h, image::imageops::FilterType::Triangle)
    } else {
        dyn_img.clone()
    };
    let mut thumb = Vec::new();
    image::codecs::png::PngEncoder::new(&mut thumb)
        .write_image(thumb_img.as_bytes(), thumb_img.width(), thumb_img.height(), thumb_img.color().into())
        .map_err(|e| format!("PNG encode: {e}"))?;
    Ok((png, thumb))
}

/// The area-selection overlay's model (Dart `_ShotOverlayState`):
/// the frozen frame(s), the subtitles choice, the drag rectangle
/// in view coordinates and the dropped/done latches.
#[derive(Debug, Clone)]
pub(crate) struct ShotOverlayState {
    pub shot: Shot,
    /// Rune shares each frozen frame with the editor and toast.
    pub clean_pixels: rune::Pixels,
    pub subs_pixels: Option<rune::Pixels>,
    pub subtitles_on: bool,
    pub anchor: Option<(f32, f32)>,
    pub end: Option<(f32, f32)>,
    /// Esc/right-click mid-drag dropped the rectangle: the
    /// button's release then picks nothing.
    pub dropped: bool,
    pub done: bool,
    /// Frame size the overlay is drawn at (set by layout).
    pub picture: Option<RectF>,
}

impl ShotOverlayState {
    pub fn new(shot: Shot) -> Self {
        let subtitles_on = shot.has_subs();
        let clean_pixels = rune::Pixels::from_shared(shot.clean.width, shot.clean.height, shot.clean.rgba.clone());
        let subs_pixels = shot
            .subs
            .as_ref()
            .map(|f| rune::Pixels::from_shared(f.width, f.height, f.rgba.clone()));
        Self {
            shot,
            clean_pixels,
            subs_pixels,
            subtitles_on,
            anchor: None,
            end: None,
            dropped: false,
            done: false,
            picture: None,
        }
    }

    /// The paintable frame on show.
    pub fn shown_pixels(&self) -> &rune::Pixels {
        if self.subtitles_on {
            self.subs_pixels.as_ref().unwrap_or(&self.clean_pixels)
        } else {
            &self.clean_pixels
        }
    }

    pub fn has_subs(&self) -> bool {
        self.shot.has_subs()
    }

    /// The frame on show (subtitles copy when on and present).
    pub fn shown_frame(&self) -> &FrameData {
        self.shot.frame(self.subtitles_on)
    }

    /// The selection rectangle in view coordinates, normalized.
    pub fn selection(&self) -> Option<RectF> {
        let (a, b) = (self.anchor?, self.end?);
        Some(RectF {
            x: a.0.min(b.0),
            y: a.1.min(b.1),
            width: (a.0 - b.0).abs(),
            height: (a.1 - b.1).abs(),
        })
    }

    /// The crop the live rectangle means now; None = whole frame.
    pub fn live_crop(&self) -> Option<PixelRect> {
        let sel = self.selection()?;
        let pic = self.picture?;
        let f = self.shown_frame();
        crop_for(sel, pic, f.width, f.height)
    }
}

struct SaveRequest {
    shot: Shot,
    subtitles: bool,
    crop: Option<PixelRect>,
    folder: Option<PathBuf>,
}

struct SavedShot {
    shot: Shot,
    png: Vec<u8>,
    thumb: Vec<u8>,
    saved: Option<String>,
    crop: Option<PixelRect>,
}

impl SaveRequest {
    fn write(self) -> Result<SavedShot, String> {
        let Self { shot, subtitles, crop, folder } = self;
        let (png, thumb) = encode_shot(shot.frame(subtitles), crop)?;
        let folder = folder.unwrap_or_else(screenshot_folder);
        // A failed disk write still allows the clipboard copy.
        let saved = std::fs::create_dir_all(&folder).ok().and_then(|_| {
            let dir = folder.to_string_lossy();
            let path = unique_path(&dir, &shot.name, "png", &|p| std::path::Path::new(p).exists());
            std::fs::write(&path, &png).ok().map(|_| path)
        });
        Ok(SavedShot { shot, png, thumb, saved, crop })
    }
}

// mpv owns the capture commands on the session thread. The worker
// owns the files until it has read and decoded both variants.
struct Capture {
    dir: tempfile::TempDir,
    name: String,
    subtitles: bool,
}

impl Capture {
    fn read(&self, mode: &str) -> Option<FrameData> {
        const LIMIT: usize = 64 << 20;
        let path = self.dir.path().join(format!("{mode}.png"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(800);
        // Wait for the PNG end chunk before decoding a partially flushed file.
        let bytes = loop {
            if let Some(bytes) = read_capped(&path, LIMIT + 1) {
                if bytes.len() > LIMIT { return None; }
                if bytes.ends_with(b"IEND\xaeB`\x82") { break bytes; }
            }
            if std::time::Instant::now() >= deadline { return None; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let decoded = image::load_from_memory(&bytes).ok()?.into_rgba8();
        let (width, height) = decoded.dimensions();
        Some(FrameData { width, height, rgba: decoded.into_raw().into() })
    }

    fn decode(self) -> Option<Shot> {
        let clean = self.read("video")?;
        let subs = if self.subtitles { self.read("subtitles") } else { None };
        Some(Shot { clean, subs, name: self.name })
    }
}

enum ShotJob {
    Save(SaveRequest),
    Whole(Capture, Option<PathBuf>),
    Preview(Capture, u64),
}

enum ShotResult {
    Saved(Result<SavedShot, String>),
    Preview(u64, Option<Shot>),
}

impl ShotJob {
    fn run(self) -> ShotResult {
        match self {
            Self::Save(request) => ShotResult::Saved(request.write()),
            Self::Preview(capture, id) => ShotResult::Preview(id, capture.decode()),
            Self::Whole(capture, folder) => ShotResult::Saved(
                capture.decode().ok_or_else(|| "capture failed".to_owned()).and_then(|shot| {
                    SaveRequest { subtitles: shot.has_subs(), shot, crop: None, folder }.write()
                }),
            ),
        }
    }
}

/// Serialize file naming and writes. Count both queued and completed
/// frames against the limit so a stalled UI cannot accumulate 4K images.
pub(crate) struct ShotWriter {
    jobs: Option<std::sync::mpsc::Sender<ShotJob>>,
    results: std::sync::mpsc::Receiver<ShotResult>,
    worker: Option<std::thread::JoinHandle<()>>,
    pub(crate) pending: usize,
}

impl ShotWriter {
    fn start(waker: Option<rune::Waker>) -> Option<Self> {
        let (jobs, rx) = std::sync::mpsc::channel::<ShotJob>();
        let (tx, results) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new().name("starsync-screenshot".into())
            .spawn(move || {
                while let Ok(request) = rx.recv() {
                    let _ = tx.send(request.run());
                    if let Some(wake) = &waker { wake(); }
                }
            }).ok()?;
        Some(Self { jobs: Some(jobs), results, worker: Some(worker), pending: 0 })
    }
}

impl Drop for ShotWriter {
    fn drop(&mut self) {
        // Finish accepted saves even if the window closes immediately.
        self.jobs.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl State {
    fn begin_capture(&self, name: String) -> Option<Capture> {
        let session = self.session.as_ref()?;
        if !session.has_frame() { return None; }
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.prefix("starsync-shot-").tempdir().ok()?;
        session.set_property_str("screenshot-format", "png");
        let grab = |mode: &str| {
            let path = dir.path().join(format!("{mode}.png"));
            session.screenshot_to_file_mode(&path.to_string_lossy(), mode)
        };
        let subtitles = session.current_track_ids().1.is_some() && grab("subtitles");
        if !grab("video") { return None; }
        Some(Capture { dir, name, subtitles })
    }

    fn request_shot(&mut self, now: f64, preview: bool) {
        if self.shot.is_some() || self.shot_preview.is_some() { return; }
        if !self.can_save_shot(now) { return; }
        let media = self.now_playing();
        let name = screenshot_name(
            media.as_ref().map(|n| n.title.as_str()),
            media.as_ref().and_then(|n| n.episode.as_deref()),
            self.position,
        );
        let folder = self.shot_folder_override.clone();
        let job = if let Some((clean, subs)) = self.shot_fake.clone() {
            let shot = Shot { clean, subs, name };
            if preview {
                self.shot = Some(ShotOverlayState::new(shot));
                return;
            }
            ShotJob::Save(SaveRequest { subtitles: shot.has_subs(), shot, crop: None, folder })
        } else {
            let Some(capture) = self.begin_capture(name) else {
                self.show_toast_at(now, "No picture to take a screenshot of");
                return;
            };
            if preview {
                self.shot_seq = self.shot_seq.wrapping_add(1);
                self.shot_preview = Some((self.shot_seq, self.last_seen_media_id));
                ShotJob::Preview(capture, self.shot_seq)
            } else {
                ShotJob::Whole(capture, folder)
            }
        };
        self.queue_shot(now, job);
    }

    pub(crate) fn open_shot_area(&mut self, now: f64) {
        self.request_shot(now, true);
    }

    pub(crate) fn shot_whole_frame(&mut self, tx: &mut Tx) {
        self.request_shot(tx.clock(), false);
    }

    fn can_save_shot(&mut self, now: f64) -> bool {
        if self.shot_writer.as_ref().is_some_and(|writer| writer.pending >= 2) {
            self.show_toast_at(now, "Still saving screenshots. Try again shortly.");
            return false;
        }
        true
    }

    fn queue_shot(&mut self, now: f64, request: ShotJob) {
        if self.shot_writer.is_none() {
            self.shot_writer = ShotWriter::start(self.waker.clone());
        }
        if let Some(writer) = &mut self.shot_writer
            && let Some(jobs) = &writer.jobs
            && jobs.send(request).is_ok()
        {
            writer.pending += 1;
            return;
        }
        self.shot_writer = None;
        self.shot_preview = None;
        self.show_toast_at(now, "Couldn't take the screenshot");
    }

    pub(crate) fn poll_shot_saves(&mut self, tx: &mut Tx) -> bool {
        use std::sync::mpsc::TryRecvError;
        let mut changed = false;
        while let Some(writer) = &mut self.shot_writer {
            if writer.pending == 0 { break; }
            match writer.results.try_recv() {
                Ok(result) => {
                    writer.pending -= 1;
                    match result {
                        ShotResult::Saved(Ok(saved)) => self.copy_saved_shot(tx, saved),
                        ShotResult::Saved(Err(_)) => self.show_toast_at(tx.clock(), "Couldn't take the screenshot"),
                        ShotResult::Preview(id, shot) => {
                            if let Some((pending, media)) = self.shot_preview
                                && pending == id
                            {
                                self.shot_preview = None;
                                if media == self.last_seen_media_id && self.shot.is_none()
                                    && self.player_mode() == super::PlayerMode::Full
                                {
                                    match shot {
                                        Some(shot) => self.shot = Some(ShotOverlayState::new(shot)),
                                        None => self.show_toast_at(tx.clock(), "No picture to take a screenshot of"),
                                    }
                                }
                            }
                        }
                    }
                    changed = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.shot_writer = None;
                    self.shot_preview = None;
                    self.show_toast_at(tx.clock(), "Couldn't take the screenshot");
                    return true;
                }
            }
        }
        changed
    }

    fn copy_saved_shot(&mut self, tx: &mut Tx, result: SavedShot) {
        let SavedShot { shot, png, thumb, saved, crop } = result;
        let crop_note = crop.map(|c| format!(" ({}x{})", c.width, c.height)).unwrap_or_default();
        self.diag(&format!(
            "screenshot: {}{}",
            saved.as_deref().unwrap_or("not saved (copying only)"),
            crop_note
        ));
        self.pasteboard.copy_png_bytes(
            tx,
            png,
            Box::new(move |s: &mut State, res, tx| {
                let copied = res.is_ok();
                let text = match (&saved, copied) {
                    (None, false) => "Couldn't save or copy the screenshot",
                    (None, true) => "Copied (couldn't save it)",
                    (Some(_), true) => "Saved and copied",
                    (Some(_), false) => "Saved (couldn't copy it)",
                };
                s.show_screenshot_toast(text, tx.clock(), tx.scale(), thumb, shot);
            }),
        );
    }

    /// A screenshot's toast (Dart `ScreenshotTaken`): its small
    /// picture and a click that reopens this frame to crop it
    /// another way; lives 8 s, long enough to click it.
    pub(crate) fn show_screenshot_toast(
        &mut self,
        text: impl Into<String>,
        now: f64,
        scale: f32,
        thumb_png: Vec<u8>,
        shot: Shot,
    ) {
        let picture = self
            .image_cache
            .as_ref()
            .map(|cache| cache.load_scaled(thumb_png, 68.0, scale));
        if let Some(picture) = &picture {
            self.note_image_shown(picture);
        }
        self.toasts.show_screenshot(text, now, picture, shot);
    }

    // -- overlay gestures (shot_overlay.dart) -------------------------

    pub(crate) fn shot_toggle_subs(&mut self) {
        if let Some(overlay) = &mut self.shot {
            if overlay.has_subs() {
                overlay.subtitles_on = !overlay.subtitles_on;
            }
        }
    }

    fn shot_close(&mut self) {
        self.shot = None;
    }

    pub(crate) fn shot_cancel(&mut self) {
        let done = self.shot.as_ref().is_some_and(|o| o.done);
        if done {
            return;
        }
        self.shot_close();
    }

    /// Esc: drop the rectangle being drawn, else cancel.
    pub(crate) fn shot_escape(&mut self) {
        let drawing = self.shot.as_ref().is_some_and(|o| o.anchor.is_some());
        if drawing {
            if let Some(overlay) = &mut self.shot {
                overlay.anchor = None;
                overlay.end = None;
                overlay.dropped = true;
            }
        } else {
            self.shot_cancel();
        }
    }

    /// Pick the selection (or the whole frame): close and save.
    pub(crate) fn shot_pick(&mut self, tx: &mut Tx) {
        if !self.can_save_shot(tx.clock()) { return; }
        let Some(mut overlay) = self.shot.take() else { return };
        if overlay.done {
            return;
        }
        overlay.done = true;
        let crop = overlay.live_crop();
        self.queue_shot(tx.clock(), ShotJob::Save(SaveRequest {
            shot: overlay.shot, subtitles: overlay.subtitles_on, crop,
            folder: self.shot_folder_override.clone(),
        }));
    }

    /// An overlay key (Enter/T/Esc), already filtered by
    /// `shot_key_for`'s caller. Returns true when the overlay
    /// took it (it claims every key while up).
    pub(crate) fn shot_key(&mut self, key: ShotKey, tx: &mut Tx) -> bool {
        match key {
            ShotKey::Cancel => self.shot_escape(),
            ShotKey::Pick => self.shot_pick(tx),
            ShotKey::Subtitles => self.shot_toggle_subs(),
        }
        true
    }

    /// Pointer down/move/up over the overlay (view coords); a
    /// secondary press drops the rectangle or cancels.
    pub(crate) fn shot_pointer_down(&mut self, x: f32, y: f32, secondary: bool) {
        if secondary {
            // Drop the rectangle being drawn, else cancel.
            self.shot_escape();
            return;
        }
        let Some(overlay) = &mut self.shot else { return };
        let Some(pic) = overlay.picture else { return };
        let p = clamp_to_picture((x, y), pic);
        overlay.anchor = Some(p);
        overlay.end = Some(p);
        overlay.dropped = false;
    }

    pub(crate) fn shot_pointer_move(&mut self, x: f32, y: f32, secondary: bool) {
        let Some(overlay) = &mut self.shot else { return };
        if overlay.anchor.is_some() && secondary {
            overlay.anchor = None;
            overlay.end = None;
            overlay.dropped = true;
            return;
        }
        let Some(pic) = overlay.picture else { return };
        if overlay.anchor.is_some() {
            overlay.end = Some(clamp_to_picture((x, y), pic));
        }
    }

    /// Release: pick, unless the drag was dropped. Needs `tx` for
    /// the save; the view's drag handler passes it.
    pub(crate) fn shot_pointer_up(&mut self, x: f32, y: f32, tx: &mut Tx) {
        {
            let Some(overlay) = &mut self.shot else { return };
            if overlay.dropped {
                overlay.dropped = false;
                return;
            }
            if overlay.anchor.is_none() {
                return;
            }
            if let Some(pic) = overlay.picture {
                overlay.end = Some(clamp_to_picture((x, y), pic));
            }
        }
        self.shot_pick(tx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f32, y: f32, w: f32, h: f32) -> RectF {
        RectF { x, y, width: w, height: h }
    }

    #[test]
    fn picture_rect_fits_whole_centered() {
        // 16:9 frame in a square view: letterboxed.
        let p = picture_rect(100.0, 100.0, 160, 90);
        assert_eq!(p, rect(0.0, 21.875, 100.0, 56.25));
        // Pillarbox: tall frame in a wide view.
        let p = picture_rect(200.0, 100.0, 90, 160);
        assert_eq!(p, rect(71.875, 0.0, 56.25, 100.0));
        // Degenerate inputs fall back to the view.
        assert_eq!(picture_rect(50.0, 40.0, 0, 0), rect(0.0, 0.0, 50.0, 40.0));
    }

    #[test]
    fn crop_math_normalizes_clamps_and_rounds_outward() {
        let pic = rect(0.0, 0.0, 100.0, 100.0);
        // Half the picture of a 200x200 frame -> 100x100 at (50,50).
        assert_eq!(
            crop_for(rect(25.0, 25.0, 50.0, 50.0), pic, 200, 200),
            Some(PixelRect { x: 50, y: 50, width: 100, height: 100 })
        );
        // Reversed corners are normalized by the caller; a selection
        // reaching past the picture is intersected, edges round out.
        assert_eq!(
            crop_for(rect(90.0, 90.0, 50.0, 50.0), pic, 200, 200),
            Some(PixelRect { x: 180, y: 180, width: 20, height: 20 })
        );
        // A click (< 4 px) is the whole frame.
        assert_eq!(crop_for(rect(10.0, 10.0, 3.0, 30.0), pic, 200, 200), None);
        // The whole picture is the whole frame.
        assert_eq!(crop_for(rect(0.0, 0.0, 100.0, 100.0), pic, 200, 200), None);
        // Outside the picture entirely: empty after intersect.
        assert_eq!(crop_for(rect(200.0, 200.0, 10.0, 10.0), pic, 200, 200), None);
        // Letterboxed picture (y 21.875..78.125): selection inside.
        let pic = picture_rect(100.0, 100.0, 160, 90);
        let c = crop_for(rect(0.0, pic.y, 50.0, pic.height), pic, 160, 90).unwrap();
        assert_eq!(c, PixelRect { x: 0, y: 0, width: 80, height: 90 });
    }

    #[test]
    fn clamp_keeps_pointer_inside_picture() {
        let pic = rect(10.0, 20.0, 100.0, 50.0);
        assert_eq!(clamp_to_picture((-5.0, 500.0), pic), (10.0, 70.0));
        assert_eq!(clamp_to_picture((50.0, 40.0), pic), (50.0, 40.0));
    }

    #[test]
    fn episode_and_clock_tags_match_dart() {
        assert_eq!(episode_tag(Some("S1 E6 · Ep Name")), "S01E06");
        assert_eq!(episode_tag(Some("S01E06")), "S01E06");
        assert_eq!(episode_tag(Some("s2e4")), "S02E04");
        assert_eq!(episode_tag(Some("E25")), "E25");
        assert_eq!(episode_tag(Some("E5")), "E05");
        assert_eq!(episode_tag(Some("NCOP1")), "NCOP1");
        assert_eq!(episode_tag(Some("")), "");
        assert_eq!(episode_tag(None), "");
        assert_eq!(clock_tag(0.0), "0m00s");
        assert_eq!(clock_tag(5.0), "0m05s");
        assert_eq!(clock_tag(754.0), "12m34s");
        assert_eq!(clock_tag(3723.0), "1h02m03s");
        assert_eq!(clock_tag(-3.0), "0m00s");
    }

    #[test]
    fn screenshot_names_and_safe_names_match_dart() {
        assert_eq!(
            screenshot_name(Some("Frieren"), Some("S01E05"), 754.0),
            "Frieren S01E05 12m34s"
        );
        assert_eq!(screenshot_name(None, None, 5.0), "Starsync 0m05s");
        assert_eq!(screenshot_name(Some("  "), None, 5.0), "Starsync 0m05s");
        assert_eq!(screenshot_name(Some("My Show"), Some("E7 · Ep"), 65.0), "My Show E07 1m05s");
        assert_eq!(safe_file_name("a/b:c*d?e", 150), "a b c d e");
        assert_eq!(safe_file_name("  ..spaced..  ", 150), "spaced");
        assert_eq!(safe_file_name("CON", 150), "_CON");
        assert_eq!(safe_file_name("com1", 150), "_com1");
        assert_eq!(safe_file_name("", 150), "Screenshot");
        assert_eq!(safe_file_name("con.txt", 150), "_con.txt");
        let long = safe_file_name(&"x".repeat(200), 150);
        assert_eq!(long.chars().count(), 150);
    }

    #[test]
    fn unique_paths_number_from_two() {
        let taken = |p: &str| p == "/pics/a.png" || p == "/pics/a (2).png";
        assert_eq!(unique_path("/pics", "a", "png", &taken), "/pics/a (3).png");
        assert_eq!(unique_path("/pics/", "a", "png", &|_| false), "/pics/a.png");
        assert_eq!(unique_path("/pics", "a", "png", &|_| false), "/pics/a.png");
    }

    #[test]
    fn xdg_pictures_dir_rules() {
        // The parser lives in the platform resolver now; its full
        // matrix is pinned in platform::paths tests.
        use crate::platform::paths::xdg_pictures_dir;
        let text = "XDG_DOCUMENTS_DIR=\"$HOME/Documents\"\nXDG_PICTURES_DIR=\"$HOME/Pictures\"\n";
        assert_eq!(xdg_pictures_dir(text, "/home/me"), Some("/home/me/Pictures".to_owned()));
        assert_eq!(xdg_pictures_dir("XDG_PICTURES_DIR=/data/pics/", "/home/me"), Some("/data/pics".to_owned()));
        assert_eq!(
            xdg_pictures_dir("XDG_PICTURES_DIR=\"${HOME}/shots\"", "/home/me"),
            Some("/home/me/shots".to_owned())
        );
        // The home folder itself means "none".
        assert_eq!(xdg_pictures_dir("XDG_PICTURES_DIR=\"$HOME\"", "/home/me"), None);
        assert_eq!(xdg_pictures_dir("XDG_MUSIC_DIR=\"$HOME/Music\"", "/home/me"), None);
    }

    #[test]
    fn shot_keys_match_dart() {
        assert_eq!(shot_key_for(true, false, false, false), Some(ShotKey::Cancel));
        assert_eq!(shot_key_for(false, true, false, false), Some(ShotKey::Pick));
        assert_eq!(shot_key_for(false, false, true, false), Some(ShotKey::Subtitles));
        assert_eq!(shot_key_for(true, true, true, true), None);
        assert_eq!(shot_key_for(false, false, false, false), None);
    }

    #[test]
    fn encode_crops_and_thumbs() {
        // 4x2 frame, red channel = x*40+y.
        let mut rgba = Vec::new();
        for y in 0..2u32 {
            for x in 0..4u32 {
                rgba.extend_from_slice(&[(x * 40 + y) as u8, 0, 0, 255]);
            }
        }
        let frame = FrameData { width: 4, height: 2, rgba: rgba.into() };
        let (png, thumb) = encode_shot(&frame, Some(PixelRect { x: 1, y: 0, width: 2, height: 2 })).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [40, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 1).0, [81, 0, 0, 255]);
        // Thumb kept at full size when already <= 136 (Dart: image as-is).
        let thumb_decoded = image::load_from_memory(&thumb).unwrap();
        assert_eq!((thumb_decoded.width(), thumb_decoded.height()), (2, 2));
        // Whole frame when no crop.
        let (png, _) = encode_shot(&frame, None).unwrap();
        let whole = image::load_from_memory(&png).unwrap();
        assert_eq!((whole.width(), whole.height()), (4, 2));
        // Out-of-bounds crop is an error, not a panic.
        assert!(encode_shot(&frame, Some(PixelRect { x: 3, y: 0, width: 2, height: 2 })).is_err());
    }

    #[test]
    fn preview_worker_decodes_both_variants_and_removes_temporary_files() {
        let writer = ShotWriter::start(None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_owned();
        for (mode, red) in [("video", 20u8), ("subtitles", 70)] {
            image::RgbaImage::from_pixel(3, 2, image::Rgba([red, 0, 0, 255]))
                .save(path.join(format!("{mode}.png"))).unwrap();
        }
        let capture = Capture { dir, name: "test".into(), subtitles: true };
        writer.jobs.as_ref().unwrap().send(ShotJob::Preview(capture, 7)).unwrap();
        let ShotResult::Preview(7, Some(shot)) = writer.results.recv().unwrap() else {
            panic!("missing preview");
        };
        assert_eq!(shot.frame(false).rgba[0], 20);
        assert_eq!(shot.frame(true).rgba[0], 70);
        assert!(!path.exists());
    }

    #[test]
    fn closing_writer_finishes_both_saves_with_distinct_names() {
        let dir = tempfile::tempdir().unwrap();
        let writer = ShotWriter::start(None).unwrap();
        for value in [10, 20] {
            let clean = FrameData { width: 1, height: 1, rgba: vec![value, 0, 0, 255].into() };
            writer.jobs.as_ref().unwrap().send(ShotJob::Save(SaveRequest {
                shot: Shot { clean, subs: None, name: "frame".into() },
                subtitles: false, crop: None, folder: Some(dir.path().to_owned()),
            })).unwrap();
        }
        drop(writer);
        let mut values: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|entry| {
            image::open(entry.unwrap().path()).unwrap().to_rgb8().get_pixel(0, 0)[0]
        }).collect();
        values.sort();
        assert_eq!(values, [10, 20]);
    }

    #[test]
    fn overlay_state_machine_pick_drop_cancel_toggle() {
        let frame = FrameData { width: 100, height: 100, rgba: vec![7u8; 100 * 100 * 4].into() };
        let subs = FrameData { width: 100, height: 100, rgba: vec![9u8; 100 * 100 * 4].into() };
        let mut overlay = ShotOverlayState::new(Shot {
            clean: frame.clone(),
            subs: Some(subs),
            name: "x".to_owned(),
        });
        let reopened = ShotOverlayState::new(overlay.shot.clone());
        for subtitles in [false, true] {
            let original = overlay.shot.frame(subtitles);
            let saved = reopened.shot.frame(subtitles);
            assert!(std::sync::Arc::ptr_eq(&original.rgba, &saved.rgba));
            let pixels = if subtitles { reopened.subs_pixels.as_ref().unwrap() } else { &reopened.clean_pixels };
            assert_eq!(pixels.with_rgba(|_, _, rgba| rgba.as_ptr()), Some(original.rgba.as_ptr()));
        }
        assert!(overlay.subtitles_on, "starts as they were on screen (subs on)");
        overlay.picture = Some(rect(0.0, 0.0, 100.0, 100.0));
        overlay.anchor = Some((10.0, 10.0));
        overlay.end = Some((60.0, 70.0));
        assert_eq!(overlay.live_crop(), Some(PixelRect { x: 10, y: 10, width: 50, height: 60 }));
        overlay.subtitles_on = false;
        assert_eq!(overlay.shown_frame(), &frame);
    }
}
