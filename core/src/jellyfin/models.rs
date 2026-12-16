//! Typed views of Jellyfin API JSON (port of Dart
//! `packages/core/lib/src/jellyfin/models.dart`, plus the
//! `JellyfinItemQuery`/`JellyfinPlaybackReport` data types and the
//! episode neighbours from Dart `client.dart`:54-87,91-156,651-680).
//!
//! Only the fields a client UI and the player need; everything is
//! parsed leniently (missing fields become null/false/0, unknowns are
//! ignored) because Jellyfin omits fields freely — the same
//! `_str`/`_int`/`_double`/`_bool`/`_date` readers as Dart
//! (models.dart:14-20). Dates are epoch milliseconds from core's
//! ISO-8601 parser (`crate::time`), where Dart carries `DateTime`.
//!
//! One additive field beyond Dart: `genres` (Dart's `JellyfinItem`
//! drops `Genres`; the browse UI needs it, and keeping it costs
//! nothing on the wire — items are read, never re-serialised here).

use std::collections::BTreeMap;

use serde_json::{Map as JsonMap, Value};

use crate::protocol::JellyfinRef;
use crate::time::parse_iso8601_utc_ms;

/// Jellyfin positions and durations are in ticks: 10,000,000 per
/// second (models.dart:7).
pub const TICKS_PER_SECOND: i64 = 10_000_000;

/// Duration [secs] to Jellyfin ticks, rounded (Dart `durationToTicks`
/// goes through microseconds: `_ticks` in progress.dart:118).
pub fn secs_to_ticks(secs: f64) -> i64 {
    (secs * TICKS_PER_SECOND as f64).round() as i64
}

/// Jellyfin [ticks] to seconds (Dart `ticksToDuration`).
pub fn ticks_to_secs(ticks: i64) -> f64 {
    ticks as f64 / TICKS_PER_SECOND as f64
}

fn s_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

fn s_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

fn s_double(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

fn s_bool(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(true)))
}

fn s_date_ms(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::String(text)) => parse_iso8601_utc_ms(text),
        _ => None,
    }
}

/// The string entries of a JSON array (Dart `_strings` stringifies
/// every entry; genres/provider-ish lists here hold strings only, so
/// non-strings are dropped rather than stringified).
fn s_strings(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(|e| match e {
                Value::String(text) => Some(text.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn s_objects(v: Option<&Value>) -> Vec<&JsonMap<String, Value>> {
    match v {
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_object).collect(),
        _ => Vec::new(),
    }
}

/// `/System/Info/Public`. `id` is the ServerId: the stable key for a
/// linked server (URLs may change, the id does not) (models.dart:24-35).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServerInfo {
    pub id: String,
    pub name: String,
    pub version: String,
}

impl ServerInfo {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        Self {
            id: s_str(j.get("Id")).unwrap_or_default(),
            name: s_str(j.get("ServerName")).unwrap_or_default(),
            version: s_str(j.get("Version")).unwrap_or_default(),
        }
    }
}

/// One Jellyfin user (models.dart:37-58).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JellyfinUser {
    pub id: String,
    pub name: String,
    pub server_id: Option<String>,
    pub primary_image_tag: Option<String>,
    pub is_administrator: bool,
}

impl JellyfinUser {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        let is_admin = j
            .get("Policy")
            .and_then(Value::as_object)
            .and_then(|p| p.get("IsAdministrator"))
            .is_some_and(|v| matches!(v, Value::Bool(true)));
        Self {
            id: s_str(j.get("Id")).unwrap_or_default(),
            name: s_str(j.get("Name")).unwrap_or_default(),
            server_id: s_str(j.get("ServerId")),
            primary_image_tag: s_str(j.get("PrimaryImageTag")),
            is_administrator: is_admin,
        }
    }
}

/// Result of a sign-in (models.dart:62-76). Persist the access token,
/// user id and server id (keyed by ServerId); the token stays valid
/// until logout or revocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthResult {
    pub access_token: String,
    pub user: JellyfinUser,
    pub server_id: String,
}

impl AuthResult {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        let empty = JsonMap::new();
        let user = JellyfinUser::from_json(j.get("User").and_then(Value::as_object).unwrap_or(&empty));
        Self {
            access_token: s_str(j.get("AccessToken")).unwrap_or_default(),
            server_id: s_str(j.get("ServerId"))
                .or_else(|| user.server_id.clone())
                .unwrap_or_default(),
            user,
        }
    }
}

/// A pending Quick Connect request (models.dart:81-92). Show `code`
/// to the user; keep `secret` private.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QuickConnectSession {
    pub code: String,
    pub secret: String,
    pub authenticated: bool,
}

impl QuickConnectSession {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        Self {
            code: s_str(j.get("Code")).unwrap_or_default(),
            secret: s_str(j.get("Secret")).unwrap_or_default(),
            authenticated: s_bool(j.get("Authenticated")),
        }
    }
}

/// Per-user state of an item (models.dart:95-128).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UserData {
    pub played: bool,
    pub playback_position_ticks: i64,
    pub play_count: i64,
    pub is_favorite: bool,
    /// Folders (series, seasons) only: episodes left to watch.
    pub unplayed_item_count: Option<i64>,
    pub played_percentage: Option<f64>,
    pub last_played_date_ms: Option<i64>,
}

impl UserData {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        Self {
            played: s_bool(j.get("Played")),
            playback_position_ticks: s_int(j.get("PlaybackPositionTicks")).unwrap_or(0),
            play_count: s_int(j.get("PlayCount")).unwrap_or(0),
            is_favorite: s_bool(j.get("IsFavorite")),
            unplayed_item_count: s_int(j.get("UnplayedItemCount")),
            played_percentage: s_double(j.get("PlayedPercentage")),
            last_played_date_ms: s_date_ms(j.get("LastPlayedDate")),
        }
    }

    /// The resume position in seconds (Dart `position`).
    pub fn position_secs(&self) -> f64 {
        ticks_to_secs(self.playback_position_ticks)
    }

    /// Has a resume point (Continue Watching).
    pub fn is_resumable(&self) -> bool {
        self.playback_position_ticks > 0
    }
}

/// Image kinds a UI uses (models.dart:131-140). Backdrop can have
/// several (index), the rest one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageType {
    Primary,
    Backdrop,
    Thumb,
    Logo,
    Banner,
}

impl ImageType {
    pub fn api_name(&self) -> &'static str {
        match self {
            ImageType::Primary => "Primary",
            ImageType::Backdrop => "Backdrop",
            ImageType::Thumb => "Thumb",
            ImageType::Logo => "Logo",
            ImageType::Banner => "Banner",
        }
    }
}

/// A concrete image: which item owns it and its tag (models.dart:145-162).
/// `(itemId, type, index, tag, maxWidth)` is a safe cache key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageRef {
    pub item_id: String,
    pub image_type: ImageType,
    pub tag: String,
    pub index: usize,
}

impl ImageRef {
    pub fn new(item_id: impl Into<String>, image_type: ImageType, tag: impl Into<String>) -> Self {
        Self {
            item_id: item_id.into(),
            image_type,
            tag: tag.into(),
            index: 0,
        }
    }
}

/// Item types the app distinguishes; anything else is `Other`
/// (models.dart:165-187).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemKind {
    Movie,
    Series,
    Season,
    Episode,
    Folder,
    CollectionFolder,
    BoxSet,
    Video,
    Other,
}

impl ItemKind {
    pub fn parse(type_: Option<&str>) -> Self {
        match type_ {
            Some("Movie") => ItemKind::Movie,
            Some("Series") => ItemKind::Series,
            Some("Season") => ItemKind::Season,
            Some("Episode") => ItemKind::Episode,
            Some("Folder") => ItemKind::Folder,
            Some("CollectionFolder" | "UserView") => ItemKind::CollectionFolder,
            Some("BoxSet") => ItemKind::BoxSet,
            Some("Video" | "MusicVideo") => ItemKind::Video,
            _ => ItemKind::Other,
        }
    }
}

/// One library item (view, series, season, episode, movie, folder...):
/// a field-for-field port of Dart `JellyfinItem.fromJson`
/// (models.dart:190-437), plus `genres` (see module docs).
#[derive(Debug, Clone, PartialEq)]
pub struct JellyfinItem {
    pub id: String,
    pub name: String,
    /// Raw Jellyfin type ("Episode", "Series", ...); see [`Self::kind`].
    pub item_type: String,
    pub server_id: Option<String>,
    pub is_folder: bool,
    /// Libraries only: "movies", "tvshows", "homevideos", ...
    pub collection_type: Option<String>,
    pub overview: Option<String>,
    /// The title in its own language; needs `OriginalTitle` in the
    /// requested fields.
    pub original_title: Option<String>,
    pub production_year: Option<i64>,
    pub premiere_date_ms: Option<i64>,
    /// When the item was added (needs `DateCreated` in `fields`).
    pub date_created_ms: Option<i64>,
    pub community_rating: Option<f64>,
    pub official_rating: Option<String>,
    pub run_time_ticks: Option<i64>,
    pub container: Option<String>,
    pub media_type: Option<String>,
    pub genres: Vec<String>,
    // Episodes / seasons.
    pub series_id: Option<String>,
    pub series_name: Option<String>,
    pub season_id: Option<String>,
    pub season_name: Option<String>,
    /// Episode number, or season number for a season.
    pub index_number: Option<i64>,
    /// Season number of an episode.
    pub parent_index_number: Option<i64>,
    pub child_count: Option<i64>,
    pub recursive_item_count: Option<i64>,
    pub user_data: UserData,
    pub primary_image_aspect_ratio: Option<f64>,
    pub image_tags: BTreeMap<String, String>,
    pub backdrop_image_tags: Vec<String>,
    pub series_primary_image_tag: Option<String>,
    pub parent_backdrop_item_id: Option<String>,
    pub parent_backdrop_image_tags: Vec<String>,
    pub parent_thumb_item_id: Option<String>,
    pub parent_thumb_image_tag: Option<String>,
    pub parent_logo_item_id: Option<String>,
    pub parent_logo_image_tag: Option<String>,
    /// Ids on other databases (AniList, Tvdb, Imdb...); empty when
    /// none or not requested.
    pub provider_ids: BTreeMap<String, String>,
    /// Present on full item responses for playable items.
    pub media_sources: Vec<MediaSource>,
    /// Streams of the default source; present on full detail and
    /// when MediaStreams was requested in `fields`.
    pub media_streams: Vec<MediaStream>,
}

impl Default for JellyfinItem {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            item_type: String::new(),
            server_id: None,
            is_folder: false,
            collection_type: None,
            overview: None,
            original_title: None,
            production_year: None,
            premiere_date_ms: None,
            date_created_ms: None,
            community_rating: None,
            official_rating: None,
            run_time_ticks: None,
            container: None,
            media_type: None,
            genres: Vec::new(),
            series_id: None,
            series_name: None,
            season_id: None,
            season_name: None,
            index_number: None,
            parent_index_number: None,
            child_count: None,
            recursive_item_count: None,
            user_data: UserData::default(),
            primary_image_aspect_ratio: None,
            image_tags: BTreeMap::new(),
            backdrop_image_tags: Vec::new(),
            series_primary_image_tag: None,
            parent_backdrop_item_id: None,
            parent_backdrop_image_tags: Vec::new(),
            parent_thumb_item_id: None,
            parent_thumb_image_tag: None,
            parent_logo_item_id: None,
            parent_logo_image_tag: None,
            provider_ids: BTreeMap::new(),
            media_sources: Vec::new(),
            media_streams: Vec::new(),
        }
    }
}

fn value_to_string(v: &Value) -> String {
    // Dart `Object.toString()` for the JSON scalars an ImageTags map
    // holds (models.dart:317-318); null reads "null" there.
    match v {
        Value::String(text) => text.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

impl JellyfinItem {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        let empty = JsonMap::new();
        let user_data = UserData::from_json(j.get("UserData").and_then(Value::as_object).unwrap_or(&empty));
        let image_tags = match j.get("ImageTags").and_then(Value::as_object) {
            Some(map) => map
                .iter()
                .map(|(k, v)| (k.clone(), value_to_string(v)))
                .collect(),
            None => BTreeMap::new(),
        };
        let provider_ids = match j.get("ProviderIds").and_then(Value::as_object) {
            Some(map) => map
                .iter()
                .filter_map(|(k, v)| match v {
                    Value::String(text) if !text.is_empty() => Some((k.clone(), text.clone())),
                    _ => None,
                })
                .collect(),
            None => BTreeMap::new(),
        };
        Self {
            id: s_str(j.get("Id")).unwrap_or_default(),
            name: s_str(j.get("Name")).unwrap_or_default(),
            item_type: s_str(j.get("Type")).unwrap_or_default(),
            server_id: s_str(j.get("ServerId")),
            is_folder: s_bool(j.get("IsFolder")),
            collection_type: s_str(j.get("CollectionType")),
            overview: s_str(j.get("Overview")),
            original_title: s_str(j.get("OriginalTitle")),
            production_year: s_int(j.get("ProductionYear")),
            premiere_date_ms: s_date_ms(j.get("PremiereDate")),
            date_created_ms: s_date_ms(j.get("DateCreated")),
            community_rating: s_double(j.get("CommunityRating")),
            official_rating: s_str(j.get("OfficialRating")),
            run_time_ticks: s_int(j.get("RunTimeTicks")),
            container: s_str(j.get("Container")),
            media_type: s_str(j.get("MediaType")),
            genres: s_strings(j.get("Genres")),
            series_id: s_str(j.get("SeriesId")),
            series_name: s_str(j.get("SeriesName")),
            season_id: s_str(j.get("SeasonId")),
            season_name: s_str(j.get("SeasonName")),
            index_number: s_int(j.get("IndexNumber")),
            parent_index_number: s_int(j.get("ParentIndexNumber")),
            child_count: s_int(j.get("ChildCount")),
            recursive_item_count: s_int(j.get("RecursiveItemCount")),
            user_data,
            primary_image_aspect_ratio: s_double(j.get("PrimaryImageAspectRatio")),
            image_tags,
            backdrop_image_tags: s_strings(j.get("BackdropImageTags")),
            series_primary_image_tag: s_str(j.get("SeriesPrimaryImageTag")),
            parent_backdrop_item_id: s_str(j.get("ParentBackdropItemId")),
            parent_backdrop_image_tags: s_strings(j.get("ParentBackdropImageTags")),
            parent_thumb_item_id: s_str(j.get("ParentThumbItemId")),
            parent_thumb_image_tag: s_str(j.get("ParentThumbImageTag")),
            parent_logo_item_id: s_str(j.get("ParentLogoItemId")),
            parent_logo_image_tag: s_str(j.get("ParentLogoImageTag")),
            provider_ids,
            media_sources: s_objects(j.get("MediaSources"))
                .iter()
                .map(|m| MediaSource::from_json(m))
                .collect(),
            media_streams: s_objects(j.get("MediaStreams"))
                .iter()
                .map(|m| MediaStream::from_json(m))
                .collect(),
        }
    }

    pub fn kind(&self) -> ItemKind {
        ItemKind::parse(Some(&self.item_type))
    }

    /// The same item with [user_data] instead (a watched mark shown
    /// before the lists that hold it are fetched again).
    pub fn with_user_data(mut self, user_data: UserData) -> Self {
        self.user_data = user_data;
        self
    }

    /// A provider id as a number (`provider_id("AniList")`),
    /// case-insensitive on the provider's name; `None` when absent or
    /// not a number (models.dart:382-388).
    pub fn provider_id(&self, provider: &str) -> Option<i64> {
        let wanted = provider.to_ascii_lowercase();
        self.provider_ids
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == wanted)
            .and_then(|(_, v)| v.trim().parse::<i64>().ok())
    }

    /// Runtime in seconds (Dart `runTime`).
    pub fn run_time_secs(&self) -> Option<f64> {
        self.run_time_ticks.map(ticks_to_secs)
    }

    /// "S2E12" for episodes with both numbers, else `None`.
    pub fn episode_label(&self) -> Option<String> {
        match (self.parent_index_number, self.index_number) {
            (Some(season), Some(episode)) => Some(format!("S{season}E{episode}")),
            _ => None,
        }
    }

    /// The item's own image of [image_type], if it has one
    /// (models.dart:398-406).
    pub fn own_image(&self, image_type: ImageType, index: usize) -> Option<ImageRef> {
        if image_type == ImageType::Backdrop {
            return self.backdrop_image_tags.get(index).map(|tag| ImageRef {
                item_id: self.id.clone(),
                image_type,
                tag: tag.clone(),
                index,
            });
        }
        self.image_tags.get(image_type.api_name()).map(|tag| ImageRef {
            item_id: self.id.clone(),
            image_type,
            tag: tag.clone(),
            index: 0,
        })
    }

    /// Best image of [image_type] for display: the item's own, else
    /// the parent's (models.dart:412-436).
    pub fn image(&self, image_type: ImageType) -> Option<ImageRef> {
        if let Some(own) = self.own_image(image_type, 0) {
            return Some(own);
        }
        match image_type {
            ImageType::Primary => match (&self.series_id, &self.series_primary_image_tag) {
                (Some(series), Some(tag)) => Some(ImageRef::new(series.clone(), image_type, tag.clone())),
                _ => None,
            },
            ImageType::Backdrop => match (&self.parent_backdrop_item_id, self.parent_backdrop_image_tags.first()) {
                (Some(parent), Some(tag)) => Some(ImageRef::new(parent.clone(), image_type, tag.clone())),
                _ => None,
            },
            ImageType::Thumb => match (&self.parent_thumb_item_id, &self.parent_thumb_image_tag) {
                (Some(parent), Some(tag)) => Some(ImageRef::new(parent.clone(), image_type, tag.clone())),
                _ => None,
            },
            ImageType::Logo => match (&self.parent_logo_item_id, &self.parent_logo_image_tag) {
                (Some(parent), Some(tag)) => Some(ImageRef::new(parent.clone(), image_type, tag.clone())),
                _ => None,
            },
            ImageType::Banner => None,
        }
    }
}

/// A page of items (models.dart:444-460).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ItemPage {
    pub items: Vec<JellyfinItem>,
    pub total_record_count: i64,
    pub start_index: i64,
}

impl ItemPage {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        let items: Vec<JellyfinItem> = s_objects(j.get("Items"))
            .iter()
            .map(|m| JellyfinItem::from_json(m))
            .collect();
        Self {
            total_record_count: s_int(j.get("TotalRecordCount")).unwrap_or(items.len() as i64),
            start_index: s_int(j.get("StartIndex")).unwrap_or(0),
            items,
        }
    }

    /// `startIndex + items.length < totalRecordCount` means there is more.
    pub fn has_more(&self) -> bool {
        self.start_index + (self.items.len() as i64) < self.total_record_count
    }
}

/// One track's type (models.dart:462-474).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamType {
    Video,
    Audio,
    Subtitle,
    Other,
}

impl StreamType {
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("Video") => StreamType::Video,
            Some("Audio") => StreamType::Audio,
            Some("Subtitle") => StreamType::Subtitle,
            _ => StreamType::Other,
        }
    }
}

/// One track of a media source (models.dart:482-535). `index` is
/// Jellyfin's stream index: the value for AudioStreamIndex /
/// SubtitleStreamIndex in progress reports.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaStream {
    pub index: i64,
    pub stream_type: StreamType,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub display_title: Option<String>,
    pub channels: Option<i64>,
    pub channel_layout: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_external: bool,
    pub is_hearing_impaired: bool,
    pub is_text_subtitle_stream: bool,
    /// External subtitles only: path on the server, not reachable by clients.
    pub delivery_url: Option<String>,
}

impl Default for StreamType {
    fn default() -> Self {
        StreamType::Other
    }
}

impl MediaStream {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        Self {
            index: s_int(j.get("Index")).unwrap_or(-1),
            stream_type: StreamType::parse(s_str(j.get("Type")).as_deref()),
            codec: s_str(j.get("Codec")),
            language: s_str(j.get("Language")),
            title: s_str(j.get("Title")),
            display_title: s_str(j.get("DisplayTitle")),
            channels: s_int(j.get("Channels")),
            channel_layout: s_str(j.get("ChannelLayout")),
            is_default: s_bool(j.get("IsDefault")),
            is_forced: s_bool(j.get("IsForced")),
            is_external: s_bool(j.get("IsExternal")),
            is_hearing_impaired: s_bool(j.get("IsHearingImpaired")),
            is_text_subtitle_stream: s_bool(j.get("IsTextSubtitleStream")),
            delivery_url: s_str(j.get("DeliveryUrl")),
        }
    }
}

/// One playable version of an item (usually exactly one: the file)
/// (models.dart:538-611).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaSource {
    pub id: String,
    pub name: Option<String>,
    pub container: Option<String>,
    pub size: Option<i64>,
    pub bitrate: Option<i64>,
    pub run_time_ticks: Option<i64>,
    pub supports_direct_play: bool,
    pub supports_direct_stream: bool,
    pub default_audio_stream_index: Option<i64>,
    pub default_subtitle_stream_index: Option<i64>,
    pub media_streams: Vec<MediaStream>,
}

impl MediaSource {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        Self {
            id: s_str(j.get("Id")).unwrap_or_default(),
            name: s_str(j.get("Name")),
            container: s_str(j.get("Container")),
            size: s_int(j.get("Size")),
            bitrate: s_int(j.get("Bitrate")),
            run_time_ticks: s_int(j.get("RunTimeTicks")),
            supports_direct_play: s_bool(j.get("SupportsDirectPlay")),
            supports_direct_stream: s_bool(j.get("SupportsDirectStream")),
            default_audio_stream_index: s_int(j.get("DefaultAudioStreamIndex")),
            default_subtitle_stream_index: s_int(j.get("DefaultSubtitleStreamIndex")),
            media_streams: s_objects(j.get("MediaStreams"))
                .iter()
                .map(|m| MediaStream::from_json(m))
                .collect(),
        }
    }

    /// Runtime in seconds.
    pub fn run_time_secs(&self) -> Option<f64> {
        self.run_time_ticks.map(ticks_to_secs)
    }

    pub fn streams_of(&self, stream_type: StreamType) -> Vec<&MediaStream> {
        self.media_streams
            .iter()
            .filter(|s| s.stream_type == stream_type)
            .collect()
    }

    pub fn stream_at(&self, index: i64) -> Option<&MediaStream> {
        self.media_streams.iter().find(|s| s.index == index)
    }

    /// Embedded streams of [stream_type], in Jellyfin index order —
    /// the order mpv numbers its per-type track ids in.
    fn embedded_of(&self, stream_type: StreamType) -> Vec<&MediaStream> {
        let mut same: Vec<&MediaStream> = self
            .media_streams
            .iter()
            .filter(|s| s.stream_type == stream_type && !s.is_external)
            .collect();
        same.sort_by_key(|s| s.index);
        same
    }

    /// mpv track id (`aid`/`sid`, 1-based per type) of the embedded
    /// stream with Jellyfin [index], or `None` if it is external or
    /// unknown. Assumes mpv sees the same embedded streams in the
    /// same order as Jellyfin's probe (true for direct-played
    /// mkv/mp4) (models.dart:592-601).
    pub fn mpv_track_id(&self, index: i64) -> Option<i64> {
        let stream = self.stream_at(index)?;
        if stream.is_external {
            return None;
        }
        self.embedded_of(stream.stream_type)
            .iter()
            .position(|s| s.index == index)
            .map(|pos| pos as i64 + 1)
    }

    /// Inverse of [`Self::mpv_track_id`].
    pub fn jellyfin_index_for_mpv_track(&self, stream_type: StreamType, mpv_id: i64) -> Option<i64> {
        let same = self.embedded_of(stream_type);
        if mpv_id >= 1 && mpv_id <= same.len() as i64 {
            Some(same[(mpv_id - 1) as usize].index)
        } else {
            None
        }
    }
}

/// Result of PlaybackInfo (models.dart:615-632).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlaybackInfo {
    pub play_session_id: String,
    pub media_sources: Vec<MediaSource>,
}

impl PlaybackInfo {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        Self {
            play_session_id: s_str(j.get("PlaySessionId")).unwrap_or_default(),
            media_sources: s_objects(j.get("MediaSources"))
                .iter()
                .map(|m| MediaSource::from_json(m))
                .collect(),
        }
    }

    /// The source to direct-play: the first that supports it, else the first.
    pub fn primary_source(&self) -> Option<&MediaSource> {
        self.media_sources
            .iter()
            .find(|s| s.supports_direct_play)
            .or_else(|| self.media_sources.first())
    }
}

/// Kind of a [`MediaSegment`] (models.dart:635-651).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SegmentType {
    Unknown,
    Commercial,
    Preview,
    Recap,
    Outro,
    Intro,
}

impl SegmentType {
    pub fn parse(v: Option<&str>) -> Self {
        match v {
            Some("Commercial") => SegmentType::Commercial,
            Some("Preview") => SegmentType::Preview,
            Some("Recap") => SegmentType::Recap,
            Some("Outro") => SegmentType::Outro,
            Some("Intro") => SegmentType::Intro,
            _ => SegmentType::Unknown,
        }
    }
}

/// A marked range of an item (`GET /MediaSegments/{itemId}`, Jellyfin
/// 10.10+): intro, outro, recap, preview or commercial
/// (models.dart:656-683).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaSegment {
    pub id: String,
    pub item_id: String,
    pub segment_type: SegmentType,
    pub start_ticks: i64,
    pub end_ticks: i64,
}

impl Default for SegmentType {
    fn default() -> Self {
        SegmentType::Unknown
    }
}

impl MediaSegment {
    pub fn from_json(j: &JsonMap<String, Value>) -> Self {
        Self {
            id: s_str(j.get("Id")).unwrap_or_default(),
            item_id: s_str(j.get("ItemId")).unwrap_or_default(),
            segment_type: SegmentType::parse(s_str(j.get("Type")).as_deref()),
            start_ticks: s_int(j.get("StartTicks")).unwrap_or(0),
            end_ticks: s_int(j.get("EndTicks")).unwrap_or(0),
        }
    }

    pub fn start_secs(&self) -> f64 {
        ticks_to_secs(self.start_ticks)
    }

    pub fn end_secs(&self) -> f64 {
        ticks_to_secs(self.end_ticks)
    }
}

/// One Playing / Progress / Stopped report (client.dart:91-156).
/// Build it from a [`PlaybackInfo`] (play session id, source id) and
/// the player state. `position_ticks` defaults to `Some(0)` as Dart's
/// constructor does; `None` leaves it out (a Progress without it does
/// not touch the saved position or played state; a Stopped without it
/// marks the item played).
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackReport {
    pub item_id: String,
    pub media_source_id: String,
    pub play_session_id: String,
    pub position_ticks: Option<i64>,
    pub is_paused: bool,
    /// Jellyfin stream index of the audio track.
    pub audio_stream_index: Option<i64>,
    /// Jellyfin stream index of the subtitle track; -1 = subtitles off.
    pub subtitle_stream_index: Option<i64>,
    pub can_seek: bool,
    /// Always "DirectPlay" for this app (no transcoding).
    pub play_method: String,
}

impl Default for PlaybackReport {
    fn default() -> Self {
        Self {
            item_id: String::new(),
            media_source_id: String::new(),
            play_session_id: String::new(),
            position_ticks: Some(0),
            is_paused: false,
            audio_stream_index: None,
            subtitle_stream_index: None,
            can_seek: true,
            play_method: "DirectPlay".to_owned(),
        }
    }
}

impl PlaybackReport {
    pub fn new(item_id: impl Into<String>, media_source_id: impl Into<String>, play_session_id: impl Into<String>) -> Self {
        Self {
            item_id: item_id.into(),
            media_source_id: media_source_id.into(),
            play_session_id: play_session_id.into(),
            ..Self::default()
        }
    }

    /// Body of /Sessions/Playing and /Sessions/Playing/Progress.
    pub fn to_progress_json(&self) -> Value {
        let mut map = JsonMap::new();
        map.insert("ItemId".to_owned(), Value::String(self.item_id.clone()));
        map.insert("MediaSourceId".to_owned(), Value::String(self.media_source_id.clone()));
        map.insert("PlaySessionId".to_owned(), Value::String(self.play_session_id.clone()));
        if let Some(ticks) = self.position_ticks {
            map.insert("PositionTicks".to_owned(), Value::from(ticks));
        }
        map.insert("IsPaused".to_owned(), Value::Bool(self.is_paused));
        map.insert("CanSeek".to_owned(), Value::Bool(self.can_seek));
        map.insert("PlayMethod".to_owned(), Value::String(self.play_method.clone()));
        if let Some(index) = self.audio_stream_index {
            map.insert("AudioStreamIndex".to_owned(), Value::from(index));
        }
        if let Some(index) = self.subtitle_stream_index {
            map.insert("SubtitleStreamIndex".to_owned(), Value::from(index));
        }
        Value::Object(map)
    }

    /// Body of /Sessions/Playing/Stopped.
    pub fn to_stopped_json(&self) -> Value {
        let mut map = JsonMap::new();
        map.insert("ItemId".to_owned(), Value::String(self.item_id.clone()));
        map.insert("MediaSourceId".to_owned(), Value::String(self.media_source_id.clone()));
        map.insert("PlaySessionId".to_owned(), Value::String(self.play_session_id.clone()));
        if let Some(ticks) = self.position_ticks {
            map.insert("PositionTicks".to_owned(), Value::from(ticks));
        }
        Value::Object(map)
    }
}

/// Sort keys for [`ItemQuery::sort_by`] (Jellyfin `ItemSortBy`,
/// client.dart:10-22).
pub mod sort_by {
    pub const SORT_NAME: &str = "SortName";
    pub const NAME: &str = "Name";
    pub const DATE_CREATED: &str = "DateCreated";
    pub const DATE_PLAYED: &str = "DatePlayed";
    pub const PREMIERE_DATE: &str = "PremiereDate";
    pub const PRODUCTION_YEAR: &str = "ProductionYear";
    pub const COMMUNITY_RATING: &str = "CommunityRating";
    pub const RUNTIME: &str = "Runtime";
    pub const RANDOM: &str = "Random";
    pub const DATE_LAST_CONTENT_ADDED: &str = "DateLastContentAdded";
    pub const SERIES_DATE_PLAYED: &str = "SeriesDatePlayed";
}

/// Filters for [`ItemQuery::filters`] (Jellyfin `ItemFilter`,
/// client.dart:25-32).
pub mod filter {
    pub const IS_FOLDER: &str = "IsFolder";
    pub const IS_NOT_FOLDER: &str = "IsNotFolder";
    pub const IS_PLAYED: &str = "IsPlayed";
    pub const IS_UNPLAYED: &str = "IsUnplayed";
    pub const IS_FAVORITE: &str = "IsFavorite";
    pub const IS_RESUMABLE: &str = "IsResumable";
}

/// Item types for [`ItemQuery::include_item_types`] (client.dart:35-43).
pub mod item_type {
    pub const MOVIE: &str = "Movie";
    pub const SERIES: &str = "Series";
    pub const SEASON: &str = "Season";
    pub const EPISODE: &str = "Episode";
    pub const FOLDER: &str = "Folder";
    pub const BOX_SET: &str = "BoxSet";
    pub const VIDEO: &str = "Video";
}

/// A library listing (`GET /Items`) (client.dart:54-87).
#[derive(Debug, Clone, PartialEq)]
pub struct ItemQuery {
    pub parent_id: Option<String>,
    pub include_item_types: Vec<String>,
    pub recursive: bool,
    pub search_term: Option<String>,
    pub sort_by: Vec<String>,
    pub descending: bool,
    pub filters: Vec<String>,
    pub start_index: i64,
    pub limit: Option<i64>,
}

impl Default for ItemQuery {
    fn default() -> Self {
        Self {
            parent_id: None,
            include_item_types: Vec::new(),
            recursive: false,
            search_term: None,
            sort_by: vec![sort_by::SORT_NAME.to_owned()],
            descending: false,
            filters: Vec::new(),
            start_index: 0,
            limit: None,
        }
    }
}

impl ItemQuery {
    /// This query paged to [start_index]/[limit] (client.dart:76-86).
    pub fn page(&self, start_index: i64, limit: i64) -> Self {
        Self {
            start_index,
            limit: Some(limit),
            ..self.clone()
        }
    }
}

/// The successor of [episode_id] in [episodes] (a series' episode
/// list in airing order), crossing seasons and skipping other copies
/// of the same episode (client.dart:651-663). `None` when last or
/// not in the list.
pub fn episode_after<'a>(episodes: &'a [JellyfinItem], episode_id: &str) -> Option<&'a JellyfinItem> {
    let at = episodes.iter().position(|e| e.id == episode_id)?;
    let cur = &episodes[at];
    episodes[at + 1..].iter().find(|e| {
        let same_episode = cur.index_number.is_some()
            && e.index_number == cur.index_number
            && e.parent_index_number == cur.parent_index_number;
        !same_episode
    })
}

/// The predecessor of [episode_id], the mirror of [`episode_after`]
/// (client.dart:668-680).
pub fn episode_before<'a>(episodes: &'a [JellyfinItem], episode_id: &str) -> Option<&'a JellyfinItem> {
    let at = episodes.iter().position(|e| e.id == episode_id)?;
    let cur = &episodes[at];
    episodes[..at].iter().rev().find(|e| {
        let same_episode = cur.index_number.is_some()
            && e.index_number == cur.index_number
            && e.parent_index_number == cur.parent_index_number;
        !same_episode
    })
}

impl JellyfinRef {
    /// The wire ref of a picked [item] (Dart `refForPick` +
    /// `pickFor`, session_media.dart:17-24 and
    /// jellyfin/format.dart:78-94): [server_id] is the account's (or
    /// the resolved link's) ServerId, falling back to the item's own
    /// `ServerId` when empty. The subtitle is "Series · S1E6" for
    /// episodes, the production year otherwise; the media source id
    /// is the first source's only when the item carries several.
    pub fn from_item(item: &JellyfinItem, server_id: &str) -> Self {
        let subtitle = if item.kind() == ItemKind::Episode {
            let mut parts: Vec<String> = Vec::new();
            if let Some(series) = &item.series_name {
                parts.push(series.clone());
            }
            if let Some(label) = item.episode_label() {
                parts.push(label);
            }
            parts.join(" · ")
        } else {
            item.production_year.map(|y| y.to_string()).unwrap_or_default()
        };
        JellyfinRef {
            server_id: if !server_id.is_empty() {
                server_id.to_owned()
            } else {
                item.server_id.clone().unwrap_or_default()
            },
            item_id: item.id.clone(),
            media_source_id: if item.media_sources.len() > 1 {
                Some(item.media_sources[0].id.clone())
            } else {
                None
            },
            title: item.name.clone(),
            subtitle: (!subtitle.is_empty()).then_some(subtitle),
            runtime_secs: item.run_time_secs(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(text: &str) -> JsonMap<String, Value> {
        serde_json::from_str::<Value>(text).unwrap().as_object().unwrap().clone()
    }

    #[test]
    fn dart_public_info_auth_and_user_shapes() {
        // jellyfin_client_test.dart:56-63,87-91 + captured fixtures.
        let pub_info = ServerInfo::from_json(&parse(
            r#"{"Id":"a3c3646f1fc722c7a34e0e47e5450b05","ServerName":"Example Server","Version":"10.11.11"}"#,
        ));
        assert_eq!(pub_info.id, "a3c3646f1fc722c7a34e0e47e5450b05");
        assert_eq!(pub_info.version, "10.11.11");
        assert_eq!(pub_info.name, "Example Server");

        let auth = AuthResult::from_json(&parse(
            r#"{"User":{"Name":"testuser","ServerId":"sid1","Id":"95b50af4ac466551c3887fd2f9f3e785","Policy":{"IsAdministrator":false}},"AccessToken":"TEST_ACCESS_TOKEN","ServerId":"a3c3646f1fc722c7a34e0e47e5450b05"}"#,
        ));
        assert_eq!(auth.access_token, "TEST_ACCESS_TOKEN");
        assert_eq!(auth.user.name, "testuser");
        assert_eq!(auth.server_id, "a3c3646f1fc722c7a34e0e47e5450b05");
        // ServerId falls back to the user's (models.dart:73).
        let auth2 = AuthResult::from_json(&parse(
            r#"{"User":{"Name":"u","ServerId":"sid-user","Id":"x"},"AccessToken":"t"}"#,
        ));
        assert_eq!(auth2.server_id, "sid-user");

        let me = JellyfinUser::from_json(&parse(
            r#"{"Name":"testuser","ServerId":"sid1","Id":"u1","PrimaryImageTag":"tag9","Policy":{"IsAdministrator":true}}"#,
        ));
        assert_eq!(me.primary_image_tag.as_deref(), Some("tag9"));
        assert!(me.is_administrator);
    }

    #[test]
    fn dart_resume_item_images_and_user_data() {
        // jellyfin_client_test.dart:139-154 (fixture resume.json,
        // first item, trimmed to the asserted fields).
        let item = JellyfinItem::from_json(&parse(
            r#"{"Id":"7519dde1027046c78339b41cb7d7eaf9","Name":"Ep","ServerId":"a3c3646f1fc722c7a34e0e47e5450b05","Type":"Episode","IndexNumber":3,"ParentIndexNumber":1,"SeriesId":"66d14ad0b34a4a6d92109a8f2f065259","SeriesName":"Copper Warden","SeriesPrimaryImageTag":"f88c4ef406e35cf8e57b8806ed1dc2b1","ParentBackdropItemId":"66d14ad0b34a4a6d92109a8f2f065259","ParentBackdropImageTags":["de68b0e680ebd1cddb3c6b205fdf4a0f"],"ParentThumbItemId":"66d14ad0b34a4a6d92109a8f2f065259","ParentThumbImageTag":"thumbtag","ParentLogoItemId":"66d14ad0b34a4a6d92109a8f2f065259","ParentLogoImageTag":"135451bd006549510b37aa74b66da20f","ImageTags":{"Primary":"11f0009c425e1167227df6fa723308f0"},"UserData":{"Played":true,"PlaybackPositionTicks":12080340000,"PlayCount":2,"IsFavorite":false}}"#,
        ));
        assert_eq!(item.kind(), ItemKind::Episode);
        assert_eq!(item.series_name.as_deref(), Some("Copper Warden"));
        assert!(item.user_data.is_resumable());
        assert_eq!(item.user_data.position_secs(), 1208.034);
        assert_eq!(item.episode_label().as_deref(), Some("S1E3"));
        assert_eq!(item.image(ImageType::Primary).unwrap().item_id, item.id);
        assert_eq!(
            item.image(ImageType::Backdrop).unwrap().item_id,
            "66d14ad0b34a4a6d92109a8f2f065259"
        );
        assert_eq!(
            item.image(ImageType::Logo).unwrap().tag,
            "135451bd006549510b37aa74b66da20f"
        );
        assert_eq!(
            item.image(ImageType::Thumb).unwrap().item_id,
            "66d14ad0b34a4a6d92109a8f2f065259"
        );
    }

    #[test]
    fn dart_item_detail_streams_and_mpv_mapping() {
        // jellyfin_client_test.dart:223-232,355-381 (fixture shapes).
        let item = JellyfinItem::from_json(&parse(
            r#"{"Id":"a43e1cfa5013da4ea9323c2ebdc22c3c","Name":"Ep","Type":"Episode","RunTimeTicks":14201120000,"MediaSources":[{"Id":"a43e1cfa5013da4ea9323c2ebdc22c3c","Container":"mkv","Size":1525319390,"Bitrate":9040670,"SupportsDirectPlay":true,"SupportsDirectStream":true,"DefaultAudioStreamIndex":1,"DefaultSubtitleStreamIndex":3,"MediaStreams":[{"Index":0,"Type":"Video","Codec":"h264","IsDefault":true},{"Index":1,"Type":"Audio","Language":"jpn","Codec":"eac3","Channels":2,"IsDefault":true,"Title":"Japanese"},{"Index":2,"Type":"Audio","Language":"eng","Codec":"eac3","Channels":2,"Title":"English"},{"Index":3,"Type":"Subtitle","Language":"eng","Codec":"ass","Title":"English (Full Subtitle)","IsDefault":true,"IsTextSubtitleStream":true},{"Index":5,"Type":"Subtitle","Language":"eng","Codec":"ass","Title":"English (CC)","IsExternal":true}]}],"MediaStreams":[{"Index":0,"Type":"Video"}]}"#,
        ));
        assert_eq!(item.run_time_secs(), Some(1420.112));
        let src = &item.media_sources[0];
        assert!(src.supports_direct_play);
        assert_eq!(src.size, Some(1525319390));
        assert_eq!(src.bitrate, Some(9040670));
        assert_eq!(
            src.streams_of(StreamType::Audio)
                .iter()
                .map(|s| s.language.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("jpn"), Some("eng")]
        );
        assert_eq!(item.media_streams.len(), 1);
        // mpv ids are per type, 1-based; external streams have none.
        assert_eq!(src.mpv_track_id(1), Some(1));
        assert_eq!(src.mpv_track_id(2), Some(2));
        assert_eq!(src.mpv_track_id(3), Some(1));
        assert_eq!(src.mpv_track_id(5), None, "external subtitle");
        assert_eq!(src.jellyfin_index_for_mpv_track(StreamType::Subtitle, 1), Some(3));
        assert_eq!(src.jellyfin_index_for_mpv_track(StreamType::Audio, 3), None);
        let eng = src.stream_at(3).unwrap();
        assert_eq!(eng.title.as_deref(), Some("English (Full Subtitle)"));
        assert_eq!(eng.codec.as_deref(), Some("ass"));
        assert!(!eng.is_external);
        // primarySource: first direct-play, else first.
        let info = PlaybackInfo {
            play_session_id: "ps1".to_owned(),
            media_sources: vec![MediaSource {
                id: "second".to_owned(),
                supports_direct_play: true,
                ..MediaSource::default()
            }],
        };
        assert_eq!(info.primary_source().unwrap().id, "second");
    }

    #[test]
    fn dart_page_paging_and_dates() {
        // jellyfin_client_test.dart:189-213,167-175,183-186.
        let page = ItemPage::from_json(&parse(
            r#"{"Items":[{"Id":"a","Type":"Series","UserData":{"UnplayedItemCount":12}}],"TotalRecordCount":218,"StartIndex":0}"#,
        ));
        assert_eq!(page.total_record_count, 218);
        assert!(page.has_more());
        assert_eq!(page.items[0].user_data.unplayed_item_count, Some(12));
        assert_eq!(page.items[0].kind(), ItemKind::Series);

        let item = JellyfinItem::from_json(&parse(
            r#"{"Id":"e","Type":"Episode","PremiereDate":"2010-01-01T00:00:00.0000000Z","DateCreated":"2026-10-01T12:00:00.0000000Z","Genres":["Drama","Action"],"ProviderIds":{"Tvdb":"431162","Tmdb":"220542","Bad":""},"UserData":{"Played":true,"LastPlayedDate":"2026-10-07T20:00:00Z"}}"#,
        ));
        // 2010-01-01T00:00:00Z and 2026-10-01T12:00:00Z epoch ms.
        assert_eq!(item.premiere_date_ms, Some(1_262_304_000_000));
        assert_eq!(item.date_created_ms, Some(1_790_856_000_000));
        assert_eq!(item.user_data.last_played_date_ms, Some(1_791_403_200_000));
        assert_eq!(item.genres, vec!["Drama".to_owned(), "Action".to_owned()]);
        assert_eq!(item.provider_id("tvdb"), Some(431162));
        assert_eq!(item.provider_id("TMDB"), Some(220542));
        assert_eq!(item.provider_id("Bad"), None, "empty provider ids dropped");
        assert_eq!(item.provider_id("missing"), None);
        // Missing TotalRecordCount defaults to the page length.
        let page2 = ItemPage::from_json(&parse(r#"{"Items":[{"Id":"x"}]}"#));
        assert_eq!(page2.total_record_count, 1);
        assert!(!page2.has_more());
    }

    #[test]
    fn dart_playback_report_bodies() {
        // jellyfin_client_test.dart:397-431.
        let mut r = PlaybackReport::new("i", "m", "p");
        r.position_ticks = Some(30 * TICKS_PER_SECOND);
        r.audio_stream_index = Some(1);
        r.subtitle_stream_index = Some(3);
        assert_eq!(
            r.to_progress_json(),
            json!({"ItemId":"i","MediaSourceId":"m","PlaySessionId":"p","PositionTicks":300000000,"IsPaused":false,"CanSeek":true,"PlayMethod":"DirectPlay","AudioStreamIndex":1,"SubtitleStreamIndex":3})
        );
        r.is_paused = true;
        r.subtitle_stream_index = Some(-1);
        let progress = r.to_progress_json();
        assert_eq!(progress["IsPaused"], json!(true));
        assert_eq!(progress["SubtitleStreamIndex"], json!(-1));
        assert_eq!(
            r.to_stopped_json(),
            json!({"ItemId":"i","MediaSourceId":"m","PlaySessionId":"p","PositionTicks":300000000})
        );
        // No position: omitted from both bodies.
        r.position_ticks = None;
        assert!(r.to_progress_json().get("PositionTicks").is_none());
        assert!(r.to_stopped_json().get("PositionTicks").is_none());
    }

    #[test]
    fn ticks_conversions_mirror_dart() {
        // jellyfin_client_test.dart:448-451.
        assert_eq!(secs_to_ticks(1.0), TICKS_PER_SECOND);
        assert_eq!(ticks_to_secs(14_201_120_000), 1420.112);
        assert_eq!(secs_to_ticks(1420.112), 14_201_120_000);
    }

    #[test]
    fn dart_media_segments_parse_and_sort() {
        // jellyfin_client_test.dart:325-351: the client sorts by
        // start; the model just parses.
        let items = parse(
            r#"{"Items":[{"Id":"a1","ItemId":"it","Type":"Outro","StartTicks":12900000000,"EndTicks":13800000000},{"Id":"a2","ItemId":"it","Type":"Intro","StartTicks":300000000,"EndTicks":1200000000},{"Id":"a3","ItemId":"it","Type":"Something","StartTicks":14000000000,"EndTicks":14100000000}]}"#,
        );
        let mut segs: Vec<MediaSegment> = s_objects(items.get("Items"))
            .iter()
            .map(|m| MediaSegment::from_json(m))
            .collect();
        segs.sort_by_key(|s| s.start_ticks);
        assert_eq!(
            segs.iter().map(|s| s.segment_type).collect::<Vec<_>>(),
            vec![SegmentType::Intro, SegmentType::Outro, SegmentType::Unknown]
        );
        assert_eq!((segs[0].start_secs(), segs[0].end_secs()), (30.0, 120.0));
        assert_eq!(segs[0].item_id, "it");
        assert_eq!(SegmentType::parse(Some("Something")), SegmentType::Unknown);
        assert_eq!(SegmentType::parse(None), SegmentType::Unknown);
    }

    #[test]
    fn episode_neighbours_cross_seasons_and_skip_copies() {
        // jellyfin_client_test.dart:272-300 (synthetic list).
        let ep = |id: &str, season: i64, number: i64| JellyfinItem {
            id: id.to_owned(),
            parent_index_number: Some(season),
            index_number: Some(number),
            ..JellyfinItem::default()
        };
        let eps = vec![
            ep("s2e12", 2, 12),
            ep("s3e1a", 3, 1),
            ep("s3e1b", 3, 1),
            ep("s3e2", 3, 2),
            ep("s3e3", 3, 3),
        ];
        assert_eq!(episode_after(&eps, "s2e12").unwrap().id, "s3e1a");
        assert_eq!(episode_after(&eps, "s3e1a").unwrap().id, "s3e2");
        assert_eq!(episode_after(&eps, "s3e1b").unwrap().id, "s3e2");
        assert_eq!(episode_after(&eps, "s3e3"), None);
        assert_eq!(episode_after(&eps, "nope"), None);
        assert_eq!(episode_before(&eps, "s3e2").unwrap().id, "s3e1b");
        assert_eq!(episode_before(&eps, "s3e1a").unwrap().id, "s2e12");
        assert_eq!(episode_before(&eps, "s2e12"), None);
    }

    #[test]
    fn ref_from_item_mirrors_pick_for() {
        // format.dart pickFor + session_media.dart refForPick.
        let mut episode = JellyfinItem::from_json(&parse(
            r#"{"Id":"it1","Name":"Bread and Bandits","Type":"Episode","ServerId":"srv-item","SeriesName":"Copper Warden","ParentIndexNumber":1,"IndexNumber":6,"RunTimeTicks":14200000000,"MediaSources":[{"Id":"m1"},{"Id":"m2"}]}"#,
        ));
        let r = JellyfinRef::from_item(&episode, "srv-acct");
        assert_eq!(r.server_id, "srv-acct", "the account's id wins");
        assert_eq!(
            (r.item_id.as_str(), r.title.as_str()),
            ("it1", "Bread and Bandits")
        );
        assert_eq!(r.subtitle.as_deref(), Some("Copper Warden · S1E6"));
        assert_eq!(r.media_source_id.as_deref(), Some("m1"), "several sources: first");
        assert_eq!(r.runtime_secs, Some(1420.0));

        episode.media_sources.truncate(1);
        let r = JellyfinRef::from_item(&episode, "");
        assert_eq!(r.server_id, "srv-item", "falls back to the item's ServerId");
        assert_eq!(r.media_source_id, None, "one source: no explicit id");

        let movie = JellyfinItem::from_json(&parse(
            r#"{"Id":"mv","Name":"Film","Type":"Movie","ProductionYear":2019}"#,
        ));
        let r = JellyfinRef::from_item(&movie, "srv");
        assert_eq!(r.subtitle.as_deref(), Some("2019"));
        assert_eq!(r.runtime_secs, None);
    }
}
