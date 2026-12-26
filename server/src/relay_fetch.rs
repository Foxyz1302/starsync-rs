// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/relay_fetch.rs
//! Server-fetch relay mode (`relay.fetch`, "Server fetches it"): the server
//! reads a link itself, once, into its relay buffers, and every viewer plays
//! from the buffers; the URL is never broadcast, queued for others to fetch,
//! or kept anywhere but inside the fetch.
//!
//! Port of the fetch parts of `packages/server/lib/src/relay_routes.dart`
//! (`ActiveRelay.fetchLink`, `relayBudgets`, `_piecesRate`), the
//! fetch-facing parts of `packages/server/lib/src/server_hub.dart`
//! (open-server and URL refusals, `fetchFailText`, `sanitizeMediaName`, the
//! warm-fetch wiring) and `packages/server/lib/src/queue_ops.dart`'s URL
//! rules (SRV-16). Server fetch now accepts public direct HTTP(S) media
//! only. It refuses private addresses and redirects, and never runs yt-dlp
//! on a room member's URL.
//!
//! # Hub / route wiring (integration seams)
//!
//! `hub.rs` and `relay_routes.rs` land in parallel workers; this module is
//! written to be callable from them as is:
//!
//! - The swap handler validates with [`check_server_fetch`] (URL first, then
//!   the open-server refusal — the exact Dart order and strings), then calls
//!   [`ServerFetch::fetch_link`], wires `on_fail` to
//!   `err { code: rejected, message: fetch_fail_text(why) }` plus the
//!   `fetch-fail` feed line, and re-points it with
//!   [`ServerFetch::set_on_fail`] when a promoted warm fetch becomes the
//!   media's relay.
//! - The warm relay (`ServerHub.syncWarm`) starts a fetch for Up next's
//!   first `how: server` item with [`ServerFetch::fetch_link_warm`]
//!   (media id -1) and [`ServerFetch::promote`]s it at the swap (same
//!   buffer, full budget). A failed warm fetch is not promoted:
//!   [`ServerFetch::failed`].
//! - `/r/...` viewers use [`ServerFetch::when_known`] (503 with
//!   `retry-after: 2` until the link is read, for at most
//!   `RelayConstants::RELAY_WAIT_SECS` — the "could not read the link"
//!   case), then [`ServerFetch::byte_buffer`] /
//!   [`ServerFetch::piece_buffer`] for the Range answer (headers within
//!   `RelayConstants::RELAY_HEADER_WAIT_MS`), the pieces playlist and
//!   `piece` reads. [`ServerFetch::buffer_at`] gives the track buffer as the
//!   shared [`TrackBuffer`] for rate and byte accounting.
//! - The queue-add path (`queue_ops.rs`) refuses with the same
//!   [`FETCH_NEEDS_HTTPS_URL`] / [`FETCH_NEEDS_PASSWORD`] messages.
//! - A fetch relay has no member source: `media.relay.source` stays absent
//!   and `sourceGone` never applies (Dart's `refreshRelaySource` and
//!   `_memberLeft` skip fetch relays). Retry/backoff/cancel live in the
//!   buffers (250 ms doubling to 8 s; [`LocalRelayFeed::cancel`]).
//!
//! This module targets the `TrackBuffer` trait of `crate::relay_buffer`
//! (`clock: FeedClock`, `detach(Arc<dyn RelayFeed>)`, `feed_bytes(Bytes)`);
//! `piece_buffer.rs`'s shim impl of it must be aligned with that trait by
//! the integration pass (its header note says the same).

use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use regex::Regex;
use tokio::sync::watch;
use url::{Host, Url};

use starsync_core::constants::RelayConstants;
use starsync_core::link_probe::{
    NOT_A_VIDEO_PAGE_TEXT, NOT_FOUND_TEXT, UNREACHABLE_TEXT, YtDlpResolver,
    play_error_text,
};
use starsync_core::logging::{create_logger, log_url};
use starsync_core::protocol::{ErrCode, MediaRelay, RelayTrackSpec};
use starsync_core::relay::{
    HttpRelayBytes, RelayError, RelayMedia, RelayTrack, relay_budgets, relay_budgets_with, relay_track_specs,
};
use starsync_core::relay_pieces::RelayPieceList;
use starsync_core::yt_dlp::YtDlp;

use crate::piece_buffer::{NextId, PieceBuffer};
use crate::relay_buffer::{
    LocalRelayFeed, RelayBuffer, RelayBufferOptions, RelayFeed, TrackBuffer,
};
use crate::relay_stats::{FeedClock, SourceRate, round_rate};

/// A non-http(s) URL for a server fetch, on a swap (`err { code: "bad" }`)
/// or a queue add (`bad message: ...`).
pub const FETCH_NEEDS_HTTPS_URL: &str = "relay fetch needs an http(s) url";

/// A server fetch on an open server (`err { code: "rejected" }`): it would
/// fetch any address it can reach (its own network, a VPN) for whoever asks.
pub const FETCH_NEEDS_PASSWORD: &str = "server fetch needs a server password";

/// Server fetch is available to room members, so it must never connect to
/// services on the host's own network. Be conservative about special ranges.
fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(a == 0 || a == 10 || a == 127 || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && (b == 168 || (b == 0 && c == 0)
                    || (b == 0 && c == 2) || (b == 88 && c == 99)))
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            (segments[0] & 0xe000) == 0x2000
                && segments[0] != 0x2002 // 6to4 embeds an IPv4 destination.
                && !(segments[0] == 0x2001 && segments[1] == 0)
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
        }
    }
}

async fn public_fetch_client(url: &Url) -> Result<reqwest::Client, RelayError> {
    let port = url.port_or_known_default().ok_or_else(|| RelayError::from("invalid fetch port"))?;
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10));
    match url.host().ok_or_else(|| RelayError::from("missing fetch host"))? {
        Host::Domain(host) => {
            let mut addresses = tokio::net::lookup_host((host, port)).await
                .map_err(|_| RelayError::from("cannot resolve fetch host"))?;
            let first = addresses.next().ok_or_else(|| RelayError::from("cannot resolve fetch host"))?;
            if !public_ip(first.ip()) || addresses.any(|addr| !public_ip(addr.ip())) {
                return Err(RelayError::from("server fetch refused a private address"));
            }
            // reqwest uses this pinned address for every range request.
            builder = builder.resolve(host, first);
        }
        Host::Ipv4(ip) if !public_ip(IpAddr::V4(ip)) => {
            return Err(RelayError::from("server fetch refused a private address"));
        }
        Host::Ipv6(ip) if !public_ip(IpAddr::V6(ip)) => {
            return Err(RelayError::from("server fetch refused a private address"));
        }
        _ => {}
    }
    builder.build().map_err(|_| RelayError::from("cannot configure server fetch"))
}

struct PublicFetchMedia(Url);

#[async_trait::async_trait]
impl RelayMedia for PublicFetchMedia {
    async fn open(&self) -> Result<Vec<RelayTrack>, RelayError> {
        let client = public_fetch_client(&self.0).await?;
        let bytes = HttpRelayBytes::with_options(
            self.0.clone(), indexmap::IndexMap::new(),
            RelayConstants::RELAY_UPSTREAM_CHUNK_BYTES as u64, Some(client),
        );
        Ok(vec![RelayTrack::bytes(String::new(), Arc::new(bytes))])
    }

    async fn close(&self) -> Result<(), RelayError> { Ok(()) }
}

/// The head of what the swapper reads when the server cannot fetch a link.
pub const FETCH_FAIL_HEAD: &str = "The server can't fetch this link";

/// The reason when yt-dlp failed and the server has no cookies (they might
/// have helped).
pub const FETCH_FAIL_COOKIES: &str = "it has no cookies (set them in Settings \u{2192} Player \u{2192} yt-dlp on the hosting app, or --yt-dlp-cookies)";

/// Why a fetch cannot start: the error code of the `err` frame and its
/// message (people-readable, the Dart strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchRefusal {
    pub code: ErrCode,
    pub message: &'static str,
}

impl fmt::Display for FetchRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Media names are shown to everyone and must never carry a URL (api_key
/// etc.). A URL-looking name is reduced to its last path segment, no
/// query/fragment. (`ServerHub.sanitizeMediaName`; used for a fetch's name
/// and by the swap/queue paths.)
pub fn sanitize_media_name(name: &str) -> String {
    static SCHEME: OnceLock<Regex> = OnceLock::new();
    let scheme = SCHEME
        .get_or_init(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9+.-]*://").expect("a static, valid regex"));
    let trimmed = name.trim();
    if !scheme.is_match(trimmed) {
        return name.to_string();
    }
    let segments: Vec<String> = Url::parse(trimmed)
        .map(|url| {
            url.path()
                .split('/')
                .filter(|segment| !segment.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    match segments.last() {
        Some(last) => last.clone(),
        None => "media".to_string(),
    }
}

/// Parses and normalizes a server-fetch URL: http(s) with a host, nothing
/// else (a file:, a relative reference, an empty host — all refused with
/// [`FETCH_NEEDS_HTTPS_URL`]). The parse normalizes the scheme and host case
/// and drops default ports, so the server reads what it validated.
pub fn parse_fetch_url(raw: Option<&str>) -> Result<Url, FetchRefusal> {
    let refusal = FetchRefusal {
        code: ErrCode::Bad,
        message: FETCH_NEEDS_HTTPS_URL,
    };
    match raw {
        Some(text) if text.trim() == text
            && !text.chars().any(char::is_control)
            && (text.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
                || text.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))) => match Url::parse(text) {
            Ok(url)
                if matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some_and(|host| !host.is_empty()) =>
            {
                Ok(url)
            }
            _ => Err(refusal),
        },
        _ => Err(refusal),
    }
}

/// The server-fetch gate the swap handler and the queue-add path share:
/// an http(s) URL first, then the open-server refusal — the Dart order, so
/// an open server answers the URL error for a bad link, not the password
/// one.
pub fn check_server_fetch(
    raw: Option<&str>,
    server_has_password: bool,
) -> Result<Url, FetchRefusal> {
    let url = parse_fetch_url(raw)?;
    if !server_has_password {
        return Err(FetchRefusal {
            code: ErrCode::Rejected,
            message: FETCH_NEEDS_PASSWORD,
        });
    }
    Ok(url)
}

/// What the swapper reads when the server cannot fetch a link (`why` from
/// the relay). A yt-dlp failure on a server without cookies says so, unless
/// cookies would not help (unknown site, gone, unreachable).
/// (`ServerHub.fetchFailText`.)
pub fn fetch_fail_text(why: &str, yt_dlp: Option<&YtDlp>) -> String {
    let plain = play_error_text(why);
    let cookies_might_help = yt_dlp.is_some_and(|y| {
        y.enabled()
            && why.contains("yt-dlp")
            && ![NOT_A_VIDEO_PAGE_TEXT, NOT_FOUND_TEXT, UNREACHABLE_TEXT].contains(&plain.as_str())
            && y.cookies().read_with_count(false).is_none()
    });
    if cookies_might_help {
        format!("{FETCH_FAIL_HEAD}: {FETCH_FAIL_COOKIES}")
    } else {
        format!("{FETCH_FAIL_HEAD}: {why}")
    }
}

/// Bytes per second a pieces track is assumed to need before its first
/// pieces arrive (its share of the budget, its distances): 4 Mbit/s for
/// video, 160 kbit/s for audio (`_piecesRate`).
fn pieces_rate(kind: &str) -> f64 {
    if kind == "audio" { 20000.0 } else { 500000.0 }
}

/// Pull ids: the tracks of one fetch share one sequence (`ActiveRelay._nextId`).
fn shared_ids() -> NextId {
    let counter = Arc::new(AtomicU64::new(0));
    Arc::new(move || counter.fetch_add(1, Ordering::Relaxed) + 1)
}

fn boxed_ids(ids: &NextId) -> Box<dyn Fn() -> u64 + Send + Sync> {
    let ids = Arc::clone(ids);
    Box::new(move || ids())
}

/// Who the hub hears from the fetch.
pub type OnLiveChanged = Arc<dyn Fn(Arc<ServerFetch>) + Send + Sync>;
/// Who the hub hears from a failed fetch: the reason (`onFail`).
pub type OnFail = Arc<dyn Fn(&str) + Send + Sync>;

/// One track as the fetcher read it: its kind, a byte size or a piece list
/// (`_TrackInfo`). Kept so `promote` can re-split the budgets.
#[derive(Debug, Clone)]
struct TrackInfo {
    kind: String,
    /// A byte track's size; `None` for pieces.
    size: Option<u64>,
    /// A pieces track's shape; `None` for bytes.
    pieces: Option<RelayPieceList>,
}

/// One track's buffer: bytes ([`RelayBuffer`]) or pieces
/// ([`PieceBuffer`]) — the two arms of the Dart `b is RelayBuffer` /
/// `b is PieceBuffer` checks, as concrete handles.
#[derive(Clone)]
enum TrackBuf {
    Bytes(RelayBuffer),
    Pieces(PieceBuffer),
}

impl TrackBuf {
    fn as_track_buffer(&self) -> Arc<dyn TrackBuffer> {
        match self {
            TrackBuf::Bytes(buffer) => Arc::new(buffer.clone()),
            TrackBuf::Pieces(buffer) => Arc::new(buffer.clone()),
        }
    }

    fn dispose(&self) {
        match self {
            TrackBuf::Bytes(buffer) => buffer.dispose(),
            TrackBuf::Pieces(buffer) => buffer.dispose(),
        }
    }

    fn set_budgets(&self, ahead: u64, back: u64) {
        match self {
            TrackBuf::Bytes(buffer) => buffer.set_budgets(ahead, back),
            TrackBuf::Pieces(buffer) => buffer.set_budget(ahead, back),
        }
    }

    fn live(&self) -> bool {
        match self {
            TrackBuf::Bytes(buffer) => buffer.live(),
            TrackBuf::Pieces(buffer) => buffer.live(),
        }
    }

    fn cached_bytes(&self) -> u64 {
        match self {
            TrackBuf::Bytes(buffer) => buffer.cached_bytes(),
            TrackBuf::Pieces(buffer) => buffer.cached_bytes(),
        }
    }

    fn bytes_from_feed(&self) -> u64 {
        match self {
            TrackBuf::Bytes(buffer) => buffer.bytes_from_feed(),
            TrackBuf::Pieces(buffer) => buffer.bytes_from_feed(),
        }
    }

    fn bytes_to_viewers(&self) -> u64 {
        match self {
            TrackBuf::Bytes(buffer) => buffer.bytes_to_viewers(),
            TrackBuf::Pieces(buffer) => buffer.bytes_to_viewers(),
        }
    }
}

/// The mutable state of one fetch.
struct FetchState {
    /// The media it relays; -1 while it is warm.
    media_id: i64,
    name: String,
    /// The Up next item it was started for (the warm relay); kept once
    /// promoted, so the `/r/.../<queueId>/...` URLs keep working.
    queue_id: Option<String>,
    warm: bool,
    /// The fetch could not read the link.
    failed: bool,
    disposed: bool,
    /// `media.relay.tracks`: empty for one file.
    tracks: Vec<RelayTrackSpec>,
    /// What the fetcher read, per track, for the budgets.
    infos: Vec<TrackInfo>,
    /// One per track, in track order.
    buffers: Vec<TrackBuf>,
}

/// The server's own fetch of a link: one buffer per track and where the
/// bytes come from (the fetch arm of the Dart `ActiveRelay`; a member-fed
/// relay is the hub's). The current media's relay, or the warm relay of Up
/// next's first item (keyed by its queue id), which a swap of that item
/// [`promote`](Self::promote)s to the current one, buffer and all.
///
/// - Created with [`ServerFetch::fetch_link`] (or
///   [`ServerFetch::fetch_link_warm`]); the link is probed and opened in a
///   spawned task: a file becomes one byte track, a page yt-dlp's tracks
///   (bytes or pieces).
/// - `failed` says the link could not be read (`on_fail` heard the reason);
///   the fetch stays until dropped, `/r` answers 503 through
///   [`when_known`](Self::when_known).
/// - The URL never leaves the fetch: it lives only inside the media handle
///   and the log line (query redacted).
pub struct ServerFetch {
    state: RwLock<FetchState>,
    /// Marks the tracks being known (the Dart `_known` completer).
    known_tx: watch::Sender<bool>,
    known_rx: watch::Receiver<bool>,
    /// Shared by the tracks: time any of them waits on the source.
    clock: FeedClock,
    /// The source rate over the shared clock (`_rate`).
    rate: Mutex<SourceRate>,
    /// Pull ids: the tracks of one fetch share one sequence.
    ids: NextId,
    /// The link's media, kept so [`dispose`](Self::dispose) closes it. Its
    /// URL is private to it.
    media: Mutex<Option<Arc<dyn RelayMedia>>>,
    /// One per track: the fetch reading into its buffer.
    local: Mutex<Vec<Arc<LocalRelayFeed>>>,
    on_live_changed: Mutex<Option<OnLiveChanged>>,
    on_fail: Mutex<Option<OnFail>>,
}

impl ServerFetch {
    fn new_fetch(
        media_id: i64,
        name: String,
        queue_id: Option<String>,
        on_live_changed: Option<OnLiveChanged>,
        on_fail: Option<OnFail>,
    ) -> Arc<ServerFetch> {
        let (known_tx, known_rx) = watch::channel(false);
        Arc::new(ServerFetch {
            state: RwLock::new(FetchState {
                media_id,
                name,
                queue_id: queue_id.clone(),
                warm: queue_id.is_some(),
                failed: false,
                disposed: false,
                tracks: Vec::new(),
                infos: Vec::new(),
                buffers: Vec::new(),
            }),
            known_tx,
            known_rx,
            clock: FeedClock::new(),
            rate: Mutex::new(SourceRate::new()),
            ids: shared_ids(),
            media: Mutex::new(None),
            local: Mutex::new(Vec::new()),
            on_live_changed: Mutex::new(on_live_changed),
            on_fail: Mutex::new(on_fail),
        })
    }

    /// The server reads `url` itself: a media file as is, a web page through
    /// `yt_dlp` (one file, video + audio tracks, or segmented playlists).
    /// The probe and the open run in a spawned task; `on_live_changed` fires
    /// once the tracks are known and attached, `on_fail` with the reason
    /// when the link cannot be read. With `queue_id` it is that Up next
    /// item's warm relay (`ActiveRelay.fetchLink`).
    pub fn fetch_link(
        media_id: i64,
        name: impl Into<String>,
        url: Url,
        _yt_dlp: Option<Arc<dyn YtDlpResolver>>,
        queue_id: Option<String>,
        on_live_changed: OnLiveChanged,
        on_fail: Option<OnFail>,
    ) -> Arc<ServerFetch> {
        let name = name.into();
        let fetch = Self::new_fetch(
            media_id,
            name.clone(),
            queue_id.clone(),
            Some(on_live_changed),
            on_fail,
        );
        let warm_note = match &queue_id {
            Some(id) => format!(" (warm, Up next {id})"),
            None => String::new(),
        };
        create_logger("relay").info(format!(
            "relay fetch of \"{name}\"{warm_note}: {}",
            log_url(url.as_str())
        ));
        let media: Arc<dyn RelayMedia> = Arc::new(PublicFetchMedia(url));
        *fetch.media.lock() = Some(Arc::clone(&media));
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let task = Arc::clone(&fetch);
                handle.spawn(async move {
                    task.open_media(media).await;
                });
            }
            Err(_) => {
                // No runtime: nothing can ever be read here; say so instead
                // of leaving the fetch stuck at "not known".
                create_logger("relay").warning("relay fetch: no async runtime to read the link in");
                fetch.fail("cannot read the link: no async runtime");
            }
        }
        fetch
    }

    /// The warm fetch of Up next item `queue_id` (`fetchLink` with
    /// `queueId`): its fetch starts now, ahead of the swap that promotes it.
    pub fn fetch_link_warm(
        queue_id: &str,
        name: impl Into<String>,
        url: Url,
        yt_dlp: Option<Arc<dyn YtDlpResolver>>,
        on_live_changed: OnLiveChanged,
    ) -> Arc<ServerFetch> {
        Self::fetch_link(
            -1,
            name,
            url,
            yt_dlp,
            Some(queue_id.to_string()),
            on_live_changed,
            None,
        )
    }

    // ------------------------------------------------------------ accessors

    /// The media it relays (-1 while it is warm).
    pub fn media_id(&self) -> i64 {
        self.state.read().media_id
    }

    pub fn name(&self) -> String {
        self.state.read().name.clone()
    }

    /// The Up next item it was started for; kept once promoted.
    pub fn queue_id(&self) -> Option<String> {
        self.state.read().queue_id.clone()
    }

    /// Up next's first item, before it goes up.
    pub fn is_warm(&self) -> bool {
        self.state.read().warm
    }

    /// The server reads the link itself: always true (a fetch relay is the
    /// fetch arm of the hub's relay).
    pub fn is_fetch(&self) -> bool {
        true
    }

    /// A fetch relay has no member source: no token, and `sourceGone` never
    /// applies.
    pub fn has_source(&self) -> bool {
        false
    }

    /// The fetch could not read the link (the swapper already heard why):
    /// a warm relay with this set is not promoted.
    pub fn failed(&self) -> bool {
        self.state.read().failed
    }

    pub fn is_disposed(&self) -> bool {
        self.state.read().disposed
    }

    /// `media.relay.tracks`: empty for one file; set once the link has been
    /// read (together with [`live`](Self::live)).
    pub fn tracks(&self) -> Vec<RelayTrackSpec> {
        self.state.read().tracks.clone()
    }

    /// Bytes can flow: every track's buffer has its feed and content.
    pub fn live(&self) -> bool {
        let st = self.state.read();
        !st.buffers.is_empty() && st.buffers.iter().all(TrackBuf::live)
    }

    /// The tracks are known (the link has been read).
    pub fn known(&self) -> bool {
        *self.known_rx.borrow() && !self.is_disposed() && !self.state.read().buffers.is_empty()
    }

    /// Waits until the tracks are known, up to
    /// [`RelayConstants::RELAY_WAIT_SECS`] (a viewer request then answers
    /// 503 `relay source not connected`).
    pub async fn when_known(&self) -> bool {
        let mut known = self.known_rx.clone();
        if !*known.borrow() {
            let _ = tokio::time::timeout(
                Duration::from_secs(RelayConstants::RELAY_WAIT_SECS),
                known.changed(),
            )
            .await;
        }
        self.known()
    }

    fn buffer_index(&self, track: Option<usize>) -> Option<usize> {
        let st = self.state.read();
        match track {
            // The single-file URL: one file, no named tracks.
            None if st.tracks.is_empty() && st.buffers.len() == 1 => Some(0),
            Some(index) if index < st.buffers.len() => Some(index),
            _ => None,
        }
    }

    /// The buffer of `track` (`None`: the single-file URL, only for one
    /// file) as the shared [`TrackBuffer`], for `ready` and byte
    /// accounting. `None` when there is no such track.
    pub fn buffer_at(&self, track: Option<usize>) -> Option<Arc<dyn TrackBuffer>> {
        let index = self.buffer_index(track)?;
        let buffer = self.state.read().buffers.get(index)?.clone();
        Some(buffer.as_track_buffer())
    }

    /// The byte buffer of `track` (`None`: the single-file URL), for the
    /// Range read. `None` when that track is pieces or does not exist.
    pub fn byte_buffer(&self, track: Option<usize>) -> Option<RelayBuffer> {
        let index = self.buffer_index(track)?;
        match self.state.read().buffers.get(index)? {
            TrackBuf::Bytes(buffer) => Some(buffer.clone()),
            TrackBuf::Pieces(_) => None,
        }
    }

    /// The pieces buffer of `track` (`None`: the single-file URL), for the
    /// playlist and piece reads. `None` when that track is bytes or does
    /// not exist.
    pub fn piece_buffer(&self, track: Option<usize>) -> Option<PieceBuffer> {
        let index = self.buffer_index(track)?;
        match self.state.read().buffers.get(index)? {
            TrackBuf::Bytes(_) => None,
            TrackBuf::Pieces(buffer) => Some(buffer.clone()),
        }
    }

    // ------------------------------------------------------- byte accounting

    /// Bytes the buffers hold now.
    pub fn cached_bytes(&self) -> u64 {
        self.state
            .read()
            .buffers
            .iter()
            .map(TrackBuf::cached_bytes)
            .sum()
    }

    /// Bytes the fetch has read so far (all tracks).
    pub fn bytes_from_feed(&self) -> u64 {
        self.state
            .read()
            .buffers
            .iter()
            .map(TrackBuf::bytes_from_feed)
            .sum()
    }

    /// Bytes served to viewers so far (all tracks).
    pub fn bytes_to_viewers(&self) -> u64 {
        self.state
            .read()
            .buffers
            .iter()
            .map(TrackBuf::bytes_to_viewers)
            .sum()
    }

    /// Takes the bytes the fetch sent so far, for [`rate`](Self::rate); the
    /// hub calls it once a second.
    pub fn sample_rate(&self) {
        let total = self.bytes_from_feed();
        self.rate.lock().sample(total, self.clock.busy());
    }

    /// Bytes per second the fetch delivers while the buffer asks for bytes
    /// (`media.relay.rate`); 0 until measured.
    pub fn rate(&self) -> i64 {
        self.rate.lock().rate()
    }

    /// The media's average bytes per second for a `duration` in seconds
    /// (`media.relay.need`): byte tracks by size, pieces tracks from the
    /// pieces in so far; 0 while any track is unknown.
    pub fn need(&self, duration: f64) -> i64 {
        let st = self.state.read();
        if st.buffers.is_empty() {
            return 0;
        }
        let mut total = 0.0;
        for buffer in &st.buffers {
            match buffer {
                TrackBuf::Bytes(buffer) => {
                    let size = buffer.size();
                    if size == 0 || duration <= 0.0 {
                        return 0;
                    }
                    total += size as f64 / duration;
                }
                TrackBuf::Pieces(buffer) => {
                    let Some(bytes_per_sec) = buffer.bytes_per_sec() else {
                        return 0;
                    };
                    total += bytes_per_sec;
                }
            }
        }
        round_rate(total)
    }

    // ------------------------------------------------------------ lifecycle

    /// Re-points the failure listener: the hub sets the promoted warm
    /// fetch's so the swap's `failed` closure answers the swapper
    /// (`active.onFail = failed`).
    pub fn set_on_fail(&self, on_fail: Option<OnFail>) {
        *self.on_fail.lock() = on_fail;
    }

    fn mark_known(&self) {
        let _ = self.known_tx.send(true);
    }

    fn fire_live_changed(self: &Arc<Self>) {
        if let Some(on_live_changed) = self.on_live_changed.lock().clone() {
            on_live_changed(Arc::clone(self));
        }
    }

    /// The fetch could not read the link: `failed` goes up and the hub
    /// hears the reason (the swapper's error and the `fetch-fail` feed line
    /// are the listener's).
    fn fail(&self, reason: &str) {
        {
            let mut st = self.state.write();
            if st.disposed {
                return;
            }
            st.failed = true;
        }
        if let Some(on_fail) = self.on_fail.lock().clone() {
            on_fail(reason);
        }
    }

    /// The warm relay becomes media `media_id`'s: its buffer and feed carry
    /// on, with the full budget.
    pub fn promote(&self, media_id: i64) {
        {
            let mut st = self.state.write();
            st.media_id = media_id;
            st.warm = false;
        }
        self.budget();
    }

    /// The tracks share the budget by size: a warm relay's small one
    /// ([`RelayConstants::RELAY_WARM_AHEAD_BYTES`]), else the full one
    /// (`_budget`). Nothing to split before the link has been read.
    fn budget(&self) {
        let (warm, sizes, buffers) = {
            let st = self.state.read();
            if st.infos.is_empty() {
                return;
            }
            let sizes: Vec<u64> = st
                .infos
                .iter()
                .map(|info| {
                    info.size.unwrap_or_else(|| {
                        (pieces_rate(&info.kind)
                            * info
                                .pieces
                                .as_ref()
                                .map(RelayPieceList::duration)
                                .unwrap_or(0.0))
                        .round() as u64
                    })
                })
                .collect();
            (st.warm, sizes, st.buffers.clone())
        };
        let budgets = if warm {
            relay_budgets_with(
                &sizes,
                RelayConstants::RELAY_WARM_AHEAD_BYTES as u64,
                RelayConstants::RELAY_WARM_BACK_BYTES as u64,
            )
        } else {
            relay_budgets(&sizes)
        };
        for (buffer, (ahead, back)) in buffers.iter().zip(budgets) {
            buffer.set_budgets(ahead, back);
        }
    }

    /// Reads the media's tracks and their infos, in order (the fetch is
    /// sequential like the Dart list literal: a playlist is fetched here, a
    /// file's size asked with a first ranged GET).
    async fn read_tracks(
        media: &Arc<dyn RelayMedia>,
    ) -> Result<Vec<(RelayTrack, TrackInfo)>, RelayError> {
        let tracks = media.open().await?;
        let mut out = Vec::with_capacity(tracks.len());
        for track in tracks {
            let info = if let Some(pieces) = track.pieces.as_ref() {
                TrackInfo {
                    kind: track.kind.clone(),
                    size: None,
                    pieces: Some(pieces.list().await?),
                }
            } else {
                let bytes = track
                    .bytes
                    .as_ref()
                    .ok_or_else(|| RelayError::from("relay track has neither bytes nor pieces"))?;
                TrackInfo {
                    kind: track.kind.clone(),
                    size: Some(bytes.size().await?),
                    pieces: None,
                }
            };
            out.push((track, info));
        }
        Ok(out)
    }

    /// The spawned fetch task's body: read the link, log ready, install the
    /// tracks; a failure is reported through `on_fail`. The link's probe
    /// errors carry the relay refusals' exact texts (not a video page, a
    /// live stream, DRM, ...).
    async fn open_media(self: &Arc<Self>, media: Arc<dyn RelayMedia>) {
        let sw = Instant::now();
        match Self::read_tracks(&media).await {
            Ok(opened) => {
                if self.is_disposed() {
                    return;
                }
                create_logger("relay").info(format!(
                    "relay fetch of \"{}\" ready in {} ms: {}",
                    self.name(),
                    sw.elapsed().as_millis(),
                    describe_infos(&opened)
                ));
                self.install(opened);
                if !self.is_disposed() {
                    self.fire_live_changed();
                }
            }
            Err(error) => {
                create_logger("relay").warning(format!(
                    "relay fetch of \"{}\": cannot read the link after {} ms: {error}",
                    self.name(),
                    sw.elapsed().as_millis()
                ));
                self.fail(&error.to_string());
            }
        }
    }

    /// Sets the tracks from what the fetcher read: specs (empty for one
    /// file), one buffer per track sharing the pull ids and the clock, the
    /// budgets, then one [`LocalRelayFeed`] per track pulling into its
    /// buffer (`_setTracks` + `_attachAll`). Runs after the last `await`,
    /// so a `dispose` that raced the open is caught here.
    fn install(&self, opened: Vec<(RelayTrack, TrackInfo)>) {
        let tracks: Vec<RelayTrack> = opened.iter().map(|(track, _)| track.clone()).collect();
        let infos: Vec<TrackInfo> = opened.into_iter().map(|(_, info)| info).collect();
        let specs = relay_track_specs(&tracks);
        let specs = if MediaRelay::valid_tracks(&specs) {
            specs
        } else {
            Vec::new()
        };
        let buffers: Vec<TrackBuf> = build_buffers(&specs, &self.ids);
        {
            let mut st = self.state.write();
            if st.disposed {
                return;
            }
            st.tracks = specs;
            st.infos = infos.clone();
            st.buffers = buffers;
        }
        self.mark_known();
        self.budget();
        let buffers_now: Vec<TrackBuf> = self.state.read().buffers.clone();
        for buffer in &buffers_now {
            buffer.as_track_buffer().set_clock(self.clock.clone());
        }
        let mut feeds = Vec::new();
        let st = self.state.read();
        if st.disposed {
            return;
        }
        for (index, buffer) in st.buffers.iter().enumerate() {
            let (Some(track), Some(info)) = (tracks.get(index), infos.get(index)) else {
                break;
            };
            let feed = Arc::new(LocalRelayFeed::new(track.clone(), buffer.as_track_buffer()));
            let as_feed: Arc<dyn RelayFeed> = feed.clone();
            match buffer {
                TrackBuf::Bytes(buffer) => {
                    if let Some(size) = info.size {
                        buffer.attach(as_feed, size);
                    }
                }
                TrackBuf::Pieces(buffer) => {
                    if let Some(list) = &info.pieces {
                        buffer.attach(as_feed, list.clone());
                    }
                }
            }
            feeds.push(feed);
        }
        // Match dispose's state -> local lock order so it cannot drain
        // the feeds between attachment and publication.
        *self.local.lock() = feeds;
        drop(st);
    }

    /// Drops the buffers, wakes `when_known` waiters, and closes the local
    /// feeds and the link's media (the buffers are memory only: that is the
    /// whole cleanup). In flight pulls are cancelled by the feeds' close.
    pub fn dispose(&self) {
        let (buffers, feeds, media) = {
            let mut st = self.state.write();
            if st.disposed {
                return;
            }
            st.disposed = true;
            let buffers = std::mem::take(&mut st.buffers);
            (
                buffers,
                std::mem::take(&mut *self.local.lock()),
                self.media.lock().take(),
            )
        };
        for buffer in &buffers {
            buffer.dispose();
        }
        self.mark_known();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    for feed in feeds {
                        feed.close().await;
                    }
                    if let Some(media) = media {
                        let _ = media.close().await;
                    }
                });
            }
            Err(_) => {
                // No runtime: no feed task was ever spawned, nothing to close.
            }
        }
    }
}

/// One [`RelayBuffer`] when the specs name no tracks, else a
/// [`PieceBuffer`] for a pieces track and a [`RelayBuffer`] for a byte one,
/// all sharing the pull-id sequence (`_setTracks`).
fn build_buffers(specs: &[RelayTrackSpec], ids: &NextId) -> Vec<TrackBuf> {
    if specs.is_empty() {
        return vec![TrackBuf::Bytes(RelayBuffer::with_options(
            RelayBufferOptions {
                next_id: Some(boxed_ids(ids)),
                ..RelayBufferOptions::default()
            },
        ))];
    }
    specs
        .iter()
        .map(|spec| {
            if spec.pieces {
                TrackBuf::Pieces(
                    PieceBuffer::builder()
                        .rate(pieces_rate(&spec.kind))
                        .next_id(Arc::clone(ids))
                        .build(),
                )
            } else {
                TrackBuf::Bytes(RelayBuffer::with_options(RelayBufferOptions {
                    next_id: Some(boxed_ids(ids)),
                    ..RelayBufferOptions::default()
                }))
            }
        })
        .collect()
}

/// The ready log line's per-track text (`'file 123 bytes'`, `'video 45 pieces'`).
fn describe_infos(opened: &[(RelayTrack, TrackInfo)]) -> String {
    opened
        .iter()
        .map(|(track, info)| match (&info.size, &info.pieces) {
            (Some(size), _) => format!(
                "{} {size} bytes",
                if track.kind.is_empty() {
                    "file"
                } else {
                    track.kind.as_str()
                }
            ),
            (None, Some(list)) => format!("{} {} pieces", track.kind, list.len()),
            _ => track.kind.clone(),
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use bytes::Bytes;
    use futures_util::stream::{self, StreamExt};
    use starsync_core::relay::{RelayByteStream, RelayBytes, RelayPieces};
    use starsync_core::relay_pieces::RelayPiece;

    // ------------------------------------------------------------- fakes

    /// A whole media in memory: the "fake transport" the fetch reads.
    struct FakeBytes {
        data: Arc<Vec<u8>>,
    }

    impl FakeBytes {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data: Arc::new(data),
            }
        }
    }

    #[async_trait]
    impl RelayBytes for FakeBytes {
        async fn size(&self) -> Result<u64, RelayError> {
            Ok(self.data.len() as u64)
        }

        fn read(&self, start: u64, end: u64) -> RelayByteStream {
            let chunk = if start <= end && (end as usize) < self.data.len() {
                self.data[start as usize..=(end as usize)].to_vec()
            } else {
                Vec::new()
            };
            stream::once(async move { Ok(Bytes::from(chunk)) }).boxed()
        }

        async fn close(&self) -> Result<(), RelayError> {
            Ok(())
        }
    }

    /// A two-segment pieces track: an init section and two 4 s segments.
    struct FakePieces;

    #[async_trait]
    impl RelayPieces for FakePieces {
        async fn list(&self) -> Result<RelayPieceList, RelayError> {
            Ok(RelayPieceList::new(vec![
                RelayPiece::init(),
                RelayPiece::segment(4.0, Some(0), None, None, false),
                RelayPiece::segment(4.0, Some(0), None, None, false),
            ]))
        }

        fn read(&self, _index: u64) -> RelayByteStream {
            stream::once(async { Ok(Bytes::from_static(b"piece")) }).boxed()
        }

        async fn close(&self) -> Result<(), RelayError> {
            Ok(())
        }
    }

    struct FakeMedia {
        tracks: Vec<RelayTrack>,
    }

    #[async_trait]
    impl RelayMedia for FakeMedia {
        async fn open(&self) -> Result<Vec<RelayTrack>, RelayError> {
            Ok(self.tracks.clone())
        }

        async fn close(&self) -> Result<(), RelayError> {
            Ok(())
        }
    }

    fn test_fetch(name: &str, queue_id: Option<&str>) -> Arc<ServerFetch> {
        ServerFetch::new_fetch(-1, name.to_string(), queue_id.map(String::from), None, None)
    }

    // ------------------------------------------------------------ refusal rules

    #[test]
    fn only_http_s_urls_with_a_host_are_fetched() {
        assert_eq!(FETCH_NEEDS_HTTPS_URL, "relay fetch needs an http(s) url");
        assert_eq!(FETCH_NEEDS_PASSWORD, "server fetch needs a server password");
        // Valid: parsed and normalized.
        let ok = parse_fetch_url(Some("HTTP://Example.COM:80/a/b.mkv?api_key=KEY")).unwrap();
        assert_eq!(ok.as_str(), "http://example.com/a/b.mkv?api_key=KEY");
        let tls = parse_fetch_url(Some("https://[2001:db8::1]:8443/v.mp4")).unwrap();
        assert_eq!(tls.host_str(), Some("[2001:db8::1]"));
        // Refused, with the exact message and code.
        for bad in [
            "",
            "file:///etc/passwd",
            "ftp://x/y",
            "http://",
            "/etc/passwd",
            "example.com/x",
            "http:relative",
            "https://example.com/video\n",
        ] {
            let err = parse_fetch_url(Some(bad)).unwrap_err();
            assert_eq!(
                (err.code, err.message),
                (ErrCode::Bad, FETCH_NEEDS_HTTPS_URL),
                "{bad}"
            );
        }
        assert_eq!(
            parse_fetch_url(None).unwrap_err().message,
            FETCH_NEEDS_HTTPS_URL
        );
    }

    #[test]
    fn server_fetch_refuses_internal_ip_ranges() {
        for text in [
            "127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1",
            "169.254.169.254", "100.64.0.1", "0.0.0.0", "224.0.0.1",
            "::1", "fe80::1", "fc00::1", "::ffff:127.0.0.1",
            "2001:db8::1", "2002:c0a8:101::1",
        ] {
            assert!(!public_ip(text.parse().unwrap()), "{text}");
        }
        for text in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(public_ip(text.parse().unwrap()), "{text}");
        }
    }

    #[tokio::test]
    async fn public_fetch_client_rejects_private_literals_before_connecting() {
        for text in ["http://127.0.0.1/video.mp4", "http://169.254.169.254/latest/meta-data/", "http://[::1]/video.mp4"] {
            assert!(public_fetch_client(&Url::parse(text).unwrap()).await.is_err(), "{text}");
        }
        assert!(public_fetch_client(&Url::parse("https://1.1.1.1/video.mp4").unwrap()).await.is_ok());
    }

    #[test]
    fn an_open_server_refuses_to_fetch_after_the_url_check() {
        assert!(check_server_fetch(Some("https://x/y.mp4"), true).is_ok());
        let open = check_server_fetch(Some("https://x/y.mp4"), false).unwrap_err();
        assert_eq!(
            (open.code, open.message),
            (ErrCode::Rejected, FETCH_NEEDS_PASSWORD)
        );
        // The URL error wins over the password error (the Dart order).
        let both = check_server_fetch(Some("file:///x"), false).unwrap_err();
        assert_eq!(both.code, ErrCode::Bad);
        assert_eq!(both.message, FETCH_NEEDS_HTTPS_URL);
    }

    #[test]
    fn media_names_carry_no_url() {
        assert_eq!(
            sanitize_media_name("http://j:8096/Videos/1/stream.mkv?api_key=SECRET#x"),
            "stream.mkv"
        );
        assert_eq!(sanitize_media_name("movie.mkv"), "movie.mkv");
        assert_eq!(sanitize_media_name("http://j"), "media");
        assert_eq!(
            sanitize_media_name("https://host/a/title.webm"),
            "title.webm"
        );
        assert_eq!(sanitize_media_name("  plain name  "), "  plain name  ");
    }

    #[test]
    fn pieces_rate_is_video_4mbit_audio_160kbit() {
        assert_eq!(pieces_rate("video"), 500000.0);
        assert_eq!(pieces_rate("audio"), 20000.0);
        assert_eq!(pieces_rate(""), 500000.0);
    }

    #[test]
    fn fetch_fail_text_says_cookies_only_when_they_would_help() {
        let dir = tempfile::tempdir().unwrap();
        let yt_dlp = YtDlp::with_options(
            dir.path().to_string_lossy().to_string(),
            true,
            Duration::from_secs(3600),
        );
        // A yt-dlp failure without cookies: the cookies hint.
        assert_eq!(
            fetch_fail_text("yt-dlp failed (HTTP Error 412)", Some(&yt_dlp)),
            format!("{FETCH_FAIL_HEAD}: {FETCH_FAIL_COOKIES}")
        );
        // A link yt-dlp does not know: cookies would not help.
        let unsupported = "yt-dlp: ERROR: Unsupported URL";
        assert_eq!(play_error_text(unsupported), NOT_A_VIDEO_PAGE_TEXT);
        assert_eq!(
            fetch_fail_text(unsupported, Some(&yt_dlp)),
            format!("{FETCH_FAIL_HEAD}: {unsupported}")
        );
        // With cookies: the raw reason.
        std::fs::write(
            dir.path().join("cookies.txt"),
            "# Netscape HTTP Cookie File\n",
        )
        .unwrap();
        assert_eq!(
            fetch_fail_text("yt-dlp failed (HTTP Error 412)", Some(&yt_dlp)),
            format!("{FETCH_FAIL_HEAD}: yt-dlp failed (HTTP Error 412)")
        );
        // Not a yt-dlp failure (no yt-dlp at all, or a disabled one).
        assert_eq!(
            fetch_fail_text("upstream HTTP 503", None),
            format!("{FETCH_FAIL_HEAD}: upstream HTTP 503")
        );
        let disabled = YtDlp::with_options(
            tempfile::tempdir()
                .unwrap()
                .path()
                .to_string_lossy()
                .to_string(),
            false,
            Duration::from_secs(3600),
        );
        assert_eq!(
            fetch_fail_text("yt-dlp failed", Some(&disabled)),
            format!("{FETCH_FAIL_HEAD}: yt-dlp failed")
        );
    }

    // --------------------------------------------------------- state machine

    #[tokio::test]
    async fn one_file_fetch_becomes_known_and_serves_its_bytes() {
        let data: Vec<u8> = (0..1024u32).map(|i| (i % 251) as u8).collect();
        let fetch = test_fetch("x.mkv", None);
        assert!(!fetch.known());
        assert!(!fetch.live());
        fetch
            .open_media(Arc::new(FakeMedia {
                tracks: vec![RelayTrack::bytes("", FakeBytes::new(data.clone()))],
            }))
            .await;
        assert!(fetch.known());
        assert!(fetch.live());
        assert!(fetch.tracks().is_empty(), "one file: no track specs");
        assert!(!fetch.failed());
        assert_eq!(fetch.media_id(), -1);
        assert!(fetch.is_fetch());
        assert!(!fetch.has_source());
        // The single-file URL's buffer.
        let buffer = fetch.byte_buffer(None).expect("the single file's buffer");
        assert_eq!(buffer.size() as usize, data.len());
        assert!(fetch.piece_buffer(None).is_none());
        assert!(
            fetch.buffer_at(Some(0)).is_some(),
            "track 0 of a one-file media too"
        );
        assert!(fetch.buffer_at(Some(1)).is_none());
        assert!(buffer.ready().await);
        // Bytes flow from the local feed through the buffer to a viewer.
        let mut read = buffer.read("viewer", 10, 109, None);
        let mut served = Vec::new();
        while let Some(item) = read.next().await {
            match item {
                Ok(chunk) => served.extend_from_slice(&chunk),
                Err(error) => panic!("read failed: {error}"),
            }
        }
        assert_eq!(served, data[10..=109]);
        assert!(fetch.bytes_from_feed() >= 100);
        assert_eq!(fetch.bytes_to_viewers() as usize, 100);
        // The whole slice came in: the fetch read the file once.
        assert_eq!(fetch.bytes_from_feed() as usize, data.len());
        // rate/need accounting on the known size.
        fetch.sample_rate();
        assert_eq!(fetch.need(0.0), 0, "duration unknown: no need");
        assert_eq!(fetch.need(0.00005), 20_000_000, "1024 bytes over 0.05 ms");
        // A swap or server stop drops it: the read ends plainly.
        fetch.dispose();
        assert!(!fetch.live());
        assert!(!fetch.known());
        let mut after = buffer.read("viewer2", 0, 50, None);
        match after.next().await {
            Some(Err(error)) => assert!(error.is_ended(), "ended plainly, got {error}"),
            other => panic!("expected the read to end, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn split_tracks_get_budgets_by_size_and_a_warm_one_is_promoted() {
        // 10000:100: the audio share of the budget is under the 8 MiB floor.
        let tracks = || {
            vec![
                RelayTrack::bytes("video", FakeBytes::new(vec![0u8; 10_000])),
                RelayTrack::bytes("audio", FakeBytes::new(vec![0u8; 100])),
            ]
        };
        let fetch = test_fetch("page", None);
        fetch
            .open_media(Arc::new(FakeMedia { tracks: tracks() }))
            .await;
        assert_eq!(
            fetch.tracks(),
            vec![
                RelayTrackSpec::new("video", false),
                RelayTrackSpec::new("audio", false),
            ]
        );
        assert!(fetch.live());
        assert!(
            fetch.byte_buffer(None).is_none(),
            "no single-file URL for tracks"
        );
        let video = fetch.byte_buffer(Some(0)).unwrap();
        let audio = fetch.byte_buffer(Some(1)).unwrap();
        let floor = RelayConstants::RELAY_TRACK_FLOOR_BYTES as u64;
        assert_eq!(audio.ahead(), floor, "the audio track's share is floored");
        assert!(video.ahead() > audio.ahead(), "budget split by size");
        // A warm fetch starts with the small budget and carries its buffer
        // over at the swap with the full one.
        let warm = test_fetch("warm", Some("q1"));
        warm.open_media(Arc::new(FakeMedia { tracks: tracks() }))
            .await;
        assert!(warm.is_warm());
        assert_eq!(warm.queue_id().as_deref(), Some("q1"));
        let warm_video = warm.byte_buffer(Some(0)).unwrap();
        assert_eq!(
            warm.byte_buffer(Some(1)).unwrap().ahead(),
            floor,
            "the warm audio share is floored too"
        );
        let warm_ahead = warm_video.ahead();
        assert!(
            warm_ahead < video.ahead(),
            "the warm budget is the small one"
        );
        warm.promote(7);
        assert_eq!(warm.media_id(), 7);
        assert!(!warm.is_warm());
        let promoted = warm.byte_buffer(Some(0)).unwrap();
        assert!(
            promoted.ahead() > warm_ahead,
            "the full budget after the promote"
        );
        assert_eq!(promoted.ahead(), video.ahead());
        assert!(warm.live(), "the promoted buffer carried on");
    }

    #[tokio::test]
    async fn a_pieces_track_gets_a_piece_buffer_and_its_spec() {
        let fetch = test_fetch("hls", None);
        fetch
            .open_media(Arc::new(FakeMedia {
                tracks: vec![RelayTrack::pieces("video", FakePieces)],
            }))
            .await;
        assert_eq!(
            fetch.tracks(),
            vec![RelayTrackSpec::new("video", true)],
            "one pieces track is a valid spec"
        );
        assert!(fetch.live());
        let pieces = fetch.piece_buffer(Some(0)).expect("the pieces buffer");
        assert!(fetch.byte_buffer(Some(0)).is_none());
        assert!(
            fetch.piece_buffer(None).is_none(),
            "no single-file slot for pieces"
        );
        assert_eq!(
            pieces
                .list()
                .expect("the piece list came with the open")
                .len(),
            3
        );
        assert!(
            pieces.playlist().is_some(),
            "the VOD playlist is served from the list"
        );
    }

    #[tokio::test]
    async fn an_unreachable_link_fails_and_reports_the_reason() {
        // A port with nothing behind it: the probe cannot open the link.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/x.mkv", listener.local_addr().unwrap())).unwrap();
        drop(listener);
        let failures: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&failures);
        let fetch = ServerFetch::fetch_link(
            3,
            "gone",
            url,
            None,
            None,
            Arc::new(|_fetch: Arc<ServerFetch>| {}),
            Some(Arc::new(move |why: &str| sink.lock().push(why.to_string()))),
        );
        assert_eq!(fetch.media_id(), 3);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fetch.failed() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(fetch.failed(), "the fetch must fail on an unreachable link");
        assert!(!failures.lock().is_empty(), "the hub hears the reason");
        assert!(!fetch.live());
        assert!(!fetch.known(), "a failed fetch never becomes known");
        assert!(fetch.buffer_at(None).is_none());
        assert!(fetch.byte_buffer(None).is_none());
        // Dropping it disposes cleanly.
        fetch.dispose();
        assert!(fetch.is_disposed());
    }

    #[tokio::test]
    async fn a_dispose_before_the_open_keeps_the_fetch_dead() {
        let fetch = test_fetch("late", None);
        fetch.dispose();
        // The open after the dispose installs nothing.
        fetch
            .open_media(Arc::new(FakeMedia {
                tracks: vec![RelayTrack::bytes("", FakeBytes::new(vec![1, 2, 3]))],
            }))
            .await;
        assert!(!fetch.known());
        assert!(!fetch.live());
        assert!(fetch.byte_buffer(None).is_none());
        assert!(!fetch.failed(), "a disposed fetch reports nothing");
    }

    #[tokio::test]
    async fn warm_fetch_keeps_the_queue_id_and_starts_at_minus_one() {
        let fetch = ServerFetch::fetch_link_warm(
            "q9",
            "Ep 1",
            Url::parse("http://example.invalid/x.mkv").unwrap(),
            None,
            Arc::new(|_fetch: Arc<ServerFetch>| {}),
        );
        assert_eq!(fetch.media_id(), -1);
        assert!(fetch.is_warm());
        assert_eq!(fetch.queue_id().as_deref(), Some("q9"));
        fetch.promote(12);
        assert_eq!(fetch.media_id(), 12);
        assert!(!fetch.is_warm());
        assert_eq!(
            fetch.queue_id().as_deref(),
            Some("q9"),
            "kept after the promote"
        );
    }
}
