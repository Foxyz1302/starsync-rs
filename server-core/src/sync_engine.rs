// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/sync_engine.rs
//! Port of `packages/core/lib/src/sync_engine.dart`.
//!
//! The server-owned sync state machine: the clock, the group transport, presence
//! transitions, disconnect grace, swaps, reports,
//! seeks, media art, the activity feed and the `state` broadcast. Everything
//! except the wall clock's default reads the injectable [`SyncClock`], so
//! tests step through liveness and countdowns exactly.
//!
//! Sibling modules ported in parallel:
//! - [`crate::protocol`] supplies the wire types (`HelloMedia`, `MemberView`,
//!   `FeedMessage`, `StateBroadcast`, `HoldInfo`, `HoldReason`, `QueueAdvance`,
//!   `SwapRestore`, `ClientCaps`, `ErrCode`, `MediaRelay`).
//! - [`crate::presence`] supplies [`Presence`], [`PresencePolicy`] and
//!   [`Purpose`].
//! - [`crate::queue`] supplies [`EngineQueue`] and [`QueueItem`], and adds the
//!   `apply_queue_*` methods on [`SyncEngine`].
//! - [`crate::whats_next`] supplies [`queue_performer`].

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, TimeDelta, Utc};
use indexmap::IndexMap;
use serde_json::{Map as JsonMap, Value};
use sha2::{Digest, Sha256};

use crate::constants::RelayConstants;
use crate::presence::{Presence, PresencePolicy, PresenceReason, Purpose};
use crate::protocol::{
    ClientCaps, ErrCode, FeedMessage, HelloMedia, HoldInfo, HoldReason, MediaRelay, MemberView,
    QueueAdvance, StateBroadcast, SwapRestore,
};
use crate::queue::{EngineQueue, QueueItem};
use crate::whats_next::queue_performer;

/// The engine's clock (`SyncClock` in Dart): UTC time, injectable for tests.
pub type SyncClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The system wall clock as the default [`SyncClock`].
#[must_use]
pub fn system_clock() -> SyncClock {
    Arc::new(Utc::now)
}

/// How the server treats silence, drops and joiners (PROTOCOL.md
/// "Presence"). Everything but [`Liveness::ping_interval`] is measured on the
/// engine's clock by its 1 s sweep ([`SyncEngine::tick`]), so a test with a
/// fake clock steps through them without waiting; the ping interval is the
/// WebSocket's own timer (real time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Liveness {
    /// No frame for longer than this: the socket is closed and the member is
    /// `gone`.
    pub silence: Duration,
    /// A `gone` member is kept this long (`welcome.grace`), then it leaves.
    pub grace: Duration,
    /// The feed says `gone` only once a member has been gone this long (a
    /// quick return says nothing).
    pub gone_notice: Duration,
    /// A `joining` member holds a HELD gate at most this long (D2).
    pub joiner_hold: Duration,
    /// A `joining` member is `in` after this at the latest.
    pub joining_timeout: Duration,
    /// WebSocket ping on every `/sync` socket.
    pub ping_interval: Duration,
}

impl Default for Liveness {
    fn default() -> Self {
        Self {
            silence: Duration::from_secs(RelayConstants::SILENCE_SECS),
            grace: Duration::from_secs(RelayConstants::GRACE_SECS),
            gone_notice: Duration::from_secs(RelayConstants::GONE_NOTICE_SECS),
            joiner_hold: Duration::from_secs(RelayConstants::JOINER_HOLD_SECS),
            joining_timeout: Duration::from_secs(RelayConstants::JOINING_TIMEOUT_SECS),
            ping_interval: Duration::from_secs(RelayConstants::PING_INTERVAL_SECS),
        }
    }
}

impl Liveness {
    /// The defaults from [`RelayConstants`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn timeout_delta(timeout: Duration) -> TimeDelta {
    TimeDelta::from_std(timeout).unwrap_or(TimeDelta::MAX)
}

/// Whether `timeout` has passed since `since`, on the engine's clock.
fn elapsed_at_least(now: DateTime<Utc>, since: DateTime<Utc>, timeout: Duration) -> bool {
    now.signed_duration_since(since) >= timeout_delta(timeout)
}

/// `now - since` as a non-negative `std::time::Duration` (a negative clock
/// step counts as zero, like a joiner that just started).
fn joining_for(now: DateTime<Utc>, since: DateTime<Utc>) -> Duration {
    now.signed_duration_since(since)
        .to_std()
        .unwrap_or(Duration::ZERO)
}

/// Transport (`playing`, `held`, `finished`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Transport {
    Playing,
    #[default]
    Held,
    Finished,
}

impl Transport {
    /// The lower-case wire name (`state.transport`).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Transport::Playing => "playing",
            Transport::Held => "held",
            Transport::Finished => "finished",
        }
    }
}

impl std::fmt::Display for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Drift correction (`Correction` in Dart).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Correction {
    None,
    SlowDown,
    Seek,
}

/// Tiered drift correction: seek beyond
/// [`RelayConstants::DRIFT_SEEK_THRESHOLD_SECS`], slow down beyond
/// [`RelayConstants::SLOW_DOWN_THRESHOLD_SECS`], otherwise nothing.
#[must_use]
pub fn correction_for(own_position: f64, server_position: f64) -> Correction {
    let drift = own_position - server_position;
    if drift.abs() > RelayConstants::DRIFT_SEEK_THRESHOLD_SECS {
        Correction::Seek
    } else if drift > RelayConstants::SLOW_DOWN_THRESHOLD_SECS {
        Correction::SlowDown
    } else {
        Correction::None
    }
}

/// Content hash of a picture: the first 16 hex chars of its sha256.
#[must_use]
pub fn avatar_hash_of(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)[..16].to_string()
}

/// `(type, subtype)` of a picture by its magic bytes.
pub type AvatarImageType = (&'static str, &'static str);

fn magic_at(bytes: &[u8], index: usize, signature: &[u8]) -> bool {
    bytes.len() >= index + signature.len() && &bytes[index..index + signature.len()] == signature
}

/// `(type, subtype)` of a picture by its magic bytes; `None` for anything
/// that is not PNG, JPEG, WebP or GIF (those are never stored or served).
#[must_use]
pub fn avatar_image_type(bytes: &[u8]) -> Option<AvatarImageType> {
    if magic_at(bytes, 0, &[0x89, 0x50, 0x4E, 0x47]) {
        return Some(("image", "png"));
    }
    if magic_at(bytes, 0, &[0xFF, 0xD8, 0xFF]) {
        return Some(("image", "jpeg"));
    }
    if magic_at(bytes, 0, &[0x52, 0x49, 0x46, 0x46])
        && magic_at(bytes, 8, &[0x57, 0x45, 0x42, 0x50])
    {
        return Some(("image", "webp"));
    }
    if magic_at(bytes, 0, &[0x47, 0x49, 0x46, 0x38]) {
        return Some(("image", "gif"));
    }
    None
}

fn decode_base64(value: &str) -> Option<Vec<u8>> {
    BASE64_STANDARD.decode(value).ok()
}

/// Picture bytes from base64 when they decode, are at most `max_bytes` and
/// are a known image type (see [`avatar_image_type`]); else `None`.
#[must_use]
pub fn decode_picture(base64: &str, max_bytes: usize) -> Option<Vec<u8>> {
    // Base64 is 4 chars per 3 bytes: skip decoding what cannot fit.
    if base64.is_empty() || base64.len() > (max_bytes + 2) / 3 * 4 {
        return None;
    }
    let bytes = decode_base64(base64)?;
    if bytes.len() > max_bytes || avatar_image_type(&bytes).is_none() {
        return None;
    }
    Some(bytes)
}

/// One member of the session (`EngineMember` in Dart).
#[derive(Debug, Clone)]
pub struct EngineMember {
    pub id: String,
    pub token: String,
    /// `hello.client` (empty: none, the member cannot be taken over).
    /// Private: never broadcast, never logged.
    pub client: String,
    /// The `hello.seq` of the connection that holds it now.
    pub seq: i64,
    pub name: String,
    /// Picture bytes, served at `/a/...`; only [`avatar_hash`](Self::avatar_hash)
    /// is broadcast.
    pub avatar_bytes: Option<Arc<[u8]>>,
    pub avatar_hash: String,
    pub ready: bool,
    /// In the ready gate's set (joined it while not playing, readied, or was
    /// there at a swap); whether it counts also depends on
    /// [`presence`](Self::presence) and [`error`](Self::error).
    pub in_set: bool,
    pub buffered: f64,
    /// Last reported Jellyfin access by ServerId (`report.jf`).
    pub jf: BTreeMap<String, bool>,
    /// The hosting app's own member (set by the server from the host key).
    pub host: bool,
    /// Its player cannot open the current media (`report.error`): outside
    /// the ready gate until a report clears it or the media changes.
    pub error: String,
    /// Bytes per second the server sent it lately (set by the server).
    pub rate: i64,
    /// `hello.app`, `hello.platform`, `hello.caps` of its last hello.
    pub app: String,
    pub platform: String,
    pub caps: ClientCaps,
    pub presence: Presence,
    /// When [`presence`](Self::presence) began (joining since, gone since, ...).
    pub presence_since: DateTime<Utc>,
    /// Gone: whether the feed has said so yet (after [`Liveness::gone_notice`]).
    pub gone_noticed: bool,
    /// Gone: it was `away` before, and comes back `away`.
    pub away_before_gone: bool,
    pub last_seen: DateTime<Utc>,
}

impl EngineMember {
    /// A member with Dart's optional-field defaults; `avatar` is base64 and
    /// invalid or unknown bytes leave no picture.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        token: impl Into<String>,
        name: impl Into<String>,
        avatar: &str,
        now: DateTime<Utc>,
    ) -> Self {
        Self::with_avatar(id, token, name, PreparedAvatar::decode(avatar), now)
    }

    fn with_avatar(
        id: impl Into<String>,
        token: impl Into<String>,
        name: impl Into<String>,
        avatar: PreparedAvatar,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            id: id.into(),
            token: token.into(),
            client: String::new(),
            seq: 0,
            name: name.into(),
            avatar_bytes: avatar.bytes,
            avatar_hash: avatar.hash,
            ready: false,
            in_set: false,
            buffered: 0.0,
            jf: BTreeMap::new(),
            host: false,
            error: String::new(),
            rate: 0,
            app: String::new(),
            platform: String::new(),
            caps: ClientCaps::default(),
            presence: Presence::Watching,
            presence_since: now,
            gone_noticed: false,
            away_before_gone: false,
            last_seen: now,
        }
    }

    /// Sets the picture from base64 (empty or undecodable: none). Returns
    /// whether it changed.
    pub fn set_avatar(&mut self, base64: &str) -> bool {
        self.install_avatar(PreparedAvatar::decode(base64))
    }

    fn install_avatar(&mut self, avatar: PreparedAvatar) -> bool {
        if avatar.hash == self.avatar_hash {
            return false;
        }
        self.avatar_hash = avatar.hash;
        self.avatar_bytes = avatar.bytes;
        true
    }

    /// When it went `gone`; `None` otherwise.
    #[must_use]
    pub fn gone_since(&self) -> Option<DateTime<Utc>> {
        (self.presence == Presence::Gone).then_some(self.presence_since)
    }

    /// The member as `state.members[]` carries it; `in_gate` is whether it
    /// counts for the ready gate right now.
    #[must_use]
    pub fn view(&self, in_gate: bool) -> MemberView {
        MemberView {
            id: self.id.clone(),
            name: self.name.clone(),
            avatar_hash: self.avatar_hash.clone(),
            ready: self.ready,
            in_set: in_gate,
            buffered: self.buffered,
            presence: self.presence,
            gone_since: self.gone_since(),
            jf: self.jf.clone(),
            host: self.host,
            error: self.error.clone(),
            rate: self.rate,
            app: self.app.clone(),
            caps: self.caps,
        }
    }
}

/// One picture of the current media's art, by content hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtImage {
    pub hash: String,
    pub bytes: Arc<[u8]>,
}

impl ArtImage {
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        let hash = avatar_hash_of(&bytes);
        Self { hash, bytes: bytes.into() }
    }
}

/// A supplied avatar, including an explicit removal. A missing field
/// is represented separately by None at the call site.
pub struct PreparedAvatar {
    hash: String,
    bytes: Option<Arc<[u8]>>,
}

impl PreparedAvatar {
    pub fn decode(value: &str) -> Self {
        let bytes = decode_base64(value).filter(|bytes| avatar_image_type(bytes).is_some());
        let hash = bytes.as_deref().map(avatar_hash_of).unwrap_or_default();
        Self { hash, bytes: bytes.map(Arc::from) }
    }
}

/// Validated and hashed images. The engine still checks the sender and
/// current media at the time of installation.
#[derive(Default)]
pub struct PreparedArt {
    poster: Option<ArtImage>,
    banner: Option<ArtImage>,
}

impl PreparedArt {
    pub fn decode(poster: Option<&str>, banner: Option<&str>) -> Self {
        Self {
            poster: poster.and_then(|s| decode_picture(s, RelayConstants::MAX_POSTER_BYTES)).map(ArtImage::new),
            banner: banner.and_then(|s| decode_picture(s, RelayConstants::MAX_BANNER_BYTES)).map(ArtImage::new),
        }
    }
}

/// The feed lines the engine made: `pending` until the server sends them
/// ([`drain`](Self::drain)); each gets the next [`FeedMessage::seq`]. The
/// last [`RelayConstants::FEED_REPLAY_LINES`] stay for a reconnect's replay
/// ([`after`](Self::after)).
#[derive(Debug, Clone, Default)]
pub struct EngineFeed {
    pub pending: Vec<FeedMessage>,
    recent: Vec<FeedMessage>,
    seq: i64,
}

impl EngineFeed {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The `seq` of the last line (0 before any).
    #[must_use]
    pub fn last_seq(&self) -> i64 {
        self.seq
    }

    pub fn add(&mut self, mut message: FeedMessage) {
        self.seq += 1;
        message.seq = self.seq;
        self.pending.push(message.clone());
        self.recent.push(message);
        let keep = RelayConstants::FEED_REPLAY_LINES;
        if self.recent.len() > keep {
            self.recent.remove(0);
        }
    }

    pub fn drain(&mut self) -> Vec<FeedMessage> {
        std::mem::take(&mut self.pending)
    }

    /// Kept lines after `seq` (`hello.feedAfter`), oldest first, marked
    /// `replayed`. Lines still pending are left out (they go out to
    /// everyone anyway).
    #[must_use]
    pub fn after(&self, seq: i64) -> Vec<FeedMessage> {
        self.recent
            .iter()
            .filter(|line| {
                line.seq > seq && !self.pending.iter().any(|pending| pending.seq == line.seq)
            })
            .map(|line| {
                let mut copy = line.clone();
                copy.replayed = true;
                copy
            })
            .collect()
    }
}

/// Optional fields of [`SyncEngine::apply_join_with`].
#[derive(Debug, Clone, Default)]
pub struct JoinOptions {
    pub client: String,
    pub seq: i64,
    pub app: String,
    pub platform: String,
    pub caps: ClientCaps,
}

/// The warm relay shown as Up next's first item's `media.relay`
/// (`({String id, MediaRelay relay})?` in Dart).
#[derive(Debug, Clone)]
pub struct WarmRelay {
    pub id: String,
    pub relay: MediaRelay,
}

/// Optional arguments of [`SyncEngine::broadcast_with`].
#[derive(Debug, Clone, Default)]
pub struct BroadcastOptions {
    pub relay: bool,
    pub relay_next: bool,
    pub warm: Option<WarmRelay>,
    pub source_gone: bool,
}

fn feed_line(
    action: &str,
    actor: Option<(&str, &str)>,
    target: Option<(&str, &str)>,
    reason: &str,
    at: DateTime<Utc>,
) -> FeedMessage {
    FeedMessage {
        missed: Default::default(),
        actor: actor
            .map(|(name, _)| name.to_string())
            .unwrap_or_else(|| "server".to_string()),
        actor_id: actor
            .map(|(_, id)| id.to_string())
            .unwrap_or_else(|| "server".to_string()),
        action: action.to_string(),
        target: target.map(|(name, _)| name.to_string()),
        target_id: target.map(|(_, id)| id.to_string()).unwrap_or_default(),
        reason: reason.to_string(),
        at,
        seq: 0,
        replayed: false,
    }
}

/// The sync engine (`SyncEngine` in Dart). Server-owned, in memory only.
pub struct SyncEngine {
    pub group: Option<crate::transport_v17::Gate>,
    pub clock: SyncClock,
    pub liveness: Liveness,
    pub policy: PresencePolicy,
    pub feed: EngineFeed,
    /// Members by token, in join order.
    pub members: IndexMap<String, EngineMember>,

    pub event_id: i64,
    pub transport: Transport,
    pub position: f64,
    pub server_time: DateTime<Utc>,
    pub media_id: i64,
    pub media: Option<HelloMedia>,
    /// Token of the member who made the current swap; `None` before any swap.
    pub swap_by: Option<String>,
    /// Art of the current media (`art`), served at `/i/...`; only the hashes
    /// ride in `state.media.art`. Every swap clears it.
    pub poster: Option<ArtImage>,
    pub banner: Option<ArtImage>,
    /// Up next, edited by `queue` messages, taken from by swaps that name an
    /// item.
    pub queue: EngineQueue,
    /// The shared countdown to Up next's first item at the end of the media
    /// (`state.advance`, see [`Self::whats_next`]).
    pub advance: Option<QueueAdvance>,
    /// The relay of Up next item `queueId` waits for its source, who is
    /// `gone` (set by the server: the engine does not hold relays). The
    /// countdown holds while it does.
    pub item_source_gone: Option<Box<dyn Fn(&str) -> bool + Send + Sync>>,
    /// A member went `gone` (its socket closed or fell silent): the server
    /// closes the socket and marks a relay it serves.
    pub on_gone: Option<Box<dyn FnMut(&EngineMember) + Send>>,
    /// A member left for good (`bye`, grace over): the server forgets its
    /// token and ends a relay it served.
    pub on_left: Option<Box<dyn FnMut(&EngineMember) + Send>>,

    // The mediaId whose countdown was cancelled (`cancel`): it does not start
    // again for that media.
    advance_off_for: i64,
    // The item last asked to play for the current media: not counted down
    // again.
    advanced_id: Option<String>,
    next_id: i64,
    // Who sent the seek that produced `seek_event_id`, for the echo check.
    seek_by: Option<String>,
    seek_seq: i64,
    seek_event_id: i64,
}

impl Default for SyncEngine {
    fn default() -> Self {
        Self::new()
    }
}

mod live;
impl SyncEngine {
    /// The default engine: system clock and default [`Liveness`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock_and_liveness(system_clock(), Liveness::default())
    }

    /// An engine with a custom liveness policy and the system clock.
    #[must_use]
    pub fn with_liveness(liveness: Liveness) -> Self {
        Self::with_clock_and_liveness(system_clock(), liveness)
    }

    /// An engine with a deterministic, injectable clock.
    #[must_use]
    pub fn with_clock(clock: SyncClock) -> Self {
        Self::with_clock_and_liveness(clock, Liveness::default())
    }

    /// An engine with both a custom clock and custom liveness.
    #[must_use]
    pub fn with_clock_and_liveness(clock: SyncClock, liveness: Liveness) -> Self {
        let now = clock();
        let policy = PresencePolicy::with_joiner_hold(liveness.joiner_hold);
        Self {
            group: Some(Default::default()),
            clock,
            liveness,
            policy,
            feed: EngineFeed::new(),
            members: IndexMap::new(),
            event_id: 0,
            transport: Transport::Held,
            position: 0.0,
            server_time: now,
            media_id: 1,
            media: None,
            swap_by: None,
            poster: None,
            banner: None,
            queue: EngineQueue::new(),
            advance: None,
            item_source_gone: None,
            on_gone: None,
            on_left: None,
            advance_off_for: -1,
            advanced_id: None,
            next_id: 1,
            seek_by: None,
            seek_seq: 0,
            seek_event_id: -1,
        }
    }

    /// The current clock value.
    #[must_use]
    pub fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    /// The server clock's projection of the position at `at` (or now).
    #[must_use]
    pub fn position_at(&self) -> f64 {
        self.position_at_time(self.now())
    }

    /// [`position_at`](Self::position_at) at an explicit instant.
    #[must_use]
    pub fn position_at_time(&self, at: DateTime<Utc>) -> f64 {
        if self.transport != Transport::Playing {
            return self.position;
        }
        self.position
            + at.signed_duration_since(self.server_time)
                .num_milliseconds() as f64
                / 1000.0
    }

    /// Whether `member` counts for the ready gate now: in the set, no player
    /// error, and its presence counts (D2).
    #[must_use]
    pub fn counts_for_gate(&self, member: &EngineMember) -> bool {
        self.counts_for_gate_at(member, self.now())
    }

    /// [`counts_for_gate`](Self::counts_for_gate) at an explicit instant.
    #[must_use]
    pub fn counts_for_gate_at(&self, member: &EngineMember, at: DateTime<Utc>) -> bool {
        if let Some(g) = &self.group {
            return g
                .viewers
                .get(&member.id)
                .is_some_and(|m| m.counts(self.transport == Transport::Playing));
        }
        if !member.in_set || !member.error.is_empty() {
            return false;
        }
        let joining_for = joining_for(at, member.presence_since);
        self.policy.counts_for_ctx(
            member.presence,
            Purpose::Gate,
            self.transport == Transport::Playing,
            joining_for,
        )
    }

    /// Media length in seconds, `None` while nobody has reported it.
    #[must_use]
    pub fn duration(&self) -> Option<f64> {
        self.media
            .as_ref()
            .map(|media| media.duration)
            .filter(|duration| *duration > 0.0)
    }

    /// Buffer every in-set member needs: [`RelayConstants::MIN_BUFFER_SECS`],
    /// or less near the end where that much is not left to buffer.
    #[must_use]
    pub fn required_buffer_secs(&self) -> f64 {
        self.required_buffer_secs_at(self.now())
    }

    /// [`required_buffer_secs`](Self::required_buffer_secs) at an explicit
    /// instant.
    #[must_use]
    pub fn required_buffer_secs_at(&self, at: DateTime<Utc>) -> f64 {
        if self.live() {
            return 1.;
        }
        let Some(duration) = self.duration() else {
            return RelayConstants::MIN_BUFFER_SECS;
        };
        let left = duration - self.position_at_time(at) - RelayConstants::END_SLACK_SECS;
        left.clamp(0.0, RelayConstants::MIN_BUFFER_SECS)
    }

    fn seen(&mut self, token: &str) {
        if !self.members.contains_key(token) {
            return;
        }
        let now = self.now();
        if let Some(member) = self.members.get_mut(token) {
            member.last_seen = now;
        }
    }

    /// Any frame from `token`'s socket (a ping, a chat): it is not silent.
    pub fn touch(&mut self, token: &str) {
        self.seen(token);
    }

    /// Heartbeat (1 s): silence, joining timeouts, gone notices, grace, a
    /// stale play request, end of media, what's next.
    pub fn tick(&mut self) {
        self.sweep_silent();
        self.sweep_presence();
        let now = self.now();
        if self.group.is_some() {
            self.retry_queue(now);
        } else {
            self.queue.tick(now);
        }
        self.evaluate();
        self.whats_next();
    }

    /// What's next (PROTOCOL.md "Queue"), on every tick and queue change:
    /// - a play request (`queuePlay`) nobody here can serve is skipped (feed
    ///   `queue-skip`, actor `server`, with why via [`queue_performer`]);
    /// - with nothing up, the first item is asked to play at once;
    /// - at the end of the media with an item first, the countdown
    ///   ([`Self::advance`], [`RelayConstants::ADVANCE_SECS`]) starts (not
    ///   again for a media whose countdown was cancelled, nor for the item it
    ///   already asked for); it follows the first item when that changes,
    ///   keeping its end; it ends with the end of `finished` (a seek), an
    ///   empty queue, `cancel` or a swap. At its end the first item is asked
    ///   to play (`queuePlay`) and the countdown is over, unless nobody can
    ///   put it up (skipped) or its performer is not around or its relay's
    ///   source is `gone` ([`Self::item_source_gone`]): then it holds until
    ///   they are back.
    ///
    /// Returns whether anything changed.
    pub fn whats_next(&mut self) -> bool {
        let mut changed = false;
        let views: Vec<MemberView> = self
            .members
            .values()
            .map(|member| self.queue_view(member))
            .collect();
        if let Some(play_id) = self.queue.play.clone()
            && let Some(item) = self.queue.item(&play_id)
            && let Some(why) = queue_performer(&item, &views).why
        {
            self.skip_queued(&item, &why);
            changed = true;
        }
        let first = self.queue.first();
        if self.media.is_none() {
            if self.queue.play.is_none() {
                changed = self.due(&views) || changed;
            }
            return changed;
        }
        if let Some(group) = &self.group
            && self.transport != Transport::Finished
        {
            let left = self.duration().unwrap_or(f64::INFINITY) - self.position_at();
            let secs = RelayConstants::ADVANCE_SECS as i64;
            if let Some(first) = first
                && self.queue.play.is_none()
                && self.advance_off_for != self.media_id
                && self.advanced_id.as_ref() != Some(&first.id)
                && left <= secs as f64
                && (self.transport == Transport::Playing || group.wants_play)
            {
                // A seek beyond EOF makes the countdown due now. Keep the
                // clock offset within one countdown even for huge positions.
                let at = self.now()
                    + TimeDelta::milliseconds(((left.max(0.0) - secs as f64) * 1000.).round() as i64);
                if self
                    .advance
                    .as_ref()
                    .is_none_or(|a| a.id != first.id || (a.at - at).num_milliseconds().abs() > 400)
                {
                    self.advance = Some(QueueAdvance {
                        id: first.id.clone(),
                        at,
                        secs,
                    });
                    changed = true;
                }
            } else if self.advance.take().is_some() {
                changed = true;
            }
            return changed;
        }
        let mut a = self.advance.clone();
        if a.is_some()
            && (self.transport != Transport::Finished
                || first.is_none()
                || self.queue.play.is_some())
        {
            self.advance = None;
            a = None;
            changed = true;
        }
        if self.transport != Transport::Finished || first.is_none() || self.queue.play.is_some() {
            return changed;
        }
        let first = first.expect("checked non-null above");
        if a.is_none() {
            if self.advance_off_for == self.media_id
                || self.advanced_id.as_deref() == Some(first.id.as_str())
            {
                return changed;
            }
            let at = self.now();
            let advance = QueueAdvance {
                id: first.id.clone(),
                at,
                secs: RelayConstants::ADVANCE_SECS as i64,
            };
            self.advance = Some(advance.clone());
            a = Some(advance);
            changed = true;
        } else if let Some(advance) = a.as_ref() {
            if advance.id != first.id {
                let next = QueueAdvance {
                    id: first.id.clone(),
                    at: advance.at,
                    secs: advance.secs,
                };
                self.advance = Some(next.clone());
                a = Some(next);
                changed = true;
            }
        }
        let advance = a.as_ref().expect("advance is set");
        let deadline = advance.at + TimeDelta::seconds(advance.secs);
        if self.now() < deadline {
            return changed;
        }
        self.due(&views) || changed
    }

    /// The queue head should play now: asked for (`queuePlay`), skipped when nobody
    /// can put it up, or held. Returns whether anything changed.
    fn due(&mut self, views: &[MemberView]) -> bool {
        let Some(item) = self.queue.first() else { return false };
        let performer = queue_performer(item, views);
        if let Some(why) = performer.why {
            self.skip_queued(&item.clone(), &why);
            return true;
        }
        if performer.id.is_none() {
            return false;
        }
        let source_gone = self
            .item_source_gone
            .as_ref()
            .is_some_and(|callback| callback(item.id.as_str()));
        if source_gone {
            return false;
        }
        let now = self.now();
        let id = item.id.clone();
        self.queue.request_play(&id, now);
        self.advance = None;
        self.advanced_id = Some(id);
        true
    }

    fn skip_queued(&mut self, item: &QueueItem, why: &str) {
        self.queue.remove(&item.id);
        // The countdown goes on with the next item (asked for on the next
        // tick when its time is up).
        let advance = self.advance.clone();
        let first = self.queue.first();
        if let Some(advance) = advance
            && advance.id == item.id
        {
            self.advance = first.map(|first| QueueAdvance {
                id: first.id.clone(),
                at: advance.at,
                secs: advance.secs,
            });
        }
        let at = self.now();
        self.feed.add(FeedMessage {
            missed: Default::default(),
            actor: "server".to_string(),
            action: "queue-skip".to_string(),
            target: Some(item.title.clone()),
            reason: why.to_string(),
            at,
            actor_id: "server".to_string(),
            target_id: String::new(),
            seq: 0,
            replayed: false,
        });
    }

    /// `cancel` for the current media: no countdown for it any more.
    pub fn cancel_advance(&mut self) {
        self.advance = None;
        self.advance_off_for = self.media_id;
    }

    /// Joining: loads in the background until its reports hold the media
    /// (D2); with nothing up there is nothing to load.
    fn arriving(&self) -> Presence {
        if self.media.is_none() || self.group.is_some() {
            Presence::Watching
        } else {
            Presence::Joining
        }
    }

    /// A new member (`client` empty: one that cannot be taken over).
    pub fn apply_join(&mut self, token: &str, name: &str, avatar: &str) -> String {
        self.apply_join_with(token, name, avatar, JoinOptions::default())
    }

    /// [`apply_join`](Self::apply_join) with the optional hello fields.
    pub fn apply_join_with(
        &mut self,
        token: &str,
        name: &str,
        avatar: &str,
        options: JoinOptions,
    ) -> String {
        self.apply_prepared_join(token, name, PreparedAvatar::decode(avatar), options)
    }

    /// Join with a picture already decoded and hashed by the socket reader.
    pub fn apply_prepared_join(
        &mut self,
        token: &str,
        name: &str,
        avatar: PreparedAvatar,
        options: JoinOptions,
    ) -> String {
        let id = format!("m{}", self.next_id);
        self.next_id += 1;
        // Joining while not playing: in the set, so the start waits for them
        // (at most `Liveness.joiner_hold`); while playing, out until they
        // ready (a late joiner never pauses).
        let now = self.now();
        let arriving = self.arriving();
        let mut member = EngineMember::with_avatar(id.clone(), token, name, avatar, now);
        member.client = options.client;
        member.seq = options.seq;
        member.app = options.app;
        member.platform = options.platform;
        member.caps = options.caps;
        member.presence = arriving;
        member.in_set = self.transport != Transport::Playing;
        if let Some(group) = &mut self.group {
            group.viewers.insert(
                id.clone(),
                crate::transport_v17::Viewer {
                    loading: self.media.is_some(),
                    since: Some(now),
                    ..Default::default()
                },
            );
        }
        self.members.insert(token.to_string(), member);
        let at = self.now();
        self.feed
            .add(feed_line("join", Some((name, &id)), None, "", at));
        self.evaluate();
        id
    }

    /// The member with `hello.client` `client`; `None` for none (or empty).
    #[must_use]
    pub fn by_client(&self, client: &str) -> Option<&EngineMember> {
        if client.is_empty() {
            return None;
        }
        self.members.values().find(|member| member.client == client)
    }

    /// A newer hello of the same client took `token`'s member over (see
    /// `hello.client`): back from `gone` it is `joining` again (`away` if it
    /// was), ready flag kept, feed `return` when the feed had said `gone`.
    /// Returns whether it came back from `gone`.
    pub fn apply_takeover(&mut self, token: &str, seq: i64) -> bool {
        self.apply_takeover_with(token, seq, "", "", ClientCaps::default())
    }

    /// [`apply_takeover`](Self::apply_takeover) with the optional hello fields.
    pub fn apply_takeover_with(
        &mut self,
        token: &str,
        seq: i64,
        app: &str,
        platform: &str,
        caps: ClientCaps,
    ) -> bool {
        if !self.members.contains_key(token) {
            return false;
        }
        let seen_at = self.now();
        let arriving = self.arriving();
        let playing = self.transport == Transport::Playing;
        let (noticed, away_before, in_set, name, member_id) = {
            let Some(member) = self.members.get_mut(token) else {
                return false;
            };
            member.seq = seq;
            member.app = app.to_string();
            member.platform = platform.to_string();
            member.caps = caps;
            member.last_seen = seen_at;
            if member.presence != Presence::Gone {
                return false;
            }
            (
                member.gone_noticed,
                member.away_before_gone,
                member.error.is_empty() && (member.ready || !playing),
                member.name.clone(),
                member.id.clone(),
            )
        };
        let presence_now = self.now();
        if let Some(member) = self.members.get_mut(token) {
            member.gone_noticed = false;
            member.presence = if away_before {
                Presence::Away
            } else {
                arriving
            };
            member.presence_since = presence_now;
            member.away_before_gone = false;
            member.in_set = in_set;
        }
        let mut dropped = None;
        if let Some(v) = self
            .group
            .as_mut()
            .and_then(|g| g.viewers.get_mut(&member_id))
        {
            dropped = v.dropped.take();
            v.gone = false;
            v.loading = self.media.is_some() && !v.standing.is_out();
            v.skipped = false;
        }
        if noticed {
            let at = self.now();
            let mut line = feed_line("return", Some((&name, &member_id)), None, "", at);
            if let Some(pos) = dropped {
                let missed = (self.position_at() - pos).floor() as i64;
                if missed >= 10 {
                    line.missed = missed;
                }
            }
            self.feed.add(line);
        }
        self.evaluate();
        true
    }

    /// `token`'s socket closed or fell silent: `gone`, kept for the grace
    /// with everything it had. No feed line yet ([`Liveness::gone_notice`]).
    pub fn apply_gone(&mut self, token: &str) {
        let Some(presence) = self.members.get(token).map(|member| member.presence) else {
            return;
        };
        if presence == Presence::Gone {
            return;
        }
        let now = self.now();
        let Some(member) = self.members.get_mut(token) else {
            return;
        };
        if let Some(v) = self
            .group
            .as_mut()
            .and_then(|g| g.viewers.get_mut(&member.id))
        {
            v.gone = true;
            v.dropped = v.spot;
        }
        member.away_before_gone = member.presence == Presence::Away;
        member.presence = Presence::Gone;
        member.presence_since = now;
        member.gone_noticed = false;
        self.evaluate();
        if let (Some(callback), Some(member)) = (self.on_gone.as_mut(), self.members.get(token)) {
            callback(member);
        }
    }

    /// Members with no frame for [`Liveness::silence`] go `gone`. Returns
    /// their tokens.
    pub fn sweep_silent(&mut self) -> Vec<String> {
        let now = self.now();
        let silent: Vec<String> = self
            .members
            .values()
            .filter(|member| {
                member.presence != Presence::Gone
                    && now.signed_duration_since(member.last_seen)
                        > timeout_delta(self.liveness.silence)
            })
            .map(|member| member.token.clone())
            .collect();
        for token in &silent {
            self.apply_gone(token);
        }
        silent
    }

    /// Joining timeouts, the delayed `gone` line, grace expiry (leave).
    pub fn sweep_presence(&mut self) {
        let now = self.now();
        let tokens: Vec<String> = self.members.keys().cloned().collect();
        for token in tokens {
            let Some((presence, presence_since, gone_noticed)) = self
                .members
                .get(&token)
                .map(|member| (member.presence, member.presence_since, member.gone_noticed))
            else {
                continue;
            };
            match presence {
                Presence::Joining => {
                    if elapsed_at_least(now, presence_since, self.liveness.joining_timeout) {
                        self.become_in(&token);
                    }
                }
                Presence::Gone => {
                    if elapsed_at_least(now, presence_since, self.liveness.grace) {
                        self.apply_leave_with(&token, "grace");
                    } else if !gone_noticed
                        && elapsed_at_least(now, presence_since, self.liveness.gone_notice)
                    {
                        if let Some(member) = self.members.get_mut(&token) {
                            member.gone_noticed = true;
                        }
                        let Some((name, id)) = self
                            .members
                            .get(&token)
                            .map(|member| (member.name.clone(), member.id.clone()))
                        else {
                            continue;
                        };
                        let at = self.now();
                        self.feed
                            .add(feed_line("gone", Some((&name, &id)), None, "", at));
                    }
                }
                Presence::Watching | Presence::Away => {}
            }
        }
    }

    /// Joining is over: `in`. In the set if it is ready, or (not playing) if
    /// it was in it; while playing an unready member waits for its own
    /// `ready`, so coming in never pauses anyone.
    fn become_in(&mut self, token: &str) {
        let Some(presence) = self.members.get(token).map(|member| member.presence) else {
            return;
        };
        if presence != Presence::Joining {
            return;
        }
        let now = self.now();
        let playing = self.transport == Transport::Playing;
        let Some(member) = self.members.get_mut(token) else {
            return;
        };
        let in_set = member.error.is_empty() && (member.ready || (!playing && member.in_set));
        member.presence = Presence::Watching;
        member.presence_since = now;
        member.in_set = in_set;
        self.evaluate();
    }

    /// Name and/or picture change (`ProfileIntent`); `None` leaves it, an
    /// empty `avatar` removes the picture. `name` is already cleaned.
    pub fn apply_profile(&mut self, token: &str, name: Option<&str>, avatar: Option<&str>) {
        self.apply_prepared_profile(token, name, avatar.map(PreparedAvatar::decode));
    }

    pub fn apply_prepared_profile(&mut self, token: &str, name: Option<&str>, avatar: Option<PreparedAvatar>) {
        if !self.members.contains_key(token) {
            return;
        }
        let now = self.now();
        let Some(member) = self.members.get_mut(token) else {
            return;
        };
        member.last_seen = now;
        let old_name = member.name.clone();
        let renamed = name.is_some_and(|new_name| new_name != old_name.as_str());
        if renamed && let Some(new_name) = name {
            member.name = new_name.to_string();
        }
        let pictured = avatar.is_some_and(|value| member.install_avatar(value));
        let member_id = member.id.clone();
        let new_name = member.name.clone();
        if renamed {
            let actor_name = name.unwrap_or_default().to_string();
            let at = self.now();
            self.feed.add(FeedMessage {
                missed: Default::default(),
                actor: actor_name,
                action: "rename".to_string(),
                target: Some(old_name),
                reason: String::new(),
                at,
                actor_id: member_id.clone(),
                target_id: member_id,
                seq: 0,
                replayed: false,
            });
        } else if pictured {
            let at = self.now();
            self.feed.add(feed_line(
                "avatar",
                Some((&new_name, &member_id)),
                None,
                "",
                at,
            ));
        }
    }

    /// Picture bytes of a current member by [`EngineMember::avatar_hash`].
    #[must_use]
    pub fn avatar_for(&self, hash: &str) -> Option<&[u8]> {
        self.avatar_storage(hash).map(AsRef::as_ref)
    }

    /// Share immutable storage with HTTP responses after unlocking the hub.
    pub fn avatar_storage(&self, hash: &str) -> Option<&Arc<[u8]>> {
        if hash.is_empty() {
            return None;
        }
        self.members
            .values()
            .find(|member| member.avatar_hash == hash)
            .and_then(|member| member.avatar_bytes.as_ref())
    }

    /// Art for the current media from `token`: only from the member who made
    /// the current swap (or the host) and only for the current `for_media_id`.
    /// It replaces any earlier art; an absent or invalid field is none.
    /// Returns whether it was taken.
    pub fn apply_art(
        &mut self,
        token: &str,
        for_media_id: i64,
        poster: Option<&str>,
        banner: Option<&str>,
    ) -> bool {
        self.apply_prepared_art(token, for_media_id, PreparedArt::decode(poster, banner))
    }

    pub fn apply_prepared_art(&mut self, token: &str, for_media_id: i64, art: PreparedArt) -> bool {
        let Some(member) = self.members.get(token) else {
            return false;
        };
        if self.media.is_none() || for_media_id != self.media_id {
            return false;
        }
        if self.swap_by.as_deref() != Some(token) && !member.host {
            return false;
        }
        let now = self.now();
        if let Some(member) = self.members.get_mut(token) {
            member.last_seen = now;
        }
        self.poster = art.poster;
        self.banner = art.banner;
        true
    }

    /// Bytes of the current media's art by hash.
    #[must_use]
    pub fn art_for(&self, hash: &str) -> Option<&[u8]> {
        self.art_storage(hash).map(AsRef::as_ref)
    }

    /// Share immutable storage with HTTP responses after unlocking the hub.
    pub fn art_storage(&self, hash: &str) -> Option<&Arc<[u8]>> {
        if hash.is_empty() {
            return None;
        }
        if let Some(poster) = &self.poster
            && poster.hash == hash
        {
            return Some(&poster.bytes);
        }
        if let Some(banner) = &self.banner
            && banner.hash == hash
        {
            return Some(&banner.bytes);
        }
        self.queue.thumb_storage(hash)
    }

    /// `state.media.art`; `None` when there is none.
    #[must_use]
    pub fn art_json(&self) -> Option<JsonMap<String, Value>> {
        if self.poster.is_none() && self.banner.is_none() {
            return None;
        }
        let mut map = JsonMap::new();
        if let Some(poster) = &self.poster {
            map.insert("poster".to_string(), Value::String(poster.hash.clone()));
        }
        if let Some(banner) = &self.banner {
            map.insert("banner".to_string(), Value::String(banner.hash.clone()));
        }
        Some(map)
    }

    /// `token`'s member leaves for good: `bye` (`reason` `bye`), or its grace
    /// ran out (`grace`). Feed `leave`. Returns its id.
    pub fn apply_leave(&mut self, token: &str) -> Option<String> {
        self.apply_leave_with(token, "")
    }

    /// [`apply_leave`](Self::apply_leave) with a feed reason.
    pub fn apply_leave_with(&mut self, token: &str, reason: &str) -> Option<String> {
        let removed = self.members.shift_remove(token)?;
        if let Some(g) = &mut self.group {
            g.leave(&removed.id);
        }
        let at = self.now();
        self.feed.add(feed_line(
            "leave",
            Some((&removed.name, &removed.id)),
            None,
            reason,
            at,
        ));
        self.evaluate();
        if let Some(callback) = self.on_left.as_mut() {
            callback(&removed);
        }
        Some(removed.id)
    }

    #[must_use]
    pub fn by_id(&self, id: &str) -> Option<&EngineMember> {
        self.members.values().find(|member| member.id == id)
    }

    /// `presence` from `actor_token` on `target_id` (empty: itself). `away`:
    /// anyone may set anyone (the host too); `in`: only itself, through
    /// `joining` while media is up (D2). Returns `Some(ErrCode::Forbidden)`
    /// when someone else is set `in`, else `None` (no-ops and unknown
    /// targets included).
    pub fn apply_presence(
        &mut self,
        actor_token: &str,
        target_id: &str,
        state: Presence,
    ) -> Option<ErrCode> {
        self.apply_presence_with(actor_token, target_id, state, PresenceReason::Manual)
    }

    /// [`apply_presence`](Self::apply_presence) with a reason.
    pub fn apply_presence_with(
        &mut self,
        actor_token: &str,
        target_id: &str,
        state: Presence,
        reason: PresenceReason,
    ) -> Option<ErrCode> {
        if !self.members.contains_key(actor_token) {
            return None;
        }
        let now = self.now();
        let Some((actor_name, actor_id)) = self.members.get_mut(actor_token).map(|actor| {
            actor.last_seen = now;
            (actor.name.clone(), actor.id.clone())
        }) else {
            return None;
        };
        let target_token = if target_id.is_empty() {
            actor_token.to_string()
        } else {
            self.members
                .iter()
                .find(|(_, member)| member.id == target_id)
                .map(|(token, _)| token.clone())?
        };
        let target_is_self = target_token == actor_token;
        let why = if reason == PresenceReason::Manual {
            ""
        } else {
            reason.wire()
        };
        if state == Presence::Away {
            let target_presence = self.members.get(&target_token)?.presence;
            if target_presence == Presence::Gone {
                if self
                    .members
                    .get(&target_token)
                    .is_some_and(|member| member.away_before_gone)
                {
                    return None;
                }
                if let Some(member) = self.members.get_mut(&target_token) {
                    member.away_before_gone = true;
                }
            } else if target_presence == Presence::Away {
                return None;
            } else {
                let presence_now = self.now();
                if let Some(member) = self.members.get_mut(&target_token) {
                    member.presence = Presence::Away;
                    member.presence_since = presence_now;
                }
            }
            let target = if target_is_self {
                None
            } else {
                self.members
                    .get(&target_token)
                    .map(|member| (member.name.clone(), member.id.clone()))
            };
            let target_ref = target
                .as_ref()
                .map(|(name, id)| (name.as_str(), id.as_str()));
            let at = self.now();
            self.feed.add(feed_line(
                "away",
                Some((&actor_name, &actor_id)),
                target_ref,
                why,
                at,
            ));
            self.evaluate();
            return None;
        }
        if state != Presence::Watching {
            return None;
        }
        if !target_is_self {
            return Some(ErrCode::Forbidden);
        }
        let target_presence = self.members.get(&target_token)?.presence;
        if target_presence != Presence::Away {
            return None;
        }
        let now = self.now();
        let arriving = self.arriving();
        let playing = self.transport == Transport::Playing;
        if let Some(member) = self.members.get_mut(&target_token) {
            let in_set = member.error.is_empty() && (member.ready || !playing);
            member.presence = arriving;
            member.presence_since = now;
            member.in_set = in_set;
        }
        let at = self.now();
        self.feed.add(feed_line(
            "in",
            Some((&actor_name, &actor_id)),
            None,
            why,
            at,
        ));
        self.evaluate();
        None
    }

    pub fn apply_ready(&mut self, token: &str, ready: bool) {
        self.apply_ready_with(token, ready, "manual");
    }

    pub fn apply_ready_with(&mut self, token: &str, ready: bool, source: &str) {
        if !self.members.contains_key(token) {
            return;
        }
        let now = self.now();
        let Some((member_name, member_id)) = self.members.get_mut(token).map(|member| {
            member.last_seen = now;
            (member.name.clone(), member.id.clone())
        }) else {
            return;
        };
        let early_return = self.members.get(token).is_some_and(|member| {
            member.ready == ready && (member.in_set || !member.error.is_empty())
        });
        if early_return {
            self.evaluate();
            return;
        }
        if let Some(member) = self.members.get_mut(token) {
            member.ready = ready;
            if ready && member.error.is_empty() {
                member.in_set = true;
            }
        }
        let at = self.now();
        let action = if ready { "ready" } else { "unready" };
        self.feed.add(feed_line(
            action,
            Some((&member_name, &member_id)),
            None,
            source,
            at,
        ));
        self.evaluate();
    }

    /// Ready (or unready) `target` (a member id) or `all`. Members `away` are
    /// left alone.
    pub fn apply_force(&mut self, actor_token: &str, target: &str, ready: bool) {
        let actor = self
            .members
            .get(actor_token)
            .map(|member| (member.name.clone(), member.id.clone()));
        let actor_ref = actor
            .as_ref()
            .map(|(name, id)| (name.as_str(), id.as_str()));
        if target == "all" {
            for member in self.members.values_mut() {
                if member.presence == Presence::Away {
                    continue;
                }
                member.ready = ready;
                if ready && member.error.is_empty() {
                    member.in_set = true;
                }
            }
            let action = if ready { "force-play" } else { "force-hold" };
            let at = self.now();
            self.feed.add(feed_line(action, actor_ref, None, "", at));
            self.evaluate();
            return;
        }
        let Some(target_token) = self
            .members
            .iter()
            .find(|(_, member)| member.id == target)
            .map(|(token, _)| token.clone())
        else {
            return;
        };
        {
            let Some(member) = self.members.get_mut(&target_token) else {
                return;
            };
            if member.presence == Presence::Away {
                return;
            }
            member.ready = ready;
            if ready && member.error.is_empty() {
                member.in_set = true;
            }
        }
        let target_member = self
            .members
            .get(&target_token)
            .map(|member| (member.name.clone(), member.id.clone()));
        let target_ref = target_member
            .as_ref()
            .map(|(name, id)| (name.as_str(), id.as_str()));
        let action = if ready {
            "force-ready"
        } else {
            "force-unready"
        };
        let at = self.now();
        self.feed
            .add(feed_line(action, actor_ref, target_ref, "", at));
        self.evaluate();
    }

    pub fn apply_seek(&mut self, token: &str, seek_position: f64) {
        self.apply_seek_with(token, seek_position, 0);
    }

    pub fn apply_seek_with(&mut self, token: &str, seek_position: f64, seq: i64) {
        if !self.members.contains_key(token) {
            return;
        }
        if !seek_position.is_finite() || seek_position < 0.0 {
            return;
        }
        let Some((member_name, member_id)) = self
            .members
            .get(token)
            .map(|member| (member.name.clone(), member.id.clone()))
        else {
            return;
        };
        let seen_now = self.now();
        if let Some(member) = self.members.get_mut(token) {
            member.last_seen = seen_now;
        }
        if self.live() {
            self.seek_live(&member_name, &member_id, seek_position, seq);
            return;
        }
        if let Some(g) = &mut self.group {
            for v in g.viewers.values_mut() {
                v.dropped = None;
            }
        }
        self.position = seek_position;
        self.server_time = self.now();
        self.event_id += 1;
        self.seek_by = Some(member_id.clone());
        self.seek_seq = seq;
        self.seek_event_id = self.event_id;
        let at = self.now();
        self.feed.add(feed_line(
            "seek",
            Some((&member_name, &member_id)),
            None,
            "",
            at,
        ));
        // A seek stops the countdown to Up next.
        self.advance = None;
        // Seeking back from the end: held, and resumes once the gate passes.
        if self.transport == Transport::Finished {
            self.transport = Transport::Held;
            self.evaluate();
        }
    }

    /// Returns false (no state change) for media with non-finite numbers.
    /// `queue_id`: the Up next item this swap puts up; it leaves the queue
    /// (any other swap drops the continuation item). `restore`: what played
    /// before a restart, put back where it was (the server takes it only
    /// while nothing is up; see `swap.restore`): held at its position (the
    /// gate starts it again), or finished.
    pub fn apply_swap(&mut self, actor_token: &str, next: HelloMedia) -> bool {
        self.apply_swap_with(actor_token, next, None, None)
    }

    /// [`apply_swap`](Self::apply_swap) with a queue item id and restart
    /// restore.
    pub fn apply_swap_with(
        &mut self,
        actor_token: &str,
        next: HelloMedia,
        queue_id: Option<&str>,
        restore: Option<&SwapRestore>,
    ) -> bool {
        if !next.duration.is_finite() || next.size < 0 {
            return false;
        }
        let actor = self
            .members
            .get(actor_token)
            .map(|member| (member.name.clone(), member.id.clone()));
        let actor_ref = actor
            .as_ref()
            .map(|(name, id)| (name.as_str(), id.as_str()));
        let duration = next.duration;
        self.queue.swapped(queue_id);
        if let Some(group) = &mut self.group {
            group.swap(Some(duration));
            if let Some(r) = restore {
                group.wants_play = r.transport == "playing";
            }
        }
        self.advance = None;
        self.advanced_id = None;
        self.media_id += 1;
        self.media = Some(next);
        self.swap_by = Some(actor_token.to_string());
        self.poster = None;
        self.banner = None;
        self.position = 0.0;
        self.server_time = self.now();
        self.event_id += 1;
        self.transport = Transport::Held;
        // Ready flags stay; everyone here now waits for everyone else here now
        // (who counts is up to presence: `away` and `gone` never do).
        for member in self.members.values_mut() {
            member.error.clear();
            member.in_set = true;
            member.buffered = 0.0;
        }
        if let Some(restore) = restore {
            self.position = if restore.position < 0.0 {
                0.0
            } else if duration > 0.0 && restore.position > duration {
                duration
            } else {
                restore.position
            };
            if restore.transport == "finished" && duration > 0.0 {
                self.position = duration;
                self.transport = Transport::Finished;
            }
        }
        let reason = if restore.is_some() { "restore" } else { "" };
        let at = self.now();
        self.feed
            .add(feed_line("swap", actor_ref, None, reason, at));
        true
    }

    pub fn apply_report(
        &mut self,
        token: &str,
        report_position: f64,
        buffered: f64,
        report_event_id: i64,
    ) {
        self.apply_report_with(
            token,
            report_position,
            buffered,
            report_event_id,
            0.0,
            0,
            None,
            "",
        );
    }

    /// [`apply_report`](Self::apply_report) with the optional report fields
    /// (`duration`, `mediaId`, `jf`, `error`).
    #[allow(clippy::too_many_arguments)]
    pub fn apply_report_with(
        &mut self,
        token: &str,
        report_position: f64,
        buffered: f64,
        report_event_id: i64,
        duration: f64,
        media_id: i64,
        jf: Option<&BTreeMap<String, bool>>,
        error: &str,
    ) {
        if !self.members.contains_key(token) {
            return;
        }
        if !report_position.is_finite() {
            return;
        }
        let report_error = if media_id == self.media_id { error } else { "" };
        if self.group.is_none() {
            self.set_error(token, report_error);
        } else if let Some(m) = self.members.get_mut(token) {
            m.error = report_error.to_owned();
        }
        let seen_at = self.now();
        if let Some(member) = self.members.get_mut(token) {
            member.last_seen = seen_at;
        }
        if let Some(jf) = jf
            && let Some(member) = self.members.get_mut(token)
        {
            member.jf.clone_from(jf);
        }
        // A report for an earlier media (sent before the swap reached the
        // client) says nothing about this one's buffer.
        let earlier = media_id != 0 && media_id != self.media_id;
        let buffered = if earlier || !buffered.is_finite() || buffered < 0.0 {
            0.0
        } else {
            buffered
        };
        if let Some(member) = self.members.get_mut(token) {
            member.buffered = buffered;
        }
        // First report of the length wins; only for the media the client has
        // open.
        if let Some(media) = self.media.as_mut()
            && media.duration <= 0.0
            && media_id == self.media_id
            && duration.is_finite()
            && duration > 0.0
        {
            media.duration = duration;
        }
        if self.group.is_some() {
            let drift = report_position - self.position_at();
            let member = &self.members[token];
            let group = self.group.as_mut().unwrap();
            if let Some(view) = group.viewers.get_mut(&member.id) {
                view.error = !member.error.is_empty();
                view.buffered = buffered;
                if !earlier && report_event_id >= self.event_id {
                    view.spot = Some(report_position);
                }
                if view.loading
                    && !view.standing.is_out()
                    && (view.error
                        || (!earlier
                            && report_event_id >= self.event_id
                            && drift.abs() <= RelayConstants::DRIFT_SEEK_THRESHOLD_SECS
                            && buffered >= self.required_buffer_secs()))
                {
                    let id = member.id.clone();
                    let v = &mut self.group.as_mut().unwrap().viewers[&id];
                    v.loading = false;
                    v.skipped = false;
                }
            }
            if report_event_id >= self.event_id {
                self.evaluate();
            }
            return;
        }
        let joining = self
            .members
            .get(token)
            .is_some_and(|member| member.presence == Presence::Joining);
        if joining {
            // Joining ends when it cannot open the media (it stays out of the
            // gate by its error), or once it holds the media at the server's
            // position with the buffer the gate needs: it comes in in sync.
            let has_error = self
                .members
                .get(token)
                .is_some_and(|member| !member.error.is_empty());
            if has_error {
                self.become_in(token);
            } else {
                let now = self.now();
                let member_buffered = self
                    .members
                    .get(token)
                    .map_or(0.0, |member| member.buffered);
                if !earlier
                    && report_event_id >= self.event_id
                    && (report_position - self.position_at_time(now)).abs()
                        <= RelayConstants::DRIFT_SEEK_THRESHOLD_SECS
                    && member_buffered >= self.required_buffer_secs_at(now)
                {
                    self.become_in(token);
                }
            }
        }
        if report_event_id < self.event_id {
            return;
        }
        self.evaluate();
    }

    /// An error takes the member out of the set (the gate stops waiting for
    /// it); clearing it puts it back like a join: in the set unless playing,
    /// then only if it is ready (the others hold for its buffer).
    fn set_error(&mut self, token: &str, error: &str) {
        let Some(member) = self.members.get_mut(token) else {
            return;
        };
        if member.error == error {
            return;
        }
        member.error = error.to_string();
        if !error.is_empty() {
            member.in_set = false;
        } else {
            member.in_set = member.ready || self.transport != Transport::Playing;
        }
        // Leaving the set may let the others start.
        self.evaluate();
    }

    fn queue_view(&self, member: &EngineMember) -> MemberView {
        let mut view = member.view(false);
        if let Some(v) = self.group.as_ref().and_then(|g| g.viewers.get(&member.id))
            && !v.gone
            && v.standing.is_out()
        {
            view.presence = Presence::Away;
        }
        view
    }

    fn retry_queue(&mut self, now: DateTime<Utc>) {
        let g = self.group.as_mut().unwrap();
        if g.pass_for != self.queue.play {
            g.pass_for = self.queue.play.clone();
            g.pass.clear();
            g.reasked = false;
        }
        let Some(id) = self.queue.play.clone() else {
            return;
        };
        let Some(item) = self.queue.item(&id) else {
            return;
        };
        if !self.queue.tick(now) {
            return;
        }
        let pass = g.pass.clone();
        let mut views: Vec<_> = self
            .members
            .values()
            .filter(|m| !pass.contains(&m.id))
            .map(|m| self.queue_view(m))
            .collect();
        let g = self.group.as_mut().unwrap();
        if let Some(performer) = queue_performer(&item, &views).id {
            views.retain(|m| m.id != performer);
            if queue_performer(&item, &views).id.is_some() {
                g.pass.push(performer);
            } else if !g.reasked {
                g.reasked = true;
            } else {
                let name = self
                    .by_id(&performer)
                    .map(|m| m.name.as_str())
                    .unwrap_or("who puts it up");
                let why = format!("{name} didn't put it up");
                self.skip_queued(&item, &why);
                return;
            }
        }
        self.queue.request_play(&id, now);
    }

    pub fn apply_transport(
        &mut self,
        token: &str,
        intent: crate::transport_v17::Intent,
    ) -> Result<(), crate::transport_v17::Forbidden> {
        self.seen(token);
        use crate::transport_v17::{Intent, Standing};
        let now = self.now();
        let Some(actor) = self.members.get(token) else {
            return Ok(());
        };
        let id = actor.id.clone();
        let target = match &intent {
            Intent::Presence { target, .. } | Intent::Continue { target } if !target.is_empty() => {
                target.clone()
            }
            _ => id.clone(),
        };
        let Some(other) = self.by_id(&target) else {
            return Ok(());
        };
        let target_info =
            if target != id || matches!(&intent,Intent::Continue{target} if !target.is_empty()) {
                Some((other.name.as_str(), target.as_str()))
            } else {
                None
            };
        let Some(g) = &self.group else { return Ok(()) };
        let Some(view) = g.viewers.get(&target) else {
            return Ok(());
        };
        let was = view.standing;
        let (action, why) = match &intent {
            Intent::Play if g.wants_play => ("", ""),
            Intent::Pause if !g.wants_play => ("", ""),
            Intent::Play => ("play", ""),
            Intent::Pause => ("pause", ""),
            Intent::Continue { .. } => ("continue", ""),
            Intent::Presence { state, reason, .. } => match state {
                Standing::Brb => ("brb", ""),
                Standing::Out => ("out", reason.as_deref().unwrap_or_default()),
                Standing::Afk => ("afk", ""),
                Standing::Watching => (if was.is_out() { "in" } else { "back" }, ""),
            },
        };
        let line = feed_line(action, Some((&actor.name, &id)), target_info, why, now);
        let remaining = self.duration().map(|d| d - self.position_at());
        let g = self.group.as_mut().unwrap();
        g.remaining = remaining;
        let before: Vec<_> = g.viewers.values().map(|v| v.standing).collect();
        g.apply(&id, intent)?;
        for (v, prior) in g.viewers.values_mut().zip(before) {
            if prior != v.standing {
                v.since = Some(now);
            }
        }
        if !action.is_empty()
            && (matches!(action, "play" | "pause" | "continue")
                || g.viewers[&target].standing != was)
        {
            self.feed.add(line);
        }
        if action == "pause" && self.advance.is_some() && self.transport != Transport::Finished {
            self.cancel_advance();
        }
        self.evaluate_group(matches!(action, "play" | "pause" | "brb"));
        Ok(())
    }

    fn evaluate_group(&mut self, quiet: bool) {
        if self.live() && self.transport != Transport::Finished {
            self.evaluate_live(quiet);
            return;
        }
        if self.transport == Transport::Finished {
            return;
        }
        let now = self.now();
        let pos = self.position_at_time(now);
        let remaining = self.duration().map(|d| d - pos);
        if self.transport == Transport::Playing && remaining.is_some_and(|r| r <= 0.) {
            self.position = self.duration().unwrap();
            self.server_time = now;
            self.event_id += 1;
            self.transport = Transport::Finished;
            self.group.as_mut().unwrap().playing = false;
            if let Some(a) = &mut self.advance {
                a.at = now - TimeDelta::seconds(a.secs);
            }
            self.feed.add(feed_line("finished", None, None, "", now));
            self.whats_next();
            return;
        }
        let g = self.group.as_mut().unwrap();
        g.remaining = remaining;
        g.has_media = self.media.is_some();
        g.playing = self.transport == Transport::Playing;
        g.evaluate();
        if g.playing != (self.transport == Transport::Playing) {
            self.position = pos;
            self.server_time = now;
            self.event_id += 1;
            self.transport = if g.playing {
                Transport::Playing
            } else {
                Transport::Held
            };
            if !quiet {
                self.feed.add(feed_line(
                    if g.playing { "resume" } else { "pause" },
                    None,
                    None,
                    "",
                    now,
                ));
            }
        }
    }

    /// Re-evaluate the gate against the current transport and clock.
    pub fn evaluate(&mut self) {
        let now = self.now();
        if self.transport == Transport::Finished {
            return;
        }
        if self.group.is_some() {
            self.evaluate_group(false);
            return;
        }
        let need = self.required_buffer_secs_at(now);
        if self.transport == Transport::Playing {
            if let Some(duration) = self.duration()
                && self.position_at_time(now) >= duration
            {
                self.position = duration;
                self.server_time = now;
                self.event_id += 1;
                self.transport = Transport::Finished;
                let at = self.now();
                self.feed.add(feed_line("finished", None, None, "", at));
                self.whats_next();
                return;
            }
            let blocked = self
                .members
                .values()
                .filter(|member| self.counts_for_gate_at(member, now))
                .any(|member| !member.ready || member.buffered < need);
            if blocked {
                self.position = self.position_at_time(now);
                self.server_time = now;
                self.event_id += 1;
                self.transport = Transport::Held;
                let at = self.now();
                self.feed.add(feed_line("pause", None, None, "", at));
            }
            return;
        }
        let mut count = 0usize;
        let mut all_ready = true;
        for member in self.members.values() {
            if self.counts_for_gate_at(member, now) {
                count += 1;
                if !(member.ready && member.buffered >= need) {
                    all_ready = false;
                }
            }
        }
        if count == 0 {
            return;
        }
        if all_ready {
            self.server_time = now;
            self.event_id += 1;
            self.transport = Transport::Playing;
            let at = self.now();
            self.feed.add(feed_line("resume", None, None, "", at));
        }
    }

    /// `state.hold` while HELD with media up: who the gate waits for and why
    /// ([`HoldInfo`]). `source_gone`: the current media's relay source is
    /// `gone` (a short buffer then reads [`HoldReason::Source`]).
    #[must_use]
    pub fn hold_info(&self) -> Option<HoldInfo> {
        self.hold_info_with(false)
    }

    /// [`hold_info`](Self::hold_info) with the relay source-gone flag.
    #[must_use]
    pub fn hold_info_with(&self, source_gone: bool) -> Option<HoldInfo> {
        if self.transport != Transport::Held || self.media.is_none() {
            return None;
        }
        let now = self.now();
        let need = self.required_buffer_secs_at(now);
        let gate: Vec<&EngineMember> = self
            .members
            .values()
            .filter(|member| self.counts_for_gate_at(member, now))
            .collect();
        if gate.is_empty() {
            return Some(HoldInfo {
                reason: HoldReason::Start,
                members: Vec::new(),
                until: None,
            });
        }
        let joining: Vec<&EngineMember> = gate
            .iter()
            .copied()
            .filter(|member| {
                member.presence == Presence::Joining && (!member.ready || member.buffered < need)
            })
            .collect();
        if !joining.is_empty() {
            let until = joining
                .iter()
                .map(|member| member.presence_since + timeout_delta(self.liveness.joiner_hold))
                .min()
                .expect("joining is not empty");
            return Some(HoldInfo {
                reason: HoldReason::Joining,
                members: joining.iter().map(|member| member.id.clone()).collect(),
                until: Some(until),
            });
        }
        let unready: Vec<&EngineMember> = gate
            .iter()
            .copied()
            .filter(|member| !member.ready)
            .collect();
        if !unready.is_empty() {
            return Some(HoldInfo {
                reason: HoldReason::Ready,
                members: unready.iter().map(|member| member.id.clone()).collect(),
                until: None,
            });
        }
        let short: Vec<&EngineMember> = gate
            .iter()
            .copied()
            .filter(|member| member.buffered < need)
            .collect();
        if !short.is_empty() {
            return Some(HoldInfo {
                reason: if source_gone {
                    HoldReason::Source
                } else {
                    HoldReason::Buffer
                },
                members: short.iter().map(|member| member.id.clone()).collect(),
                until: None,
            });
        }
        None
    }

    /// The `state` broadcast for the server.
    #[must_use]
    pub fn broadcast(&self) -> StateBroadcast {
        self.broadcast_with(&BroadcastOptions::default())
    }

    /// [`broadcast`](Self::broadcast) with relay flags, a warm relay for Up
    /// next's first item and the source-gone flag.
    #[must_use]
    pub fn broadcast_with(&self, options: &BroadcastOptions) -> StateBroadcast {
        let mut state = self.broadcast_fields(options);
        state.queue = self.broadcast_items(options).map(Cow::into_owned).collect();
        state
    }

    /// Build the wire snapshot directly from queue references. Only the item
    /// with a temporary warm relay needs an owned copy for the overlay.
    pub fn broadcast_json(&self, options: &BroadcastOptions) -> Value {
        self.serialize_broadcast(options, serde_json::value::Serializer)
            .expect("state is JSON")
    }

    pub fn broadcast_text(&self, options: &BroadcastOptions) -> String {
        let mut out = Vec::new();
        self.serialize_broadcast(options, &mut serde_json::Serializer::new(&mut out))
            .expect("state writes to memory");
        String::from_utf8(out).expect("JSON is UTF-8")
    }

    fn serialize_broadcast<S: serde::Serializer>(
        &self,
        options: &BroadcastOptions,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::Serialize;
        struct Queue<'a>(&'a SyncEngine, &'a BroadcastOptions);
        impl Serialize for Queue<'_> {
            fn serialize<T: serde::Serializer>(&self, serializer: T) -> Result<T::Ok, T::Error> {
                serializer.collect_seq(self.0.broadcast_items(self.1))
            }
        }
        let state = self.broadcast_fields(options);
        let queue = (!self.queue.is_empty()).then_some(Queue(self, options));
        crate::protocol::WireState(&state, queue).serialize(serializer)
    }

    fn broadcast_items<'a>(
        &'a self,
        options: &'a BroadcastOptions,
    ) -> impl Iterator<Item = Cow<'a, QueueItem>> {
        self.queue.iter_items().map(move |item| {
            let mut view = Cow::Borrowed(item);
            if let Some(warm) = options.warm.as_ref().filter(|warm| item.id == warm.id) {
                view.to_mut().media.relay = Some(warm.relay.clone());
            }
            view
        })
    }

    fn broadcast_fields(&self, options: &BroadcastOptions) -> StateBroadcast {
        let by_seek = self.seek_event_id == self.event_id;
        let now = self.now();
        let media = self.media.as_ref().map(|media| {
            let mut map = media_json(media);
            if let Some(member_id) = self
                .swap_by
                .as_deref()
                .and_then(|token| self.members.get(token))
                .map(|member| member.id.clone())
            {
                map.insert("swapBy".to_string(), Value::String(member_id));
            }
            if let Some(art) = self.art_json() {
                map.insert("art".to_string(), Value::Object(art));
            }
            map
        });
        let members = self
            .members
            .values()
            .map(|member| member.view(self.counts_for_gate_at(member, now)))
            .collect();
        StateBroadcast {
            group: self
                .group
                .as_ref()
                .map(|g| crate::transport_v17::GroupState {
                    wants_play: g.wants_play,
                    hold: if self.transport == Transport::Held
                        && (!self.live() || self.live_from() > 0.)
                    {
                        g.hold(options.source_gone)
                    } else {
                        None
                    },
                    members: g
                        .viewers
                        .iter()
                        .map(|(id, v)| {
                            (
                                id.clone(),
                                crate::transport_v17::MemberState {
                                    standing: v.standing,
                                    loading: v.loading,
                                    since: v.since.filter(|_| {
                                        v.standing != crate::transport_v17::Standing::Watching
                                    }),
                                    color: v.color.clone(),
                                },
                            )
                        })
                        .collect(),
                    queue_pass: if g.pass_for == self.queue.play {
                        g.pass.clone()
                    } else {
                        vec![]
                    },
                    live_from: self.live_from(),
                    behind: self.behind(),
                }),
            event_id: self.event_id,
            transport: self.transport.as_str().to_string(),
            position: self.position,
            server_time: self.server_time,
            media_id: self.media_id,
            media,
            members,
            seek_by: if by_seek { self.seek_by.clone() } else { None },
            seek_seq: if by_seek { Some(self.seek_seq) } else { None },
            relay: options.relay,
            relay_next: options.relay_next,
            queue: Vec::new(),
            queue_play: self.queue.play.clone(),
            hold: if self.group.is_some() {
                None
            } else {
                self.hold_info_with(options.source_gone)
            },
            advance: self.advance.clone(),
        }
    }
}

fn media_json(media: &HelloMedia) -> JsonMap<String, Value> {
    match media.to_json() {
        Value::Object(map) => map,
        _ => JsonMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use serde_json::json;

    use crate::protocol::{
        ArtMessage, ChatMessage, ReadyIntent, ReportMessage, SeekIntent, SwapIntent,
    };
    use crate::queue::QueueHow;

    fn base_t() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("parse")
            .with_timezone(&Utc)
    }

    fn approx(actual: f64, expected: f64, eps: f64) {
        assert!(
            (actual - expected).abs() <= eps,
            "expected {expected} +/- {eps}, got {actual}"
        );
    }

    fn b64(bytes: &[u8]) -> String {
        BASE64_STANDARD.encode(bytes)
    }

    fn png_fixture() -> Vec<u8> {
        let mut bytes = vec![0x89, 0x50, 0x4E, 0x47];
        bytes.extend(0..60u8);
        bytes
    }

    fn jpeg_fixture() -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF];
        bytes.extend((0..61u8).map(|i| 255u8.wrapping_sub(i)));
        bytes
    }

    fn media_with_json(value: Value) -> HelloMedia {
        HelloMedia::from_json(&value).expect("hello media parses")
    }

    fn media(name: &str, size: i64, duration: f64) -> HelloMedia {
        media_with_json(json!({
            "name": name,
            "size": size,
            "duration": duration,
        }))
    }

    fn media_url(name: &str, size: i64, duration: f64, url: &str) -> HelloMedia {
        media_with_json(json!({
            "name": name,
            "size": size,
            "duration": duration,
            "url": url,
        }))
    }

    fn queue_link(title: &str) -> QueueItem {
        QueueItem::new(
            media_url(title, 0, 0.0, &format!("https://example.com/{title}")),
            QueueHow::Direct,
            title,
        )
    }

    #[test]
    fn overdue_queue_countdown_never_predates_one_countdown_window() {
        let mut h = Harness::new();
        h.engine.group = Some(Default::default());
        h.engine.media = Some(media("ep", 1, 60.0));
        h.join("a", "Alice");
        assert!(h.engine.apply_queue_add("a", queue_link("next")).is_none());
        h.engine.transport = Transport::Playing;
        h.engine.position = f64::MAX;
        h.engine.whats_next();
        let advance = h.engine.advance.as_ref().expect("countdown");
        assert_eq!(advance.at + TimeDelta::seconds(advance.secs), h.t());
        h.engine.tick();
    }

    #[test]
    fn protocol_17_queue_pass_moves_request_to_next_viewer() {
        let mut h = Harness::new();
        h.engine.group = Some(Default::default());
        let a = h.join("a", "Alice");
        h.join("b", "Bob");
        assert!(h.engine.apply_queue_add("a", queue_link("test")).is_none());
        h.engine.whats_next();
        let play = h.engine.queue.play.clone().unwrap();
        h.advance(31);
        h.engine.retry_queue(h.t());
        let state = h.engine.broadcast();
        assert_eq!(state.queue_play, Some(play));
        assert_eq!(state.group.unwrap().queue_pass, vec![a]);
    }
    struct Harness {
        now: Arc<Mutex<DateTime<Utc>>>,
        engine: SyncEngine,
    }

    impl Harness {
        fn new() -> Self {
            Self::with_liveness(Liveness::default())
        }

        fn with_liveness(liveness: Liveness) -> Self {
            let now = Arc::new(Mutex::new(base_t()));
            let clock_now = Arc::clone(&now);
            let mut engine = SyncEngine::with_clock_and_liveness(
                Arc::new(move || *clock_now.lock().expect("clock lock")),
                liveness,
            );
            // Preserve the old ready-policy regression fixtures in this harness only.
            engine.group = None;
            Self { now, engine }
        }

        fn t(&self) -> DateTime<Utc> {
            *self.now.lock().expect("clock lock")
        }

        fn advance(&self, seconds: i64) {
            let mut guard = self.now.lock().expect("clock lock");
            *guard += TimeDelta::seconds(seconds);
        }

        fn advance_ms(&self, ms: i64) {
            let mut guard = self.now.lock().expect("clock lock");
            *guard += TimeDelta::milliseconds(ms);
        }

        fn join(&mut self, token: &str, name: &str) -> String {
            self.engine.apply_join(token, name, "")
        }

        fn buffer(&mut self, token: &str, secs: f64) {
            let position = self.engine.position_at();
            let event_id = self.engine.event_id;
            self.engine.apply_report(token, position, secs, event_id);
        }

        fn fail(&mut self, token: &str, error: &str, media_id: Option<i64>) {
            let position = self.engine.position_at();
            let event_id = self.engine.event_id;
            let media_id = media_id.unwrap_or(self.engine.media_id);
            self.engine
                .apply_report_with(token, position, 0.0, event_id, 0.0, media_id, None, error);
        }
    }

    #[test]
    fn non_finite_guards_seek_report_swap_and_broadcast() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_seek("a", f64::INFINITY);
        h.engine.apply_seek("a", f64::NAN);
        assert_eq!(h.engine.position, 0.0);
        let event_id = h.engine.event_id;
        h.engine.apply_report("a", f64::INFINITY, 1.0, event_id);
        h.engine.apply_report("a", 1.0, f64::INFINITY, event_id);
        assert_eq!(h.engine.members.get("a").expect("a").buffered, 0.0);
        let mut bad = media("x", 1, 0.0);
        bad.duration = f64::INFINITY;
        assert!(!h.engine.apply_swap("a", bad));
        assert_eq!(h.engine.media_id, 1);
        let mut nan = media("x", 1, 0.0);
        nan.duration = f64::NAN;
        assert!(!h.engine.apply_swap("a", nan));
        assert!(!h.engine.apply_swap("a", media("x", -1, 0.0)));
        assert_eq!(h.engine.media_id, 1);
        let state = h.engine.broadcast();
        serde_json::to_string(&state.to_json()).expect("state stays encodable");
    }

    #[test]
    fn away_member_never_blocks_and_ready_force_swap_reports_leave_it_away() {
        let mut h = Harness::new();
        h.join("a", "alice");
        let bob = h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        assert_eq!(h.engine.transport, Transport::Held, "bob is in the set");
        assert!(h.engine.apply_presence("a", &bob, Presence::Away).is_none());
        {
            let b = h.engine.members.get("b").expect("b");
            assert_eq!(b.presence, Presence::Away);
            assert!(!h.engine.counts_for_gate(b));
        }
        assert_eq!(h.engine.transport, Transport::Playing);
        let feed = h
            .engine
            .feed
            .drain()
            .into_iter()
            .rev()
            .find(|line| line.action == "away")
            .expect("away line");
        assert_eq!(
            [
                feed.actor.as_str(),
                feed.actor_id.as_str(),
                feed.target.as_deref().unwrap_or(""),
                feed.target_id.as_str()
            ],
            ["alice", "m1", "bob", "m2"]
        );
        let state = h.engine.broadcast();
        let last = state.members.last().expect("bob view");
        assert_eq!(last.presence, Presence::Away);
        assert!(!last.in_set);
        let last_json = last.to_json();
        assert_eq!(last_json["presence"], "away");
        assert_eq!(last_json["inSet"].as_bool(), Some(false));
        let first_json = state.members[0].to_json();
        assert_eq!(first_json["presence"], "in");
        h.engine.apply_ready("b", true);
        h.engine.apply_force("a", "all", true);
        h.buffer("b", 9.0);
        h.engine.apply_swap("a", media_url("n", 1, 0.0, "u"));
        {
            let b = h.engine.members.get("b").expect("b");
            assert_eq!(b.presence, Presence::Away);
            assert!(!h.engine.counts_for_gate(b));
        }
        assert!(h.engine.members.get("a").expect("a").in_set);
    }

    #[test]
    fn only_oneself_comes_back_in_through_joining_no_pause_while_playing() {
        let mut h = Harness::new();
        h.engine.media = Some(media("f", 1, 100.0));
        let alice = h.join("a", "alice");
        let bob = h.join("b", "bob");
        h.buffer("a", 4.0);
        h.buffer("b", 4.0);
        h.engine
            .apply_presence_with("b", &bob, Presence::Away, PresenceReason::Idle);
        let lines = h.engine.feed.drain();
        let line = lines.last().expect("away line");
        assert_eq!(line.action, "away");
        assert_eq!(line.target, None);
        assert_eq!(line.reason, "idle");
        h.engine.apply_ready("a", true);
        assert_eq!(h.engine.transport, Transport::Playing);
        assert_eq!(
            h.engine.apply_presence("a", &bob, Presence::Watching),
            Some(ErrCode::Forbidden)
        );
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Away,
            "others cannot bring bob back"
        );
        assert!(
            h.engine
                .apply_presence("b", "", Presence::Watching)
                .is_none()
        );
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Joining
        );
        assert_eq!(h.engine.feed.drain().last().expect("in line").action, "in");
        h.engine.apply_ready("b", true);
        h.advance(1);
        assert_eq!(
            h.engine.transport,
            Transport::Playing,
            "a joiner never holds a playing gate (D2)"
        );
        h.buffer("b", 4.0);
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Watching
        );
        assert_eq!(
            h.engine.transport,
            Transport::Playing,
            "it came in already in sync"
        );
        // The host can be set away like anyone.
        h.engine.members.get_mut("a").expect("a").host = true;
        h.engine.apply_presence("b", &alice, Presence::Away);
        assert_eq!(
            h.engine.members.get("a").expect("a").presence,
            Presence::Away
        );
    }

    #[test]
    fn errored_member_leaves_the_gate_and_clearing_puts_it_back() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.engine.apply_ready("b", true);
        h.buffer("a", 4.0);
        assert_eq!(h.engine.transport, Transport::Held, "bob has no buffer");
        h.fail("b", "Not allowed (403)", None);
        {
            let b = h.engine.members.get("b").expect("b");
            assert_eq!(b.error, "Not allowed (403)");
            assert!(!b.in_set);
        }
        assert_eq!(h.engine.transport, Transport::Playing, "alice plays alone");
        let state = h.engine.broadcast();
        let last_json = state.members.last().expect("bob").to_json();
        assert_eq!(last_json["error"], "Not allowed (403)");
        let first_json = state.members[0].to_json();
        assert!(first_json.get("error").is_none());
        h.engine.apply_ready("b", true);
        assert!(
            !h.engine.members.get("b").expect("b").in_set,
            "ready does not bring it back while errored"
        );
        // A report of another media does not set it; a clean one clears it.
        let old_media = h.engine.media_id - 1;
        h.fail("b", "x", Some(old_media));
        {
            let b = h.engine.members.get("b").expect("b");
            assert!(b.error.is_empty());
            assert!(b.in_set, "ready and playing: back like a stale return");
        }
        assert_eq!(h.engine.transport, Transport::Held, "bob is buffering");
    }

    #[test]
    fn swap_clears_error_and_held_clearing_puts_it_in_the_set() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.fail("b", "Not found (404)", None);
        h.engine.apply_swap("a", media_url("n", 1, 0.0, "u"));
        {
            let b = h.engine.members.get("b").expect("b");
            assert!(b.error.is_empty());
            assert!(b.in_set);
        }
        h.fail("b", "Not found (404)", None);
        assert!(!h.engine.members.get("b").expect("b").in_set);
        h.buffer("b", 4.0);
        {
            let b = h.engine.members.get("b").expect("b");
            assert!(b.error.is_empty());
            assert!(b.in_set);
        }
        // report.error is cleaned and cut at the protocol layer.
        let long_error = format!("  a\nb  {}", "x".repeat(200));
        let report = ReportMessage::from_json(&json!({
            "t": "report",
            "position": 0,
            "buffered": 0,
            "eventId": 0,
            "error": long_error,
        }))
        .expect("report parses");
        assert_eq!(report.error.len(), RelayConstants::MAX_MEMBER_ERROR_LENGTH);
    }

    #[test]
    fn join_while_held_lands_in_the_set_and_playback_stays_held() {
        let mut h = Harness::new();
        h.join("a", "alice");
        assert_eq!(h.engine.transport, Transport::Held);
        assert!(h.engine.members.get("a").expect("a").in_set);
        let state = h.engine.broadcast();
        assert!(state.members[0].in_set);
    }

    #[test]
    fn single_ready_and_buffered_auto_plays() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        assert!(h.engine.members.get("a").expect("a").in_set);
        assert_eq!(h.engine.transport, Transport::Held);
        h.buffer("a", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn late_joiner_does_not_halt_playback() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.join("b", "bob");
        assert_eq!(h.engine.transport, Transport::Playing);
        assert!(!h.engine.members.get("b").expect("b").in_set);
    }

    #[test]
    fn single_unready_in_playing_set_pauses_and_stays_in_set() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.engine.apply_ready("b", true);
        h.buffer("a", 4.0);
        h.buffer("b", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.engine.apply_ready("b", false);
        assert_eq!(h.engine.transport, Transport::Held);
        assert!(h.engine.members.get("b").expect("b").in_set);
    }

    #[test]
    fn a_drop_is_not_a_leave_gone_out_of_gate_kept_with_ready_flag() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.engine.apply_ready("b", true);
        h.buffer("a", 4.0);
        h.buffer("b", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.engine.apply_gone("b");
        assert_eq!(h.engine.transport, Transport::Playing);
        {
            let b = h.engine.members.get("b").expect("b");
            assert_eq!(b.presence, Presence::Gone);
            assert!(b.ready);
            assert_eq!(b.gone_since(), Some(h.t()));
        }
        let state = h.engine.broadcast();
        let last = state.members.last().expect("bob view");
        assert_eq!(last.presence, Presence::Gone);
        assert_eq!(last.gone_since, Some(h.t()));
        assert!(!last.in_set);
        let last_json = last.to_json();
        assert_eq!(last_json["presence"], "gone");
        assert_eq!(last_json["inSet"].as_bool(), Some(false));
        assert!(last_json.get("goneSince").is_some());
        h.engine.apply_leave_with("b", "bye");
        assert!(!h.engine.members.contains_key("b"));
        assert_eq!(h.engine.feed.drain().last().expect("leave").reason, "bye");
    }

    #[test]
    fn silent_past_the_limit_goes_gone_not_a_leave() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.engine.apply_ready("b", true);
        h.buffer("a", 4.0);
        h.buffer("b", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.advance(15);
        h.buffer("a", 4.0);
        assert!(
            h.engine.sweep_silent().is_empty(),
            "exactly the limit is not past it"
        );
        h.advance(1);
        h.buffer("a", 4.0);
        assert_eq!(h.engine.sweep_silent(), vec!["b".to_string()]);
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Gone
        );
        assert_eq!(h.engine.transport, Transport::Playing);
        assert!(
            !h.engine
                .feed
                .drain()
                .iter()
                .any(|line| line.action == "leave")
        );
    }

    #[test]
    fn gone_member_leaves_after_grace_feed_leave_reason_grace() {
        let mut h = Harness::new();
        let left = Arc::new(Mutex::new(Vec::<String>::new()));
        let left_cb = Arc::clone(&left);
        h.engine.on_left = Some(Box::new(move |member| {
            left_cb.lock().expect("left lock").push(member.id.clone());
        }));
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_gone("b");
        h.advance(9 * 60 + 59);
        h.buffer("a", 0.0);
        h.engine.tick();
        assert!(h.engine.members.contains_key("b"));
        h.advance(1);
        h.buffer("a", 0.0);
        h.engine.tick();
        assert!(!h.engine.members.contains_key("b"));
        assert_eq!(*left.lock().expect("left lock"), vec!["m2".to_string()]);
        let leaves: Vec<FeedMessage> = h
            .engine
            .feed
            .drain()
            .into_iter()
            .filter(|line| line.action == "leave")
            .collect();
        assert_eq!(leaves.len(), 1);
        assert_eq!(
            [
                leaves[0].actor.as_str(),
                leaves[0].actor_id.as_str(),
                leaves[0].reason.as_str()
            ],
            ["bob", "m2", "grace"]
        );
    }

    #[test]
    fn initial_media_three_join_while_held_two_ready_stays_held() {
        let mut h = Harness::new();
        h.engine.media = Some(media("f", 1, 0.0));
        h.join("a", "alice");
        h.join("b", "bob");
        h.join("c", "cara");
        h.engine.apply_ready("a", true);
        h.engine.apply_ready("b", true);
        h.buffer("a", 6.0);
        h.buffer("b", 6.0);
        h.buffer("c", 6.0);
        assert_eq!(h.engine.transport, Transport::Held);
        h.engine.apply_ready("c", true);
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn one_ready_of_two_fresh_stays_held() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Held);
        assert!(h.engine.members.get("a").expect("a").in_set);
    }

    #[test]
    fn second_ready_opens_the_gate() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Held);
        h.engine.apply_ready("b", true);
        h.buffer("b", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn silent_other_gone_exempts_the_lone_watcher() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.advance(16);
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Gone
        );
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn late_joiner_outside_set_never_blocks() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.engine.apply_ready("b", true);
        h.buffer("a", 6.0);
        h.buffer("b", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.join("c", "cara");
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn clock_advances_only_while_playing() {
        let mut h = Harness::new();
        assert_eq!(h.engine.position_at(), 0.0);
        h.advance(10);
        assert_eq!(h.engine.position_at(), 0.0);
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        h.advance(10);
        approx(h.engine.position_at(), 10.0, 0.001);
    }

    #[test]
    fn lagging_report_cannot_drag_clock_backward_or_forward() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        h.advance(100);
        approx(h.engine.position_at(), 100.0, 0.01);
        let event_id = h.engine.event_id;
        h.engine.apply_report("a", 5.0, 4.0, event_id);
        approx(h.engine.position_at(), 100.0, 0.01);
        h.engine.apply_report("a", 5000.0, 4.0, event_id);
        approx(h.engine.position_at(), 100.0, 0.01);
    }

    #[test]
    fn stale_event_id_report_position_ignored_buffer_kept() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        h.advance(50);
        h.engine.apply_seek("a", 200.0);
        let event_id = h.engine.event_id;
        h.engine.apply_report("a", 9999.0, 7.0, event_id - 1);
        approx(h.engine.position_at(), 200.0, 0.01);
        assert_eq!(h.engine.members.get("a").expect("a").buffered, 7.0);
    }

    #[test]
    fn free_seek_while_playing_keeps_transport_and_jumps_edge() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        h.advance(30);
        let before = h.engine.event_id;
        h.engine.apply_seek("a", 600.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        approx(h.engine.position_at(), 600.0, 0.01);
        assert!(h.engine.event_id > before);
        assert!(h.engine.members.get("a").expect("a").ready);
    }

    #[test]
    fn unpause_uses_server_clock_and_laggards_seek_forward() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.engine.apply_ready("b", true);
        h.buffer("a", 4.0);
        h.buffer("b", 4.0);
        h.advance(60);
        h.engine.apply_ready("b", false);
        let frozen = h.engine.position_at();
        approx(frozen, 60.0, 0.01);
        h.advance(30);
        approx(h.engine.position_at(), 60.0, 0.01);
        h.engine.apply_ready("b", true);
        h.buffer("a", 4.0);
        h.buffer("b", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        approx(h.engine.position_at(), 60.0, 0.01);
    }

    #[test]
    fn zero_buffer_pauses_refill_resumes_and_flags_untouched() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.engine.feed.drain();
        let position = h.engine.position_at();
        let event_id = h.engine.event_id;
        h.engine.apply_report("a", position, 0.0, event_id);
        assert_eq!(h.engine.transport, Transport::Held);
        assert!(h.engine.members.get("a").expect("a").ready);
        let actions: Vec<String> = h
            .engine
            .feed
            .drain()
            .into_iter()
            .map(|f| f.action)
            .collect();
        assert!(actions.contains(&"pause".to_string()));
        assert!(!actions.contains(&"unready".to_string()));
        h.buffer("a", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn restore_puts_back_position_held_and_finished_stays_finished() {
        let mut h = Harness::new();
        h.join("a", "alice");
        let ep2 = media("Ep02.mkv", 9, 90.0);
        let restore_playing = SwapRestore {
            position: 42.5,
            transport: "playing".to_string(),
        };
        assert!(
            h.engine
                .apply_swap_with("a", ep2.clone(), None, Some(&restore_playing))
        );
        approx(h.engine.position_at(), 42.5, 0.0001);
        assert_eq!(h.engine.transport, Transport::Held);
        assert_eq!(
            h.engine.feed.drain().last().expect("swap").reason,
            "restore"
        );
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        assert_eq!(
            h.engine.transport,
            Transport::Playing,
            "the gate starts it again"
        );
        let restore_finished = SwapRestore {
            position: 90.0,
            transport: "finished".to_string(),
        };
        assert!(
            h.engine
                .apply_swap_with("a", ep2.clone(), None, Some(&restore_finished))
        );
        approx(h.engine.position_at(), 90.0, 0.0001);
        assert_eq!(h.engine.transport, Transport::Finished);
        // Restore clamps to the media length and negative positions to zero.
        let restore_high = SwapRestore {
            position: 999.0,
            transport: "held".to_string(),
        };
        assert!(
            h.engine
                .apply_swap_with("a", ep2.clone(), None, Some(&restore_high))
        );
        approx(h.engine.position_at(), 90.0, 0.0001);
        // swap.restore and media round-trip through the wire shape.
        let mut intent = SwapIntent::new(ep2.clone());
        intent.restore = Some(SwapRestore {
            position: 3.0,
            transport: "playing".to_string(),
        });
        let back = SwapIntent::from_json(&intent.to_json()).expect("swap intent");
        assert_eq!(back.restore.as_ref().expect("restore").position, 3.0);
        assert_eq!(back.restore.as_ref().expect("restore").transport, "playing");
        assert!(
            SwapIntent::from_json(&SwapIntent::new(ep2.clone()).to_json())
                .expect("swap intent")
                .restore
                .is_none()
        );
        let restore_negative = SwapRestore {
            position: -4.0,
            transport: "held".to_string(),
        };
        assert!(h.engine.apply_swap_with(
            "a",
            media("zero", 9, 0.0),
            None,
            Some(&restore_negative)
        ));
        assert_eq!(h.engine.position, 0.0);
        assert_eq!(h.engine.transport, Transport::Held);
    }

    #[test]
    fn swap_bumps_media_id_holds_keeps_ready_and_fresh_members_in_set() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        let ep2 = media("Ep02.mkv", 9, 90.0);
        assert!(h.engine.apply_swap("a", ep2));
        assert_eq!(h.engine.media_id, 2);
        assert_eq!(h.engine.transport, Transport::Held);
        assert_eq!(h.engine.position_at(), 0.0);
        {
            let a = h.engine.members.get("a").expect("a");
            assert!(a.in_set);
            assert!(a.ready);
            assert_eq!(a.buffered, 0.0);
        }
        h.buffer("a", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn member_present_at_swap_blocks_until_ready() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.join("c", "cara");
        let ep2 = media("Ep02.mkv", 9, 90.0);
        h.engine.apply_swap("a", ep2);
        h.engine.apply_ready("a", true);
        h.engine.apply_ready("b", true);
        h.buffer("a", 6.0);
        h.buffer("b", 6.0);
        h.buffer("c", 6.0);
        assert_eq!(h.engine.transport, Transport::Held);
        assert!(h.engine.members.get("c").expect("c").in_set);
        h.engine.apply_ready("c", true);
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn joiner_while_playing_never_holds_anyone_back() {
        let mut h = Harness::new();
        h.join("a", "alice");
        let ep2 = media("Ep02.mkv", 9, 90.0);
        h.engine.apply_swap("a", ep2);
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.join("b", "bob");
        h.buffer("b", 0.0);
        assert!(!h.engine.members.get("b").expect("b").in_set);
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn gone_member_stays_out_of_gate_and_comes_in_through_joining() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("b", true);
        h.engine.apply_gone("b");
        h.engine.apply_ready("a", true);
        let ep2 = media("Ep02.mkv", 9, 90.0);
        h.engine.apply_swap("a", ep2);
        assert!(
            !h.engine
                .counts_for_gate(h.engine.members.get("b").expect("b"))
        );
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        assert!(h.engine.apply_takeover("b", 1));
        {
            let b = h.engine.members.get("b").expect("b");
            assert_eq!(b.presence, Presence::Joining);
            assert!(b.ready);
        }
        h.buffer("b", 0.0);
        assert_eq!(
            h.engine.transport,
            Transport::Playing,
            "returning never pauses a playing gate (D2)"
        );
        h.buffer("b", 6.0);
        {
            let b = h.engine.members.get("b").expect("b");
            assert_eq!(b.presence, Presence::Watching);
            assert!(h.engine.counts_for_gate(b));
        }
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn previous_media_buffer_never_starts_the_new_one() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.engine.apply_ready("b", true);
        let ep2 = media("Ep02.mkv", 9, 90.0);
        h.engine.apply_swap("a", ep2);
        let old_event = h.engine.event_id - 1;
        h.engine
            .apply_report_with("a", 30.0, 20.0, old_event, 0.0, 1, None, "");
        h.engine
            .apply_report_with("b", 30.0, 20.0, old_event, 0.0, 1, None, "");
        assert_eq!(h.engine.members.get("a").expect("a").buffered, 0.0);
        h.engine.tick();
        assert_eq!(h.engine.transport, Transport::Held);
        let event_id = h.engine.event_id;
        h.engine
            .apply_report_with("a", 0.0, 6.0, event_id, 0.0, 2, None, "");
        h.engine
            .apply_report_with("b", 0.0, 6.0, event_id, 0.0, 2, None, "");
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn force_play_all_readies_everyone_attributed() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.feed.drain();
        h.engine.apply_force("a", "all", true);
        {
            let b = h.engine.members.get("b").expect("b");
            assert!(b.ready);
            assert!(b.in_set);
        }
        let feeds = h.engine.feed.drain();
        assert!(
            feeds
                .iter()
                .any(|f| f.action == "force-play" && f.actor == "alice")
        );
    }

    #[test]
    fn force_single_by_member_id() {
        let mut h = Harness::new();
        h.join("a", "alice");
        let id_b = h.join("b", "bob");
        h.engine.feed.drain();
        h.engine.apply_force("a", &id_b, true);
        assert!(h.engine.members.get("b").expect("b").ready);
        let feeds = h.engine.feed.drain();
        assert!(feeds.iter().any(|f| {
            f.action == "force-ready" && f.actor == "alice" && f.target.as_deref() == Some("bob")
        }));
    }

    #[test]
    fn force_unknown_id_is_a_no_op() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.feed.drain();
        h.engine.apply_force("a", "m99", true);
        assert!(h.engine.feed.drain().is_empty());
    }

    #[test]
    fn rapid_unready_ready_converges_to_playing_with_balanced_pairs() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.engine.feed.drain();
        for _ in 0..10 {
            h.engine.apply_ready("a", false);
            h.engine.apply_ready("a", true);
        }
        h.buffer("a", 4.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        assert!(h.engine.members.get("a").expect("a").ready);
        let actions: Vec<String> = h
            .engine
            .feed
            .drain()
            .into_iter()
            .map(|f| f.action)
            .collect();
        let pauses = actions.iter().filter(|a| *a == "pause").count();
        let resumes = actions.iter().filter(|a| *a == "resume").count();
        assert_eq!(pauses, resumes);
    }

    #[test]
    fn nan_and_negative_seek_ignored_with_edge_and_event_id_untouched() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 4.0);
        h.advance(20);
        let event_id = h.engine.event_id;
        h.engine.apply_seek("a", f64::NAN);
        h.engine.apply_seek("a", -5.0);
        approx(h.engine.position_at(), 20.0, 0.01);
        assert_eq!(h.engine.event_id, event_id);
        assert!(!h.engine.feed.drain().iter().any(|f| f.action == "seek"));
    }

    #[test]
    fn nan_buffered_counts_as_zero_and_gate_holds() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        let event_id = h.engine.event_id;
        h.engine.apply_report("a", 0.0, f64::NAN, event_id);
        assert_eq!(h.engine.members.get("a").expect("a").buffered, 0.0);
        assert_eq!(h.engine.transport, Transport::Held);
    }

    #[test]
    fn big_drift_seeks_either_direction() {
        assert_eq!(correction_for(100.0, 0.0), Correction::Seek);
        assert_eq!(correction_for(0.0, 100.0), Correction::Seek);
    }

    #[test]
    fn ahead_beyond_threshold_slows_to_slow_down() {
        assert_eq!(correction_for(3.0, 0.0), Correction::SlowDown);
        assert_eq!(correction_for(1.6, 0.0), Correction::SlowDown);
    }

    #[test]
    fn correction_deadzone_does_nothing() {
        assert_eq!(correction_for(1.0, 0.0), Correction::None);
        assert_eq!(correction_for(0.0, 3.0), Correction::None);
        assert_eq!(correction_for(5.1, 0.0), Correction::Seek);
        assert_eq!(correction_for(5.0, 0.0), Correction::SlowDown);
    }

    #[test]
    fn state_json_round_trips_with_member_views() {
        let mut h = Harness::new();
        h.join("a", "alice");
        let state = h.engine.broadcast();
        let json = state.to_json();
        assert_eq!(json["transport"], "held");
        assert_eq!(json["members"][0]["name"], "alice");
        assert_eq!(json["members"][0]["id"], "m1");
        let back = StateBroadcast::from_json(&json).expect("state parses");
        assert_eq!(back.transport, "held");
        assert_eq!(back.members.len(), 1);
        assert_eq!(back.members[0].name, "alice");
        assert_eq!(back.members[0].id, "m1");
    }

    #[test]
    fn ready_member_back_from_gone_is_in_set_again_once_in_sync() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.engine.apply_ready("b", true);
        h.buffer("a", 6.0);
        h.buffer("b", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        // bob goes silent past the limit; alice keeps reporting.
        for _ in 0..16 {
            h.advance(1);
            h.buffer("a", 6.0);
            h.engine.tick();
        }
        {
            let b = h.engine.members.get("b").expect("b");
            assert_eq!(b.presence, Presence::Gone);
            assert!(b.ready);
        }
        // No media up: nothing to load, bob is `in` at once and gated again
        // without pressing Space.
        assert!(h.engine.apply_takeover("b", 1));
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Watching
        );
        let state = h.engine.broadcast();
        let bob_view = state
            .members
            .iter()
            .find(|m| m.id == "m2")
            .expect("bob view");
        assert!(bob_view.in_set);
    }

    #[test]
    fn unready_late_joiner_does_not_join_on_reports() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        h.join("b", "bob");
        h.buffer("b", 6.0);
        assert!(!h.engine.members.get("b").expect("b").in_set);
    }

    #[test]
    fn away_survives_a_drop_and_comes_back_away_not_joining() {
        let mut h = Harness::new();
        h.join("a", "alice");
        let bob = h.join("b", "bob");
        h.engine.apply_presence("b", &bob, Presence::Away);
        h.engine.apply_gone("b");
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Gone
        );
        h.engine.apply_takeover("b", 2);
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Away
        );
        // Setting a gone member away marks it for its return without a feed line.
        h.engine.apply_gone("b");
        h.engine.feed.drain();
        h.engine.apply_presence("a", "m2", Presence::Away);
        assert!(h.engine.feed.drain().is_empty());
        assert!(h.engine.members.get("b").expect("b").away_before_gone);
        h.engine.apply_presence("a", "m2", Presence::Away);
        assert!(h.engine.feed.drain().is_empty());
    }

    #[test]
    fn gone_line_waits_quick_return_silent_late_return_says_return() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.feed.drain();
        h.engine.apply_gone("b");
        h.advance(9);
        h.buffer("a", 0.0);
        h.engine.tick();
        assert!(!h.engine.feed.drain().iter().any(|f| f.action == "gone"));
        h.engine.apply_takeover("b", 1);
        assert!(
            h.engine
                .feed
                .drain()
                .iter()
                .filter(|f| f.action != "pause" && f.action != "resume")
                .count()
                == 0,
            "a quick return is silent"
        );
        h.engine.apply_gone("b");
        h.advance(10);
        h.buffer("a", 0.0);
        h.engine.tick();
        let gone: Vec<FeedMessage> = h
            .engine
            .feed
            .drain()
            .into_iter()
            .filter(|f| f.action == "gone")
            .collect();
        assert_eq!(gone.len(), 1);
        assert_eq!(
            [gone[0].actor.as_str(), gone[0].actor_id.as_str()],
            ["bob", "m2"]
        );
        h.engine.apply_takeover("b", 2);
        assert!(h.engine.feed.drain().iter().any(|f| f.action == "return"));
    }

    #[test]
    fn joiner_while_playing_never_changes_transport_even_ready() {
        let mut h = Harness::new();
        h.engine.media = Some(media("Ep01.mkv", 9, 600.0));
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        let events = h.engine.event_id;
        h.join("b", "bob");
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Joining
        );
        h.engine.apply_ready("b", true);
        h.buffer("b", 0.0);
        h.advance(10);
        let event_id = h.engine.event_id;
        h.engine.apply_report("b", 0.0, 30.0, event_id);
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Joining,
            "its buffer is at 0, not at the server position"
        );
        h.buffer("a", 6.0);
        assert_eq!(
            (h.engine.transport, h.engine.event_id),
            (Transport::Playing, events)
        );
        h.buffer("b", 6.0);
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Watching
        );
        assert_eq!(
            (h.engine.transport, h.engine.event_id),
            (Transport::Playing, events),
            "in, already in sync"
        );
        assert!(!h.engine.feed.drain().iter().any(|f| f.action == "pause"));
    }

    #[test]
    fn while_held_a_joiner_holds_at_most_joiner_hold_then_the_others_start() {
        let mut h = Harness::new();
        h.engine.media = Some(media("Ep01.mkv", 9, 600.0));
        h.join("a", "alice");
        h.buffer("a", 6.0);
        h.engine.apply_ready("a", true);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.engine.apply_ready("a", false);
        assert_eq!(h.engine.transport, Transport::Held);
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        assert_eq!(
            h.engine.transport,
            Transport::Held,
            "bob joined while held: he is waited for"
        );
        let hold = h.engine.hold_info().expect("hold");
        assert_eq!(hold.reason, HoldReason::Joining);
        assert_eq!(hold.members, vec!["m2".to_string()]);
        assert_eq!(hold.until, Some(h.t() + TimeDelta::seconds(15)));
        h.advance(14);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert_eq!(h.engine.transport, Transport::Held);
        h.advance(1);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert_eq!(h.engine.transport, Transport::Playing, "bounded hold (D2)");
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Joining
        );
    }

    #[test]
    fn joining_ends_on_a_report_error_or_the_timeout() {
        let mut h = Harness::new();
        h.engine.media = Some(media("Ep01.mkv", 9, 600.0));
        h.join("a", "alice");
        h.join("b", "bob");
        let event_id = h.engine.event_id;
        let media_id = h.engine.media_id;
        h.engine.apply_report_with(
            "a",
            0.0,
            0.0,
            event_id,
            0.0,
            media_id,
            None,
            "Not found (404)",
        );
        {
            let a = h.engine.members.get("a").expect("a");
            assert_eq!(a.presence, Presence::Watching);
            assert!(!h.engine.counts_for_gate(a), "the error keeps it out");
        }
        for _ in 0..59 {
            h.advance(1);
            h.buffer("b", 0.0);
            h.engine.tick();
        }
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Joining
        );
        h.advance(1);
        h.buffer("b", 0.0);
        h.engine.tick();
        assert_eq!(
            h.engine.members.get("b").expect("b").presence,
            Presence::Watching
        );
    }

    #[test]
    fn hold_reasons_ready_buffer_source_and_start() {
        let mut h = Harness::new();
        h.engine.media = Some(media("Ep01.mkv", 9, 600.0));
        h.join("a", "alice");
        h.buffer("a", 6.0);
        assert_eq!(
            h.engine.hold_info().expect("hold").reason,
            HoldReason::Ready
        );
        h.engine.apply_ready("a", true);
        let ep = media("Ep01.mkv", 9, 600.0);
        h.engine.apply_swap("a", ep);
        {
            let hold = h.engine.hold_info().expect("hold");
            assert_eq!(hold.reason, HoldReason::Buffer);
            assert_eq!(hold.members, vec!["m1".to_string()]);
        }
        assert_eq!(
            h.engine.hold_info_with(true).expect("hold").reason,
            HoldReason::Source
        );
        h.engine.apply_presence("a", "", Presence::Away);
        assert_eq!(
            h.engine.hold_info().expect("hold").reason,
            HoldReason::Start
        );
        let state_json = h.engine.broadcast().to_json();
        assert_eq!(
            state_json["hold"],
            json!({"reason": "start", "members": []})
        );
    }

    #[test]
    fn feed_lines_carry_ids_and_rising_seq_and_replay_keeps_last_lines() {
        let mut h = Harness::new();
        h.join("a", "alice");
        let bob = h.join("b", "bob");
        h.engine.apply_force("a", &bob, true);
        let lines = h.engine.feed.drain();
        let seqs: Vec<i64> = lines.iter().map(|f| f.seq).collect();
        assert_eq!(seqs, vec![1, 2, 3]);
        let last = lines.last().expect("line");
        assert_eq!(
            [
                last.actor_id.as_str(),
                last.target_id.as_str(),
                last.target.as_deref().unwrap_or("")
            ],
            ["m1", "m2", "bob"]
        );
        for i in 0..60 {
            h.engine.apply_seek("a", i as f64);
        }
        h.engine.feed.drain();
        assert_eq!(
            h.engine.feed.after(2).len(),
            RelayConstants::FEED_REPLAY_LINES,
            "bounded"
        );
        let replay = h.engine.feed.after(60);
        let replay_seqs: Vec<i64> = replay.iter().map(|f| f.seq).collect();
        assert_eq!(replay_seqs, vec![61, 62, 63]);
        assert!(replay.iter().all(|f| f.replayed));
        let json = replay[0].to_json();
        assert_eq!(json["seq"], 61);
        assert_eq!(json["actorId"], "m1");
        assert_eq!(json["replayed"].as_bool(), Some(true));
        let parsed = FeedMessage::from_json(&json).expect("feed parses");
        assert!(parsed.replayed);
    }

    #[test]
    fn liveness_silence_gone_notice_and_grace_follow_custom_liveness() {
        let mut h = Harness::with_liveness(Liveness {
            silence: Duration::from_secs(5 * 60),
            gone_notice: Duration::from_secs(60),
            grace: Duration::from_secs(10 * 60),
            ..Liveness::default()
        });
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.engine.feed.drain();
        h.advance(5 * 60);
        h.engine.tick();
        assert_eq!(
            h.engine.members.get("a").expect("a").presence,
            Presence::Watching,
            "not past the silence yet"
        );
        h.advance(1);
        h.engine.tick();
        assert_eq!(
            h.engine.members.get("a").expect("a").presence,
            Presence::Gone
        );
        assert!(h.engine.feed.drain().is_empty());
        h.advance(60);
        h.engine.tick();
        let actions: Vec<String> = h
            .engine
            .feed
            .drain()
            .into_iter()
            .map(|f| f.action)
            .collect();
        assert_eq!(actions, vec!["gone".to_string()]);
        h.advance(8 * 60 + 59);
        h.engine.tick();
        assert!(!h.engine.members.is_empty());
        h.advance(1);
        h.engine.tick();
        assert!(h.engine.members.is_empty());
        let actions: Vec<String> = h
            .engine
            .feed
            .drain()
            .into_iter()
            .map(|f| f.action)
            .collect();
        assert_eq!(actions, vec!["leave".to_string()]);
    }

    #[test]
    fn liveness_defaults_match_dart() {
        let h = Harness::new();
        let liveness = h.engine.liveness;
        assert_eq!(
            [
                liveness.silence,
                liveness.grace,
                liveness.gone_notice,
                liveness.joiner_hold,
                liveness.joining_timeout,
                liveness.ping_interval
            ],
            [
                Duration::from_secs(15),
                Duration::from_secs(10 * 60),
                Duration::from_secs(10),
                Duration::from_secs(15),
                Duration::from_secs(60),
                Duration::from_secs(5),
            ]
        );
    }

    fn play_to<F: Fn(f64) -> f64>(h: &mut Harness, secs: f64, buffered: F) {
        while h.engine.position_at() < secs {
            h.advance_ms(500);
            let position = h.engine.position_at();
            let value = buffered(position);
            let event_id = h.engine.event_id;
            h.engine.apply_report("a", position, value, event_id);
            h.engine.tick();
        }
    }

    #[test]
    fn last_seconds_play_out_with_less_than_four_seconds_left_then_finished() {
        let mut h = Harness::new();
        h.engine.media = Some(media("f", 1, 20.0));
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        // mpv's read-ahead cannot exceed what is left of the file.
        play_to(&mut h, 19.5, |pos| (20.0 - pos).clamp(0.0, 6.0));
        assert_eq!(h.engine.transport, Transport::Playing);
        h.advance(1);
        h.engine.tick();
        assert_eq!(h.engine.transport, Transport::Finished);
        approx(h.engine.position_at(), 20.0, 0.0001);
        assert_eq!(h.engine.broadcast().transport, "finished");
        // Finished never auto-resumes, however ready everyone is.
        h.advance(5);
        h.buffer("a", 0.0);
        h.engine.tick();
        assert_eq!(h.engine.transport, Transport::Finished);
    }

    #[test]
    fn seek_back_from_finished_resumes_for_ready_members() {
        let mut h = Harness::new();
        h.engine.media = Some(media("f", 1, 20.0));
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        h.advance(21);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert_eq!(h.engine.transport, Transport::Finished);
        h.engine.apply_seek("a", 5.0);
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        approx(h.engine.position_at(), 5.0, 0.0001);
    }

    #[test]
    fn swap_after_finished_resets_to_held() {
        let mut h = Harness::new();
        h.engine.media = Some(media("f", 1, 20.0));
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        h.advance(21);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert_eq!(h.engine.transport, Transport::Finished);
        h.engine
            .apply_swap("a", media_url("g", 1, 0.0, "http://x/g"));
        assert_eq!(h.engine.transport, Transport::Held);
        assert_eq!(h.engine.media.as_ref().expect("media").duration, 0.0);
    }

    #[test]
    fn duration_learned_from_reports_for_current_media_only() {
        let mut h = Harness::new();
        h.engine.media = Some(media("f", 1, 0.0));
        h.join("a", "alice");
        let event_id = h.engine.event_id;
        let media_id = h.engine.media_id;
        h.engine
            .apply_report_with("a", 0.0, 1.0, event_id, 99.0, media_id - 1, None, "");
        assert_eq!(h.engine.media.as_ref().expect("media").duration, 0.0);
        h.engine
            .apply_report_with("a", 0.0, 1.0, event_id, 42.5, media_id, None, "");
        assert_eq!(h.engine.media.as_ref().expect("media").duration, 42.5);
        let state = h.engine.broadcast();
        let duration = state
            .media
            .as_ref()
            .and_then(|media| media.get("duration"))
            .and_then(Value::as_f64);
        assert_eq!(duration, Some(42.5));
    }

    #[test]
    fn requirement_is_min_four_seconds_and_remaining_with_slack() {
        let mut h = Harness::new();
        h.engine.media = Some(media("f", 1, 20.0));
        h.join("a", "alice");
        h.engine.apply_seek("a", 18.0);
        assert!(h.engine.required_buffer_secs() < RelayConstants::MIN_BUFFER_SECS);
        h.engine.apply_seek("a", 5.0);
        assert_eq!(
            h.engine.required_buffer_secs(),
            RelayConstants::MIN_BUFFER_SECS
        );
        h.engine.media = Some(media("f", 1, 0.0));
        assert_eq!(
            h.engine.required_buffer_secs(),
            RelayConstants::MIN_BUFFER_SECS
        );
    }

    #[test]
    fn state_carries_who_sent_the_seek_and_its_seq_only_for_that_event() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.engine.apply_seek_with("a", 10.0, 7);
        let state = h.engine.broadcast();
        assert_eq!(state.seek_by.as_deref(), Some("m1"));
        assert_eq!(state.seek_seq, Some(7));
        let json = state.to_json();
        assert_eq!(json["seekBy"], "m1");
        assert_eq!(json["seekSeq"], 7);
        let back = StateBroadcast::from_json(&json).expect("state parses");
        assert_eq!(back.seek_by.as_deref(), Some("m1"));
        assert_eq!(back.seek_seq, Some(7));
        // A later event (gate) is not attributed to the seek.
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        let state = h.engine.broadcast();
        assert_eq!(state.transport, "playing");
        assert_eq!(state.seek_by, None);
        assert_eq!(state.seek_seq, None);
    }

    #[test]
    fn host_flag_is_only_the_marked_member_and_serializes_as_host_true() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.members.get_mut("a").expect("a").host = true;
        let state = h.engine.broadcast();
        assert!(state.members[0].host);
        assert!(!state.members[1].host);
        let json = state.to_json();
        assert_eq!(json["members"][0]["host"].as_bool(), Some(true));
        assert!(json["members"][1].get("host").is_none());
        let back = StateBroadcast::from_json(&json).expect("state parses");
        assert_eq!(
            back.members.iter().map(|m| m.host).collect::<Vec<_>>(),
            vec![true, false]
        );
    }

    #[test]
    fn join_keeps_avatar_bytes_and_state_carries_only_the_hash() {
        let mut h = Harness::new();
        let png = png_fixture();
        let png_b64 = b64(&png);
        h.engine.apply_join("a", "alice", &png_b64);
        let hash = h.engine.members.get("a").expect("a").avatar_hash.clone();
        assert_eq!(hash.len(), 16);
        assert_eq!(h.engine.avatar_for(&hash), Some(png.as_slice()));
        let served = h.engine.avatar_storage(&hash).unwrap().clone();
        assert_eq!(served.as_ptr(), h.engine.avatar_for(&hash).unwrap().as_ptr());
        let state = h.engine.broadcast();
        assert_eq!(state.members[0].avatar_hash, hash);
        let text = serde_json::to_string(&state.to_json()).expect("state json");
        assert!(!text.contains(&png_b64));
        h.join("b", "bob");
        assert!(h.engine.members.get("b").expect("b").avatar_hash.is_empty());
        h.engine.apply_leave("a");
        assert_eq!(h.engine.avatar_for(&hash), None, "dropped with the member");
        assert_eq!(served.as_ref(), png.as_slice(), "in-flight response stays valid");
    }

    #[test]
    fn a_picture_that_is_not_an_image_is_dropped() {
        let mut h = Harness::new();
        let junk: Vec<u8> = (0..64u8).collect();
        h.engine.apply_join("x", "x", &b64(&junk));
        assert!(h.engine.members.get("x").expect("x").avatar_hash.is_empty());
        assert_eq!(
            avatar_image_type(&[0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x57, 0x45, 0x42, 0x50]),
            Some(("image", "webp"))
        );
        // GIF magic, and a short buffer is not mistaken for any image.
        assert_eq!(
            avatar_image_type(&[0x47, 0x49, 0x46, 0x38, 0x39, 0x61]),
            Some(("image", "gif"))
        );
        assert_eq!(avatar_image_type(&[0x52, 0x49, 0x46, 0x46]), None);
        assert_eq!(avatar_image_type(&[]), None);
        assert_eq!(decode_picture("not base64!", 1024), None);
        assert_eq!(decode_picture("", 1024), None);
    }

    #[test]
    fn rename_feeds_rename_and_picture_only_feeds_avatar() {
        let mut h = Harness::new();
        let png = png_fixture();
        let other = jpeg_fixture();
        h.engine.apply_join("a", "alice", &b64(&png));
        h.engine.feed.drain();
        h.engine.apply_profile("a", Some("bob"), None);
        let feed = h.engine.feed.drain().into_iter().next().expect("rename");
        assert_eq!(feed.action, "rename");
        assert_eq!(feed.actor, "bob");
        assert_eq!(feed.target.as_deref(), Some("alice"));
        h.engine.apply_profile("a", None, Some(&b64(&other)));
        let feed = h.engine.feed.drain().into_iter().next().expect("avatar");
        assert_eq!(feed.action, "avatar");
        assert_eq!(feed.actor, "bob");
        assert_eq!(
            h.engine.members.get("a").expect("a").avatar_hash,
            avatar_hash_of(&other)
        );
        h.engine.apply_profile("a", Some("carol"), Some(""));
        let feed = h.engine.feed.drain().into_iter().next().expect("rename");
        assert_eq!(feed.action, "rename");
        {
            let a = h.engine.members.get("a").expect("a");
            assert!(a.avatar_hash.is_empty());
            assert!(a.avatar_bytes.is_none());
        }
        h.engine.apply_profile("a", Some("carol"), Some(""));
        assert!(h.engine.feed.drain().is_empty(), "nothing changed");
        h.engine.apply_profile("a", None, Some("not base64!"));
        assert!(h.engine.members.get("a").expect("a").avatar_hash.is_empty());
    }

    #[test]
    fn swapper_sends_art_for_current_media_and_state_carries_hashes_only() {
        let mut h = Harness::new();
        let jpeg = jpeg_fixture();
        let png = png_fixture();
        let jpeg_b64 = b64(&jpeg);
        let png_b64 = b64(&png);
        let media = media_url("Show - 01.mkv", 1, 0.0, "http://x/a.mkv");
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_swap("a", media);
        let state = h.engine.broadcast();
        assert!(
            state.media.as_ref().and_then(|m| m.get("art")).is_none(),
            "art omitted when empty"
        );
        assert_eq!(
            state
                .media
                .as_ref()
                .and_then(|m| m.get("swapBy"))
                .and_then(Value::as_str),
            Some("m1")
        );
        let media_id = h.engine.media_id;
        assert!(
            h.engine
                .apply_art("a", media_id, Some(&jpeg_b64), Some(&png_b64))
        );
        let state = h.engine.broadcast();
        let art = state
            .media
            .as_ref()
            .and_then(|m| m.get("art"))
            .expect("art");
        let poster_hash = avatar_hash_of(&jpeg);
        let banner_hash = avatar_hash_of(&png);
        assert_eq!(art["poster"], poster_hash);
        assert_eq!(art["banner"], banner_hash);
        assert_eq!(h.engine.art_for(&poster_hash), Some(jpeg.as_slice()));
        assert_eq!(h.engine.art_for("0123456789abcdef"), None);
        let text = serde_json::to_string(&state.to_json()).expect("state json");
        assert!(!text.contains(&jpeg_b64));
        // A later art replaces it; a field left out is none.
        assert!(h.engine.apply_art("a", media_id, Some(&png_b64), None));
        let state = h.engine.broadcast();
        let art = state
            .media
            .as_ref()
            .and_then(|m| m.get("art"))
            .expect("art");
        assert_eq!(art["poster"], avatar_hash_of(&png));
        assert!(art.get("banner").is_none());
    }

    #[test]
    fn art_rejects_other_members_and_stale_media_id_but_host_may_send() {
        let mut h = Harness::new();
        let jpeg = jpeg_fixture();
        let jpeg_b64 = b64(&jpeg);
        let media = media_url("Show - 01.mkv", 1, 0.0, "http://x/a.mkv");
        h.join("a", "alice");
        h.join("b", "bob");
        h.join("h", "host");
        h.engine.members.get_mut("h").expect("h").host = true;
        let media_id = h.engine.media_id;
        assert!(
            !h.engine.apply_art("a", media_id, Some(&jpeg_b64), None),
            "no media yet"
        );
        h.engine.apply_swap("a", media);
        let media_id = h.engine.media_id;
        assert!(!h.engine.apply_art("b", media_id, Some(&jpeg_b64), None));
        assert!(!h.engine.apply_art("a", media_id - 1, Some(&jpeg_b64), None));
        let state = h.engine.broadcast();
        assert!(state.media.as_ref().and_then(|m| m.get("art")).is_none());
        assert!(h.engine.apply_art("h", media_id, Some(&jpeg_b64), None));
        let state = h.engine.broadcast();
        let art = state
            .media
            .as_ref()
            .and_then(|m| m.get("art"))
            .expect("art");
        assert_eq!(art["poster"], avatar_hash_of(&jpeg));
    }

    #[test]
    fn bad_art_bytes_and_oversize_fields_are_dropped_and_any_swap_clears() {
        let mut h = Harness::new();
        let media = media_url("Show - 01.mkv", 1, 0.0, "http://x/a.mkv");
        h.join("a", "alice");
        h.engine.apply_swap("a", media.clone());
        let mut big_bytes = vec![0xFF, 0xD8, 0xFF];
        big_bytes.extend(std::iter::repeat_n(1u8, RelayConstants::MAX_POSTER_BYTES));
        let big = b64(&big_bytes);
        let junk = b64(&(0..64u8).collect::<Vec<u8>>());
        let media_id = h.engine.media_id;
        h.engine.apply_art("a", media_id, Some(&big), Some(&junk));
        let state = h.engine.broadcast();
        assert!(state.media.as_ref().and_then(|m| m.get("art")).is_none());
        h.engine
            .apply_art("a", media_id, Some("not base64!"), Some(&big));
        let state = h.engine.broadcast();
        let art = state
            .media
            .as_ref()
            .and_then(|m| m.get("art"))
            .expect("art");
        assert_eq!(art["banner"], avatar_hash_of(&big_bytes));
        assert!(art.get("poster").is_none());
        assert_eq!(
            h.engine.art_for(&avatar_hash_of(&big_bytes)),
            Some(big_bytes.as_slice())
        );
        h.join("b", "bob");
        h.engine.apply_swap("b", media);
        let state = h.engine.broadcast();
        assert!(state.media.as_ref().and_then(|m| m.get("art")).is_none());
        assert_eq!(h.engine.art_for(&avatar_hash_of(&big_bytes)), None);
    }

    #[test]
    fn queue_advance_countdown_requests_play_at_the_deadline_and_does_not_restart_for_the_same_item()
     {
        let mut h = Harness::new();
        h.engine.media = Some(media("ep", 1, 10.0));
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        assert!(h.engine.apply_queue_add("a", queue_link("next")).is_none());
        let id = h.engine.queue.items()[0].id.clone();
        assert!(h.engine.advance.is_none(), "no countdown while playing");
        h.advance(11);
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Finished);
        h.engine.tick();
        let advance = h.engine.advance.clone().expect("countdown started");
        assert_eq!(advance.id, id);
        assert_eq!(advance.at, h.t());
        assert_eq!(advance.secs, RelayConstants::ADVANCE_SECS as i64);
        assert_eq!(h.engine.queue.play, None);
        h.advance(9);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert!(h.engine.advance.is_some(), "before the deadline");
        assert_eq!(h.engine.queue.play, None);
        h.advance(1);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert!(h.engine.advance.is_none(), "countdown spent on the ask");
        assert_eq!(h.engine.queue.play.as_deref(), Some(id.as_str()));
        // A play request nobody acts on times out; the same item is not asked
        // for again for this media.
        h.advance(30);
        h.engine.touch("a");
        h.engine.tick();
        assert_eq!(h.engine.queue.play, None);
        assert!(h.engine.advance.is_none());
    }

    #[test]
    fn queue_advance_holds_while_item_source_is_gone_until_it_is_back() {
        let mut h = Harness::new();
        h.engine.media = Some(media("ep", 1, 10.0));
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        assert!(h.engine.apply_queue_add("a", queue_link("next")).is_none());
        let id = h.engine.queue.items()[0].id.clone();
        h.advance(11);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert!(h.engine.advance.is_some());
        let wanted = id.clone();
        h.engine.item_source_gone = Some(Box::new(move |queue_id| queue_id == wanted));
        h.advance(10);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert!(h.engine.advance.is_some(), "held for the missing source");
        assert_eq!(h.engine.queue.play, None);
        h.engine.item_source_gone = None;
        h.engine.tick();
        assert!(h.engine.advance.is_none());
        assert_eq!(h.engine.queue.play.as_deref(), Some(id.as_str()));
    }

    #[test]
    fn cancel_advance_stops_the_countdown_for_this_media_only() {
        let mut h = Harness::new();
        h.engine.media = Some(media("ep", 1, 10.0));
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        assert!(h.engine.apply_queue_add("a", queue_link("next")).is_none());
        h.advance(11);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert!(h.engine.advance.is_some());
        assert!(h.engine.apply_queue_cancel("a"));
        assert!(h.engine.advance.is_none());
        let cancel_line = h.engine.feed.drain().pop().expect("shape");
        assert_eq!(cancel_line.action, "advance-cancel");
        h.advance(10);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert!(
            h.engine.advance.is_none(),
            "no countdown again for this media"
        );
        assert_eq!(h.engine.queue.play, None);
        // A swap moves to a new media, where a countdown starts again.
        let next = media("next", 1, 10.0);
        assert!(h.engine.apply_swap("a", next));
        h.engine.feed.drain();
        if !h.engine.members.get("a").expect("a").ready {
            h.engine.apply_ready("a", true);
        }
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.advance(11);
        h.buffer("a", 6.0);
        h.engine.tick();
        assert!(h.engine.advance.is_some(), "new media counts down again");
    }

    #[test]
    fn a_play_request_nobody_can_serve_is_skipped_with_a_queue_skip_line() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        let item = QueueItem::new(media("ep", 0, 0.0), QueueHow::Through, "ep");
        assert!(h.engine.apply_queue_add("b", item).is_none());
        let id = h.engine.queue.items()[0].id.clone();
        assert_eq!(h.engine.queue.play.as_deref(), Some(id.as_str()));
        h.engine.apply_leave_with("b", "bye");
        h.engine.feed.drain();
        h.engine.tick();
        assert!(h.engine.queue.is_empty());
        assert_eq!(h.engine.queue.play, None);
        let skip = h
            .engine
            .feed
            .drain()
            .into_iter()
            .find(|line| line.action == "queue-skip")
            .expect("queue-skip");
        assert_eq!(skip.actor, "server");
        assert_eq!(skip.actor_id, "server");
        assert_eq!(skip.target.as_deref(), Some("ep"));
        assert_eq!(skip.reason, "bob left");
    }

    #[test]
    fn broadcast_carries_relay_flags_and_source_gone_hold_reason() {
        let mut h = Harness::new();
        let ep = media("Ep01.mkv", 9, 600.0);
        h.engine.media = Some(ep.clone());
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.engine.apply_swap("a", ep);
        let state = h.engine.broadcast();
        assert!(!state.relay);
        assert!(!state.relay_next);
        assert_eq!(
            state.hold.expect("hold").reason,
            HoldReason::Buffer,
            "short buffer with the source present"
        );
        let options = BroadcastOptions {
            relay: true,
            relay_next: true,
            warm: None,
            source_gone: true,
        };
        let state = h.engine.broadcast_with(&options);
        assert!(state.relay);
        assert!(state.relay_next);
        assert_eq!(state.hold.expect("hold").reason, HoldReason::Source);
    }

    #[test]
    fn broadcast_json_borrows_queue_and_matches_owned_snapshot() {
        let mut h = Harness::new();
        h.engine.media = Some(media("ep", 1, 10.0));
        h.join("a", "alice");
        let mut options = BroadcastOptions::default();
        let empty = h.engine.broadcast_json(&options);
        assert_eq!(empty, h.engine.broadcast_with(&options).to_json());
        assert!(empty.get("queue").is_none());
        for title in ["first", "second", "third"] {
            assert!(h.engine.apply_queue_add("a", queue_link(title)).is_none());
        }
        assert!(h.engine.broadcast_items(&options).all(|item| matches!(item, Cow::Borrowed(_))));
        options.warm = Some(WarmRelay {
            id: h.engine.queue.first().unwrap().id.clone(),
            relay: MediaRelay { source: "m1".into(), live: true, ..MediaRelay::default() },
        });
        let owned: Vec<_> = h.engine.broadcast_items(&options)
            .map(|item| matches!(item, Cow::Owned(_))).collect();
        assert_eq!(owned, [true, false, false]);
        let wire = h.engine.broadcast_json(&options);
        assert_eq!(wire, h.engine.broadcast_with(&options).to_json());
        assert_eq!(
            serde_json::from_str::<Value>(&h.engine.broadcast_text(&options)).unwrap(),
            wire
        );
        assert_eq!(wire["queue"][0]["media"]["relay"]["live"], true);
        assert_eq!(wire["queue"][2]["title"], "third");
        assert!(h.engine.queue.first().unwrap().media.relay.is_none());
    }

    #[test]
    fn warm_relay_rides_on_its_queued_item_and_queue_thumbnails_resolve() {
        let mut h = Harness::new();
        h.engine.media = Some(media("ep", 1, 10.0));
        h.join("a", "alice");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        assert!(h.engine.apply_queue_add("a", queue_link("next")).is_none());
        let id = h.engine.queue.items()[0].id.clone();
        let warm_relay = MediaRelay {
            source: "m1".to_string(),
            live: true,
            ..MediaRelay::default()
        };
        let options = BroadcastOptions {
            relay: false,
            relay_next: true,
            warm: Some(WarmRelay {
                id: id.clone(),
                relay: warm_relay.clone(),
            }),
            source_gone: false,
        };
        let state = h.engine.broadcast_with(&options);
        assert_eq!(state.queue.len(), 1);
        let relay = state.queue[0].media.relay.as_ref().expect("warm relay");
        assert_eq!(relay.source, "m1");
        assert!(relay.live);
        let json = state.to_json();
        assert_eq!(
            json["queue"][0]["media"]["relay"]["live"].as_bool(),
            Some(true)
        );
        // A different warm id leaves the item's own media untouched.
        let other = BroadcastOptions {
            warm: Some(WarmRelay {
                id: "q99".to_string(),
                relay: warm_relay,
            }),
            ..BroadcastOptions::default()
        };
        let state = h.engine.broadcast_with(&other);
        assert!(state.queue[0].media.relay.is_none());
    }

    #[test]
    fn jf_access_is_stored_unmodifiable_and_rides_in_member_views() {
        let mut h = Harness::new();
        h.join("a", "alice");
        let event_id = h.engine.event_id;
        let jf = BTreeMap::from([("S".to_string(), true), ("T".to_string(), false)]);
        h.engine
            .apply_report_with("a", 0.0, 4.0, event_id, 0.0, 0, Some(&jf), "");
        assert_eq!(h.engine.members.get("a").expect("a").jf, jf);
        let state = h.engine.broadcast();
        assert_eq!(state.members[0].jf, jf);
        let json = state.members[0].to_json();
        assert_eq!(json["jf"]["S"].as_bool(), Some(true));
        assert_eq!(json["jf"]["T"].as_bool(), Some(false));
        // A report without jf leaves the last reported map in place.
        h.engine.apply_report("a", 0.0, 4.0, event_id);
        assert_eq!(h.engine.members.get("a").expect("a").jf, jf);
        // A report with an empty map replaces it with an empty map.
        let empty = BTreeMap::new();
        h.engine
            .apply_report_with("a", 0.0, 4.0, event_id, 0.0, 0, Some(&empty), "");
        assert!(h.engine.members.get("a").expect("a").jf.is_empty());
        assert!(
            h.engine.broadcast().members[0]
                .to_json()
                .get("jf")
                .is_none()
        );
    }

    #[test]
    fn intent_schemas_round_trip() {
        let ready = ReadyIntent::with_source(true, "auto");
        let back = ReadyIntent::from_json(&ready.to_json()).expect("ready intent");
        assert_eq!(back.source, "auto");
        let seek = SeekIntent::new(42.5, 0);
        let back = SeekIntent::from_json(&seek.to_json()).expect("seek intent");
        assert_eq!(back.position, 42.5);
        let chat = ChatMessage::new("hi");
        let back = ChatMessage::from_json(&chat.to_json()).expect("chat");
        assert_eq!(back.text, "hi");
        let report = ReportMessage::new(1.0, 2.0, 3);
        let back = ReportMessage::from_json(&report.to_json()).expect("report");
        assert_eq!(back.event_id, 3);
    }

    #[test]
    fn art_message_round_trip() {
        let jpeg = jpeg_fixture();
        let poster = b64(&jpeg);
        let mut message = ArtMessage::new(3);
        message.poster = Some(poster.clone());
        let back = ArtMessage::from_json(&message.to_json()).expect("art message");
        assert_eq!(back.media_id, 3);
        assert_eq!(back.poster.as_deref(), Some(poster.as_str()));
        assert_eq!(back.banner, None);
        assert_eq!(
            ArtMessage::new(1).to_json(),
            json!({"t": "art", "mediaId": 1})
        );
    }

    #[test]
    fn clearing_an_error_while_playing_waits_for_ready_or_buffer() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.join("c", "cara");
        h.engine.apply_ready("c", true);
        h.engine.apply_ready("b", true);
        h.buffer("a", 6.0);
        h.buffer("b", 6.0);
        h.buffer("c", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
        h.fail("b", "boom", None);
        assert_eq!(h.engine.transport, Transport::Playing);
        let event_id = h.engine.event_id;
        let position = h.engine.position_at();
        h.engine
            .apply_report_with("b", position, 0.0, event_id, 0.0, 0, None, "");
        {
            let b = h.engine.members.get("b").expect("b");
            assert!(b.error.is_empty());
            assert!(b.in_set, "ready and playing: back in the set at once");
        }
        assert_eq!(
            h.engine.transport,
            Transport::Held,
            "but with no buffer the gate holds for it"
        );
        h.buffer("b", 6.0);
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn an_unready_member_clearing_its_error_stays_out_until_ready() {
        let mut h = Harness::new();
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.buffer("a", 6.0);
        h.buffer("b", 6.0);
        assert_eq!(h.engine.transport, Transport::Held);
        h.fail("b", "boom", None);
        assert_eq!(h.engine.transport, Transport::Playing, "alice plays alone");
        let event_id = h.engine.event_id;
        let position = h.engine.position_at();
        h.engine
            .apply_report_with("b", position, 6.0, event_id, 0.0, 0, None, "");
        {
            let b = h.engine.members.get("b").expect("b");
            assert!(b.error.is_empty());
            assert!(!b.in_set, "unready while playing: waits for its own ready");
        }
        assert_eq!(h.engine.transport, Transport::Playing);
        h.engine.apply_ready("b", true);
        assert!(h.engine.members.get("b").expect("b").in_set);
        assert_eq!(h.engine.transport, Transport::Playing);
    }

    #[test]
    fn apply_join_with_metadata_and_takeover_live_member_and_by_client() {
        let mut h = Harness::new();
        h.join("a", "alice");
        let caps = ClientCaps {
            source: true,
            resolve: true,
            jellyfin: false,
        };
        let id = h.engine.apply_join_with(
            "b",
            "bob",
            "",
            JoinOptions {
                client: "client-1234567890".to_string(),
                seq: 5,
                app: "1.0".to_string(),
                platform: "linux".to_string(),
                caps,
            },
        );
        assert_eq!(id, "m2");
        assert_eq!(h.engine.members.get("b").expect("b").caps, caps);
        assert_eq!(
            h.engine
                .by_client("client-1234567890")
                .map(|member| member.id.as_str()),
            Some("m2")
        );
        assert!(h.engine.by_client("").is_none());
        assert!(!h.engine.apply_takeover("missing", 1));
        h.advance(5);
        assert!(!h.engine.apply_takeover_with("b", 6, "2.0", "mac", caps));
        {
            let b = h.engine.members.get("b").expect("b");
            assert_eq!(b.seq, 6);
            assert_eq!(b.app, "2.0");
            assert_eq!(b.platform, "mac");
            assert_eq!(b.last_seen, h.t());
            assert_eq!(b.caps, caps);
            let view = h.engine.broadcast().members[1].clone();
            assert_eq!(view.caps, caps);
            assert_eq!(
                view.to_json()["caps"],
                json!({"source": true, "resolve": true})
            );
        }
        h.join("c", "cara");
        h.advance(16);
        h.engine.touch("c");
        assert_eq!(
            h.engine.sweep_silent(),
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn force_skips_away_members_and_force_hold_is_attributed() {
        let mut h = Harness::new();
        h.join("a", "alice");
        let bob = h.join("b", "bob");
        h.engine.apply_ready("a", true);
        h.engine.apply_presence("a", &bob, Presence::Away);
        h.engine.feed.drain();
        h.engine.apply_force("a", "all", false);
        assert!(!h.engine.members.get("a").expect("a").ready);
        assert!(
            !h.engine.members.get("b").expect("b").ready,
            "away members are left alone"
        );
        let lines = h.engine.feed.drain();
        assert!(
            lines
                .iter()
                .any(|line| line.action == "force-hold" && line.actor == "alice")
        );
        h.engine.feed.drain();
        h.engine.apply_force("a", "m2", true);
        assert!(h.engine.feed.drain().is_empty());
        assert!(!h.engine.members.get("b").expect("b").ready);
    }

    #[test]
    fn feed_after_leaves_pending_lines_out_and_last_seq_tracks_lines() {
        let mut h = Harness::new();
        assert_eq!(h.engine.feed.last_seq(), 0);
        h.join("a", "alice");
        assert_eq!(h.engine.feed.last_seq(), 1);
        assert!(
            h.engine.feed.after(0).is_empty(),
            "pending lines are left out of the replay"
        );
        let drained = h.engine.feed.drain();
        assert_eq!(drained.len(), 1);
        let replay = h.engine.feed.after(0);
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].action, "join");
        assert!(replay[0].replayed);
        assert!(h.engine.feed.drain().is_empty());
    }

    #[test]
    fn absent_members_and_unknown_targets_are_no_ops() {
        let mut h = Harness::new();
        assert!(!h.engine.apply_takeover("x", 1));
        assert!(h.engine.apply_presence("x", "", Presence::Away).is_none());
        assert!(h.engine.apply_presence("x", "m1", Presence::Away).is_none());
        assert!(h.engine.apply_leave("x").is_none());
        h.engine.apply_ready("x", true);
        h.engine.apply_force("x", "m1", true);
        h.engine.apply_seek("x", 5.0);
        h.engine.apply_report("x", 0.0, 4.0, 0);
        h.engine.apply_profile("x", Some("n"), Some(""));
        assert!(!h.engine.apply_art("x", 1, None, None));
        h.engine.apply_gone("x");
        h.engine.touch("x");
        assert!(h.engine.feed.drain().is_empty());
        h.join("a", "alice");
        assert!(
            h.engine
                .apply_presence("a", "m99", Presence::Away)
                .is_none()
        );
        assert!(
            h.engine
                .apply_presence("a", "m99", Presence::Watching)
                .is_none()
        );
    }

    #[test]
    fn on_gone_fires_once_for_the_gone_transition() {
        let mut h = Harness::new();
        let gone = Arc::new(Mutex::new(Vec::<String>::new()));
        let gone_cb = Arc::clone(&gone);
        h.engine.on_gone = Some(Box::new(move |member| {
            gone_cb.lock().expect("gone lock").push(member.id.clone());
        }));
        h.join("a", "alice");
        h.join("b", "bob");
        h.engine.apply_gone("b");
        assert_eq!(*gone.lock().expect("gone lock"), vec!["m2".to_string()]);
        // Already gone: no second callback.
        h.engine.apply_gone("b");
        assert_eq!(*gone.lock().expect("gone lock"), vec!["m2".to_string()]);
        // Leaving a gone member is the on_left path, not on_gone.
        h.engine.apply_leave_with("b", "grace");
        assert_eq!(*gone.lock().expect("gone lock"), vec!["m2".to_string()]);
    }

    #[test]
    fn art_for_falls_back_to_queued_item_thumbnails() {
        let mut h = Harness::new();
        let png = png_fixture();
        h.join("a", "alice");
        assert!(
            h.engine
                .apply_queue_add_at(
                    "a",
                    queue_link("thumb item"),
                    false,
                    None,
                    Some(png.clone())
                )
                .is_none()
        );
        let thumb_hash = h.engine.queue.items()[0].thumb.clone();
        assert!(!thumb_hash.is_empty());
        assert_eq!(h.engine.art_for(&thumb_hash), Some(png.as_slice()));
        // Media art still takes precedence; queue thumbs survive swaps.
        let media = media_url("Show - 01.mkv", 1, 0.0, "http://x/a.mkv");
        h.engine.apply_swap("a", media);
        assert_eq!(h.engine.art_for(&thumb_hash), Some(png.as_slice()));
    }
}
