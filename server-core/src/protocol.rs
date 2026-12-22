// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/protocol.rs
//! Protocol 17 wire types, parsing and validation.
//!
//! Port of `packages/core/lib/src/protocol.dart` (see `docs/PROTOCOL.md`).
//!
//! Every Dart class, enum and helper is mirrored with Rust `UpperCamelCase`
//! types, `snake_case` fields and the exact JSON wire names from the Dart
//! `toJson` / `fromJson` implementations. Optional fields are omitted where
//! Dart omits them, reserved/unknown fields are accepted and ignored, and
//! malformed numbers fail with a [`ProtocolException`] instead of poisoning a
//! later broadcast.
//!
//! # Entry points
//!
//! - Server side: [`parse_client_frame`] / [`parse_client_frame_str`] turn a
//!   received JSON frame into a [`ClientFrame`], or report either `Ignored`
//!   (not an object, missing/unknown `t`, unparsable JSON) or `Refused` with a
//!   [`FrameError`] (`code`, `for_type`, `message`) that maps directly onto an
//!   [`ErrorFrame`].
//! - Client side: [`parse_server_frame`] / [`parse_server_frame_str`] do the
//!   same for `welcome`, `state`, `feed`, `chat`, `nudge`, `pong` and `err`.
//! - Individual messages expose `to_json(&self) -> Value` and
//!   `from_json(&json) -> Result<..>` (or the nullable Dart equivalents).
//!   `from_json` accepts either a [`Value`] or a JSON object map through
//!   [`JsonObjectLike`].
//!
//! Sibling module dependencies (owned by CORE-1/2/10/12):
//! [`crate::constants::RelayConstants`], [`crate::errors::ProtocolException`],
//! [`crate::presence::{Presence, PresenceReason}`] and
//! [`crate::queue::{QueueIntent, QueueItem}`].

// Re-exports used by the server/desktop ports (these helpers live in
// sibling core modules with the same Dart origin).
pub use crate::relay::relay_viewer_url;
pub use crate::sync_engine::decode_picture;

use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use serde_json::{Map, Value};

use crate::constants::RelayConstants;
use crate::errors::ProtocolException;
use crate::presence::{Presence, PresenceReason};
use crate::queue::{QueueIntent, QueueItem};

/// Placeholder string the lenient JSON reader substitutes for numeric
/// literals that overflow `f64` (Dart's `jsonDecode` yields Infinity there,
/// while `serde_json` refuses `1e400`). Numeric readers turn it back into the
/// documented "`<field>` must be finite" error; string readers ignore it.
const NON_FINITE_SENTINEL: &str = "__starsync_nonfinite_number__";

/// A JSON object argument: either a [`Value`] or a JSON object [`Map`].
///
/// All `from_json` methods accept either form, so callers can pass the
/// `Value` they decoded or a map they already hold.
pub trait JsonObjectLike {
    fn json_object(&self) -> Option<&Map<String, Value>>;
}

impl JsonObjectLike for Map<String, Value> {
    fn json_object(&self) -> Option<&Map<String, Value>> {
        Some(self)
    }
}

impl JsonObjectLike for Value {
    fn json_object(&self) -> Option<&Map<String, Value>> {
        self.as_object()
    }
}

fn protocol_error(message: impl Into<String>) -> ProtocolException {
    ProtocolException::new(message)
}

fn exception_message(err: &ProtocolException) -> &str {
    err.message.as_str()
}

/// Converts a sibling constant (any integer type) to `i64` without emitting
/// an `unnecessary_cast` lint.
fn const_i64<T: TryInto<i64>>(value: T) -> i64 {
    value.try_into().ok().unwrap_or(i64::MAX)
}

fn proto_min() -> i64 {
    const_i64(RelayConstants::PROTO_MIN)
}

fn proto_max() -> i64 {
    const_i64(RelayConstants::PROTO_MAX)
}

fn get<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a Value {
    obj.get(key).unwrap_or(&Value::Null)
}

fn is_nonfinite_sentinel(value: &Value) -> bool {
    matches!(value, Value::String(s) if s == NON_FINITE_SENTINEL)
}

/// Reads a JSON string, treating the internal non-finite sentinel as absent.
fn string_value(value: &Value) -> Option<&str> {
    match value {
        Value::String(s) if s != NON_FINITE_SENTINEL => Some(s.as_str()),
        _ => None,
    }
}

fn as_string(obj: &Map<String, Value>, key: &str) -> String {
    string_value(get(obj, key)).unwrap_or("").to_owned()
}

fn opt_string(obj: &Map<String, Value>, key: &str) -> Option<String> {
    string_value(get(obj, key)).map(str::to_owned)
}

fn as_bool(obj: &Map<String, Value>, key: &str, fallback: bool) -> bool {
    get(obj, key).as_bool().unwrap_or(fallback)
}

fn is_true(obj: &Map<String, Value>, key: &str) -> bool {
    get(obj, key).as_bool() == Some(true)
}

fn char_len(s: &str) -> i64 {
    s.chars().count() as i64
}

/// Checks a floating-point number is finite; the documented error text is
/// `"<field> must be finite"`.
pub fn check_finite(value: f64, field: &str) -> Result<f64, ProtocolException> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(protocol_error(format!("{field} must be finite")))
    }
}

/// Reads an optional JSON number as a finite double (`fallback` 0.0 for
/// absent/null, matching `finiteDouble(value, field)`).
pub fn finite_double(value: &Value, field: &str) -> Result<f64, ProtocolException> {
    finite_double_with(value, field, 0.0)
}

/// Same as [`finite_double`] with an explicit fallback for absent/null.
pub fn finite_double_with(
    value: &Value,
    field: &str,
    fallback: f64,
) -> Result<f64, ProtocolException> {
    if is_nonfinite_sentinel(value) {
        return Err(protocol_error(format!("{field} must be finite")));
    }
    match value {
        Value::Null => Ok(fallback),
        Value::Number(n) => {
            let d = n
                .as_f64()
                .ok_or_else(|| protocol_error(format!("{field} must be a number")))?;
            check_finite(d, field)
        }
        _ => Err(protocol_error(format!("{field} must be a number"))),
    }
}

/// Reads an optional JSON number as a finite integer (`fallback` 0 for
/// absent/null, matching `finiteInt(value, field)`). Fractions truncate
/// toward zero like Dart's `num.toInt()`.
pub fn finite_int(value: &Value, field: &str) -> Result<i64, ProtocolException> {
    finite_int_with(value, field, 0)
}

/// Same as [`finite_int`] with an explicit fallback for absent/null.
pub fn finite_int_with(
    value: &Value,
    field: &str,
    fallback: i64,
) -> Result<i64, ProtocolException> {
    if is_nonfinite_sentinel(value) {
        return Err(protocol_error(format!("{field} must be finite")));
    }
    match value {
        Value::Null => Ok(fallback),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Ok(i);
            }
            if let Some(u) = n.as_u64() {
                return i64::try_from(u)
                    .map_err(|_| protocol_error(format!("{field} must be finite")));
            }
            let d = n
                .as_f64()
                .ok_or_else(|| protocol_error(format!("{field} must be a number")))?;
            let d = check_finite(d, field)?;
            Ok(d.trunc() as i64)
        }
        _ => Err(protocol_error(format!("{field} must be a number"))),
    }
}

/// Reads a JSON number as a finite integer, without the absent/null fallback
/// of [`finite_int`] (Dart's `v is num && v.isFinite ? v.toInt() : null`).
fn finite_number_to_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Some(i);
            }
            if let Some(u) = n.as_u64() {
                return i64::try_from(u).ok();
            }
            let f = n.as_f64()?;
            if !f.is_finite() {
                return None;
            }
            Some(f.trunc() as i64)
        }
        _ => None,
    }
}

/// Replaces whitespace runs with one space and trims the ends
/// (Dart's `replaceAll(RegExp(r'\s+'), ' ').trim()`).
fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Cuts a string to at most `max` characters.
fn cut_chars(s: &str, max: i64) -> String {
    let limit = usize::try_from(max.max(0)).unwrap_or(usize::MAX);
    s.chars().take(limit).collect()
}

/// A short plain string field: one line, at most `max` characters
/// (`_short` in Dart).
fn short_text(value: &Value, max: i64) -> String {
    let Some(s) = string_value(value) else {
        return String::new();
    };
    let line = collapse_whitespace(s);
    cut_chars(&line, max)
}

/// A member name as shown to everyone: trimmed, cut to
/// `RelayConstants::MAX_NAME_LENGTH`, `?` when empty.
pub fn clean_member_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "?".to_owned();
    }
    cut_chars(trimmed, const_i64(RelayConstants::MAX_NAME_LENGTH))
}

/// Reads a `report.error` / `members[].error`: trimmed, single line, at most
/// `RelayConstants::MAX_MEMBER_ERROR_LENGTH` characters; empty otherwise.
pub fn member_error_from_json(value: &Value) -> String {
    let Some(s) = string_value(value) else {
        return String::new();
    };
    let line = collapse_whitespace(s);
    cut_chars(&line, const_i64(RelayConstants::MAX_MEMBER_ERROR_LENGTH))
}

/// Reads a `jf` map (`{serverId: bool}`), dropping non-bool entries and keys
/// over 64 characters, at most 8 entries; null when absent or not a map.
pub fn jf_access_from_json(value: &Value) -> Option<BTreeMap<String, bool>> {
    let obj = value.as_object()?;
    let mut out = BTreeMap::new();
    for (key, val) in obj {
        if out.len() >= 8 {
            break;
        }
        let Some(flag) = val.as_bool() else {
            continue;
        };
        if key.chars().count() <= 64 {
            out.insert(key.clone(), flag);
        }
    }
    Some(out)
}

fn jf_to_value(jf: &BTreeMap<String, bool>) -> Value {
    let mut map = Map::new();
    for (key, flag) in jf {
        map.insert(key.clone(), Value::Bool(*flag));
    }
    Value::Object(map)
}

/// `hello.client`: an opaque per-install id, 16 to 64 characters of base64url.
pub fn valid_client_id(id: &str) -> bool {
    let min = const_i64(RelayConstants::MIN_CLIENT_ID_LENGTH);
    let max = const_i64(RelayConstants::MAX_CLIENT_ID_LENGTH);
    let len = char_len(id);
    if !(min..=max).contains(&len) {
        return false;
    }
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Jellyfin ids are path segments of upstream requests: `[A-Za-z0-9-]{1,64}`.
pub fn valid_jellyfin_id(id: &str) -> bool {
    if !(1..=64).contains(&id.len()) {
        return false;
    }
    id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn byte_rate_f64(value: f64) -> i64 {
    if value.is_finite() && value > 0.0 {
        let rounded = value.round();
        if rounded >= i64::MAX as f64 {
            i64::MAX
        } else {
            rounded as i64
        }
    } else {
        0
    }
}

/// A bytes-per-second field: a finite non-negative (strictly positive)
/// number, else 0 (`MediaRelay._byteRate` in Dart).
fn byte_rate_number(value: &Value) -> i64 {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i > 0 { i } else { 0 }
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(i64::MAX)
            } else {
                n.as_f64().map(byte_rate_f64).unwrap_or(0)
            }
        }
        _ => 0,
    }
}

fn media_ref_id(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i >= 0 { Some(i) } else { None }
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
            } else {
                let f = n.as_f64()?;
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 {
                    Some(f.trunc() as i64)
                } else {
                    None
                }
            }
        }
        _ => None,
    }
}

/// Parses a Dart ISO-8601 timestamp (`DateTime.tryParse` on the wire values)
/// into UTC. Full RFC 3339 values are preferred; date/time strings without a
/// zone are read as UTC.
pub fn parse_datetime(value: &Value) -> Option<DateTime<Utc>> {
    let s = string_value(value)?;
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f%:z") {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&ndt));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        return Some(Utc.from_utc_datetime(&ndt));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&ndt));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return Some(Utc.from_utc_datetime(&ndt));
    }
    if let Ok(nd) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return nd
            .and_hms_opt(0, 0, 0)
            .map(|ndt| Utc.from_utc_datetime(&ndt));
    }
    None
}

/// Formats a UTC timestamp like Dart's `toIso8601String()` on a UTC value:
/// three fractional digits, or six when the value has microseconds.
pub fn format_datetime(dt: &DateTime<Utc>) -> String {
    if dt.timestamp_subsec_micros().is_multiple_of(1000) {
        dt.to_rfc3339_opts(SecondsFormat::Millis, true)
    } else {
        dt.to_rfc3339_opts(SecondsFormat::Micros, true)
    }
}

fn presence_wire(presence: &Presence) -> &'static str {
    match presence {
        Presence::Watching => "in",
        Presence::Joining => "joining",
        Presence::Away => "away",
        Presence::Gone => "gone",
    }
}

fn parse_presence(value: &Value) -> Option<Presence> {
    match string_value(value)? {
        "in" => Some(Presence::Watching),
        "joining" => Some(Presence::Joining),
        "away" => Some(Presence::Away),
        "gone" => Some(Presence::Gone),
        _ => None,
    }
}

fn presence_reason_name(reason: &PresenceReason) -> &'static str {
    match reason {
        PresenceReason::Manual => "manual",
        PresenceReason::Idle => "idle",
        PresenceReason::Minimised => "minimised",
        PresenceReason::Bye => "bye",
    }
}

fn parse_presence_reason(value: &Value) -> PresenceReason {
    match string_value(value) {
        Some("idle") => PresenceReason::Idle,
        Some("minimised") => PresenceReason::Minimised,
        Some("bye") => PresenceReason::Bye,
        _ => PresenceReason::Manual,
    }
}

/// Replaces JSON numeric literals that overflow `f64` with
/// [`NON_FINITE_SENTINEL`] so their frames produce the documented
/// `must be finite` error instead of being dropped as syntax errors.
fn sanitize_non_finite_numbers(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut copied = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'-' || b.is_ascii_digit() {
            let start = i;
            let mut j = i;
            while j < bytes.len()
                && matches!(bytes[j], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
            {
                j += 1;
            }
            let token = &text[start..j];
            if token.parse::<f64>().is_ok_and(|f| !f.is_finite()) {
                out.push_str(&text[copied..start]);
                out.push('"');
                out.push_str(NON_FINITE_SENTINEL);
                out.push('"');
                copied = j;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    out
}

// ---------------------------------------------------------------------------
// Identity, media and relay shapes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HelloUser {
    pub color: Option<String>,
    pub name: String,
    pub avatar: String,
}

impl HelloUser {
    pub fn new(name: impl Into<String>) -> HelloUser {
        HelloUser {
            color: None,
            name: name.into(),
            avatar: String::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("name".into(), self.name.clone().into());
        map.insert("avatar".into(), self.avatar.clone().into());
        if let Some(c) = &self.color {
            map.insert("color".into(), c.clone().into());
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(json: &J) -> Result<HelloUser, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a hello user"))?;
        Ok(HelloUser {
            color: crate::transport_v17::color(&as_string(obj, "color")),
            name: as_string(obj, "name"),
            avatar: as_string(obj, "avatar"),
        })
    }
}

/// A Jellyfin item the session plays, by reference: each viewer resolves it
/// with its own account (or through the server's relay). Never carries a URL
/// or a token.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JellyfinRef {
    pub server_id: String,
    pub item_id: String,
    pub media_source_id: Option<String>,
    pub title: String,
    pub subtitle: Option<String>,
    pub runtime_secs: Option<f64>,
}

impl JellyfinRef {
    pub fn new(server_id: impl Into<String>, item_id: impl Into<String>) -> JellyfinRef {
        JellyfinRef {
            server_id: server_id.into(),
            item_id: item_id.into(),
            media_source_id: None,
            title: String::new(),
            subtitle: None,
            runtime_secs: None,
        }
    }

    /// Whether the ids are usable upstream path segments (the server drops a
    /// swap whose ids fail this check with `bad swap media`).
    pub fn ids_valid(&self) -> bool {
        if !valid_jellyfin_id(&self.server_id) || !valid_jellyfin_id(&self.item_id) {
            return false;
        }
        match &self.media_source_id {
            Some(id) => valid_jellyfin_id(id),
            None => true,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("serverId".into(), self.server_id.clone().into());
        map.insert("itemId".into(), self.item_id.clone().into());
        if let Some(media_source_id) = &self.media_source_id {
            map.insert("mediaSourceId".into(), media_source_id.clone().into());
        }
        map.insert("title".into(), self.title.clone().into());
        if let Some(subtitle) = &self.subtitle {
            map.insert("subtitle".into(), subtitle.clone().into());
        }
        if let Some(runtime_secs) = self.runtime_secs {
            map.insert("runtimeSecs".into(), runtime_secs.into());
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<JellyfinRef, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a jellyfin ref"))?;
        let runtime_value = get(obj, "runtimeSecs");
        let runtime_secs = if runtime_value.is_null() {
            None
        } else {
            Some(finite_double(runtime_value, "runtimeSecs")?)
        };
        Ok(JellyfinRef {
            server_id: as_string(obj, "serverId"),
            item_id: as_string(obj, "itemId"),
            media_source_id: opt_string(obj, "mediaSourceId"),
            title: as_string(obj, "title"),
            subtitle: opt_string(obj, "subtitle"),
            runtime_secs,
        })
    }
}

/// What a media is, independent of where its bytes come from (`media.ref`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaRef {
    pub kind: String,
    pub title: String,
    pub anilist_id: Option<i64>,
    pub anilist_ep: Option<i64>,
    pub tvdb_id: Option<i64>,
    pub season: Option<i64>,
    pub ep: Option<i64>,
    pub absolute: Option<i64>,
}

impl MediaRef {
    pub const KINDS: [&'static str; 3] = ["episode", "movie", "extra"];

    pub fn new(kind: impl Into<String>) -> MediaRef {
        MediaRef {
            kind: kind.into(),
            ..MediaRef::default()
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("kind".into(), self.kind.clone().into());
        if !self.title.is_empty() {
            map.insert("title".into(), self.title.clone().into());
        }
        for (key, value) in [
            ("anilistId", self.anilist_id),
            ("anilistEp", self.anilist_ep),
            ("tvdbId", self.tvdb_id),
            ("season", self.season),
            ("ep", self.ep),
            ("absolute", self.absolute),
        ] {
            if let Some(value) = value {
                map.insert(key.into(), value.into());
            }
        }
        Value::Object(map)
    }

    /// Null when `j` is not a ref (no known `kind`); throws a
    /// [`ProtocolException`] when it is larger than
    /// `RelayConstants::MAX_MEDIA_REF_BYTES` as JSON. Ids that are not
    /// non-negative integers are dropped; the title is one line of at most
    /// 200 characters.
    pub fn from_json<J: JsonObjectLike + ?Sized>(
        j: &J,
    ) -> Result<Option<MediaRef>, ProtocolException> {
        let Some(obj) = j.json_object() else {
            return Ok(None);
        };
        let max_bytes = const_i64(RelayConstants::MAX_MEDIA_REF_BYTES);
        let size = serde_json::to_string(&Value::Object(obj.clone()))
            .map(|s| s.len() as i64)
            .unwrap_or(i64::MAX);
        if size > max_bytes {
            return Err(protocol_error("media.ref too large"));
        }
        let Some(kind) = string_value(get(obj, "kind")) else {
            return Ok(None);
        };
        if !MediaRef::KINDS.contains(&kind) {
            return Ok(None);
        }
        let title = match string_value(get(obj, "title")) {
            Some(raw) => {
                let line = collapse_whitespace(raw);
                cut_chars(&line, 200)
            }
            None => String::new(),
        };
        Ok(Some(MediaRef {
            kind: kind.to_owned(),
            title,
            anilist_id: media_ref_id(get(obj, "anilistId")),
            anilist_ep: media_ref_id(get(obj, "anilistEp")),
            tvdb_id: media_ref_id(get(obj, "tvdbId")),
            season: media_ref_id(get(obj, "season")),
            ep: media_ref_id(get(obj, "ep")),
            absolute: media_ref_id(get(obj, "absolute")),
        }))
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HelloMedia {
    pub live: bool,
    pub name: String,
    pub size: i64,
    pub duration: f64,
    pub url: Option<String>,
    /// Set for Jellyfin media; then there is no `url` (the server drops one).
    pub jellyfin: Option<JellyfinRef>,
    /// Relayed media (bytes from the source member through the server).
    pub relay: Option<MediaRelay>,
    /// What it is ([`MediaRef`]); null when unknown.
    pub r#ref: Option<MediaRef>,
}

impl HelloMedia {
    pub fn new(name: impl Into<String>, size: i64, duration: f64) -> HelloMedia {
        HelloMedia {
            live: Default::default(),
            name: name.into(),
            size,
            duration,
            url: None,
            jellyfin: None,
            relay: None,
            r#ref: None,
        }
    }

    /// Field accessor for the `ref` key (a Rust keyword as a field name).
    pub fn media_ref(&self) -> Option<&MediaRef> {
        self.r#ref.as_ref()
    }

    /// Mirrors Dart's `copyWith({duration, size, relay})`: null leaves the
    /// existing value (relay cannot be cleared).
    pub fn copy_with(
        &self,
        duration: Option<f64>,
        size: Option<i64>,
        relay: Option<MediaRelay>,
    ) -> HelloMedia {
        HelloMedia {
            name: self.name.clone(),
            live: self.live,
            size: size.unwrap_or(self.size),
            duration: duration.unwrap_or(self.duration),
            url: self.url.clone(),
            jellyfin: self.jellyfin.clone(),
            relay: relay.or_else(|| self.relay.clone()),
            r#ref: self.r#ref.clone(),
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("media serializes to JSON")
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<HelloMedia, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a hello media"))?;
        hello_media_from_obj(obj, false)
    }
}

/// Shared reader for `HelloMedia`. With `lenient_types` (used by serde
/// deserialization, which queue items and stored state go through), a
/// wrong-typed `size`/`duration` falls back to 0 instead of failing;
/// non-finite numbers and an oversized `ref` still fail.
fn hello_media_from_obj(
    obj: &Map<String, Value>,
    lenient_types: bool,
) -> Result<HelloMedia, ProtocolException> {
    let name = as_string(obj, "name");
    let size_value = get(obj, "size");
    let size = if lenient_types
        && !size_value.is_number()
        && !size_value.is_null()
        && !is_nonfinite_sentinel(size_value)
    {
        0
    } else {
        finite_int(size_value, "size")?
    };
    let duration_value = get(obj, "duration");
    let duration = if lenient_types
        && !duration_value.is_number()
        && !duration_value.is_null()
        && !is_nonfinite_sentinel(duration_value)
    {
        0.0
    } else {
        finite_double(duration_value, "duration")?
    };
    let url = opt_string(obj, "url");
    let jellyfin_value = get(obj, "jellyfin");
    let jellyfin = if jellyfin_value.as_object().is_some() {
        Some(JellyfinRef::from_json(jellyfin_value)?)
    } else {
        None
    };
    let relay_value = get(obj, "relay");
    let relay = if relay_value.as_object().is_some() {
        Some(MediaRelay::from_json(relay_value))
    } else {
        None
    };
    let media_ref = MediaRef::from_json(get(obj, "ref"))?;
    Ok(HelloMedia {
        live: get(obj, "live") == true,
        name,
        size,
        duration,
        url,
        jellyfin,
        relay,
        r#ref: media_ref,
    })
}

/// One track of a relayed media: `kind` `video` or `audio`; a byte stream
/// unless `pieces` (a segmented playlist relayed piece by piece).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayTrackSpec {
    pub kind: String,
    pub pieces: bool,
}

impl RelayTrackSpec {
    pub fn new(kind: impl Into<String>, pieces: bool) -> RelayTrackSpec {
        RelayTrackSpec {
            kind: kind.into(),
            pieces,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("kind".into(), self.kind.clone().into());
        if self.pieces {
            map.insert("as".into(), "pieces".into());
        }
        Value::Object(map)
    }

    /// Null when `j` is not a track entry this side knows.
    pub fn from_json<J: JsonObjectLike + ?Sized>(j: &J) -> Option<RelayTrackSpec> {
        let obj = j.json_object()?;
        let kind = string_value(get(obj, "kind"))?;
        if !MediaRelay::TRACK_KINDS.contains(&kind) {
            return None;
        }
        let as_value = get(obj, "as");
        let pieces = if as_value.is_null() {
            false
        } else {
            match string_value(as_value)? {
                "bytes" => false,
                "pieces" => true,
                _ => return None,
            }
        };
        Some(RelayTrackSpec {
            kind: kind.to_owned(),
            pieces,
        })
    }
}

impl fmt::Display for RelayTrackSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.pieces {
            write!(f, "{} pieces", self.kind)
        } else {
            f.write_str(&self.kind)
        }
    }
}

/// Relayed media: the bytes go through the server's buffer (`/r/...`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaRelay {
    pub source: String,
    pub fetch: bool,
    pub live: bool,
    pub tracks: Vec<RelayTrackSpec>,
    pub rate: i64,
    pub need: i64,
    pub queue_id: String,
    pub source_gone: bool,
    pub source_gone_since: Option<DateTime<Utc>>,
}

impl MediaRelay {
    pub const TRACK_KINDS: [&'static str; 2] = ["video", "audio"];
    pub const MAX_TRACKS: usize = 4;

    /// The source is measured slower than the media plays (both known):
    /// below 85 % of `need`.
    pub fn slow(&self) -> bool {
        self.rate > 0 && self.need > 0 && (self.rate as f64) < (self.need as f64) * 0.85
    }

    /// `tracks` as sent: several, or one pieces track; else one file.
    pub fn valid_tracks(tracks: &[RelayTrackSpec]) -> bool {
        tracks.len() <= MediaRelay::MAX_TRACKS
            && (tracks.len() > 1 || (tracks.len() == 1 && tracks[0].pieces))
    }

    pub fn has_valid_tracks(&self) -> bool {
        MediaRelay::valid_tracks(&self.tracks)
    }

    /// `sourceGoneSince` null with `sourceGone` true keeps the earlier one;
    /// `sourceGone` false clears both.
    pub fn copy_with(
        &self,
        live: Option<bool>,
        tracks: Option<Vec<RelayTrackSpec>>,
        rate: Option<i64>,
        need: Option<i64>,
        source_gone: Option<bool>,
        source_gone_since: Option<DateTime<Utc>>,
    ) -> MediaRelay {
        let gone = source_gone.unwrap_or(self.source_gone);
        MediaRelay {
            source: self.source.clone(),
            fetch: self.fetch,
            live: live.unwrap_or(self.live),
            tracks: tracks.unwrap_or_else(|| self.tracks.clone()),
            rate: rate.unwrap_or(self.rate),
            need: need.unwrap_or(self.need),
            queue_id: self.queue_id.clone(),
            source_gone: gone,
            source_gone_since: if gone {
                source_gone_since.or(self.source_gone_since)
            } else {
                None
            },
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        if !self.source.is_empty() {
            map.insert("source".into(), self.source.clone().into());
        }
        if self.fetch {
            map.insert("fetch".into(), Value::Bool(true));
        }
        if self.live {
            map.insert("live".into(), Value::Bool(true));
        }
        if MediaRelay::valid_tracks(&self.tracks) {
            map.insert(
                "tracks".into(),
                Value::Array(self.tracks.iter().map(RelayTrackSpec::to_json).collect()),
            );
        }
        if self.rate > 0 {
            map.insert("rate".into(), self.rate.into());
        }
        if self.need > 0 {
            map.insert("need".into(), self.need.into());
        }
        if !self.queue_id.is_empty() {
            map.insert("queueId".into(), self.queue_id.clone().into());
        }
        if self.source_gone {
            map.insert("sourceGone".into(), Value::Bool(true));
            if let Some(since) = &self.source_gone_since {
                map.insert("sourceGoneSince".into(), format_datetime(since).into());
            }
        }
        Value::Object(map)
    }

    /// Unknown kinds, a single byte track or too many make it one file.
    pub fn from_json<J: JsonObjectLike + ?Sized>(json: &J) -> MediaRelay {
        let Some(obj) = json.json_object() else {
            return MediaRelay::default();
        };
        let mut tracks: Vec<RelayTrackSpec> = Vec::new();
        let mut tracks_ok = false;
        if let Some(Value::Array(list)) = obj.get("tracks") {
            tracks_ok = true;
            for item in list {
                match RelayTrackSpec::from_json(item) {
                    Some(spec) => tracks.push(spec),
                    None => {
                        tracks_ok = false;
                        break;
                    }
                }
            }
            if tracks_ok && !MediaRelay::valid_tracks(&tracks) {
                tracks_ok = false;
            }
        }
        if !tracks_ok {
            tracks.clear();
        }
        let gone = is_true(obj, "sourceGone");
        MediaRelay {
            source: as_string(obj, "source"),
            fetch: is_true(obj, "fetch"),
            live: is_true(obj, "live"),
            tracks,
            rate: byte_rate_number(get(obj, "rate")),
            need: byte_rate_number(get(obj, "need")),
            queue_id: as_string(obj, "queueId"),
            source_gone: gone,
            source_gone_since: if gone {
                parse_datetime(get(obj, "sourceGoneSince"))
            } else {
                None
            },
        }
    }
}

/// A version range read leniently from a raw hello before it is parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtoRange {
    pub min: i64,
    pub max: i64,
}

/// The highest wire version both sides speak, or null when the ranges do not
/// meet. Uses this build's `RelayConstants::PROTO_MIN..PROTO_MAX`.
pub fn pick_proto(client_min: i64, client_max: i64) -> Option<i64> {
    pick_proto_with(client_min, client_max, proto_min(), proto_max())
}

/// [`pick_proto`] against an explicit server range.
pub fn pick_proto_with(
    client_min: i64,
    client_max: i64,
    server_min: i64,
    server_max: i64,
) -> Option<i64> {
    let hi = client_max.min(server_max);
    let lo = client_min.max(server_min);
    if hi >= lo { Some(hi) } else { None }
}

/// What this app can do (`hello.caps`, `members[].caps`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientCaps {
    pub source: bool,
    pub resolve: bool,
    pub jellyfin: bool,
}

impl ClientCaps {
    pub fn is_empty(&self) -> bool {
        !self.source && !self.resolve && !self.jellyfin
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        if self.source {
            map.insert("source".into(), Value::Bool(true));
        }
        if self.resolve {
            map.insert("resolve".into(), Value::Bool(true));
        }
        if self.jellyfin {
            map.insert("jellyfin".into(), Value::Bool(true));
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(json: &J) -> ClientCaps {
        let Some(obj) = json.json_object() else {
            return ClientCaps::default();
        };
        ClientCaps {
            source: is_true(obj, "source"),
            resolve: is_true(obj, "resolve"),
            jellyfin: is_true(obj, "jellyfin"),
        }
    }
}

/// The first frame of a `/sync` socket.
#[derive(Debug, Clone, PartialEq)]
pub struct HelloMessage {
    /// The client's highest wire version (`hello.proto`).
    pub proto: i64,
    /// The client's lowest wire version (`hello.protoMin`); defaults to
    /// `proto` when absent on the wire.
    pub proto_min: i64,
    pub secret: String,
    pub user: HelloUser,
    pub host_key: String,
    /// Per-install id ([`valid_client_id`]).
    pub client: String,
    pub seq: i64,
    pub app: String,
    pub platform: String,
    pub caps: ClientCaps,
    pub feed_after: Option<i64>,
}

impl Default for HelloMessage {
    fn default() -> Self {
        HelloMessage::new("", HelloUser::default())
    }
}

impl HelloMessage {
    pub fn new(secret: impl Into<String>, user: HelloUser) -> HelloMessage {
        HelloMessage {
            proto: proto_max(),
            proto_min: proto_min(),
            secret: secret.into(),
            user,
            host_key: String::new(),
            client: String::new(),
            seq: 0,
            app: String::new(),
            platform: String::new(),
            caps: ClientCaps::default(),
            feed_after: None,
        }
    }

    /// Applies the constructor rule for `protoMin`: `proto` when below this
    /// build's minimum, else the minimum.
    pub fn with_proto(proto: i64, secret: impl Into<String>, user: HelloUser) -> HelloMessage {
        let mut message = HelloMessage::new(secret, user);
        message.proto = proto;
        message.proto_min = if proto < proto_min() {
            proto
        } else {
            proto_min()
        };
        message
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "hello".into());
        map.insert("protoMin".into(), self.proto_min.into());
        map.insert("proto".into(), self.proto.into());
        map.insert("secret".into(), self.secret.clone().into());
        map.insert("user".into(), self.user.to_json());
        // A proto 15 server requires it so it can answer with its own
        // "proto mismatch" instead of a parse error.
        map.insert("media".into(), Value::Object(Map::new()));
        if !self.host_key.is_empty() {
            map.insert("hostKey".into(), self.host_key.clone().into());
        }
        if !self.client.is_empty() {
            map.insert("client".into(), self.client.clone().into());
        }
        if self.seq != 0 {
            map.insert("seq".into(), self.seq.into());
        }
        if !self.app.is_empty() {
            map.insert("app".into(), self.app.clone().into());
        }
        if !self.platform.is_empty() {
            map.insert("platform".into(), self.platform.clone().into());
        }
        if !self.caps.is_empty() {
            map.insert("caps".into(), self.caps.to_json());
        }
        if let Some(feed_after) = self.feed_after {
            map.insert("feedAfter".into(), feed_after.into());
        }
        Value::Object(map)
    }

    /// The client's version range read leniently from a raw hello, before
    /// [`HelloMessage::from_json`]: a hello of another version may not parse.
    pub fn proto_range_of<J: JsonObjectLike + ?Sized>(json: &J) -> Option<ProtoRange> {
        let obj = json.json_object()?;
        let max = finite_number_to_i64(get(obj, "proto"))?;
        let min = match finite_number_to_i64(get(obj, "protoMin")) {
            Some(min) if min <= max => min,
            _ => max,
        };
        Some(ProtoRange { min, max })
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<HelloMessage, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a hello message"))?;
        if string_value(get(obj, "t")) != Some("hello") {
            return Err(protocol_error("not a hello message"));
        }
        let user_value = get(obj, "user");
        if user_value.as_object().is_none() {
            return Err(protocol_error("hello missing user"));
        }
        let client_value = get(obj, "client");
        let client = if client_value.is_null() {
            String::new()
        } else if let Some(client) = string_value(client_value) {
            if !client.is_empty() && !valid_client_id(client) {
                return Err(protocol_error("bad client id"));
            }
            client.to_owned()
        } else {
            return Err(protocol_error("bad client id"));
        };
        let proto = finite_int_with(get(obj, "proto"), "proto", proto_max())?;
        let proto_min = finite_int_with(get(obj, "protoMin"), "protoMin", proto)?;
        let secret = as_string(obj, "secret");
        let user = HelloUser::from_json(user_value)?;
        let host_key = as_string(obj, "hostKey");
        let seq = finite_int(get(obj, "seq"), "seq")?;
        let app = short_text(get(obj, "app"), 32);
        let platform = short_text(get(obj, "platform"), 16);
        let caps = ClientCaps::from_json(get(obj, "caps"));
        let feed_after_value = get(obj, "feedAfter");
        let feed_after = if feed_after_value.is_null() {
            None
        } else {
            Some(finite_int(feed_after_value, "feedAfter")?)
        };
        Ok(HelloMessage {
            proto,
            proto_min,
            secret,
            user,
            host_key,
            client,
            seq,
            app,
            platform,
            caps,
            feed_after,
        })
    }
}

// ---------------------------------------------------------------------------
// Server side messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct SyncState {
    pub position: f64,
    pub paused: bool,
    pub media_id: i64,
    pub server_time: DateTime<Utc>,
}

impl Default for SyncState {
    fn default() -> Self {
        SyncState {
            position: 0.0,
            paused: true,
            media_id: 0,
            server_time: DateTime::<Utc>::UNIX_EPOCH,
        }
    }
}

impl SyncState {
    pub fn new(
        position: f64,
        paused: bool,
        media_id: i64,
        server_time: DateTime<Utc>,
    ) -> SyncState {
        SyncState {
            position,
            paused,
            media_id,
            server_time,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("position".into(), self.position.into());
        map.insert("paused".into(), Value::Bool(self.paused));
        map.insert("mediaId".into(), self.media_id.into());
        map.insert(
            "serverTime".into(),
            format_datetime(&self.server_time).into(),
        );
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(json: &J) -> Result<SyncState, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a sync state"))?;
        let position = finite_double(get(obj, "position"), "position")?;
        let paused = as_bool(obj, "paused", true);
        let media_id = finite_int(get(obj, "mediaId"), "mediaId")?;
        let server_time = parse_datetime(get(obj, "serverTime")).unwrap_or_else(Utc::now);
        Ok(SyncState {
            position,
            paused,
            media_id,
            server_time,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WelcomeMessage {
    pub anime_flow: Option<String>,
    pub token: String,
    pub member_id: String,
    pub media_url: Option<String>,
    /// This member's `/j/...` URL for the current Jellyfin media when the
    /// server can relay it (`state.relay`); private like `token`.
    pub relay_url: Option<String>,
    pub state: Option<Map<String, Value>>,
    /// The wire version of this connection ([`pick_proto`]).
    pub proto: i64,
    /// The hello took over this client's member.
    pub resumed: bool,
    /// Random per server boot.
    pub instance: String,
    /// Seconds a `gone` member is kept.
    pub grace: i64,
    /// Feed lines after `hello.feedAfter`, oldest first, each `replayed`.
    pub feed: Vec<FeedMessage>,
}

impl Default for WelcomeMessage {
    fn default() -> Self {
        WelcomeMessage::new("")
    }
}

impl WelcomeMessage {
    pub fn new(token: impl Into<String>) -> WelcomeMessage {
        WelcomeMessage {
            anime_flow: None,
            token: token.into(),
            member_id: String::new(),
            media_url: None,
            relay_url: None,
            state: None,
            proto: proto_max(),
            resumed: false,
            instance: String::new(),
            grace: const_i64(RelayConstants::GRACE_SECS),
            feed: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "welcome".into());
        if let Some(url) = &self.anime_flow {
            map.insert("animeFlow".into(), url.clone().into());
        }
        map.insert("proto".into(), self.proto.into());
        map.insert("token".into(), self.token.clone().into());
        map.insert("memberId".into(), self.member_id.clone().into());
        map.insert("resumed".into(), Value::Bool(self.resumed));
        map.insert("instance".into(), self.instance.clone().into());
        map.insert("grace".into(), self.grace.into());
        if let Some(media_url) = &self.media_url {
            map.insert("mediaUrl".into(), media_url.clone().into());
        }
        if let Some(relay_url) = &self.relay_url {
            map.insert("relayUrl".into(), relay_url.clone().into());
        }
        if let Some(state) = &self.state {
            map.insert("state".into(), Value::Object(state.clone()));
        }
        if !self.feed.is_empty() {
            map.insert(
                "feed".into(),
                Value::Array(self.feed.iter().map(FeedMessage::to_json).collect()),
            );
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<WelcomeMessage, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a welcome message"))?;
        if string_value(get(obj, "t")) != Some("welcome") {
            return Err(protocol_error("not a welcome message"));
        }
        let state_value = get(obj, "state");
        let feed_value = get(obj, "feed");
        let token = as_string(obj, "token");
        let member_id = as_string(obj, "memberId");
        let media_url = opt_string(obj, "mediaUrl");
        let relay_url = opt_string(obj, "relayUrl");
        let state = state_value.as_object().cloned();
        let proto = finite_int(get(obj, "proto"), "proto")?;
        let resumed = is_true(obj, "resumed");
        let instance = as_string(obj, "instance");
        let grace = finite_int(get(obj, "grace"), "grace")?;
        let mut feed = Vec::new();
        if let Value::Array(list) = feed_value {
            for item in list {
                if item
                    .as_object()
                    .is_some_and(|item_obj| string_value(get(item_obj, "t")) == Some("feed"))
                {
                    feed.push(FeedMessage::from_json(item)?);
                }
            }
        }
        Ok(WelcomeMessage {
            anime_flow: opt_string(obj, "animeFlow"),
            token,
            member_id,
            media_url,
            relay_url,
            state,
            proto,
            resumed,
            instance,
            grace,
            feed,
        })
    }
}

/// Error codes of `err.code` (PROTOCOL.md "Errors").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrCode {
    /// No common wire version: `min`/`max`/`server` say the server's.
    Version,
    /// Wrong `hello.secret`.
    Secret,
    /// Understood but refused.
    Rejected,
    /// Malformed.
    Bad,
    /// Another hello with this client id took the member over.
    Replaced,
    /// This hello is older (`hello.seq`) than the member's current one.
    Stale,
    /// Not allowed for this member.
    Forbidden,
    /// Over a rate limit (reserved).
    Rate,
    /// A list is full.
    Full,
}

impl ErrCode {
    pub const ALL: [ErrCode; 9] = [
        ErrCode::Version,
        ErrCode::Secret,
        ErrCode::Rejected,
        ErrCode::Bad,
        ErrCode::Replaced,
        ErrCode::Stale,
        ErrCode::Forbidden,
        ErrCode::Rate,
        ErrCode::Full,
    ];

    pub fn as_str(&self) -> &'static str {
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

    pub fn parse_str(value: &str) -> Option<ErrCode> {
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

    pub fn parse(value: &Value) -> Option<ErrCode> {
        ErrCode::parse_str(value.as_str()?)
    }
}

impl fmt::Display for ErrCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Close codes of the server's sockets (PROTOCOL.md "Close codes").
pub struct CloseCodes;

impl CloseCodes {
    /// Relay channel: not (or no longer) the source.
    pub const RELAY_NOT_SOURCE: u16 = 4001;
    /// Relay channel: its `info` differs from the media's first one.
    pub const RELAY_OTHER_MEDIA: u16 = 4002;
    /// Relay channel: a newer channel for the same relay replaced it.
    pub const RELAY_REPLACED: u16 = 4003;
    /// `/sync`: refused at hello, `err` `version`.
    pub const VERSION: u16 = 4010;
    /// `/sync`: refused at hello, `err` `secret`.
    pub const SECRET: u16 = 4011;
    /// `/sync`: refused at hello, `err` `rejected` or `bad`.
    pub const REFUSED: u16 = 4012;
    /// `/sync`: another hello took the member over (`err` `replaced`).
    pub const REPLACED: u16 = 4013;
    /// `/sync`: an older hello than the member's (`err` `stale`).
    pub const STALE: u16 = 4014;
    /// `/sync`: no frame for the silence limit; the member is `gone`.
    pub const SILENT: u16 = 4015;
    /// `/sync`: the hosting app stopped sharing its server.
    pub const CLOSED: u16 = 4016;
    /// `/sync`: the member left (`bye`, or grace over).
    pub const LEFT: u16 = 1000;
}

/// Server to client: `{"t":"err","code":..., "message":..., "for":...}`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorFrame {
    pub code: Option<ErrCode>,
    pub message: String,
    pub for_type: Option<String>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub server: Option<String>,
}

impl ErrorFrame {
    pub fn new(code: Option<ErrCode>, message: impl Into<String>) -> ErrorFrame {
        ErrorFrame {
            code,
            message: message.into(),
            for_type: None,
            min: None,
            max: None,
            server: None,
        }
    }

    /// The stable refusal of a hello whose versions do not meet ours.
    pub fn version(got: i64, server: impl Into<String>) -> ErrorFrame {
        let min = proto_min();
        let max = proto_max();
        ErrorFrame {
            code: Some(ErrCode::Version),
            message: format!("proto mismatch: got {got}, want {min}..{max}"),
            for_type: Some("hello".to_owned()),
            min: Some(min),
            max: Some(max),
            server: Some(server.into()),
        }
    }

    /// Convenience builder for an `err` `bad` frame.
    pub fn bad(for_type: Option<&str>, message: impl Into<String>) -> ErrorFrame {
        ErrorFrame {
            code: Some(ErrCode::Bad),
            message: message.into(),
            for_type: for_type.map(str::to_owned),
            min: None,
            max: None,
            server: None,
        }
    }

    /// Convenience builder for an `err` `rejected` frame.
    pub fn rejected(for_type: Option<&str>, message: impl Into<String>) -> ErrorFrame {
        ErrorFrame {
            code: Some(ErrCode::Rejected),
            message: message.into(),
            for_type: for_type.map(str::to_owned),
            min: None,
            max: None,
            server: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "err".into());
        if let Some(code) = self.code {
            map.insert("code".into(), code.as_str().into());
        }
        map.insert("message".into(), self.message.clone().into());
        if let Some(for_type) = &self.for_type {
            map.insert("for".into(), for_type.clone().into());
        }
        if let Some(min) = self.min {
            map.insert("min".into(), min.into());
        }
        if let Some(max) = self.max {
            map.insert("max".into(), max.into());
        }
        if let Some(server) = &self.server {
            map.insert("server".into(), server.clone().into());
        }
        Value::Object(map)
    }

    /// A proto 15 server's `err` has no `code`.
    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<ErrorFrame, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not an err frame"))?;
        if string_value(get(obj, "t")) != Some("err") {
            return Err(protocol_error("not an err frame"));
        }
        Ok(ErrorFrame {
            code: ErrCode::parse(get(obj, "code")),
            message: as_string(obj, "message"),
            for_type: opt_string(obj, "for"),
            min: finite_number_to_i64(get(obj, "min")),
            max: finite_number_to_i64(get(obj, "max")),
            server: opt_string(obj, "server"),
        })
    }
}

// ---------------------------------------------------------------------------
// Client to server intents and messages
// ---------------------------------------------------------------------------

/// Client to server: set `target` (`away` anyone may, `in` only oneself).
#[derive(Debug, Clone, PartialEq)]
pub struct PresenceIntent {
    pub target: String,
    /// `Presence::Watching` (`in`) or `Presence::Away`.
    pub state: Presence,
    pub reason: PresenceReason,
}

impl Default for PresenceIntent {
    fn default() -> Self {
        PresenceIntent {
            target: String::new(),
            state: Presence::Watching,
            reason: PresenceReason::Manual,
        }
    }
}

impl PresenceIntent {
    pub fn new(state: Presence, reason: PresenceReason) -> PresenceIntent {
        PresenceIntent {
            target: String::new(),
            state,
            reason,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "presence".into());
        if !self.target.is_empty() {
            map.insert("target".into(), self.target.clone().into());
        }
        map.insert("state".into(), presence_wire(&self.state).into());
        map.insert("reason".into(), presence_reason_name(&self.reason).into());
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<PresenceIntent, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a presence intent"))?;
        if string_value(get(obj, "t")) != Some("presence") {
            return Err(protocol_error("not a presence intent"));
        }
        let state = parse_presence(get(obj, "state"))
            .ok_or_else(|| protocol_error("presence state must be in or away"))?;
        if !matches!(state, Presence::Watching | Presence::Away) {
            return Err(protocol_error("presence state must be in or away"));
        }
        Ok(PresenceIntent {
            target: as_string(obj, "target"),
            state,
            reason: parse_presence_reason(get(obj, "reason")),
        })
    }
}

/// Client to server: leave now (the Leave button, the app closing).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ByeMessage;

impl ByeMessage {
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "bye".into());
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<ByeMessage, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a bye message"))?;
        if string_value(get(obj, "t")) != Some("bye") {
            return Err(protocol_error("not a bye message"));
        }
        Ok(ByeMessage)
    }
}

/// Client to server: poke `target` (a member id).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NudgeIntent {
    pub target: String,
}

impl NudgeIntent {
    pub fn new(target: impl Into<String>) -> NudgeIntent {
        NudgeIntent {
            target: target.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "nudge".into());
        map.insert("target".into(), self.target.clone().into());
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<NudgeIntent, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a nudge intent"))?;
        if string_value(get(obj, "t")) != Some("nudge") {
            return Err(protocol_error("not a nudge intent"));
        }
        Ok(NudgeIntent {
            target: as_string(obj, "target"),
        })
    }
}

/// Server to the nudged member: who poked it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NudgeNotice {
    pub from: String,
    pub name: String,
}

impl NudgeNotice {
    pub fn new(from: impl Into<String>, name: impl Into<String>) -> NudgeNotice {
        NudgeNotice {
            from: from.into(),
            name: name.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "nudge".into());
        map.insert("from".into(), self.from.clone().into());
        map.insert("name".into(), self.name.clone().into());
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<NudgeNotice, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a nudge notice"))?;
        if string_value(get(obj, "t")) != Some("nudge") {
            return Err(protocol_error("not a nudge notice"));
        }
        Ok(NudgeNotice {
            from: as_string(obj, "from"),
            name: as_string(obj, "name"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyIntent {
    pub ready: bool,
    pub source: String,
}

impl Default for ReadyIntent {
    fn default() -> Self {
        ReadyIntent {
            ready: false,
            source: "manual".to_owned(),
        }
    }
}

impl ReadyIntent {
    pub fn new(ready: bool) -> ReadyIntent {
        ReadyIntent {
            ready,
            source: "manual".to_owned(),
        }
    }

    pub fn with_source(ready: bool, source: impl Into<String>) -> ReadyIntent {
        ReadyIntent {
            ready,
            source: source.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "ready".into());
        map.insert("ready".into(), Value::Bool(self.ready));
        map.insert("source".into(), self.source.clone().into());
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<ReadyIntent, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a ready intent"))?;
        if string_value(get(obj, "t")) != Some("ready") {
            return Err(protocol_error("not a ready intent"));
        }
        let source_value = get(obj, "source");
        let source = if source_value.is_null() {
            "manual".to_owned()
        } else {
            string_value(source_value).unwrap_or("manual").to_owned()
        };
        Ok(ReadyIntent {
            ready: as_bool(obj, "ready", false),
            source,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForceIntent {
    pub target: String,
    pub ready: bool,
}

impl ForceIntent {
    pub fn new(target: impl Into<String>, ready: bool) -> ForceIntent {
        ForceIntent {
            target: target.into(),
            ready,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "force".into());
        map.insert("target".into(), self.target.clone().into());
        map.insert("ready".into(), Value::Bool(self.ready));
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<ForceIntent, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a force intent"))?;
        if string_value(get(obj, "t")) != Some("force") {
            return Err(protocol_error("not a force intent"));
        }
        Ok(ForceIntent {
            target: as_string(obj, "target"),
            ready: as_bool(obj, "ready", false),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SeekIntent {
    pub position: f64,
    /// Client-chosen, increasing per connection; echoed in `state.seekSeq`.
    pub seq: i64,
}

impl SeekIntent {
    pub fn new(position: f64, seq: i64) -> SeekIntent {
        SeekIntent { position, seq }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "seek".into());
        map.insert("position".into(), self.position.into());
        if self.seq != 0 {
            map.insert("seq".into(), self.seq.into());
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<SeekIntent, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a seek intent"))?;
        if string_value(get(obj, "t")) != Some("seek") {
            return Err(protocol_error("not a seek intent"));
        }
        Ok(SeekIntent {
            position: finite_double(get(obj, "position"), "position")?,
            seq: finite_int(get(obj, "seq"), "seq")?,
        })
    }
}

/// `swap.restore`: what played before the server restarted, offered back by
/// an app that still holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct SwapRestore {
    pub position: f64,
    pub transport: String,
}

impl Default for SwapRestore {
    fn default() -> Self {
        SwapRestore {
            position: 0.0,
            transport: "held".to_owned(),
        }
    }
}

impl SwapRestore {
    pub fn new(position: f64, transport: impl Into<String>) -> SwapRestore {
        SwapRestore {
            position,
            transport: transport.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("position".into(), self.position.into());
        map.insert("transport".into(), self.transport.clone().into());
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        j: &J,
    ) -> Result<Option<SwapRestore>, ProtocolException> {
        let Some(obj) = j.json_object() else {
            return Ok(None);
        };
        let transport = match string_value(get(obj, "transport")) {
            Some("playing") => "playing",
            Some("finished") => "finished",
            _ => "held",
        };
        Ok(Some(SwapRestore {
            position: finite_double(get(obj, "position"), "restore.position")?,
            transport: transport.to_owned(),
        }))
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SwapIntent {
    pub media: HelloMedia,
    pub queue_id: Option<String>,
    /// Opaque fallback for a simultaneous member relay (f_ file or l_ link).
    pub queue_key: Option<String>,
    pub restore: Option<SwapRestore>,
}

impl SwapIntent {
    pub fn new(media: HelloMedia) -> SwapIntent {
        SwapIntent {
            media,
            queue_id: None,
            queue_key: None,
            restore: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "swap".into());
        map.insert("media".into(), self.media.to_json());
        if let Some(queue_id) = &self.queue_id {
            map.insert("queueId".into(), queue_id.clone().into());
        }
        if let Some(key) = &self.queue_key {
            map.insert("queueKey".into(), key.clone().into());
        }
        if let Some(restore) = &self.restore {
            map.insert("restore".into(), restore.to_json());
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<SwapIntent, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a swap intent"))?;
        if string_value(get(obj, "t")) != Some("swap") {
            return Err(protocol_error("not a swap intent"));
        }
        let media_value = get(obj, "media");
        if media_value.as_object().is_none() {
            return Err(protocol_error("swap missing media"));
        }
        let media = HelloMedia::from_json(media_value)?;
        let queue_id = match string_value(get(obj, "queueId")) {
            Some(id) if !id.is_empty() => Some(id.to_owned()),
            _ => None,
        };
        let restore = SwapRestore::from_json(get(obj, "restore"))?;
        Ok(SwapIntent {
            media,
            queue_key: string_value(get(obj, "queueKey")).map(str::to_owned),
            queue_id,
            restore,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReportMessage {
    pub edge: f64,
    pub from: f64,
    pub position: f64,
    pub buffered: f64,
    pub event_id: i64,
    /// Length of the open media in seconds, 0 while unknown.
    pub duration: f64,
    /// The `mediaId` the client has open; `duration` belongs to it.
    pub media_id: i64,
    /// Jellyfin access by `ServerId`: true = own account, false = relay.
    pub jf: Option<BTreeMap<String, bool>>,
    /// Why the player cannot open `media_id`; empty while it can.
    pub error: String,
}

impl ReportMessage {
    pub fn new(position: f64, buffered: f64, event_id: i64) -> ReportMessage {
        ReportMessage {
            edge: Default::default(),
            from: Default::default(),
            position,
            buffered,
            event_id,
            duration: 0.0,
            media_id: 0,
            jf: None,
            error: String::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "report".into());
        if self.edge > 0. {
            map.insert("edge".into(), self.edge.into());
        }
        if self.from > 0. {
            map.insert("from".into(), self.from.into());
        }
        map.insert("position".into(), self.position.into());
        map.insert("buffered".into(), self.buffered.into());
        map.insert("eventId".into(), self.event_id.into());
        if self.duration > 0.0 {
            map.insert("duration".into(), self.duration.into());
        }
        if self.media_id != 0 {
            map.insert("mediaId".into(), self.media_id.into());
        }
        if let Some(jf) = &self.jf {
            map.insert("jf".into(), jf_to_value(jf));
        }
        if !self.error.is_empty() {
            map.insert("error".into(), self.error.clone().into());
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<ReportMessage, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a report"))?;
        if string_value(get(obj, "t")) != Some("report") {
            return Err(protocol_error("not a report"));
        }
        Ok(ReportMessage {
            edge: finite_double(get(obj, "edge"), "edge")?,
            from: finite_double(get(obj, "from"), "from")?,
            position: finite_double(get(obj, "position"), "position")?,
            buffered: finite_double(get(obj, "buffered"), "buffered")?,
            event_id: finite_int(get(obj, "eventId"), "eventId")?,
            duration: finite_double(get(obj, "duration"), "duration")?,
            media_id: finite_int(get(obj, "mediaId"), "mediaId")?,
            jf: jf_access_from_json(get(obj, "jf")),
            error: member_error_from_json(get(obj, "error")),
        })
    }
}

/// Clock probe: the client sends its own clock in `client_ms`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PingMessage {
    pub client_ms: i64,
}

impl PingMessage {
    pub fn new(client_ms: i64) -> PingMessage {
        PingMessage { client_ms }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "ping".into());
        map.insert("c".into(), self.client_ms.into());
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<PingMessage, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a ping"))?;
        if string_value(get(obj, "t")) != Some("ping") {
            return Err(protocol_error("not a ping"));
        }
        Ok(PingMessage {
            client_ms: finite_int(get(obj, "c"), "c")?,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PongMessage {
    pub client_ms: i64,
    pub server_ms: i64,
}

impl PongMessage {
    pub fn new(client_ms: i64, server_ms: i64) -> PongMessage {
        PongMessage {
            client_ms,
            server_ms,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "pong".into());
        map.insert("c".into(), self.client_ms.into());
        map.insert("s".into(), self.server_ms.into());
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<PongMessage, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a pong"))?;
        if string_value(get(obj, "t")) != Some("pong") {
            return Err(protocol_error("not a pong"));
        }
        Ok(PongMessage {
            client_ms: finite_int(get(obj, "c"), "c")?,
            server_ms: finite_int(get(obj, "s"), "s")?,
        })
    }
}

/// A chat line. The client sends only `text`; the server's broadcast adds
/// `from` (and `fromId` when non-empty), which the optional fields carry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatMessage {
    pub text: String,
    pub from: Option<String>,
    pub from_id: Option<String>,
}

impl ChatMessage {
    pub fn new(text: impl Into<String>) -> ChatMessage {
        ChatMessage {
            text: text.into(),
            from: None,
            from_id: None,
        }
    }

    /// A server broadcast: text with the sender's name and member id.
    pub fn broadcast(
        text: impl Into<String>,
        from: impl Into<String>,
        from_id: impl Into<String>,
    ) -> ChatMessage {
        ChatMessage {
            text: text.into(),
            from: Some(from.into()),
            from_id: Some(from_id.into()),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "chat".into());
        map.insert("text".into(), self.text.clone().into());
        if let Some(from) = &self.from {
            map.insert("from".into(), from.clone().into());
        }
        if let Some(from_id) = self.from_id.as_deref().filter(|id| !id.is_empty()) {
            map.insert("fromId".into(), from_id.to_owned().into());
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<ChatMessage, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a chat message"))?;
        if string_value(get(obj, "t")) != Some("chat") {
            return Err(protocol_error("not a chat message"));
        }
        Ok(ChatMessage {
            text: as_string(obj, "text"),
            from: opt_string(obj, "from"),
            from_id: opt_string(obj, "fromId"),
        })
    }
}

/// Cuts a chat line to `RelayConstants::MAX_CHAT_LENGTH` characters (the
/// server's broadcast rule; no trimming).
pub fn clean_chat_text(text: &str) -> String {
    cut_chars(text, const_i64(RelayConstants::MAX_CHAT_LENGTH))
}

/// Whether a base64 avatar string exceeds `RelayConstants::MAX_AVATAR_BYTES`.
pub fn avatar_too_large(avatar: &str) -> bool {
    char_len(avatar) > const_i64(RelayConstants::MAX_AVATAR_BYTES)
}

/// Changes this member's name and/or picture mid-session. Null fields stay as
/// they are; an empty `avatar` removes the picture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileIntent {
    pub color: Option<String>,
    pub name: Option<String>,
    pub avatar: Option<String>,
}

impl ProfileIntent {
    pub fn new(name: Option<String>, avatar: Option<String>) -> ProfileIntent {
        ProfileIntent {
            name,
            avatar,
            color: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "profile".into());
        if let Some(c) = &self.color {
            map.insert("color".into(), c.clone().into());
        }
        if let Some(name) = &self.name {
            map.insert("name".into(), name.clone().into());
        }
        if let Some(avatar) = &self.avatar {
            map.insert("avatar".into(), avatar.clone().into());
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<ProfileIntent, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a profile intent"))?;
        if string_value(get(obj, "t")) != Some("profile") {
            return Err(protocol_error("not a profile intent"));
        }
        Ok(ProfileIntent {
            color: obj
                .get("color")
                .filter(|v| !v.is_null())
                .map(|_| as_string(obj, "color")),
            name: opt_string(obj, "name"),
            avatar: opt_string(obj, "avatar"),
        })
    }
}

/// Cover art for the current media: base64 picture bytes; null = none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtMessage {
    pub media_id: i64,
    pub poster: Option<String>,
    pub banner: Option<String>,
}

impl ArtMessage {
    pub fn new(media_id: i64) -> ArtMessage {
        ArtMessage {
            media_id,
            poster: None,
            banner: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "art".into());
        map.insert("mediaId".into(), self.media_id.into());
        if let Some(poster) = &self.poster {
            map.insert("poster".into(), poster.clone().into());
        }
        if let Some(banner) = &self.banner {
            map.insert("banner".into(), banner.clone().into());
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<ArtMessage, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not an art message"))?;
        if string_value(get(obj, "t")) != Some("art") {
            return Err(protocol_error("not an art message"));
        }
        Ok(ArtMessage {
            media_id: finite_int(get(obj, "mediaId"), "mediaId")?,
            poster: opt_string(obj, "poster"),
            banner: opt_string(obj, "banner"),
        })
    }
}

// ---------------------------------------------------------------------------
// State, members, feed
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct MemberView {
    pub id: String,
    pub name: String,
    /// Content hash of the member's picture, fetched at `/a/...`.
    pub avatar_hash: String,
    pub ready: bool,
    /// Counts for the ready gate now.
    pub in_set: bool,
    pub buffered: f64,
    pub presence: Presence,
    /// When it went `gone`; null otherwise.
    pub gone_since: Option<DateTime<Utc>>,
    /// Last `report.jf` of this member; empty when never reported.
    pub jf: BTreeMap<String, bool>,
    /// The hosting app's own member (sent the server's host key).
    pub host: bool,
    /// Why its player cannot open the current media; empty while it can.
    pub error: String,
    /// Bytes per second the server sent this member lately; 0 when none.
    pub rate: i64,
    /// Its app version (`hello.app`); empty when it sent none.
    pub app: String,
    /// What its app can do (`hello.caps`).
    pub caps: ClientCaps,
}

impl Default for MemberView {
    fn default() -> Self {
        MemberView {
            id: String::new(),
            name: String::new(),
            avatar_hash: String::new(),
            ready: false,
            in_set: false,
            buffered: 0.0,
            presence: Presence::Watching,
            gone_since: None,
            jf: BTreeMap::new(),
            host: false,
            error: String::new(),
            rate: 0,
            app: String::new(),
            caps: ClientCaps::default(),
        }
    }
}

impl MemberView {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        ready: bool,
        in_set: bool,
        buffered: f64,
    ) -> MemberView {
        MemberView {
            id: id.into(),
            name: name.into(),
            ready,
            in_set,
            buffered,
            ..MemberView::default()
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(WireMember(self, None)).expect("member serializes to JSON")
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<MemberView, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a member view"))?;
        let presence = if get(obj, "goneSince").is_string() {
            Presence::Gone
        } else if matches!(get(obj, "presence").as_str(), Some("out" | "afk")) {
            Presence::Away
        } else if is_true(obj, "loading") {
            Presence::Joining
        } else {
            parse_presence(get(obj, "presence")).unwrap_or(Presence::Watching)
        };
        let gone_since = if matches!(presence, Presence::Gone) {
            parse_datetime(get(obj, "goneSince"))
        } else {
            None
        };
        Ok(MemberView {
            id: as_string(obj, "id"),
            name: as_string(obj, "name"),
            avatar_hash: as_string(obj, "avatarHash"),
            ready: as_bool(obj, "ready", false),
            in_set: as_bool(obj, "inSet", false),
            buffered: finite_double(get(obj, "buffered"), "buffered")?,
            presence,
            gone_since,
            jf: jf_access_from_json(get(obj, "jf")).unwrap_or_default(),
            host: is_true(obj, "host"),
            error: member_error_from_json(get(obj, "error")),
            rate: byte_rate_number(get(obj, "rate")),
            app: short_text(get(obj, "app"), 32),
            caps: ClientCaps::from_json(get(obj, "caps")),
        })
    }
}

/// Why the server is HELD (`state.hold`), most pressing first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HoldReason {
    Joining,
    Ready,
    Buffer,
    Source,
    Start,
}

impl HoldReason {
    pub const ALL: [HoldReason; 5] = [
        HoldReason::Joining,
        HoldReason::Ready,
        HoldReason::Buffer,
        HoldReason::Source,
        HoldReason::Start,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            HoldReason::Joining => "joining",
            HoldReason::Ready => "ready",
            HoldReason::Buffer => "buffer",
            HoldReason::Source => "source",
            HoldReason::Start => "start",
        }
    }

    pub fn parse_str(value: &str) -> Option<HoldReason> {
        match value {
            "joining" => Some(HoldReason::Joining),
            "ready" => Some(HoldReason::Ready),
            "buffer" => Some(HoldReason::Buffer),
            "source" => Some(HoldReason::Source),
            "start" => Some(HoldReason::Start),
            _ => None,
        }
    }

    pub fn parse(value: &Value) -> Option<HoldReason> {
        HoldReason::parse_str(value.as_str()?)
    }
}

impl fmt::Display for HoldReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `state.hold`: present while `transport` is `held` with media up.
#[derive(Debug, Clone, PartialEq)]
pub struct HoldInfo {
    pub reason: HoldReason,
    pub members: Vec<String>,
    pub until: Option<DateTime<Utc>>,
}

impl Default for HoldInfo {
    fn default() -> Self {
        HoldInfo {
            reason: HoldReason::Start,
            members: Vec::new(),
            until: None,
        }
    }
}

impl HoldInfo {
    pub fn new(reason: HoldReason) -> HoldInfo {
        HoldInfo {
            reason,
            members: Vec::new(),
            until: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("reason".into(), self.reason.as_str().into());
        map.insert(
            "members".into(),
            Value::Array(
                self.members
                    .iter()
                    .map(|member| Value::String(member.clone()))
                    .collect(),
            ),
        );
        if let Some(until) = &self.until {
            map.insert("until".into(), format_datetime(until).into());
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(j: &J) -> Option<HoldInfo> {
        let obj = j.json_object()?;
        let reason = HoldReason::parse(get(obj, "reason"))?;
        let members = match get(obj, "members") {
            Value::Array(list) => list
                .iter()
                .filter_map(|item| string_value(item).map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        };
        let until = if get(obj, "until").is_null() {
            None
        } else {
            parse_datetime(get(obj, "until"))
        };
        Some(HoldInfo {
            reason,
            members,
            until,
        })
    }
}

/// `state.advance`: the shared countdown to Up next's first item.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueAdvance {
    pub id: String,
    pub at: DateTime<Utc>,
    pub secs: i64,
}

impl QueueAdvance {
    pub fn new(id: impl Into<String>, at: DateTime<Utc>, secs: i64) -> QueueAdvance {
        QueueAdvance {
            id: id.into(),
            at,
            secs,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".into(), self.id.clone().into());
        map.insert("at".into(), format_datetime(&self.at).into());
        map.insert("secs".into(), self.secs.into());
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(j: &J) -> Option<QueueAdvance> {
        let obj = j.json_object()?;
        let id = string_value(get(obj, "id"))?;
        let at = parse_datetime(get(obj, "at"))?;
        let secs = finite_number_to_i64(get(obj, "secs"))?;
        if secs < 0 {
            return None;
        }
        Some(QueueAdvance {
            id: id.to_owned(),
            at,
            secs,
        })
    }
}

/// `state.media.art`: hashes of the current media's pictures.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaArt {
    pub poster: Option<String>,
    pub banner: Option<String>,
}

impl MediaArt {
    pub fn new() -> MediaArt {
        MediaArt::default()
    }

    pub fn is_empty(&self) -> bool {
        self.poster.is_none() && self.banner.is_none()
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        if let Some(poster) = &self.poster {
            map.insert("poster".into(), poster.clone().into());
        }
        if let Some(banner) = &self.banner {
            map.insert("banner".into(), banner.clone().into());
        }
        Value::Object(map)
    }

    pub fn from_json(value: &Value) -> Option<MediaArt> {
        let obj = value.as_object()?;
        Some(MediaArt {
            poster: opt_string(obj, "poster"),
            banner: opt_string(obj, "banner"),
        })
    }
}

/// `state.media`: the swap's media plus `swapBy` and `art`.
///
/// Dart keeps `state.media` as a map built by `HelloMedia.toJson()` with
/// `swapBy`/`art` added; this typed view is a convenience for the server and
/// clients while [`StateBroadcast::media`] stays the raw wire map.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaView {
    pub media: HelloMedia,
    pub swap_by: Option<String>,
    pub art: Option<MediaArt>,
}

impl MediaView {
    pub fn new(media: HelloMedia) -> MediaView {
        MediaView {
            media,
            swap_by: None,
            art: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = match self.media.to_json() {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        if let Some(swap_by) = &self.swap_by {
            map.insert("swapBy".into(), swap_by.clone().into());
        }
        if let Some(art) = &self.art {
            map.insert("art".into(), art.to_json());
        }
        Value::Object(map)
    }

    pub fn from_json(value: &Value) -> Result<Option<MediaView>, ProtocolException> {
        let Some(obj) = value.as_object() else {
            return Ok(None);
        };
        let media = HelloMedia::from_json(value)?;
        let swap_by = opt_string(obj, "swapBy");
        let art = MediaArt::from_json(get(obj, "art"));
        Ok(Some(MediaView {
            media,
            swap_by,
            art,
        }))
    }
}

/// `state`: sent every second and on every change.
#[derive(Debug, Clone)]
pub struct StateBroadcast {
    pub group: Option<crate::transport_v17::GroupState>,
    pub event_id: i64,
    pub transport: String,
    pub position: f64,
    pub server_time: DateTime<Utc>,
    pub media_id: i64,
    pub media: Option<Map<String, Value>>,
    pub members: Vec<MemberView>,
    /// Member id and seq of the seek that made `event_id`; null otherwise.
    pub seek_by: Option<String>,
    pub seek_seq: Option<i64>,
    /// The server can relay the current Jellyfin media (`/j/...`).
    pub relay: bool,
    /// The server can relay Up next's first item the same way.
    pub relay_next: bool,
    /// Up next, in order; empty when nothing is queued.
    pub queue: Vec<QueueItem>,
    /// The queued item someone asked to play now; null when none.
    pub queue_play: Option<String>,
    /// Why it is held ([`HoldInfo`]); null unless `held` with media up.
    pub hold: Option<HoldInfo>,
    /// The shared countdown to Up next's first item; null when none runs.
    pub advance: Option<QueueAdvance>,
}

impl Default for StateBroadcast {
    fn default() -> Self {
        StateBroadcast {
            group: None,
            event_id: 0,
            transport: "held".to_owned(),
            position: 0.0,
            server_time: DateTime::<Utc>::UNIX_EPOCH,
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
        }
    }
}

// Serialize the final member shape directly. Group transport replaces
// legacy readiness fields and presence without mutating a JSON tree.
struct WireMember<'a>(
    &'a MemberView,
    Option<&'a crate::transport_v17::MemberState>,
);

impl serde::Serialize for WireMember<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        let m = self.0;
        map.serialize_entry("id", &m.id)?;
        map.serialize_entry("name", &m.name)?;
        if !m.avatar_hash.is_empty() {
            map.serialize_entry("avatarHash", &m.avatar_hash)?;
        }
        if let Some(view) = self.1 {
            map.serialize_entry("presence", &view.standing)?;
            if view.loading {
                map.serialize_entry("loading", &true)?;
            }
            if let Some(since) = view.since {
                map.serialize_entry("since", &since)?;
            }
            if let Some(color) = &view.color {
                map.serialize_entry("color", color)?;
            }
        } else {
            map.serialize_entry("ready", &m.ready)?;
            map.serialize_entry("inSet", &m.in_set)?;
            map.serialize_entry("presence", &presence_wire(&m.presence))?;
        }
        map.serialize_entry("buffered", &m.buffered)?;
        if matches!(m.presence, Presence::Gone)
            && let Some(since) = &m.gone_since
        {
            map.serialize_entry("goneSince", &format_datetime(since))?;
        }
        if !m.jf.is_empty() {
            map.serialize_entry("jf", &m.jf)?;
        }
        if m.host {
            map.serialize_entry("host", &true)?;
        }
        if !m.error.is_empty() {
            map.serialize_entry("error", &m.error)?;
        }
        if m.rate > 0 {
            map.serialize_entry("rate", &m.rate)?;
        }
        if !m.app.is_empty() {
            map.serialize_entry("app", &m.app)?;
        }
        if !m.caps.is_empty() {
            map.serialize_entry("caps", &m.caps)?;
        }
        map.end()
    }
}

struct WireMembers<'a>(&'a StateBroadcast);

impl serde::Serialize for WireMembers<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.members.iter().map(|member| {
            WireMember(
                member,
                self.0
                    .group
                    .as_ref()
                    .and_then(|g| g.members.get(&member.id)),
            )
        }))
    }
}

pub(crate) struct WireState<'a, Q>(pub &'a StateBroadcast, pub Option<Q>);

impl<Q: serde::Serialize> serde::Serialize for WireState<'_, Q> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let s = self.0;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("t", "state")?;
        map.serialize_entry("eventId", &s.event_id)?;
        map.serialize_entry("transport", &s.transport)?;
        map.serialize_entry("position", &s.position)?;
        map.serialize_entry("serverTime", &format_datetime(&s.server_time))?;
        map.serialize_entry("mediaId", &s.media_id)?;
        if let Some(media) = &s.media {
            map.serialize_entry("media", media)?;
        }
        map.serialize_entry("members", &WireMembers(s))?;
        if let Some(by) = &s.seek_by {
            map.serialize_entry("seekBy", by)?;
        }
        if let Some(seq) = s.seek_seq {
            map.serialize_entry("seekSeq", &seq)?;
        }
        if s.relay {
            map.serialize_entry("relay", &true)?;
        }
        if s.relay_next {
            map.serialize_entry("relayNext", &true)?;
        }
        if let Some(queue) = &self.1 {
            map.serialize_entry("queue", queue)?;
        }
        if let Some(play) = &s.queue_play {
            map.serialize_entry("queuePlay", play)?;
        }
        if let Some(group) = &s.group {
            // Share the existing v17 field and omission rules. Members
            // are handled above, so no member array is built here.
            let mut extra = Map::new();
            group.write(&mut extra);
            for (key, value) in extra {
                map.serialize_entry(&key, &value)?;
            }
        } else if let Some(hold) = &s.hold {
            map.serialize_entry("hold", hold)?;
        }
        if let Some(advance) = &s.advance {
            map.serialize_entry("advance", advance)?;
        }
        map.end()
    }
}

impl serde::Serialize for StateBroadcast {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        WireState(self, (!self.queue.is_empty()).then_some(&self.queue)).serialize(serializer)
    }
}

impl StateBroadcast {
    pub fn new(
        event_id: i64,
        transport: impl Into<String>,
        position: f64,
        server_time: DateTime<Utc>,
        media_id: i64,
        members: Vec<MemberView>,
    ) -> StateBroadcast {
        StateBroadcast {
            event_id,
            transport: transport.into(),
            position,
            server_time,
            media_id,
            members,
            ..StateBroadcast::default()
        }
    }

    /// Buffer an in-set member needs before playback can go on, at now.
    pub fn buffer_need(&self) -> f64 {
        self.buffer_need_at(Utc::now())
    }

    /// [`StateBroadcast::buffer_need`] at `now`: while playing the position
    /// has moved on since `server_time`.
    pub fn buffer_need_at(&self, now: DateTime<Utc>) -> f64 {
        if self.transport == "finished" {
            return 0.0;
        }
        let duration = self
            .media
            .as_ref()
            .and_then(|media| media.get("duration"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let full = RelayConstants::MIN_BUFFER_SECS;
        if duration <= 0.0 {
            return full;
        }
        let moved = if self.transport == "playing" {
            (now - self.server_time).num_milliseconds() as f64 / 1000.0
        } else {
            0.0
        };
        (duration - (self.position + moved) - RelayConstants::END_SLACK_SECS).clamp(0.0, full)
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("state serializes to JSON")
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<StateBroadcast, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a state broadcast"))?;
        if string_value(get(obj, "t")) != Some("state") {
            return Err(protocol_error("not a state broadcast"));
        }
        let event_id = finite_int(get(obj, "eventId"), "eventId")?;
        let transport = match string_value(get(obj, "transport")) {
            Some(transport) => transport.to_owned(),
            None => "held".to_owned(),
        };
        let position = finite_double(get(obj, "position"), "position")?;
        let server_time = parse_datetime(get(obj, "serverTime")).unwrap_or_else(Utc::now);
        let media_id = finite_int(get(obj, "mediaId"), "mediaId")?;
        let media = get(obj, "media").as_object().cloned();
        let mut members = Vec::new();
        if let Value::Array(list) = get(obj, "members") {
            for item in list {
                if item.as_object().is_some() {
                    members.push(MemberView::from_json(item)?);
                }
            }
        }
        let seek_by = opt_string(obj, "seekBy");
        let seek_seq = if get(obj, "seekSeq").is_null() {
            None
        } else {
            Some(finite_int(get(obj, "seekSeq"), "seekSeq")?)
        };
        let relay = as_bool(obj, "relay", false);
        let relay_next = is_true(obj, "relayNext");
        let mut queue = Vec::new();
        if let Value::Array(list) = get(obj, "queue") {
            for item in list {
                if let Some(queue_item) = QueueItem::from_json_value(item) {
                    queue.push(queue_item);
                }
            }
        }
        let queue_play = opt_string(obj, "queuePlay");
        let hold = HoldInfo::from_json(get(obj, "hold"));
        let advance = QueueAdvance::from_json(get(obj, "advance"));
        Ok(StateBroadcast {
            group: crate::transport_v17::GroupState::read(obj),
            event_id,
            transport,
            position,
            server_time,
            media_id,
            media,
            members,
            seek_by,
            seek_seq,
            relay,
            relay_next,
            queue,
            queue_play,
            hold,
            advance,
        })
    }
}

impl PartialEq for StateBroadcast {
    fn eq(&self, other: &Self) -> bool {
        self.event_id == other.event_id
            && self.transport == other.transport
            && self.position == other.position
            && self.server_time == other.server_time
            && self.media_id == other.media_id
            && self.media == other.media
            && self.members == other.members
            && self.seek_by == other.seek_by
            && self.seek_seq == other.seek_seq
            && self.relay == other.relay
            && self.relay_next == other.relay_next
            && self.queue.len() == other.queue.len()
            && self
                .queue
                .iter()
                .zip(&other.queue)
                .all(|(left, right)| left.to_json_value() == right.to_json_value())
            && self.queue_play == other.queue_play
            && self.hold == other.hold
            && self.advance == other.advance
    }
}

/// One line of the activity feed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FeedMessage {
    pub missed: i64,
    pub actor: String,
    pub action: String,
    pub target: Option<String>,
    pub reason: String,
    pub at: DateTime<Utc>,
    pub actor_id: String,
    pub target_id: String,
    pub seq: i64,
    pub replayed: bool,
}

impl FeedMessage {
    pub fn new(
        actor: impl Into<String>,
        action: impl Into<String>,
        at: DateTime<Utc>,
    ) -> FeedMessage {
        FeedMessage {
            actor: actor.into(),
            action: action.into(),
            at,
            ..FeedMessage::default()
        }
    }

    pub fn copy_with(&self, seq: Option<i64>, replayed: Option<bool>) -> FeedMessage {
        FeedMessage {
            missed: self.missed,
            actor: self.actor.clone(),
            action: self.action.clone(),
            target: self.target.clone(),
            reason: self.reason.clone(),
            at: self.at,
            actor_id: self.actor_id.clone(),
            target_id: self.target_id.clone(),
            seq: seq.unwrap_or(self.seq),
            replayed: replayed.unwrap_or(self.replayed),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "feed".into());
        if self.missed > 0 {
            map.insert("missed".into(), self.missed.into());
        }
        map.insert("seq".into(), self.seq.into());
        map.insert("actor".into(), self.actor.clone().into());
        if !self.actor_id.is_empty() {
            map.insert("actorId".into(), self.actor_id.clone().into());
        }
        map.insert("action".into(), self.action.clone().into());
        if let Some(target) = &self.target {
            map.insert("target".into(), target.clone().into());
        }
        if !self.target_id.is_empty() {
            map.insert("targetId".into(), self.target_id.clone().into());
        }
        map.insert("reason".into(), self.reason.clone().into());
        map.insert("at".into(), format_datetime(&self.at).into());
        if self.replayed {
            map.insert("replayed".into(), Value::Bool(true));
        }
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(
        json: &J,
    ) -> Result<FeedMessage, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not a feed message"))?;
        if string_value(get(obj, "t")) != Some("feed") {
            return Err(protocol_error("not a feed message"));
        }
        Ok(FeedMessage {
            missed: get(obj, "missed").as_i64().unwrap_or_default(),
            actor: as_string(obj, "actor"),
            action: as_string(obj, "action"),
            target: opt_string(obj, "target"),
            reason: as_string(obj, "reason"),
            at: parse_datetime(get(obj, "at")).unwrap_or_else(Utc::now),
            actor_id: as_string(obj, "actorId"),
            target_id: as_string(obj, "targetId"),
            seq: finite_int(get(obj, "seq"), "seq")?,
            replayed: is_true(obj, "replayed"),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncEvent {
    pub kind: String,
    pub position: f64,
    pub do_seek: bool,
    pub ignoring_on_the_fly: i64,
}

impl SyncEvent {
    pub fn new(kind: impl Into<String>, position: f64) -> SyncEvent {
        SyncEvent {
            kind: kind.into(),
            position,
            do_seek: false,
            ignoring_on_the_fly: 0,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("t".into(), "event".into());
        map.insert("kind".into(), self.kind.clone().into());
        map.insert("position".into(), self.position.into());
        map.insert("doSeek".into(), Value::Bool(self.do_seek));
        map.insert("ignoringOnTheFly".into(), self.ignoring_on_the_fly.into());
        Value::Object(map)
    }

    pub fn from_json<J: JsonObjectLike + ?Sized>(json: &J) -> Result<SyncEvent, ProtocolException> {
        let obj = json
            .json_object()
            .ok_or_else(|| protocol_error("not an event message"))?;
        if string_value(get(obj, "t")) != Some("event") {
            return Err(protocol_error("not an event message"));
        }
        Ok(SyncEvent {
            kind: as_string(obj, "kind"),
            position: finite_double(get(obj, "position"), "position")?,
            do_seek: as_bool(obj, "doSeek", false),
            ignoring_on_the_fly: finite_int(get(obj, "ignoringOnTheFly"), "ignoringOnTheFly")?,
        })
    }
}

// ---------------------------------------------------------------------------
// Frame dispatch
// ---------------------------------------------------------------------------

/// A parsed, validated client to server frame.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum ClientFrame {
    Captions(crate::captions::Captions),
    Transport(crate::transport_v17::Intent),
    Hello(HelloMessage),
    Ready(ReadyIntent),
    Force(ForceIntent),
    Seek(SeekIntent),
    Swap(SwapIntent),
    Report(ReportMessage),
    Ping(PingMessage),
    Chat(ChatMessage),
    Presence(PresenceIntent),
    Bye(ByeMessage),
    Nudge(NudgeIntent),
    Profile(ProfileIntent),
    Art(ArtMessage),
    Queue(QueueIntent),
}

/// Serialize the borrowed snapshot directly, without materializing a second
/// tree of cue arrays and strings for each broadcast or late join.
pub fn captions_json(captions: &crate::captions::Captions) -> String {
    #[derive(serde::Serialize)]
    #[serde(tag = "t", rename_all = "camelCase")]
    enum Frame<'a> {
        Captions(&'a crate::captions::Captions),
    }
    serde_json::to_string(&Frame::Captions(captions)).expect("plain caption fields serialize")
}

impl ClientFrame {
    pub fn to_json(&self) -> Value {
        match self {
            ClientFrame::Transport(intent) => serde_json::json!(intent),
            ClientFrame::Hello(message) => message.to_json(),
            ClientFrame::Ready(intent) => intent.to_json(),
            ClientFrame::Force(intent) => intent.to_json(),
            ClientFrame::Seek(intent) => intent.to_json(),
            ClientFrame::Swap(intent) => intent.to_json(),
            ClientFrame::Report(message) => message.to_json(),
            ClientFrame::Ping(message) => message.to_json(),
            ClientFrame::Captions(c) => {
                let mut frame = serde_json::json!(c);
                frame["t"] = "captions".into();
                frame
            }
            ClientFrame::Chat(message) => message.to_json(),
            ClientFrame::Presence(intent) => intent.to_json(),
            ClientFrame::Bye(message) => message.to_json(),
            ClientFrame::Nudge(intent) => intent.to_json(),
            ClientFrame::Profile(intent) => intent.to_json(),
            ClientFrame::Art(message) => message.to_json(),
            ClientFrame::Queue(intent) => intent.to_json_value(),
        }
    }
}

impl PartialEq for ClientFrame {
    fn eq(&self, other: &Self) -> bool {
        self.to_json() == other.to_json()
    }
}

/// A parsed server to client frame.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum ServerFrame {
    Welcome(WelcomeMessage),
    State(StateBroadcast),
    Feed(FeedMessage),
    Chat(ChatMessage),
    Nudge(NudgeNotice),
    Pong(PongMessage),
    Error(ErrorFrame),
}

impl ServerFrame {
    pub fn to_json(&self) -> Value {
        match self {
            ServerFrame::Welcome(message) => message.to_json(),
            ServerFrame::State(state) => state.to_json(),
            ServerFrame::Feed(feed) => feed.to_json(),
            ServerFrame::Chat(chat) => chat.to_json(),
            ServerFrame::Nudge(notice) => notice.to_json(),
            ServerFrame::Pong(pong) => pong.to_json(),
            ServerFrame::Error(err) => err.to_json(),
        }
    }
}

/// A structured frame failure mirroring [`ErrorFrame`]: `code`, the frame's
/// `t` (`for_type` -> wire `for`, when known) and the full wire `message`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameError {
    pub code: ErrCode,
    pub for_type: Option<String>,
    pub message: String,
}

impl FrameError {
    /// `bad` for a recognised frame whose payload failed validation; the
    /// message is `"bad message: <detail>"` like the server's handler.
    pub fn bad_message(for_type: Option<&str>, detail: impl AsRef<str>) -> FrameError {
        let detail = detail.as_ref();
        FrameError {
            code: ErrCode::Bad,
            for_type: for_type.map(str::to_owned),
            message: format!("bad message: {detail}"),
        }
    }

    /// `bad` for a hello that could not be parsed: `"bad hello: <detail>"`.
    pub fn bad_hello(detail: impl AsRef<str>) -> FrameError {
        let detail = detail.as_ref();
        FrameError {
            code: ErrCode::Bad,
            for_type: Some("hello".to_owned()),
            message: format!("bad hello: {detail}"),
        }
    }

    /// An understood but refused frame (`code` `rejected`).
    pub fn rejected(for_type: Option<&str>, message: impl Into<String>) -> FrameError {
        FrameError {
            code: ErrCode::Rejected,
            for_type: for_type.map(str::to_owned),
            message: message.into(),
        }
    }

    pub fn to_error_frame(&self) -> ErrorFrame {
        ErrorFrame {
            code: Some(self.code),
            message: self.message.clone(),
            for_type: self.for_type.clone(),
            min: None,
            max: None,
            server: None,
        }
    }

    pub fn to_json(&self) -> Value {
        self.to_error_frame().to_json()
    }
}

impl From<FrameError> for ErrorFrame {
    fn from(value: FrameError) -> Self {
        ErrorFrame {
            code: Some(value.code),
            message: value.message,
            for_type: value.for_type,
            min: None,
            max: None,
            server: None,
        }
    }
}

/// Outcome of parsing a frame: a typed frame, an ignored frame (not an
/// object, missing/unknown `t`, or unparsable JSON), or a refusal to answer
/// with `err`.
#[derive(Debug, Clone, PartialEq)]
pub enum ParseResult<T> {
    Frame(T),
    Ignored,
    Refused(FrameError),
}

/// Alias for the client frame parse outcome.
pub type ClientFrameParseResult = ParseResult<ClientFrame>;
/// Short alias for [`ClientFrameParseResult`].
pub type FrameParseResult = ParseResult<ClientFrame>;
/// The server frame parse outcome.
pub type ServerFrameParseResult = ParseResult<ServerFrame>;

impl<T> ParseResult<T> {
    pub fn is_ignored(&self) -> bool {
        matches!(self, ParseResult::Ignored)
    }

    pub fn frame(&self) -> Option<&T> {
        match self {
            ParseResult::Frame(frame) => Some(frame),
            _ => None,
        }
    }

    pub fn into_frame(self) -> Option<T> {
        match self {
            ParseResult::Frame(frame) => Some(frame),
            _ => None,
        }
    }

    pub fn error(&self) -> Option<&FrameError> {
        match self {
            ParseResult::Refused(err) => Some(err),
            _ => None,
        }
    }

    pub fn into_error(self) -> Option<FrameError> {
        match self {
            ParseResult::Refused(err) => Some(err),
            _ => None,
        }
    }

    pub fn into_error_frame(self) -> Option<ErrorFrame> {
        self.into_error().map(ErrorFrame::from)
    }
}

fn parse_known<T, U>(
    for_type: &str,
    parsed: Result<T, ProtocolException>,
    make: impl FnOnce(T) -> U,
) -> ParseResult<U> {
    match parsed {
        Ok(value) => ParseResult::Frame(make(value)),
        Err(err) => ParseResult::Refused(FrameError::bad_message(
            Some(for_type),
            exception_message(&err),
        )),
    }
}

/// Parses one decoded JSON value as a client to server frame.
///
/// Unknown/missing `t`, non-objects and unparsable structures are `Ignored`
/// (PROTOCOL.md: "unparsable or unknown frames are ignored silently").
/// Recognised frames that fail validation are `Refused` with `bad` (or
/// `rejected` for an avatar over the documented cap) and `for` set to the
/// frame's `t`. Stateless normalisation happens here too: member names are
/// cleaned ([`clean_member_name`]), chat text is cut to the chat limit and
/// client-sent `from`/`fromId` are dropped, avatar caps are enforced, and a
/// queue item's media gets the protocol finite-number/`media.ref` checks.
pub fn parse_client_frame(value: &Value) -> ClientFrameParseResult {
    let Some(obj) = value.as_object() else {
        return ParseResult::Ignored;
    };
    let Some(frame_type) = string_value(get(obj, "t")) else {
        return ParseResult::Ignored;
    };
    match frame_type {
        "hello" => match HelloMessage::from_json(value) {
            Ok(mut hello) => {
                if avatar_too_large(&hello.user.avatar) {
                    ParseResult::Refused(FrameError::rejected(
                        Some("hello"),
                        "rejected: avatar too large",
                    ))
                } else {
                    hello.user.name = clean_member_name(&hello.user.name);
                    ParseResult::Frame(ClientFrame::Hello(hello))
                }
            }
            Err(err) => ParseResult::Refused(FrameError::bad_hello(exception_message(&err))),
        },
        "play" | "pause" | "continue" | "presence" => {
            let mut normalized = value.clone();
            if frame_type == "presence" || frame_type == "continue" {
                normalized["target"] = as_string(obj, "target").into();
                normalized["resume"] = is_true(obj, "resume").into();
                normalized["reason"] = match get(obj, "reason").as_str() {
                    Some(reason @ ("minimised" | "closed" | "continue")) => reason.into(),
                    _ => Value::Null,
                };
            }
            match serde_json::from_value(normalized) {
                Ok(intent) => ParseResult::Frame(ClientFrame::Transport(intent)),
                Err(_) => ParseResult::Refused(FrameError::bad_message(
                    Some(frame_type),
                    "presence state must be in, brb, afk or out",
                )),
            }
        }
        "seek" => parse_known("seek", SeekIntent::from_json(value), ClientFrame::Seek),
        "swap" => parse_known("swap", SwapIntent::from_json(value), ClientFrame::Swap),
        "report" => parse_known(
            "report",
            ReportMessage::from_json(value),
            ClientFrame::Report,
        ),
        "ping" => parse_known("ping", PingMessage::from_json(value), ClientFrame::Ping),
        "captions" => match <crate::captions::Captions as serde::Deserialize>::deserialize(value) {
            Ok(c) if c.valid() => ParseResult::Frame(ClientFrame::Captions(c)),
            _ => ParseResult::Ignored,
        },
        "chat" => match ChatMessage::from_json(value) {
            Ok(mut chat) => {
                chat.text = clean_chat_text(&chat.text);
                // Client frames never carry a sender; the server uses the
                // viewer's name/fromId.
                chat.from = None;
                chat.from_id = None;
                ParseResult::Frame(ClientFrame::Chat(chat))
            }
            Err(err) => ParseResult::Refused(FrameError::bad_message(
                Some("chat"),
                exception_message(&err),
            )),
        },
        "bye" => parse_known("bye", ByeMessage::from_json(value), ClientFrame::Bye),
        "nudge" => parse_known("nudge", NudgeIntent::from_json(value), ClientFrame::Nudge),
        "profile" => match ProfileIntent::from_json(value) {
            Ok(mut profile) => {
                if profile.avatar.as_deref().is_some_and(avatar_too_large) {
                    ParseResult::Refused(FrameError::rejected(
                        Some("profile"),
                        "rejected: avatar too large",
                    ))
                } else {
                    if let Some(name) = profile.name.take() {
                        profile.name = Some(clean_member_name(&name));
                    }
                    ParseResult::Frame(ClientFrame::Profile(profile))
                }
            }
            Err(err) => ParseResult::Refused(FrameError::bad_message(
                Some("profile"),
                exception_message(&err),
            )),
        },
        "art" => parse_known("art", ArtMessage::from_json(value), ClientFrame::Art),
        "queue" => parse_queue_frame(value, obj),
        _ => ParseResult::Ignored,
    }
}

/// Validates the `media` object of a queue frame's item strictly, returning
/// the refusal for a non-finite number or oversized `media.ref`.
fn queue_media_error(media_value: Option<&Value>) -> Option<FrameError> {
    let media = media_value?;
    match HelloMedia::from_json(media) {
        Ok(_) => None,
        Err(err) => Some(FrameError::bad_message(
            Some("queue"),
            exception_message(&err),
        )),
    }
}

/// Parses a `queue` frame, keeping the protocol-layer media checks (finite
/// numbers, `media.ref` cap) and the `to` finite check explicit: the queue
/// module's lenient item reader would otherwise swallow them.
fn parse_queue_frame(value: &Value, obj: &Map<String, Value>) -> ClientFrameParseResult {
    let media_value = obj
        .get("item")
        .and_then(Value::as_object)
        .and_then(|item| item.get("media"))
        .filter(|media| media.is_object());
    match QueueIntent::from_json(value) {
        Ok(intent) => {
            if let Some(err) = queue_media_error(media_value) {
                return ParseResult::Refused(err);
            }
            if let Err(err) = finite_int(get(obj, "to"), "to") {
                return ParseResult::Refused(FrameError::bad_message(
                    Some("queue"),
                    exception_message(&err),
                ));
            }
            ParseResult::Frame(ClientFrame::Queue(intent))
        }
        Err(err) => {
            let message = exception_message(&err);
            if !matches!(message, "not a queue intent" | "unknown queue op")
                && let Some(media_err) = queue_media_error(media_value)
            {
                return ParseResult::Refused(media_err);
            }
            ParseResult::Refused(FrameError::bad_message(Some("queue"), message))
        }
    }
}

/// Parses one JSON text frame as a client to server frame. Invalid JSON and
/// non-objects are `Ignored`; numeric literals that overflow `f64` reach the
/// typed validation and produce the documented `must be finite` refusal.
pub fn parse_client_frame_str(text: &str) -> ClientFrameParseResult {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => parse_client_frame(&value),
        Err(_) => {
            let fixed = sanitize_non_finite_numbers(text);
            if fixed == text {
                return ParseResult::Ignored;
            }
            match serde_json::from_str::<Value>(&fixed) {
                Ok(value) => parse_client_frame(&value),
                Err(_) => ParseResult::Ignored,
            }
        }
    }
}

/// Parses one decoded JSON value as a server to client frame.
pub fn parse_server_frame(value: &Value) -> ServerFrameParseResult {
    let Some(obj) = value.as_object() else {
        return ParseResult::Ignored;
    };
    let Some(frame_type) = string_value(get(obj, "t")) else {
        return ParseResult::Ignored;
    };
    match frame_type {
        "welcome" => parse_known(
            "welcome",
            WelcomeMessage::from_json(value),
            ServerFrame::Welcome,
        ),
        "state" => parse_known(
            "state",
            StateBroadcast::from_json(value),
            ServerFrame::State,
        ),
        "feed" => parse_known("feed", FeedMessage::from_json(value), ServerFrame::Feed),
        "chat" => parse_known("chat", ChatMessage::from_json(value), ServerFrame::Chat),
        "nudge" => parse_known("nudge", NudgeNotice::from_json(value), ServerFrame::Nudge),
        "pong" => parse_known("pong", PongMessage::from_json(value), ServerFrame::Pong),
        "err" => parse_known("err", ErrorFrame::from_json(value), ServerFrame::Error),
        _ => ParseResult::Ignored,
    }
}

/// Parses one JSON text frame as a server to client frame.
pub fn parse_server_frame_str(text: &str) -> ServerFrameParseResult {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => parse_server_frame(&value),
        Err(_) => {
            let fixed = sanitize_non_finite_numbers(text);
            if fixed == text {
                return ParseResult::Ignored;
            }
            match serde_json::from_str::<Value>(&fixed) {
                Ok(value) => parse_server_frame(&value),
                Err(_) => ParseResult::Ignored,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Serde bridges
// ---------------------------------------------------------------------------
//
// Every wire type also implements `serde::Serialize` / `serde::Deserialize`
// through the same `to_json` / `from_json` pair, so `serde_json::to_value` /
// `from_value` / `to_string` produce and accept exactly the Dart wire JSON
// (queue items and stored state use it).

/// Serde for types whose `from_json` returns `Result<Self, ProtocolException>`.
macro_rules! impl_wire_serde {
    ($ty:ty) => {
        impl serde::Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serde::Serialize::serialize(&self.to_json(), serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
                <$ty>::from_json(&value)
                    .map_err(|err| <D::Error as serde::de::Error>::custom(err.message))
            }
        }
    };
}

/// Serde for types whose `from_json` is infallible.
macro_rules! impl_wire_serde_infallible {
    ($ty:ty) => {
        impl serde::Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serde::Serialize::serialize(&self.to_json(), serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
                Ok(<$ty>::from_json(&value))
            }
        }
    };
}

/// Serde for types whose `from_json` returns `Option<Self>`.
macro_rules! impl_wire_serde_option {
    ($ty:ty, $what:literal) => {
        impl serde::Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serde::Serialize::serialize(&self.to_json(), serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
                <$ty>::from_json(&value)
                    .ok_or_else(|| <D::Error as serde::de::Error>::custom($what))
            }
        }
    };
}

/// Serde for types whose `from_json` returns
/// `Result<Option<Self>, ProtocolException>`.
macro_rules! impl_wire_serde_result_option {
    ($ty:ty, $what:literal) => {
        impl serde::Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serde::Serialize::serialize(&self.to_json(), serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
                match <$ty>::from_json(&value) {
                    Ok(Some(value)) => Ok(value),
                    Ok(None) => Err(<D::Error as serde::de::Error>::custom($what)),
                    Err(err) => Err(<D::Error as serde::de::Error>::custom(err.message)),
                }
            }
        }
    };
}

impl_wire_serde!(HelloUser);
impl_wire_serde!(JellyfinRef);
impl_wire_serde_result_option!(MediaRef, "not a media ref");
impl_wire_serde_option!(RelayTrackSpec, "not a relay track spec");
impl_wire_serde_infallible!(MediaRelay);
impl_wire_serde_infallible!(ClientCaps);
impl_wire_serde!(HelloMessage);
impl_wire_serde!(SyncState);
impl_wire_serde!(WelcomeMessage);
impl_wire_serde!(ErrorFrame);
impl_wire_serde!(PresenceIntent);
impl_wire_serde!(ByeMessage);
impl_wire_serde!(NudgeIntent);
impl_wire_serde!(NudgeNotice);
impl_wire_serde!(ReadyIntent);
impl_wire_serde!(ForceIntent);
impl_wire_serde!(SeekIntent);
impl_wire_serde_result_option!(SwapRestore, "not a swap restore");
impl_wire_serde!(SwapIntent);
impl_wire_serde!(ReportMessage);
impl_wire_serde!(PingMessage);
impl_wire_serde!(PongMessage);
impl_wire_serde!(ChatMessage);
impl_wire_serde!(ProfileIntent);
impl_wire_serde!(ArtMessage);
impl_wire_serde!(MemberView);
impl_wire_serde_option!(HoldInfo, "not a hold info");
impl_wire_serde_option!(QueueAdvance, "not a queue advance");
impl_wire_serde_option!(MediaArt, "not a media art");
impl_wire_serde_result_option!(MediaView, "not a media view");
impl<'de> serde::Deserialize<'de> for StateBroadcast {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
        Self::from_json(&value).map_err(|err| <D::Error as serde::de::Error>::custom(err.message))
    }
}
impl_wire_serde!(FeedMessage);
impl_wire_serde!(SyncEvent);

// `HelloMedia` deserializes leniently for wrong-typed size/duration (queue
// items and stored state go through serde); non-finite values and an
// oversized ref still fail. See `hello_media_from_obj`.
impl serde::Serialize for HelloMedia {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("name", &self.name)?;
        map.serialize_entry("size", &self.size)?;
        map.serialize_entry("duration", &self.duration)?;
        if self.live {
            map.serialize_entry("live", &true)?;
        }
        if let Some(url) = &self.url {
            map.serialize_entry("url", url)?;
        }
        if let Some(jellyfin) = &self.jellyfin {
            map.serialize_entry("jellyfin", jellyfin)?;
        }
        if let Some(relay) = &self.relay {
            map.serialize_entry("relay", relay)?;
        }
        if let Some(reference) = &self.r#ref {
            map.serialize_entry("ref", reference)?;
        }
        map.end()
    }
}

impl<'de> serde::Deserialize<'de> for HelloMedia {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
        let Some(obj) = value.as_object() else {
            return Err(<D::Error as serde::de::Error>::custom("not a hello media"));
        };
        hello_media_from_obj(obj, true)
            .map_err(|err| <D::Error as serde::de::Error>::custom(err.message))
    }
}

impl serde::Serialize for ErrCode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for ErrCode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
        let name = value.as_str().unwrap_or("");
        ErrCode::parse_str(name).ok_or_else(|| {
            <D::Error as serde::de::Error>::custom(format!("unknown err code: {name}"))
        })
    }
}

impl serde::Serialize for HoldReason {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for HoldReason {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
        let name = value.as_str().unwrap_or("");
        HoldReason::parse_str(name).ok_or_else(|| {
            <D::Error as serde::de::Error>::custom(format!("unknown hold reason: {name}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use serde_json::{Map, Value, json};

    fn utf8_len(value: &Value) -> i64 {
        serde_json::to_string(value).unwrap().len() as i64
    }

    fn parse_map(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            other => panic!("not an object: {other}"),
        }
    }

    #[test]
    fn finite_double_reads_numbers_and_handles_null_and_wrong_types() {
        assert_eq!(finite_double(&json!(1.5), "x").unwrap(), 1.5);
        assert_eq!(finite_double(&json!(3), "x").unwrap(), 3.0);
        assert_eq!(finite_double(&Value::Null, "x").unwrap(), 0.0);
        assert_eq!(finite_double_with(&Value::Null, "x", 2.5).unwrap(), 2.5);
        let err = finite_double(&json!("1.5"), "position").unwrap_err();
        assert_eq!(err.message, "position must be a number");
        let err = finite_double(&json!(true), "position").unwrap_err();
        assert_eq!(err.message, "position must be a number");
    }

    #[test]
    fn finite_numbers_reject_non_finite_values() {
        assert_eq!(check_finite(2.0, "x").unwrap(), 2.0);
        assert_eq!(
            check_finite(f64::INFINITY, "position").unwrap_err().message,
            "position must be finite"
        );
        assert_eq!(
            check_finite(f64::NAN, "position").unwrap_err().message,
            "position must be finite"
        );
        assert_eq!(
            check_finite(f64::NEG_INFINITY, "x").unwrap_err().message,
            "x must be finite"
        );
        // The internal sentinel stands in for a JSON literal that overflowed
        // f64 (Dart's jsonDecode would produce Infinity).
        let sentinel = Value::String(NON_FINITE_SENTINEL.to_owned());
        assert_eq!(
            finite_double(&sentinel, "position").unwrap_err().message,
            "position must be finite"
        );
        assert_eq!(
            finite_int(&sentinel, "eventId").unwrap_err().message,
            "eventId must be finite"
        );
    }

    #[test]
    fn finite_int_truncates_and_defaults() {
        assert_eq!(finite_int(&json!(7), "x").unwrap(), 7);
        assert_eq!(finite_int(&json!(-7), "x").unwrap(), -7);
        assert_eq!(finite_int(&json!(7.9), "x").unwrap(), 7);
        assert_eq!(finite_int(&json!(-7.9), "x").unwrap(), -7);
        assert_eq!(finite_int(&Value::Null, "x").unwrap(), 0);
        assert_eq!(finite_int_with(&Value::Null, "x", 16).unwrap(), 16);
        assert_eq!(
            finite_int(&json!("7"), "x").unwrap_err().message,
            "x must be a number"
        );
    }

    #[test]
    fn clean_member_name_trims_defaults_and_cuts() {
        assert_eq!(clean_member_name("  alice  "), "alice");
        assert_eq!(clean_member_name("   "), "?");
        assert_eq!(clean_member_name(""), "?");
        let long = "x".repeat(40);
        assert_eq!(clean_member_name(&long), "x".repeat(32));
        assert_eq!(clean_member_name(&"y".repeat(32)), "y".repeat(32));
    }

    #[test]
    fn member_error_is_one_short_line() {
        assert_eq!(
            member_error_from_json(&json!("  Not allowed\n (403)\t")),
            "Not allowed (403)"
        );
        assert_eq!(member_error_from_json(&json!(42)), "");
        assert_eq!(member_error_from_json(&Value::Null), "");
        let long = "e".repeat(130);
        assert_eq!(member_error_from_json(&json!(long)), "e".repeat(120));
    }

    #[test]
    fn jf_access_drops_junk_and_caps_entries() {
        assert_eq!(jf_access_from_json(&json!("nope")), None);
        assert_eq!(jf_access_from_json(&Value::Null), None);
        assert_eq!(jf_access_from_json(&json!({})), Some(BTreeMap::new()));
        let mut keys = Map::new();
        keys.insert("ok".into(), Value::Bool(true));
        keys.insert("bad".into(), json!("yes"));
        keys.insert("x".repeat(65), Value::Bool(true));
        keys.insert("x".repeat(64), Value::Bool(false));
        let parsed = jf_access_from_json(&Value::Object(keys)).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed.get("ok"), Some(&true));
        assert!(!parsed.contains_key("bad"));
        assert!(!parsed.contains_key(&"x".repeat(65)));
        assert_eq!(parsed.get(&"x".repeat(64)), Some(&false));

        let mut input = Map::new();
        input.insert("ok".into(), Value::Bool(true));
        for i in 0..20 {
            input.insert(format!("s{i}"), Value::Bool(false));
        }
        let parsed = jf_access_from_json(&Value::Object(input)).unwrap();
        assert_eq!(parsed.len(), 8);
        assert_eq!(parsed.get("ok"), Some(&true));
    }

    #[test]
    fn client_id_rules() {
        assert!(valid_client_id("AbCdEfGhIjKlMnOpQrStUv"));
        assert!(valid_client_id(&"x".repeat(16)));
        assert!(valid_client_id(&"x".repeat(64)));
        assert!(valid_client_id("a_b-C9dEfGhIjKlM"));
        assert!(!valid_client_id("short"));
        assert!(!valid_client_id(&"x".repeat(15)));
        assert!(!valid_client_id(&"x".repeat(65)));
        assert!(!valid_client_id("has space in it 12345"));
        assert!(!valid_client_id("has/slash/12345678"));
        assert!(!valid_client_id("éééééééééééééééé"));
    }

    #[test]
    fn jellyfin_ids_are_plain_path_segments() {
        assert!(valid_jellyfin_id("abc123"));
        assert!(valid_jellyfin_id("0123456789abcdef0123456789abcdef"));
        assert!(valid_jellyfin_id("a-b"));
        assert!(!valid_jellyfin_id("a-b_c"));
        assert!(!valid_jellyfin_id(""));
        assert!(!valid_jellyfin_id(&"a".repeat(65)));
        assert!(valid_jellyfin_id(&"a".repeat(64)));
        assert!(!valid_jellyfin_id("has space"));
        let mut reference = JellyfinRef::new("srv", "item");
        assert!(reference.ids_valid());
        reference.media_source_id = Some("bad/id".into());
        assert!(!reference.ids_valid());
    }

    #[test]
    fn hello_round_trips_and_omits_empty_optionals() {
        let message = HelloMessage {
            proto: 16,
            proto_min: 16,
            secret: "shh".into(),
            user: HelloUser::new("alice"),
            host_key: String::new(),
            client: String::new(),
            seq: 7,
            app: "1.3.0".into(),
            platform: "linux".into(),
            caps: ClientCaps {
                source: true,
                resolve: true,
                jellyfin: false,
            },
            feed_after: Some(41),
        };
        let json = message.to_json();
        assert_eq!(json["t"], "hello");
        assert_eq!(json["protoMin"], 16);
        assert_eq!(json["proto"], 16);
        assert_eq!(json["secret"], "shh");
        assert_eq!(json["user"], json!({"name": "alice", "avatar": ""}));
        assert_eq!(json["media"], json!({}));
        assert!(!json.as_object().unwrap().contains_key("hostKey"));
        assert!(!json.as_object().unwrap().contains_key("client"));
        assert!(!json.as_object().unwrap().contains_key("resume"));
        assert_eq!(json["seq"], 7);
        assert_eq!(json["app"], "1.3.0");
        assert_eq!(json["platform"], "linux");
        assert_eq!(json["caps"], json!({"source": true, "resolve": true}));
        assert_eq!(json["feedAfter"], 41);
        let back = HelloMessage::from_json(&json).unwrap();
        assert_eq!(back, message);
    }

    #[test]
    fn hello_defaults_and_constructor_rules() {
        let message = HelloMessage::default();
        assert_eq!((message.proto, message.proto_min), (17, 17));
        assert_eq!(message.user.name, "");
        assert_eq!(message.host_key, "");
        let json = message.to_json();
        assert_eq!(json["protoMin"], 17);
        assert_eq!(json["proto"], 17);
        assert!(!json.as_object().unwrap().contains_key("seq"));
        assert!(!json.as_object().unwrap().contains_key("caps"));
        assert!(!json.as_object().unwrap().contains_key("feedAfter"));

        let newer = HelloMessage::with_proto(18, "", HelloUser::new("a"));
        assert_eq!((newer.proto, newer.proto_min), (18, 17));
        let older = HelloMessage::with_proto(6, "", HelloUser::new("a"));
        assert_eq!((older.proto, older.proto_min), (6, 6));

        // Wire default for protoMin is `proto`, even for an older hello.
        let parsed = HelloMessage::from_json(&json!({
            "t": "hello", "proto": 6, "secret": "", "user": {"name": "a"}
        }))
        .unwrap();
        assert_eq!((parsed.proto, parsed.proto_min), (6, 6));
        let parsed =
            HelloMessage::from_json(&json!({"t": "hello", "user": {"name": "a"}})).unwrap();
        assert_eq!((parsed.proto, parsed.proto_min), (17, 17));
    }

    #[test]
    fn hello_carries_identity_caps_and_reserved_fields_are_ignored() {
        let json = json!({
            "t": "hello",
            "protoMin": 16,
            "proto": 16,
            "secret": "s",
            "user": {"name": "alice", "avatar": "AAAA", "unknown": 1},
            "media": {"name": "ignored"},
            "resume": "deadbeef",
            "hostKey": "hk",
            "client": "AbCdEfGhIjKlMnOpQrStUv",
            "seq": 7,
            "app": "1.3.0",
            "platform": "linux",
            "caps": {"source": true, "teleport": true},
            "feedAfter": 41
        });
        let message = HelloMessage::from_json(&json).unwrap();
        assert_eq!(message.client, "AbCdEfGhIjKlMnOpQrStUv");
        assert_eq!(message.seq, 7);
        assert_eq!(message.host_key, "hk");
        assert_eq!(message.feed_after, Some(41));
        assert_eq!(
            message.caps,
            ClientCaps {
                source: true,
                resolve: false,
                jellyfin: false
            }
        );
        assert_eq!(
            ClientCaps::from_json(&json!({"source": true, "teleport": true})).to_json(),
            json!({"source": true})
        );
    }

    #[test]
    fn hello_rejects_bad_shapes_and_ids() {
        assert!(HelloMessage::from_json(&json!({"t": "bye"})).is_err());
        assert!(HelloMessage::from_json(&json!({"t": "hello"})).is_err());
        assert!(HelloMessage::from_json(&json!({"t": "hello", "user": "alice"})).is_err());
        let base = json!({
            "t": "hello", "secret": "s", "user": {"name": "a"},
            "client": "AbCdEfGhIjKlMnOpQrStUv"
        });
        for bad in [
            json!("short"),
            json!("has space in it 12345"),
            json!("x".repeat(65)),
            json!(7),
        ] {
            let mut frame = base.clone();
            frame["client"] = bad;
            assert!(HelloMessage::from_json(&frame).is_err());
        }
        let mut frame = base.clone();
        frame.as_object_mut().unwrap().remove("client");
        assert_eq!(HelloMessage::from_json(&frame).unwrap().client, "");
        let mut frame = base;
        frame["client"] = Value::String("x".repeat(64));
        assert!(HelloMessage::from_json(&frame).is_ok());
        let bad_proto = json!({
            "t": "hello", "proto": NON_FINITE_SENTINEL, "user": {"name": "a"}
        });
        assert_eq!(
            HelloMessage::from_json(&bad_proto).unwrap_err().message,
            "proto must be finite"
        );
    }

    #[test]
    fn hello_short_text_cuts_app_and_platform() {
        let long_app = format!("  My   App\t{}  ", "v".repeat(50));
        let long_platform = format!("linux {}", "p".repeat(30));
        let message = HelloMessage::from_json(&json!({
            "t": "hello",
            "user": {"name": "a"},
            "app": long_app,
            "platform": long_platform,
        }))
        .unwrap();
        assert_eq!(message.app.len(), 32);
        assert!(message.app.starts_with("My App v"));
        assert_eq!(message.platform.len(), 16);
        assert!(message.platform.starts_with("linux p"));
        assert_eq!(
            HelloMessage::from_json(&json!({"t": "hello", "user": {"name": "a"}, "app": 5}))
                .unwrap()
                .app,
            ""
        );
    }

    #[test]
    fn proto_ranges_pick_highest_common_version() {
        assert_eq!(pick_proto(17, 17), Some(17));
        assert_eq!(pick_proto_with(16, 18, 16, 17), Some(17));
        assert_eq!(pick_proto_with(15, 15, 16, 16), None);
        assert_eq!(pick_proto_with(17, 18, 16, 16), None);
        assert_eq!(pick_proto_with(10, 20, 16, 16), Some(16));

        assert_eq!(
            HelloMessage::proto_range_of(&json!({"proto": 15, "media": {}})),
            Some(ProtoRange { min: 15, max: 15 })
        );
        assert_eq!(
            HelloMessage::proto_range_of(&json!({"proto": 17, "protoMin": 16})),
            Some(ProtoRange { min: 16, max: 17 })
        );
        assert_eq!(
            HelloMessage::proto_range_of(&json!({"proto": 16, "protoMin": 20})),
            Some(ProtoRange { min: 16, max: 16 })
        );
        assert_eq!(HelloMessage::proto_range_of(&json!({"protoMin": 16})), None);
        assert_eq!(
            HelloMessage::proto_range_of(&json!({"proto": NON_FINITE_SENTINEL})),
            None
        );
        assert_eq!(HelloMessage::proto_range_of(&json!({"proto": "16"})), None);
    }

    #[test]
    fn hello_user_round_trip_and_defaults() {
        let user = HelloUser {
            color: Default::default(),
            name: "a".into(),
            avatar: "AAAA".into(),
        };
        assert_eq!(HelloUser::from_json(&user.to_json()).unwrap(), user);
        assert_eq!(
            HelloUser::from_json(&json!({})).unwrap(),
            HelloUser::default()
        );
        assert!(HelloUser::from_json(&json!("alice")).is_err());
    }

    #[test]
    fn jellyfin_ref_round_trips_and_omits_optionals() {
        let reference = JellyfinRef {
            server_id: "abc123".into(),
            item_id: "0123456789abcdef0123456789abcdef".into(),
            media_source_id: Some("fedcba9876543210fedcba9876543210".into()),
            title: "Pilot".into(),
            subtitle: Some("Show - S01E01".into()),
            runtime_secs: Some(1440.5),
        };
        let json = reference.to_json();
        assert_eq!(
            json,
            json!({
                "serverId": "abc123",
                "itemId": "0123456789abcdef0123456789abcdef",
                "mediaSourceId": "fedcba9876543210fedcba9876543210",
                "title": "Pilot",
                "subtitle": "Show - S01E01",
                "runtimeSecs": 1440.5
            })
        );
        assert_eq!(JellyfinRef::from_json(&json).unwrap(), reference);

        let minimal = JellyfinRef::new("s", "i");
        assert_eq!(
            minimal.to_json(),
            json!({"serverId": "s", "itemId": "i", "title": ""})
        );
        assert_eq!(JellyfinRef::from_json(&minimal.to_json()).unwrap(), minimal);

        let err = JellyfinRef::from_json(&json!({
            "serverId": "s", "itemId": "i", "runtimeSecs": NON_FINITE_SENTINEL
        }))
        .unwrap_err();
        assert_eq!(err.message, "runtimeSecs must be finite");
    }

    #[test]
    fn media_ref_round_trips_and_validates_ids() {
        let reference = MediaRef {
            kind: "episode".into(),
            title: "Show".into(),
            anilist_id: Some(1),
            anilist_ep: Some(6),
            tvdb_id: Some(2),
            season: None,
            ep: Some(6),
            absolute: Some(30),
        };
        let json = reference.to_json();
        assert_eq!(
            json,
            json!({
                "kind": "episode", "title": "Show", "anilistId": 1, "anilistEp": 6,
                "tvdbId": 2, "ep": 6, "absolute": 30
            })
        );
        assert_eq!(MediaRef::from_json(&json).unwrap(), Some(reference));

        assert_eq!(
            MediaRef::from_json(&json!({"kind": "trailer"})).unwrap(),
            None
        );
        assert_eq!(MediaRef::from_json(&json!({"kind": 7})).unwrap(), None);
        assert_eq!(MediaRef::from_json(&json!("nope")).unwrap(), None);
        assert_eq!(MediaRef::from_json(&Value::Null).unwrap(), None);

        let minimal = MediaRef::new("movie");
        assert_eq!(minimal.to_json(), json!({"kind": "movie"}));
        assert_eq!(
            MediaRef::from_json(&minimal.to_json()).unwrap(),
            Some(minimal)
        );

        // Non-integer, negative and non-numeric ids are dropped.
        let parsed = MediaRef::from_json(&json!({
            "kind": "episode",
            "anilistId": 1.0,
            "anilistEp": 6.5,
            "tvdbId": -1,
            "season": "1",
            "ep": 6,
            "absolute": NON_FINITE_SENTINEL
        }))
        .unwrap()
        .unwrap();
        assert_eq!(parsed.anilist_id, Some(1));
        assert_eq!(parsed.anilist_ep, None);
        assert_eq!(parsed.tvdb_id, None);
        assert_eq!(parsed.season, None);
        assert_eq!(parsed.ep, Some(6));
        assert_eq!(parsed.absolute, None);

        // Title collapses whitespace and is cut to 200 characters.
        let long = format!("  Show\n\t{}  ", "t".repeat(300));
        let parsed = MediaRef::from_json(&json!({"kind": "movie", "title": long}))
            .unwrap()
            .unwrap();
        assert_eq!(parsed.title.len(), 200);
        assert!(parsed.title.starts_with("Show t"));

        // Title is omitted when empty.
        let parsed = MediaRef::from_json(&json!({"kind": "extra", "title": "   "}))
            .unwrap()
            .unwrap();
        assert_eq!(parsed.title, "");
        assert!(!parsed.to_json().as_object().unwrap().contains_key("title"));
    }

    #[test]
    fn media_ref_size_cap_is_exact_and_checked_before_kind() {
        let base = json!({"kind": "movie", "pad": ""});
        let base_len = utf8_len(&base);
        let pad_max = 2048 - base_len;
        let at_limit = json!({"kind": "movie", "pad": "x".repeat(pad_max as usize)});
        assert_eq!(utf8_len(&at_limit), 2048);
        assert!(MediaRef::from_json(&at_limit).unwrap().is_some());

        let over = json!({"kind": "movie", "pad": "x".repeat(pad_max as usize + 1)});
        assert_eq!(
            MediaRef::from_json(&over).unwrap_err().message,
            "media.ref too large"
        );
        // The size check happens before the kind check.
        let unknown_huge = json!({"kind": "trailer", "title": "x".repeat(3000)});
        assert_eq!(
            MediaRef::from_json(&unknown_huge).unwrap_err().message,
            "media.ref too large"
        );
    }

    #[test]
    fn relay_track_spec_round_trips_and_rejects_unknown_shapes() {
        let video = RelayTrackSpec::new("video", false);
        assert_eq!(video.to_json(), json!({"kind": "video"}));
        assert_eq!(video.to_string(), "video");
        assert_eq!(
            RelayTrackSpec::from_json(&video.to_json()),
            Some(video.clone())
        );

        let pieces = RelayTrackSpec::new("audio", true);
        assert_eq!(pieces.to_json(), json!({"kind": "audio", "as": "pieces"}));
        assert_eq!(pieces.to_string(), "audio pieces");
        assert_eq!(
            RelayTrackSpec::from_json(&pieces.to_json()),
            Some(pieces.clone())
        );

        let bytes = RelayTrackSpec::from_json(&json!({"kind": "video", "as": "bytes"})).unwrap();
        assert!(!bytes.pieces);
        assert_eq!(
            RelayTrackSpec::from_json(&json!({"kind": "video", "as": "chunks"})),
            None
        );
        assert_eq!(
            RelayTrackSpec::from_json(&json!({"kind": "subtitle"})),
            None
        );
        assert_eq!(RelayTrackSpec::from_json(&json!(7)), None);
        assert_eq!(RelayTrackSpec::from_json(&Value::Null), None);
    }

    #[test]
    fn media_relay_defaults_and_omissions() {
        let relay = MediaRelay::default();
        assert_eq!(relay.to_json(), json!({}));
        assert_eq!(MediaRelay::from_json(&json!({})), relay);
        assert_eq!(
            MediaRelay::from_json(&json!({"source": 7, "live": "yes"})),
            relay
        );

        let full = MediaRelay {
            source: "m2".into(),
            fetch: false,
            live: true,
            tracks: vec![
                RelayTrackSpec::new("video", false),
                RelayTrackSpec::new("audio", false),
            ],
            rate: 1_200_000,
            need: 2_300_000,
            queue_id: "q3".into(),
            source_gone: true,
            source_gone_since: Some(
                DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
        };
        let json = full.to_json();
        assert_eq!(
            json,
            json!({
                "source": "m2",
                "live": true,
                "tracks": [{"kind": "video"}, {"kind": "audio"}],
                "rate": 1_200_000,
                "need": 2_300_000,
                "queueId": "q3",
                "sourceGone": true,
                "sourceGoneSince": "2026-01-01T00:00:00.000Z"
            })
        );
        assert_eq!(MediaRelay::from_json(&json), full);

        let fetched = MediaRelay {
            fetch: true,
            live: true,
            ..MediaRelay::default()
        };
        assert_eq!(fetched.to_json(), json!({"fetch": true, "live": true}));
        assert_eq!(MediaRelay::from_json(&fetched.to_json()), fetched);
    }

    #[test]
    fn media_relay_tracks_validity_rules() {
        let video = RelayTrackSpec::new("video", false);
        let audio = RelayTrackSpec::new("audio", false);
        let pieces = RelayTrackSpec::new("video", true);

        assert!(!MediaRelay::valid_tracks(&[]));
        assert!(!MediaRelay::valid_tracks(std::slice::from_ref(&video)));
        assert!(MediaRelay::valid_tracks(std::slice::from_ref(&pieces)));
        assert!(MediaRelay::valid_tracks(&[video.clone(), audio.clone()]));
        assert!(MediaRelay::valid_tracks(&[
            video.clone(),
            audio.clone(),
            video.clone(),
            audio.clone()
        ]));
        assert!(!MediaRelay::valid_tracks(&[
            video.clone(),
            audio.clone(),
            video.clone(),
            audio.clone(),
            video
        ]));

        // A single byte track or too many tracks on the wire reads as one file.
        let single = MediaRelay::from_json(&json!({"tracks": [{"kind": "video"}]}));
        assert!(single.tracks.is_empty());
        assert!(!single.to_json().as_object().unwrap().contains_key("tracks"));

        let pieces_wire = MediaRelay::from_json(&json!({
            "tracks": [{"kind": "video", "as": "pieces"}]
        }));
        assert_eq!(pieces_wire.tracks, vec![pieces]);
        assert_eq!(
            pieces_wire.to_json()["tracks"],
            json!([{"kind": "video", "as": "pieces"}])
        );

        // Unknown track kind or `as` invalidates the whole list.
        let bad = MediaRelay::from_json(&json!({
            "tracks": [{"kind": "video"}, {"kind": "subtitle"}]
        }));
        assert!(bad.tracks.is_empty());
        let bad = MediaRelay::from_json(&json!({
            "tracks": [{"kind": "video", "as": "mystery"}]
        }));
        assert!(bad.tracks.is_empty());
    }

    #[test]
    fn media_relay_rates_round_and_clamp() {
        assert_eq!(byte_rate_f64(0.4), 0);
        assert_eq!(byte_rate_f64(0.5), 1);
        assert_eq!(byte_rate_f64(1.5), 2);
        assert_eq!(byte_rate_f64(-5.0), 0);
        assert_eq!(byte_rate_f64(f64::INFINITY), 0);
        assert_eq!(byte_rate_f64(f64::NAN), 0);
        assert_eq!(byte_rate_number(&json!(1200000)), 1_200_000);
        assert_eq!(byte_rate_number(&json!(1200000.4)), 1_200_000);
        assert_eq!(byte_rate_number(&json!(1200000.6)), 1_200_001);
        assert_eq!(byte_rate_number(&json!(0)), 0);
        assert_eq!(byte_rate_number(&json!(-1)), 0);
        assert_eq!(byte_rate_number(&json!("1200000")), 0);
        assert_eq!(byte_rate_number(&json!(NON_FINITE_SENTINEL)), 0);

        let parsed =
            MediaRelay::from_json(&json!({"source": "m1", "rate": 1200000, "need": 2300000}));
        assert_eq!((parsed.rate, parsed.need), (1_200_000, 2_300_000));
        assert!(parsed.slow());
        let fast = MediaRelay::from_json(&json!({
            "source": "m1", "rate": 2000000, "need": 2300000
        }));
        assert!(!fast.slow());
        let slow = MediaRelay {
            rate: 1_000_000,
            need: 2_300_000,
            ..MediaRelay::default()
        };
        assert!(slow.slow());
        assert!(!MediaRelay::default().slow());
    }

    #[test]
    fn media_relay_source_gone_copy_with() {
        let since = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let other = DateTime::parse_from_rfc3339("2026-01-02T00:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let relay = MediaRelay {
            source: "m2".into(),
            source_gone: true,
            source_gone_since: Some(since),
            ..MediaRelay::default()
        };
        let kept = relay.copy_with(None, None, None, None, Some(true), None);
        assert_eq!(kept.source_gone_since, Some(since));
        let updated = relay.copy_with(None, None, None, None, Some(true), Some(other));
        assert_eq!(updated.source_gone_since, Some(other));
        let cleared = relay.copy_with(None, None, None, None, Some(false), None);
        assert!(!cleared.source_gone);
        assert_eq!(cleared.source_gone_since, None);
        assert!(
            !cleared
                .to_json()
                .as_object()
                .unwrap()
                .contains_key("sourceGoneSince")
        );
        assert!(
            !cleared
                .to_json()
                .as_object()
                .unwrap()
                .contains_key("sourceGone")
        );

        let parsed = MediaRelay::from_json(&json!({
            "sourceGone": true, "sourceGoneSince": "2026-01-01T00:00:00.000Z"
        }));
        assert!(parsed.source_gone);
        assert_eq!(parsed.source_gone_since, Some(since));
        // A non-gone relay drops a stray timestamp.
        let parsed = MediaRelay::from_json(&json!({"sourceGoneSince": "2026-01-01T00:00:00.000Z"}));
        assert!(!parsed.source_gone);
        assert_eq!(parsed.source_gone_since, None);
        let parsed = MediaRelay::from_json(&json!({"sourceGone": true, "sourceGoneSince": "nope"}));
        assert!(parsed.source_gone);
        assert_eq!(parsed.source_gone_since, None);
    }

    #[test]
    fn hello_media_round_trips_with_jellyfin_relay_and_ref() {
        let media = HelloMedia {
            live: Default::default(),
            name: "Pilot".into(),
            size: 123,
            duration: 1440.5,
            url: None,
            jellyfin: Some(JellyfinRef {
                server_id: "s".into(),
                item_id: "i".into(),
                media_source_id: None,
                title: "Pilot".into(),
                subtitle: None,
                runtime_secs: Some(1440.5),
            }),
            relay: None,
            r#ref: Some(MediaRef {
                kind: "episode".into(),
                title: "Show".into(),
                ep: Some(1),
                ..MediaRef::default()
            }),
        };
        let json = media.to_json();
        assert!(!json.as_object().unwrap().contains_key("url"));
        assert_eq!(json["size"], 123);
        assert_eq!(json["duration"], 1440.5);
        let back = HelloMedia::from_json(&json).unwrap();
        assert_eq!(back, media);
        assert_eq!(back.media_ref(), media.r#ref.as_ref());

        let simple = HelloMedia::new("x", 0, 0.0);
        let json = simple.to_json();
        assert_eq!(json, json!({"name": "x", "size": 0, "duration": 0.0}));
        assert!(!json.as_object().unwrap().contains_key("jellyfin"));
        assert!(!json.as_object().unwrap().contains_key("relay"));
        assert!(!json.as_object().unwrap().contains_key("ref"));
        assert_eq!(HelloMedia::from_json(&json).unwrap(), simple);

        // copyWith keeps fields, replaces only given ones, never clears relay.
        let relay = MediaRelay {
            source: "m1".into(),
            live: true,
            ..MediaRelay::default()
        };
        let with_relay = simple.copy_with(Some(10.0), Some(5), Some(relay));
        assert_eq!(with_relay.duration, 10.0);
        assert_eq!(with_relay.size, 5);
        assert!(with_relay.relay.is_some());
        let kept = with_relay.copy_with(Some(11.0), None, None);
        assert_eq!(kept.relay, with_relay.relay);
        assert_eq!(kept.size, 5);
    }

    #[test]
    fn hello_media_rejects_non_finite_numbers_and_propagates_ref_errors() {
        let err = HelloMedia::from_json(&json!({
            "name": "a", "size": 1, "duration": NON_FINITE_SENTINEL
        }))
        .unwrap_err();
        assert_eq!(err.message, "duration must be finite");
        let err = HelloMedia::from_json(&json!({
            "name": "a", "size": NON_FINITE_SENTINEL, "duration": 0
        }))
        .unwrap_err();
        assert_eq!(err.message, "size must be finite");
        let err = HelloMedia::from_json(&json!({
            "name": "a", "size": 1, "duration": 0,
            "ref": {"kind": "movie", "title": "x".repeat(3000)}
        }))
        .unwrap_err();
        assert_eq!(err.message, "media.ref too large");
        assert!(HelloMedia::from_json(&json!("nope")).is_err());
    }

    #[test]
    fn sync_state_round_trips_and_defaults_paused_true() {
        let at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let state = SyncState::new(12.5, false, 3, at);
        let json = state.to_json();
        assert_eq!(
            json,
            json!({
                "position": 12.5, "paused": false, "mediaId": 3,
                "serverTime": "2026-01-01T00:00:00.000Z"
            })
        );
        let back = SyncState::from_json(&json).unwrap();
        assert_eq!(back, state);

        let defaults = SyncState::from_json(&json!({})).unwrap();
        assert_eq!(defaults.position, 0.0);
        assert!(defaults.paused);
        assert_eq!(defaults.media_id, 0);
        let before = Utc::now();
        let bad_time = SyncState::from_json(&json!({"serverTime": "nope"})).unwrap();
        assert!(bad_time.server_time >= before - chrono::Duration::seconds(1));
        let default = SyncState::default();
        assert!(default.paused);
        assert_eq!(default.server_time, DateTime::<Utc>::UNIX_EPOCH);
    }

    #[test]
    fn welcome_round_trips_and_omits_empty_optionals() {
        let hello_payload = json!({"t": "hello"});
        assert!(WelcomeMessage::from_json(&hello_payload).is_err());

        let welcome = WelcomeMessage {
            anime_flow: Default::default(),
            token: "t".into(),
            member_id: "m1".into(),
            media_url: None,
            relay_url: Some("http://h:1/j/default/t/i".into()),
            state: Some(parse_map(json!({"t": "state", "mediaId": 1}))),
            proto: 16,
            resumed: true,
            instance: "boot1".into(),
            grace: 600,
            feed: vec![FeedMessage {
                actor: "a".into(),
                action: "join".into(),
                at: DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
                    .unwrap()
                    .with_timezone(&Utc),
                seq: 3,
                replayed: true,
                ..FeedMessage::default()
            }],
        };
        let json = welcome.to_json();
        assert!(!json.as_object().unwrap().contains_key("mediaUrl"));
        assert_eq!(json["relayUrl"], "http://h:1/j/default/t/i");
        assert_eq!(json["proto"], 16);
        assert_eq!(json["resumed"], true);
        assert_eq!(json["instance"], "boot1");
        assert_eq!(json["grace"], 600);
        assert_eq!(json["feed"][0]["seq"], 3);
        assert_eq!(json["feed"][0]["replayed"], true);
        let back = WelcomeMessage::from_json(&json).unwrap();
        assert_eq!(back, welcome);

        let defaults = WelcomeMessage::default();
        assert_eq!(defaults.proto, 17);
        assert_eq!(defaults.grace, 600);
        assert_eq!(defaults.token, "");
        let json = defaults.to_json();
        assert!(!json.as_object().unwrap().contains_key("mediaUrl"));
        assert!(!json.as_object().unwrap().contains_key("relayUrl"));
        assert!(!json.as_object().unwrap().contains_key("state"));
        assert!(!json.as_object().unwrap().contains_key("feed"));
        assert_eq!(json["resumed"], false);
        let parsed = WelcomeMessage::from_json(&json!({"t": "welcome"})).unwrap();
        assert_eq!((parsed.proto, parsed.grace), (0, 0));
        assert_eq!(parsed.token, "");
        let parsed =
            WelcomeMessage::from_json(&json!({"t": "welcome", "mediaUrl": 7, "relayUrl": null}))
                .unwrap();
        assert_eq!(parsed.media_url, None);
        assert_eq!(parsed.relay_url, None);
    }

    #[test]
    fn welcome_filters_feed_entries_and_propagates_bad_seq() {
        let parsed = WelcomeMessage::from_json(&json!({
            "t": "welcome",
            "feed": [
                {"t": "feed", "seq": 1, "actor": "a", "action": "join", "at": "2026-01-01T00:00:00.000Z"},
                "not an object",
                {"t": "chat", "text": "ignored"},
                {"t": "feed", "seq": 2, "actor": "b", "action": "swap", "at": "2026-01-01T00:00:01.000Z"}
            ]
        }))
        .unwrap();
        assert_eq!(parsed.feed.len(), 2);
        assert_eq!(parsed.feed[0].seq, 1);
        assert_eq!(parsed.feed[1].seq, 2);
        assert!(
            WelcomeMessage::from_json(&json!({
                "t": "welcome",
                "feed": [{"t": "feed", "seq": NON_FINITE_SENTINEL}]
            }))
            .is_err()
        );
    }

    #[test]
    fn error_codes_parse_and_render_stably() {
        let names = [
            (ErrCode::Version, "version"),
            (ErrCode::Secret, "secret"),
            (ErrCode::Rejected, "rejected"),
            (ErrCode::Bad, "bad"),
            (ErrCode::Replaced, "replaced"),
            (ErrCode::Stale, "stale"),
            (ErrCode::Forbidden, "forbidden"),
            (ErrCode::Rate, "rate"),
            (ErrCode::Full, "full"),
        ];
        for (code, name) in names {
            assert_eq!(code.as_str(), name);
            assert_eq!(code.to_string(), name);
            assert_eq!(ErrCode::parse(&json!(name)), Some(code));
            assert_eq!(ErrCode::parse_str(name), Some(code));
        }
        assert_eq!(ErrCode::parse(&json!("nope")), None);
        assert_eq!(ErrCode::parse(&json!(7)), None);
        assert_eq!(ErrCode::parse(&Value::Null), None);
        assert_eq!(ErrCode::ALL.len(), names.len());
    }

    #[test]
    fn close_codes_are_distinct_and_match_the_table() {
        let codes = [
            CloseCodes::RELAY_NOT_SOURCE,
            CloseCodes::RELAY_OTHER_MEDIA,
            CloseCodes::RELAY_REPLACED,
            CloseCodes::VERSION,
            CloseCodes::SECRET,
            CloseCodes::REFUSED,
            CloseCodes::REPLACED,
            CloseCodes::STALE,
            CloseCodes::SILENT,
            CloseCodes::CLOSED,
            CloseCodes::LEFT,
        ];
        let unique: std::collections::BTreeSet<u16> = codes.into_iter().collect();
        assert_eq!(unique.len(), codes.len());
        assert_eq!(CloseCodes::RELAY_NOT_SOURCE, 4001);
        assert_eq!(CloseCodes::RELAY_OTHER_MEDIA, 4002);
        assert_eq!(CloseCodes::RELAY_REPLACED, 4003);
        assert_eq!(CloseCodes::VERSION, 4010);
        assert_eq!(CloseCodes::SECRET, 4011);
        assert_eq!(CloseCodes::REFUSED, 4012);
        assert_eq!(CloseCodes::REPLACED, 4013);
        assert_eq!(CloseCodes::STALE, 4014);
        assert_eq!(CloseCodes::SILENT, 4015);
        assert_eq!(CloseCodes::CLOSED, 4016);
        assert_eq!(CloseCodes::LEFT, 1000);
    }

    #[test]
    fn error_frame_version_matches_the_stable_refusal() {
        let err = ErrorFrame::version(15, "1.3.0");
        assert_eq!(
            err.to_json(),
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
        let back = ErrorFrame::from_json(&err.to_json()).unwrap();
        assert_eq!(back.code, Some(ErrCode::Version));
        assert_eq!(back.min, Some(17));
        assert_eq!(back.max, Some(17));
        assert_eq!(back.server.as_deref(), Some("1.3.0"));
        assert_eq!(back.for_type.as_deref(), Some("hello"));

        // A proto 15 server's `err` has no code.
        let old = ErrorFrame::from_json(&json!({"t": "err", "message": "wrong secret"})).unwrap();
        assert_eq!(old.code, None);
        assert_eq!(old.message, "wrong secret");
        assert!(!old.to_json().as_object().unwrap().contains_key("code"));

        // Non-finite min/max become null; junk strings are dropped.
        let junk = ErrorFrame::from_json(&json!({
            "t": "err", "code": "bad", "message": "m", "for": 7,
            "min": NON_FINITE_SENTINEL, "max": 5
        }))
        .unwrap();
        assert_eq!(junk.code, Some(ErrCode::Bad));
        assert_eq!(junk.for_type, None);
        assert_eq!(junk.min, None);
        assert_eq!(junk.max, Some(5));
        assert!(ErrorFrame::from_json(&json!({"t": "welcome"})).is_err());

        let default_frame = ErrorFrame::default();
        assert_eq!(default_frame.to_json(), json!({"t": "err", "message": ""}));
    }

    #[test]
    fn error_frame_helpers() {
        let bad = ErrorFrame::bad(Some("seek"), "bad message: position must be finite");
        assert_eq!(bad.code, Some(ErrCode::Bad));
        assert_eq!(bad.for_type.as_deref(), Some("seek"));
        let rejected = ErrorFrame::rejected(Some("profile"), "rejected: avatar too large");
        assert_eq!(rejected.code, Some(ErrCode::Rejected));
        let frame_error = FrameError::bad_message(Some("seek"), "position must be finite");
        assert_eq!(
            frame_error.to_json(),
            json!({
                "t": "err", "code": "bad", "for": "seek",
                "message": "bad message: position must be finite"
            })
        );
        let hello_error = FrameError::bad_hello("hello missing user");
        assert_eq!(
            hello_error.to_error_frame().message,
            "bad hello: hello missing user"
        );
        assert_eq!(hello_error.for_type.as_deref(), Some("hello"));
    }

    #[test]
    fn presence_intent_round_trips_and_validates_state() {
        let intent = PresenceIntent {
            target: "m2".into(),
            state: Presence::Away,
            reason: PresenceReason::Idle,
        };
        assert_eq!(
            intent.to_json(),
            json!({"t": "presence", "target": "m2", "state": "away", "reason": "idle"})
        );
        let back = PresenceIntent::from_json(&intent.to_json()).unwrap();
        assert_eq!(back, intent);

        let watching = PresenceIntent::from_json(&json!({"t": "presence", "state": "in"})).unwrap();
        assert_eq!(watching.target, "");
        assert_eq!(watching.state, Presence::Watching);
        assert_eq!(watching.reason, PresenceReason::Manual);
        assert!(
            !watching
                .to_json()
                .as_object()
                .unwrap()
                .contains_key("target")
        );

        for bad in ["gone", "joining", "nope"] {
            let err =
                PresenceIntent::from_json(&json!({"t": "presence", "state": bad})).unwrap_err();
            assert_eq!(err.message, "presence state must be in or away");
        }
        let err = PresenceIntent::from_json(&json!({"t": "presence", "state": 7})).unwrap_err();
        assert_eq!(err.message, "presence state must be in or away");
        assert!(PresenceIntent::from_json(&json!({"t": "presence"})).is_err());
        let unknown_reason =
            PresenceIntent::from_json(&json!({"t": "presence", "state": "in", "reason": "late"}))
                .unwrap();
        assert_eq!(unknown_reason.reason, PresenceReason::Manual);
        assert!(PresenceIntent::from_json(&json!({"t": "bye"})).is_err());
        assert_eq!(
            PresenceIntent::new(Presence::Away, PresenceReason::Minimised).to_json()["reason"],
            "minimised"
        );
    }

    #[test]
    fn bye_nudge_ready_force_round_trip() {
        assert_eq!(ByeMessage.to_json(), json!({"t": "bye"}));
        assert_eq!(
            ByeMessage::from_json(&json!({"t": "bye"})).unwrap(),
            ByeMessage
        );
        assert!(ByeMessage::from_json(&json!({"t": "hello"})).is_err());

        let nudge = NudgeIntent::new("m2");
        assert_eq!(nudge.to_json(), json!({"t": "nudge", "target": "m2"}));
        assert_eq!(NudgeIntent::from_json(&nudge.to_json()).unwrap(), nudge);
        assert_eq!(
            NudgeIntent::from_json(&json!({"t": "nudge"}))
                .unwrap()
                .target,
            ""
        );
        assert!(NudgeIntent::from_json(&json!({"t": "ready"})).is_err());

        let notice = NudgeNotice::new("m2", "Alice");
        assert_eq!(
            notice.to_json(),
            json!({"t": "nudge", "from": "m2", "name": "Alice"})
        );
        assert_eq!(NudgeNotice::from_json(&notice.to_json()).unwrap(), notice);
        assert_eq!(
            NudgeNotice::from_json(&json!({"t": "nudge"})).unwrap(),
            NudgeNotice::default()
        );
        assert!(NudgeNotice::from_json(&json!({"t": "bye"})).is_err());

        let ready = ReadyIntent::new(true);
        assert_eq!(
            ready.to_json(),
            json!({"t": "ready", "ready": true, "source": "manual"})
        );
        assert_eq!(ReadyIntent::from_json(&ready.to_json()).unwrap(), ready);
        let ready_auto = ReadyIntent::with_source(false, "auto");
        assert_eq!(
            ReadyIntent::from_json(&ready_auto.to_json()).unwrap(),
            ready_auto
        );
        let ready_default = ReadyIntent::from_json(&json!({"t": "ready"})).unwrap();
        assert!(!ready_default.ready);
        assert_eq!(ready_default.source, "manual");
        let ready_null_source =
            ReadyIntent::from_json(&json!({"t": "ready", "ready": true, "source": null})).unwrap();
        assert_eq!(ready_null_source.source, "manual");
        assert!(ReadyIntent::from_json(&json!({"t": "bye"})).is_err());

        let force = ForceIntent::new("all", true);
        assert_eq!(
            force.to_json(),
            json!({"t": "force", "target": "all", "ready": true})
        );
        assert_eq!(ForceIntent::from_json(&force.to_json()).unwrap(), force);
        let force_default = ForceIntent::from_json(&json!({"t": "force"})).unwrap();
        assert_eq!(force_default.target, "");
        assert!(!force_default.ready);
        assert!(ForceIntent::from_json(&json!({"t": "bye"})).is_err());
    }

    #[test]
    fn seek_round_trips_and_rejects_non_finite_position() {
        let seek = SeekIntent::new(123.4, 3);
        assert_eq!(
            seek.to_json(),
            json!({"t": "seek", "position": 123.4, "seq": 3})
        );
        assert_eq!(SeekIntent::from_json(&seek.to_json()).unwrap(), seek);

        let no_seq = SeekIntent::new(1.0, 0);
        assert_eq!(no_seq.to_json(), json!({"t": "seek", "position": 1.0}));
        assert_eq!(
            SeekIntent::from_json(&json!({"t": "seek", "position": 1})).unwrap(),
            no_seq
        );
        let missing = SeekIntent::from_json(&json!({"t": "seek"})).unwrap();
        assert_eq!(missing.position, 0.0);
        assert_eq!(missing.seq, 0);

        let err = SeekIntent::from_json(&json!({"t": "seek", "position": NON_FINITE_SENTINEL}))
            .unwrap_err();
        assert_eq!(err.message, "position must be finite");
        let err =
            SeekIntent::from_json(&json!({"t": "seek", "position": 1, "seq": NON_FINITE_SENTINEL}))
                .unwrap_err();
        assert_eq!(err.message, "seq must be finite");
        assert!(SeekIntent::from_json(&json!({"t": "report"})).is_err());
    }

    #[test]
    fn swap_restore_validates_position_and_transport() {
        let restore = SwapRestore::new(512.3, "playing");
        assert_eq!(
            restore.to_json(),
            json!({"position": 512.3, "transport": "playing"})
        );
        assert_eq!(
            SwapRestore::from_json(&restore.to_json()).unwrap(),
            Some(restore)
        );

        let finished = SwapRestore::from_json(&json!({"position": 90, "transport": "finished"}))
            .unwrap()
            .unwrap();
        assert_eq!(finished.transport, "finished");
        let unknown = SwapRestore::from_json(&json!({"position": 3, "transport": "paused"}))
            .unwrap()
            .unwrap();
        assert_eq!(unknown.transport, "held");
        let missing = SwapRestore::from_json(&json!({"position": 0}))
            .unwrap()
            .unwrap();
        assert_eq!(missing.transport, "held");
        assert_eq!(SwapRestore::from_json(&json!(7)).unwrap(), None);
        assert_eq!(SwapRestore::from_json(&Value::Null).unwrap(), None);

        let err = SwapRestore::from_json(&json!({"position": NON_FINITE_SENTINEL})).unwrap_err();
        assert_eq!(err.message, "restore.position must be finite");
    }

    #[test]
    fn swap_round_trips_and_validates_media_and_optional_fields() {
        let media = HelloMedia {
            live: Default::default(),
            name: "Pilot".into(),
            size: 0,
            duration: 0.0,
            url: None,
            jellyfin: Some(JellyfinRef::new("abc", "item")),
            relay: None,
            r#ref: None,
        };
        let swap = SwapIntent::new(media);
        assert_eq!(
            swap.to_json(),
            json!({
                "t": "swap",
                "media": {
                    "name": "Pilot", "size": 0, "duration": 0.0,
                    "jellyfin": {"serverId": "abc", "itemId": "item", "title": ""}
                }
            })
        );
        let back = SwapIntent::from_json(&swap.to_json()).unwrap();
        assert_eq!(back, swap);
        assert_eq!(back.queue_id, None);
        assert_eq!(back.restore, None);

        let full = SwapIntent {
            media: HelloMedia::new("x", 123, 0.0),
            queue_id: Some("q3".into()),
            queue_key: None,
            restore: Some(SwapRestore::new(512.3, "playing")),
        };
        let json = full.to_json();
        assert_eq!(json["queueId"], "q3");
        assert_eq!(
            json["restore"],
            json!({"position": 512.3, "transport": "playing"})
        );
        let back = SwapIntent::from_json(&json).unwrap();
        assert_eq!(back.queue_id.as_deref(), Some("q3"));
        assert_eq!(back.restore, full.restore);

        // An empty or non-string queueId is absent.
        let parsed = SwapIntent::from_json(&json!({
            "t": "swap", "media": {"name": "x", "size": 0, "duration": 0}, "queueId": ""
        }))
        .unwrap();
        assert_eq!(parsed.queue_id, None);
        let parsed = SwapIntent::from_json(&json!({
            "t": "swap", "media": {"name": "x", "size": 0, "duration": 0}, "queueId": 3
        }))
        .unwrap();
        assert_eq!(parsed.queue_id, None);

        let err = SwapIntent::from_json(&json!({"t": "swap"})).unwrap_err();
        assert_eq!(err.message, "swap missing media");
        let err = SwapIntent::from_json(&json!({"t": "swap", "media": "x"})).unwrap_err();
        assert_eq!(err.message, "swap missing media");
        assert!(SwapIntent::from_json(&json!({"t": "seek"})).is_err());

        // Media with a URL, relay and ref.
        let parsed = SwapIntent::from_json(&json!({
            "t": "swap",
            "media": {
                "name": "x", "size": 123, "duration": 0.0, "url": "https://x/y",
                "relay": {},
                "ref": {"kind": "movie", "title": "X"}
            }
        }))
        .unwrap();
        assert_eq!(parsed.media.url.as_deref(), Some("https://x/y"));
        assert!(parsed.media.relay.is_some());
        assert_eq!(parsed.media.r#ref.as_ref().unwrap().title, "X");

        let err = SwapIntent::from_json(&json!({
            "t": "swap",
            "media": {"name": "a", "size": 1, "duration": 0},
            "restore": {"position": NON_FINITE_SENTINEL}
        }))
        .unwrap_err();
        assert_eq!(err.message, "restore.position must be finite");
    }

    #[test]
    fn report_round_trips_defaults_and_optional_fields() {
        let report = ReportMessage {
            edge: Default::default(),
            from: Default::default(),
            position: 123.1,
            buffered: 6.2,
            event_id: 41,
            duration: 1440.5,
            media_id: 2,
            jf: Some(BTreeMap::from([("abc123".to_owned(), true)])),
            error: "Not allowed (403)".into(),
        };
        let json = report.to_json();
        assert_eq!(
            json,
            json!({
                "t": "report", "position": 123.1, "buffered": 6.2, "eventId": 41,
                "duration": 1440.5, "mediaId": 2, "jf": {"abc123": true},
                "error": "Not allowed (403)"
            })
        );
        let back = ReportMessage::from_json(&json).unwrap();
        assert_eq!(back, report);

        let minimal = ReportMessage::new(1.0, 2.0, 3);
        let json = minimal.to_json();
        assert_eq!(
            json,
            json!({"t": "report", "position": 1.0, "buffered": 2.0, "eventId": 3})
        );
        assert!(!json.as_object().unwrap().contains_key("duration"));
        assert!(!json.as_object().unwrap().contains_key("mediaId"));
        assert!(!json.as_object().unwrap().contains_key("jf"));
        assert!(!json.as_object().unwrap().contains_key("error"));
        let parsed = ReportMessage::from_json(
            &json!({"t": "report", "position": 1, "buffered": 2, "eventId": 3}),
        )
        .unwrap();
        assert_eq!((parsed.duration, parsed.media_id), (0.0, 0));
        assert_eq!(parsed.jf, None);
        assert_eq!(parsed.error, "");

        // Old frames without the newer fields still parse.
        let parsed = ReportMessage::from_json(&json!({
            "t": "report", "position": 1, "buffered": 2, "eventId": 3,
            "duration": 1440.5, "mediaId": 4
        }))
        .unwrap();
        assert_eq!(parsed.duration, 1440.5);
        assert_eq!(parsed.media_id, 4);
    }

    #[test]
    fn report_cleans_jf_and_error_and_rejects_non_finite_numbers() {
        let mut jf = Map::new();
        jf.insert("ok".into(), Value::Bool(true));
        jf.insert("bad".into(), json!("yes"));
        jf.insert("x".repeat(65), Value::Bool(true));
        for i in 0..20 {
            jf.insert(format!("s{i}"), Value::Bool(false));
        }
        let junk = ReportMessage::from_json(&json!({
            "t": "report", "position": 0, "buffered": 0, "eventId": 0,
            "jf": Value::Object(jf),
            "error": "  cannot\topen\nmedia  "
        }))
        .unwrap();
        let parsed_jf = junk.jf.unwrap();
        assert_eq!(parsed_jf.len(), 8);
        assert_eq!(parsed_jf.get("ok"), Some(&true));
        assert!(!parsed_jf.contains_key("bad"));
        assert!(!parsed_jf.contains_key(&"x".repeat(65)));
        assert_eq!(junk.error, "cannot open media");

        for field in ["position", "buffered", "duration"] {
            let mut frame = json!({"t": "report", "position": 1, "buffered": 2, "eventId": 3});
            frame[field] = json!(NON_FINITE_SENTINEL);
            let err = ReportMessage::from_json(&frame).unwrap_err();
            assert_eq!(err.message, format!("{field} must be finite"));
        }
        let err = ReportMessage::from_json(&json!({
            "t": "report", "position": 1, "buffered": 2, "eventId": 3,
            "mediaId": NON_FINITE_SENTINEL
        }))
        .unwrap_err();
        assert_eq!(err.message, "mediaId must be finite");
        assert!(ReportMessage::from_json(&json!({"t": "seek"})).is_err());
    }

    #[test]
    fn ping_and_pong_round_trip() {
        let ping = PingMessage::new(1_767_225_600_000);
        assert_eq!(
            ping.to_json(),
            json!({"t": "ping", "c": 1_767_225_600_000_i64})
        );
        assert_eq!(PingMessage::from_json(&ping.to_json()).unwrap(), ping);
        assert_eq!(
            PingMessage::from_json(&json!({"t": "ping"}))
                .unwrap()
                .client_ms,
            0
        );
        assert!(PingMessage::from_json(&json!({"t": "pong"})).is_err());
        assert_eq!(
            PingMessage::from_json(&json!({"t": "ping", "c": NON_FINITE_SENTINEL}))
                .unwrap_err()
                .message,
            "c must be finite"
        );

        let pong = PongMessage::new(5, 7);
        assert_eq!(pong.to_json(), json!({"t": "pong", "c": 5, "s": 7}));
        assert_eq!(PongMessage::from_json(&pong.to_json()).unwrap(), pong);
        assert_eq!(
            PongMessage::from_json(&json!({"t": "pong"})).unwrap(),
            PongMessage::default()
        );
        assert!(PongMessage::from_json(&json!({"t": "ping"})).is_err());
        assert_eq!(
            PongMessage::from_json(&json!({"t": "pong", "c": 1, "s": NON_FINITE_SENTINEL}))
                .unwrap_err()
                .message,
            "s must be finite"
        );
    }

    #[test]
    fn chat_message_round_trips_and_server_fields_work() {
        let chat = ChatMessage::new("hi");
        assert_eq!(chat.to_json(), json!({"t": "chat", "text": "hi"}));
        assert_eq!(ChatMessage::from_json(&chat.to_json()).unwrap(), chat);

        let server_chat = ChatMessage::broadcast("hi", "bob", "m1");
        assert_eq!(
            server_chat.to_json(),
            json!({"t": "chat", "text": "hi", "from": "bob", "fromId": "m1"})
        );
        let back = ChatMessage::from_json(&server_chat.to_json()).unwrap();
        assert_eq!(back.from.as_deref(), Some("bob"));
        assert_eq!(back.from_id.as_deref(), Some("m1"));
        let empty_id = ChatMessage::broadcast("hi", "bob", "");
        assert!(
            !empty_id
                .to_json()
                .as_object()
                .unwrap()
                .contains_key("fromId")
        );
        assert!(ChatMessage::from_json(&json!({"t": "nudge"})).is_err());
        assert_eq!(clean_chat_text(&"c".repeat(600)).len(), 500);
        assert_eq!(clean_chat_text("short"), "short");
    }

    #[test]
    fn profile_and_art_round_trip() {
        assert_eq!(
            ProfileIntent {
                color: Default::default(),
                name: Some("b".into()),
                avatar: None
            }
            .to_json(),
            json!({"t": "profile", "name": "b"})
        );
        let empty_avatar =
            ProfileIntent::from_json(&json!({"t": "profile", "avatar": ""})).unwrap();
        assert_eq!(empty_avatar.name, None);
        assert_eq!(empty_avatar.avatar.as_deref(), Some(""));
        let both =
            ProfileIntent::from_json(&json!({"t": "profile", "name": "a", "avatar": "AAAA"}))
                .unwrap();
        assert_eq!(
            both.to_json(),
            json!({"t": "profile", "name": "a", "avatar": "AAAA"})
        );
        assert!(ProfileIntent::from_json(&json!({"t": "art"})).is_err());

        let art = ArtMessage {
            media_id: 2,
            poster: Some("p".into()),
            banner: Some("b".into()),
        };
        assert_eq!(
            art.to_json(),
            json!({"t": "art", "mediaId": 2, "poster": "p", "banner": "b"})
        );
        assert_eq!(ArtMessage::from_json(&art.to_json()).unwrap(), art);
        let minimal = ArtMessage::new(1);
        assert_eq!(minimal.to_json(), json!({"t": "art", "mediaId": 1}));
        assert!(
            ArtMessage::from_json(&json!({"t": "art"}))
                .unwrap()
                .poster
                .is_none()
        );
        assert_eq!(
            ArtMessage::from_json(&json!({"t": "art", "mediaId": NON_FINITE_SENTINEL}))
                .unwrap_err()
                .message,
            "mediaId must be finite"
        );
        assert!(ArtMessage::from_json(&json!({"t": "profile"})).is_err());
    }

    #[test]
    fn member_view_defaults_and_omits_empty_fields() {
        let minimal = MemberView::default();
        let json = minimal.to_json();
        assert_eq!(
            json,
            json!({
                "id": "", "name": "", "ready": false, "inSet": false,
                "buffered": 0.0, "presence": "in"
            })
        );
        for key in [
            "avatarHash",
            "goneSince",
            "jf",
            "host",
            "error",
            "rate",
            "app",
            "caps",
        ] {
            assert!(
                !json.as_object().unwrap().contains_key(key),
                "unexpected {key}"
            );
        }
        let back = MemberView::from_json(&json).unwrap();
        assert_eq!(back, minimal);
    }

    #[test]
    fn member_view_full_round_trip_and_fields() {
        let since = DateTime::parse_from_rfc3339("2026-01-01T12:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let view = MemberView {
            id: "m1".into(),
            name: "a".into(),
            avatar_hash: "abc".into(),
            ready: true,
            in_set: false,
            buffered: 2.5,
            presence: Presence::Gone,
            gone_since: Some(since),
            jf: BTreeMap::from([("srv".to_owned(), true)]),
            host: true,
            error: "Not allowed (403)".into(),
            rate: 3_000_000,
            app: "1.3.0".into(),
            caps: ClientCaps {
                jellyfin: true,
                ..ClientCaps::default()
            },
        };
        let json = view.to_json();
        assert_eq!(
            json,
            json!({
                "id": "m1", "name": "a", "avatarHash": "abc", "ready": true,
                "inSet": false, "buffered": 2.5, "presence": "gone",
                "goneSince": "2026-01-01T12:00:00.000Z",
                "jf": {"srv": true}, "host": true, "error": "Not allowed (403)",
                "rate": 3000000, "app": "1.3.0", "caps": {"jellyfin": true}
            })
        );
        assert!(!json.as_object().unwrap().contains_key("out"));
        assert!(!json.as_object().unwrap().contains_key("stale"));
        let back = MemberView::from_json(&json).unwrap();
        assert_eq!(back, view);

        // goneSince only rides while presence is gone.
        let mut watching = view.clone();
        watching.presence = Presence::Watching;
        let json = watching.to_json();
        assert!(!json.as_object().unwrap().contains_key("goneSince"));
        let parsed = MemberView::from_json(&json).unwrap();
        assert_eq!(parsed.gone_since, None);
    }

    #[test]
    fn member_view_from_json_defaults_and_sanitizes() {
        let parsed = MemberView::from_json(&json!({
            "id": "m1", "name": "a", "buffered": 0, "presence": "mystery",
            "rate": -5, "app": "  My\nApp  ", "error": "  bad\tplayer  ",
            "jf": {"ok": true, "bad": 1}, "host": "yes"
        }))
        .unwrap();
        assert_eq!(parsed.presence, Presence::Watching);
        assert!(!parsed.ready);
        assert!(!parsed.in_set);
        assert_eq!(parsed.rate, 0);
        assert_eq!(parsed.app, "My App");
        assert_eq!(parsed.error, "bad player");
        assert_eq!(parsed.jf.get("ok"), Some(&true));
        assert_eq!(parsed.jf.len(), 1);
        assert!(!parsed.host);
        assert_eq!(
            MemberView::from_json(&json!({
                "id": "m1", "name": "a", "buffered": NON_FINITE_SENTINEL
            }))
            .unwrap_err()
            .message,
            "buffered must be finite"
        );
        assert_eq!(
            MemberView::from_json(&json!({"id": "m1", "buffered": 0}))
                .unwrap()
                .presence,
            Presence::Watching
        );
    }

    #[test]
    fn hold_reason_and_info_round_trip() {
        assert_eq!(HoldReason::Joining.as_str(), "joining");
        assert_eq!(HoldReason::Ready.to_string(), "ready");
        assert_eq!(
            HoldReason::parse(&json!("buffer")),
            Some(HoldReason::Buffer)
        );
        assert_eq!(
            HoldReason::parse(&json!("source")),
            Some(HoldReason::Source)
        );
        assert_eq!(HoldReason::parse(&json!("start")), Some(HoldReason::Start));
        assert_eq!(HoldReason::parse(&json!("nope")), None);
        assert_eq!(HoldReason::parse(&json!(7)), None);
        assert_eq!(HoldReason::ALL.len(), 5);

        let at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let hold = HoldInfo {
            reason: HoldReason::Joining,
            members: vec!["m2".into()],
            until: Some(at),
        };
        let json = hold.to_json();
        assert_eq!(
            json,
            json!({
                "reason": "joining", "members": ["m2"],
                "until": "2026-01-01T00:00:00.000Z"
            })
        );
        assert_eq!(HoldInfo::from_json(&json), Some(hold));

        let start = HoldInfo::new(HoldReason::Start);
        assert_eq!(start.to_json(), json!({"reason": "start", "members": []}));
        assert_eq!(HoldInfo::from_json(&start.to_json()), Some(start));

        let parsed = HoldInfo::from_json(&json!({
            "reason": "ready", "members": ["a", 7, null, "b"]
        }))
        .unwrap();
        assert_eq!(parsed.members, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(parsed.until, None);
        let parsed = HoldInfo::from_json(&json!({
            "reason": "buffer", "members": "nope", "until": "nope"
        }))
        .unwrap();
        assert!(parsed.members.is_empty());
        assert_eq!(parsed.until, None);
        assert_eq!(HoldInfo::from_json(&json!({"reason": "unknown"})), None);
        assert_eq!(HoldInfo::from_json(&json!(7)), None);
        assert_eq!(HoldInfo::from_json(&Value::Null), None);
    }

    #[test]
    fn queue_advance_round_trips_and_validates() {
        let at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let advance = QueueAdvance::new("q3", at, 10);
        let json = advance.to_json();
        assert_eq!(
            json,
            json!({"id": "q3", "at": "2026-01-01T00:00:00.000Z", "secs": 10})
        );
        assert_eq!(QueueAdvance::from_json(&json), Some(advance));

        assert_eq!(
            QueueAdvance::from_json(&json!({"id": "q3", "at": "2026-01-01T00:00:00.000Z"})),
            None
        );
        assert_eq!(
            QueueAdvance::from_json(&json!({"id": "q3", "secs": 10})),
            None
        );
        assert_eq!(
            QueueAdvance::from_json(&json!({
                "id": "q3", "at": "2026-01-01T00:00:00.000Z", "secs": -1
            })),
            None
        );
        assert_eq!(
            QueueAdvance::from_json(&json!({
                "id": "q3", "at": "2026-01-01T00:00:00.000Z", "secs": "10"
            })),
            None
        );
        assert_eq!(
            QueueAdvance::from_json(&json!({"id": "q3", "at": "nope", "secs": 10})),
            None
        );
        assert_eq!(
            QueueAdvance::from_json(&json!({
                "id": NON_FINITE_SENTINEL, "at": "2026-01-01T00:00:00.000Z", "secs": 10
            })),
            None
        );
        let fractional = QueueAdvance::from_json(&json!({
            "id": "q3", "at": "2026-01-01T00:00:00.000Z", "secs": 9.9
        }))
        .unwrap();
        assert_eq!(fractional.secs, 9);
        assert_eq!(QueueAdvance::from_json(&json!(7)), None);
        assert_eq!(QueueAdvance::from_json(&Value::Null), None);
    }

    #[test]
    fn media_art_and_view_helpers() {
        let art = MediaArt {
            poster: Some("p".into()),
            banner: Some("b".into()),
        };
        assert_eq!(art.to_json(), json!({"poster": "p", "banner": "b"}));
        assert_eq!(MediaArt::from_json(&art.to_json()), Some(art));
        let poster_only = MediaArt {
            poster: Some("p".into()),
            banner: None,
        };
        assert_eq!(poster_only.to_json(), json!({"poster": "p"}));
        assert!(!poster_only.is_empty());
        assert!(MediaArt::new().is_empty());
        assert_eq!(MediaArt::from_json(&json!(7)), None);

        let media = HelloMedia::new("x", 12, 99.5);
        let view = MediaView {
            media: media.clone(),
            swap_by: Some("m2".into()),
            art: Some(poster_only.clone()),
        };
        let json = view.to_json();
        assert_eq!(json["name"], "x");
        assert_eq!(json["swapBy"], "m2");
        assert_eq!(json["art"], json!({"poster": "p"}));
        let back = MediaView::from_json(&json).unwrap().unwrap();
        assert_eq!(back, view);
        assert_eq!(MediaView::from_json(&json!(7)).unwrap(), None);
        let plain = MediaView::new(media);
        assert!(!plain.to_json().as_object().unwrap().contains_key("swapBy"));
        assert!(!plain.to_json().as_object().unwrap().contains_key("art"));
    }

    #[test]
    fn state_broadcast_streams_the_same_group_overrides_as_group_write() {
        let mut state = StateBroadcast::default();
        state
            .members
            .push(MemberView::new("m", "name", true, true, 1.0));
        state
            .members
            .push(MemberView::new("n", "other", true, false, 0.0));
        state.hold = Some(HoldInfo::new(HoldReason::Buffer));
        let mut legacy = state.to_json();
        let mut group = crate::transport_v17::GroupState {
            wants_play: true,
            behind: 3.0,
            live_from: 4.0,
            queue_pass: vec!["m".into()],
            ..Default::default()
        };
        group.members.insert(
            "m".into(),
            crate::transport_v17::MemberState {
                loading: true,
                since: Some(state.server_time),
                color: Some("#abcd00".into()),
                ..Default::default()
            },
        );
        group.write(legacy.as_object_mut().unwrap());
        state.group = Some(group);
        let streamed = serde_json::to_string(&state).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&streamed).unwrap(),
            legacy
        );
    }

    #[test]
    fn state_broadcast_round_trips_all_fields() {
        let at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let media = parse_map(json!({"name": "Pilot", "size": 0, "duration": 0.0, "swapBy": "m1"}));
        let member = MemberView::new("m1", "alice", true, true, 4.0);
        let state = StateBroadcast {
            group: Default::default(),
            event_id: 7,
            transport: "playing".into(),
            position: 12.3,
            server_time: at,
            media_id: 2,
            media: Some(media),
            members: vec![member],
            seek_by: Some("m1".into()),
            seek_seq: Some(3),
            relay: true,
            relay_next: true,
            queue: Vec::new(),
            queue_play: Some("q3".into()),
            hold: Some(HoldInfo {
                reason: HoldReason::Joining,
                members: vec!["m2".into()],
                until: Some(at),
            }),
            advance: Some(QueueAdvance::new("q3", at, 10)),
        };
        let json = state.to_json();
        assert_eq!(json["t"], "state");
        assert_eq!(json["eventId"], 7);
        assert_eq!(json["transport"], "playing");
        assert_eq!(json["mediaId"], 2);
        assert_eq!(json["media"]["swapBy"], "m1");
        assert_eq!(json["seekBy"], "m1");
        assert_eq!(json["seekSeq"], 3);
        assert_eq!(json["relay"], true);
        assert_eq!(json["relayNext"], true);
        assert_eq!(json["queuePlay"], "q3");
        assert_eq!(json["hold"]["reason"], "joining");
        assert_eq!(
            json["advance"],
            json!({"id": "q3", "at": "2026-01-01T00:00:00.000Z", "secs": 10})
        );
        assert!(!json.as_object().unwrap().contains_key("queue"));
        let back = StateBroadcast::from_json(&json).unwrap();
        assert_eq!(back, state);
    }

    #[test]
    fn state_broadcast_defaults_and_optional_omission() {
        let state = StateBroadcast::from_json(&json!({"t": "state"})).unwrap();
        assert_eq!(state.event_id, 0);
        assert_eq!(state.transport, "held");
        assert_eq!(state.position, 0.0);
        assert_eq!(state.media_id, 0);
        assert_eq!(state.media, None);
        assert!(state.members.is_empty());
        assert_eq!(state.seek_by, None);
        assert_eq!(state.seek_seq, None);
        assert!(!state.relay);
        assert!(!state.relay_next);
        assert!(state.queue.is_empty());
        assert_eq!(state.queue_play, None);
        assert_eq!(state.hold, None);
        assert_eq!(state.advance, None);

        let plain = StateBroadcast::new(1, "held", 0.0, DateTime::<Utc>::UNIX_EPOCH, 1, vec![]);
        let json = plain.to_json();
        for key in [
            "media",
            "seekBy",
            "seekSeq",
            "relay",
            "relayNext",
            "queue",
            "queuePlay",
            "hold",
            "advance",
        ] {
            assert!(
                !json.as_object().unwrap().contains_key(key),
                "unexpected {key}"
            );
        }
        assert_eq!(json["members"], json!([]));
        let back = StateBroadcast::from_json(&json).unwrap();
        assert!(!back.relay);
        assert!(!back.relay_next);
        assert!(StateBroadcast::from_json(&json!({"t": "welcome"})).is_err());
    }

    #[test]
    fn state_broadcast_parses_members_queue_and_new_fields() {
        let json = json!({
            "t": "state",
            "eventId": 1,
            "transport": "held",
            "position": 0,
            "serverTime": "2026-01-01T00:00:00.000Z",
            "mediaId": 2,
            "media": {"name": "Pilot", "size": 0, "duration": 0.0},
            "members": [
                {"id": "m1", "name": "a", "ready": false, "inSet": false, "buffered": 0, "jf": {"abc123": false}},
                {"id": "m2", "name": "b", "ready": false, "inSet": false, "buffered": 0},
                "not a member"
            ],
            "relay": true,
            "relayNext": true,
            "queue": [
                {"id": "q1", "media": {"name": "x", "size": 0, "duration": 0.0, "url": "https://x/y"},
                 "how": "direct", "title": "x"},
                {"id": "q2", "media": "bad", "how": "nope", "title": "bad"}
            ],
            "queuePlay": "q1",
            "advance": {"id": "q1", "at": "2026-01-01T00:00:00.000Z", "secs": 10}
        });
        let state = StateBroadcast::from_json(&json).unwrap();
        assert_eq!(state.members.len(), 2);
        assert_eq!(state.members[0].jf.get("abc123"), Some(&false));
        assert!(state.members[1].jf.is_empty());
        assert!(state.relay);
        assert!(state.relay_next);
        assert_eq!(state.queue.len(), 1);
        assert_eq!(state.queue_play.as_deref(), Some("q1"));
        assert_eq!(state.advance.as_ref().unwrap().secs, 10);
        assert_eq!(state.media.as_ref().unwrap()["name"], "Pilot");
        let state_json = state.to_json();
        assert_eq!(state_json["queue"][0]["id"], "q1");

        // Round trip keeps the queue and the play request.
        let back = StateBroadcast::from_json(&state_json).unwrap();
        assert_eq!(back, state);

        let err =
            StateBroadcast::from_json(&json!({"t": "state", "position": NON_FINITE_SENTINEL}))
                .unwrap_err();
        assert_eq!(err.message, "position must be finite");
        let err = StateBroadcast::from_json(&json!({
            "t": "state",
            "members": [{"id": "m", "buffered": NON_FINITE_SENTINEL}]
        }))
        .unwrap_err();
        assert_eq!(err.message, "buffered must be finite");
        let err = StateBroadcast::from_json(&json!({"t": "state", "seekSeq": NON_FINITE_SENTINEL}))
            .unwrap_err();
        assert_eq!(err.message, "seekSeq must be finite");
        let err = StateBroadcast::from_json(&json!({"t": "state", "eventId": NON_FINITE_SENTINEL}))
            .unwrap_err();
        assert_eq!(err.message, "eventId must be finite");
    }

    #[test]
    fn state_broadcast_buffer_need_at_matches_the_dart_cases() {
        let t0 = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let state = StateBroadcast {
            event_id: 1,
            transport: "playing".into(),
            position: 0.0,
            server_time: t0,
            media_id: 1,
            media: Some(parse_map(json!({"name": "clip", "duration": 6.0}))),
            members: vec![],
            ..StateBroadcast::default()
        };
        assert!((state.buffer_need_at(t0) - 4.0).abs() < 1e-9);
        assert!((state.buffer_need_at(t0 + chrono::Duration::seconds(3)) - 1.0).abs() < 1e-9);
        assert!((state.buffer_need_at(t0 + chrono::Duration::seconds(5))).abs() < 1e-9);

        let mut held = state.clone();
        held.transport = "held".into();
        assert!((held.buffer_need_at(t0 + chrono::Duration::seconds(3)) - 4.0).abs() < 1e-9);

        let mut finished = state.clone();
        finished.transport = "finished".into();
        assert!(finished.buffer_need_at(t0).abs() < 1e-9);

        let mut unknown = state;
        unknown.media = Some(parse_map(json!({"name": "clip", "duration": 0})));
        assert!((unknown.buffer_need_at(t0) - 4.0).abs() < 1e-9);
    }

    #[test]
    fn feed_round_trips_copy_with_and_omits_empty() {
        let at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let feed = FeedMessage {
            missed: Default::default(),
            actor: "alice".into(),
            action: "queue-add".into(),
            target: Some("Show".into()),
            reason: "why".into(),
            at,
            actor_id: "m1".into(),
            target_id: "m2".into(),
            seq: 12,
            replayed: false,
        };
        let json = feed.to_json();
        assert_eq!(
            json,
            json!({
                "t": "feed", "seq": 12, "actor": "alice", "actorId": "m1",
                "action": "queue-add", "target": "Show", "targetId": "m2",
                "reason": "why", "at": "2026-01-01T00:00:00.000Z"
            })
        );
        assert!(!json.as_object().unwrap().contains_key("replayed"));
        let back = FeedMessage::from_json(&json).unwrap();
        assert_eq!(back, feed);

        let minimal = FeedMessage::new("a", "join", at);
        let json = minimal.to_json();
        assert_eq!(
            json,
            json!({
                "t": "feed", "seq": 0, "actor": "a", "action": "join",
                "reason": "", "at": "2026-01-01T00:00:00.000Z"
            })
        );
        for key in ["actorId", "target", "targetId", "replayed"] {
            assert!(
                !json.as_object().unwrap().contains_key(key),
                "unexpected {key}"
            );
        }
        assert_eq!(FeedMessage::from_json(&minimal.to_json()).unwrap(), minimal);

        let replayed = minimal.copy_with(Some(3), Some(true));
        assert_eq!(replayed.seq, 3);
        assert!(replayed.replayed);
        assert_eq!(
            FeedMessage::from_json(&replayed.to_json()).unwrap(),
            replayed
        );
        assert_eq!(replayed.to_json()["replayed"], true);
        assert_eq!(minimal.copy_with(None, None), minimal);
        assert!(FeedMessage::from_json(&json!({"t": "state"})).is_err());
        assert_eq!(
            FeedMessage::from_json(&json!({"t": "feed", "seq": NON_FINITE_SENTINEL}))
                .unwrap_err()
                .message,
            "seq must be finite"
        );
        let fallback = FeedMessage::from_json(&json!({"t": "feed", "at": "nope"})).unwrap();
        assert!(fallback.at >= DateTime::<Utc>::UNIX_EPOCH);
        assert!(fallback.actor_id.is_empty());
        let non_target = FeedMessage::from_json(&json!({"t": "feed", "target": 7})).unwrap();
        assert_eq!(non_target.target, None);
    }

    #[test]
    fn sync_event_round_trips_and_checks_finite_position() {
        let event = SyncEvent {
            kind: "seek".into(),
            position: 42.0,
            do_seek: true,
            ignoring_on_the_fly: 7,
        };
        let json = event.to_json();
        assert_eq!(
            json,
            json!({
                "t": "event", "kind": "seek", "position": 42.0, "doSeek": true,
                "ignoringOnTheFly": 7
            })
        );
        assert_eq!(SyncEvent::from_json(&json).unwrap(), event);
        let default = SyncEvent::from_json(&json!({"t": "event"})).unwrap();
        assert_eq!(
            (
                default.position,
                default.do_seek,
                default.ignoring_on_the_fly
            ),
            (0.0, false, 0)
        );
        assert_eq!(default.kind, "");
        assert!(SyncEvent::from_json(&json!({"t": "feed"})).is_err());
        assert_eq!(
            SyncEvent::from_json(&json!({"t": "event", "position": NON_FINITE_SENTINEL}))
                .unwrap_err()
                .message,
            "position must be finite"
        );
    }

    #[test]
    fn datetime_parse_and_format_match_iso8601_utc() {
        let dt = parse_datetime(&json!("2026-01-01T00:00:00.000Z")).unwrap();
        assert_eq!(format_datetime(&dt), "2026-01-01T00:00:00.000Z");
        let dt = parse_datetime(&json!("2026-01-01T02:00:00+02:00")).unwrap();
        assert_eq!(format_datetime(&dt), "2026-01-01T00:00:00.000Z");
        let dt = parse_datetime(&json!("2026-01-01T00:00:00.123456Z")).unwrap();
        assert_eq!(format_datetime(&dt), "2026-01-01T00:00:00.123456Z");
        let dt = parse_datetime(&json!("2026-01-01")).unwrap();
        assert_eq!(format_datetime(&dt), "2026-01-01T00:00:00.000Z");
        let dt = parse_datetime(&json!("2026-01-01T00:00:00")).unwrap();
        assert_eq!(format_datetime(&dt), "2026-01-01T00:00:00.000Z");
        assert_eq!(parse_datetime(&json!("nope")), None);
        assert_eq!(parse_datetime(&json!(7)), None);
        assert_eq!(parse_datetime(&Value::Null), None);
        assert_eq!(parse_datetime(&json!(NON_FINITE_SENTINEL)), None);
    }

    #[test]
    fn parse_client_frame_dispatches_every_known_type() {
        let frames = [
            (
                json!({"t": "hello", "secret": "", "user": {"name": "a"}}),
                "hello",
            ),
            (json!({"t":"play"}), "play"),
            (json!({"t":"pause"}), "pause"),
            (json!({"t":"continue"}), "continue"),
            (json!({"t": "seek", "position": 1.0}), "seek"),
            (
                json!({
                    "t": "swap",
                    "media": {"name": "x", "size": 0, "duration": 0.0, "url": "https://x"}
                }),
                "swap",
            ),
            (
                json!({"t": "report", "position": 0, "buffered": 0, "eventId": 0}),
                "report",
            ),
            (json!({"t": "ping", "c": 1}), "ping"),
            (json!({"t": "chat", "text": "hi"}), "chat"),
            (json!({"t": "presence", "state": "out"}), "presence"),
            (json!({"t": "bye"}), "bye"),
            (json!({"t": "nudge", "target": "m2"}), "nudge"),
            (json!({"t": "profile", "name": "b"}), "profile"),
            (json!({"t": "art", "mediaId": 1}), "art"),
            (
                json!({
                    "t": "queue", "op": "add",
                    "item": {
                        "media": {"name": "x", "size": 0, "duration": 0.0, "url": "https://x/y"},
                        "how": "direct", "title": "x"
                    }
                }),
                "queue",
            ),
        ];
        for (value, expected_type) in frames {
            let result = parse_client_frame(&value);
            let frame = result
                .frame()
                .unwrap_or_else(|| panic!("{expected_type} did not parse: {result:?}"));
            assert_eq!(frame.to_json()["t"].as_str(), Some(expected_type));
        }
    }

    #[test]
    fn parse_client_frame_ignores_unknown_missing_and_non_objects() {
        assert!(parse_client_frame(&Value::Null).is_ignored());
        assert!(parse_client_frame(&json!("hello")).is_ignored());
        assert!(parse_client_frame(&json!([{"t": "seek"}])).is_ignored());
        assert!(parse_client_frame(&json!({})).is_ignored());
        assert!(parse_client_frame(&json!({"t": 7})).is_ignored());
        assert!(parse_client_frame(&json!({"t": "teleport"})).is_ignored());
        assert!(parse_client_frame(&json!({"t": "state"})).is_ignored());
    }

    #[test]
    fn parse_client_frame_refuses_malformed_known_frames_with_for() {
        let cases: Vec<(Value, &str, Option<&str>)> = vec![
            (
                json!({"t": "seek", "position": "x"}),
                "seek",
                Some("bad message: position must be a number"),
            ),
            (
                json!({"t": "swap"}),
                "swap",
                Some("bad message: swap missing media"),
            ),
            (
                json!({"t": "presence", "state": "gone"}),
                "presence",
                Some("bad message: presence state must be in, brb, afk or out"),
            ),
            (
                json!({"t": "art", "mediaId": NON_FINITE_SENTINEL}),
                "art",
                Some("bad message: mediaId must be finite"),
            ),
            (json!({"t": "queue", "op": "nope"}), "queue", None),
            (json!({"t": "queue", "op": "add"}), "queue", None),
        ];
        for (value, expected_for, expected_message) in cases {
            let result = parse_client_frame(&value);
            let err = result
                .error()
                .unwrap_or_else(|| panic!("{expected_for} did not refuse"))
                .clone();
            assert_eq!(err.code, ErrCode::Bad);
            assert_eq!(err.for_type.as_deref(), Some(expected_for));
            match expected_message {
                Some(message) => assert_eq!(err.message, message),
                None => assert!(err.message.starts_with("bad message: ")),
            }
            let wire = err.to_json();
            assert_eq!(wire["t"], "err");
            assert_eq!(wire["code"], "bad");
            assert_eq!(wire["for"].as_str(), Some(expected_for));
        }
    }

    #[test]
    fn parse_client_frame_hello_error_uses_bad_hello() {
        let result = parse_client_frame(&json!({"t": "hello"}));
        let err = result.error().unwrap();
        assert_eq!(err.code, ErrCode::Bad);
        assert_eq!(err.for_type.as_deref(), Some("hello"));
        assert!(err.message.starts_with("bad hello: "));
        assert_eq!(err.to_error_frame().for_type.as_deref(), Some("hello"));
    }

    #[test]
    fn parse_client_frame_enforces_avatar_and_chat_limits() {
        let small = "A".repeat(10);
        let cap = crate::constants::RelayConstants::MAX_AVATAR_BYTES;
        let at_limit = "A".repeat(cap);
        let over_limit = "A".repeat(cap + 1);

        let result = parse_client_frame(&json!({"t": "profile", "avatar": small}));
        assert!(matches!(
            result,
            ParseResult::Frame(ClientFrame::Profile(_))
        ));
        let result = parse_client_frame(&json!({"t": "profile", "avatar": at_limit}));
        assert!(matches!(
            result,
            ParseResult::Frame(ClientFrame::Profile(_))
        ));
        let result = parse_client_frame(&json!({"t": "profile", "avatar": over_limit}));
        let err = result.error().unwrap();
        assert_eq!(err.code, ErrCode::Rejected);
        assert_eq!(err.for_type.as_deref(), Some("profile"));
        assert_eq!(err.message, "rejected: avatar too large");

        let result =
            parse_client_frame(&json!({"t": "hello", "user": {"name": "a", "avatar": over_limit}}));
        let err = result.error().unwrap();
        assert_eq!(err.code, ErrCode::Rejected);
        assert_eq!(err.for_type.as_deref(), Some("hello"));
        assert_eq!(err.message, "rejected: avatar too large");

        let long_text = "c".repeat(600);
        let result = parse_client_frame(&json!({"t": "chat", "text": long_text}));
        let frame = result.frame().unwrap();
        match frame {
            ClientFrame::Chat(chat) => assert_eq!(chat.text.len(), 500),
            other => panic!("not chat: {other:?}"),
        }
        let result = parse_client_frame(
            &json!({"t": "chat", "text": "hi", "from": "spoof", "fromId": "m9"}),
        );
        match result.frame().unwrap() {
            ClientFrame::Chat(chat) => {
                assert_eq!(chat.text, "hi");
                assert_eq!(chat.from, None);
                assert_eq!(chat.from_id, None);
            }
            other => panic!("not chat: {other:?}"),
        }
    }

    #[test]
    fn parse_client_frame_str_handles_non_finite_literals_like_dart() {
        let result = parse_client_frame_str(r#"{"t":"seek","position":1e400}"#);
        let err = result.error().unwrap();
        assert_eq!(err.code, ErrCode::Bad);
        assert_eq!(err.for_type.as_deref(), Some("seek"));
        assert_eq!(err.message, "bad message: position must be finite");

        let result = parse_client_frame_str(
            r#"{"t":"report","position":1e400,"buffered":1e400,"eventId":0}"#,
        );
        let err = result.error().unwrap();
        assert_eq!(err.code, ErrCode::Bad);
        assert_eq!(err.for_type.as_deref(), Some("report"));
        assert_eq!(err.message, "bad message: position must be finite");

        let result = parse_client_frame_str(r#"{"t":"seek","position":-1e400}"#);
        assert_eq!(
            result.error().unwrap().message,
            "bad message: position must be finite"
        );

        // EOF and plain syntax errors stay ignored.
        assert!(parse_client_frame_str("not json").is_ignored());
        assert!(parse_client_frame_str("").is_ignored());
        assert!(parse_client_frame_str(r#"{"t":"seek","position":}"#).is_ignored());

        // A number that fits is parsed normally.
        let result = parse_client_frame_str(r#"{"t":"seek","position":5,"seq":2}"#);
        match result.frame().unwrap() {
            ClientFrame::Seek(seek) => {
                assert_eq!(seek.position, 5.0);
                assert_eq!(seek.seq, 2);
            }
            other => panic!("not seek: {other:?}"),
        }

        // Number-like text inside strings is never rewritten.
        let result = parse_client_frame_str(r#"{"t":"chat","text":"1e400 is big"}"#);
        match result.frame().unwrap() {
            ClientFrame::Chat(chat) => assert_eq!(chat.text, "1e400 is big"),
            other => panic!("not chat: {other:?}"),
        }
        // Non-finite in a media ref numeric id is dropped like Dart's n().
        let result = parse_client_frame_str(
            r#"{"t":"swap","media":{"name":"x","size":0,"duration":0,"url":"https://x","ref":{"kind":"movie","anilistId":1e400}}}"#,
        );
        match result.frame().unwrap() {
            ClientFrame::Swap(swap) => {
                assert_eq!(swap.media.r#ref.as_ref().unwrap().anilist_id, None);
            }
            other => panic!("not swap: {other:?}"),
        }
        // ...but a non-finite value in a string-typed field counts as absent.
        let result = parse_client_frame_str(
            r#"{"t":"swap","media":{"name":"x","size":0,"duration":0,"url":"https://x","ref":{"kind":"movie","title":1e400}}}"#,
        );
        match result.frame().unwrap() {
            ClientFrame::Swap(swap) => {
                assert_eq!(swap.media.r#ref.as_ref().unwrap().title, "");
            }
            other => panic!("not swap: {other:?}"),
        }
    }

    #[test]
    fn parse_client_frame_str_parses_valid_frames_and_ignores_arrays() {
        let result = parse_client_frame_str(r#"{"t":"ping","c":1767225600000}"#);
        match result.frame().unwrap() {
            ClientFrame::Ping(ping) => assert_eq!(ping.client_ms, 1_767_225_600_000),
            other => panic!("not ping: {other:?}"),
        }
        assert!(parse_client_frame_str("[]").is_ignored());
        assert!(parse_client_frame_str("42").is_ignored());
    }

    #[test]
    fn parse_server_frame_dispatches_and_serializes() {
        let frames = vec![
            json!({
                "t": "welcome", "token": "t", "memberId": "m1", "proto": 16,
                "grace": 600, "resumed": false, "instance": ""
            }),
            json!({
                "t": "state", "eventId": 1, "transport": "held", "position": 0.0,
                "serverTime": "2026-01-01T00:00:00.000Z", "mediaId": 1, "members": []
            }),
            json!({
                "t": "feed", "seq": 1, "actor": "a", "action": "join", "reason": "",
                "at": "2026-01-01T00:00:00.000Z"
            }),
            json!({"t": "chat", "text": "hi", "from": "bob", "fromId": "m2"}),
            json!({"t": "nudge", "from": "m2", "name": "Alice"}),
            json!({"t": "pong", "c": 5, "s": 7}),
            json!({"t": "err", "code": "bad", "message": "bad message: x", "for": "seek"}),
        ];
        for frame in frames {
            let result = parse_server_frame(&frame);
            let parsed = result
                .frame()
                .unwrap_or_else(|| panic!("did not parse: {result:?}"));
            assert_eq!(parsed.to_json(), frame);
        }
        assert!(parse_server_frame(&json!({"t": "ready"})).is_ignored());
        assert!(parse_server_frame(&json!({"t": 7})).is_ignored());
        assert!(parse_server_frame(&json!([])).is_ignored());
    }

    #[test]
    fn parse_server_frame_refuses_malformed_and_str_handles_non_finite() {
        let result = parse_server_frame(&json!({"t": "state", "position": "x"}));
        let err = result.error().unwrap();
        assert_eq!(err.code, ErrCode::Bad);
        assert_eq!(err.for_type.as_deref(), Some("state"));
        assert_eq!(err.message, "bad message: position must be a number");

        let result = parse_server_frame_str(
            r#"{"t":"state","serverTime":"2026-01-01T00:00:00.000Z","position":1e400}"#,
        );
        let err = result.error().unwrap();
        assert_eq!(err.for_type.as_deref(), Some("state"));
        assert_eq!(err.message, "bad message: position must be finite");

        assert!(parse_server_frame_str("nope").is_ignored());
        let chat = parse_server_frame_str(r#"{"t":"chat","text":"hi","from":"bob"}"#)
            .into_frame()
            .unwrap();
        match chat {
            ServerFrame::Chat(chat) => {
                assert_eq!(chat.text, "hi");
                assert_eq!(chat.from.as_deref(), Some("bob"));
                assert_eq!(chat.from_id, None);
            }
            other => panic!("not chat: {other:?}"),
        }
    }

    #[test]
    fn frame_result_helpers() {
        let ok = parse_client_frame(&json!({"t": "bye"}));
        assert!(!ok.is_ignored());
        assert!(ok.error().is_none());
        assert!(matches!(ok.frame(), Some(ClientFrame::Bye(_))));
        assert!(ok.into_error_frame().is_none());

        let ignored = parse_client_frame(&json!({"t": "nope"}));
        assert!(ignored.is_ignored());
        assert!(ignored.frame().is_none());
        assert!(ignored.error().is_none());

        let refused = parse_client_frame(&json!({"t": "seek", "position": NON_FINITE_SENTINEL}));
        let err = refused.error().unwrap();
        assert_eq!(err.code, ErrCode::Bad);
        let wire = refused.into_error_frame().unwrap();
        assert_eq!(wire.code, Some(ErrCode::Bad));
        assert_eq!(wire.for_type.as_deref(), Some("seek"));
        assert_eq!(wire.message, "bad message: position must be finite");
    }

    #[test]
    fn serde_bridges_match_wire_json() {
        let media = HelloMedia {
            live: Default::default(),
            name: "x".into(),
            size: 12,
            duration: 44.5,
            url: Some("https://x/y".into()),
            jellyfin: None,
            relay: None,
            r#ref: Some(MediaRef {
                kind: "movie".into(),
                title: "X".into(),
                ..MediaRef::default()
            }),
        };
        let value = serde_json::to_value(&media).unwrap();
        assert_eq!(value, media.to_json());
        let back: HelloMedia = serde_json::from_value(value).unwrap();
        assert_eq!(back, media);

        let member = MemberView::new("m1", "alice", true, true, 4.0);
        let value = serde_json::to_value(&member).unwrap();
        assert_eq!(value, member.to_json());
        let back: MemberView = serde_json::from_value(value).unwrap();
        assert_eq!(back, member);

        let restore: SwapRestore =
            serde_json::from_value(json!({"position": 5.0, "transport": "finished"})).unwrap();
        assert_eq!(restore.position, 5.0);
        assert_eq!(restore.transport, "finished");
        assert_eq!(serde_json::to_value(&restore).unwrap(), restore.to_json());

        let state = StateBroadcast {
            event_id: 3,
            transport: "playing".into(),
            position: 1.0,
            server_time: DateTime::<Utc>::UNIX_EPOCH,
            media_id: 2,
            media: Some(parse_map(json!({"name": "x", "size": 0, "duration": 0.0}))),
            members: vec![member],
            ..StateBroadcast::default()
        };
        let value = serde_json::to_value(&state).unwrap();
        assert_eq!(value, state.to_json());
        let back: StateBroadcast = serde_json::from_value(value).unwrap();
        assert_eq!(back, state);

        let feed = FeedMessage::new("a", "join", DateTime::<Utc>::UNIX_EPOCH);
        let value = serde_json::to_value(&feed).unwrap();
        assert_eq!(value, feed.to_json());
        let back: FeedMessage = serde_json::from_value(value).unwrap();
        assert_eq!(back, feed);

        let relay = MediaRelay {
            tracks: vec![
                RelayTrackSpec::new("video", false),
                RelayTrackSpec::new("audio", false),
            ],
            ..MediaRelay::default()
        };
        let back: MediaRelay =
            serde_json::from_value(serde_json::to_value(&relay).unwrap()).unwrap();
        assert_eq!(back, relay);

        assert_eq!(serde_json::to_value(ErrCode::Full).unwrap(), json!("full"));
        assert_eq!(
            serde_json::from_value::<ErrCode>(json!("full")).unwrap(),
            ErrCode::Full
        );
        assert!(serde_json::from_value::<ErrCode>(json!("nope")).is_err());
        assert_eq!(
            serde_json::to_value(HoldReason::Joining).unwrap(),
            json!("joining")
        );
        assert_eq!(
            serde_json::from_value::<HoldReason>(json!("joining")).unwrap(),
            HoldReason::Joining
        );
        assert!(serde_json::from_value::<HoldReason>(json!("nope")).is_err());

        let media_ref: MediaRef = serde_json::from_value(json!({"kind": "movie"})).unwrap();
        assert_eq!(media_ref.kind, "movie");
        assert!(serde_json::from_value::<MediaRef>(json!({"kind": "trailer"})).is_err());
        let track: RelayTrackSpec =
            serde_json::from_value(json!({"kind": "audio", "as": "pieces"})).unwrap();
        assert_eq!(track, RelayTrackSpec::new("audio", true));
        assert!(serde_json::from_value::<RelayTrackSpec>(json!({"kind": "nope"})).is_err());
        let caps: ClientCaps = serde_json::from_value(json!({"source": true})).unwrap();
        assert!(caps.source);
        assert!(!caps.jellyfin);
    }

    #[test]
    fn hello_media_deserialize_is_lenient_about_wrong_types() {
        let media: HelloMedia =
            serde_json::from_value(json!({"name": "x", "size": "nope", "duration": "nope"}))
                .unwrap();
        assert_eq!(media.size, 0);
        assert_eq!(media.duration, 0.0);
        assert_eq!(media.name, "x");
        let media: HelloMedia = serde_json::from_value(json!({"duration": 5})).unwrap();
        assert_eq!(media.duration, 5.0);
        assert!(
            serde_json::from_value::<HelloMedia>(json!({
                "duration": NON_FINITE_SENTINEL
            }))
            .is_err()
        );
        assert!(serde_json::from_value::<HelloMedia>(json!("nope")).is_err());
    }

    #[test]
    fn parse_client_frame_cleans_names_and_checks_queue_fields() {
        let result =
            parse_client_frame(&json!({"t": "hello", "secret": "", "user": {"name": "  alice  "}}));
        match result.frame().unwrap() {
            ClientFrame::Hello(hello) => assert_eq!(hello.user.name, "alice"),
            other => panic!("not hello: {other:?}"),
        }
        let result =
            parse_client_frame(&json!({"t": "hello", "secret": "", "user": {"name": "   "}}));
        match result.frame().unwrap() {
            ClientFrame::Hello(hello) => assert_eq!(hello.user.name, "?"),
            other => panic!("not hello: {other:?}"),
        }
        let result = parse_client_frame(&json!({"t": "profile", "name": "  bob  "}));
        match result.frame().unwrap() {
            ClientFrame::Profile(profile) => assert_eq!(profile.name.as_deref(), Some("bob")),
            other => panic!("not profile: {other:?}"),
        }

        let huge_ref = json!({
            "t": "queue", "op": "add",
            "item": {
                "media": {
                    "name": "x", "size": 0, "duration": 0.0, "url": "https://x/y",
                    "ref": {"kind": "movie", "title": "x".repeat(3000)}
                },
                "how": "direct", "title": "x"
            }
        });
        let err = parse_client_frame(&huge_ref).error().unwrap().clone();
        assert_eq!(err.code, ErrCode::Bad);
        assert_eq!(err.for_type.as_deref(), Some("queue"));
        assert_eq!(err.message, "bad message: media.ref too large");

        let non_finite = json!({
            "t": "queue", "op": "add",
            "item": {
                "media": {
                    "name": "x", "size": 0,
                    "duration": NON_FINITE_SENTINEL, "url": "https://x/y"
                },
                "how": "direct", "title": "x"
            }
        });
        let err = parse_client_frame(&non_finite).error().unwrap().clone();
        assert_eq!(err.code, ErrCode::Bad);
        assert_eq!(err.message, "bad message: duration must be finite");

        let bad_to = json!({"t": "queue", "op": "move", "id": "q1", "to": NON_FINITE_SENTINEL});
        let err = parse_client_frame(&bad_to).error().unwrap().clone();
        assert_eq!(err.message, "bad message: to must be finite");

        // Unknown op is reported before the item's media.
        let unknown = json!({
            "t": "queue", "op": "nope",
            "item": {
                "media": {
                    "name": "x", "size": 0, "duration": 0.0,
                    "ref": {"kind": "movie", "title": "x".repeat(3000)}
                },
                "how": "direct", "title": "x"
            }
        });
        let err = parse_client_frame(&unknown).error().unwrap().clone();
        assert_eq!(err.message, "bad message: unknown queue op");

        let valid = json!({
            "t": "queue", "op": "add",
            "item": {
                "media": {"name": "x", "size": 0, "duration": 0.0, "url": "https://x/y"},
                "how": "direct", "title": "x"
            }
        });
        assert!(matches!(
            parse_client_frame(&valid),
            ParseResult::Frame(ClientFrame::Queue(_))
        ));
    }
}
