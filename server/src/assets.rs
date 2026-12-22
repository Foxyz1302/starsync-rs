// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/assets.rs
//! Avatars and media art: port of `_mountPictureRoute`, `mountAvatarRoute`
//! and `mountArtRoute` from `packages/server/lib/src/server_hub.dart`
//! (SRV-11), plus the in-memory picture store the server keeps by sha256
//! hash (`EngineMember.avatarBytes` for `/a/...`; the engine's
//! `poster`/`banner` art and queue thumbs for `/i/...`).
//!
//! - `GET /a/{sid}/{token}/{hash}`: a current member's picture by its
//!   content hash, for members (valid token) only. The bytes for a hash
//!   never change, so clients may cache them for good.
//! - `GET /i/{sid}/{token}/{hash}`: the current media's art (`art`), same
//!   rules (also the pictures of queued items, `queue[].thumb`).
//!
//! Responses, byte-exact with the Dart routes: 410 unknown session, 401 bad
//! or unknown token, 404 no such picture (or the bytes are not a picture),
//! else 200 with the bytes, their image content type
//! ([`starsync_core::sync_engine::avatar_image_type`], the same check that
//! keeps non-pictures out of the store) and
//! `cache-control: private, max-age=31536000, immutable`. Error bodies are
//! the plain `status <code>` text. Parity sources: the `/a/` and `/i/`
//! groups of `packages/server/test/server_auth_test.dart`, the Avatars and
//! Media art sections of `docs/PROTOCOL.md`.
//!
//! Session state reaches the routes through the [`PictureEndpoints`] gate
//! closure (`hub.sessions.get(sid)` + `session.gate(token)` in Dart); the
//! lookups mirror `hub.engine.avatarFor` / `hub.engine.artFor` — the hub
//! wires them to the live members and art, or uses the [`PictureStore`].

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use parking_lot::RwLock;
use starsync_core::constants::RelayConstants;
use starsync_core::range::MediaGate;
use starsync_core::sync_engine::{avatar_hash_of, avatar_image_type};

/// The mounted avatar route (`'/a/:sid/:token/:hash'` in Dart).
pub const AVATAR_PATTERN: &str = "/a/{sid}/{token}/{hash}";

/// The mounted media art route (`'/i/:sid/:token/:hash'` in Dart).
pub const ART_PATTERN: &str = "/i/{sid}/{token}/{hash}";

/// `cache-control` of every served picture: a hash names fixed bytes, so
/// clients fetch each hash once, from the host they dialled.
pub const PICTURE_CACHE_CONTROL: &str = "private, max-age=31536000, immutable";

/// Picture bytes held by hash (`Uint8List` in Dart).
pub type Picture = Arc<[u8]>;

/// `hub.sessions.get(sid)` + `session.gate(token)`: `Gone` for an unknown
/// session, `Unauthorized` for a bad or unknown viewer token, `Ok` (or
/// anything else, which the Dart route also passes through) to try the
/// lookup.
pub type PictureGateFn = Arc<dyn Fn(&str, &str) -> MediaGate + Send + Sync>;

/// `hub.engine.avatarFor` / `hub.engine.artFor`: the picture bytes of a
/// hash, `None` when nobody has it.
pub type PictureLookupFn = Arc<dyn Fn(&str) -> Option<Picture> + Send + Sync>;

/// The providers of one picture route pair, as bundled in Dart's
/// `_mountPictureRoute(app, hub, prefix, lookup)` calls.
#[derive(Clone)]
pub struct PictureEndpoints {
    /// The session/token gate (`hub.sessions`).
    pub gate: PictureGateFn,
    /// `hub.engine.avatarFor`.
    pub avatar_for: PictureLookupFn,
    /// `hub.engine.artFor`.
    pub art_for: PictureLookupFn,
}

/// Mounts `GET /a/{sid}/{token}/{hash}` (`mountAvatarRoute`).
pub fn avatar_router(endpoints: PictureEndpoints) -> Router {
    Router::new()
        .route(AVATAR_PATTERN, get(avatar_handler))
        .with_state(endpoints)
}

/// Mounts `GET /i/{sid}/{token}/{hash}` (`mountArtRoute`).
pub fn art_router(endpoints: PictureEndpoints) -> Router {
    Router::new()
        .route(ART_PATTERN, get(art_handler))
        .with_state(endpoints)
}

/// Mounts both picture routes (`mountAvatarRoute` + `mountArtRoute`).
pub fn picture_router(endpoints: PictureEndpoints) -> Router {
    Router::new()
        .route(AVATAR_PATTERN, get(avatar_handler))
        .route(ART_PATTERN, get(art_handler))
        .with_state(endpoints)
}

async fn avatar_handler(
    State(endpoints): State<PictureEndpoints>,
    Path((sid, token, hash)): Path<(String, String, String)>,
) -> Response {
    serve_picture(&endpoints.gate, &endpoints.avatar_for, &sid, &token, &hash)
}

async fn art_handler(
    State(endpoints): State<PictureEndpoints>,
    Path((sid, token, hash)): Path<(String, String, String)>,
) -> Response {
    serve_picture(&endpoints.gate, &endpoints.art_for, &sid, &token, &hash)
}

/// The shared picture route body of Dart's `_mountPictureRoute`: gate, look
/// the hash up, sniff the image type, serve.
fn serve_picture(
    gate: &PictureGateFn,
    lookup: &PictureLookupFn,
    sid: &str,
    token: &str,
    hash: &str,
) -> Response {
    match gate(sid, token) {
        MediaGate::Gone => return status_response(410),
        MediaGate::Unauthorized => return status_response(401),
        _ => {}
    }
    let Some(bytes) = lookup(hash) else {
        return status_response(404);
    };
    let Some((kind, subtype)) = avatar_image_type(&bytes) else {
        return status_response(404);
    };
    Response::builder()
        .status(200)
        .header("content-type", format!("{kind}/{subtype}"))
        .header("cache-control", PICTURE_CACHE_CONTROL)
        .body(Body::from(bytes::Bytes::from_owner(bytes)))
        .expect("picture response headers are static")
}

/// The plain `status <code>` body of the Dart error responses
/// (`Response(code, body: Body.fromString('status $code'))`).
fn status_response(status: u16) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(format!("status {status}")))
        .expect("status response headers are static")
}

/// Which art slot a picture goes into. Queue thumbs (`queue[].thumb`, the
/// poster of a web video) are capped like a poster
/// (`RelayConstants::MAX_POSTER_BYTES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtKind {
    /// The current media's portrait art (`art.poster`).
    Poster,
    /// The current media's wide art (`art.banner`).
    Banner,
    /// A queued item's thumbnail (`queue[].thumb`).
    Thumb,
}

impl ArtKind {
    /// The decoded-byte cap of this slot, from the core protocol constants.
    pub fn max_bytes(self) -> usize {
        match self {
            ArtKind::Poster | ArtKind::Thumb => RelayConstants::MAX_POSTER_BYTES,
            ArtKind::Banner => RelayConstants::MAX_BANNER_BYTES,
        }
    }
}

/// A picture's content hash when the bytes can be served at all: non-empty,
/// at most `max_bytes` and a PNG, JPEG, WebP or GIF by magic bytes. The hash
/// is [`avatar_hash_of`] (the first 16 hex chars of the sha256).
pub fn valid_picture(bytes: &[u8], max_bytes: usize) -> Option<String> {
    if bytes.is_empty() || bytes.len() > max_bytes || avatar_image_type(bytes).is_none() {
        return None;
    }
    Some(avatar_hash_of(bytes))
}

/// The server's pictures by content hash: avatars per current member, art
/// for the current media. In-memory only — the bytes of current members,
/// served at `/a/...` and `/i/...`; nothing is persisted.
#[derive(Default)]
pub struct PictureStore {
    avatars: RwLock<HashMap<String, Picture>>,
    art: RwLock<HashMap<String, Picture>>,
}

impl PictureStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores a member's picture, keyed by its content hash; `None` (and no
    /// store write) for anything that is not a servable picture at
    /// [`RelayConstants::MAX_AVATAR_BYTES`]. The hub mirrors member
    /// lifecycles with [`PictureStore::drop_avatar`] (leave, removal) so a
    /// hash serves only while somebody carries it.
    pub fn put_avatar(&self, bytes: &[u8]) -> Option<String> {
        let hash = valid_picture(bytes, RelayConstants::MAX_AVATAR_BYTES)?;
        self.avatars
            .write()
            .insert(hash.clone(), Arc::from(bytes));
        Some(hash)
    }

    /// Forgets an avatar hash (the member left or removed its picture).
    pub fn drop_avatar(&self, hash: &str) {
        self.avatars.write().remove(hash);
    }

    /// Stores one media art picture under its slot's cap; `None` for
    /// anything that is not a servable picture.
    pub fn put_art(&self, kind: ArtKind, bytes: &[u8]) -> Option<String> {
        let hash = valid_picture(bytes, kind.max_bytes())?;
        self.art
            .write()
            .insert(hash.clone(), Arc::from(bytes));
        Some(hash)
    }

    /// Any swap clears the art (the hub calls this on a media change); queue
    /// thumbs live here too until the queue drops them.
    pub fn clear_art(&self) {
        self.art.write().clear();
    }

    /// Picture bytes of a current member (`hub.engine.avatarFor`).
    pub fn avatar_for(&self, hash: &str) -> Option<Picture> {
        self.avatars.read().get(hash).cloned()
    }

    /// Bytes of the current media's art or a queued thumb
    /// (`hub.engine.artFor`).
    pub fn art_for(&self, hash: &str) -> Option<Picture> {
        self.art.read().get(hash).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn response_shares_picture_storage() {
        let png: Picture = Arc::from(&b"\x89PNGsample"[..]);
        let picture = Arc::clone(&png);
        let lookup: PictureLookupFn = Arc::new(move |_| Some(picture.clone()));
        let gate: PictureGateFn = Arc::new(|_, _| MediaGate::Ok);
        let response = serve_picture(&gate, &lookup, "s", "t", "hash");
        let bytes = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(bytes.as_ptr(), png.as_ptr());
    }
}
