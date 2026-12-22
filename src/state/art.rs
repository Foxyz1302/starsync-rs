//! Media art by content hash (Dart `ArtCache`/`PictureCache`
//! avatar_cache.dart route `i`, and the sender side `_sendArt`/
//! `_maybeSendArt` in session_coordinator.dart):
//!
//! - Receive: `state.media.art` carries `{poster, banner}` content
//!   hashes (and queue items carry a `thumb` hash). Bytes are
//!   fetched from the dialled server at `/i/default/<token>/<hash>`
//!   on the art fetcher thread, decoded scaled through the same
//!   `ImageCache` path as library posters, kept bounded (Dart
//!   `keep: 8`, non-live evicted first), failures retried after
//!   10 s. Everyone (guests included) does this.
//! - Send: the confirmed swapper resolves Jellyfin and matched file
//!   art in `series`. Web thumbnails, queue pictures, item URLs and
//!   local frames also work when no series artwork is available.

pub(crate) mod series;
pub(super) mod upload;

use std::collections::{HashMap, HashSet};

use starsync_core::{ArtMessage, ClientMsg, ImageType, JellyfinItem};

use crate::jellyfin::client::JellyfinClient;
use crate::state::State;

/// Dart `ArtCache(keep: 8)`.
pub(crate) const ART_KEEP: usize = 8;
/// Dart `PictureCache._retryAfter`.
pub(crate) const ART_RETRY_MS: i64 = 10_000;
/// Longest physical side the full-window StartCard backdrop decode
/// may hold (matches the sender's 2560 banner ladder; bounds the
/// ART_KEEP-entry cache).
pub(crate) const ART_MAX_BACKDROP_SIDE: f32 = 2560.0;
/// Largest StartCard cover box (vh*0.26 clamped to 240pt / 1.5 wide)
/// that a poster/queue thumbnail can draw into; other art uses the
/// small exact cover box instead of the backdrop budget.
pub(crate) const ART_COVER_BOX: [f32; 2] = [160.0, 240.0];

/// Decode a room banner bytes for the StartCard backdrop box
/// [box_pt] at device [scale] using `load_resized(Fill)` at exact
/// physical box dimensions, capped on scale so larger-than-2560
/// physical windows stay bounded and never upscaled past the source.
pub(crate) fn decode_art_backdrop(
    cache: &rune::ImageCache,
    bytes: impl Into<std::sync::Arc<[u8]>>,
    box_pt: (f32, f32),
    scale: f32,
) -> rune::Image {
    let scale = scale.max(1.0);
    if box_pt.0 > 0.0 && box_pt.1 > 0.0 {
        let physical_max = (box_pt.0 * scale).max(box_pt.1 * scale);
        let fit_scale = if physical_max > ART_MAX_BACKDROP_SIDE {
            scale * (ART_MAX_BACKDROP_SIDE / physical_max)
        } else {
            scale
        };
        cache.load_resized(
            bytes,
            [box_pt.0, box_pt.1],
            fit_scale.max(0.01),
            rune::SurfaceFit::Fill,
        )
    } else {
        let cap = (1280.0 * scale).min(ART_MAX_BACKDROP_SIDE);
        cache.load_scaled(bytes, cap, 1.0)
    }
}

/// Decode poster/queue art for the small covers (`ART_COVER_BOX` at
/// [scale]); bounded to the cover box / source without upscaling.
pub(crate) fn decode_art_cover(
    cache: &rune::ImageCache,
    bytes: impl Into<std::sync::Arc<[u8]>>,
    scale: f32,
) -> rune::Image {
    cache.load_resized(
        bytes,
        ART_COVER_BOX,
        scale.max(1.0),
        rune::SurfaceFit::Fill,
    )
}

/// `/i/default/<token>/<hash>` on the dialled host (the avatar URL
/// shape with route `i`, avatar_cache.dart:16-18,34-42).
pub fn art_url(host: &str, port: u16, token: &str, hash: &str) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    format!("http://{host}:{port}/i/default/{token}/{hash}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArtSlot {
    Poster,
    Banner,
    /// One fetch fills both slots (a web thumbnail / given bytes).
    Both,
}

#[derive(Debug, Clone)]
pub(crate) enum ArtKind {
    /// Jellyfin image URLs resolved at swap time (own account).
    Urls { poster: Option<String>, banner: Option<String> },
    /// A web page's thumbnail URL (poster = banner = its bytes).
    ThumbUrl(String),
    /// A pasted page link: thumbnail from the opener's resolved
    /// media when it lands.
    LinkPage(String),
    /// A local file: its cached thumbnail jpeg bytes.
    FilePath(String),
    /// Already-have bytes (a queue item's thumb).
    Given(Vec<u8>),
}

#[derive(Debug, Clone)]
pub(crate) struct PendingArt {
    /// `mediaId` at swap time (Dart `_pendingArt.after`).
    pub after: i64,
    pub kind: ArtKind,
    /// Set once the state shows our swap landed.
    pub triggered: Option<i64>,
}

impl PendingArt {
    pub fn new(after: i64, kind: ArtKind) -> Self {
        Self { after, kind, triggered: None }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ArtSendAccum {
    pub poster: Option<Vec<u8>>,
    pub banner: Option<Vec<u8>>,
    pub missing: u32,
}

/// Our own Jellyfin swap whose art needs an item fetch first (queue
/// swaps, restart restore: no item at hand at swap time; Dart
/// `jellyfinArt` fetches it in `_sendArt`).
#[derive(Debug, Clone)]
pub(crate) struct JfArtFetch {
    pub generation: u64,
    pub server_id: String,
    pub media_id: i64,
    pub own_id: String,
}

/// Enforce the per-slot wire limits on the fetch worker.
pub(super) fn fit_upload(bytes: Vec<u8>, slot: ArtSlot) -> Option<Vec<u8>> {
    let banner = slot == ArtSlot::Banner;
    let cap = if banner {
        starsync_core::constants::MAX_BANNER_BYTES
    } else {
        starsync_core::constants::MAX_POSTER_BYTES
    };
    if bytes.len() <= cap as usize {
        Some(bytes)
    } else {
        series::picture(&bytes, banner)
    }
}

/// Dart `_shrinkThumbnail`: shrink to a JPEG under the poster cap
/// (widths 1280/960/640, quality 82); None when undecodable. Runs
/// on the upload worker or the queue metadata worker.
pub(crate) fn shrink_thumb(bytes: &[u8]) -> Option<Vec<u8>> {
    use image::ImageEncoder as _;
    if bytes.len() <= starsync_core::constants::MAX_POSTER_BYTES as usize {
        return Some(bytes.to_vec());
    }
    let decoded = image::load_from_memory(bytes).ok()?;
    for width in [1280u32, 960, 640] {
        let small = if decoded.width() > width {
            decoded.resize(width, u32::MAX, image::imageops::FilterType::Triangle)
        } else {
            decoded.clone()
        };
        let mut out = Vec::new();
        let rgb = small.to_rgb8();
        if image::codecs::jpeg::JpegEncoder::new(&mut out)
            .encode_image(&rgb)
            .is_err()
        {
            continue;
        }
        if out.len() <= starsync_core::constants::MAX_POSTER_BYTES as usize {
            return Some(out);
        }
    }
    None
}

impl State {
    /// The decoded art image for [hash], if landed and usable
    /// (the library `poster()` rule).
    pub(crate) fn art_image(&self, hash: &str) -> Option<&rune::Image> {
        self.art_images
            .get(hash)
            .filter(|img| img.is_ready() && img.error().is_none())
    }

    // Only the announced successor can consume a second backdrop.
    fn start_art(&self) -> impl Iterator<Item = (&str, &str)> {
        self.sync.as_ref().and_then(|side| side.coord.last_state()).into_iter()
            .flat_map(|state| {
                let next = state.advance.as_ref().and_then(|advance| {
                    state.queue.first().filter(|item| item.id == advance.id)
                });
                state.media.iter().chain(next.map(|item| &item.media))
            })
            .filter_map(|media| media.art.as_ref())
            .map(|art| {
                let hash = |key: &str| art.get(key).and_then(|v| v.as_str()).unwrap_or("");
                (hash("poster"), hash("banner"))
            })
    }

    fn live_art_refs(&self) -> impl Iterator<Item = &str> {
        let queued = self.sync.as_ref().and_then(|side| side.coord.last_state())
            .into_iter().flat_map(|state| &state.queue).map(|item| item.thumb.as_str());
        self.start_art().flat_map(|(poster, banner)| [poster, banner])
            .chain(queued).filter(|hash| !hash.is_empty())
    }

    fn live_art_hashes(&self) -> HashSet<String> {
        self.live_art_refs().map(str::to_owned).collect()
    }

    fn missing_art(&self, now_ms: i64) -> HashSet<String> {
        // A fully cached poll borrows every hash and allocates nothing.
        let mut missing = HashSet::new();
        for hash in self.live_art_refs() {
            if self.art_images.contains_key(hash)
                || self.art_failed_at.get(hash).is_some_and(|t| now_ms - *t < ART_RETRY_MS)
                || self.art_recv_hashes.contains(hash)
                || missing.contains(hash)
            {
                continue;
            }
            missing.insert(hash.to_owned());
        }
        missing
    }

    /// Insert landed art bytes: decode scaled (bounded memory),
    /// stash raw bytes for send-side reuse, evict beyond the keep
    /// bound oldest-first among non-live hashes.
    fn insert_art(&mut self, hash: String, bytes: Vec<u8>, scale: f32) {
        if let Some(cache) = &self.image_cache {
            let backdrop = self.start_art().any(|(poster, banner)| {
                hash == if banner.is_empty() { poster } else { banner }
            });
            let image = if backdrop {
                decode_art_backdrop(cache, bytes.clone(), self.video_size, scale)
            } else {
                decode_art_cover(cache, bytes.clone(), scale)
            };
            if !self.art_images.contains_key(&hash) {
                self.art_order.push_back(hash.clone());
            }
            self.note_image_shown(&image);
            self.art_images.insert(hash.clone(), image);
            self.art_bytes.insert(hash, bytes);
        }
        if self.art_images.len() > ART_KEEP {
            let live = self.live_art_hashes();
            while self.art_images.len() > ART_KEEP {
                let Some(index) = self.art_order.iter().position(|key| !live.contains(key)) else {
                    break; // All remaining entries are visible or queued.
                };
                let old = self.art_order.remove(index).expect("position in art order");
                self.art_images.remove(&old);
                self.art_bytes.remove(&old);
            }
        }
    }

    /// Per-poll art work: land fetcher results, drive the send
    /// side, and queue receive fetches for wanted hashes.
    /// Returns true on any visible change.
    pub(crate) fn poll_art(&mut self, scale: f32) -> bool {
        let mut changed = false;
        let now_ms = crate::sync::now_ms();
        if let Some(fetcher) = &self.art_fetcher {
            for (generation, result) in fetcher.drain() {
                if let Some(hash) = self.art_recv_inflight.remove(&generation) {
                    self.art_recv_hashes.remove(&hash);
                    match result {
                        Ok(bytes) if !bytes.is_empty() => {
                            self.art_failed_at.remove(&hash);
                            self.insert_art(hash, bytes, scale);
                            changed = true;
                        }
                        _ => {
                            self.art_failed_at.insert(hash, now_ms);
                        }
                    }
                } else if let Some((media_id, slot)) = self.art_send_jobs.remove(&generation) {
                    self.land_send_bytes(media_id, slot, result.ok());
                }
            }
        }
        changed |= self.poll_series_art();
        changed |= self.poll_art_send();
        self.poll_jf_own_art();
        self.poll_art_upload();
        changed |= self.reuse_sent_art(scale);
        changed |= self.request_art(now_ms);
        changed
    }

    /// Start the Jellyfin item fetch for an own swap's art when no
    /// pending job or state art covered it. Runs after
    /// `poll_art_send`, so a direct swap-site `Urls`/other pending
    /// art marks the swap handled first.
    fn poll_jf_own_art(&mut self) {
        let current = {
            let Some(side) = &self.sync else { return };
            let own_id = side.coord.own_member_id().to_owned();
            if own_id.is_empty() {
                return;
            }
            let Some(state) = side.coord.last_state() else { return };
            let media_id = state.media_id;
            let Some(media) = &state.media else { return };
            let Some(ref_) = &media.jellyfin else { return };
            if media.swap_by.as_deref() != Some(own_id.as_str()) {
                return;
            }
            let has_art = media.art.as_ref().is_some_and(|art| {
                ["poster", "banner"].iter().any(|key| {
                    art.get(*key)
                        .and_then(|v| v.as_str())
                        .is_some_and(|hash| !hash.is_empty())
                })
            });
            (own_id, media_id, ref_.server_id.clone(), ref_.item_id.clone(), has_art)
        };
        let (own_id, media_id, server_id, item_id, has_art) = current;
        if self.series_art.as_ref().is_some_and(|job| job.id == media_id) {
            return;
        }
        if self
            .jf_art_handled
            .as_ref()
            .is_some_and(|(id, mid)| id == &own_id && *mid == media_id)
        {
            return;
        }
        self.jf_art_handled = Some((own_id.clone(), media_id));
        if has_art {
            return;
        }
        let Some(service) = self.jellyfin_service.clone() else { return };
        let Some(snap) = self.account_snap(&server_id) else { return };
        self.jf_link_seq += 1;
        let generation = self.jf_link_seq;
        service.start_fetch_item(generation, snap, &item_id);
        self.jf_art_fetch = Some(JfArtFetch { generation, server_id, media_id, own_id });
    }

    /// The item fetch for an own swap's Jellyfin art landed: build
    /// the series-poster/banner URLs and start sending if our swap is
    /// still the current media.
    pub(crate) fn finish_jf_art_item(
        &mut self,
        generation: u64,
        result: Result<starsync_core::JellyfinItem, crate::jellyfin::client::JellyfinError>,
    ) {
        let Some(fetch) = self.jf_art_fetch.take() else { return };
        if fetch.generation != generation {
            self.jf_art_fetch = Some(fetch);
            return;
        }
        let Ok(item) = result else { return };
        let still_ours = self
            .sync
            .as_ref()
            .and_then(|side| side.coord.last_state())
            .is_some_and(|state| {
                state.media_id == fetch.media_id
                    && state.media.as_ref().is_some_and(|media| {
                        media.jellyfin.is_some()
                            && media.swap_by.as_deref() == Some(fetch.own_id.as_str())
                    })
            });
        if !still_ours {
            return;
        }
        if let Some((poster, banner)) = self.jellyfin_art_urls(&fetch.server_id, &item) {
            self.begin_urls_send(fetch.media_id, poster, banner);
        }
    }

    /// Queue receive fetches for hashes the state wants but the
    /// cache lacks (Dart `PictureCache._want`).
    fn request_art(&mut self, now_ms: i64) -> bool {
        let Some(fetcher) = &self.art_fetcher else { return false };
        let Some(side) = &self.sync else { return false };
        let Some(params) = side.conn.params() else { return false };
        let token = side.coord.own_token();
        if token.is_empty() {
            return false;
        }
        let mut changed = false;
        for hash in self.missing_art(now_ms) {
            self.art_gen += 1;
            let generation = self.art_gen;
            self.art_recv_inflight.insert(generation, hash.clone());
            self.art_recv_hashes.insert(hash.clone());
            fetcher.fetch(generation, &art_url(&params.host, params.port, token, &hash));
            changed = true;
        }
        changed
    }

    /// One send fetch landed (or failed): accumulate slots, and
    /// when the last slot resolves send the Art message (only if
    /// at least one picture exists, as Dart's `_sendArt`).
    fn land_send_bytes(&mut self, media_id: i64, slot: ArtSlot, bytes: Option<Vec<u8>>) {
        let Some(accum) = self.art_send_accum.get_mut(&media_id) else { return };
        match slot {
            ArtSlot::Poster => accum.poster = bytes,
            ArtSlot::Banner => accum.banner = bytes,
            ArtSlot::Both => {
                self.art_send_accum.remove(&media_id);
                if let Some(image) = bytes {
                    self.queue_art_upload(media_id, upload::Images::Shared(image));
                }
                return;
            }
        }
        accum.missing = accum.missing.saturating_sub(1);
        if accum.missing > 0 {
            return;
        }
        let accum = self.art_send_accum.remove(&media_id).unwrap_or_default();
        if accum.poster.is_none() && accum.banner.is_none() {
            return;
        }
        self.send_art_pair(media_id, accum.poster, accum.banner);
    }

    fn send_art_pair(&mut self, media_id: i64, poster: Option<Vec<u8>>, banner: Option<Vec<u8>>) {
        self.queue_art_upload(media_id, upload::Images::Pair(poster, banner));
    }

    fn queue_art_upload(&mut self, media_id: i64, images: upload::Images) {
        if state_media_changed(&self.sync, media_id) { return; }
        let Some(side) = &self.sync else { return };
        if self.art_encoder.is_none() {
            self.art_encoder = upload::Encoder::start(side.waker.clone());
        }
        if let Some(worker) = &mut self.art_encoder {
            worker.submit(media_id, images);
        }
    }

    fn poll_art_upload(&mut self) {
        let Some(encoded) = self.art_encoder.as_mut().and_then(upload::Encoder::poll) else { return };
        let media_id = encoded.message.media_id;
        if state_media_changed(&self.sync, media_id) { return; }
        // Only reuse actual content hashes confirmed by the server.
        self.sent_art = Some((media_id, encoded.bytes));
        self.send_msgs(vec![ClientMsg::Art(encoded.message)]);
    }

    fn reuse_sent_art(&mut self, scale: f32) -> bool {
        let Some((id, mut bytes)) = self.sent_art.take() else { return false };
        if state_media_changed(&self.sync, id) { return false; }
        let mut changed = false;
        if let Some(now) = self.now_playing() {
            for hash in [now.poster_hash, now.banner_hash] {
                if let Some(data) = bytes.remove(&hash) {
                    self.insert_art(hash, data, scale);
                    changed = true;
                }
            }
        }
        if !bytes.is_empty() {
            self.sent_art = Some((id, bytes));
        }
        changed
    }

    /// Start one send fetch on the art worker and account its slot.
    fn start_send_fetch(&mut self, media_id: i64, slot: ArtSlot, url: &str, accum_missing: &mut u32) {
        let Some(fetcher) = &self.art_fetcher else {
            *accum_missing = accum_missing.saturating_sub(1);
            return;
        };
        self.art_gen += 1;
        let generation = self.art_gen;
        self.art_send_jobs.insert(generation, (media_id, slot));
        fetcher.fetch_art(generation, url, slot);
    }

    /// The send side (Dart `_maybeSendArt` + `_sendArt`): when our
    /// swap lands in state, resolve the pending art by kind.
    fn poll_art_send(&mut self) -> bool {
        let Some(mut pending) = self.pending_art.take() else { return false };
        let (media_id, own_id, swap_by, media_is_jellyfin) = match &self.sync {
            Some(side) => match side.coord.last_state() {
                Some(state) => (
                    state.media_id,
                    side.coord.own_member_id().to_owned(),
                    state.media.as_ref().and_then(|m| m.swap_by.clone()),
                    state.media.as_ref().is_some_and(|m| m.jellyfin.is_some()),
                ),
                None => {
                    self.pending_art = Some(pending);
                    return false;
                }
            },
            None => return false, // left the session; job dropped
        };
        if pending.triggered.is_none() {
            if media_id <= pending.after || swap_by.as_deref() != Some(own_id.as_str()) || own_id.is_empty() {
                self.pending_art = Some(pending);
                return false;
            }
            // A Jellyfin own swap's art comes from `Urls` or the item
            // fetch; another pending job is stale from a superseded swap.
            if media_is_jellyfin && !matches!(&pending.kind, ArtKind::Urls { .. }) {
                self.pending_art = None;
                return false;
            }
            pending.triggered = Some(media_id);
            self.jf_art_handled = Some((own_id.clone(), media_id));
        }
        let media_id = pending.triggered.expect("set above");
        if media_id != pending.triggered.unwrap() || state_media_changed(&self.sync, media_id) {
            // Our swap was superseded before art resolved: drop.
            return false;
        }
        match &mut pending.kind {
            ArtKind::Given(bytes) => {
                let bytes = std::mem::take(bytes);
                self.pending_art = None;
                self.queue_art_upload(media_id, upload::Images::Shared(bytes));
                true
            }
            ArtKind::Urls { poster, banner } => {
                if self.art_send_accum.contains_key(&media_id) {
                    self.pending_art = Some(pending);
                    return false;
                }
                self.begin_urls_send(media_id, poster.clone(), banner.clone());
                false
            }
            ArtKind::ThumbUrl(url) => {
                if self.art_send_accum.contains_key(&media_id) {
                    self.pending_art = Some(pending);
                    return false;
                }
                let mut missing = 1u32;
                self.art_send_accum.insert(media_id, ArtSendAccum { missing, ..Default::default() });
                let url = url.clone();
                self.start_send_fetch(media_id, ArtSlot::Both, &url, &mut missing);
                if let Some(accum) = self.art_send_accum.get_mut(&media_id) {
                    accum.missing = missing;
                    if missing == 0 {
                        self.land_send_bytes(media_id, ArtSlot::Both, None);
                    }
                }
                false
            }
            ArtKind::LinkPage(page_url) => {
                let thumb = self.page_request.thumbnail_for(page_url);
                match thumb {
                    Some(thumb_url) if !thumb_url.is_empty() => {
                        pending.kind = ArtKind::ThumbUrl(thumb_url.to_owned());
                        self.pending_art = Some(pending);
                        true
                    }
                    _ => {
                        // The resolve hasn't landed (or had no
                        // thumbnail): keep waiting briefly via the
                        // media-change guard; drop once the open
                        // resolved without one is indistinguishable,
                        // so keep the job until superseded.
                        self.pending_art = Some(pending);
                        false
                    }
                }
            }
            ArtKind::FilePath(path) => {
                let path = path.clone();
                if let Some(bytes) = self.thumb_bytes.get(&path).cloned() {
                    self.pending_art = None;
                    self.queue_art_upload(media_id, upload::Images::Shared(bytes));
                    return true;
                }
                self.request_file_thumb(&path);
                self.pending_art = Some(pending);
                false
            }
        }
    }

    /// Start the two-slot send fetches for [media_id]'s poster and
    /// banner URLs; sends the Art message once both resolve (or the
    /// ones that exist). Does nothing when neither URL is present.
    pub(crate) fn begin_urls_send(
        &mut self,
        media_id: i64,
        poster: Option<String>,
        banner: Option<String>,
    ) {
        let mut missing = 0u32;
        if poster.is_some() {
            missing += 1;
        }
        if banner.is_some() {
            missing += 1;
        }
        if missing == 0 {
            return;
        }
        self.art_send_accum.insert(media_id, ArtSendAccum { missing, ..Default::default() });
        if let Some(url) = poster {
            self.start_send_fetch(media_id, ArtSlot::Poster, &url, &mut missing);
        }
        if let Some(url) = banner {
            self.start_send_fetch(media_id, ArtSlot::Banner, &url, &mut missing);
        }
        // Slots that never started (no fetcher) were decremented in
        // start_send_fetch via `missing`; reconcile against the accum
        // entry.
        if let Some(accum) = self.art_send_accum.get_mut(&media_id) {
            accum.missing = missing;
            if missing == 0 {
                self.land_send_bytes(media_id, ArtSlot::Poster, None);
            }
        }
    }

    pub(super) fn needs_art_thumb(&self, path: &str) -> bool {
        matches!(self.pending_art.as_ref().map(|a| &a.kind), Some(ArtKind::FilePath(p)) if p == path)
    }

    /// Ask the thumbnail service for [path]'s frame (once), so a
    /// file swap's art lands via `poll_thumbs` → `thumb_bytes`.
    pub(super) fn request_file_thumb(&mut self, path: &str) {
        if self.thumbs_inflight.contains(path) || self.thumbs.get(path).is_some_and(|t| t.failed) {
            return;
        }
        let Some(&(size, modified)) = self.files_metadata.get(path) else { return };
        self.ensure_thumb_service();
        let Some(svc) = &self.thumb_service else { return };
        let generation = svc.generation();
        self.thumbs_inflight.insert(path.to_owned());
        svc.request(path, size, modified, generation);
    }

    /// Record a pending art job for our *next* swap (called at
    /// the swap sites, Dart `_swap`'s `_pendingArt`).
    pub(crate) fn note_pending_art(&mut self, kind: ArtKind) {
        let after = self
            .sync
            .as_ref()
            .and_then(|side| side.coord.last_state())
            .map(|s| s.media_id)
            .unwrap_or(0);
        self.pending_art = Some(PendingArt::new(after, kind));
    }

    /// Jellyfin art URLs for [item] on [server_id] (Dart
    /// `jellyfinArt`'s refs): series poster else item primary;
    /// backdrop else the item's own Banner. Fetch caps follow the
    /// sender ladder (poster maxHeight 960, banner maxWidth 2560;
    /// quality 85) so `picture()` can encode up to the wire-edge caps.
    pub(crate) fn jellyfin_art_urls(
        &self,
        server_id: &str,
        item: &JellyfinItem,
    ) -> Option<(Option<String>, Option<String>)> {
        let snap = self.account_snap(server_id)?;
        let client = JellyfinClient::with_auth(
            &snap.base_url,
            snap.client_info.clone(),
            None,
            None,
            std::time::Duration::from_secs(5),
        );
        let series_poster = match (&item.series_id, &item.series_primary_image_tag) {
            (Some(sid), Some(tag)) if !sid.is_empty() && !tag.is_empty() => {
                Some(starsync_core::ImageRef::new(sid.clone(), ImageType::Primary, tag.clone()))
            }
            _ => None,
        };
        let poster_ref = series_poster.or_else(|| item.image(ImageType::Primary));
        let poster = poster_ref.map(|r| client.image_url(&r, None, Some(960), 85));
        let banner_ref = item
            .image(ImageType::Backdrop)
            .or_else(|| item.own_image(ImageType::Banner, 0));
        let banner = banner_ref.map(|r| client.image_url(&r, Some(2560), None, 85));
        Some((poster, banner))
    }
}

/// Whether the current media id has moved past [triggered] (our
/// art's swap was superseded).
fn state_media_changed(sync: &Option<crate::state::SyncSide>, triggered: i64) -> bool {
    match sync {
        Some(side) => side
            .coord
            .last_state()
            .is_some_and(|state| state.media_id != triggered),
        None => true,
    }
}

/// Queue thumbs live in the same `/i/` cache (Dart queue_ui reads
/// art by hash); re-exported shape check for tests.
#[allow(dead_code)]
fn _shape(_m: &HashMap<String, Vec<u8>>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn art_url_shape_matches_picture_cache() {
        assert_eq!(
            art_url("example.org", 9000, "tok123", "abc123"),
            "http://example.org:9000/i/default/tok123/abc123"
        );
        assert_eq!(art_url("::1", 9000, "t", "h"), "http://[::1]:9000/i/default/t/h");
    }

    fn solid_png(w: u32, h: u32) -> Vec<u8> {
        use image::ImageEncoder as _;
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([40, 90, 140, 255]));
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
            .expect("png encodes");
        out
    }

    fn room_state(poster: &str, banner: &str, video_size: (f32, f32)) -> State {
        use crate::state::SyncSide;
        use crate::sync::{ConnectParams, Connection, IdentityStore};
        use starsync_core::{Media, ServerMsg, StateBroadcast, WelcomeMessage};
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        let mut side = SyncSide {
            link: Box::new(crate::sync::link::FakeLink::new()),
            conn: Connection::with_seed(
                ConnectParams {
                    host: "127.0.0.1".to_owned(),
                    port: 18083,
                    secret: "pw".to_owned(),
                    name: "Rune".to_owned(),
                },
                IdentityStore::ephemeral(),
                3,
            ),
            coord: crate::sync::coordinator::Coordinator::new(),
            waker: waker.clone(),
            audio: false,
            opener: Box::new(crate::media::YtDlpResolver::new(waker.clone())),
            jellyfin: None,
        };
        let now = crate::sync::now_ms();
        side.conn.begin(now);
        let welcome = ServerMsg::Welcome(WelcomeMessage {
            token: "tok".to_owned(),
            member_id: "m1".to_owned(),
            instance: "boot".to_owned(),
            ..WelcomeMessage::default()
        });
        side.conn
            .on_event(&crate::sync::link::LinkEvent::Frame(welcome.clone()), now);
        let mut sink = crate::sync::coordinator::FakePlayer::default();
        side.coord.on_server_msg(&welcome, now, &mut sink);
        let st = StateBroadcast {
            event_id: 1,
            transport: "held".to_owned(),
            server_time: starsync_core::format_iso8601_utc_ms(now),
            media_id: 1,
            media: Some(Media {
                name: "Show".to_owned(),
                art: Some(serde_json::json!({ "poster": poster, "banner": banner })),
                ..Media::default()
            }),
            ..StateBroadcast::default()
        };
        side.coord.on_server_msg(&ServerMsg::State(st), now, &mut sink);
        let mut s = State::default();
        s.sync = Some(side);
        s.video_size = video_size;
        s.image_cache = Some(crate::state::library::new_image_cache());
        s
    }

    // Incoming server update on the same room connection.
    fn broadcast(s: &mut State, edit: impl FnOnce(&mut starsync_core::StateBroadcast)) {
        let side = s.sync.as_mut().unwrap();
        let mut st = side.coord.last_state().unwrap().clone();
        st.event_id += 1;
        edit(&mut st);
        side.coord.on_server_msg(&starsync_core::ServerMsg::State(st), crate::sync::now_ms(),
            &mut crate::sync::coordinator::FakePlayer::default());
    }

    #[test]
    fn art_requests_deduplicate_and_respect_failures_and_inflight() {
        let mut s = room_state("p", "p", (640., 360.));
        assert_eq!(s.missing_art(0), HashSet::from(["p".into()]));
        s.art_recv_hashes.insert("p".into());
        assert!(s.missing_art(0).is_empty());
        s.art_recv_hashes.clear();
        s.art_failed_at.insert("p".into(), 10);
        assert!(s.missing_art(11).is_empty());
        assert_eq!(s.missing_art(10 + ART_RETRY_MS).len(), 1);
    }

    #[test]
    fn countdown_keeps_the_next_backdrop_and_cover_through_swap() {
        let mut s = room_state("", "", (640., 360.));
        broadcast(&mut s, |st| {
            let mut next = starsync_core::QueueItem::default();
            next.id = "next".into();
            next.media.name = "Show 2".into();
            next.media.art = Some(serde_json::json!({"poster":"p", "banner":"b"}));
            st.queue.push(next);
            st.advance = Some(Default::default());
            st.advance.as_mut().unwrap().id = "next".into();
        });
        assert_eq!(s.live_art_hashes(), HashSet::from(["p".into(), "b".into()]));
        s.insert_art("b".into(), solid_png(640, 360), 1.);
        s.insert_art("p".into(), solid_png(200, 300), 1.);
        for i in 0..ART_KEEP {
            s.insert_art(i.to_string(), solid_png(4, 4), 1.);
        }
        for _ in 0..150 {
            if s.art_image("b").is_some() && s.art_image("p").is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        broadcast(&mut s, |st| {
            st.media_id += 1;
            st.media = Some(st.queue.remove(0).media);
            st.advance = None;
        });
        assert_eq!(s.art_image("b").unwrap().size(), Some([640, 360]));
        assert!(s.art_image("p").is_some());
        s.poll_start_card();
        broadcast(&mut s, |st| st.transport = "playing".into());
        s.poll_start_card();
        assert!(s.start_started);
    }

    #[test]
    fn start_card_waits_only_for_declared_art_and_only_until_deadline() {
        for poster in ["", "missing"] {
            let mut s = room_state(poster, "", (640., 360.));
            s.poll_start_card();
            broadcast(&mut s, |st| st.transport = "playing".into());
            s.poll_start_card();
            assert_eq!(s.start_started, poster.is_empty());
            s.ui_clock = 2.5;
            s.poll_start_card();
            assert!(s.start_started);
        }
    }

    #[test]
    fn sender_reuses_only_confirmed_hashes() {
        let bytes = solid_png(32, 32);
        let hash = starsync_server_core::sync_engine::avatar_hash_of(&bytes);
        let mut s = room_state("", "", (640., 360.));
        s.send_art_pair(1, Some(bytes.clone()), None);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while s.sent_art.is_none() {
            s.poll_art_upload();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!s.reuse_sent_art(1.));
        broadcast(&mut s, |st| {
            st.media.as_mut().unwrap().art = Some(serde_json::json!({"poster":hash}));
        });
        assert!(s.reuse_sent_art(1.));
        assert_eq!(s.art_bytes.get(&hash), Some(&bytes));
        assert!(s.sent_art.is_none());
    }

    #[test]
    fn oversized_uploads_are_reencoded_for_each_slot() {
        let mut bytes = solid_png(64, 64);
        bytes.resize(starsync_core::constants::MAX_BANNER_BYTES as usize + 1, 0);
        for slot in [ArtSlot::Poster, ArtSlot::Banner, ArtSlot::Both] {
            let result = fit_upload(bytes.clone(), slot).unwrap();
            assert!(result.len() <= starsync_core::constants::MAX_POSTER_BYTES as usize);
            assert_eq!(image::guess_format(&result).unwrap(), image::ImageFormat::Jpeg);
        }
    }

    #[test]
    fn live_front_does_not_pin_stale_covers() {
        let mut s = room_state("live", "", (64., 64.));
        let bytes = solid_png(4, 4);
        s.insert_art("live".into(), bytes.clone(), 1.);
        for i in 0..ART_KEEP * 3 {
            s.insert_art(i.to_string(), bytes.clone(), 1.);
        }
        assert_eq!(s.art_images.len(), ART_KEEP);
        assert_eq!(s.art_bytes.len(), ART_KEEP);
        assert_eq!(s.art_order.len(), ART_KEEP);
        assert!(s.art_images.contains_key("live"));
        assert!(!s.art_bytes.contains_key("0"));
    }

    #[test]
    fn insert_art_decodes_backdrop_at_window_box_and_covers_small() {
        let mut s = room_state("posterhash", "bannerhash", (1410.0, 840.0));
        let banner_bytes = solid_png(2560, 1440);
        s.insert_art("bannerhash".to_owned(), banner_bytes.clone(), 1.0);
        let banner = s.art_images.get("bannerhash").expect("banner cached");
        let [bw, bh] = banner.wait().expect("banner decodes");
        assert!(
            bw as f32 >= 1410.0 && bh == 840,
            "backdrop covers the 1410×840 window box 1:1, not the old 1280 cap: {bw}x{bh}"
        );
        assert!(bw.max(bh) <= ART_MAX_BACKDROP_SIDE as u32, "backdrop bounded: {bw}x{bh}");
        assert!(bw > 1280, "backdrop exceeds old 1280 cap: {bw}x{bh}");

        let poster_bytes = solid_png(1200, 1800);
        s.insert_art("posterhash".to_owned(), poster_bytes.clone(), 1.0);
        let poster = s.art_images.get("posterhash").expect("poster cached");
        let [pw, ph] = poster.wait().expect("poster decodes");
        assert_eq!((pw, ph), (160, 240), "poster decodes to the 160×240 cover box, not 1280");

        // A queue thumb stays small too (source 640×360 -> cover box ≤ source).
        s.insert_art("thumbhash".to_owned(), solid_png(640, 360), 1.0);
        let thumb = s.art_images.get("thumbhash").expect("thumb cached");
        let [tw, th] = thumb.wait().expect("thumb decodes");
        assert!(tw.max(th) <= 640, "thumb bounded by source/cover box: {tw}x{th}");
        assert!(tw.max(th) < 1280, "queue thumb does not take backdrop budget: {tw}x{th}");

        // Large scale still capped at ART_MAX_BACKDROP_SIDE.
        let mut s2 = room_state("posterhash", "bannerhash", (1410.0, 840.0));
        s2.insert_art("bannerhash".to_owned(), banner_bytes, 2.0);
        let big = s2.art_images.get("bannerhash").expect("banner cached");
        let [w2, h2] = big.wait().expect("banner decodes");
        assert!(
            w2.max(h2) <= ART_MAX_BACKDROP_SIDE as u32,
            "2x backdrop capped to {ART_MAX_BACKDROP_SIDE}: {w2}x{h2}"
        );
    }

    #[test]
    fn art_decode_helpers_bound_memory_without_a_layout_box() {
        let cache = crate::state::library::new_image_cache();
        let bytes = solid_png(2560, 1440);
        // No layout yet: fallback cap 1280 (source is never upscaled past cap).
        let fallback = decode_art_backdrop(&cache, bytes.clone(), (0.0, 0.0), 1.0);
        let [w, h] = fallback.wait().expect("fallback decodes");
        assert!(w.max(h) <= 1280, "fallback backdrop bounded to 1280: {w}x{h}");
        // Exact cover box at 2x = 320×480.
        let cover = decode_art_cover(&cache, solid_png(1200, 1800), 2.0);
        assert_eq!(cover.wait().expect("cover decodes"), [320, 480]);
    }

    #[test]
    fn jellyfin_art_urls_prefer_series_poster_over_episode_still() {
        let s = State::default();
        if let Some(store) = &s.jellyfin_accounts {
            store.lock().unwrap().upsert(crate::jellyfin::JellyfinAccount {
                server_id: "srv1".to_owned(),
                server_name: "Home Jelly".to_owned(),
                server_version: "10.11.0".to_owned(),
                urls: vec!["http://jf.example:8096".to_owned()],
                user_id: "u1".to_owned(),
                user_name: "me".to_owned(),
                user_image_tag: None,
                token: "T".to_owned(),
                expired: false,
            });
        }
        let mut episode = JellyfinItem::default();
        episode.id = "ep1".to_owned();
        episode.name = "Episode 1".to_owned();
        episode.item_type = "Episode".to_owned();
        episode.series_id = Some("show1".to_owned());
        episode.series_primary_image_tag = Some("seriesTag".to_owned());
        episode.image_tags.insert("Primary".to_owned(), "stillTag".to_owned());
        episode.backdrop_image_tags.push("backdropTag".to_owned());
        let (poster, banner) = s.jellyfin_art_urls("srv1", &episode).expect("art urls");
        let poster = poster.expect("poster url");
        assert!(poster.contains("/Items/show1/Images/Primary?"), "series poster: {poster}");
        assert!(poster.contains("tag=seriesTag"), "series poster tag: {poster}");
        assert!(!poster.contains("/Items/ep1/"), "not the episode still: {poster}");
        assert!(!poster.contains("stillTag"), "not the episode primary tag: {poster}");
        assert!(poster.contains("maxHeight=960"), "poster fetch cap raised: {poster}");
        let banner = banner.expect("banner url");
        assert!(banner.contains("/Items/ep1/Images/Backdrop/0?"), "backdrop: {banner}");
        assert!(banner.contains("tag=backdropTag"), "backdrop tag: {banner}");
        assert!(banner.contains("maxWidth=2560"), "banner fetch cap raised: {banner}");
    }
}
