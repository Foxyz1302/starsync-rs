// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/queue.rs
//! Up next: what plays after the current media, held by the server for
//! everyone (see PROTOCOL.md "Queue"). Wire types, and [`EngineQueue`],
//! the server's list (pure, so the engine and tests share it).
//!
//! Port of `packages/core/lib/src/queue.dart`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;

use crate::constants::RelayConstants;
use crate::errors::ProtocolException;
use crate::protocol::{ErrCode, FeedMessage, HelloMedia, MemberView};
use crate::sync_engine::SyncEngine;
use crate::whats_next::may_add_continuation;

/// How a queued item plays, and so who can put it up when it comes up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueHow {
    /// A link everyone opens themselves: anyone puts it up.
    Direct,
    /// A link the server fetches: anyone puts it up (the server keeps the URL).
    Server,
    /// A link the adder's app reads and passes on: only the adder.
    Through,
    /// A file on the adder's computer: only the adder.
    File,
    /// A Jellyfin item: someone with an account on that server.
    Jellyfin,
}

impl QueueHow {
    /// The wire name (`how`), like the Dart enum's `name`.
    pub fn name(&self) -> &'static str {
        match self {
            QueueHow::Direct => "direct",
            QueueHow::Server => "server",
            QueueHow::Through => "through",
            QueueHow::File => "file",
            QueueHow::Jellyfin => "jellyfin",
        }
    }

    /// [`Some`] for a wire name this side knows, else [`None`].
    pub fn parse(v: &Value) -> Option<QueueHow> {
        match v.as_str() {
            Some("direct") => Some(QueueHow::Direct),
            Some("server") => Some(QueueHow::Server),
            Some("through") => Some(QueueHow::Through),
            Some("file") => Some(QueueHow::File),
            Some("jellyfin") => Some(QueueHow::Jellyfin),
            _ => None,
        }
    }

    /// Only the adder's app has what it needs (its file, its cookies).
    pub fn adder_only(&self) -> bool {
        matches!(self, QueueHow::Through | QueueHow::File)
    }
}

impl Serialize for QueueHow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl<'de> Deserialize<'de> for QueueHow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        QueueHow::parse(&v).ok_or_else(|| serde::de::Error::custom("unknown queue how"))
    }
}

/// One entry of Up next as everyone sees it. `media` is what the swap
/// puts up, without a URL for [`QueueHow::Server`], [`QueueHow::Through`]
/// and [`QueueHow::File`] (the server, or the adder's app, keeps it).
/// `key`: the adder's own handle for what it keeps (adder-only items).
/// `auto`: the continuation of media `for_media` (the next episode): at
/// most one, always after the others, replaced by a newer one, dropped by
/// any swap that does not put it up (wire `auto` and `for`).
#[derive(Debug, Clone, PartialEq)]
pub struct QueueItem {
    pub id: String,
    pub media: HelloMedia,
    pub how: QueueHow,
    pub title: String,
    /// A second line: the site, uploader or show; may be empty.
    pub sub: String,
    /// Seconds, 0 when unknown.
    pub duration: f64,
    /// Picture hash, served at `/i/...`; empty when none.
    pub thumb: String,
    /// Member id and name of who added it (the name as it was then).
    pub by: String,
    pub by_name: String,
    pub key: String,
    pub auto: bool,
    /// The `mediaId` an [`auto`](QueueItem::auto) item continues; 0 otherwise.
    pub for_media: i64,
}

impl QueueItem {
    /// Like the Dart constructor's required parameters; every other field
    /// starts empty.
    pub fn new(media: HelloMedia, how: QueueHow, title: impl Into<String>) -> QueueItem {
        QueueItem {
            id: String::new(),
            media,
            how,
            title: title.into(),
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

    /// The Dart `copyWith`: `None` leaves a field as it is (`how` cannot
    /// change). Parameters follow the field order, skipping `how`.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_with(
        &self,
        id: Option<String>,
        media: Option<HelloMedia>,
        title: Option<String>,
        sub: Option<String>,
        duration: Option<f64>,
        thumb: Option<String>,
        by: Option<String>,
        by_name: Option<String>,
        key: Option<String>,
        auto: Option<bool>,
        for_media: Option<i64>,
    ) -> QueueItem {
        QueueItem {
            id: id.unwrap_or_else(|| self.id.clone()),
            media: media.unwrap_or_else(|| self.media.clone()),
            how: self.how,
            title: title.unwrap_or_else(|| self.title.clone()),
            sub: sub.unwrap_or_else(|| self.sub.clone()),
            duration: duration.unwrap_or(self.duration),
            thumb: thumb.unwrap_or_else(|| self.thumb.clone()),
            by: by.unwrap_or_else(|| self.by.clone()),
            by_name: by_name.unwrap_or_else(|| self.by_name.clone()),
            key: key.unwrap_or_else(|| self.key.clone()),
            auto: auto.unwrap_or(self.auto),
            for_media: for_media.unwrap_or(self.for_media),
        }
    }

    /// The wire object (`toJson`); empty and default fields are left out.
    pub fn to_json_value(&self) -> Value {
        let mut m = Map::new();
        if !self.id.is_empty() {
            m.insert("id".into(), Value::String(self.id.clone()));
        }
        m.insert("media".into(), media_json(&self.media));
        m.insert("how".into(), Value::String(self.how.name().to_string()));
        m.insert("title".into(), Value::String(self.title.clone()));
        if !self.sub.is_empty() {
            m.insert("sub".into(), Value::String(self.sub.clone()));
        }
        if self.duration > 0.0 {
            if let Some(n) = serde_json::Number::from_f64(self.duration) {
                m.insert("duration".into(), Value::Number(n));
            }
        }
        if !self.thumb.is_empty() {
            m.insert("thumb".into(), Value::String(self.thumb.clone()));
        }
        if !self.by.is_empty() {
            m.insert("by".into(), Value::String(self.by.clone()));
        }
        if !self.by_name.is_empty() {
            m.insert("byName".into(), Value::String(self.by_name.clone()));
        }
        if !self.key.is_empty() {
            m.insert("key".into(), Value::String(self.key.clone()));
        }
        if self.auto {
            m.insert("auto".into(), Value::Bool(true));
            m.insert("for".into(), Value::from(self.for_media));
        }
        Value::Object(m)
    }

    /// [`Some`] when `j` is an item this side can read, else [`None`]
    /// (the Dart `fromJson`).
    pub fn from_json_value(j: &Value) -> Option<QueueItem> {
        let obj = j.as_object()?;
        let media = obj.get("media")?;
        if media.as_object().is_none() {
            return None;
        }
        let how = QueueHow::parse(obj.get("how")?)?;
        // Fill the fields HelloMedia always carries, so a queue item with a
        // bare media object parses like the Dart `HelloMedia.fromJson`.
        let mut media = media.clone();
        if let Some(mo) = media.as_object_mut() {
            if !mo.contains_key("name") {
                mo.insert("name".into(), Value::String(String::new()));
            }
            if !mo.contains_key("size") {
                mo.insert("size".into(), Value::from(0));
            }
            if !mo.contains_key("duration") {
                mo.insert("duration".into(), Value::from(0));
            }
        }
        let media: HelloMedia = serde_json::from_value(media).ok()?;
        let auto = obj.get("auto") == Some(&Value::Bool(true));
        let for_media = if auto {
            obj.get("for")
                .and_then(Value::as_f64)
                .filter(|f| f.is_finite())
                .map(|f| f.trunc() as i64)
                .unwrap_or(0)
        } else {
            0
        };
        Some(QueueItem {
            id: string_or_empty(obj.get("id")),
            media,
            how,
            title: string_or_empty(obj.get("title")),
            sub: string_or_empty(obj.get("sub")),
            duration: obj
                .get("duration")
                .and_then(Value::as_f64)
                .filter(|d| d.is_finite() && *d > 0.0)
                .unwrap_or(0.0),
            thumb: string_or_empty(obj.get("thumb")),
            by: string_or_empty(obj.get("by")),
            by_name: string_or_empty(obj.get("byName")),
            key: string_or_empty(obj.get("key")),
            auto,
            for_media,
        })
    }
}

fn string_or_empty(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or_default().to_string()
}

/// The `media` object as sent: whatever a `HelloMedia` serializes to.
fn media_json(media: &HelloMedia) -> Value {
    serde_json::to_value(media).unwrap_or(Value::Null)
}

impl Serialize for QueueItem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for QueueItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        Self::from_json_value(&v)
            .ok_or_else(|| serde::de::Error::custom("not a queue item this side can read"))
    }
}

/// Client to server: one change to Up next. `op` `add` (with `item`,
/// `next` = right after what plays instead of at the end, `thumb` base64
/// picture), `move` (`id` to index `to`), `remove` (`id`; `why` set when it
/// is skipped because it cannot play), `play` (`id` now), `skip` (the
/// first item now) or `cancel` (drops the [`QueueItem::auto`] item and the
/// countdown, `state.advance`, for everyone).
#[derive(Debug, Clone, PartialEq)]
pub struct QueueIntent {
    pub op: String,
    pub item: Option<QueueItem>,
    pub next: bool,
    pub thumb: String,
    pub id: String,
    pub to: i64,
    pub why: String,
}

/// The `op` values a `queue` message may carry (the Dart `ops` set).
pub const QUEUE_OPS: [&str; 6] = ["add", "move", "remove", "play", "skip", "cancel"];

impl QueueIntent {
    /// `add` at the end, without a picture (`next`/`thumb` unset; both are
    /// public fields the sender can set, or use [`QueueIntent::add_at`]).
    pub fn add(item: QueueItem) -> QueueIntent {
        QueueIntent::add_at(item, false, "")
    }

    /// `add` with the Dart constructor's optional parameters.
    pub fn add_at(item: QueueItem, next: bool, thumb: &str) -> QueueIntent {
        QueueIntent {
            op: "add".to_string(),
            item: Some(item),
            next,
            thumb: thumb.to_string(),
            id: String::new(),
            to: 0,
            why: String::new(),
        }
    }

    /// `move`: `id` to index `to` (the Dart `QueueIntent.move`).
    pub fn move_to(id: &str, to: i64) -> QueueIntent {
        QueueIntent {
            op: "move".to_string(),
            item: None,
            next: false,
            thumb: String::new(),
            id: id.to_string(),
            to,
            why: String::new(),
        }
    }

    /// `remove`: drops `id` (the Dart `QueueIntent.remove` without `why`).
    pub fn remove(id: &str) -> QueueIntent {
        QueueIntent::remove_why(id, "")
    }

    /// `remove` with `why` set: skipped because it cannot play.
    pub fn remove_why(id: &str, why: &str) -> QueueIntent {
        QueueIntent {
            op: "remove".to_string(),
            item: None,
            next: false,
            thumb: String::new(),
            id: id.to_string(),
            to: 0,
            why: why.to_string(),
        }
    }

    /// `play`: `id` now.
    pub fn play(id: &str) -> QueueIntent {
        QueueIntent {
            op: "play".to_string(),
            item: None,
            next: false,
            thumb: String::new(),
            id: id.to_string(),
            to: 0,
            why: String::new(),
        }
    }

    /// `skip`: the first item now.
    pub fn skip() -> QueueIntent {
        QueueIntent {
            op: "skip".to_string(),
            item: None,
            next: false,
            thumb: String::new(),
            id: String::new(),
            to: 0,
            why: String::new(),
        }
    }

    /// `cancel`: drops the continuation and the countdown for everyone.
    pub fn cancel() -> QueueIntent {
        QueueIntent {
            op: "cancel".to_string(),
            item: None,
            next: false,
            thumb: String::new(),
            id: String::new(),
            to: 0,
            why: String::new(),
        }
    }

    /// The wire object (`toJson`).
    pub fn to_json_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("t".into(), Value::String("queue".into()));
        m.insert("op".into(), Value::String(self.op.clone()));
        if let Some(item) = &self.item {
            m.insert("item".into(), item.to_json_value());
        }
        if self.op == "add" {
            m.insert(
                "at".into(),
                Value::String(if self.next { "next" } else { "end" }.into()),
            );
        }
        if !self.thumb.is_empty() {
            m.insert("thumb".into(), Value::String(self.thumb.clone()));
        }
        if !self.id.is_empty() {
            m.insert("id".into(), Value::String(self.id.clone()));
        }
        if self.op == "move" {
            m.insert("to".into(), Value::from(self.to));
        }
        if !self.why.is_empty() {
            m.insert("why".into(), Value::String(self.why.clone()));
        }
        Value::Object(m)
    }

    /// Reads a `queue` message; a [`ProtocolException`] when it is not one
    /// (the Dart `fromJson`, which throws).
    pub fn from_json(j: &Value) -> Result<QueueIntent, ProtocolException> {
        let Some(obj) = j.as_object() else {
            return Err(ProtocolException::new("not a queue intent"));
        };
        if obj.get("t").and_then(Value::as_str) != Some("queue") {
            return Err(ProtocolException::new("not a queue intent"));
        }
        let Some(op) = obj.get("op").and_then(Value::as_str) else {
            return Err(ProtocolException::new("unknown queue op"));
        };
        if !QUEUE_OPS.contains(&op) {
            return Err(ProtocolException::new("unknown queue op"));
        }
        let item = obj.get("item").and_then(QueueItem::from_json_value);
        if op == "add" && item.is_none() {
            return Err(ProtocolException::new("queue add needs an item"));
        }
        Ok(QueueIntent {
            op: op.to_string(),
            item,
            next: obj.get("at").and_then(Value::as_str) == Some("next"),
            thumb: string_or_empty(obj.get("thumb")),
            id: string_or_empty(obj.get("id")),
            to: finite_int(obj.get("to"), "to")?,
            why: obj
                .get("why")
                .and_then(Value::as_str)
                .map(|s| cut(s, QUEUE_WHY_MAX))
                .unwrap_or_default(),
        })
    }
}

/// The cut of a `remove`'s `why` (120 characters).
const QUEUE_WHY_MAX: usize = 120;

impl Serialize for QueueIntent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for QueueIntent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        Self::from_json(&v).map_err(serde::de::Error::custom)
    }
}

/// Reads an optional JSON number as an integer, 0 when absent; a
/// non-finite number is the `field must be finite` protocol error (the
/// Dart `finiteInt`).
fn finite_int(v: Option<&Value>, field: &str) -> Result<i64, ProtocolException> {
    let Some(f) = v.and_then(Value::as_f64) else {
        return Ok(0);
    };
    if !f.is_finite() {
        return Err(ProtocolException::new(format!("{field} must be finite")));
    }
    Ok(f.trunc() as i64)
}

/// One line: whitespace runs become single spaces, ends trimmed.
fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `s` on one line, at most `max` characters (the Dart `_cut`; cut by
/// character, where Dart cuts by UTF-16 code unit).
fn cut(s: &str, max: usize) -> String {
    let line = collapse(s);
    if line.chars().count() > max {
        line.chars().take(max).collect()
    } else {
        line
    }
}

/// Display text of a queued item: one line, at most
/// [`RelayConstants::MAX_QUEUE_TEXT_LENGTH`] characters.
pub fn clean_queue_text(s: &str) -> String {
    cut(s, max_queue_text_length())
}

/// The sibling `constants.rs` port may type these Dart `int` constants as
/// any integer kind; narrow them locally (`as` between integer primitives
/// always compiles).
#[allow(clippy::unnecessary_cast)]
fn max_queue_text_length() -> usize {
    RelayConstants::MAX_QUEUE_TEXT_LENGTH as usize
}

#[allow(clippy::unnecessary_cast)]
fn max_queue_items() -> usize {
    RelayConstants::MAX_QUEUE_ITEMS as usize
}

#[allow(clippy::unnecessary_cast)]
fn queue_play_timeout_secs() -> i64 {
    RelayConstants::QUEUE_PLAY_TIMEOUT_SECS as i64
}

/// Content hash of a picture: the first 16 hex chars of its sha256 (the
/// Dart `avatarHashOf`).
fn content_hash(bytes: &[u8]) -> String {
    let hex = hex::encode(Sha256::digest(bytes));
    hex[..16].to_string()
}

/// An item picture by content hash.
struct ThumbImage {
    hash: String,
    bytes: Arc<[u8]>,
}

impl ThumbImage {
    fn new(bytes: Vec<u8>) -> ThumbImage {
        ThumbImage {
            hash: content_hash(&bytes),
            bytes: bytes.into(),
        }
    }
}

struct Entry {
    item: QueueItem,
    /// A server-fetched link's URL: never broadcast.
    private_url: Option<String>,
    thumb: Option<ThumbImage>,
}

/// The server's Up next: items in order with server-assigned ids, and at
/// most one pending `play` request (an item someone asked to play now,
/// waiting for the member who can put it up). In memory only.
pub struct EngineQueue {
    entries: Vec<Entry>,
    next_id: i64,
    /// The queued item someone asked to play now (`state.queuePlay`).
    pub play: Option<String>,
    play_at: Option<DateTime<Utc>>,
}

impl Default for EngineQueue {
    fn default() -> EngineQueue {
        EngineQueue {
            entries: Vec::new(),
            next_id: 1,
            play: None,
            play_at: None,
        }
    }
}

impl EngineQueue {
    pub fn new() -> EngineQueue {
        EngineQueue::default()
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.item.id == id)
    }

    /// The `auto` item's position, if there is one.
    fn auto_index(&self) -> Option<usize> {
        self.entries.iter().position(|e| e.item.auto)
    }

    /// The current head, without materializing the rest of the queue.
    pub fn first(&self) -> Option<&QueueItem> {
        self.entries.first().map(|entry| &entry.item)
    }

    pub(crate) fn iter_items(&self) -> impl Iterator<Item = &QueueItem> {
        self.entries.iter().map(|e| &e.item)
    }

    /// The items in order.
    pub fn items(&self) -> Vec<QueueItem> {
        self.iter_items().cloned().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn has(&self, id: &str) -> bool {
        self.index_of(id).is_some()
    }

    /// The item with `id`, if any.
    pub fn item(&self, id: &str) -> Option<QueueItem> {
        self.index_of(id).map(|i| self.entries[i].item.clone())
    }

    /// The URL a server-fetched item keeps to itself.
    pub fn private_url_of(&self, id: &str) -> Option<&str> {
        self.index_of(id)
            .map(|i| self.entries[i].private_url.as_deref())
            .flatten()
    }

    /// The continuation item ([`QueueItem::auto`]), always last; [`None`]
    /// when none.
    pub fn auto(&self) -> Option<QueueItem> {
        self.auto_index().map(|i| self.entries[i].item.clone())
    }

    /// Adds `item` (already cleaned) with a fresh id, at the end (before
    /// the [`auto`](QueueItem::auto) item) or, with `next`, first. An
    /// [`auto`](QueueItem::auto) item goes last and replaces the earlier
    /// one. [`None`] when full ([`RelayConstants::MAX_QUEUE_ITEMS`]).
    pub fn add(
        &mut self,
        item: QueueItem,
        next: bool,
        private_url: Option<String>,
        thumb: Option<Vec<u8>>,
    ) -> Option<QueueItem> {
        let was_auto = item.auto;
        if was_auto {
            self.drop_auto();
        }
        if self.entries.len() >= max_queue_items() {
            return None;
        }
        let image = thumb.map(ThumbImage::new);
        let thumb_hash = image.as_ref().map(|t| t.hash.clone()).unwrap_or_default();
        let added = item.copy_with(
            Some(format!("q{}", self.next_id)),
            None,
            None,
            None,
            None,
            Some(thumb_hash),
            None,
            None,
            None,
            None,
            None,
        );
        self.next_id += 1;
        let entry = Entry {
            item: added.clone(),
            private_url,
            thumb: image,
        };
        if was_auto {
            self.entries.push(entry);
        } else if next {
            self.entries.insert(0, entry);
        } else {
            let at = self.auto_index().unwrap_or(self.entries.len());
            self.entries.insert(at, entry);
        }
        Some(added)
    }

    /// Drops the [`auto`](QueueItem::auto) item; returns it ([`None`]
    /// when there was none).
    pub fn drop_auto(&mut self) -> Option<QueueItem> {
        let i = self.auto_index()?;
        let entry = self.entries.remove(i);
        if self.play.as_deref() == Some(entry.item.id.as_str()) {
            self.clear_play();
        }
        Some(entry.item)
    }

    /// Moves `id` to `to` (clamped). False when unknown or unchanged.
    pub fn move_item(&mut self, id: &str, to: i64) -> bool {
        let Some(i) = self.index_of(id) else {
            return false;
        };
        // The auto item stays after the others: it does not move, nothing
        // moves past it.
        let a = self.auto_index();
        if Some(i) == a {
            return false;
        }
        let last = self.entries.len() - if a.is_none() { 1 } else { 2 };
        let target = to.clamp(0, last as i64) as usize;
        if target == i {
            return false;
        }
        let entry = self.entries.remove(i);
        self.entries.insert(target, entry);
        true
    }

    /// Removes `id`; returns it, or [`None`] when unknown.
    pub fn remove(&mut self, id: &str) -> Option<QueueItem> {
        let i = self.index_of(id)?;
        let entry = self.entries.remove(i);
        if self.play.as_deref() == Some(id) {
            self.clear_play();
        }
        Some(entry.item)
    }

    /// Someone asked to play `id` now: it moves first and waits for the
    /// member who can put it up ([`EngineQueue::play`]). False when
    /// unknown.
    pub fn request_play(&mut self, id: &str, now: DateTime<Utc>) -> bool {
        let Some(i) = self.index_of(id) else {
            return false;
        };
        if i > 0 {
            let entry = self.entries.remove(i);
            self.entries.insert(0, entry);
        }
        self.play = Some(id.to_string());
        self.play_at = Some(now);
        true
    }

    /// A swap happened: `id` (when it came from Up next) leaves the list,
    /// the [`auto`](QueueItem::auto) item goes too unless it is `id`, and
    /// any pending play request is over.
    pub fn swapped(&mut self, id: Option<&str>) {
        if self.auto().map(|q| q.id).as_deref() != id {
            self.drop_auto();
        }
        if let Some(id) = id {
            if let Some(i) = self.index_of(id) {
                self.entries.remove(i);
            }
        }
        self.clear_play();
    }

    /// A play request nobody acted on ends after
    /// [`RelayConstants::QUEUE_PLAY_TIMEOUT_SECS`]. Returns whether it
    /// changed.
    pub fn tick(&mut self, now: DateTime<Utc>) -> bool {
        let Some(at) = self.play_at else { return false };
        if self.play.is_none() {
            return false;
        }
        if (now - at).num_seconds() < queue_play_timeout_secs() {
            return false;
        }
        self.clear_play();
        true
    }

    fn clear_play(&mut self) {
        self.play = None;
        self.play_at = None;
    }

    /// Bytes of an item's picture by hash.
    pub fn thumb_for(&self, hash: &str) -> Option<&[u8]> {
        self.thumb_storage(hash).map(AsRef::as_ref)
    }

    pub(crate) fn thumb_storage(&self, hash: &str) -> Option<&Arc<[u8]>> {
        for entry in &self.entries {
            if let Some(t) = &entry.thumb {
                if t.hash == hash {
                    return Some(&t.bytes);
                }
            }
        }
        None
    }
}

/// Why a `queue` message was refused: the `err` the sender gets (the Dart
/// `(ErrCode, String)` record).
#[derive(Debug, Clone)]
pub struct QueueRefusal {
    pub code: ErrCode,
    pub message: String,
}

impl QueueRefusal {
    fn new(code: ErrCode, message: impl Into<String>) -> QueueRefusal {
        QueueRefusal {
            code,
            message: message.into(),
        }
    }
}

/// One feed line, as the engine's queue ops write them.
fn feed_line(
    actor: &str,
    actor_id: &str,
    action: &str,
    target: Option<&str>,
    reason: &str,
    at: DateTime<Utc>,
) -> FeedMessage {
    FeedMessage {
        missed: Default::default(),
        actor: actor.to_string(),
        action: action.to_string(),
        target: target.map(str::to_string),
        reason: reason.to_string(),
        at,
        actor_id: actor_id.to_string(),
        target_id: String::new(),
        seq: 0,
        replayed: false,
    }
}

/// The `queue` messages applied to the engine's queue, with their feed
/// lines (`queue-add`, `queue-remove`, `queue-skip`, `advance-cancel`),
/// then what's next ([`SyncEngine::whats_next`]). Each returns whether
/// the queue changed; [`SyncEngine::apply_queue_add_at`] a refusal for
/// the sender instead ([`None`] when added).
impl SyncEngine {
    /// See [`SyncEngine::apply_queue_add_at`] (the Dart
    /// `applyQueueAdd` without its optional parameters).
    pub fn apply_queue_add(&mut self, token: &str, item: QueueItem) -> Option<QueueRefusal> {
        self.apply_queue_add_at(token, item, false, None, None)
    }

    /// `item` is already cleaned by the server (see `cleanQueueAdd`). An
    /// [`auto`](QueueItem::auto) item must continue the current media
    /// (`for_media` = the engine's `media_id`) and come from who put it
    /// up or, when that member is not `in`, from the first member who is
    /// ([`may_add_continuation`]); it adds no feed line (it is no news).
    pub fn apply_queue_add_at(
        &mut self,
        token: &str,
        item: QueueItem,
        next: bool,
        private_url: Option<String>,
        thumb: Option<Vec<u8>>,
    ) -> Option<QueueRefusal> {
        let Some(member) = self.members.get(token) else {
            return None;
        };
        if item.auto {
            if self.media.is_none() || item.for_media != self.media_id {
                return Some(QueueRefusal::new(
                    ErrCode::Bad,
                    "bad message: an auto item must name the current media",
                ));
            }
            let views: Vec<MemberView> = self.members.values().map(|m| m.view(false)).collect();
            let swap_by_id = self
                .swap_by
                .as_deref()
                .and_then(|t| self.members.get(t))
                .map(|m| m.id.clone());
            if !may_add_continuation(&member.id, swap_by_id.as_deref(), &views) {
                return Some(QueueRefusal::new(
                    ErrCode::Forbidden,
                    "only who put this media up adds what continues it",
                ));
            }
        }
        let added = item.copy_with(
            None,
            None,
            None,
            None,
            None,
            None,
            Some(member.id.clone()),
            Some(member.name.clone()),
            None,
            None,
            None,
        );
        let added = match self.queue.add(added, next, private_url, thumb) {
            Some(added) => added,
            None => {
                return Some(QueueRefusal::new(
                    ErrCode::Full,
                    format!(
                        "Up next is full ({} items)",
                        RelayConstants::MAX_QUEUE_ITEMS
                    ),
                ));
            }
        };
        if !added.auto {
            self.feed.add(feed_line(
                &member.name,
                &member.id,
                "queue-add",
                Some(&added.title),
                "",
                self.now(),
            ));
        }
        self.whats_next();
        None
    }

    pub fn apply_queue_move(&mut self, token: &str, id: &str, to: i64) -> bool {
        if !self.members.contains_key(token) || !self.queue.move_item(id, to) {
            return false;
        }
        self.whats_next();
        true
    }

    /// Removed by hand (`queue-remove`); see
    /// [`SyncEngine::apply_queue_remove_with_reason`] for the skip.
    pub fn apply_queue_remove(&mut self, token: &str, id: &str) -> bool {
        self.apply_queue_remove_with_reason(token, id, "")
    }

    /// `why` set: skipped because it cannot play (`queue-skip`, with the
    /// reason), else removed by hand (`queue-remove`).
    pub fn apply_queue_remove_with_reason(&mut self, token: &str, id: &str, why: &str) -> bool {
        let Some(member) = self.members.get(token) else {
            return false;
        };
        let Some(gone) = self.queue.remove(id) else {
            return false;
        };
        let action = if why.is_empty() {
            "queue-remove"
        } else {
            "queue-skip"
        };
        self.feed.add(feed_line(
            &member.name,
            &member.id,
            action,
            Some(&gone.title),
            why,
            self.now(),
        ));
        self.whats_next();
        true
    }

    /// `play` (`id`) or `skip` (the first item, `id` empty).
    pub fn apply_queue_play(&mut self, token: &str, id: &str) -> bool {
        if !self.members.contains_key(token) {
            return false;
        }
        let target = if id.is_empty() {
            self.queue.first().map(|q| q.id.clone())
        } else {
            Some(id.to_string())
        };
        let Some(target) = target else { return false };
        if self.queue.play.as_deref() == Some(target.as_str()) {
            return false;
        }
        if !self.queue.request_play(&target, self.now()) {
            return false;
        }
        self.whats_next();
        true
    }

    /// `cancel`: drops the continuation ([`EngineQueue::auto`]) and the
    /// countdown ([`SyncEngine::advance`]) for everyone (feed
    /// `advance-cancel`); no countdown starts again for this media.
    pub fn apply_queue_cancel(&mut self, token: &str) -> bool {
        let Some(member) = self.members.get(token) else {
            return false;
        };
        let actor = (member.name.clone(), member.id.clone());
        let dropped = self.queue.drop_auto();
        let had_advance = self.advance.is_some();
        self.cancel_advance();
        if dropped.is_none() && !had_advance {
            return false;
        }
        self.feed.add(feed_line(
            &actor.0,
            &actor.1,
            "advance-cancel",
            dropped.as_ref().map(|q| q.title.as_str()),
            "",
            self.now(),
        ));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A `HelloMedia` from its wire shape.
    fn media(v: Value) -> HelloMedia {
        serde_json::from_value(v).expect("hello media parses")
    }

    fn link(title: &str) -> QueueItem {
        QueueItem::new(
            media(json!({
                "name": title, "size": 0, "duration": 0,
                "url": format!("https://example.com/{title}"),
            })),
            QueueHow::Direct,
            title,
        )
    }

    fn auto_next(title: &str, for_media: i64) -> QueueItem {
        let mut q = link(title);
        q.auto = true;
        q.for_media = for_media;
        q
    }

    #[test]
    fn queue_how_wire_names_and_adder_only() {
        for (how, wire) in [
            (QueueHow::Direct, "direct"),
            (QueueHow::Server, "server"),
            (QueueHow::Through, "through"),
            (QueueHow::File, "file"),
            (QueueHow::Jellyfin, "jellyfin"),
        ] {
            assert_eq!(how.name(), wire);
            assert_eq!(QueueHow::parse(&Value::String(wire.into())), Some(how));
        }
        assert_eq!(QueueHow::parse(&Value::String("nope".into())), None);
        assert_eq!(QueueHow::parse(&Value::Null), None);
        assert!(!QueueHow::Direct.adder_only());
        assert!(!QueueHow::Server.adder_only());
        assert!(!QueueHow::Jellyfin.adder_only());
        assert!(QueueHow::Through.adder_only());
        assert!(QueueHow::File.adder_only());
    }

    #[test]
    fn item_wire_shape_omits_empty_and_default_fields() {
        let mut q = link("one");
        let j = q.to_json_value();
        assert!(j.get("id").is_none(), "no id before the server assigns one");
        assert_eq!(j["how"], "direct");
        assert_eq!(j["title"], "one");
        assert_eq!(j["media"]["url"], "https://example.com/one");
        for key in [
            "sub", "duration", "thumb", "by", "byName", "key", "auto", "for",
        ] {
            assert!(j.get(key).is_none(), "{key} omitted when empty");
        }
        q.sub = "site".into();
        q.duration = 213.0;
        q.thumb = "abc123".into();
        q.by = "m2".into();
        q.by_name = "Bob".into();
        q.key = "abcdefgh12".into();
        let j = q.to_json_value();
        assert_eq!(j["sub"], "site");
        assert_eq!(j["duration"], 213.0);
        assert_eq!(j["thumb"], "abc123");
        assert_eq!(j["by"], "m2");
        assert_eq!(j["byName"], "Bob");
        assert_eq!(j["key"], "abcdefgh12");
        // An auto item carries auto and for.
        let a = auto_next("Ep02", 7);
        let j = a.to_json_value();
        assert_eq!(j["auto"], true);
        assert_eq!(j["for"], 7);
        // Round trip through JSON text.
        let back: QueueItem = serde_json::from_value(q.to_json_value()).expect("round trip");
        assert_eq!(back.title, q.title);
        assert_eq!(back.duration, q.duration);
        assert_eq!(back.key, q.key);
    }

    #[test]
    fn item_json_is_lenient_like_the_dart_from_json() {
        // Missing media or how: not an item this side can read.
        assert!(QueueItem::from_json_value(&json!({"title": "x"})).is_none());
        assert!(QueueItem::from_json_value(&json!({"how": "direct"})).is_none());
        assert!(QueueItem::from_json_value(&json!({"media": 5, "how": "direct"})).is_none());
        assert!(QueueItem::from_json_value(&json!({"media": {}, "how": "other"})).is_none());
        assert!(QueueItem::from_json_value(&Value::Null).is_none());
        assert!(QueueItem::from_json_value(&json!([1])).is_none());
        // A bare media object fills the fields HelloMedia always carries.
        let q = QueueItem::from_json_value(&json!({"media": {}, "how": "file"}))
            .expect("bare media parses");
        assert_eq!(q.how, QueueHow::File);
        // Wrong-typed or absurd fields fall back to the defaults.
        let q = QueueItem::from_json_value(&json!({
            "id": 5, "media": {"duration": "nope"}, "how": "through",
            "duration": -3, "sub": 9, "auto": "yes", "for": "2",
        }))
        .expect("parses with defaults");
        assert_eq!(q.id, "");
        assert_eq!(q.duration, 0.0);
        assert_eq!(q.sub, "");
        assert!(!q.auto);
        assert_eq!(q.for_media, 0);
        // A positive duration and a for with auto survive.
        let q = QueueItem::from_json_value(&json!({
            "id": "q3", "media": {"duration": 5}, "how": "jellyfin",
            "duration": 1440, "auto": true, "for": 2.9,
        }))
        .expect("parses");
        assert_eq!(q.id, "q3");
        assert_eq!(q.duration, 1440.0);
        assert!(q.auto);
        assert_eq!(q.for_media, 2, "a fractional for truncates");
        // for without auto is ignored.
        let q = QueueItem::from_json_value(&json!({
            "media": {}, "how": "direct", "for": 2,
        }))
        .expect("parses");
        assert_eq!(q.for_media, 0);
    }

    #[test]
    fn intent_wire_round_trip() {
        let intent = QueueIntent::add_at(link("x"), true, "AAAA");
        let j = intent.to_json_value();
        assert_eq!(j["t"], "queue");
        assert_eq!(j["op"], "add");
        assert_eq!(j["at"], "next");
        assert_eq!(j["thumb"], "AAAA");
        assert_eq!(j["item"]["title"], "x");
        let back = QueueIntent::from_json(&j).expect("round trip");
        assert_eq!(back.op, "add");
        assert!(back.next);
        assert_eq!(back.thumb, "AAAA");
        assert_eq!(back.item.as_ref().expect("item").title, "x");
        // `at` end, no thumb.
        let plain = QueueIntent::add(link("y")).to_json_value();
        assert_eq!(plain["at"], "end");
        assert!(plain.get("thumb").is_none());
        // move carries id and to only.
        let mv = QueueIntent::move_to("q3", 0).to_json_value();
        assert_eq!(mv["op"], "move");
        assert_eq!(mv["id"], "q3");
        assert_eq!(mv["to"], 0);
        assert!(mv.get("at").is_none());
        let back = QueueIntent::from_json(&mv).expect("move round trip");
        assert_eq!((back.id.as_str(), back.to), ("q3", 0));
        // remove with a why, cut to 120 characters (the cut keeps a
        // trailing space: there is no second trim after it).
        let long = "ab ".repeat(80);
        let rm = QueueIntent::remove_why("q3", &long).to_json_value();
        assert_eq!(rm["op"], "remove");
        let back = QueueIntent::from_json(&rm).expect("remove round trip");
        assert_eq!(back.why.chars().count(), 120);
        assert!(back.why.ends_with("ab "));
        // play, skip, cancel.
        for (intent, op) in [
            (QueueIntent::play("q1"), "play"),
            (QueueIntent::skip(), "skip"),
            (QueueIntent::cancel(), "cancel"),
        ] {
            let back = QueueIntent::from_json(&intent.to_json_value()).expect("round trip");
            assert_eq!(back.op, op);
            assert_eq!(back.id, if op == "play" { "q1" } else { "" });
        }
    }

    #[test]
    fn intent_json_errors_match_the_dart_messages() {
        fn err_of(v: Value) -> String {
            QueueIntent::from_json(&v).expect_err("errors").message
        }
        assert_eq!(err_of(json!({"t": "swap"})), "not a queue intent");
        assert_eq!(err_of(json!({})), "not a queue intent");
        assert_eq!(err_of(json!({"t": "queue"})), "unknown queue op");
        assert_eq!(
            err_of(json!({"t": "queue", "op": "nope"})),
            "unknown queue op"
        );
        assert_eq!(err_of(json!({"t": "queue", "op": 5})), "unknown queue op");
        assert_eq!(
            err_of(json!({"t": "queue", "op": "add"})),
            "queue add needs an item"
        );
        assert_eq!(
            err_of(json!({"t": "queue", "op": "add", "item": {}})),
            "queue add needs an item"
        );
        // A non-finite `to` is the finiteInt error; an absent one is 0.
        let mv = QueueIntent::move_to("q1", 3).to_json_value();
        let back = QueueIntent::from_json(&mv).expect("parses");
        assert_eq!(back.to, 3);
        let back = QueueIntent::from_json(&json!({"t": "queue", "op": "move"})).expect("parses");
        assert_eq!(back.to, 0);
    }

    #[test]
    fn queue_text_is_one_cut_line() {
        assert_eq!(clean_queue_text("  a \n\t b  "), "a b");
        assert_eq!(clean_queue_text(""), "");
        let long = "x".repeat(300);
        let cleaned = clean_queue_text(&long);
        assert_eq!(cleaned.chars().count(), 200);
    }

    #[test]
    fn add_at_end_next_and_before_the_auto_item_with_stable_ids() {
        let mut q = EngineQueue::new();
        let one = q.add(link("one"), false, None, None).expect("added");
        let two = q.add(link("two"), false, None, None).expect("added");
        let first = q.add(link("first"), true, None, None).expect("added");
        assert_eq!(
            titles(&q),
            ["first".to_string(), "one".to_string(), "two".to_string()],
            "next goes first, else the end"
        );
        assert_eq!(
            (one.id.as_str(), two.id.as_str(), first.id.as_str()),
            ("q1", "q2", "q3")
        );
        assert_eq!(q.len(), 3);
        assert!(!q.is_empty());
        assert!(q.has("q2"));
        assert_eq!(q.item("q2").expect("found").title, "two");
        assert_eq!(q.item("q9"), None);
        assert!(!q.has("q9"));
    }

    #[test]
    fn auto_items_go_last_and_a_newer_one_replaces() {
        let mut q = EngineQueue::new();
        q.add(link("x"), false, None, None).expect("added");
        let a1 = q
            .add(auto_next("Ep02", 1), false, None, None)
            .expect("added");
        assert_eq!(titles(&q), ["x", "Ep02"]);
        let a2 = q
            .add(auto_next("Ep02b", 1), true, None, None)
            .expect("replaces");
        assert_eq!(titles(&q), ["x", "Ep02b"]);
        assert_ne!(a1.id, a2.id, "the replacement is a new item with a new id");
        // A plain add goes before the auto item even without next.
        q.add(link("y"), false, None, None).expect("added");
        assert_eq!(titles(&q), ["x", "y", "Ep02b"]);
        // `next` still goes first.
        q.add(link("z"), true, None, None).expect("added");
        assert_eq!(titles(&q), ["z", "x", "y", "Ep02b"]);
    }

    #[test]
    fn full_at_the_cap_and_auto_replaces_when_full() {
        let mut q = EngineQueue::new();
        for i in 0..max_queue_items() {
            assert!(q.add(link(&format!("{i}")), false, None, None).is_some());
        }
        assert_eq!(q.len(), max_queue_items());
        assert!(
            q.add(link("over"), false, None, None).is_none(),
            "full: nothing added"
        );
        // An auto add to a full queue without an auto item is still full.
        assert!(q.add(auto_next("Ep02", 1), false, None, None).is_none());
        // With an auto item queued, a newer one replaces it at the cap.
        let mut q = EngineQueue::new();
        for i in 0..(max_queue_items() - 1) {
            assert!(q.add(link(&format!("{i}")), false, None, None).is_some());
        }
        q.add(auto_next("Ep02", 1), false, None, None)
            .expect("auto fits");
        assert_eq!(q.len(), max_queue_items());
        q.add(auto_next("Ep02b", 1), false, None, None)
            .expect("the newer auto replaces it");
        assert_eq!(q.len(), max_queue_items());
        assert_eq!(titles(&q).last().expect("auto last"), "Ep02b");
    }

    #[test]
    fn move_clamps_and_never_passes_the_auto_item() {
        let mut q = EngineQueue::new();
        q.add(link("a1"), false, None, None).expect("added");
        q.add(link("a2"), false, None, None).expect("added");
        q.add(link("a3"), false, None, None).expect("added");
        assert!(q.move_item("q3", 0), "to the front");
        assert_eq!(titles(&q), ["a3", "a1", "a2"]);
        assert!(q.move_item("q3", 99), "clamped to the last index");
        assert_eq!(titles(&q), ["a1", "a2", "a3"]);
        assert!(q.move_item("q3", -5), "clamped to the first index");
        assert_eq!(titles(&q), ["a3", "a1", "a2"]);
        assert!(!q.move_item("q3", 0), "unchanged");
        assert!(!q.move_item("q99", 0), "unknown id");
        assert!(q.move_item("q3", 99), "back to the end for the auto steps");
        assert_eq!(titles(&q), ["a1", "a2", "a3"]);
        // With an auto item, nothing moves past it and it does not move.
        q.add(auto_next("Ep02", 1), false, None, None)
            .expect("added");
        assert!(!q.move_item("q4", 0), "the auto item does not move");
        assert!(!q.move_item("q4", 3), "the auto item does not move itself");
        assert!(q.move_item("q2", 99), "clamped just before the auto item");
        assert_eq!(titles(&q), ["a1", "a3", "a2", "Ep02"]);
        assert!(q.move_item("q1", 99));
        let moved = titles(&q);
        assert_eq!(&moved[..3], &["a3", "a2", "a1"], "the plain items reorder");
        assert_eq!(
            moved.last().expect("auto last"),
            "Ep02",
            "nothing moves past it"
        );
    }

    #[test]
    fn remove_returns_the_item_and_clears_a_play_request() {
        let mut q = EngineQueue::new();
        q.add(link("a1"), false, None, None).expect("added");
        q.add(link("a2"), false, None, None).expect("added");
        assert_eq!(q.remove("q99"), None);
        assert_eq!(q.remove("q2").expect("removed").title, "a2");
        assert_eq!(titles(&q), ["a1"]);
        let at = base_time();
        assert!(q.request_play("q1", at));
        assert_eq!(q.play.as_deref(), Some("q1"));
        assert!(
            q.remove("q1").is_some(),
            "removing the asked-for item ends the request"
        );
        assert_eq!(q.play, None);
        assert!(q.is_empty());
        assert_eq!(q.remove("a1"), None);
    }

    #[test]
    fn drop_auto_returns_it_and_clears_a_play_request_for_it() {
        let mut q = EngineQueue::new();
        assert_eq!(q.drop_auto(), None, "nothing to drop");
        q.add(link("x"), false, None, None).expect("added");
        q.add(auto_next("Ep02", 1), false, None, None)
            .expect("added");
        let at = base_time();
        let auto_id = q.auto().expect("auto").id.clone();
        assert!(q.request_play(&auto_id, at));
        let dropped = q.drop_auto().expect("dropped");
        assert_eq!(dropped.title, "Ep02");
        assert_eq!(q.play, None, "the play request was for the dropped item");
        assert_eq!(titles(&q), ["x"]);
    }

    #[test]
    fn request_play_moves_first_and_refreshes() {
        let mut q = EngineQueue::new();
        q.add(link("a1"), false, None, None).expect("added");
        q.add(link("a2"), false, None, None).expect("added");
        assert!(!q.request_play("q99", base_time()), "unknown id");
        let t0 = base_time();
        assert!(q.request_play("q2", t0));
        assert_eq!(titles(&q), ["a2", "a1"]);
        assert_eq!(q.play.as_deref(), Some("q2"));
        // Asking again refreshes the request's start.
        let t1 = base_time() + chrono::Duration::seconds(20);
        assert!(q.request_play("q2", t1));
        assert!(
            !q.tick(t1 + chrono::Duration::seconds(10)),
            "30 s from the second ask"
        );
        assert!(!q.tick(t1 + chrono::Duration::seconds(29)));
        assert!(
            q.tick(t1 + chrono::Duration::seconds(30)),
            "a play request nobody acted on ends"
        );
        assert_eq!(q.play, None);
        // The first item asking to play: nothing moves, the request sets.
        assert!(q.request_play("q2", t0));
        assert_eq!(titles(&q), ["a2", "a1"]);
    }

    #[test]
    fn tick_without_a_request_says_no() {
        let mut q = EngineQueue::new();
        assert!(!q.tick(base_time() + chrono::Duration::seconds(1000)));
        q.add(link("x"), false, None, None).expect("added");
        assert!(
            !q.tick(base_time() + chrono::Duration::seconds(1000)),
            "no request yet"
        );
    }

    #[test]
    fn swapped_takes_the_swapped_item_and_the_continuation_out() {
        let mut q = EngineQueue::new();
        q.add(link("one"), false, None, None).expect("added");
        q.add(link("two"), false, None, None).expect("added");
        let auto = q
            .add(auto_next("Ep02", 1), false, None, None)
            .expect("added");
        let at = base_time();
        assert!(q.request_play("q1", at));
        // A manual swap (no queue id): the continuation goes, the rest stays.
        q.swapped(None);
        assert_eq!(titles(&q), ["one", "two"], "the auto item is dropped");
        assert_eq!(q.play, None, "any pending play request is over");
        assert!(!q.has(&auto.id));
        // A swap of a queued item takes just that item (and any auto).
        q.add(auto_next("Ep03", 2), false, None, None)
            .expect("added");
        let one = q.item("q1").expect("found").id.clone();
        q.swapped(Some(&one));
        assert_eq!(titles(&q), ["two"]);
        // A swap that puts the auto item up takes only it.
        q.add(link("three"), false, None, None).expect("added");
        let auto2 = q
            .add(auto_next("Ep04", 3), false, None, None)
            .expect("added");
        q.swapped(Some(&auto2.id));
        assert_eq!(titles(&q), ["two", "three"], "only the swapped item leaves");
        assert!(q.auto().is_none());
        // Unknown ids change nothing but end the request.
        assert!(q.request_play("q2", at));
        q.swapped(Some("q99"));
        assert_eq!(titles(&q), ["two", "three"]);
        assert_eq!(q.play, None);
    }

    #[test]
    fn thumbnails_are_kept_and_served_by_hash_while_queued() {
        let mut q = EngineQueue::new();
        let png: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 1, 2, 3];
        let added = q
            .add(link("one"), false, None, Some(png.clone()))
            .expect("added");
        assert_eq!(
            added.thumb,
            content_hash(&png),
            "the item carries the picture's hash"
        );
        assert_eq!(q.thumb_for(&added.thumb), Some(png.as_slice()));
        assert_eq!(q.thumb_for("nope"), None);
        q.remove(&added.id).expect("removed");
        assert_eq!(q.thumb_for(&added.thumb), None, "gone with the item");
        // A private url stays out of the broadcast item.
        let kept = q
            .add(
                link("fetch"),
                false,
                Some("https://secret.example/v".into()),
                None,
            )
            .expect("added");
        let url = kept.to_json_value()["media"]["url"]
            .as_str()
            .map(str::to_string);
        assert_eq!(url, Some("https://example.com/fetch".to_string()));
        assert_eq!(q.private_url_of(&kept.id), Some("https://secret.example/v"));
        assert_eq!(q.private_url_of("q99"), None);
        assert_eq!(q.private_url_of(&added.id), None);
    }

    fn base_time() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("parse")
            .with_timezone(&Utc)
    }

    fn titles(q: &EngineQueue) -> Vec<String> {
        q.items().into_iter().map(|i| i.title).collect()
    }
}
