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
//! - Send: when *our* swap lands (`mediaId` advances past the
//!   pending job's `after` and `swapBy` is us), resolve art by
//!   source and send `ClientMsg::Art`: Jellyfin items via our own
//!   account's image URLs (series poster else primary, backdrop
//!   else own Banner; Dart's series-item banner fetch is the one
//!   skipped hop), web links via the probe/resolved thumbnail
//!   (poster = banner = same bytes, shrunk under the poster cap
//!   like Dart's `thumbnailArt`), local files via the cached
//!   thumbnail jpeg bytes. AniList art (Dart's file fallback) is
//!   the deferred extra, as elsewhere.

use std::collections::{HashMap, HashSet};

use starsync_core::{ArtMessage, ClientMsg, ImageType, JellyfinItem};

use crate::jellyfin::client::JellyfinClient;
use crate::state::State;

/// Dart `ArtCache(keep: 8)`.
pub(crate) const ART_KEEP: usize = 8;
/// Dart `PictureCache._retryAfter`.
pub(crate) const ART_RETRY_MS: i64 = 10_000;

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

/// Dart `_shrinkThumbnail`: shrink to a JPEG under the poster cap
/// (widths 1280/960/640, quality 82); None when undecodable. Runs
/// on the poll thread once per link thumb (bounded 1 MiB input).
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

    /// Hashes the current state wants kept (now-playing poster +
    /// banner, queue thumbs): the eviction live set.
    fn live_art_hashes(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        let Some(side) = &self.sync else { return out };
        let Some(state) = side.coord.last_state() else { return out };
        if let Some(media) = &state.media {
            if let Some(art) = &media.art {
                for key in ["poster", "banner"] {
                    if let Some(h) = art.get(key).and_then(|v| v.as_str()) {
                        if !h.is_empty() {
                            out.insert(h.to_owned());
                        }
                    }
                }
            }
        }
        for item in &state.queue {
            if !item.thumb.is_empty() {
                out.insert(item.thumb.clone());
            }
        }
        out
    }

    /// Insert landed art bytes: decode scaled (bounded memory),
    /// stash raw bytes for send-side reuse, evict beyond the keep
    /// bound oldest-first among non-live hashes.
    fn insert_art(&mut self, hash: String, bytes: Vec<u8>, scale: f32) {
        if let Some(cache) = &self.image_cache {
            // Art feeds both the small covers and the full-window
            // StartCard backdrop (banner cap 1280 wide); never decode
            // it down to cover size.
            let image = cache.load_scaled(bytes.clone(), 1280.0, scale.max(1.0));
            if !self.art_images.contains_key(&hash) {
                self.art_order.push_back(hash.clone());
            }
            self.art_images.insert(hash.clone(), image);
            self.art_bytes.insert(hash, bytes);
        }
        if self.art_images.len() > ART_KEEP {
            let live = self.live_art_hashes();
            while self.art_images.len() > ART_KEEP {
                match self.art_order.front() {
                    Some(old) if !live.contains(old) => {
                        let old = self.art_order.pop_front().expect("front checked");
                        self.art_images.remove(&old);
                        self.art_bytes.remove(&old);
                    }
                    _ => break,
                }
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
        changed |= self.poll_art_send();
        self.poll_jf_own_art();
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
        let (Some(params), token) = (side.conn.params(), side.coord.own_token().to_owned()) else {
            return false;
        };
        if token.is_empty() {
            return false;
        }
        let host = params.host.clone();
        let port = params.port;
        let inflight: HashSet<String> = self.art_recv_inflight.values().cloned().collect();
        let mut changed = false;
        for hash in self.live_art_hashes() {
            if self.art_images.contains_key(&hash) || inflight.contains(&hash) {
                continue;
            }
            if let Some(failed) = self.art_failed_at.get(&hash) {
                if now_ms - *failed < ART_RETRY_MS {
                    continue;
                }
            }
            self.art_gen += 1;
            let generation = self.art_gen;
            self.art_recv_inflight.insert(generation, hash.clone());
            fetcher.fetch(generation, &art_url(&host, port, &token, &hash));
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
                let shrunk = bytes.and_then(|b| shrink_thumb(&b));
                accum.poster = shrunk.clone();
                accum.banner = shrunk;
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
        let msg = ClientMsg::Art(ArtMessage {
            media_id,
            poster: accum.poster.as_deref().map(crate::state::settings::base64_encode),
            banner: accum.banner.as_deref().map(crate::state::settings::base64_encode),
            ..Default::default()
        });
        self.send_msgs(vec![msg]);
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
        fetcher.fetch(generation, url);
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
        match &pending.kind {
            ArtKind::Given(bytes) => {
                let bytes = bytes.clone();
                self.pending_art = None;
                self.land_send_bytes_now(media_id, ArtSlot::Both, Some(bytes));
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
                let thumb = self
                    .sync
                    .as_ref()
                    .and_then(|side| side.opener.resolved())
                    .and_then(|r| r.thumbnail.clone());
                match thumb {
                    Some(thumb_url) if !thumb_url.is_empty() => {
                        pending.kind = ArtKind::ThumbUrl(thumb_url);
                        self.pending_art = Some(pending);
                        true
                    }
                    _ => {
                        // The resolve hasn't landed (or had no
                        // thumbnail): keep waiting briefly via the
                        // media-change guard; drop once the open
                        // resolved without one is indistinguishable,
                        // so keep the job until superseded.
                        let _ = page_url;
                        self.pending_art = Some(pending);
                        false
                    }
                }
            }
            ArtKind::FilePath(path) => {
                let path = path.clone();
                if let Some(bytes) = self.thumb_bytes.get(&path).cloned() {
                    self.pending_art = None;
                    self.land_send_bytes_now(media_id, ArtSlot::Both, Some(bytes));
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

    /// Immediate single-slot landing (given bytes): creates the
    /// accum entry, lands the slot, sends if picture exists.
    fn land_send_bytes_now(&mut self, media_id: i64, slot: ArtSlot, bytes: Option<Vec<u8>>) {
        self.art_send_accum.insert(media_id, ArtSendAccum { poster: None, banner: None, missing: 1 });
        self.land_send_bytes(media_id, slot, bytes);
    }

    /// Ask the thumbnail service for [path]'s frame (once), so a
    /// file swap's art lands via `poll_thumbs` → `thumb_bytes`.
    fn request_file_thumb(&mut self, path: &str) {
        if self.thumbs_inflight.contains(path) || self.thumbs.get(path).is_some_and(|t| t.failed) {
            return;
        }
        let Some(svc) = &self.thumb_service else { return };
        let Some(&(size, modified)) = self.files_metadata.get(path) else { return };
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
    /// backdrop else the item's own Banner. Heights/widths are
    /// Dart's caps (poster maxHeight 450, banner maxWidth 1280).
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
        let poster = poster_ref.map(|r| client.image_url(&r, None, Some(450), 85));
        let banner_ref = item
            .image(ImageType::Backdrop)
            .or_else(|| item.own_image(ImageType::Banner, 0));
        let banner = banner_ref.map(|r| client.image_url(&r, Some(1280), None, 85));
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
        let banner = banner.expect("banner url");
        assert!(banner.contains("/Items/ep1/Images/Backdrop/0?"), "backdrop: {banner}");
        assert!(banner.contains("tag=backdropTag"), "backdrop tag: {banner}");
    }
}
