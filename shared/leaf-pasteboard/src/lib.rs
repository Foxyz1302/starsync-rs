//! Clipboard copies with honest payload sizes, built on Rune `Tx` primitives.
//!
//! The OS clipboard APIs Rune wraps report only success/failure, never how
//! many bytes landed. This crate recovers the missing number by owning the
//! payload bytes itself wherever it can:
//!
//! - text: the string length is the payload size, known before the write;
//! - decoded images: the image is re-encoded to PNG here (Rune's
//!   `Image::to_rgba` pixel readback + the `image` crate's PNG encoder),
//!   the exact encoded length is measured, and the bytes are handed to
//!   `Tx::copy_formats_then` as `image/png`;
//! - files: the file is read on a worker, its MIME type sniffed from magic
//!   bytes, and the original bytes offered at that MIME — the size is the
//!   file size, by construction.
//!
//! Where the bytes cannot be known (Rune's own `copy_image_then` fallback
//! when a re-encode fails or would exceed the format cap, file references
//! that are never read), the outcome reports `bytes: None` instead of
//! inventing a number, and callers adapt their message. The delivered
//! format is likewise reported only when this crate chose it.
//!
//! Async work (large re-encodes, file reads) runs on a Rune `Latest`
//! worker; the owning app state holds a [`Pasteboard`] and calls
//! [`Pasteboard::poll`] from its own poll. At most one encode/read job is
//! pending at a time: a newer request supersedes it and its callback
//! receives `Err(CopyError::Superseded)` on the next poll.

use std::path::PathBuf;

use rune::{ClipboardOffer, CopyError, CopyImageError, Image, Latest, Tx, Waker};

/// Maximum payload one clipboard MIME format may carry, mirroring Rune's
/// `MAX_FORMAT_BYTES` (32 MiB, applied by `ClipboardOffer::mime`). Offers
/// above it are dropped silently by Rune, so this crate checks up front
/// and falls back (images) or fails honestly (files) instead.
pub const MAX_FORMAT_BYTES: usize = 32 * 1024 * 1024;

/// Pixel count at or below which a decoded image is re-encoded inline on
/// the caller's thread. Above it the encode runs on the worker: the
/// `to_rgba` pixel clone of a large image alone is several megabytes.
pub const INLINE_ENCODE_PIXELS: u64 = 1_048_576;

/// What a successful copy actually delivered, as far as this crate knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Plain text (the clipboard holds the string itself).
    Text,
    /// PNG bytes encoded by this crate from decoded pixels.
    EncodedPng,
    /// A file's original bytes at their sniffed MIME type.
    OriginalBytes,
    /// File references (`text/uri-list`); no bytes were read or moved.
    Files,
    /// Rune's own `copy_image` path encoded the image; format set and
    /// byte size are Rune's business, not ours.
    RuneImage,
}

/// The result of a settled copy, as reported to the caller's callback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOutcome {
    /// MIME type actually delivered, when this crate chose it. `None` on
    /// the Rune fallback path, where Rune picks the format set.
    pub mime: Option<&'static str>,
    /// Exact payload size in bytes when this crate held the bytes.
    /// `None` when unknown — never estimated.
    pub bytes: Option<usize>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub delivery: Delivery,
}

impl CopyOutcome {
    fn text(bytes: usize) -> Self {
        Self {
            mime: Some("text/plain;charset=utf-8"),
            bytes: Some(bytes),
            width: None,
            height: None,
            delivery: Delivery::Text,
        }
    }
}

/// One-shot copy completion callback, in Rune's `Tx` handler shape.
pub type CopyCallback<S> =
    Box<dyn FnOnce(&mut S, Result<CopyOutcome, CopyError>, &mut Tx) + 'static>;

/// Sniff a MIME type from leading magic bytes: PNG, JPEG, GIF, WebP,
/// AVIF stills, MP4 and WebM video. `None` when nothing matches.
pub fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some("video/webm");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        match &bytes[8..12] {
            b"avif" | b"avis" => return Some("image/avif"),
            b"isom" | b"iso2" | b"iso5" | b"iso6" | b"mp41" | b"mp42" | b"avc1" | b"dash"
            | b"M4V " | b"mp4v" => return Some("video/mp4"),
            _ => {}
        }
    }
    None
}

/// Whether a sniffed image MIME is a still (or GIF, copied as its first
/// frame): everything except video and unknown payloads.
pub fn is_still_image(mime: &str) -> bool {
    matches!(mime, "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/avif")
}

/// Human byte size: `512 B`, `12.3 KB`, `2.4 MB`. Binary units, one decimal.
pub fn format_bytes(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The toast line for a copied image, from a settled outcome only:
/// `Image copied`, plus ` · WxH` when dimensions are known, plus
/// ` · <size>` when the exact payload size is known.
pub fn image_copied_message(outcome: &CopyOutcome) -> String {
    let mut text = "Image copied".to_owned();
    if let (Some(w), Some(h)) = (outcome.width, outcome.height) {
        text.push_str(&format!(" · {w}×{h}"));
    }
    if let Some(bytes) = outcome.bytes {
        text.push_str(&format!(" · {}", format_bytes(bytes)));
    }
    text
}

/// Encode straight-sRGB RGBA pixels as PNG. Deterministic for fixed
/// input, so the returned length is the exact clipboard payload size.
pub fn encode_png_rgba(
    width: u32,
    height: u32,
    pixels: &[u8],
) -> Result<Vec<u8>, std::io::Error> {
    use image::ImageEncoder as _;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "dims overflow"))?;
    if pixels.len() != expected {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "pixel buffer size does not match dimensions",
        ));
    }
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(pixels, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(out)
}

/// Whether an image of `pixels` total pixels is small enough to encode
/// inline instead of on the worker.
pub fn encode_inline(pixels: u64) -> bool {
    pixels <= INLINE_ENCODE_PIXELS
}

/// How a file's bytes may be delivered to the clipboard. Pure decision,
/// exercised directly in tests; [`Pasteboard::copy_file_bytes`] acts on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilePlan {
    /// Offer the original bytes at this MIME type.
    Direct(&'static str),
    /// Android only: the clipboard accepts still images solely as PNG
    /// through Rune's provider, so a non-PNG still must go through a
    /// decoded `Image` (`copy_image_then`), delivering PNG whose size
    /// this crate cannot know.
    DecodeStill,
    /// No clipboard form exists for this payload on this platform
    /// (Android rejects files-only writes and has no video form).
    Unsupported,
}

/// Decide the delivery plan for file bytes of sniffed `mime` (`None` =
/// unsniffable). Desktop delivers originals; Android delivers PNG stills
/// (original PNG bytes directly, other stills via decode) and nothing else.
pub fn plan_file_delivery(is_android: bool, mime: Option<&'static str>) -> FilePlan {
    if !is_android {
        return FilePlan::Direct(mime.unwrap_or("application/octet-stream"));
    }
    match mime {
        Some("image/png") => FilePlan::Direct("image/png"),
        Some(m) if is_still_image(m) => FilePlan::DecodeStill,
        _ => FilePlan::Unsupported,
    }
}

enum Job {
    Encode(Image),
    ReadFile(PathBuf),
}

enum JobOutput {
    Png(Vec<u8>),
    File(Vec<u8>),
}

struct JobAnswer {
    generation: u64,
    output: Result<JobOutput, String>,
}

enum PendingKind {
    Image { image: Image },
    File { fallback_image: Option<Image> },
}

struct Pending<S> {
    generation: u64,
    kind: PendingKind,
    cb: CopyCallback<S>,
}

/// Stateful clipboard helper generic over the app state `S`. Owns the
/// worker for large encodes and file reads; the app polls it once per
/// poll tick. Text copies, small image encodes and file-reference copies
/// settle without the worker.
pub struct Pasteboard<S: 'static> {
    worker: Latest<JobAnswer>,
    pending: Option<Pending<S>>,
    /// Callbacks of superseded jobs, fired with `Superseded` on next poll.
    stale: Vec<CopyCallback<S>>,
    generation: u64,
}

impl<S: 'static> Default for Pasteboard<S> {
    fn default() -> Self {
        Self {
            worker: Latest::default(),
            pending: None,
            stale: Vec::new(),
            generation: 0,
        }
    }
}

impl<S: 'static> Pasteboard<S> {
    pub fn new(waker: Waker) -> Self {
        let board = Self::default();
        board.set_waker(waker);
        board
    }

    pub fn set_waker(&self, waker: Waker) {
        self.worker.set_waker(waker);
    }

    /// Copy plain text. The outcome's byte count is the string's length.
    pub fn copy_text(&mut self, tx: &mut Tx, text: String, cb: CopyCallback<S>) {
        let outcome = CopyOutcome::text(text.len());
        tx.copy_then(text, move |s: &mut S, res, tx| {
            cb(s, res.map(|()| outcome.clone()), tx);
        });
    }

    /// Copy a decoded image, reporting the exact PNG payload size when
    /// this crate encoded it. Small images encode inline; large ones go
    /// to the worker and settle from [`poll`](Self::poll). Encode
    /// failures, unreadable pixels and over-cap encodes fall back to
    /// Rune's `copy_image_then` with `bytes: None`.
    pub fn copy_image(&mut self, tx: &mut Tx, image: &Image, cb: CopyCallback<S>) {
        let dims = image.size();
        let pixels = dims.map(|[w, h]| w as u64 * h as u64);
        if pixels.is_some_and(encode_inline) {
            if let Some(encoded) = image
                .to_rgba()
                .and_then(|(w, h, rgba)| encode_png_rgba(w, h, &rgba).ok())
            {
                if encoded.len() <= MAX_FORMAT_BYTES {
                    let outcome = CopyOutcome {
                        mime: Some("image/png"),
                        bytes: Some(encoded.len()),
                        width: dims.map(|[w, _]| w),
                        height: dims.map(|[_, h]| h),
                        delivery: Delivery::EncodedPng,
                    };
                    copy_png_then(tx, encoded, outcome, cb);
                    return;
                }
            }
            self.copy_image_rune(tx, image, dims, cb);
            return;
        }
        if pixels.is_none() {
            self.copy_image_rune(tx, image, dims, cb);
            return;
        }
        let generation = self.next_gen();
        self.supersede_pending();
        self.pending = Some(Pending {
            generation,
            kind: PendingKind::Image {
                image: image.clone(),
            },
            cb,
        });
        let job = Job::Encode(image.clone());
        self.worker.request((generation, job), |(generation, job)| JobAnswer {
            generation,
            output: match job {
                Job::Encode(image) => match image.to_rgba() {
                    Some((w, h, rgba)) => encode_png_rgba(w, h, &rgba)
                        .map(JobOutput::Png)
                        .map_err(|e| e.to_string()),
                    None => Err("image pixels unavailable".to_owned()),
                },
                Job::ReadFile(_) => Err("encode job expected".to_owned()),
            },
        });
    }

    /// Copy already-encoded PNG bytes as `image/png`, reporting the
    /// exact payload size. The caller owns the bytes (a screenshot it
    /// just encoded itself); oversize payloads fail the callback
    /// honestly instead of being silently dropped by Rune. Settles
    /// through `Tx::copy_formats_then` like the inline image path.
    pub fn copy_png_bytes(&mut self, tx: &mut Tx, png: Vec<u8>, cb: CopyCallback<S>) {
        if png.len() > MAX_FORMAT_BYTES {
            // Nothing is queued and the clipboard stays untouched;
            // the failure settles on the next poll through the stale
            // lane (one settle per copy, like every other path).
            self.stale.push(Box::new(move |s: &mut S, _res, tx| {
                cb(
                    s,
                    Err(CopyError::Failed(
                        "PNG exceeds the clipboard size limit".to_owned(),
                    )),
                    tx,
                );
            }));
            return;
        }
        let outcome = CopyOutcome {
            mime: Some("image/png"),
            bytes: Some(png.len()),
            width: None,
            height: None,
            delivery: Delivery::EncodedPng,
        };
        copy_png_then(tx, png, outcome, cb);
    }

    /// Copy a file's original bytes at their sniffed MIME type, read on
    /// the worker. `fallback_image` is the already-decoded image of the
    /// same post when the caller has one: on Android a non-PNG still can
    /// only be delivered as PNG through Rune's image path, which needs
    /// it. Settles from [`poll`](Self::poll).
    pub fn copy_file_bytes(
        &mut self,
        path: PathBuf,
        fallback_image: Option<Image>,
        cb: CopyCallback<S>,
    ) {
        let generation = self.next_gen();
        self.supersede_pending();
        self.pending = Some(Pending {
            generation,
            kind: PendingKind::File { fallback_image },
            cb,
        });
        let job = Job::ReadFile(path);
        self.worker.request((generation, job), |(generation, job)| JobAnswer {
            generation,
            output: match job {
                // Bounded read (take, never fs::read): a clipboard
                // payload past the format cap can only fail honestly
                // downstream, and an unbounded read of a huge file
                // would allocate without limit first.
                Job::ReadFile(path) => read_bounded(&path).map(JobOutput::File),
                Job::Encode(_) => Err("read job expected".to_owned()),
            },
        });
    }

    /// Copy file references (no bytes read). Desktop offers
    /// `text/uri-list`; Android has no file-reference clipboard form, so
    /// the `file://` URLs are copied as text instead, and the outcome
    /// says so. File-reference outcomes carry `bytes: None` on desktop.
    pub fn copy_files(&mut self, tx: &mut Tx, paths: Vec<PathBuf>, cb: CopyCallback<S>) {
        #[cfg(target_os = "android")]
        {
            let text = paths
                .iter()
                .map(|p| format!("file://{}", p.display()))
                .collect::<Vec<_>>()
                .join("\n");
            self.copy_text(tx, text, cb);
        }
        #[cfg(not(target_os = "android"))]
        {
            let offer = ClipboardOffer::new().files(paths);
            let outcome = CopyOutcome {
                mime: Some("text/uri-list"),
                bytes: None,
                width: None,
                height: None,
                delivery: Delivery::Files,
            };
            tx.copy_formats_then(offer, move |s: &mut S, res, tx| {
                cb(s, res.map(|()| outcome.clone()), tx);
            });
        }
    }

    /// Settle finished worker jobs and superseded callbacks. Returns
    /// true when anything settled, so the caller's poll reports a change.
    pub fn poll(&mut self, state: &mut S, tx: &mut Tx) -> bool {
        let mut changed = false;
        for cb in std::mem::take(&mut self.stale) {
            cb(state, Err(CopyError::Superseded), tx);
            changed = true;
        }
        let Some(answer) = self.worker.take() else {
            return changed;
        };
        let Some(pending) = self.pending.take() else {
            return changed;
        };
        if answer.generation != pending.generation {
            // A superseded job's answer landed after a newer request was
            // queued (its callback already fired as superseded): put the
            // live pending job back and drop the stale answer.
            self.pending = Some(pending);
            return changed;
        }
        changed = true;
        let Pending { kind, cb, .. } = pending;
        match (kind, answer.output) {
            (PendingKind::Image { image }, Ok(JobOutput::Png(bytes)))
                if bytes.len() <= MAX_FORMAT_BYTES =>
            {
                let dims = image.size();
                let outcome = CopyOutcome {
                    mime: Some("image/png"),
                    bytes: Some(bytes.len()),
                    width: dims.map(|[w, _]| w),
                    height: dims.map(|[_, h]| h),
                    delivery: Delivery::EncodedPng,
                };
                copy_png_then(tx, bytes, outcome, cb);
            }
            (PendingKind::Image { image }, _) => {
                // Encode failed (or the answer kind mismatched): Rune's
                // own image path is the fallback; size stays unknown.
                let dims = image.size();
                self.copy_image_rune(tx, &image, dims, cb);
            }
            (PendingKind::File { fallback_image }, Ok(JobOutput::File(bytes))) => {
                self.deliver_file_bytes(state, tx, bytes, fallback_image, cb);
            }
            (PendingKind::File { .. }, Err(msg)) => {
                cb(state, Err(CopyError::Failed(msg)), tx);
            }
            (PendingKind::File { .. }, Ok(JobOutput::Png(_))) => {
                cb(
                    state,
                    Err(CopyError::Failed("clipboard job mismatch".to_owned())),
                    tx,
                );
            }
        }
        changed
    }

    fn deliver_file_bytes(
        &self,
        state: &mut S,
        tx: &mut Tx,
        bytes: Vec<u8>,
        fallback_image: Option<Image>,
        cb: CopyCallback<S>,
    ) {
        let mime = sniff_mime(&bytes);
        match plan_file_delivery(cfg!(target_os = "android"), mime) {
            FilePlan::Direct(mime) => {
                if bytes.len() > MAX_FORMAT_BYTES {
                    // ClipboardOffer would silently drop the format;
                    // failing here keeps the clipboard untouched.
                    cb(
                        state,
                        Err(CopyError::Failed(
                            "file exceeds the 32 MiB clipboard limit".to_owned(),
                        )),
                        tx,
                    );
                    return;
                }
                let outcome = CopyOutcome {
                    mime: Some(mime),
                    bytes: Some(bytes.len()),
                    width: None,
                    height: None,
                    delivery: Delivery::OriginalBytes,
                };
                tx.copy_formats_then(
                    ClipboardOffer::new().mime(mime, bytes),
                    move |s: &mut S, res, tx| {
                        cb(s, res.map(|()| outcome.clone()), tx);
                    },
                );
            }
            FilePlan::DecodeStill => match fallback_image {
                Some(image) => {
                    let dims = image.size();
                    self.copy_image_rune(tx, &image, dims, cb);
                }
                None => {
                    cb(
                        state,
                        Err(CopyError::Failed(
                            "Android clipboard accepts still images as PNG only; \
                             copy the decoded image instead"
                                .to_owned(),
                        )),
                        tx,
                    );
                }
            },
            FilePlan::Unsupported => {
                cb(
                    state,
                    Err(CopyError::Failed(
                        "this payload has no Android clipboard form".to_owned(),
                    )),
                    tx,
                );
            }
        }
    }

    fn copy_image_rune(
        &self,
        tx: &mut Tx,
        image: &Image,
        dims: Option<[u32; 2]>,
        cb: CopyCallback<S>,
    ) {
        let base = CopyOutcome {
            mime: None,
            bytes: None,
            width: dims.map(|[w, _]| w),
            height: dims.map(|[_, h]| h),
            delivery: Delivery::RuneImage,
        };
        tx.copy_image_then(image, move |s: &mut S, res, tx| {
            cb(
                s,
                res.map(|()| base.clone()).map_err(map_image_error),
                tx,
            );
        });
    }

    fn next_gen(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.generation
    }

    fn supersede_pending(&mut self) {
        if let Some(old) = self.pending.take() {
            self.stale.push(old.cb);
        }
    }
}

/// Read at most one byte past the format cap (the caller then fails
/// oversize payloads with the clipboard untouched, as before).
fn read_bounded(path: &PathBuf) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take((MAX_FORMAT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(bytes)
}

fn copy_png_then<S: 'static>(tx: &mut Tx, bytes: Vec<u8>, outcome: CopyOutcome, cb: CopyCallback<S>) {
    tx.copy_formats_then(
        ClipboardOffer::new().mime("image/png", bytes),
        move |s: &mut S, res, tx| {
            cb(s, res.map(|()| outcome.clone()), tx);
        },
    );
}

fn map_image_error(err: CopyImageError) -> CopyError {
    match err {
        CopyImageError::NotReady => CopyError::Failed("image is still loading".to_owned()),
        CopyImageError::DecodeFailed(e) => CopyError::Failed(format!("image decode failed: {e}")),
        CopyImageError::TooLarge => {
            CopyError::Failed("image exceeds the clipboard size limit".to_owned())
        }
        CopyImageError::Superseded => CopyError::Superseded,
        CopyImageError::Failed(msg) => CopyError::Failed(msg),
        other => CopyError::Failed(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(bytes: &[u8]) -> Vec<u8> {
        let mut v = bytes.to_vec();
        v.resize(32, 0);
        v
    }

    #[test]
    fn sniff_table_covers_stills_and_videos() {
        assert_eq!(sniff_mime(&header(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a])), Some("image/png"));
        assert_eq!(sniff_mime(&header(&[0xff, 0xd8, 0xff, 0xe0])), Some("image/jpeg"));
        assert_eq!(sniff_mime(&header(b"GIF89a")), Some("image/gif"));
        assert_eq!(sniff_mime(&header(b"GIF87a")), Some("image/gif"));
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&[0u8; 4]);
        webp.extend_from_slice(b"WEBP");
        assert_eq!(sniff_mime(&webp), Some("image/webp"));
        let mut avif = vec![0u8; 4];
        avif.extend_from_slice(b"ftyp");
        avif.extend_from_slice(b"avif");
        assert_eq!(sniff_mime(&avif), Some("image/avif"));
        let mut mp4 = vec![0u8; 4];
        mp4.extend_from_slice(b"ftyp");
        mp4.extend_from_slice(b"avc1");
        assert_eq!(sniff_mime(&mp4), Some("video/mp4"));
        assert_eq!(sniff_mime(&header(&[0x1a, 0x45, 0xdf, 0xa3])), Some("video/webm"));
        assert_eq!(sniff_mime(&header(b"NOPE")), None);
        assert_eq!(sniff_mime(&[]), None);
        assert_eq!(sniff_mime(&[0x89, b'P']), None);
    }

    #[test]
    fn format_bytes_table() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(2_500_000), "2.4 MB");
        assert_eq!(format_bytes(32 * 1024 * 1024), "32.0 MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0 GB");
    }

    #[test]
    fn message_includes_only_known_parts() {
        let base = CopyOutcome {
            mime: Some("image/png"),
            bytes: None,
            width: None,
            height: None,
            delivery: Delivery::EncodedPng,
        };
        assert_eq!(image_copied_message(&base), "Image copied");
        assert_eq!(
            image_copied_message(&CopyOutcome { width: Some(3840), height: Some(2160), ..base.clone() }),
            "Image copied · 3840×2160"
        );
        assert_eq!(
            image_copied_message(&CopyOutcome { bytes: Some(2_500_000), ..base.clone() }),
            "Image copied · 2.4 MB"
        );
        assert_eq!(
            image_copied_message(&CopyOutcome {
                width: Some(3840),
                height: Some(2160),
                bytes: Some(2_500_000),
                ..base
            }),
            "Image copied · 3840×2160 · 2.4 MB"
        );
    }

    #[test]
    fn encode_png_round_trips_and_measures_exactly() {
        use image::ImageDecoder as _;
        let (w, h) = (3u32, 2u32);
        let pixels: Vec<u8> = (0..(w * h * 4) as u8).collect();
        let encoded = encode_png_rgba(w, h, &pixels).expect("png encode");
        assert!(encoded.starts_with(&[0x89, b'P', b'N', b'G']));
        assert_eq!(sniff_mime(&encoded), Some("image/png"));

        // Decode back: the delivered payload is exactly these pixels.
        let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(&encoded))
            .expect("png decode");
        assert_eq!(decoder.dimensions(), (w, h));
        let mut buf = vec![0u8; (w * h * 4) as usize];
        decoder.read_image(&mut buf).expect("png read");
        assert_eq!(buf, pixels);

        // The outcome built from the same encode reports the same length.
        let outcome = CopyOutcome {
            mime: Some("image/png"),
            bytes: Some(encoded.len()),
            width: Some(w),
            height: Some(h),
            delivery: Delivery::EncodedPng,
        };
        assert_eq!(outcome.bytes, Some(encoded.len()));
        assert_eq!(
            image_copied_message(&outcome),
            format!("Image copied · 3×2 · {}", format_bytes(encoded.len()))
        );

        // Deterministic: re-encoding yields the identical byte count.
        assert_eq!(encode_png_rgba(w, h, &pixels).expect("re-encode").len(), encoded.len());
        // Bad buffers are rejected, never silently padded.
        assert!(encode_png_rgba(w, h, &pixels[..4]).is_err());
    }

    #[test]
    fn inline_threshold_decision() {
        assert!(encode_inline(0));
        assert!(encode_inline(INLINE_ENCODE_PIXELS));
        assert!(!encode_inline(INLINE_ENCODE_PIXELS + 1));
        assert!(!encode_inline(u64::MAX));
    }

    #[test]
    fn file_plan_matrix() {
        // Desktop delivers originals at their sniffed type.
        assert_eq!(plan_file_delivery(false, Some("image/jpeg")), FilePlan::Direct("image/jpeg"));
        assert_eq!(plan_file_delivery(false, Some("video/mp4")), FilePlan::Direct("video/mp4"));
        assert_eq!(
            plan_file_delivery(false, None),
            FilePlan::Direct("application/octet-stream")
        );
        // Android: original PNG bytes directly...
        assert_eq!(plan_file_delivery(true, Some("image/png")), FilePlan::Direct("image/png"));
        // ...other stills only via a decoded PNG re-encode...
        for mime in ["image/jpeg", "image/gif", "image/webp", "image/avif"] {
            assert_eq!(plan_file_delivery(true, Some(mime)), FilePlan::DecodeStill, "{mime}");
        }
        // ...and nothing else (files-only writes fail on Android).
        assert_eq!(plan_file_delivery(true, Some("video/mp4")), FilePlan::Unsupported);
        assert_eq!(plan_file_delivery(true, None), FilePlan::Unsupported);
    }

    #[test]
    fn copy_image_outcome_bytes_match_queued_png_payload() {
        use rune::{Cx, El, Env, ImageCache, Runtime, el};

        struct App {
            pasteboard: Pasteboard<App>,
            message: Option<String>,
            outcome: Option<CopyOutcome>,
        }

        impl App {
            fn poll_pasteboard(&mut self, tx: &mut Tx) -> bool {
                let mut pb = std::mem::replace(&mut self.pasteboard, Pasteboard::default());
                let changed = pb.poll(self, tx);
                self.pasteboard = pb;
                changed
            }
        }

        fn view(_app: &App, _cx: &mut Cx<App>) -> El {
            el().size(10.0, 10.0)
        }

        fn poll(app: &mut App, _now: f64, tx: &mut Tx) -> bool {
            app.poll_pasteboard(tx)
        }

        let cache = ImageCache::new(std::sync::Arc::new(|| {}));
        let pixels = vec![255, 0, 0, 255, 0, 255, 0, 255];
        let image = cache.rgba(2, 1, pixels.clone());
        image.wait().expect("synthetic image decodes");
        let expected = encode_png_rgba(2, 1, &pixels).expect("reference encode");

        let mut rt = Runtime::new(
            App {
                pasteboard: Pasteboard::default(),
                message: None,
                outcome: None,
            },
            view,
            (100.0, 100.0),
            Env::new(true, 1.0),
        );
        rt.poll = Some(poll);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        rt.update(|app, tx| {
            app.pasteboard.copy_image(
                tx,
                &image,
                Box::new(|s, res, _tx| match res {
                    Ok(outcome) => {
                        s.message = Some(image_copied_message(&outcome));
                        s.outcome = Some(outcome);
                    }
                    Err(e) => s.message = Some(format!("failed: {e}")),
                }),
            );
        });
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);

        let write = rt
            .take_copy_request()
            .expect("copy_image queues a clipboard write");
        let payload = write
            .clipboard_offer()
            .and_then(|offer| offer.resolve("image/png"))
            .expect("the queued offer carries image/png");
        assert_eq!(
            payload.len(),
            expected.len(),
            "the queued PNG payload is exactly the bytes we measured"
        );
        assert_eq!(payload, expected, "and byte-identical to the reference encode");
        let copy_id = write.id().expect("completion id");
        assert!(rt.complete_copy(copy_id, Ok(())));
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);

        let outcome = rt.state.outcome.as_ref().expect("outcome delivered");
        assert_eq!(outcome.bytes, Some(payload.len()));
        assert_eq!(outcome.mime, Some("image/png"));
        assert_eq!(outcome.delivery, Delivery::EncodedPng);
        assert_eq!(
            rt.state.message.as_deref(),
            Some(format!("Image copied · 2×1 · {}", format_bytes(expected.len())).as_str())
        );
    }

    #[test]
    fn copy_file_bytes_delivers_original_bytes_through_poll() {
        use rune::{Cx, El, Env, Runtime, el};

        struct App {
            pasteboard: Pasteboard<App>,
            outcome: Option<CopyOutcome>,
            error: Option<String>,
        }

        impl App {
            fn poll_pasteboard(&mut self, tx: &mut Tx) -> bool {
                let mut pb = std::mem::replace(&mut self.pasteboard, Pasteboard::default());
                let changed = pb.poll(self, tx);
                self.pasteboard = pb;
                changed
            }
        }

        fn view(_app: &App, _cx: &mut Cx<App>) -> El {
            el().size(10.0, 10.0)
        }

        fn poll(app: &mut App, _now: f64, tx: &mut Tx) -> bool {
            app.poll_pasteboard(tx)
        }

        // A synthetic "JPEG": sniffable header + filler.
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0];
        bytes.extend(std::iter::repeat_n(7u8, 500));
        let path = std::env::temp_dir().join(format!(
            "leaf-pasteboard-test-{}.jpg",
            std::process::id()
        ));
        std::fs::write(&path, &bytes).expect("write fixture");
        let cleanup = path.clone();

        let mut rt = Runtime::new(
            App {
                pasteboard: Pasteboard::default(),
                outcome: None,
                error: None,
            },
            view,
            (100.0, 100.0),
            Env::new(true, 1.0),
        );
        rt.poll = Some(poll);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        rt.update(|app, _tx| {
            app.pasteboard.copy_file_bytes(
                path.clone(),
                None,
                Box::new(|s, res, _tx| match res {
                    Ok(outcome) => s.outcome = Some(outcome),
                    Err(e) => s.error = Some(e.to_string()),
                }),
            );
        });

        // The worker read settles over poll; the write request appears
        // once poll issues it.
        let mut payload = None;
        let mut copy_id = None;
        for _ in 0..200 {
            rt.frame(1.0 / 60.0);
            if let Some(write) = rt.take_copy_request() {
                payload = write
                    .clipboard_offer()
                    .and_then(|offer| offer.resolve("image/jpeg"));
                copy_id = write.id();
                break;
            }
        }
        let payload = payload.expect("file copy queues an image/jpeg offer");
        assert_eq!(payload, bytes, "original file bytes are delivered untouched");
        assert!(rt.complete_copy(copy_id.expect("completion id"), Ok(())));
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);

        let _ = std::fs::remove_file(&cleanup);
        assert!(rt.state.error.is_none(), "no error: {:?}", rt.state.error);
        let outcome = rt.state.outcome.as_ref().expect("outcome delivered");
        assert_eq!(outcome.bytes, Some(bytes.len()));
        assert_eq!(outcome.mime, Some("image/jpeg"));
        assert_eq!(outcome.delivery, Delivery::OriginalBytes);
    }

    #[test]
    fn text_outcome_reports_string_length() {
        let outcome = CopyOutcome::text("héllo".len());
        assert_eq!(outcome.bytes, Some(6), "byte length, not char count");
        assert_eq!(outcome.mime, Some("text/plain;charset=utf-8"));
        assert_eq!(outcome.delivery, Delivery::Text);
    }
}
