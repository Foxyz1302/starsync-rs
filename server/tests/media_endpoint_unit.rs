// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/tests/media_endpoint_unit.rs
#![allow(clippy::all)]
//! Unit tests for the server's media and picture routes: the live-route
//! group of `packages/server/test/media_endpoint_test.dart` (byte-exact
//! streaming, gates, log hook), the `/a/` + `/i/` groups of
//! `packages/server/test/server_auth_test.dart` (hash storage, image types,
//! cache headers, gates), and the request-log throttle of
//! `media_endpoint.dart`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use chrono::{Local, TimeDelta, TimeZone};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use starsync_core::constants::RelayConstants;
use starsync_core::range::{MediaGate, MediaLog};
use starsync_server::assets::{
    ArtKind, PictureEndpoints, PictureStore, art_router, avatar_router, picture_router,
};
use starsync_server::media_endpoint::{
    HostedMedia, MediaRequestLog, MediaSessions, OnSessionMediaLog, apply_close_when_asked,
    media_file_router, session_media_router,
};
use tempfile::TempDir;

// ------------------------------------------------------------------ helpers

const SIZE: usize = 65_536;

struct FakeSessions {
    media: Option<HostedMedia>,
    bytes_served: AtomicI64,
}

impl MediaSessions for FakeSessions {
    fn gate(&self, sid: &str, token: &str) -> MediaGate {
        match (sid, token) {
            ("default", "tok") => MediaGate::Ok,
            ("default", _) => MediaGate::Unauthorized,
            _ => MediaGate::Gone,
        }
    }

    fn media(&self, _sid: &str) -> Option<HostedMedia> {
        self.media.clone()
    }

    fn add_bytes(&self, _sid: &str, _token: &str, n: i64) {
        self.bytes_served.fetch_add(n, Ordering::Relaxed);
    }
}

fn media_bytes() -> Vec<u8> {
    (0..SIZE).map(|i| (i % 251) as u8).collect()
}

/// A media router over a fake session whose hosted file is `clip.mkv` in a
/// temp dir; `(router, file bytes, sessions, dir)` — the dir keeps the file
/// alive for the test.
fn media_fixture(
    with_media: bool,
    on_log: Option<OnSessionMediaLog>,
) -> (Router, Vec<u8>, Arc<FakeSessions>, TempDir) {
    let bytes = media_bytes();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clip.mkv");
    std::fs::write(&path, &bytes).unwrap();
    let sessions = Arc::new(FakeSessions {
        media: with_media.then(|| HostedMedia {
            name: "clip.mkv".to_owned(),
            size: bytes.len() as i64,
            file: path,
        }),
        bytes_served: AtomicI64::new(0),
    });
    let router = session_media_router(sessions.clone(), on_log);
    (router, bytes, sessions, dir)
}

async fn drive(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    use tower::Service;
    let mut service = router.clone();
    let response = service.call(request).await.expect("router is infallible");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (status, headers, body.to_vec())
}

fn get(uri: &str, range: Option<&str>, connection: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(range) = range {
        builder = builder.header("range", range);
    }
    if let Some(connection) = connection {
        builder = builder.header("connection", connection);
    }
    builder.body(Body::empty()).unwrap()
}

fn hdr<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .map(|value| value.to_str().expect("header is utf8"))
        .unwrap_or("(missing)")
}

fn png_like(len: usize) -> Vec<u8> {
    let mut bytes = vec![0x89, 0x50, 0x4E, 0x47];
    bytes.resize(len, 0xAB);
    bytes
}

fn jpeg_like(len: usize) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    bytes.resize(len, 0x22);
    bytes
}

fn webp_like(len: usize) -> Vec<u8> {
    // RIFF....WEBP: the signature straddles offset 8.
    let mut bytes = b"RIFF\x00\x00\x00\x00WEBP".to_vec();
    bytes.resize(len.max(12), 0x11);
    bytes
}

fn gif_like(len: usize) -> Vec<u8> {
    let mut bytes = b"GIF89a".to_vec();
    bytes.resize(len, 0x33);
    bytes
}

fn picture_endpoints(store: &Arc<PictureStore>) -> PictureEndpoints {
    let avatars = store.clone();
    let art = store.clone();
    PictureEndpoints {
        gate: Arc::new(|sid: &str, token: &str| match (sid, token) {
            ("default", "tok") => MediaGate::Ok,
            ("default", _) => MediaGate::Unauthorized,
            _ => MediaGate::Gone,
        }),
        avatar_for: Arc::new(move |hash: &str| avatars.avatar_for(hash)),
        art_for: Arc::new(move |hash: &str| art.art_for(hash)),
    }
}

// ------------------------------------------------- /m session route: ranges

#[tokio::test]
async fn full_request_streams_the_whole_file_with_200() {
    let (router, bytes, _sessions, _dir) = media_fixture(true, None);
    let (status, headers, body) = drive(&router, get("/m/default/tok/clip.mkv", None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hdr(&headers, "accept-ranges"), "bytes");
    assert_eq!(hdr(&headers, "content-type"), "video/x-matroska");
    assert_eq!(hdr(&headers, "content-length"), &SIZE.to_string());
    assert_eq!(body.as_slice(), bytes.as_slice());
}

#[tokio::test]
async fn closed_range_is_206_byte_exact() {
    let (router, bytes, _sessions, _dir) = media_fixture(true, None);
    let (status, headers, body) = drive(
        &router,
        get("/m/default/tok/clip.mkv", Some("bytes=100-199"), None),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        hdr(&headers, "content-range"),
        &format!("bytes 100-199/{SIZE}")
    );
    assert_eq!(hdr(&headers, "content-length"), "100");
    assert_eq!(body.as_slice(), &bytes[100..200]);
}

#[tokio::test]
async fn open_ended_range_streams_to_eof() {
    let (router, bytes, _sessions, _dir) = media_fixture(true, None);
    let (status, headers, body) = drive(
        &router,
        get("/m/default/tok/clip.mkv", Some("bytes=64536-"), None),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        hdr(&headers, "content-range"),
        &format!("bytes 64536-65535/{SIZE}")
    );
    assert_eq!(hdr(&headers, "content-length"), "1000");
    assert_eq!(body.as_slice(), &bytes[SIZE - 1000..]);
}

#[tokio::test]
async fn suffix_range_serves_the_tail_byte_exact() {
    let (router, bytes, _sessions, _dir) = media_fixture(true, None);
    let (status, headers, body) = drive(
        &router,
        get("/m/default/tok/clip.mkv", Some("bytes=-256"), None),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(hdr(&headers, "content-length"), "256");
    assert_eq!(body.as_slice(), &bytes[SIZE - 256..]);
}

#[tokio::test]
async fn seek_storm_is_byte_exact_every_time() {
    let (router, bytes, _sessions, _dir) = media_fixture(true, None);
    for i in 0..20 {
        let start = (i * 997) % (SIZE - 512);
        let range = format!("bytes={start}-{}", start + 511);
        let (status, _headers, body) =
            drive(&router, get("/m/default/tok/clip.mkv", Some(&range), None)).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body.as_slice(), &bytes[start..start + 512], "seek {i}");
    }
}

#[tokio::test]
async fn multi_range_serves_its_first_range() {
    let (router, bytes, _sessions, _dir) = media_fixture(true, None);
    let (status, headers, body) = drive(
        &router,
        get("/m/default/tok/clip.mkv", Some("bytes=0-99,200-299"), None),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        hdr(&headers, "content-range"),
        &format!("bytes 0-99/{SIZE}")
    );
    assert_eq!(body.as_slice(), &bytes[0..100]);
}

#[tokio::test]
async fn foreign_unit_is_416() {
    let (router, _bytes, _sessions, _dir) = media_fixture(true, None);
    let (status, headers, body) = drive(
        &router,
        get("/m/default/tok/clip.mkv", Some("items=0-5"), None),
    )
    .await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(hdr(&headers, "content-range"), &format!("bytes */{SIZE}"));
    assert_eq!(body.as_slice(), b"status 416");
}

#[tokio::test]
async fn untypeable_range_resolves_like_no_range() {
    let (router, bytes, _sessions, _dir) = media_fixture(true, None);
    let (status, headers, body) = drive(
        &router,
        get("/m/default/tok/clip.mkv", Some("bytes=abc-"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hdr(&headers, "content-length"), &SIZE.to_string());
    assert_eq!(body.as_slice(), bytes.as_slice());
}

// ------------------------------------------- /m session route: gates + log

#[tokio::test]
async fn unknown_session_is_410() {
    let (router, _bytes, _sessions, _dir) = media_fixture(true, None);
    let (status, _headers, body) = drive(&router, get("/m/other/tok/clip.mkv", None, None)).await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body.as_slice(), b"status 410");
}

#[tokio::test]
async fn unknown_token_is_401_with_octet_stream_gate_headers() {
    let (router, _bytes, _sessions, _dir) = media_fixture(true, None);
    let (status, headers, body) = drive(&router, get("/m/default/nope/clip.mkv", None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(hdr(&headers, "accept-ranges"), "bytes");
    assert_eq!(hdr(&headers, "content-type"), "application/octet-stream");
    assert_eq!(body.as_slice(), b"status 401");
}

#[tokio::test]
async fn missing_media_is_503_with_retry_after_2() {
    let (router, _bytes, _sessions, _dir) = media_fixture(false, None);
    let (status, headers, body) = drive(&router, get("/m/default/tok/clip.mkv", None, None)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(hdr(&headers, "retry-after"), "2");
    assert_eq!(body.as_slice(), b"status 503");
}

#[tokio::test]
async fn log_hook_records_method_path_range_status_and_bytes() {
    let seen: Arc<Mutex<Vec<(String, MediaLog)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let on_log: OnSessionMediaLog = Arc::new(move |token: &str, log: &MediaLog| {
        sink.lock().unwrap().push((token.to_owned(), log.clone()));
    });
    let (router, _bytes, _sessions, _dir) = media_fixture(true, Some(on_log));
    let (status, _headers, _body) = drive(
        &router,
        get("/m/default/tok/clip.mkv", Some("bytes=0-9"), None),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let (token, log) = &recorded[0];
    assert_eq!(token, "tok");
    assert_eq!(log.method, "get");
    // The token never reaches the log path.
    assert_eq!(log.path, "/m/default/clip.mkv");
    assert_eq!(log.range_header.as_deref(), Some("bytes=0-9"));
    assert_eq!(log.status, 206);
    assert_eq!(log.bytes_written, 10);
    assert!(log.to_string().contains("-> 206 bytes=10"));
}

#[tokio::test]
async fn unsatisfiable_range_is_logged_with_zero_bytes_but_gates_are_not() {
    let seen: Arc<Mutex<Vec<MediaLog>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let on_log: OnSessionMediaLog = Arc::new(move |_token: &str, log: &MediaLog| {
        sink.lock().unwrap().push(log.clone());
    });
    let (router, _bytes, _sessions, _dir) = media_fixture(true, Some(on_log));
    drive(
        &router,
        get("/m/default/tok/clip.mkv", Some("bytes=70000-80000"), None),
    )
    .await;
    drive(&router, get("/m/default/nope/clip.mkv", None, None)).await;
    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].status, 416);
    assert_eq!(recorded[0].bytes_written, 0);
}

// ------------------------------------------- /m session route: byte counts

#[tokio::test]
async fn streamed_bytes_are_counted_as_sent() {
    let (router, _bytes, sessions, _dir) = media_fixture(true, None);
    drive(
        &router,
        get("/m/default/tok/clip.mkv", Some("bytes=100-199"), None),
    )
    .await;
    assert_eq!(sessions.bytes_served.load(Ordering::Relaxed), 100);
    drive(&router, get("/m/default/tok/clip.mkv", None, None)).await;
    assert_eq!(
        sessions.bytes_served.load(Ordering::Relaxed),
        100 + SIZE as i64
    );
}

// --------------------------------------------------------- /m file route

#[tokio::test]
async fn file_route_serves_the_whole_file_and_exact_ranges() {
    let bytes = media_bytes();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clip.mkv");
    std::fs::write(&path, &bytes).unwrap();
    let router = media_file_router("/m/file", &path, None);
    let (status, headers, body) = drive(&router, get("/m/file", None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hdr(&headers, "content-type"), "video/x-matroska");
    assert_eq!(hdr(&headers, "content-length"), &SIZE.to_string());
    assert_eq!(body.as_slice(), bytes.as_slice());
    let (status, headers, body) = drive(&router, get("/m/file", Some("bytes=100-199"), None)).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        hdr(&headers, "content-range"),
        &format!("bytes 100-199/{SIZE}")
    );
    assert_eq!(body.as_slice(), &bytes[100..200]);
}

// ---------------------------------------------------------- closeWhenAsked

#[tokio::test]
async fn close_when_asked_sets_the_response_header_only_when_asked() {
    let router = apply_close_when_asked(
        Router::new().route("/probe", axum::routing::get(|| async { "ok" })),
    );
    let (status, headers, _body) =
        drive(&router, get("/probe", None, Some("keep-alive, close"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hdr(&headers, "connection"), "close");

    let (_status, headers, _body) = drive(&router, get("/probe", None, None)).await;
    assert_eq!(headers.get("connection"), None);
}

#[tokio::test]
async fn close_when_asked_layers_over_the_media_router() {
    let (router, bytes, _sessions, _dir) = media_fixture(true, None);
    let router = apply_close_when_asked(router);
    let (status, headers, body) = drive(
        &router,
        get("/m/default/tok/clip.mkv", Some("bytes=0-9"), Some("close")),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(hdr(&headers, "connection"), "close");
    assert_eq!(body.as_slice(), &media_bytes()[0..10]);
    assert_eq!(bytes.len(), SIZE);
}

// ------------------------------------------------------- MediaRequestLog

#[test]
fn request_log_throttles_per_member_route_and_outcome() {
    let clock = Arc::new(Mutex::new(
        Local.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
    ));
    let now = {
        let clock = clock.clone();
        Arc::new(move || *clock.lock().unwrap())
    };
    let requests = MediaRequestLog::new().with_now(now);
    let log = |status: u16| MediaLog {
        method: "get".to_owned(),
        path: "/m/default/clip.mkv".to_owned(),
        range_header: Some("bytes=0-9".to_owned()),
        status,
        bytes_written: 10,
        duration_ms: 1,
    };
    // Burst 4 per 30 s window per member, route and outcome.
    for _ in 0..4 {
        assert_eq!(requests.allow("tok", &log(206)).as_deref(), Some(""));
    }
    assert_eq!(requests.allow("tok", &log(206)), None);
    // A failure is its own key (every failure kind at least once per window).
    assert_eq!(requests.allow("tok", &log(404)).as_deref(), Some(""));
    // A different member too.
    assert_eq!(requests.allow("eve", &log(206)).as_deref(), Some(""));
    // Window passes: the first line back reports the drop count.
    let later = *clock.lock().unwrap() + TimeDelta::seconds(31);
    *clock.lock().unwrap() = later;
    assert_eq!(
        requests.allow("tok", &log(206)).as_deref(),
        Some("(1 more like this dropped) ")
    );
}

// ------------------------------------------------------ /a avatar routes

#[tokio::test]
async fn avatar_route_serves_stored_picture_with_type_and_cache_headers() {
    let store = Arc::new(PictureStore::new());
    let png = png_like(300);
    let hash = store.put_avatar(&png).unwrap();
    let router = avatar_router(picture_endpoints(&store));
    let (status, headers, body) =
        drive(&router, get(&format!("/a/default/tok/{hash}"), None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hdr(&headers, "content-type"), "image/png");
    assert_eq!(
        hdr(&headers, "cache-control"),
        "private, max-age=31536000, immutable"
    );
    assert_eq!(body.as_slice(), png.as_slice());
}

#[tokio::test]
async fn picture_routes_gate_on_session_token_and_hash() {
    let store = Arc::new(PictureStore::new());
    let png = png_like(300);
    let hash = store.put_avatar(&png).unwrap();
    let router = picture_router(picture_endpoints(&store));
    // Bad token: 401, on both routes.
    let (status, _headers, body) =
        drive(&router, get(&format!("/a/default/nope/{hash}"), None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body.as_slice(), b"status 401");
    let (status, _headers, _body) =
        drive(&router, get(&format!("/i/default/nope/{hash}"), None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Unknown session: 410.
    let (status, _headers, body) =
        drive(&router, get(&format!("/a/other/tok/{hash}"), None, None)).await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body.as_slice(), b"status 410");
    // Unknown hash: 404 (a hash nobody carries, exact length like the Dart test).
    let (status, _headers, _body) =
        drive(&router, get("/a/default/tok/0123456789abcdef", None, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Art route serves the art store: empty until something is stored.
    let (status, _headers, _body) =
        drive(&router, get(&format!("/i/default/tok/{hash}"), None, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn art_route_serves_poster_banner_and_thumb_hashes() {
    let store = Arc::new(PictureStore::new());
    let jpeg = jpeg_like(200);
    let poster = store.put_art(ArtKind::Poster, &jpeg).unwrap();
    let webp = webp_like(100);
    let banner = store.put_art(ArtKind::Banner, &webp).unwrap();
    let router = art_router(picture_endpoints(&store));
    let (status, headers, body) = drive(
        &router,
        get(&format!("/i/default/tok/{poster}"), None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hdr(&headers, "content-type"), "image/jpeg");
    assert_eq!(body.as_slice(), jpeg.as_slice());
    let (status, headers, _body) = drive(
        &router,
        get(&format!("/i/default/tok/{banner}"), None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hdr(&headers, "content-type"), "image/webp");
    // Any swap clears the art.
    store.clear_art();
    let (status, _headers, _body) = drive(
        &router,
        get(&format!("/i/default/tok/{poster}"), None, None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn image_content_types_follow_the_magic_bytes() {
    let store = Arc::new(PictureStore::new());
    let router = avatar_router(picture_endpoints(&store));
    let cases: [(Vec<u8>, &str); 4] = [
        (jpeg_like(64), "image/jpeg"),
        (webp_like(64), "image/webp"),
        (gif_like(64), "image/gif"),
        (png_like(64), "image/png"),
    ];
    for (bytes, content_type) in cases {
        let hash = store.put_avatar(&bytes).unwrap();
        let (_status, headers, body) =
            drive(&router, get(&format!("/a/default/tok/{hash}"), None, None)).await;
        assert_eq!(hdr(&headers, "content-type"), content_type);
        assert_eq!(body.as_slice(), bytes.as_slice());
    }
}

#[test]
fn stored_hash_is_the_first_16_hex_chars_of_sha256() {
    let store = PictureStore::new();
    let png = png_like(64);
    let hash = store.put_avatar(&png).unwrap();
    let digest = Sha256::digest(&png);
    assert_eq!(hash, hex::encode(digest)[..16]);
    assert_eq!(store.avatar_for(&hash).as_deref(), Some(png.as_slice()));
}

#[test]
fn avatar_store_rejects_non_pictures_and_oversize() {
    let store = PictureStore::new();
    assert!(store.put_avatar(&[]).is_none());
    assert!(store.put_avatar(&vec![b'x'; 100]).is_none());
    assert!(
        store
            .put_avatar(&png_like(RelayConstants::MAX_AVATAR_BYTES))
            .is_some()
    );
    assert!(
        store
            .put_avatar(&png_like(RelayConstants::MAX_AVATAR_BYTES + 1))
            .is_none()
    );
    // Dropping a hash 404s the route (the member left or removed it).
    let png = png_like(32);
    let hash = store.put_avatar(&png).unwrap();
    store.drop_avatar(&hash);
    assert!(store.avatar_for(&hash).is_none());
}

#[test]
fn art_caps_come_from_the_core_constants() {
    let store = PictureStore::new();
    assert!(
        store
            .put_art(ArtKind::Poster, &png_like(RelayConstants::MAX_POSTER_BYTES))
            .is_some()
    );
    assert!(
        store
            .put_art(
                ArtKind::Poster,
                &png_like(RelayConstants::MAX_POSTER_BYTES + 1)
            )
            .is_none()
    );
    assert!(
        store
            .put_art(ArtKind::Banner, &png_like(RelayConstants::MAX_BANNER_BYTES))
            .is_some()
    );
    assert!(
        store
            .put_art(
                ArtKind::Banner,
                &png_like(RelayConstants::MAX_BANNER_BYTES + 1)
            )
            .is_none()
    );
    // Queue thumbs are capped like a poster.
    assert_eq!(ArtKind::Thumb.max_bytes(), RelayConstants::MAX_POSTER_BYTES);
}
