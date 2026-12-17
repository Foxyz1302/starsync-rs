//! Client-facing wire types (proto 17): `ClientMsg` (client to server)
//! and `ServerMsg` (server to client), internally tagged by `t`, plus
//! the shared `Media`/`Member`/`User`/`Caps`/`Health` shapes.
//!
//! Field-omission rules mirror the Dart `toJson` methods: a field the
//! Dart side would not emit is `skip_serializing_if` here, and a field
//! it defaults on parse is `#[serde(default)]` here. Open-ended maps
//! (`jf`, the `ref`/`art` media blobs) stay `serde_json::Value` for
//! now; `jellyfin`/`relay` and queue items ([`QueueItem`]) are
//! strong-typed with Dart's lenient parse rules.

use std::collections::BTreeMap;

use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map as JsonMap, Value};

use crate::constants::{
    MAX_CLIENT_ID_LENGTH, MAX_NAME_LENGTH, MAX_QUEUE_TEXT_LENGTH, MIN_CLIENT_ID_LENGTH, PROTO_MAX,
    PROTO_MIN,
};
use crate::whats_next::QueueHow;
use crate::presence::{Presence, PresenceReason};

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

fn caps_is_empty(caps: &Caps) -> bool {
    caps.is_empty()
}

fn presence_reason_is_none_or_manual(value: &Option<PresenceReason>) -> bool {
    matches!(value, None | Some(PresenceReason::Manual))
}

fn option_str_is_none_or_empty(value: &Option<String>) -> bool {
    value.as_deref().map_or(true, |text| text.is_empty())
}

fn default_transport() -> String {
    "held".to_string()
}

fn default_wish() -> String {
    "pause".to_string()
}

fn default_presence_wire() -> String {
    "in".to_string()
}

fn default_empty_object() -> Value {
    Value::Object(JsonMap::new())
}

fn deserialize_restore_transport<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::String(text) if text == "playing" || text == "finished" => text,
        _ => "held".to_string(),
    })
}

/// A short plain string field read as Dart `_short` does it is *not*
/// applied by serde here; see [`clean_member_name`] for the name rule.
pub fn clean_member_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "?".to_string();
    }
    trimmed.chars().take(MAX_NAME_LENGTH as usize).collect()
}

/// `#rrggbb` in lower case; `""` for anything else (Dart
/// `cleanMemberColor`). The wire structs keep the raw string; callers
/// that need the cleaned form use this.
pub fn clean_member_color(color: &str) -> String {
    let valid = color.len() == 7
        && color.starts_with('#')
        && color[1..].bytes().all(|byte| byte.is_ascii_hexdigit());
    if valid {
        color.to_lowercase()
    } else {
        String::new()
    }
}

/// `hello.client`: 16 to 64 characters of `[A-Za-z0-9_-]`.
pub fn valid_client_id(id: &str) -> bool {
    id.len() >= MIN_CLIENT_ID_LENGTH as usize
        && id.len() <= MAX_CLIENT_ID_LENGTH as usize
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// The highest wire version both sides speak; `None` when the ranges
/// (`client_min..=client_max` against `server_min..=server_max`) do not
/// meet. Dart `pickProto`, with the server range as explicit arguments.
pub fn pick_proto(
    client_min: i64,
    client_max: i64,
    server_min: i64,
    server_max: i64,
) -> Option<i64> {
    let hi = client_max.min(server_max);
    let lo = client_min.max(server_min);
    if hi >= lo { Some(hi) } else { None }
}

/// Who a member is in `hello.user` / `members[]` (Dart `HelloUser`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct User {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// What an app can do (`hello.caps`, `members[].caps`): serve a relay,
/// resolve links, play Jellyfin with its own account. Wire: an object
/// of `true` flags; unknown entries are ignored on parse (no `extra`
/// here — Dart drops them on the way through).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Caps {
    #[serde(default, skip_serializing_if = "is_false")]
    pub source: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resolve: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub jellyfin: bool,
}

impl Caps {
    pub fn is_empty(&self) -> bool {
        !self.source && !self.resolve && !self.jellyfin
    }
}

/// The first frame of a `/sync` socket (Dart `HelloMessage`).
///
/// `media` is ignored by receivers but still sent as `{}`: a proto 15
/// server requires the key to answer with its own proto mismatch.
/// `seq` is omitted when 0, `hostKey`/`client`/`app`/`platform` when
/// empty/absent, `caps` when empty, exactly as Dart emits them.
/// `Debug` redacts `secret`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloMessage {
    #[serde(rename = "protoMin", default = "default_proto_min")]
    pub proto_min: i64,
    #[serde(default = "default_proto")]
    pub proto: i64,
    #[serde(default)]
    pub secret: String,
    pub user: User,
    #[serde(default = "default_empty_object")]
    pub media: Value,
    #[serde(rename = "hostKey", default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub seq: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub app: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub platform: String,
    #[serde(default, skip_serializing_if = "caps_is_empty")]
    pub caps: Caps,
    #[serde(rename = "feedAfter", default, skip_serializing_if = "Option::is_none")]
    pub feed_after: Option<i64>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

fn default_proto() -> i64 {
    PROTO_MAX
}

fn default_proto_min() -> i64 {
    PROTO_MIN
}

impl Default for HelloMessage {
    fn default() -> Self {
        Self {
            proto_min: PROTO_MIN,
            proto: PROTO_MAX,
            secret: String::new(),
            user: User::default(),
            media: default_empty_object(),
            host_key: None,
            client: None,
            seq: 0,
            app: String::new(),
            platform: String::new(),
            caps: Caps::default(),
            feed_after: None,
            extra: BTreeMap::new(),
        }
    }
}

impl std::fmt::Debug for HelloMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut builder = f.debug_struct("HelloMessage");
        builder
            .field("proto_min", &self.proto_min)
            .field("proto", &self.proto)
            .field(
                "secret",
                &if self.secret.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field("user", &self.user)
            .field("media", &self.media)
            .field("host_key", &self.host_key)
            .field("client", &self.client)
            .field("seq", &self.seq)
            .field("app", &self.app)
            .field("platform", &self.platform)
            .field("caps", &self.caps)
            .field("feed_after", &self.feed_after)
            .field("extra", &self.extra)
            .finish()
    }
}

impl HelloMessage {
    /// The client's version range read leniently from a raw hello,
    /// before full parsing: `(min, max)`, or `None` when it names none.
    /// A `protoMin` above `proto` (or non-finite/absent) falls back to
    /// `proto` as the minimum, as in Dart.
    pub fn proto_range_of(json: &JsonMap<String, Value>) -> Option<(i64, i64)> {
        let proto = json
            .get("proto")?
            .as_f64()
            .filter(|value| value.is_finite())?;
        let max = proto as i64;
        let min = match json.get("protoMin").and_then(Value::as_f64) {
            Some(value) if value.is_finite() && (value as i64) <= max => value as i64,
            _ => max,
        };
        Some((min, max))
    }
}

/// A Jellyfin item the session plays, by reference: each viewer resolves
/// it with its own account (or through the server's relay). Never carries
/// a URL or a token (Dart `JellyfinRef`, protocol.dart:59-105). `title`
/// is always sent (may be empty); the optional fields are omitted when
/// absent, exactly as Dart's `toJson`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct JellyfinRef {
    #[serde(rename = "serverId", default)]
    pub server_id: String,
    #[serde(rename = "itemId", default)]
    pub item_id: String,
    #[serde(rename = "mediaSourceId", default, skip_serializing_if = "Option::is_none")]
    pub media_source_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(rename = "runtimeSecs", default, skip_serializing_if = "Option::is_none")]
    pub runtime_secs: Option<f64>,
}

fn ref_str_field(json: &JsonMap<String, Value>, key: &str) -> Result<String, String> {
    match json.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn ref_opt_str_field(json: &JsonMap<String, Value>, key: &str) -> Result<Option<String>, String> {
    match json.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

impl JellyfinRef {
    /// Dart `JellyfinRef.fromJson` (protocol.dart:86): absent/null reads
    /// empty/none; a non-string field or a non-finite `runtimeSecs`
    /// (`finiteDouble`, protocol.dart:8-14) is an error, as Dart throws.
    pub fn from_map(json: &JsonMap<String, Value>) -> Result<Self, String> {
        let runtime_secs = match json.get("runtimeSecs") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => {
                let value = n.as_f64().filter(|v| v.is_finite());
                match value {
                    Some(value) => Some(value),
                    None => return Err("runtimeSecs must be finite".to_owned()),
                }
            }
            Some(_) => return Err("runtimeSecs must be finite".to_owned()),
        };
        Ok(JellyfinRef {
            server_id: ref_str_field(json, "serverId")?,
            item_id: ref_str_field(json, "itemId")?,
            media_source_id: ref_opt_str_field(json, "mediaSourceId")?,
            title: ref_str_field(json, "title")?,
            subtitle: ref_opt_str_field(json, "subtitle")?,
            runtime_secs,
        })
    }

    /// The viewer-side ref validity (Dart `refOfStateMedia`,
    /// session_media.dart:53-60): parses and names a server and an item.
    /// `state.media`'s jellyfin blob drops to `None` otherwise.
    pub fn viewer_valid(json: &JsonMap<String, Value>) -> Option<Self> {
        Self::from_map(json)
            .ok()
            .filter(|r| !r.server_id.is_empty() && !r.item_id.is_empty())
    }
}

impl<'de> Deserialize<'de> for JellyfinRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        match &value {
            Value::Object(map) => JellyfinRef::from_map(map).map_err(serde::de::Error::custom),
            _ => Err(serde::de::Error::custom("jellyfin ref must be an object")),
        }
    }
}

/// `media.jellyfin` as viewers read it: a non-object, an unparseable
/// ref, or one without server/item ids (Dart `refOfStateMedia`,
/// session_media.dart:53-60) is `None`, never a failed frame.
fn deserialize_jellyfin_ref<'de, D>(deserializer: D) -> Result<Option<JellyfinRef>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(Value::Object(map)) => JellyfinRef::viewer_valid(&map),
        _ => None,
    })
}

/// One track of a relayed media: `kind` is `video` or `audio`
/// ([`MediaRelay::TRACK_KINDS`]), read as bytes unless
/// `as: "pieces"`. Wire: `{"kind":"video"}`,
/// `{"kind":"audio","as":"pieces"}` (Dart `RelayTrackSpec`,
/// protocol.dart:265-285).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RelayTrackSpec {
    pub kind: &'static str,
    pub pieces: bool,
}

impl RelayTrackSpec {
    /// `video`/`audio`, bytes unless pieces.
    pub fn new(kind: &'static str, pieces: bool) -> Self {
        Self { kind, pieces }
    }

    /// Dart `RelayTrackSpec.fromJson` (protocol.dart:274-279): null
    /// when [value] is not a map, the kind is unknown, or `as` is
    /// present and neither `bytes` nor `pieces`.
    pub fn from_value(value: &Value) -> Option<Self> {
        let map = value.as_object()?;
        let kind = match map.get("kind").and_then(Value::as_str) {
            Some("video") => "video",
            Some("audio") => "audio",
            _ => return None,
        };
        let pieces = match map.get("as") {
            None | Some(Value::Null) => false,
            Some(Value::String(text)) if text.as_str() == "bytes" => false,
            Some(Value::String(text)) if text.as_str() == "pieces" => true,
            Some(_) => return None,
        };
        Some(Self { kind, pieces })
    }
}

impl Serialize for RelayTrackSpec {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(if self.pieces { 2 } else { 1 }))?;
        map.serialize_entry("kind", self.kind)?;
        if self.pieces {
            map.serialize_entry("as", "pieces")?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for RelayTrackSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Self::from_value(&value).ok_or_else(|| serde::de::Error::custom("not a relay track"))
    }
}

/// `media.jellyfin` as viewers read it, relayed side: a non-object is
/// `None` (Dart `stateMediaRelay`, delivery.dart:10-13); any object
/// parses leniently ([`MediaRelay::from_map`], Dart
/// `MediaRelay.fromJson`, protocol.dart:371-389).
fn deserialize_media_relay<'de, D>(deserializer: D) -> Result<Option<MediaRelay>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(Value::Object(map)) => Some(MediaRelay::from_map(&map)),
        _ => None,
    })
}

/// Relayed media: the bytes go through the server's buffer (`/r/...`).
/// Either from the `source` member's machine, or with `fetch` the
/// server reads the swap's link itself (Dart `MediaRelay`,
/// protocol.dart:305-389). A swap sends `{}` or `{"fetch":true}`; the
/// server fills in `source` and `live`. Serialization mirrors Dart's
/// `toJson` exactly: `tracks` only when [`MediaRelay::valid_tracks`],
/// `rate`/`need` only when known (> 0), `sourceGoneSince` only with
/// `sourceGone`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaRelay {
    pub source: String,
    pub fetch: bool,
    pub live: bool,
    pub tracks: Vec<RelayTrackSpec>,
    pub rate: i64,
    pub need: i64,
    pub queue_id: String,
    pub source_gone: bool,
    /// ISO-8601 server-clock string, kept raw; only set with
    /// `source_gone` (and only when it parses, as Dart's
    /// `DateTime.tryParse` would drop the rest, protocol.dart:387).
    pub source_gone_since: Option<String>,
}

impl MediaRelay {
    /// Track kinds a viewer knows (protocol.dart:340).
    pub const TRACK_KINDS: [&'static str; 2] = ["video", "audio"];
    /// Most tracks one relayed media carries (protocol.dart:341).
    pub const MAX_TRACKS: usize = 4;

    /// `[tracks]` as sent: several, or one pieces track; else one file
    /// (protocol.dart:344-346).
    pub fn valid_tracks(tracks: &[RelayTrackSpec]) -> bool {
        tracks.len() <= Self::MAX_TRACKS
            && (tracks.len() > 1 || (tracks.len() == 1 && tracks[0].pieces))
    }

    /// The source delivers slower than the media plays (both known):
    /// below 85 % of `need`, so a rate close to it does not flicker
    /// (protocol.dart:337).
    pub fn slow(&self) -> bool {
        self.rate > 0 && self.need > 0 && (self.rate as f64) < (self.need as f64) * 0.85
    }

    /// A bytes-per-second field: a finite, positive number rounded,
    /// else 0 (protocol.dart:391-392).
    fn byte_rate(value: Option<&Value>) -> i64 {
        value
            .and_then(Value::as_f64)
            .filter(|n| *n > 0.0 && n.is_finite())
            .map(|n| n.round() as i64)
            .unwrap_or(0)
    }

    /// Dart `MediaRelay.fromJson` (protocol.dart:371-389): lenient
    /// throughout — unknown kinds, a single byte track or too many
    /// tracks make it one file; non-string `source`/`queueId` read
    /// empty; flags are true only when sent `true`.
    pub fn from_map(json: &JsonMap<String, Value>) -> Self {
        let specs: Vec<Option<RelayTrackSpec>> = match json.get("tracks") {
            Some(Value::Array(list)) => list.iter().map(RelayTrackSpec::from_value).collect(),
            _ => Vec::new(),
        };
        let tracks: Vec<RelayTrackSpec> = if specs.iter().all(Option::is_some) {
            let tracks: Vec<RelayTrackSpec> = specs.into_iter().map(Option::unwrap).collect();
            if Self::valid_tracks(&tracks) {
                tracks
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let source_gone = json.get("sourceGone") == Some(&Value::Bool(true));
        let source_gone_since = if source_gone {
            match json.get("sourceGoneSince").and_then(Value::as_str) {
                Some(text) if crate::time::parse_iso8601_utc_ms(text).is_some() => {
                    Some(text.to_owned())
                }
                _ => None,
            }
        } else {
            None
        };
        MediaRelay {
            source: json
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            fetch: json.get("fetch") == Some(&Value::Bool(true)),
            live: json.get("live") == Some(&Value::Bool(true)),
            tracks,
            rate: Self::byte_rate(json.get("rate")),
            need: Self::byte_rate(json.get("need")),
            queue_id: json
                .get("queueId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            source_gone,
            source_gone_since,
        }
    }
}

impl Serialize for MediaRelay {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut count = 0usize;
        if !self.source.is_empty() {
            count += 1;
        }
        if self.fetch {
            count += 1;
        }
        if self.live {
            count += 1;
        }
        if Self::valid_tracks(&self.tracks) {
            count += 1;
        }
        if self.rate > 0 {
            count += 1;
        }
        if self.need > 0 {
            count += 1;
        }
        if !self.queue_id.is_empty() {
            count += 1;
        }
        if self.source_gone {
            count += 1;
            if self.source_gone_since.is_some() {
                count += 1;
            }
        }
        let mut map = serializer.serialize_map(Some(count))?;
        if !self.source.is_empty() {
            map.serialize_entry("source", &self.source)?;
        }
        if self.fetch {
            map.serialize_entry("fetch", &true)?;
        }
        if self.live {
            map.serialize_entry("live", &true)?;
        }
        if Self::valid_tracks(&self.tracks) {
            map.serialize_entry("tracks", &self.tracks)?;
        }
        if self.rate > 0 {
            map.serialize_entry("rate", &self.rate)?;
        }
        if self.need > 0 {
            map.serialize_entry("need", &self.need)?;
        }
        if !self.queue_id.is_empty() {
            map.serialize_entry("queueId", &self.queue_id)?;
        }
        if self.source_gone {
            map.serialize_entry("sourceGone", &true)?;
            if let Some(since) = &self.source_gone_since {
                map.serialize_entry("sourceGoneSince", since)?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for MediaRelay {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        match &value {
            Value::Object(map) => Ok(Self::from_map(map)),
            _ => Err(serde::de::Error::custom("relay must be an object")),
        }
    }
}

/// What a media is (Dart `HelloMedia`). `jellyfin` drops to `None` when
/// it is not a viewer-valid ref (see [`JellyfinRef::viewer_valid`]) and
/// `relay` when it is not an object; `ref` and `art` stay opaque for
/// now. `live` is omitted when false.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Media {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub duration: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_jellyfin_ref"
    )]
    pub jellyfin: Option<JellyfinRef>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_media_relay"
    )]
    pub relay: Option<MediaRelay>,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub ref_: Option<Value>,
    #[serde(rename = "swapBy", default, skip_serializing_if = "Option::is_none")]
    pub swap_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub live: bool,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// `swap.restore`: what played before the server restarted, offered back
/// by a member that still holds it. An unknown `transport` reads as
/// `held`, as in Dart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwapRestore {
    #[serde(default)]
    pub position: f64,
    #[serde(
        default = "default_transport",
        deserialize_with = "deserialize_restore_transport"
    )]
    pub transport: String,
}

impl Default for SwapRestore {
    fn default() -> Self {
        Self {
            position: 0.0,
            transport: default_transport(),
        }
    }
}

/// Client to server: set-on-yourself/others presence intent (Dart
/// `PresenceIntent`). `state` is the strict enum: an unknown wire
/// state fails parsing, as Dart throws. `reason` is tolerant (unknown
/// reads as `manual` via [`PresenceReason::parse`]) and is omitted
/// when absent or `manual`, as Dart emits it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresenceIntent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub state: Presence,
    #[serde(default, skip_serializing_if = "presence_reason_is_none_or_manual")]
    pub reason: Option<PresenceReason>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resume: bool,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Client to server: continue without `target`, or without everyone
/// the group waits for when `target` is absent.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ContinueIntent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Client to server: nudge `target` (a member id).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct NudgeIntent {
    #[serde(default)]
    pub target: String,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Server to the nudged member: who poked it (Dart `NudgeNotice`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct NudgeNotice {
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub name: String,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Client to server: seek to `position`; `seq` is increasing per
/// client, echoed in `state.seekSeq`, omitted when 0.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SeekIntent {
    #[serde(default)]
    pub position: f64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub seq: i64,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Client to server: put `media` up (Dart `SwapIntent`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwapIntent {
    pub media: Media,
    #[serde(rename = "queueId", default, skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<SwapRestore>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Client to server: one position report per second (Dart
/// `ReportMessage`). `duration`/`media_id`/`jf`/`error`/`edge`/`from`
/// are `Option` here (absent keeps the server's last where Dart keeps
/// 0/empty/null), which preserves "not sent" against "sent as 0".
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReportMessage {
    #[serde(default)]
    pub position: f64,
    #[serde(default)]
    pub buffered: f64,
    #[serde(rename = "eventId", default)]
    pub event_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(rename = "mediaId", default, skip_serializing_if = "Option::is_none")]
    pub media_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jf: Option<BTreeMap<String, bool>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<f64>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Client to server: clock probe (Dart `PingMessage`), `c` on the wire.
/// No `extra` map: a fixed one-field probe, forward fields are ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PingMessage {
    #[serde(rename = "c", default)]
    pub client_ms: i64,
}

/// Server to client: clock probe answer (Dart `PongMessage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PongMessage {
    #[serde(rename = "c", default)]
    pub client_ms: i64,
    #[serde(rename = "s", default)]
    pub server_ms: i64,
}

/// Client to server: chat text (cut to 500 characters by the sender).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ChatMessage {
    #[serde(default)]
    pub text: String,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Server to client: a chat line (Dart reads `text`/`from`/`fromId`
/// ad hoc in its sync client; there is no Dart class).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ChatNotice {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub from: String,
    #[serde(rename = "fromId", default)]
    pub from_id: String,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Client to server: change name, picture and/or colour mid-session.
/// Absent keeps the old value; `""` avatar/colour clears it, so these
/// are `Option` (Dart `ProfileIntent`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ProfileIntent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Client to server: cover art for the current media (base64 pictures).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ArtMessage {
    #[serde(rename = "mediaId", default)]
    pub media_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner: Option<String>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Client to server: one change to Up next (`op` is `add`, `move`,
/// `remove`, `play`, `skip` or `cancel`; `at` is `end`/`next`,
/// `thumb` is a base64 picture). Dart `QueueIntent`; field order
/// follows its `toJson`, and the constructors emit exactly its
/// fields (an `add` always carries `at`, a `move` always `to`, a
/// `why` only when set).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct QueueIntent {
    #[serde(default)]
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<QueueItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

impl QueueIntent {
    /// Dart `QueueIntent.add` (queue.dart:150-151).
    pub fn add(item: QueueItem, next: bool, thumb: &str) -> Self {
        Self {
            op: "add".to_owned(),
            item: Some(item),
            at: Some(if next { "next" } else { "end" }.to_owned()),
            thumb: (!thumb.is_empty()).then(|| thumb.to_owned()),
            ..Self::default()
        }
    }

    /// Dart `QueueIntent.move` (queue.dart:152).
    pub fn move_to(id: &str, to: i64) -> Self {
        Self {
            op: "move".to_owned(),
            id: Some(id.to_owned()),
            to: Some(to),
            ..Self::default()
        }
    }

    /// Dart `QueueIntent.remove` (queue.dart:153); [why] set when
    /// the item is skipped because it cannot play.
    pub fn remove(id: &str, why: &str) -> Self {
        Self {
            op: "remove".to_owned(),
            id: Some(id.to_owned()),
            why: (!why.is_empty()).then(|| why.to_owned()),
            ..Self::default()
        }
    }

    /// Dart `QueueIntent.play` (queue.dart:154).
    pub fn play(id: &str) -> Self {
        Self {
            op: "play".to_owned(),
            id: Some(id.to_owned()),
            ..Self::default()
        }
    }

    /// Dart `QueueIntent.skip` (queue.dart:155).
    pub fn skip() -> Self {
        Self {
            op: "skip".to_owned(),
            ..Self::default()
        }
    }

    /// Dart `QueueIntent.cancel` (queue.dart:156).
    pub fn cancel() -> Self {
        Self {
            op: "cancel".to_owned(),
            ..Self::default()
        }
    }
}

/// Client to server frames (`t` on the wire). `play`/`pause` are unit
/// variants (Dart has the combined `TransportIntent{play}`) and `bye`
/// leaves now. An unknown `t` fails parsing; the caller drops the
/// frame, as the Dart client catches and ignores failed frames.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum ClientMsg {
    #[serde(rename = "captions")]
    Captions(crate::captions::Captions),
    #[serde(rename = "hello")]
    Hello(HelloMessage),
    #[serde(rename = "play")]
    Play,
    #[serde(rename = "pause")]
    Pause,
    #[serde(rename = "presence")]
    Presence(PresenceIntent),
    #[serde(rename = "continue")]
    Continue(ContinueIntent),
    #[serde(rename = "seek")]
    Seek(SeekIntent),
    #[serde(rename = "swap")]
    Swap(SwapIntent),
    #[serde(rename = "report")]
    Report(ReportMessage),
    #[serde(rename = "ping")]
    Ping(PingMessage),
    #[serde(rename = "chat")]
    Chat(ChatMessage),
    #[serde(rename = "bye")]
    Bye,
    #[serde(rename = "nudge")]
    Nudge(NudgeIntent),
    #[serde(rename = "profile")]
    Profile(ProfileIntent),
    #[serde(rename = "art")]
    Art(ArtMessage),
    #[serde(rename = "queue")]
    Queue(QueueIntent),
}

/// Error codes of `err.code` (PROTOCOL.md "Errors"). Terminal ones are
/// followed by a close (see [`crate::constants::CloseCodes`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrCode {
    /// No common wire version: `min`/`max`/`server` say the server's.
    Version,
    /// Wrong `hello.secret`.
    Secret,
    /// Understood but refused (avatar too large, a fetch refused).
    Rejected,
    /// Malformed (bad hello, non-finite number, bad swap/queue item).
    Bad,
    /// Another hello of the same client took the member over.
    Replaced,
    /// This hello is older (`hello.seq`) than the member's.
    Stale,
    /// Not allowed for this member.
    Forbidden,
    /// Over a rate limit (reserved).
    Rate,
    /// A list is full (Up next).
    Full,
}

impl ErrCode {
    pub fn wire(&self) -> &'static str {
        match self {
            ErrCode::Version => "version",
            ErrCode::Secret => "secret",
            ErrCode::Rejected => "rejected",
            ErrCode::Bad => "bad",
            ErrCode::Replaced => "replaced",
            ErrCode::Stale => "stale",
            ErrCode::Forbidden => "forbidden",
            ErrCode::Rate => "rate",
            ErrCode::Full => "full",
        }
    }

    /// `None` for anything else (a proto 15 `err` has no code at all).
    pub fn parse(value: &str) -> Option<ErrCode> {
        match value {
            "version" => Some(ErrCode::Version),
            "secret" => Some(ErrCode::Secret),
            "rejected" => Some(ErrCode::Rejected),
            "bad" => Some(ErrCode::Bad),
            "replaced" => Some(ErrCode::Replaced),
            "stale" => Some(ErrCode::Stale),
            "forbidden" => Some(ErrCode::Forbidden),
            "rate" => Some(ErrCode::Rate),
            "full" => Some(ErrCode::Full),
            _ => None,
        }
    }
}

/// Server to client: `{"t":"err",...}` (Dart `ErrorFrame`). `code` is
/// kept as the raw wire string (a future code must not break parsing);
/// [`ErrorFrame::code_parsed`] maps it to [`ErrCode`], unknown to
/// `None` — Dart parses an unknown code to a null `code`, losing it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ErrorFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default)]
    pub message: String,
    #[serde(rename = "for", default, skip_serializing_if = "Option::is_none")]
    pub for_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

impl ErrorFrame {
    /// The stable refusal of a hello whose versions do not meet ours:
    /// `proto mismatch: got <got>, want 17..17`, readable by old apps.
    pub fn version(got: i64, server: &str) -> ErrorFrame {
        ErrorFrame {
            code: Some(ErrCode::Version.wire().to_string()),
            message: format!("proto mismatch: got {got}, want {PROTO_MIN}..{PROTO_MAX}"),
            for_type: Some("hello".to_string()),
            min: Some(PROTO_MIN),
            max: Some(PROTO_MAX),
            server: Some(server.to_string()),
            extra: BTreeMap::new(),
        }
    }

    pub fn code_parsed(&self) -> Option<ErrCode> {
        self.code.as_deref().and_then(ErrCode::parse)
    }
}

/// One member in `state.members` (Dart `MemberView`).
///
/// `presence` is deliberately the raw wire **string**, not the typed
/// enum: an unknown future standing must not break parsing the whole
/// `state`. Use [`Member::presence_parsed`], which falls back to
/// [`Presence::In`] for anything unknown — exactly Dart's
/// `Presence.parse(...) ?? Presence.watching` in
/// `MemberView.fromJson`. The raw value is preserved on re-serialize
/// (Dart would rewrite an unknown standing to `in`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Member {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(
        rename = "avatarHash",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub avatar_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default)]
    pub buffered: f64,
    #[serde(default = "default_presence_wire")]
    pub presence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub loading: bool,
    #[serde(rename = "goneSince", default, skip_serializing_if = "Option::is_none")]
    pub gone_since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jf: Option<BTreeMap<String, bool>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub host: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub rate: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps: Option<Caps>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for Member {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            avatar_hash: None,
            color: None,
            buffered: 0.0,
            presence: default_presence_wire(),
            since: None,
            loading: false,
            gone_since: None,
            jf: None,
            host: false,
            error: None,
            rate: 0,
            app: None,
            caps: None,
            extra: BTreeMap::new(),
        }
    }
}

impl Member {
    /// The typed standing; unknown wire values read as [`Presence::In`]
    /// (Dart `MemberView.fromJson` fallback). See the type docs.
    pub fn presence_parsed(&self) -> Presence {
        Presence::parse(&self.presence).unwrap_or(Presence::In)
    }

    /// Disconnected and kept for the grace (`goneSince` present).
    pub fn gone(&self) -> bool {
        self.gone_since.is_some()
    }
}

/// `state.hold`: who the group is held for while `held`. Each list is
/// omitted when empty, `source` when false.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct HoldInfo {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub brb: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub video: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub source: bool,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

impl HoldInfo {
    /// Dart `isEmpty` checks only the two lists (not `source`).
    pub fn is_empty(&self) -> bool {
        self.brb.is_empty() && self.video.is_empty()
    }

    /// Everyone waited for, BRB first.
    pub fn members(&self) -> Vec<String> {
        let mut members = self.brb.clone();
        members.extend(self.video.iter().cloned());
        members
    }
}

/// Display text of a queued item (Dart `cleanQueueText`,
/// queue.dart:192-194): whitespace runs collapsed to one space,
/// trimmed, cut at [`MAX_QUEUE_TEXT_LENGTH`] characters. (Dart cuts
/// by UTF-16 units; chars here — the difference needs surrogate
/// pairs at exactly the cut, and the server re-cleans on add.)
pub fn clean_queue_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_was_space = true; // also trims the front
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(ch);
            last_was_space = false;
        }
    }
    let trimmed = out.trim_end();
    trimmed.chars().take(MAX_QUEUE_TEXT_LENGTH as usize).collect()
}

/// Whether [key] is a shape the server accepts for an adder-only
/// queued item (server `cleanQueueAdd`, queue_ops.dart:11:
/// `^[A-Za-z0-9_-]{8,64}$`).
pub fn valid_queue_key(key: &str) -> bool {
    key.len() >= 8
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// One entry of Up next as everyone sees it (Dart `QueueItem`,
/// queue.dart:44-131). Serializes exactly as Dart's `toJson`:
/// `id`/`sub`/`thumb`/`by`/`byName`/`key` only when non-empty,
/// `duration` only when > 0, `auto`+`for` only for the continuation.
/// Parses as Dart's `fromJson`: not a map, a non-map `media`, or an
/// unknown `how` is `None` (the item is dropped from the list);
/// strings default empty, `duration` is 0 unless finite and > 0.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueItem {
    pub id: String,
    pub media: Media,
    pub how: QueueHow,
    pub title: String,
    pub sub: String,
    pub duration: f64,
    pub thumb: String,
    pub by: String,
    pub by_name: String,
    pub key: String,
    pub auto: bool,
    /// The `mediaId` an `auto` item continues; 0 otherwise.
    pub for_media: i64,
}

impl Default for QueueItem {
    fn default() -> Self {
        Self {
            id: String::new(),
            media: Media::default(),
            how: QueueHow::Direct,
            title: String::new(),
            sub: String::new(),
            duration: 0.0,
            thumb: String::new(),
            by: String::new(),
            by_name: String::new(),
            key: String::new(),
            auto: false,
            for_media: 0,
        }
    }
}

impl QueueItem {
    /// Dart `QueueItem.fromJson` (queue.dart:110-130): `None` when
    /// [value] is not an item this side can read.
    pub fn from_value(value: &Value) -> Option<QueueItem> {
        let map = value.as_object()?;
        let media_value = map.get("media")?;
        let media_map = media_value.as_object()?;
        let how = QueueHow::parse(map.get("how")?.as_str()?)?;
        let text = |key: &str| match map.get(key) {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        let duration = match map.get("duration") {
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|d| d.is_finite() && *d > 0.0)
                .unwrap_or(0.0),
            _ => 0.0,
        };
        let auto = map.get("auto") == Some(&Value::Bool(true));
        let for_media = if auto {
            match map.get("for") {
                Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64).unwrap_or(0),
                _ => 0,
            }
        } else {
            0
        };
        // Media parses leniently (jellyfin drops invalid refs); a
        // shape serde rejects outright (a string size, say) makes
        // the item unreadable, as Dart's HelloMedia.fromJson throws.
        let media: Media = serde_json::from_value(Value::Object(media_map.clone())).ok()?;
        Some(QueueItem {
            id: text("id"),
            media,
            how,
            title: text("title"),
            sub: text("sub"),
            duration,
            thumb: text("thumb"),
            by: text("by"),
            by_name: text("byName"),
            key: text("key"),
            auto,
            for_media,
        })
    }
}

impl Serialize for QueueItem {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut count = 3; // media, how, title
        if !self.id.is_empty() {
            count += 1;
        }
        if !self.sub.is_empty() {
            count += 1;
        }
        if self.duration > 0.0 {
            count += 1;
        }
        if !self.thumb.is_empty() {
            count += 1;
        }
        if !self.by.is_empty() {
            count += 1;
        }
        if !self.by_name.is_empty() {
            count += 1;
        }
        if !self.key.is_empty() {
            count += 1;
        }
        if self.auto {
            count += 2;
        }
        let mut map = serializer.serialize_map(Some(count))?;
        if !self.id.is_empty() {
            map.serialize_entry("id", &self.id)?;
        }
        map.serialize_entry("media", &self.media)?;
        map.serialize_entry("how", self.how.wire())?;
        map.serialize_entry("title", &self.title)?;
        if !self.sub.is_empty() {
            map.serialize_entry("sub", &self.sub)?;
        }
        if self.duration > 0.0 {
            map.serialize_entry("duration", &self.duration)?;
        }
        if !self.thumb.is_empty() {
            map.serialize_entry("thumb", &self.thumb)?;
        }
        if !self.by.is_empty() {
            map.serialize_entry("by", &self.by)?;
        }
        if !self.by_name.is_empty() {
            map.serialize_entry("byName", &self.by_name)?;
        }
        if !self.key.is_empty() {
            map.serialize_entry("key", &self.key)?;
        }
        if self.auto {
            map.serialize_entry("auto", &true)?;
            map.serialize_entry("for", &self.for_media)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for QueueItem {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        QueueItem::from_value(&value).ok_or_else(|| serde::de::Error::custom("not a queue item"))
    }
}

/// `state.queue` as Dart reads it (protocol.dart:1390-1391): items
/// that do not parse are dropped, never a failed frame.
fn deserialize_queue_items<'de, D>(deserializer: D) -> Result<Vec<QueueItem>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(Value::Array(list)) => list.iter().filter_map(QueueItem::from_value).collect(),
        _ => Vec::new(),
    })
}

/// `state.advance`: the shared countdown to Up next's first item. `at`
/// is an ISO-8601 server-clock string, kept raw.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct QueueAdvance {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub at: String,
    #[serde(default)]
    pub secs: i64,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// The `state` broadcast payload (Dart `StateBroadcast`, without the
/// `t` field the enum tag supplies at the top level; nested inside
/// `welcome`, the tag is captured in `extra` and re-emitted, matching
/// Dart, whose nested state map carries `"t":"state"`).
///
/// `live_from`/`behind` (proto 17 live streams) are included beyond
/// the task's field list because Dart `StateBroadcast` carries them.
///
/// `eventId` increases on seek, swap and transport changes only — a
/// wish-only play/pause does not bump it (verified against the real
/// server). `serverTime` is when the current `position` was set and
/// freezes while `held`; extrapolate only while `playing`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateBroadcast {
    #[serde(rename = "eventId", default)]
    pub event_id: i64,
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default)]
    pub position: f64,
    #[serde(rename = "serverTime", default)]
    pub server_time: String,
    #[serde(rename = "mediaId", default)]
    pub media_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<Media>,
    #[serde(default)]
    pub members: Vec<Member>,
    #[serde(rename = "seekBy", default, skip_serializing_if = "Option::is_none")]
    pub seek_by: Option<String>,
    #[serde(rename = "seekSeq", default, skip_serializing_if = "Option::is_none")]
    pub seek_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub relay: bool,
    #[serde(rename = "relayNext", default, skip_serializing_if = "is_false")]
    pub relay_next: bool,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_queue_items"
    )]
    pub queue: Vec<QueueItem>,
    #[serde(rename = "queuePlay", default, skip_serializing_if = "Option::is_none")]
    pub queue_play: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<HoldInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advance: Option<QueueAdvance>,
    #[serde(default = "default_wish")]
    pub wish: String,
    #[serde(rename = "queuePass", default, skip_serializing_if = "Vec::is_empty")]
    pub queue_pass: Vec<String>,
    #[serde(rename = "liveFrom", default, skip_serializing_if = "is_zero_f64")]
    pub live_from: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub behind: f64,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for StateBroadcast {
    fn default() -> Self {
        Self {
            event_id: 0,
            transport: default_transport(),
            position: 0.0,
            server_time: String::new(),
            media_id: 0,
            media: None,
            members: Vec::new(),
            seek_by: None,
            seek_seq: None,
            relay: false,
            relay_next: false,
            queue: Vec::new(),
            queue_play: None,
            hold: None,
            advance: None,
            wish: default_wish(),
            queue_pass: Vec::new(),
            live_from: 0.0,
            behind: 0.0,
            extra: BTreeMap::new(),
        }
    }
}

impl StateBroadcast {
    /// The group's wish is play (`wish == "play"`; anything else —
    /// including a missing `wish` — is pause, as Dart parses it).
    pub fn wants_play(&self) -> bool {
        self.wish == "play"
    }
}

/// One line of the activity feed (Dart `FeedMessage`). `at` is ISO
/// kept raw; `target` absent means the actor itself where the feed
/// says so.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct FeedMessage {
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub actor: String,
    #[serde(rename = "actorId", default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    #[serde(default)]
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(rename = "targetId", default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub at: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub replayed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed: Option<i64>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Server handshake frame payload (Dart `WelcomeMessage`). `state` is
/// the nested broadcast (see [`StateBroadcast`] docs for the nested
/// `t`); `feed` is omitted when empty, `anime_flow` when absent or
/// empty.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WelcomeMessage {
    #[serde(default)]
    pub proto: i64,
    #[serde(default)]
    pub token: String,
    #[serde(rename = "memberId", default)]
    pub member_id: String,
    #[serde(default)]
    pub resumed: bool,
    #[serde(default)]
    pub instance: String,
    #[serde(default)]
    pub grace: i64,
    #[serde(rename = "mediaUrl", default, skip_serializing_if = "Option::is_none")]
    pub media_url: Option<String>,
    #[serde(rename = "relayUrl", default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<Box<StateBroadcast>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feed: Vec<FeedMessage>,
    #[serde(
        rename = "animeFlow",
        default,
        skip_serializing_if = "option_str_is_none_or_empty"
    )]
    pub anime_flow: Option<String>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Server to client frames (`t` on the wire). Matching is by `t`,
/// never by order (`welcome` can race `state`). An unknown `t` fails
/// parsing; the caller drops the frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum ServerMsg {
    #[serde(rename = "captions")]
    Captions(crate::captions::Captions),
    #[serde(rename = "welcome")]
    Welcome(WelcomeMessage),
    #[serde(rename = "state")]
    State(StateBroadcast),
    #[serde(rename = "pong")]
    Pong(PongMessage),
    #[serde(rename = "feed")]
    Feed(FeedMessage),
    #[serde(rename = "chat")]
    Chat(ChatNotice),
    #[serde(rename = "nudge")]
    Nudge(NudgeNotice),
    #[serde(rename = "err")]
    Err(ErrorFrame),
}

/// `GET /health` response (unauthenticated, no member names).
/// `tls` is reserved: always false today. An older health body without
/// `tls`/`bytesServed`/`uptimeSecs` still parses (defaults).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Health {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub proto: i64,
    #[serde(rename = "protoMin", default, skip_serializing_if = "Option::is_none")]
    pub proto_min: Option<i64>,
    #[serde(rename = "protoMax", default, skip_serializing_if = "Option::is_none")]
    pub proto_max: Option<i64>,
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<bool>,
    #[serde(default)]
    pub viewers: i64,
    #[serde(rename = "bytesServed", default)]
    pub bytes_served: i64,
    #[serde(rename = "uptimeSecs", default)]
    pub uptime_secs: i64,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn client_rt(text: &str) -> ClientMsg {
        let msg: ClientMsg = serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("parse client {text}: {error}"));
        let out = serde_json::to_value(&msg).unwrap();
        let expected: Value = serde_json::from_str(text).unwrap();
        assert_eq!(out, expected, "client round-trip: {text}");
        msg
    }

    fn server_rt(text: &str) -> ServerMsg {
        let msg: ServerMsg = serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("parse server {text}: {error}"));
        let out = serde_json::to_value(&msg).unwrap();
        let expected: Value = serde_json::from_str(text).unwrap();
        assert_eq!(out, expected, "server round-trip: {text}");
        msg
    }

    const STATE_JSON: &str = r##"{"t":"state","eventId":7,"transport":"playing","position":12.3,"serverTime":"2026-01-01T00:00:00.000Z","mediaId":1,"media":{"name":"Ep 06.mkv","size":456,"duration":1440.5,"url":"https://example.org/ep06.mkv","swapBy":"m1"},"members":[{"id":"m1","name":"Alice","avatarHash":"abc123","color":"#7e57c2","buffered":6.2,"presence":"brb","since":"2026-01-01T00:00:00.000Z","loading":true,"goneSince":"2026-01-01T00:00:00.000Z","jf":{"srv1":true},"host":true,"error":"Not allowed (403)","rate":1234,"app":"1.3.0","caps":{"jellyfin":true}},{"id":"m2","name":"Bob","buffered":0.0,"presence":"in"}],"seekBy":"m1","seekSeq":3,"relay":true,"relayNext":true,"queue":[{"id":"q3","media":{"name":"Next.mkv","size":0,"duration":0.0,"url":"https://example.org/next.mkv"},"how":"direct","title":"Next","sub":"Sub","duration":213.0,"thumb":"hash1","by":"m2","byName":"Bob","key":"handle1"}],"queuePlay":"q3","hold":{"brb":["m2"],"video":["m3"],"source":true},"advance":{"id":"q3","at":"2026-01-01T00:00:10.000Z","secs":10},"wish":"play","queuePass":["m2"]}"##;

    #[test]
    fn hello_literal_round_trips_and_media_is_empty_object() {
        let text = r##"{"t":"hello","protoMin":17,"proto":17,"secret":"","user":{"name":"","avatar":"","color":"#7e57c2"},"media":{},"hostKey":"hk123","client":"AbCdEfGhIjKlMnOpQrStUv","seq":7,"app":"1.3.0","platform":"linux","caps":{"source":true,"resolve":true,"jellyfin":true},"feedAfter":41}"##;
        let msg = client_rt(text);
        let ClientMsg::Hello(hello) = msg else {
            panic!("expected hello");
        };
        assert_eq!(hello.proto_min, 17);
        assert_eq!(hello.proto, 17);
        assert_eq!(hello.user.color.as_deref(), Some("#7e57c2"));
        assert_eq!(hello.media, json!({}));
        assert_eq!(hello.host_key.as_deref(), Some("hk123"));
        assert_eq!(hello.seq, 7);
        assert_eq!(hello.feed_after, Some(41));
        assert!(hello.caps.source && hello.caps.resolve && hello.caps.jellyfin);
    }

    #[test]
    fn hello_minimal_serializes_like_dart() {
        let hello = HelloMessage {
            secret: "shh".to_string(),
            user: User {
                name: "alice".to_string(),
                ..User::default()
            },
            ..HelloMessage::default()
        };
        let value = serde_json::to_value(&hello).unwrap();
        // Dart always sends media:{} (a proto 15 server needs it), and
        // omits hostKey when empty.
        assert_eq!(value["media"], json!({}));
        assert_eq!(value["protoMin"], json!(17));
        assert_eq!(value["proto"], json!(17));
        assert!(value.get("hostKey").is_none());
        let back: HelloMessage = serde_json::from_value(value).unwrap();
        assert_eq!(back.user.name, "alice");
        assert_eq!(back.secret, "shh");
        assert!(!format!("{back:?}").contains("shh"));
    }

    #[test]
    fn hello_caps_unknown_entries_are_dropped() {
        let msg: ClientMsg = serde_json::from_str(
            r#"{"t":"hello","protoMin":17,"proto":17,"secret":"","user":{"name":"a","avatar":""},"media":{},"caps":{"source":true,"teleport":true}}"#,
        )
        .unwrap();
        let ClientMsg::Hello(hello) = msg else {
            panic!("expected hello");
        };
        assert_eq!(
            hello.caps,
            Caps {
                source: true,
                resolve: false,
                jellyfin: false
            }
        );
        assert_eq!(
            serde_json::to_value(&hello.caps).unwrap(),
            json!({"source": true})
        );
    }

    #[test]
    fn client_unit_and_simple_frames() {
        assert_eq!(client_rt(r#"{"t":"play"}"#), ClientMsg::Play);
        assert_eq!(client_rt(r#"{"t":"pause"}"#), ClientMsg::Pause);
        assert_eq!(client_rt(r#"{"t":"bye"}"#), ClientMsg::Bye);
        assert_eq!(
            client_rt(r#"{"t":"continue","target":"m9"}"#),
            ClientMsg::Continue(ContinueIntent {
                target: Some("m9".to_string()),
                extra: BTreeMap::new()
            })
        );
        assert_eq!(
            client_rt(r#"{"t":"continue"}"#),
            ClientMsg::Continue(ContinueIntent::default())
        );
        assert_eq!(
            client_rt(r#"{"t":"ping","c":1767225600000}"#),
            ClientMsg::Ping(PingMessage {
                client_ms: 1767225600000
            })
        );
        assert_eq!(
            client_rt(r#"{"t":"chat","text":"hello"}"#),
            ClientMsg::Chat(ChatMessage {
                text: "hello".to_string(),
                extra: BTreeMap::new()
            })
        );
        client_rt(r#"{"t":"nudge","target":"m2"}"#);
    }

    #[test]
    fn client_presence_seek_profile_and_art() {
        let msg = client_rt(
            r#"{"t":"presence","target":"m2","state":"in","reason":"minimised","resume":true}"#,
        );
        let ClientMsg::Presence(intent) = msg else {
            panic!("expected presence");
        };
        assert_eq!(intent.state, Presence::In);
        assert_eq!(intent.reason, Some(PresenceReason::Minimised));
        assert!(intent.resume);

        let msg = client_rt(r#"{"t":"presence","state":"brb","resume":true}"#);
        let ClientMsg::Presence(intent) = msg else {
            panic!("expected presence");
        };
        assert_eq!(intent.target, None);
        assert_eq!(intent.reason, None);

        // An unknown `reason` reads as manual and is then omitted.
        let msg: ClientMsg =
            serde_json::from_str(r#"{"t":"presence","state":"out","reason":"nonsense"}"#).unwrap();
        assert_eq!(
            serde_json::to_value(&msg).unwrap(),
            json!({"t":"presence","state":"out"})
        );

        // An unknown presence state in an *intent* fails (Dart throws).
        assert!(serde_json::from_str::<ClientMsg>(r#"{"t":"presence","state":"away"}"#).is_err());

        let msg = client_rt(r#"{"t":"seek","position":123.4,"seq":3}"#);
        let ClientMsg::Seek(seek) = msg else {
            panic!("expected seek");
        };
        assert_eq!(seek.position, 123.4);
        assert_eq!(seek.seq, 3);
        client_rt(r#"{"t":"seek","position":1.0}"#);

        client_rt(r##"{"t":"profile","name":"Alice","avatar":"aGVsbG8=","color":"#7e57c2"}"##);
        client_rt(r#"{"t":"profile","avatar":""}"#);
        client_rt(r#"{"t":"art","mediaId":2,"poster":"cG9zdGVy","banner":"YmFubmVy"}"#);
    }

    #[test]
    fn client_swap_variants() {
        client_rt(
            r#"{"t":"swap","media":{"name":"","size":0,"duration":0.0,"url":"https://example.org/a.mkv"}}"#,
        );
        client_rt(
            r#"{"t":"swap","media":{"name":"Pilot","size":0,"duration":0.0,"jellyfin":{"serverId":"srv1","itemId":"0123456789abcdef0123456789abcdef","mediaSourceId":"ms1","title":"Pilot","subtitle":"Show - S01E01","runtimeSecs":1440.5}}}"#,
        );
        client_rt(
            r#"{"t":"swap","media":{"name":"x","size":123,"duration":0.0,"url":"https://example.org/x","relay":{}}}"#,
        );
        let msg = client_rt(
            r#"{"t":"swap","media":{"name":"Next.mkv","size":0,"duration":0.0,"url":"https://example.org/next.mkv"},"queueId":"q3"}"#,
        );
        let ClientMsg::Swap(swap) = msg else {
            panic!("expected swap");
        };
        assert_eq!(swap.queue_id.as_deref(), Some("q3"));
        let msg = client_rt(
            r#"{"t":"swap","media":{"name":"Ep","size":0,"duration":0.0,"url":"https://example.org/ep"},"restore":{"position":512.3,"transport":"playing"}}"#,
        );
        let ClientMsg::Swap(swap) = msg else {
            panic!("expected swap");
        };
        assert_eq!(swap.restore.unwrap().transport, "playing");
        // A bogus restore transport reads as held (Dart).
        let msg: ClientMsg = serde_json::from_str(
            r#"{"t":"swap","media":{"name":"Ep","size":0,"duration":0.0},"restore":{"position":1.0,"transport":"rewound"}}"#,
        )
        .unwrap();
        let ClientMsg::Swap(swap) = msg else {
            panic!("expected swap");
        };
        assert_eq!(swap.restore.unwrap().transport, "held");
    }

    #[test]
    fn client_report_and_live_report() {
        let msg = client_rt(
            r#"{"t":"report","position":123.1,"buffered":6.2,"eventId":41,"duration":1440.5,"mediaId":2,"jf":{"srv1":true},"error":"Not allowed (403)"}"#,
        );
        let ClientMsg::Report(report) = msg else {
            panic!("expected report");
        };
        assert_eq!(report.event_id, 41);
        assert_eq!(report.duration, Some(1440.5));
        assert_eq!(report.media_id, Some(2));
        assert_eq!(report.jf.unwrap().get("srv1"), Some(&true));

        client_rt(r#"{"t":"report","position":1.0,"buffered":2.0,"eventId":3}"#);
        client_rt(
            r#"{"t":"report","position":43051.2,"buffered":12.0,"eventId":9,"mediaId":3,"edge":43063.1,"from":42169.1}"#,
        );
        client_rt(
            r#"{"t":"report","position":43120.0,"buffered":0.0,"eventId":9,"mediaId":3,"duration":43120.0}"#,
        );
    }

    #[test]
    fn client_queue_ops() {
        for text in [
            r#"{"t":"queue","op":"add","item":{"media":{"name":"Next.mkv","size":0,"duration":0.0,"url":"https://example.org/next.mkv"},"how":"direct","title":"Next","sub":"Sub","duration":213.0},"at":"end","thumb":"aGVsbG8="}"#,
            r#"{"t":"queue","op":"add","item":{"media":{"name":"Auto.mkv","size":0,"duration":0.0,"url":"https://example.org/auto.mkv"},"how":"direct","title":"Auto","auto":true,"for":2},"at":"next"}"#,
            r#"{"t":"queue","op":"move","id":"q3","to":0}"#,
            r#"{"t":"queue","op":"remove","id":"q3","why":"Bob left"}"#,
            r#"{"t":"queue","op":"remove","id":"q3"}"#,
            r#"{"t":"queue","op":"play","id":"q3"}"#,
            r#"{"t":"queue","op":"skip"}"#,
            r#"{"t":"queue","op":"cancel"}"#,
        ] {
            client_rt(text);
        }
    }

    #[test]
    fn queue_item_from_json_mirrors_dart() {
        // queue.dart:110-130: unknown how / non-map media -> dropped.
        for bad in [
            r#"{"media":{},"how":"carrier-pigeon","title":"x"}"#,
            r#"{"media":"nope","how":"direct","title":"x"}"#,
            r#"{"how":"direct","title":"x"}"#,
            r#""just a string""#,
            r#"42"#,
        ] {
            let value: Value = serde_json::from_str(bad).unwrap();
            assert_eq!(QueueItem::from_value(&value), None, "{bad}");
        }
        // Defaults: strings empty, duration 0 unless finite positive,
        // forMedia only with auto:true.
        let value: Value = serde_json::from_str(
            r#"{"media":{"name":"n"},"how":"file","title":7,"duration":-3,"auto":false,"for":9,"key":"k"}"#,
        )
        .unwrap();
        let item = QueueItem::from_value(&value).unwrap();
        assert_eq!(item.title, "");
        assert_eq!(item.duration, 0.0);
        assert!(!item.auto && item.for_media == 0);
        assert_eq!(item.key, "k");
        // toJson omits the empties again (queue.dart:94-107).
        let out = serde_json::to_value(&item).unwrap();
        assert_eq!(
            out,
            json!({"media":{"name":"n","size":0,"duration":0.0},"how":"file","title":"","key":"k"})
        );
        // auto round-trips with its for.
        let value: Value =
            serde_json::from_str(r#"{"id":"q1","media":{},"how":"jellyfin","title":"Ep","auto":true,"for":4}"#)
                .unwrap();
        let item = QueueItem::from_value(&value).unwrap();
        assert!(item.auto && item.for_media == 4);
        assert_eq!(serde_json::to_value(&item).unwrap()["for"], json!(4));
    }

    #[test]
    fn queue_item_state_drops_unreadable_entries() {
        // protocol.dart:1390-1391: whereType drops the bad ones.
        let text = r#"{"t":"state","eventId":1,"queue":[{"media":{},"how":"direct","title":"ok"},{"media":{},"how":"nope","title":"bad"},5]}"#;
        let ServerMsg::State(state) = serde_json::from_str::<ServerMsg>(text).unwrap() else {
            panic!("expected state");
        };
        assert_eq!(state.queue.len(), 1);
        assert_eq!(state.queue[0].title, "ok");
    }

    #[test]
    fn queue_intent_constructors_match_dart_to_json() {
        // queue.dart:160-169 field shapes.
        let item = QueueItem {
            media: Media {
                name: "Next.mkv".to_owned(),
                url: Some("https://example.org/next.mkv".to_owned()),
                ..Media::default()
            },
            how: QueueHow::Direct,
            title: "Next".to_owned(),
            ..QueueItem::default()
        };
        let value = serde_json::to_value(ClientMsg::Queue(QueueIntent::add(item.clone(), false, "aGVsbG8="))).unwrap();
        assert_eq!(value["at"], json!("end"));
        assert_eq!(value["thumb"], json!("aGVsbG8="));
        let value = serde_json::to_value(ClientMsg::Queue(QueueIntent::add(item, true, ""))).unwrap();
        assert_eq!(value["at"], json!("next"));
        assert!(value.get("thumb").is_none(), "empty thumb omitted: {value}");
        let value = serde_json::to_value(ClientMsg::Queue(QueueIntent::move_to("q3", 0))).unwrap();
        assert_eq!(value, json!({"t":"queue","op":"move","id":"q3","to":0}));
        let value = serde_json::to_value(ClientMsg::Queue(QueueIntent::remove("q3", ""))).unwrap();
        assert_eq!(value, json!({"t":"queue","op":"remove","id":"q3"}));
        let value = serde_json::to_value(ClientMsg::Queue(QueueIntent::skip())).unwrap();
        assert_eq!(value, json!({"t":"queue","op":"skip"}));
        let value = serde_json::to_value(ClientMsg::Queue(QueueIntent::cancel())).unwrap();
        assert_eq!(value, json!({"t":"queue","op":"cancel"}));
    }

    #[test]
    fn clean_queue_text_and_key_rules() {
        // queue.dart:187-194 (_cut + cleanQueueText).
        assert_eq!(clean_queue_text("  a \t b\n\nc  "), "a b c");
        assert_eq!(clean_queue_text(""), "");
        let long = "x".repeat(250);
        assert_eq!(clean_queue_text(&long).chars().count(), 200);
        // queue_ops.dart:11.
        assert!(valid_queue_key("0123456789abcdef01234567"));
        assert!(!valid_queue_key("short"));
        assert!(!valid_queue_key("has space in it"));
        assert!(!valid_queue_key(&"a".repeat(65)));
    }

    #[test]
    fn server_state_literal_round_trips() {
        let msg = server_rt(STATE_JSON);
        let ServerMsg::State(state) = msg else {
            panic!("expected state");
        };
        assert_eq!(state.event_id, 7);
        assert_eq!(state.transport, "playing");
        assert!(state.wants_play());
        assert_eq!(state.members.len(), 2);
        assert_eq!(state.members[0].presence_parsed(), Presence::Brb);
        assert!(state.members[0].gone());
        assert_eq!(state.members[1].presence_parsed(), Presence::In);
        assert_eq!(state.hold.as_ref().unwrap().members(), ["m2", "m3"]);
        assert_eq!(state.advance.as_ref().unwrap().secs, 10);
        assert_eq!(state.queue.len(), 1);
    }

    #[test]
    fn server_welcome_pong_feed_chat_nudge() {
        let nested_state = STATE_JSON.replacen(r#"{"t":"state","#, r#"{"t":"state","#, 1);
        let welcome = format!(
            r#"{{"t":"welcome","proto":17,"token":"tok1","memberId":"m1","resumed":false,"instance":"boot1","grace":600,"mediaUrl":"http://h:8080/m/default/tok1/Ep","relayUrl":"http://h:8080/j/default/tok1/item1","state":{nested_state},"feed":[{{"t":"feed","seq":3,"actor":"a","action":"join","reason":"","at":"2026-01-01T00:00:00.000Z","replayed":true}}],"animeFlow":"https://anime.example.org/api/app/v1"}}"#
        );
        let msg = server_rt(&welcome);
        let ServerMsg::Welcome(welcome) = msg else {
            panic!("expected welcome");
        };
        assert_eq!(welcome.proto, 17);
        assert_eq!(welcome.member_id, "m1");
        assert!(!welcome.resumed);
        assert_eq!(welcome.grace, 600);
        assert_eq!(welcome.feed.len(), 1);
        assert!(welcome.feed[0].replayed);
        assert_eq!(welcome.state.as_ref().unwrap().event_id, 7);

        let msg = server_rt(r#"{"t":"pong","c":1767225600000,"s":1767225600012}"#);
        let ServerMsg::Pong(pong) = msg else {
            panic!("expected pong");
        };
        assert_eq!(
            (pong.client_ms, pong.server_ms),
            (1767225600000, 1767225600012)
        );

        let msg = server_rt(
            r#"{"t":"feed","seq":12,"actor":"","actorId":"m2","action":"","target":"","targetId":"m3","reason":"","at":"2026-01-01T00:00:00.000Z","missed":102}"#,
        );
        let ServerMsg::Feed(feed) = msg else {
            panic!("expected feed");
        };
        assert_eq!(feed.seq, 12);
        assert_eq!(feed.actor_id.as_deref(), Some("m2"));
        assert_eq!(feed.missed, Some(102));

        let msg = server_rt(r#"{"t":"chat","text":"hi","from":"Alice","fromId":"m2"}"#);
        let ServerMsg::Chat(chat) = msg else {
            panic!("expected chat");
        };
        assert_eq!(chat.from_id, "m2");

        server_rt(r#"{"t":"nudge","from":"m2","name":"Alice"}"#);
    }

    #[test]
    fn server_err_literal_examples() {
        let msg = server_rt(
            r#"{"t":"err","code":"version","min":17,"max":17,"server":"2.0.0","for":"hello","message":"proto mismatch: got 16, want 17..17"}"#,
        );
        let ServerMsg::Err(err) = msg else {
            panic!("expected err");
        };
        assert_eq!(err.code_parsed(), Some(ErrCode::Version));
        assert_eq!(err.min, Some(17));
        assert_eq!(err.server.as_deref(), Some("2.0.0"));

        let msg = server_rt(
            r#"{"t":"err","code":"bad","for":"seek","message":"bad message: position must be finite"}"#,
        );
        let ServerMsg::Err(err) = msg else {
            panic!("expected err");
        };
        assert_eq!(err.code_parsed(), Some(ErrCode::Bad));
        assert_eq!(err.for_type.as_deref(), Some("seek"));

        // A proto 15 err has no code; a future code is preserved raw.
        let msg = server_rt(r#"{"t":"err","message":"wrong secret"}"#);
        let ServerMsg::Err(err) = msg else {
            panic!("expected err");
        };
        assert_eq!(err.code_parsed(), None);
        let msg = server_rt(r#"{"t":"err","code":"future","message":"?"}"#);
        let ServerMsg::Err(err) = msg else {
            panic!("expected err");
        };
        assert_eq!(err.code.as_deref(), Some("future"));
        assert_eq!(err.code_parsed(), None);
    }

    #[test]
    fn err_version_constructor_matches_dart() {
        let err = ErrorFrame::version(15, "1.3.0");
        let value = serde_json::to_value(&ServerMsg::Err(err)).unwrap();
        assert_eq!(
            value,
            json!({
                "t": "err",
                "code": "version",
                "message": "proto mismatch: got 15, want 17..17",
                "for": "hello",
                "min": 17,
                "max": 17,
                "server": "1.3.0"
            })
        );
        let ServerMsg::Err(back) = serde_json::from_value::<ServerMsg>(value).unwrap() else {
            panic!("expected err");
        };
        assert_eq!(back.code_parsed(), Some(ErrCode::Version));
        assert_eq!(back.min, Some(17));
        assert_eq!(back.server.as_deref(), Some("1.3.0"));
    }

    #[test]
    fn state_with_unknown_extra_field_still_parses() {
        let text = STATE_JSON.replacen(
            r#""queuePass":["m2"]}"#,
            r#""queuePass":["m2"],"futureField":{"x":1}}"#,
            1,
        );
        let msg: ServerMsg = serde_json::from_str(&text).unwrap();
        let ServerMsg::State(state) = &msg else {
            panic!("expected state");
        };
        assert_eq!(state.extra.get("futureField"), Some(&json!({"x": 1})));
        assert_eq!(state.event_id, 7);
        let out = serde_json::to_value(&msg).unwrap();
        assert_eq!(out["futureField"], json!({"x": 1}));
    }

    #[test]
    fn member_unknown_presence_is_preserved_and_reads_as_in() {
        let member: Member =
            serde_json::from_str(r#"{"id":"m1","name":"a","buffered":0.0,"presence":"sleeping"}"#)
                .unwrap();
        assert_eq!(member.presence, "sleeping");
        assert_eq!(member.presence_parsed(), Presence::In);
        assert_eq!(
            serde_json::to_value(&member).unwrap()["presence"],
            json!("sleeping")
        );
        let plain: Member =
            serde_json::from_str(r#"{"id":"m2","name":"b","buffered":0.0}"#).unwrap();
        assert_eq!(plain.presence, "in");
        assert!(!plain.gone());
    }

    #[test]
    fn media_live_and_blobs_round_trip() {
        let media: Media = serde_json::from_str(
            r#"{"name":"Live","size":0,"duration":0.0,"url":"https://example.org/live","live":true,"ref":{"kind":"episode","title":"Show"},"relay":{"source":"m2","live":true},"art":{"poster":"hash1"}}"#,
        )
        .unwrap();
        assert!(media.live);
        let relay = media.relay.as_ref().expect("typed relay");
        assert_eq!(relay.source, "m2");
        assert!(relay.live);
        let out = serde_json::to_value(&media).unwrap();
        assert_eq!(out["live"], json!(true));
        assert_eq!(out["ref"]["kind"], json!("episode"));
        assert_eq!(out["relay"], json!({"source": "m2", "live": true}));
        let plain: Media = serde_json::from_str(r#"{"name":"x","size":1,"duration":2.0}"#).unwrap();
        assert!(serde_json::to_value(&plain).unwrap().get("live").is_none());
    }

    #[test]
    fn jellyfin_ref_literal_round_trips() {
        // PROTOCOL.md "Jellyfin media" ref example (:461-463) and
        // jellyfin_ref_test.dart's full ref.
        let text = r#"{"serverId":"abc123","itemId":"0123456789abcdef0123456789abcdef","mediaSourceId":"fedcba9876543210fedcba9876543210","title":"Pilot","subtitle":"Show - S01E01","runtimeSecs":1440.5}"#;
        let reference: JellyfinRef = serde_json::from_str(text).unwrap();
        assert_eq!(reference.server_id, "abc123");
        assert_eq!(reference.item_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(
            reference.media_source_id.as_deref(),
            Some("fedcba9876543210fedcba9876543210")
        );
        assert_eq!(reference.title, "Pilot");
        assert_eq!(reference.subtitle.as_deref(), Some("Show - S01E01"));
        assert_eq!(reference.runtime_secs, Some(1440.5));
        let out = serde_json::to_value(&reference).unwrap();
        let expected: Value = serde_json::from_str(text).unwrap();
        assert_eq!(out, expected);
        // Inside a media, the same shape (swap media carries no url).
        let media: Media = serde_json::from_str(&format!(
            r#"{{"name":"Pilot","size":0,"duration":0.0,"jellyfin":{text}}}"#
        ))
        .unwrap();
        assert_eq!(media.jellyfin, Some(reference));
        assert_eq!(media.url, None);
    }

    #[test]
    fn jellyfin_ref_minimal_omits_optionals() {
        // jellyfin_ref_test.dart: title always sent, optionals omitted.
        let minimal = JellyfinRef {
            server_id: "s".to_owned(),
            item_id: "i".to_owned(),
            ..JellyfinRef::default()
        };
        assert_eq!(
            serde_json::to_value(&minimal).unwrap(),
            json!({"serverId": "s", "itemId": "i", "title": ""})
        );
        let back: JellyfinRef = serde_json::from_str(r#"{"serverId":"s","itemId":"i","title":""}"#).unwrap();
        assert_eq!(back, minimal);
    }

    #[test]
    fn jellyfin_invalid_refs_drop_to_none_in_media() {
        // Dart refOfStateMedia (session_media.dart:53-60): parse throw
        // or empty server/item ids mean "no ref", never a failed frame.
        let media_of = |jellyfin: &str| -> Media {
            serde_json::from_str(&format!(
                r#"{{"name":"x","size":0,"duration":0.0,"jellyfin":{jellyfin}}}"#
            ))
            .unwrap()
        };
        // Empty itemId / serverId.
        assert_eq!(media_of(r#"{"serverId":"s","itemId":""}"#).jellyfin, None);
        assert_eq!(media_of(r#"{"serverId":"","itemId":"i"}"#).jellyfin, None);
        assert_eq!(media_of(r#"{"title":"x"}"#).jellyfin, None);
        // Non-string field (Dart cast throws, caught there).
        assert_eq!(media_of(r#"{"serverId":7,"itemId":"i"}"#).jellyfin, None);
        assert_eq!(media_of(r#"{"serverId":"s","itemId":"i","subtitle":3}"#).jellyfin, None);
        // Non-finite runtimeSecs is rejected (jellyfin_ref_test.dart):
        // Dart's jsonDecode yields Infinity and finiteDouble throws;
        // serde_json refuses the literal at parse time instead, so the
        // frame never reaches the ref parser (asserted below).
        assert_eq!(
            media_of(r#"{"serverId":"s","itemId":"i","runtimeSecs":"soon"}"#).jellyfin,
            None
        );
        assert!(
            serde_json::from_str::<Value>(r#"{"runtimeSecs":1e400}"#).is_err(),
            "serde_json rejects out-of-range numbers before any ref parse"
        );
        // Not an object at all.
        assert_eq!(media_of(r#""abc""#).jellyfin, None);
        assert_eq!(media_of(r#"42"#).jellyfin, None);
        // Standalone fromJson throws on the same wrong-typed inputs.
        assert!(JellyfinRef::from_map(
            serde_json::from_str::<Value>(r#"{"serverId":"s","itemId":"i","runtimeSecs":"soon"}"#)
                .unwrap()
                .as_object()
                .unwrap()
        )
        .is_err());
    }

    #[test]
    fn relay_variants_round_trip_the_protocol_shapes() {
        // PROTOCOL.md "Relay" literal state/swap shapes.
        for text in [
            r#"{}"#,
            r#"{"fetch":true}"#,
            r#"{"source":"m2","live":true}"#,
            r#"{"fetch":true,"live":true}"#,
            r#"{"fetch":true,"live":true,"tracks":[{"kind":"video"},{"kind":"audio"}]}"#,
            r#"{"source":"m2","live":true,"rate":4100000,"need":2300000}"#,
            r#"{"source":"m2","live":true,"queueId":"q3"}"#,
            r#"{"source":"m2","live":true,"tracks":[{"kind":"video","as":"pieces"}]}"#,
            r#"{"tracks":[{"kind":"video"},{"kind":"audio","as":"pieces"}]}"#,
            r#"{"source":"m2","live":true,"sourceGone":true,"sourceGoneSince":"2026-01-01T00:00:00.000Z"}"#,
        ] {
            let relay: MediaRelay = serde_json::from_str(text).unwrap();
            let out = serde_json::to_value(&relay).unwrap();
            let expected: Value = serde_json::from_str(text).unwrap();
            assert_eq!(out, expected, "relay round-trip: {text}");
            // …and inside a media, as state carries it.
            let media: Media = serde_json::from_str(&format!(
                r#"{{"name":"x","size":0,"duration":0.0,"relay":{text}}}"#
            ))
            .unwrap();
            assert_eq!(media.relay, Some(relay), "media relay: {text}");
        }
        // Field access on the interesting shapes.
        let relay: MediaRelay =
            serde_json::from_str(r#"{"fetch":true,"live":true,"tracks":[{"kind":"video"},{"kind":"audio"}]}"#)
                .unwrap();
        assert!(relay.fetch && relay.live);
        assert_eq!(
            relay.tracks,
            vec![
                RelayTrackSpec::new("video", false),
                RelayTrackSpec::new("audio", false)
            ]
        );
        let gone: MediaRelay = serde_json::from_str(
            r#"{"source":"m2","sourceGone":true,"sourceGoneSince":"2026-01-01T00:00:00.000Z"}"#,
        )
        .unwrap();
        assert!(gone.source_gone);
        assert_eq!(
            gone.source_gone_since.as_deref(),
            Some("2026-01-01T00:00:00.000Z")
        );
        // Absent relay is None; a non-object drops to None.
        let plain: Media = serde_json::from_str(r#"{"name":"x","size":0,"duration":0.0}"#).unwrap();
        assert_eq!(plain.relay, None);
        let weird: Media =
            serde_json::from_str(r#"{"name":"x","size":0,"duration":0.0,"relay":"m2"}"#).unwrap();
        assert_eq!(weird.relay, None);
    }

    #[test]
    fn relay_invalid_tracks_become_one_file() {
        // Dart MediaRelay.fromJson + validTracks (protocol.dart:344-346,
        // 371-379): an unknown kind/as, a single byte track, or more
        // than four tracks all read as one file (no tracks field).
        for text in [
            r#"{"tracks":[{"kind":"subtitle"},{"kind":"audio"}]}"#,
            r#"{"tracks":[{"kind":"video"}]}"#,
            r#"{"tracks":[{"kind":"video","as":"zip"},{"kind":"audio"}]}"#,
            r#"{"tracks":[{"kind":"video"},{"kind":"audio"},{"kind":"video"},{"kind":"audio"},{"kind":"video"}]}"#,
            r#"{"tracks":"video"}"#,
            r#"{"tracks":[42,{"kind":"audio"}]}"#,
            r#"{"tracks":[{"as":"pieces"}]}"#,
        ] {
            let relay: MediaRelay = serde_json::from_str(text).unwrap();
            assert!(relay.tracks.is_empty(), "{text}: {:?}", relay.tracks);
            assert_eq!(
                serde_json::to_value(&relay).unwrap(),
                json!({}),
                "{text} serializes as one file"
            );
        }
        // `"as":"bytes"` is the explicit one-file spelling.
        let relay: MediaRelay =
            serde_json::from_str(r#"{"tracks":[{"kind":"video","as":"bytes"},{"kind":"audio"}]}"#).unwrap();
        assert_eq!(relay.tracks.len(), 2);
        assert!(!relay.tracks[0].pieces);
    }

    #[test]
    fn relay_lenient_fields_and_rate_rules() {
        // Dart fromJson never fails on a map: wrong-typed fields read
        // as the defaults, rates are finite positives rounded.
        let relay: MediaRelay = serde_json::from_str(
            r#"{"source":7,"live":"yes","fetch":1,"queueId":null,"rate":-5,"need":2300000.4,"sourceGone":true,"sourceGoneSince":"garbage"}"#,
        )
        .unwrap();
        assert_eq!(relay.source, "");
        assert!(!relay.live && !relay.fetch);
        assert_eq!(relay.queue_id, "");
        assert_eq!(relay.rate, 0);
        assert_eq!(relay.need, 2300000);
        assert!(relay.source_gone);
        assert_eq!(relay.source_gone_since, None, "unparseable since drops like tryParse");
        // sourceGoneSince without sourceGone is dropped on parse…
        let relay: MediaRelay =
            serde_json::from_str(r#"{"sourceGoneSince":"2026-01-01T00:00:00.000Z"}"#).unwrap();
        assert_eq!(relay.source_gone_since, None);
        // …and never emitted without sourceGone either.
        let manual = MediaRelay {
            source_gone_since: Some("2026-01-01T00:00:00.000Z".to_owned()),
            ..MediaRelay::default()
        };
        assert_eq!(serde_json::to_value(&manual).unwrap(), json!({}));
        // slow(): below 85 % of need, both known (protocol.dart:337).
        let slow = MediaRelay {
            rate: 100,
            need: 200,
            ..MediaRelay::default()
        };
        assert!(slow.slow());
        let fine = MediaRelay {
            rate: 190,
            need: 200,
            ..MediaRelay::default()
        };
        assert!(!fine.slow());
        assert!(!MediaRelay::default().slow(), "unknown rates are never slow");
    }

    #[test]
    fn health_parses_full_and_older_bodies() {
        let health: Health = serde_json::from_str(
            r#"{"ok":true,"name":"Bob's server","proto":17,"protoMin":17,"protoMax":17,"version":"1.3.2","tls":false,"viewers":2,"bytesServed":123456,"uptimeSecs":789}"#,
        )
        .unwrap();
        assert!(health.ok);
        assert_eq!(health.proto_min, Some(17));
        assert_eq!(health.tls, Some(false));
        assert_eq!(health.bytes_served, 123456);
        assert_eq!(health.uptime_secs, 789);

        // The older body shape (no tls/bytesServed/uptimeSecs).
        let older: Health = serde_json::from_str(
            r#"{"ok":true,"name":"Bob's server","proto":17,"protoMin":17,"protoMax":17,"version":"1.3.2","viewers":2}"#,
        )
        .unwrap();
        assert_eq!(older.tls, None);
        assert_eq!(older.bytes_served, 0);
        assert_eq!(older.uptime_secs, 0);
    }

    #[test]
    fn pick_proto_and_proto_range_of_match_dart_cases() {
        assert_eq!(pick_proto(16, 16, 16, 16), Some(16));
        assert_eq!(pick_proto(16, 18, 16, 17), Some(17));
        assert_eq!(pick_proto(15, 15, 16, 16), None);
        assert_eq!(pick_proto(17, 18, 16, 16), None);

        let object = |text: &str| {
            serde_json::from_str::<Value>(text)
                .unwrap()
                .as_object()
                .unwrap()
                .clone()
        };
        assert_eq!(
            HelloMessage::proto_range_of(&object(r#"{"proto":15,"media":{}}"#)),
            Some((15, 15))
        );
        assert_eq!(
            HelloMessage::proto_range_of(&object(r#"{"proto":17,"protoMin":16}"#)),
            Some((16, 17))
        );
        assert_eq!(
            HelloMessage::proto_range_of(&object(r#"{"protoMin":16}"#)),
            None
        );
    }

    #[test]
    fn valid_client_id_and_clean_helpers() {
        assert!(valid_client_id("AbCdEfGhIjKlMnOpQrStUv"));
        assert!(!valid_client_id("short"));
        assert!(!valid_client_id("has space in it 12345"));
        assert!(!valid_client_id(&"x".repeat(65)));
        assert_eq!(clean_member_name("  alice  "), "alice");
        assert_eq!(clean_member_name("   "), "?");
        assert_eq!(clean_member_name(&"x".repeat(40)).chars().count(), 32);
        assert_eq!(clean_member_color("#7E57C2"), "#7e57c2");
        assert_eq!(clean_member_color("7e57c2"), "");
        assert_eq!(clean_member_color("#7e57c"), "");
    }

    #[test]
    fn wire_probe_ground_truth_fixtures() {
        // Byte-true frames captured from the real Dart server (proto
        // 17, 2026-12-16); welcome token redacted in the fixture.
        let welcome_text = r##"{"t":"welcome","proto":17,"token":"<token>","memberId":"m1","resumed":false,"instance":"AZp-RV62D2UMfl_z","grace":600,"state":{"t":"state","eventId":0,"transport":"held","position":0.0,"serverTime":"2026-12-16T19:30:44.933985Z","mediaId":1,"members":[{"id":"m1","name":"Probe","color":"#7e57c2","buffered":0.0,"presence":"in","app":"probe","caps":{"source":true,"resolve":true}}],"wish":"pause"}}"##;
        let state_text = r##"{"t":"state","eventId":0,"transport":"held","position":0.0,"serverTime":"2026-12-16T19:30:44.933985Z","mediaId":1,"members":[{"id":"m1","name":"Probe","color":"#7e57c2","buffered":0.0,"presence":"in","app":"probe","caps":{"source":true,"resolve":true}}],"wish":"pause"}"##;
        let welcome: ServerMsg = serde_json::from_str(welcome_text).unwrap();
        let standalone: ServerMsg = serde_json::from_str(state_text).unwrap();
        let ServerMsg::Welcome(welcome) = welcome else {
            panic!("expected welcome");
        };
        // Nested welcome.state carries its own "t":"state": captured
        // in extra (not an error), and re-emitted on serialize, so the
        // nested state serializes identically to the standalone frame
        // the server sends right after welcome.
        let nested = welcome.state.as_ref().unwrap();
        assert_eq!(nested.extra.get("t"), Some(&json!("state")));
        assert_eq!(nested.media_id, 1);
        assert_eq!(nested.media, None);
        assert_eq!(nested.event_id, 0);
        assert_eq!(nested.transport, "held");
        assert!(!nested.wants_play());
        let member = &nested.members[0];
        assert_eq!(member.presence_parsed(), Presence::In);
        assert!(!member.loading);
        assert_eq!(
            member.caps,
            Some(Caps {
                source: true,
                resolve: true,
                jellyfin: false
            })
        );
        assert_eq!(
            serde_json::to_value(nested.as_ref()).unwrap(),
            serde_json::to_value(&standalone).unwrap()
        );

        let health: Health = serde_json::from_str(
            r#"{"ok":true,"name":"probe","proto":17,"protoMin":17,"protoMax":17,"version":"0.0.0-dev","tls":false,"viewers":1,"bytesServed":0,"uptimeSecs":31}"#,
        )
        .unwrap();
        assert_eq!(health.version, "0.0.0-dev");
        assert_eq!(health.tls, Some(false));
        assert_eq!(health.viewers, 1);

        server_rt(r#"{"t":"pong","c":1797449456104,"s":1797449456107}"#);
        let msg =
            server_rt(r#"{"t":"err","code":"secret","message":"wrong secret","for":"hello"}"#);
        let ServerMsg::Err(err) = msg else {
            panic!("expected err");
        };
        assert_eq!(err.code_parsed(), Some(ErrCode::Secret));
    }

    #[test]
    fn unknown_frame_type_fails() {
        assert!(serde_json::from_str::<ServerMsg>(r#"{"t":"future"}"#).is_err());
        assert!(serde_json::from_str::<ClientMsg>(r#"{"t":"future"}"#).is_err());
    }
}
