// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/jellyfin/models.rs
//! Typed views of Jellyfin API JSON, ported from
//! `packages/core/lib/src/jellyfin/models.dart`.
//!
//! Only the fields a client UI and the player need; everything is parsed
//! leniently (missing fields become `None`, `false` or `0`) because Jellyfin
//! omits fields freely. `serde` field names are the exact Jellyfin PascalCase
//! names, plus camelCase aliases for tolerant parsing.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

/// Jellyfin positions and durations are in ticks: 10,000,000 per second.
pub const JELLYFIN_TICKS_PER_SECOND: i64 = 10_000_000;

/// Convert a duration to Jellyfin ticks (`d.inMicroseconds * 10` in Dart).
pub fn duration_to_ticks(d: Duration) -> i64 {
    let micros = i64::try_from(d.as_micros()).unwrap_or(i64::MAX);
    micros.saturating_mul(10)
}

/// Convert Jellyfin ticks to a duration (`ticks ~/ 10` microseconds in Dart).
///
/// Dart's `Duration` is signed while `std::time::Duration` is not, so negative
/// ticks clamp to zero. Jellyfin never sends negative positions or ranges.
pub fn ticks_to_duration(ticks: i64) -> Duration {
    let micros = if ticks <= 0 { 0 } else { (ticks / 10) as u64 };
    Duration::from_micros(micros)
}

/// A decoded Jellyfin JSON object (`Map<String, dynamic>` in Dart).
pub type JellyfinJson = Map<String, Value>;

// ---------------------------------------------------------------- JSON helpers

/// Look up a field by its Jellyfin PascalCase name, falling back to the
/// camelCase spelling (`ServerId` -> `serverId`) when the PascalCase key is
/// absent. A present-but-null PascalCase key wins, matching Dart's map lookup.
fn field<'a>(j: &'a JellyfinJson, name: &str) -> Option<&'a Value> {
    if let Some(value) = j.get(name) {
        return Some(value);
    }
    let mut chars = name.chars();
    let first = chars.next()?;
    if !first.is_ascii_uppercase() {
        return None;
    }
    let mut alias = String::with_capacity(name.len());
    alias.push(first.to_ascii_lowercase());
    alias.push_str(chars.as_str());
    j.get(&alias)
}

fn str_value(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

fn str_field(j: &JellyfinJson, name: &str) -> Option<String> {
    str_value(field(j, name))
}

fn int_value(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                Some(int)
            } else if let Some(uint) = number.as_u64() {
                Some(i64::try_from(uint).unwrap_or(i64::MAX))
            } else {
                number.as_f64().map(trunc_to_i64)
            }
        }
        _ => None,
    }
}

fn trunc_to_i64(value: f64) -> i64 {
    if !value.is_finite() {
        return 0;
    }
    let truncated = value.trunc();
    if truncated >= i64::MAX as f64 {
        i64::MAX
    } else if truncated <= i64::MIN as f64 {
        i64::MIN
    } else {
        truncated as i64
    }
}

fn int_field(j: &JellyfinJson, name: &str) -> Option<i64> {
    int_value(field(j, name))
}

fn float_value(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        _ => None,
    }
}

fn float_field(j: &JellyfinJson, name: &str) -> Option<f64> {
    float_value(field(j, name))
}

fn bool_value(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(true)))
}

fn bool_field(j: &JellyfinJson, name: &str) -> bool {
    bool_value(field(j, name))
}

fn parse_date(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(date) = DateTime::parse_from_rfc3339(text) {
        return Some(date.with_timezone(&Utc));
    }
    // Dart's DateTime.tryParse also accepts timestamps without an offset and
    // date-only strings. Treat those as UTC for deterministic results.
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(text, format) {
            return Some(DateTime::from_naive_utc_and_offset(naive, Utc));
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        let naive = date.and_hms_opt(0, 0, 0)?;
        return Some(DateTime::from_naive_utc_and_offset(naive, Utc));
    }
    None
}

fn date_value(value: Option<&Value>) -> Option<DateTime<Utc>> {
    match value? {
        Value::String(text) => parse_date(text),
        _ => None,
    }
}

fn date_field(j: &JellyfinJson, name: &str) -> Option<DateTime<Utc>> {
    date_value(field(j, name))
}

fn object_field<'a>(j: &'a JellyfinJson, name: &str) -> Option<&'a JellyfinJson> {
    field(j, name).and_then(|value| value.as_object())
}

fn objects(value: Option<&Value>) -> Vec<&JellyfinJson> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(|item| item.as_object()).collect(),
        _ => Vec::new(),
    }
}

fn dart_value_to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

fn strings_field(j: &JellyfinJson, name: &str) -> Vec<String> {
    match field(j, name) {
        Some(Value::Array(items)) => items.iter().map(dart_value_to_string).collect(),
        _ => Vec::new(),
    }
}

fn string_map(value: Option<&Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(Value::Object(map)) = value {
        for (key, item) in map {
            out.insert(key.clone(), dart_value_to_string(item));
        }
    }
    out
}

fn provider_ids(value: Option<&Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(Value::Object(map)) = value {
        for (key, item) in map {
            if let Value::String(text) = item {
                if text.is_empty() {
                    continue;
                }
                out.insert(key.clone(), text.clone());
            }
        }
    }
    out
}

// ------------------------------------------------------------ tolerant decoding

macro_rules! tolerant_deserialize {
    ($($ty:ty),* $(,)?) => {
        $(
            impl<'de> Deserialize<'de> for $ty {
                fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
                where
                    D: Deserializer<'de>,
                {
                    let value = <Value as Deserialize>::deserialize(deserializer)?;
                    Ok(Self::from_value(&value))
                }
            }
        )*
    };
}

// ---------------------------------------------------------------- server/users

/// `/System/Info/Public`. `id` is the ServerId: the stable key for a linked
/// server (URLs may change, the id does not).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct JellyfinServerInfo {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "ServerName")]
    pub name: String,
    #[serde(rename = "Version")]
    pub version: String,
}

impl JellyfinServerInfo {
    pub fn from_json(j: &JellyfinJson) -> Self {
        Self {
            id: str_field(j, "Id").unwrap_or_default(),
            name: str_field(j, "ServerName").unwrap_or_default(),
            version: str_field(j, "Version").unwrap_or_default(),
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct JellyfinUser {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "ServerId")]
    pub server_id: Option<String>,
    #[serde(rename = "PrimaryImageTag")]
    pub primary_image_tag: Option<String>,
    #[serde(rename = "Policy", serialize_with = "serialize_policy")]
    pub is_administrator: bool,
}

#[derive(Serialize)]
struct JellyfinPolicyJson {
    #[serde(rename = "IsAdministrator")]
    is_administrator: bool,
}

fn serialize_policy<S>(value: &bool, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    JellyfinPolicyJson {
        is_administrator: *value,
    }
    .serialize(serializer)
}

impl JellyfinUser {
    pub fn from_json(j: &JellyfinJson) -> Self {
        let is_administrator =
            object_field(j, "Policy").is_some_and(|policy| bool_field(policy, "IsAdministrator"));
        Self {
            id: str_field(j, "Id").unwrap_or_default(),
            name: str_field(j, "Name").unwrap_or_default(),
            server_id: str_field(j, "ServerId"),
            primary_image_tag: str_field(j, "PrimaryImageTag"),
            is_administrator,
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }
}

/// Result of a sign-in. Persist `access_token`, `user.id` and `server_id`
/// (keyed by ServerId); the token stays valid until logout or revocation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct JellyfinAuthResult {
    #[serde(rename = "AccessToken")]
    pub access_token: String,
    #[serde(rename = "User")]
    pub user: JellyfinUser,
    #[serde(rename = "ServerId")]
    pub server_id: String,
}

impl JellyfinAuthResult {
    pub fn from_json(j: &JellyfinJson) -> Self {
        let user = object_field(j, "User")
            .map(JellyfinUser::from_json)
            .unwrap_or_default();
        let server_id = str_field(j, "ServerId")
            .or_else(|| user.server_id.clone())
            .unwrap_or_default();
        Self {
            access_token: str_field(j, "AccessToken").unwrap_or_default(),
            user,
            server_id,
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }
}

/// A pending Quick Connect request. Show `code` to the user (they enter it in
/// Jellyfin: user menu > Quick Connect); keep `secret` private, it is what the
/// app polls and signs in with.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct QuickConnectSession {
    #[serde(rename = "Code")]
    pub code: String,
    #[serde(rename = "Secret")]
    pub secret: String,
    #[serde(rename = "Authenticated")]
    pub authenticated: bool,
}

impl QuickConnectSession {
    pub fn from_json(j: &JellyfinJson) -> Self {
        Self {
            code: str_field(j, "Code").unwrap_or_default(),
            secret: str_field(j, "Secret").unwrap_or_default(),
            authenticated: bool_field(j, "Authenticated"),
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }
}

// ------------------------------------------------------------------ user data

/// Per-user state of an item.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct JellyfinUserData {
    #[serde(rename = "Played")]
    pub played: bool,
    #[serde(rename = "PlaybackPositionTicks")]
    pub playback_position_ticks: i64,
    #[serde(rename = "PlayCount")]
    pub play_count: i64,
    #[serde(rename = "IsFavorite")]
    pub is_favorite: bool,
    /// Folders (series, seasons) only: episodes left to watch.
    #[serde(rename = "UnplayedItemCount")]
    pub unplayed_item_count: Option<i64>,
    #[serde(rename = "PlayedPercentage")]
    pub played_percentage: Option<f64>,
    #[serde(rename = "LastPlayedDate")]
    pub last_played_date: Option<DateTime<Utc>>,
}

impl JellyfinUserData {
    pub fn from_json(j: &JellyfinJson) -> Self {
        Self {
            played: bool_field(j, "Played"),
            playback_position_ticks: int_field(j, "PlaybackPositionTicks").unwrap_or(0),
            play_count: int_field(j, "PlayCount").unwrap_or(0),
            is_favorite: bool_field(j, "IsFavorite"),
            unplayed_item_count: int_field(j, "UnplayedItemCount"),
            played_percentage: float_field(j, "PlayedPercentage"),
            last_played_date: date_field(j, "LastPlayedDate"),
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }

    pub fn position(&self) -> Duration {
        ticks_to_duration(self.playback_position_ticks)
    }

    /// Has a resume point (Continue Watching).
    pub fn is_resumable(&self) -> bool {
        self.playback_position_ticks > 0
    }
}

// ---------------------------------------------------------------------- images

/// Image kinds a UI uses. Backdrop can have several (index), the rest one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum JellyfinImageType {
    #[default]
    Primary,
    Backdrop,
    Thumb,
    Logo,
    Banner,
}

impl JellyfinImageType {
    pub fn api_name(self) -> &'static str {
        match self {
            Self::Primary => "Primary",
            Self::Backdrop => "Backdrop",
            Self::Thumb => "Thumb",
            Self::Logo => "Logo",
            Self::Banner => "Banner",
        }
    }

    /// Dart enum `.name` (`primary`, `backdrop`, ...).
    pub fn name(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Backdrop => "backdrop",
            Self::Thumb => "thumb",
            Self::Logo => "logo",
            Self::Banner => "banner",
        }
    }

    /// Case-insensitive lookup by Jellyfin's image type name.
    pub fn from_api_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("Primary") {
            Some(Self::Primary)
        } else if name.eq_ignore_ascii_case("Backdrop") {
            Some(Self::Backdrop)
        } else if name.eq_ignore_ascii_case("Thumb") {
            Some(Self::Thumb)
        } else if name.eq_ignore_ascii_case("Logo") {
            Some(Self::Logo)
        } else if name.eq_ignore_ascii_case("Banner") {
            Some(Self::Banner)
        } else {
            None
        }
    }
}

impl fmt::Display for JellyfinImageType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.api_name())
    }
}

impl Serialize for JellyfinImageType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.api_name())
    }
}

impl<'de> Deserialize<'de> for JellyfinImageType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let Some(name) = value.as_str() else {
            return Err(serde::de::Error::custom(
                "Jellyfin image type must be a string",
            ));
        };
        Self::from_api_name(name)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown Jellyfin image type: {name}")))
    }
}

/// A concrete image: which item owns it and its tag. The tag changes when the
/// image changes, so `(item_id, type, index, tag, max_width)` is a safe cache
/// key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize)]
pub struct JellyfinImageRef {
    #[serde(rename = "itemId")]
    pub item_id: String,
    #[serde(rename = "type")]
    pub image_type: JellyfinImageType,
    #[serde(rename = "tag")]
    pub tag: String,
    #[serde(rename = "index")]
    pub index: i64,
}

impl JellyfinImageRef {
    pub fn new(
        item_id: impl Into<String>,
        image_type: JellyfinImageType,
        tag: impl Into<String>,
    ) -> Self {
        Self {
            item_id: item_id.into(),
            image_type,
            tag: tag.into(),
            index: 0,
        }
    }

    pub fn with_index(mut self, index: i64) -> Self {
        self.index = index;
        self
    }

    pub fn from_json(j: &JellyfinJson) -> Self {
        let image_type = str_field(j, "Type")
            .and_then(|name| JellyfinImageType::from_api_name(&name))
            .unwrap_or_default();
        Self {
            item_id: str_field(j, "ItemId").unwrap_or_default(),
            image_type,
            tag: str_field(j, "Tag").unwrap_or_default(),
            index: int_field(j, "Index").unwrap_or(0),
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }
}

// ----------------------------------------------------------------------- items

/// Item types the app distinguishes; anything else is `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum JellyfinItemKind {
    Movie,
    Series,
    Season,
    Episode,
    Folder,
    CollectionFolder,
    BoxSet,
    Video,
    #[default]
    Other,
}

impl JellyfinItemKind {
    /// Dart `JellyfinItemKind.parse(String? type)`.
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some("Movie") => Self::Movie,
            Some("Series") => Self::Series,
            Some("Season") => Self::Season,
            Some("Episode") => Self::Episode,
            Some("Folder") => Self::Folder,
            Some("CollectionFolder") | Some("UserView") => Self::CollectionFolder,
            Some("BoxSet") => Self::BoxSet,
            Some("Video") | Some("MusicVideo") => Self::Video,
            _ => Self::Other,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::parse(Some(value))
    }

    /// Dart enum `.name`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series => "series",
            Self::Season => "season",
            Self::Episode => "episode",
            Self::Folder => "folder",
            Self::CollectionFolder => "collectionFolder",
            Self::BoxSet => "boxSet",
            Self::Video => "video",
            Self::Other => "other",
        }
    }

    /// Canonical Jellyfin API item type name for serialization.
    pub fn api_name(self) -> &'static str {
        match self {
            Self::Movie => "Movie",
            Self::Series => "Series",
            Self::Season => "Season",
            Self::Episode => "Episode",
            Self::Folder => "Folder",
            Self::CollectionFolder => "CollectionFolder",
            Self::BoxSet => "BoxSet",
            Self::Video => "Video",
            Self::Other => "Other",
        }
    }
}

impl fmt::Display for JellyfinItemKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl Serialize for JellyfinItemKind {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.api_name())
    }
}

impl<'de> Deserialize<'de> for JellyfinItemKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(Self::parse(value.as_str()))
    }
}

/// One library item (view, series, season, episode, movie, folder...).
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct JellyfinItem {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Name")]
    pub name: String,
    /// Raw Jellyfin type ("Episode", "Series", ...); see [`JellyfinItem::kind`].
    #[serde(rename = "Type")]
    pub item_type: String,
    #[serde(rename = "ServerId")]
    pub server_id: Option<String>,
    #[serde(rename = "IsFolder")]
    pub is_folder: bool,
    /// Libraries only: "movies", "tvshows", "homevideos", ...
    #[serde(rename = "CollectionType")]
    pub collection_type: Option<String>,
    #[serde(rename = "Overview")]
    pub overview: Option<String>,
    #[serde(rename = "ProductionYear")]
    pub production_year: Option<i64>,
    #[serde(rename = "PremiereDate")]
    pub premiere_date: Option<DateTime<Utc>>,
    /// When the item was added to the library (needs `DateCreated` in
    /// `fields`; the client's list fields include it).
    #[serde(rename = "DateCreated")]
    pub date_created: Option<DateTime<Utc>>,
    #[serde(rename = "CommunityRating")]
    pub community_rating: Option<f64>,
    #[serde(rename = "OfficialRating")]
    pub official_rating: Option<String>,
    #[serde(rename = "RunTimeTicks")]
    pub run_time_ticks: Option<i64>,
    #[serde(rename = "Container")]
    pub container: Option<String>,
    #[serde(rename = "MediaType")]
    pub media_type: Option<String>,

    // Episodes / seasons.
    #[serde(rename = "SeriesId")]
    pub series_id: Option<String>,
    #[serde(rename = "SeriesName")]
    pub series_name: Option<String>,
    #[serde(rename = "SeasonId")]
    pub season_id: Option<String>,
    #[serde(rename = "SeasonName")]
    pub season_name: Option<String>,
    /// Episode number, or season number for a season.
    #[serde(rename = "IndexNumber")]
    pub index_number: Option<i64>,
    /// Season number of an episode.
    #[serde(rename = "ParentIndexNumber")]
    pub parent_index_number: Option<i64>,
    #[serde(rename = "ChildCount")]
    pub child_count: Option<i64>,
    #[serde(rename = "RecursiveItemCount")]
    pub recursive_item_count: Option<i64>,

    #[serde(rename = "UserData")]
    pub user_data: JellyfinUserData,
    #[serde(rename = "PrimaryImageAspectRatio")]
    pub primary_image_aspect_ratio: Option<f64>,
    #[serde(rename = "ImageTags")]
    pub image_tags: HashMap<String, String>,
    #[serde(rename = "BackdropImageTags")]
    pub backdrop_image_tags: Vec<String>,
    #[serde(rename = "SeriesPrimaryImageTag")]
    pub series_primary_image_tag: Option<String>,
    #[serde(rename = "ParentBackdropItemId")]
    pub parent_backdrop_item_id: Option<String>,
    #[serde(rename = "ParentBackdropImageTags")]
    pub parent_backdrop_image_tags: Vec<String>,
    #[serde(rename = "ParentThumbItemId")]
    pub parent_thumb_item_id: Option<String>,
    #[serde(rename = "ParentThumbImageTag")]
    pub parent_thumb_image_tag: Option<String>,
    #[serde(rename = "ParentLogoItemId")]
    pub parent_logo_item_id: Option<String>,
    #[serde(rename = "ParentLogoImageTag")]
    pub parent_logo_image_tag: Option<String>,

    /// Ids on other databases (`AniList`, `Tvdb`, `Imdb`...), as Jellyfin's
    /// metadata plugins set them; empty when none or not requested.
    #[serde(rename = "ProviderIds")]
    pub provider_ids: HashMap<String, String>,

    /// Present on full item responses for playable items.
    #[serde(rename = "MediaSources")]
    pub media_sources: Vec<JellyfinMediaSource>,
    /// Streams of the default source; present on full item responses and when
    /// MediaStreams was requested in `fields`.
    #[serde(rename = "MediaStreams")]
    pub media_streams: Vec<JellyfinMediaStream>,
}

impl JellyfinItem {
    pub fn from_json(j: &JellyfinJson) -> Self {
        let user_data = object_field(j, "UserData")
            .map(JellyfinUserData::from_json)
            .unwrap_or_default();
        let media_sources = objects(field(j, "MediaSources"))
            .into_iter()
            .map(JellyfinMediaSource::from_json)
            .collect();
        let media_streams = objects(field(j, "MediaStreams"))
            .into_iter()
            .map(JellyfinMediaStream::from_json)
            .collect();
        Self {
            id: str_field(j, "Id").unwrap_or_default(),
            name: str_field(j, "Name").unwrap_or_default(),
            item_type: str_field(j, "Type").unwrap_or_default(),
            server_id: str_field(j, "ServerId"),
            is_folder: bool_field(j, "IsFolder"),
            collection_type: str_field(j, "CollectionType"),
            overview: str_field(j, "Overview"),
            production_year: int_field(j, "ProductionYear"),
            premiere_date: date_field(j, "PremiereDate"),
            date_created: date_field(j, "DateCreated"),
            community_rating: float_field(j, "CommunityRating"),
            official_rating: str_field(j, "OfficialRating"),
            run_time_ticks: int_field(j, "RunTimeTicks"),
            container: str_field(j, "Container"),
            media_type: str_field(j, "MediaType"),
            series_id: str_field(j, "SeriesId"),
            series_name: str_field(j, "SeriesName"),
            season_id: str_field(j, "SeasonId"),
            season_name: str_field(j, "SeasonName"),
            index_number: int_field(j, "IndexNumber"),
            parent_index_number: int_field(j, "ParentIndexNumber"),
            child_count: int_field(j, "ChildCount"),
            recursive_item_count: int_field(j, "RecursiveItemCount"),
            user_data,
            primary_image_aspect_ratio: float_field(j, "PrimaryImageAspectRatio"),
            image_tags: string_map(field(j, "ImageTags")),
            backdrop_image_tags: strings_field(j, "BackdropImageTags"),
            series_primary_image_tag: str_field(j, "SeriesPrimaryImageTag"),
            parent_backdrop_item_id: str_field(j, "ParentBackdropItemId"),
            parent_backdrop_image_tags: strings_field(j, "ParentBackdropImageTags"),
            parent_thumb_item_id: str_field(j, "ParentThumbItemId"),
            parent_thumb_image_tag: str_field(j, "ParentThumbImageTag"),
            parent_logo_item_id: str_field(j, "ParentLogoItemId"),
            parent_logo_image_tag: str_field(j, "ParentLogoImageTag"),
            provider_ids: provider_ids(field(j, "ProviderIds")),
            media_sources,
            media_streams,
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }

    pub fn kind(&self) -> JellyfinItemKind {
        JellyfinItemKind::parse(Some(self.item_type.as_str()))
    }

    /// A provider id as a number (`provider_id("AniList")`), case-insensitive
    /// on the provider's name; `None` when absent or not a number.
    pub fn provider_id(&self, provider: &str) -> Option<i64> {
        let wanted = provider.to_lowercase();
        self.provider_ids
            .iter()
            .find(|entry| entry.0.to_lowercase() == wanted)
            .and_then(|entry| entry.1.trim().parse::<i64>().ok())
    }

    pub fn run_time(&self) -> Option<Duration> {
        self.run_time_ticks.map(ticks_to_duration)
    }

    /// "S2E12" for episodes with both numbers, else `None`.
    pub fn episode_label(&self) -> Option<String> {
        match (self.parent_index_number, self.index_number) {
            (Some(season), Some(episode)) => Some(format!("S{season}E{episode}")),
            _ => None,
        }
    }

    /// The item's own image of `image_type`, if it has one. `index` selects a
    /// backdrop (default 0); other image kinds ignore it.
    pub fn own_image(&self, image_type: JellyfinImageType) -> Option<JellyfinImageRef> {
        self.own_image_at(image_type, 0)
    }

    pub fn own_image_at(
        &self,
        image_type: JellyfinImageType,
        index: i64,
    ) -> Option<JellyfinImageRef> {
        if image_type == JellyfinImageType::Backdrop {
            let position = usize::try_from(index).ok()?;
            let tag = self.backdrop_image_tags.get(position)?;
            return Some(JellyfinImageRef {
                item_id: self.id.clone(),
                image_type,
                tag: tag.clone(),
                index,
            });
        }
        let tag = self.image_tags.get(image_type.api_name())?;
        Some(JellyfinImageRef {
            item_id: self.id.clone(),
            image_type,
            tag: tag.clone(),
            index: 0,
        })
    }

    /// Best image of `image_type` for display: the item's own, else the
    /// parent's (series/season art that Jellyfin inlines on episodes and
    /// seasons). For [`JellyfinImageType::Primary`] on an episode or season
    /// without its own image this falls back to the series poster.
    pub fn image(&self, image_type: JellyfinImageType) -> Option<JellyfinImageRef> {
        if let Some(own) = self.own_image(image_type) {
            return Some(own);
        }
        match image_type {
            JellyfinImageType::Primary => {
                if let (Some(series_id), Some(tag)) =
                    (&self.series_id, &self.series_primary_image_tag)
                {
                    return Some(JellyfinImageRef {
                        item_id: series_id.clone(),
                        image_type,
                        tag: tag.clone(),
                        index: 0,
                    });
                }
            }
            JellyfinImageType::Backdrop => {
                if let (Some(item_id), Some(tag)) = (
                    &self.parent_backdrop_item_id,
                    self.parent_backdrop_image_tags.first(),
                ) {
                    return Some(JellyfinImageRef {
                        item_id: item_id.clone(),
                        image_type,
                        tag: tag.clone(),
                        index: 0,
                    });
                }
            }
            JellyfinImageType::Thumb => {
                if let (Some(item_id), Some(tag)) =
                    (&self.parent_thumb_item_id, &self.parent_thumb_image_tag)
                {
                    return Some(JellyfinImageRef {
                        item_id: item_id.clone(),
                        image_type,
                        tag: tag.clone(),
                        index: 0,
                    });
                }
            }
            JellyfinImageType::Logo => {
                if let (Some(item_id), Some(tag)) =
                    (&self.parent_logo_item_id, &self.parent_logo_image_tag)
                {
                    return Some(JellyfinImageRef {
                        item_id: item_id.clone(),
                        image_type,
                        tag: tag.clone(),
                        index: 0,
                    });
                }
            }
            JellyfinImageType::Banner => {}
        }
        None
    }
}

/// A page of items. `start_index + items.len() < total_record_count` means
/// there is more.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct JellyfinItemPage {
    #[serde(rename = "Items")]
    pub items: Vec<JellyfinItem>,
    #[serde(rename = "TotalRecordCount")]
    pub total_record_count: i64,
    #[serde(rename = "StartIndex")]
    pub start_index: i64,
}

impl JellyfinItemPage {
    pub fn from_json(j: &JellyfinJson) -> Self {
        let items: Vec<JellyfinItem> = objects(field(j, "Items"))
            .into_iter()
            .map(JellyfinItem::from_json)
            .collect();
        let total_record_count = int_field(j, "TotalRecordCount").unwrap_or(items.len() as i64);
        let start_index = int_field(j, "StartIndex").unwrap_or(0);
        Self {
            items,
            total_record_count,
            start_index,
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }

    pub fn has_more(&self) -> bool {
        self.start_index.saturating_add(self.items.len() as i64) < self.total_record_count
    }
}

// -------------------------------------------------------------- media streams

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum JellyfinStreamType {
    Video,
    Audio,
    Subtitle,
    #[default]
    Other,
}

impl JellyfinStreamType {
    /// Dart `JellyfinStreamType.parse(String? s)`.
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some("Video") => Self::Video,
            Some("Audio") => Self::Audio,
            Some("Subtitle") => Self::Subtitle,
            _ => Self::Other,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::parse(Some(value))
    }

    /// Dart enum `.name`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Subtitle => "subtitle",
            Self::Other => "other",
        }
    }

    pub fn api_name(self) -> &'static str {
        match self {
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Subtitle => "Subtitle",
            Self::Other => "Other",
        }
    }
}

impl fmt::Display for JellyfinStreamType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl Serialize for JellyfinStreamType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.api_name())
    }
}

impl<'de> Deserialize<'de> for JellyfinStreamType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(Self::parse(value.as_str()))
    }
}

/// One track of a media source. `index` is Jellyfin's stream index: the value
/// for AudioStreamIndex / SubtitleStreamIndex in progress reports. For
/// embedded streams in an mkv it equals the ffprobe stream index, so mpv's
/// track id is the position among streams of the same type (mpv counts audio
/// and subtitle ids separately, from 1); see [`JellyfinMediaSource::mpv_track_id`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JellyfinMediaStream {
    #[serde(rename = "Index")]
    pub index: i64,
    #[serde(rename = "Type")]
    pub stream_type: JellyfinStreamType,
    #[serde(rename = "Codec")]
    pub codec: Option<String>,
    #[serde(rename = "Language")]
    pub language: Option<String>,
    #[serde(rename = "Title")]
    pub title: Option<String>,
    #[serde(rename = "DisplayTitle")]
    pub display_title: Option<String>,
    #[serde(rename = "Channels")]
    pub channels: Option<i64>,
    #[serde(rename = "ChannelLayout")]
    pub channel_layout: Option<String>,
    #[serde(rename = "IsDefault")]
    pub is_default: bool,
    #[serde(rename = "IsForced")]
    pub is_forced: bool,
    #[serde(rename = "IsExternal")]
    pub is_external: bool,
    #[serde(rename = "IsHearingImpaired")]
    pub is_hearing_impaired: bool,
    #[serde(rename = "IsTextSubtitleStream")]
    pub is_text_subtitle_stream: bool,
    /// External subtitles only: path on the server, not reachable by clients.
    #[serde(rename = "DeliveryUrl")]
    pub delivery_url: Option<String>,
}

impl Default for JellyfinMediaStream {
    fn default() -> Self {
        Self {
            // Matches a payload without `Index`: `_int(j['Index']) ?? -1`.
            index: -1,
            stream_type: JellyfinStreamType::default(),
            codec: None,
            language: None,
            title: None,
            display_title: None,
            channels: None,
            channel_layout: None,
            is_default: false,
            is_forced: false,
            is_external: false,
            is_hearing_impaired: false,
            is_text_subtitle_stream: false,
            delivery_url: None,
        }
    }
}

impl JellyfinMediaStream {
    pub fn from_json(j: &JellyfinJson) -> Self {
        let stream_type = JellyfinStreamType::parse(str_field(j, "Type").as_deref());
        Self {
            index: int_field(j, "Index").unwrap_or(-1),
            stream_type,
            codec: str_field(j, "Codec"),
            language: str_field(j, "Language"),
            title: str_field(j, "Title"),
            display_title: str_field(j, "DisplayTitle"),
            channels: int_field(j, "Channels"),
            channel_layout: str_field(j, "ChannelLayout"),
            is_default: bool_field(j, "IsDefault"),
            is_forced: bool_field(j, "IsForced"),
            is_external: bool_field(j, "IsExternal"),
            is_hearing_impaired: bool_field(j, "IsHearingImpaired"),
            is_text_subtitle_stream: bool_field(j, "IsTextSubtitleStream"),
            delivery_url: str_field(j, "DeliveryUrl"),
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }
}

impl fmt::Display for JellyfinMediaStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let index = self.index;
        let stream_type = self.stream_type.name();
        let language = self.language.as_deref().unwrap_or("null");
        let title = self.title.as_deref().unwrap_or("null");
        let codec = self.codec.as_deref().unwrap_or("null");
        let channels = self
            .channels
            .map(|channels| channels.to_string())
            .unwrap_or_default();
        write!(
            f,
            "JellyfinMediaStream({index} {stream_type} {language} \"{title}\" {codec} {channels})"
        )
    }
}

/// One playable version of an item (usually exactly one: the file).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct JellyfinMediaSource {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Name")]
    pub name: Option<String>,
    #[serde(rename = "Container")]
    pub container: Option<String>,
    #[serde(rename = "Size")]
    pub size: Option<i64>,
    #[serde(rename = "Bitrate")]
    pub bitrate: Option<i64>,
    #[serde(rename = "RunTimeTicks")]
    pub run_time_ticks: Option<i64>,
    #[serde(rename = "SupportsDirectPlay")]
    pub supports_direct_play: bool,
    #[serde(rename = "SupportsDirectStream")]
    pub supports_direct_stream: bool,
    #[serde(rename = "DefaultAudioStreamIndex")]
    pub default_audio_stream_index: Option<i64>,
    #[serde(rename = "DefaultSubtitleStreamIndex")]
    pub default_subtitle_stream_index: Option<i64>,
    #[serde(rename = "MediaStreams")]
    pub media_streams: Vec<JellyfinMediaStream>,
}

impl JellyfinMediaSource {
    pub fn from_json(j: &JellyfinJson) -> Self {
        Self {
            id: str_field(j, "Id").unwrap_or_default(),
            name: str_field(j, "Name"),
            container: str_field(j, "Container"),
            size: int_field(j, "Size"),
            bitrate: int_field(j, "Bitrate"),
            run_time_ticks: int_field(j, "RunTimeTicks"),
            supports_direct_play: bool_field(j, "SupportsDirectPlay"),
            supports_direct_stream: bool_field(j, "SupportsDirectStream"),
            default_audio_stream_index: int_field(j, "DefaultAudioStreamIndex"),
            default_subtitle_stream_index: int_field(j, "DefaultSubtitleStreamIndex"),
            media_streams: objects(field(j, "MediaStreams"))
                .into_iter()
                .map(JellyfinMediaStream::from_json)
                .collect(),
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }

    pub fn streams_of(&self, stream_type: JellyfinStreamType) -> Vec<JellyfinMediaStream> {
        self.media_streams
            .iter()
            .filter(|stream| stream.stream_type == stream_type)
            .cloned()
            .collect()
    }

    pub fn stream_at(&self, index: i64) -> Option<&JellyfinMediaStream> {
        self.media_streams
            .iter()
            .find(|stream| stream.index == index)
    }

    /// mpv track id (`aid` / `sid`, 1-based per type) of the embedded stream
    /// with Jellyfin `index`, or `None` if it is external or unknown. Assumes
    /// mpv sees the same embedded streams in the same order as Jellyfin's
    /// probe (true for direct-played mkv/mp4).
    pub fn mpv_track_id(&self, index: i64) -> Option<i64> {
        let stream = self.stream_at(index)?;
        if stream.is_external {
            return None;
        }
        let mut indices: Vec<i64> = self
            .media_streams
            .iter()
            .filter(|candidate| {
                candidate.stream_type == stream.stream_type && !candidate.is_external
            })
            .map(|candidate| candidate.index)
            .collect();
        indices.sort_unstable();
        let position = indices.iter().position(|&candidate| candidate == index)?;
        Some(position as i64 + 1)
    }

    /// Inverse of [`JellyfinMediaSource::mpv_track_id`].
    pub fn jellyfin_index_for_mpv_track(
        &self,
        stream_type: JellyfinStreamType,
        mpv_id: i64,
    ) -> Option<i64> {
        let mut same_type: Vec<&JellyfinMediaStream> = self
            .media_streams
            .iter()
            .filter(|stream| stream.stream_type == stream_type && !stream.is_external)
            .collect();
        same_type.sort_by_key(|stream| stream.index);
        if (1..=same_type.len() as i64).contains(&mpv_id) {
            Some(same_type[(mpv_id - 1) as usize].index)
        } else {
            None
        }
    }
}

// ------------------------------------------------------------- playback info

/// Result of PlaybackInfo. Report progress with `play_session_id` and the
/// chosen source's id.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct JellyfinPlaybackInfo {
    #[serde(rename = "PlaySessionId")]
    pub play_session_id: String,
    #[serde(rename = "MediaSources")]
    pub media_sources: Vec<JellyfinMediaSource>,
}

impl JellyfinPlaybackInfo {
    pub fn from_json(j: &JellyfinJson) -> Self {
        Self {
            play_session_id: str_field(j, "PlaySessionId").unwrap_or_default(),
            media_sources: objects(field(j, "MediaSources"))
                .into_iter()
                .map(JellyfinMediaSource::from_json)
                .collect(),
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }

    /// The source to direct-play: the first that supports it, else the first.
    pub fn primary_source(&self) -> Option<&JellyfinMediaSource> {
        self.media_sources
            .iter()
            .find(|source| source.supports_direct_play)
            .or_else(|| self.media_sources.first())
    }
}

// ------------------------------------------------------------- media segments

/// Kind of a [`JellyfinMediaSegment`] (Jellyfin `MediaSegmentType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum JellyfinSegmentType {
    #[default]
    Unknown,
    Commercial,
    Preview,
    Recap,
    Outro,
    Intro,
}

impl JellyfinSegmentType {
    /// Dart `JellyfinSegmentType.parse(String? v)`.
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some("Commercial") => Self::Commercial,
            Some("Preview") => Self::Preview,
            Some("Recap") => Self::Recap,
            Some("Outro") => Self::Outro,
            Some("Intro") => Self::Intro,
            _ => Self::Unknown,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::parse(Some(value))
    }

    /// Dart enum `.name`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Commercial => "commercial",
            Self::Preview => "preview",
            Self::Recap => "recap",
            Self::Outro => "outro",
            Self::Intro => "intro",
        }
    }

    pub fn api_name(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::Commercial => "Commercial",
            Self::Preview => "Preview",
            Self::Recap => "Recap",
            Self::Outro => "Outro",
            Self::Intro => "Intro",
        }
    }
}

impl fmt::Display for JellyfinSegmentType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl Serialize for JellyfinSegmentType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.api_name())
    }
}

impl<'de> Deserialize<'de> for JellyfinSegmentType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(Self::parse(value.as_str()))
    }
}

/// A marked range of an item (`GET /MediaSegments/{itemId}`, Jellyfin
/// 10.10+): intro, outro, recap, preview or commercial. Filled by segment
/// provider plugins; without one the list is empty.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct JellyfinMediaSegment {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "ItemId")]
    pub item_id: String,
    #[serde(rename = "Type")]
    pub segment_type: JellyfinSegmentType,
    #[serde(rename = "StartTicks")]
    pub start_ticks: i64,
    #[serde(rename = "EndTicks")]
    pub end_ticks: i64,
}

impl JellyfinMediaSegment {
    pub fn from_json(j: &JellyfinJson) -> Self {
        let segment_type = JellyfinSegmentType::parse(str_field(j, "Type").as_deref());
        Self {
            id: str_field(j, "Id").unwrap_or_default(),
            item_id: str_field(j, "ItemId").unwrap_or_default(),
            segment_type,
            start_ticks: int_field(j, "StartTicks").unwrap_or(0),
            end_ticks: int_field(j, "EndTicks").unwrap_or(0),
        }
    }

    pub fn from_value(value: &Value) -> Self {
        value.as_object().map(Self::from_json).unwrap_or_default()
    }

    pub fn start(&self) -> Duration {
        ticks_to_duration(self.start_ticks)
    }

    pub fn end(&self) -> Duration {
        ticks_to_duration(self.end_ticks)
    }
}

impl fmt::Display for JellyfinMediaSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let segment_type = self.segment_type.name();
        let start = dart_duration_string(self.start());
        let end = dart_duration_string(self.end());
        write!(f, "JellyfinMediaSegment({segment_type} {start}-{end})")
    }
}

/// Formats a duration like Dart's `Duration.toString`:
/// `0:00:30.000000` (or `1:02:03:04.005006` when a day is present).
fn dart_duration_string(duration: Duration) -> String {
    let total_micros = duration.as_micros();
    let days = total_micros / 86_400_000_000;
    let remainder = total_micros % 86_400_000_000;
    let hours = remainder / 3_600_000_000;
    let remainder = remainder % 3_600_000_000;
    let minutes = remainder / 60_000_000;
    let remainder = remainder % 60_000_000;
    let seconds = remainder / 1_000_000;
    let micros = remainder % 1_000_000;
    if days > 0 {
        format!("{days}:{hours:02}:{minutes:02}:{seconds:02}.{micros:06}")
    } else {
        format!("{hours}:{minutes:02}:{seconds:02}.{micros:06}")
    }
}

tolerant_deserialize!(
    JellyfinServerInfo,
    JellyfinUser,
    JellyfinAuthResult,
    QuickConnectSession,
    JellyfinUserData,
    JellyfinImageRef,
    JellyfinItem,
    JellyfinItemPage,
    JellyfinMediaStream,
    JellyfinMediaSource,
    JellyfinPlaybackInfo,
    JellyfinMediaSegment,
);

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn obj(value: Value) -> JellyfinJson {
        value.as_object().expect("object").clone()
    }

    fn parse<T: serde::de::DeserializeOwned>(value: Value) -> T {
        serde_json::from_value(value).expect("deserialize")
    }

    #[test]
    fn ticks_conversion() {
        assert_eq!(
            JELLYFIN_TICKS_PER_SECOND,
            duration_to_ticks(Duration::from_secs(1))
        );
        assert_eq!(duration_to_ticks(Duration::from_secs(1)), 10_000_000);
        assert_eq!(duration_to_ticks(Duration::from_micros(5)), 50);
        assert_eq!(duration_to_ticks(Duration::ZERO), 0);
        assert_eq!(
            ticks_to_duration(14_201_120_000),
            Duration::from_secs(1420) + Duration::from_micros(112_000)
        );
        assert_eq!(
            ticks_to_duration(14_201_120_000),
            Duration::from_millis(1_420_112)
        );
        assert_eq!(ticks_to_duration(0), Duration::ZERO);
        assert_eq!(ticks_to_duration(9), Duration::ZERO);
        assert_eq!(ticks_to_duration(-10), Duration::ZERO);
    }

    #[test]
    fn server_info_parses_pascal_case_and_tolerates_junk() {
        let j = obj(json!({
            "LocalAddress": "https://example.invalid",
            "ServerName": "Example Server",
            "Version": "10.11.11",
            "ProductName": "Jellyfin Server",
            "Id": "122fce17c5b9413088af4be266bad6f4",
            "StartupWizardCompleted": true
        }));
        let info = JellyfinServerInfo::from_json(&j);
        assert_eq!(info.id, "122fce17c5b9413088af4be266bad6f4");
        assert_eq!(info.name, "Example Server");
        assert_eq!(info.version, "10.11.11");

        let via_serde: JellyfinServerInfo = parse(json!({
            "Id": "122fce17c5b9413088af4be266bad6f4",
            "ServerName": "Example Server",
            "Version": "10.11.11"
        }));
        assert_eq!(via_serde, info);

        let empty = JellyfinServerInfo::from_json(&obj(json!({})));
        assert_eq!(empty, JellyfinServerInfo::default());
        let junk = JellyfinServerInfo::from_json(&obj(json!({
            "Id": 7,
            "ServerName": "",
            "Version": null
        })));
        assert_eq!(junk, JellyfinServerInfo::default());

        let camel = JellyfinServerInfo::from_json(&obj(json!({
            "id": "s",
            "serverName": "Camel",
            "version": "1"
        })));
        assert_eq!(camel.id, "s");
        assert_eq!(camel.name, "Camel");
        assert_eq!(camel.version, "1");

        let serialized = serde_json::to_value(&info).unwrap();
        assert_eq!(serialized["Id"], "122fce17c5b9413088af4be266bad6f4");
        assert_eq!(serialized["ServerName"], "Example Server");
        assert_eq!(serialized["Version"], "10.11.11");
    }

    #[test]
    fn user_and_auth_result_parse_policy_and_server_fallbacks() {
        let j = obj(json!({
            "User": {
                "Name": "testuser",
                "ServerId": "122fce17c5b9413088af4be266bad6f4",
                "Id": "f00703a1d1ac44fe8a8a0ddf2ca05757",
                "PrimaryImageTag": "tag-1",
                "HasPassword": true,
                "Policy": {"IsAdministrator": true}
            },
            "SessionInfo": {"Id": "session"},
            "AccessToken": "TEST_ACCESS_TOKEN",
            "ServerId": "122fce17c5b9413088af4be266bad6f4"
        }));
        let auth = JellyfinAuthResult::from_json(&j);
        assert_eq!(auth.access_token, "TEST_ACCESS_TOKEN");
        assert_eq!(auth.server_id, "122fce17c5b9413088af4be266bad6f4");
        assert_eq!(auth.user.id, "f00703a1d1ac44fe8a8a0ddf2ca05757");
        assert_eq!(auth.user.name, "testuser");
        assert_eq!(
            auth.user.server_id.as_deref(),
            Some("122fce17c5b9413088af4be266bad6f4")
        );
        assert_eq!(auth.user.primary_image_tag.as_deref(), Some("tag-1"));
        assert!(auth.user.is_administrator);

        let fallback = JellyfinAuthResult::from_json(&obj(json!({
            "AccessToken": "t",
            "User": {"Id": "u", "Name": "n", "ServerId": "from-user"}
        })));
        assert_eq!(fallback.server_id, "from-user");

        let missing_everything = JellyfinAuthResult::from_json(&obj(json!({})));
        assert_eq!(missing_everything, JellyfinAuthResult::default());
        assert_eq!(missing_everything.server_id, "");
        assert_eq!(missing_everything.user.id, "");

        let not_admin = JellyfinUser::from_json(&obj(json!({
            "Id": "u",
            "Name": "n",
            "Policy": {"IsAdministrator": "yes"}
        })));
        assert!(!not_admin.is_administrator);
        let bad_policy = JellyfinUser::from_json(&obj(json!({
            "Id": "u",
            "Name": "n",
            "Policy": "not-a-map"
        })));
        assert!(!bad_policy.is_administrator);
        assert_eq!(
            JellyfinUser::from_json(&obj(json!({"Id": 4, "Name": ""}))),
            JellyfinUser::default()
        );

        let serialized = serde_json::to_value(&auth.user).unwrap();
        assert_eq!(serialized["Id"], "f00703a1d1ac44fe8a8a0ddf2ca05757");
        assert_eq!(serialized["Policy"]["IsAdministrator"], true);
        assert!(serialized.get("IsAdministrator").is_none());
        let round_trip: JellyfinUser = parse(serialized);
        assert_eq!(round_trip, auth.user);
    }

    #[test]
    fn quick_connect_parses() {
        let j = obj(json!({
            "Authenticated": false,
            "Secret": "0123456789abcdef",
            "Code": "437392",
            "DeviceId": "wt-test-device"
        }));
        let session = QuickConnectSession::from_json(&j);
        assert_eq!(session.code, "437392");
        assert_eq!(session.secret, "0123456789abcdef");
        assert!(!session.authenticated);

        let approved = QuickConnectSession::from_json(&obj(json!({
            "Authenticated": true,
            "Code": 437392
        })));
        assert!(approved.authenticated);
        assert_eq!(approved.code, "");
        assert_eq!(approved.secret, "");

        assert_eq!(
            QuickConnectSession::from_json(&obj(json!({}))),
            QuickConnectSession::default()
        );
    }

    #[test]
    fn user_data_parses_resume_point_and_tolerates_junk() {
        let j = obj(json!({
            "PlayedPercentage": 85.06994129775894,
            "PlaybackPositionTicks": 12_080_340_000_i64,
            "PlayCount": 2,
            "IsFavorite": false,
            "LastPlayedDate": "2026-10-06T12:10:32.978Z",
            "Played": true
        }));
        let data = JellyfinUserData::from_json(&j);
        assert!(data.played);
        assert_eq!(data.playback_position_ticks, 12_080_340_000);
        assert_eq!(data.play_count, 2);
        assert!(!data.is_favorite);
        assert_eq!(data.unplayed_item_count, None);
        assert!((data.played_percentage.unwrap() - 85.06994129775894).abs() < 1e-12);
        let expected = DateTime::parse_from_rfc3339("2026-10-06T12:10:32.978Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(data.last_played_date, Some(expected));
        assert_eq!(
            data.position(),
            Duration::from_secs(1208) + Duration::from_millis(34)
        );
        assert!(data.is_resumable());

        let defaults = JellyfinUserData::from_json(&obj(json!({})));
        assert_eq!(defaults, JellyfinUserData::default());
        assert_eq!(defaults.playback_position_ticks, 0);
        assert_eq!(defaults.position(), Duration::ZERO);
        assert!(!defaults.is_resumable());

        let junk = JellyfinUserData::from_json(&obj(json!({
            "Played": 1,
            "PlaybackPositionTicks": "5",
            "PlayCount": 2.9,
            "IsFavorite": "true",
            "UnplayedItemCount": 3.9,
            "PlayedPercentage": "x",
            "LastPlayedDate": 12
        })));
        assert!(!junk.played);
        assert_eq!(junk.playback_position_ticks, 0);
        assert_eq!(junk.play_count, 2);
        assert!(!junk.is_favorite);
        assert_eq!(junk.unplayed_item_count, Some(3));
        assert_eq!(junk.played_percentage, None);
        assert_eq!(junk.last_played_date, None);

        let fraction = JellyfinUserData::from_json(&obj(json!({
            "LastPlayedDate": "2010-01-01T00:00:00.0000000Z"
        })));
        assert_eq!(
            fraction.last_played_date,
            Some(Utc.with_ymd_and_hms(2010, 1, 1, 0, 0, 0).unwrap())
        );
        let invalid_date = JellyfinUserData::from_json(&obj(json!({
            "LastPlayedDate": "not a date"
        })));
        assert_eq!(invalid_date.last_played_date, None);
    }

    #[test]
    fn image_types_and_refs() {
        assert_eq!(JellyfinImageType::Primary.api_name(), "Primary");
        assert_eq!(JellyfinImageType::Backdrop.api_name(), "Backdrop");
        assert_eq!(JellyfinImageType::Thumb.api_name(), "Thumb");
        assert_eq!(JellyfinImageType::Logo.api_name(), "Logo");
        assert_eq!(JellyfinImageType::Banner.api_name(), "Banner");
        assert_eq!(JellyfinImageType::Primary.name(), "primary");
        assert_eq!(
            JellyfinImageType::from_api_name("logo"),
            Some(JellyfinImageType::Logo)
        );
        assert_eq!(JellyfinImageType::from_api_name("nope"), None);
        assert_eq!(
            serde_json::to_value(JellyfinImageType::Backdrop).unwrap(),
            json!("Backdrop")
        );
        assert_eq!(
            parse::<JellyfinImageType>(json!("Thumb")),
            JellyfinImageType::Thumb
        );
        assert!(serde_json::from_value::<JellyfinImageType>(json!("Nope")).is_err());

        let r = JellyfinImageRef::new("abc", JellyfinImageType::Backdrop, "tag1");
        assert_eq!(r.item_id, "abc");
        assert_eq!(r.image_type, JellyfinImageType::Backdrop);
        assert_eq!(r.tag, "tag1");
        assert_eq!(r.index, 0);
        let bd = r.clone().with_index(1);
        assert_eq!(bd.index, 1);
        assert_ne!(bd, r);
        assert_eq!(
            r,
            JellyfinImageRef::new("abc", JellyfinImageType::Backdrop, "tag1")
        );

        let mut set = std::collections::HashSet::new();
        set.insert(r.clone());
        assert!(set.contains(&JellyfinImageRef::new(
            "abc",
            JellyfinImageType::Backdrop,
            "tag1"
        )));
        assert!(!set.contains(&bd));

        let serialized = serde_json::to_value(&bd).unwrap();
        assert_eq!(serialized["itemId"], "abc");
        assert_eq!(serialized["type"], "Backdrop");
        assert_eq!(serialized["tag"], "tag1");
        assert_eq!(serialized["index"], 1);
        let back: JellyfinImageRef = parse(serialized);
        assert_eq!(back, bd);

        let pascal = JellyfinImageRef::from_json(&obj(json!({
            "ItemId": "abc",
            "Type": "Backdrop",
            "Tag": "tag1",
            "Index": 1
        })));
        assert_eq!(pascal, bd);
    }

    #[test]
    fn parse_enums_match_dart_tables() {
        let kinds = [
            ("Movie", JellyfinItemKind::Movie),
            ("Series", JellyfinItemKind::Series),
            ("Season", JellyfinItemKind::Season),
            ("Episode", JellyfinItemKind::Episode),
            ("Folder", JellyfinItemKind::Folder),
            ("CollectionFolder", JellyfinItemKind::CollectionFolder),
            ("UserView", JellyfinItemKind::CollectionFolder),
            ("BoxSet", JellyfinItemKind::BoxSet),
            ("Video", JellyfinItemKind::Video),
            ("MusicVideo", JellyfinItemKind::Video),
            ("movie", JellyfinItemKind::Other),
            ("", JellyfinItemKind::Other),
        ];
        for (raw, kind) in kinds {
            assert_eq!(JellyfinItemKind::parse(Some(raw)), kind, "{raw}");
            assert_eq!(JellyfinItemKind::parse_str(raw), kind, "{raw}");
        }
        assert_eq!(JellyfinItemKind::parse(None), JellyfinItemKind::Other);
        assert_eq!(
            JellyfinItemKind::CollectionFolder.name(),
            "collectionFolder"
        );
        assert_eq!(JellyfinItemKind::BoxSet.name(), "boxSet");
        assert_eq!(
            serde_json::to_value(JellyfinItemKind::Episode).unwrap(),
            json!("Episode")
        );
        assert_eq!(
            parse::<JellyfinItemKind>(json!("UserView")),
            JellyfinItemKind::CollectionFolder
        );

        let stream_types = [
            ("Video", JellyfinStreamType::Video),
            ("Audio", JellyfinStreamType::Audio),
            ("Subtitle", JellyfinStreamType::Subtitle),
            ("music", JellyfinStreamType::Other),
            ("", JellyfinStreamType::Other),
        ];
        for (raw, stream_type) in stream_types {
            assert_eq!(JellyfinStreamType::parse(Some(raw)), stream_type, "{raw}");
            assert_eq!(JellyfinStreamType::parse_str(raw), stream_type, "{raw}");
        }
        assert_eq!(JellyfinStreamType::parse(None), JellyfinStreamType::Other);
        assert_eq!(JellyfinStreamType::Audio.name(), "audio");
        assert_eq!(
            serde_json::to_value(JellyfinStreamType::Subtitle).unwrap(),
            json!("Subtitle")
        );

        let segment_types = [
            ("Commercial", JellyfinSegmentType::Commercial),
            ("Preview", JellyfinSegmentType::Preview),
            ("Recap", JellyfinSegmentType::Recap),
            ("Outro", JellyfinSegmentType::Outro),
            ("Intro", JellyfinSegmentType::Intro),
            ("Something", JellyfinSegmentType::Unknown),
            ("", JellyfinSegmentType::Unknown),
        ];
        for (raw, segment_type) in segment_types {
            assert_eq!(JellyfinSegmentType::parse(Some(raw)), segment_type, "{raw}");
            assert_eq!(JellyfinSegmentType::parse_str(raw), segment_type, "{raw}");
        }
        assert_eq!(
            JellyfinSegmentType::parse(None),
            JellyfinSegmentType::Unknown
        );
        assert_eq!(JellyfinSegmentType::Intro.name(), "intro");
        assert_eq!(
            serde_json::to_value(JellyfinSegmentType::Recap).unwrap(),
            json!("Recap")
        );
    }

    #[test]
    fn item_parses_full_payload() {
        let j: JellyfinJson = serde_json::from_str(
            r#"{
                "Id": "ep1",
                "Name": "Roar of Revolution",
                "Type": "Episode",
                "ServerId": "srv",
                "IsFolder": false,
                "CollectionType": "tvshows",
                "Overview": "An overview",
                "ProductionYear": 2022,
                "PremiereDate": "2022-08-12T23:00:00.0000000Z",
                "DateCreated": "2026-10-04T20:21:17.1948519Z",
                "CommunityRating": 7.375,
                "OfficialRating": "TV-14",
                "RunTimeTicks": 14201120000,
                "Container": "mkv",
                "MediaType": "Video",
                "SeriesId": "series1",
                "SeriesName": "Black Summoner",
                "SeasonId": "season1",
                "SeasonName": "Season 1",
                "IndexNumber": 6,
                "ParentIndexNumber": 1,
                "ChildCount": 2,
                "RecursiveItemCount": 3,
                "UserData": {
                    "Played": true,
                    "PlaybackPositionTicks": 12080340000,
                    "PlayCount": 2,
                    "IsFavorite": true,
                    "UnplayedItemCount": 12,
                    "PlayedPercentage": 85.5,
                    "LastPlayedDate": "2026-10-06T12:10:32.978Z"
                },
                "PrimaryImageAspectRatio": 1.7777777777777777,
                "ImageTags": {"Primary": "p1", "Logo": "l1"},
                "BackdropImageTags": ["b1", "b2"],
                "SeriesPrimaryImageTag": "sp1",
                "ParentBackdropItemId": "series1",
                "ParentBackdropImageTags": ["pb1"],
                "ParentThumbItemId": "series1",
                "ParentThumbImageTag": "pt1",
                "ParentLogoItemId": "series1",
                "ParentLogoImageTag": "pl1",
                "ProviderIds": {"AniList": "12345", "Imdb": "tt21743224", "Empty": "", "Bad": 4},
                "MediaSources": [{
                    "Id": "src1",
                    "Name": "Source",
                    "Container": "mkv",
                    "Size": 1525319390,
                    "Bitrate": 9040670,
                    "RunTimeTicks": 14201120000,
                    "SupportsDirectPlay": true,
                    "SupportsDirectStream": true,
                    "DefaultAudioStreamIndex": 1,
                    "DefaultSubtitleStreamIndex": 3,
                    "MediaStreams": [
                        {"Index": 0, "Type": "Video", "Codec": "h264"},
                        {"Index": 1, "Type": "Audio", "Language": "jpn", "Codec": "eac3", "Channels": 2, "IsDefault": true}
                    ]
                }],
                "MediaStreams": [
                    {"Index": 3, "Type": "Subtitle", "Language": "eng", "Title": "English (Full Subtitle)", "Codec": "ass", "IsTextSubtitleStream": true},
                    {"Index": 4, "Type": "Subtitle", "Language": "eng", "IsExternal": true, "DeliveryUrl": "/subs/4"}
                ]
            }"#,
        )
        .expect("item json");
        let item = JellyfinItem::from_json(&j);
        assert_eq!(item.id, "ep1");
        assert_eq!(item.name, "Roar of Revolution");
        assert_eq!(item.item_type, "Episode");
        assert_eq!(item.server_id.as_deref(), Some("srv"));
        assert!(!item.is_folder);
        assert_eq!(item.collection_type.as_deref(), Some("tvshows"));
        assert_eq!(item.overview.as_deref(), Some("An overview"));
        assert_eq!(item.production_year, Some(2022));
        assert_eq!(
            item.premiere_date,
            Some(Utc.with_ymd_and_hms(2022, 8, 12, 23, 0, 0).unwrap())
        );
        assert_eq!(
            item.date_created,
            Some(
                DateTime::parse_from_rfc3339("2026-10-04T20:21:17.1948519Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        assert_eq!(item.community_rating, Some(7.375));
        assert_eq!(item.official_rating.as_deref(), Some("TV-14"));
        assert_eq!(item.run_time_ticks, Some(14_201_120_000));
        assert_eq!(item.container.as_deref(), Some("mkv"));
        assert_eq!(item.media_type.as_deref(), Some("Video"));
        assert_eq!(item.series_id.as_deref(), Some("series1"));
        assert_eq!(item.series_name.as_deref(), Some("Black Summoner"));
        assert_eq!(item.season_id.as_deref(), Some("season1"));
        assert_eq!(item.season_name.as_deref(), Some("Season 1"));
        assert_eq!(item.index_number, Some(6));
        assert_eq!(item.parent_index_number, Some(1));
        assert_eq!(item.child_count, Some(2));
        assert_eq!(item.recursive_item_count, Some(3));
        assert!(item.user_data.played);
        assert!(item.user_data.is_favorite);
        assert_eq!(item.user_data.unplayed_item_count, Some(12));
        assert!((item.primary_image_aspect_ratio.unwrap() - 1.7777777777777777).abs() < 1e-12);
        assert_eq!(
            item.image_tags.get("Primary").map(String::as_str),
            Some("p1")
        );
        assert_eq!(item.image_tags.get("Logo").map(String::as_str), Some("l1"));
        assert_eq!(item.backdrop_image_tags, vec!["b1", "b2"]);
        assert_eq!(item.series_primary_image_tag.as_deref(), Some("sp1"));
        assert_eq!(item.parent_backdrop_item_id.as_deref(), Some("series1"));
        assert_eq!(item.parent_backdrop_image_tags, vec!["pb1"]);
        assert_eq!(item.parent_thumb_item_id.as_deref(), Some("series1"));
        assert_eq!(item.parent_thumb_image_tag.as_deref(), Some("pt1"));
        assert_eq!(item.parent_logo_item_id.as_deref(), Some("series1"));
        assert_eq!(item.parent_logo_image_tag.as_deref(), Some("pl1"));
        assert_eq!(item.provider_ids.len(), 2);
        assert_eq!(
            item.provider_ids.get("AniList").map(String::as_str),
            Some("12345")
        );
        assert_eq!(
            item.provider_ids.get("Imdb").map(String::as_str),
            Some("tt21743224")
        );
        assert_eq!(item.media_sources.len(), 1);
        let source = &item.media_sources[0];
        assert_eq!(source.id, "src1");
        assert_eq!(source.name.as_deref(), Some("Source"));
        assert_eq!(source.container.as_deref(), Some("mkv"));
        assert_eq!(source.size, Some(1_525_319_390));
        assert_eq!(source.bitrate, Some(9_040_670));
        assert_eq!(source.run_time_ticks, Some(14_201_120_000));
        assert!(source.supports_direct_play);
        assert!(source.supports_direct_stream);
        assert_eq!(source.default_audio_stream_index, Some(1));
        assert_eq!(source.default_subtitle_stream_index, Some(3));
        assert_eq!(source.media_streams.len(), 2);
        assert_eq!(item.media_streams.len(), 2);
        assert_eq!(
            item.media_streams[0].stream_type,
            JellyfinStreamType::Subtitle
        );
        assert!(item.media_streams[0].is_text_subtitle_stream);
        assert!(item.media_streams[1].is_external);
        assert_eq!(
            item.media_streams[1].delivery_url.as_deref(),
            Some("/subs/4")
        );

        assert_eq!(item.kind(), JellyfinItemKind::Episode);
        assert_eq!(item.provider_id("anilist"), Some(12345));
        assert_eq!(item.provider_id("ANILIST"), Some(12345));
        assert_eq!(item.provider_id("imdb"), None);
        assert_eq!(item.provider_id("Tvdb"), None);
        assert_eq!(
            item.run_time(),
            Some(Duration::from_secs(1420) + Duration::from_micros(112_000))
        );
        assert_eq!(item.episode_label().as_deref(), Some("S1E6"));
    }

    #[test]
    fn item_defaults_and_tolerates_bad_types() {
        let defaults = JellyfinItem::from_json(&obj(json!({})));
        assert_eq!(defaults, JellyfinItem::default());
        assert_eq!(defaults.kind(), JellyfinItemKind::Other);
        assert!(defaults.own_image(JellyfinImageType::Primary).is_none());
        assert!(defaults.image(JellyfinImageType::Primary).is_none());
        assert!(defaults.run_time().is_none());
        assert!(defaults.episode_label().is_none());
        assert!(defaults.provider_id("AniList").is_none());

        let junk = JellyfinItem::from_json(&obj(json!({
            "Id": 123,
            "Name": "",
            "Type": "Episode",
            "UserData": "not-a-map",
            "ImageTags": ["not", "a", "map"],
            "BackdropImageTags": "not-a-list",
            "ProviderIds": [1, 2],
            "MediaSources": {"not": "a-list"},
            "MediaStreams": [
                {"Index": "bad", "Type": 5},
                "skip-me",
                null
            ],
            "IndexNumber": "7",
            "ProductionYear": 2022.9
        })));
        assert_eq!(junk.id, "");
        assert_eq!(junk.name, "");
        assert_eq!(junk.item_type, "Episode");
        assert_eq!(junk.kind(), JellyfinItemKind::Episode);
        assert_eq!(junk.user_data, JellyfinUserData::default());
        assert!(junk.image_tags.is_empty());
        assert!(junk.backdrop_image_tags.is_empty());
        assert!(junk.provider_ids.is_empty());
        assert!(junk.media_sources.is_empty());
        assert_eq!(junk.media_streams.len(), 1);
        assert_eq!(junk.media_streams[0].index, -1);
        assert_eq!(junk.media_streams[0].stream_type, JellyfinStreamType::Other);
        assert_eq!(junk.index_number, None);
        assert_eq!(junk.production_year, Some(2022));

        let camel = JellyfinItem::from_json(&obj(json!({
            "id": "i",
            "name": "N",
            "type": "Movie",
            "isFolder": true,
            "productionYear": 2010,
            "premiereDate": "2010-01-01T00:00:00.0000000Z",
            "runTimeTicks": 10_000_000,
            "userData": {"played": true},
            "imageTags": {"Primary": "t"},
            "providerIds": {"AniList": "5"},
            "mediaSources": [{"id": "s", "supportsDirectPlay": true}]
        })));
        assert_eq!(camel.id, "i");
        assert_eq!(camel.name, "N");
        assert_eq!(camel.kind(), JellyfinItemKind::Movie);
        assert!(camel.is_folder);
        assert_eq!(camel.production_year, Some(2010));
        assert_eq!(
            camel.premiere_date,
            Some(Utc.with_ymd_and_hms(2010, 1, 1, 0, 0, 0).unwrap())
        );
        assert_eq!(camel.run_time_ticks, Some(10_000_000));
        assert!(camel.user_data.played);
        assert_eq!(
            camel.image_tags.get("Primary").map(String::as_str),
            Some("t")
        );
        assert_eq!(camel.provider_id("anilist"), Some(5));
        assert_eq!(camel.media_sources.len(), 1);
        assert_eq!(camel.media_sources[0].id, "s");
        assert!(camel.media_sources[0].supports_direct_play);

        let stringified_tags = JellyfinItem::from_json(&obj(json!({
            "ImageTags": {"Primary": 7, "Thumb": null}
        })));
        assert_eq!(
            stringified_tags
                .image_tags
                .get("Primary")
                .map(String::as_str),
            Some("7")
        );
        assert_eq!(
            stringified_tags.image_tags.get("Thumb").map(String::as_str),
            Some("null")
        );
    }

    #[test]
    fn item_provider_id_and_episode_label_helpers() {
        let item = JellyfinItem::from_json(&obj(json!({
            "Id": "e",
            "Type": "Episode",
            "ParentIndexNumber": 2,
            "IndexNumber": 12,
            "ProviderIds": {"AniList": " 42 ", "Other": "abc"}
        })));
        assert_eq!(item.provider_id("anilist"), Some(42));
        assert_eq!(item.provider_id("ANILIST"), Some(42));
        assert_eq!(item.provider_id("Other"), None);
        assert_eq!(item.provider_id("Missing"), None);
        assert_eq!(item.episode_label().as_deref(), Some("S2E12"));

        let only_episode = JellyfinItem::from_json(&obj(json!({"IndexNumber": 3})));
        assert_eq!(only_episode.episode_label(), None);
        let season_only = JellyfinItem::from_json(&obj(json!({"ParentIndexNumber": 3})));
        assert_eq!(season_only.episode_label(), None);
    }

    #[test]
    fn item_image_selection_and_parent_fallbacks() {
        let ep = JellyfinItem::from_json(&obj(json!({
            "Id": "ep",
            "Type": "Episode",
            "ImageTags": {"Primary": "own-p", "Thumb": "own-t"},
            "BackdropImageTags": ["bd0", "bd1"],
            "SeriesId": "series",
            "SeriesPrimaryImageTag": "series-p",
            "ParentBackdropItemId": "parent",
            "ParentBackdropImageTags": ["pb0", "pb1"],
            "ParentThumbItemId": "parent-t",
            "ParentThumbImageTag": "pt",
            "ParentLogoItemId": "parent-l",
            "ParentLogoImageTag": "pl"
        })));
        let own_primary = ep.own_image(JellyfinImageType::Primary).unwrap();
        assert_eq!(own_primary.item_id, "ep");
        assert_eq!(own_primary.tag, "own-p");
        assert_eq!(own_primary.index, 0);
        assert_eq!(
            ep.own_image_at(JellyfinImageType::Primary, 5)
                .unwrap()
                .index,
            0
        );

        let own_backdrop = ep.own_image(JellyfinImageType::Backdrop).unwrap();
        assert_eq!(own_backdrop.item_id, "ep");
        assert_eq!(own_backdrop.tag, "bd0");
        assert_eq!(own_backdrop.index, 0);
        let second = ep.own_image_at(JellyfinImageType::Backdrop, 1).unwrap();
        assert_eq!(second.tag, "bd1");
        assert_eq!(second.index, 1);
        assert!(ep.own_image_at(JellyfinImageType::Backdrop, 2).is_none());
        assert!(ep.own_image_at(JellyfinImageType::Backdrop, -1).is_none());

        assert_eq!(ep.own_image(JellyfinImageType::Thumb).unwrap().tag, "own-t");
        let image_backdrop = ep.image(JellyfinImageType::Backdrop).unwrap();
        assert_eq!(image_backdrop.item_id, "ep");
        assert_eq!(image_backdrop.tag, "bd0");
        let image_logo = ep.image(JellyfinImageType::Logo).unwrap();
        assert_eq!(image_logo.item_id, "parent-l");
        assert_eq!(image_logo.tag, "pl");
        assert_eq!(image_logo.image_type, JellyfinImageType::Logo);
        let image_thumb = ep.image(JellyfinImageType::Thumb).unwrap();
        assert_eq!(image_thumb.item_id, "ep");
        assert_eq!(image_thumb.tag, "own-t");
        assert!(ep.image(JellyfinImageType::Banner).is_none());
        assert!(ep.own_image(JellyfinImageType::Banner).is_none());

        let no_own = JellyfinItem::from_json(&obj(json!({
            "Id": "ep2",
            "Type": "Episode",
            "SeriesId": "series",
            "SeriesPrimaryImageTag": "series-p",
            "ParentBackdropItemId": "parent",
            "ParentBackdropImageTags": ["pb0", "pb1"],
            "ParentThumbItemId": "parent-t",
            "ParentThumbImageTag": "pt",
            "ParentLogoItemId": "parent-l",
            "ParentLogoImageTag": "pl"
        })));
        let primary = no_own.image(JellyfinImageType::Primary).unwrap();
        assert_eq!(primary.item_id, "series");
        assert_eq!(primary.tag, "series-p");
        assert_eq!(primary.image_type, JellyfinImageType::Primary);
        let backdrop = no_own.image(JellyfinImageType::Backdrop).unwrap();
        assert_eq!(backdrop.item_id, "parent");
        assert_eq!(backdrop.tag, "pb0");
        let thumb = no_own.image(JellyfinImageType::Thumb).unwrap();
        assert_eq!(thumb.item_id, "parent-t");
        assert_eq!(thumb.tag, "pt");
        let logo = no_own.image(JellyfinImageType::Logo).unwrap();
        assert_eq!(logo.item_id, "parent-l");
        assert_eq!(logo.tag, "pl");

        let no_series_tag = JellyfinItem::from_json(&obj(json!({
            "Id": "ep3",
            "SeriesId": "series"
        })));
        assert!(no_series_tag.image(JellyfinImageType::Primary).is_none());
        let no_parent_backdrops = JellyfinItem::from_json(&obj(json!({
            "Id": "ep4",
            "ParentBackdropItemId": "parent"
        })));
        assert!(
            no_parent_backdrops
                .image(JellyfinImageType::Backdrop)
                .is_none()
        );
        let badge = JellyfinItem::from_json(&obj(json!({
            "Id": "item",
            "ImageTags": {"Banner": "banner-tag"}
        })));
        assert_eq!(
            badge.image(JellyfinImageType::Banner).unwrap().tag,
            "banner-tag"
        );
    }

    #[test]
    fn item_page_parses_paging_and_tolerates_junk() {
        let page = JellyfinItemPage::from_json(&obj(json!({
            "Items": [
                {"Id": "a", "Name": "A", "Type": "Movie"},
                {"bad": true},
                "skip-me"
            ],
            "TotalRecordCount": 218,
            "StartIndex": 0
        })));
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].id, "a");
        assert_eq!(page.items[1].id, "");
        assert_eq!(page.total_record_count, 218);
        assert_eq!(page.start_index, 0);
        assert!(page.has_more());

        let defaulted_total = JellyfinItemPage::from_json(&obj(json!({
            "Items": [{"Id": "a"}, {"Id": "b"}]
        })));
        assert_eq!(defaulted_total.total_record_count, 2);
        assert_eq!(defaulted_total.start_index, 0);
        assert!(!defaulted_total.has_more());

        let at_end = JellyfinItemPage::from_json(&obj(json!({
            "Items": [],
            "TotalRecordCount": 5,
            "StartIndex": 5
        })));
        assert!(!at_end.has_more());

        let empty = JellyfinItemPage::from_json(&obj(json!({})));
        assert!(empty.items.is_empty());
        assert_eq!(empty.total_record_count, 0);
        assert_eq!(empty.start_index, 0);
        assert!(!empty.has_more());

        let bad_items = JellyfinItemPage::from_json(&obj(json!({
            "Items": "nope",
            "TotalRecordCount": "12",
            "StartIndex": 2.9
        })));
        assert!(bad_items.items.is_empty());
        assert_eq!(bad_items.total_record_count, 0);
        assert_eq!(bad_items.start_index, 2);
        assert!(!bad_items.has_more());
    }

    #[test]
    fn media_stream_parse_and_display() {
        let stream = JellyfinMediaStream::from_json(&obj(json!({
            "Index": 3,
            "Type": "Subtitle",
            "Codec": "ass",
            "Language": "eng",
            "Title": "English (Full Subtitle)",
            "DisplayTitle": "English (Full Subtitle) - Default - ASS",
            "Channels": 2,
            "ChannelLayout": "stereo",
            "IsDefault": true,
            "IsForced": false,
            "IsExternal": false,
            "IsHearingImpaired": false,
            "IsTextSubtitleStream": true,
            "DeliveryUrl": "/subs/3"
        })));
        assert_eq!(stream.index, 3);
        assert_eq!(stream.stream_type, JellyfinStreamType::Subtitle);
        assert_eq!(stream.codec.as_deref(), Some("ass"));
        assert_eq!(stream.language.as_deref(), Some("eng"));
        assert_eq!(stream.title.as_deref(), Some("English (Full Subtitle)"));
        assert_eq!(
            stream.display_title.as_deref(),
            Some("English (Full Subtitle) - Default - ASS")
        );
        assert_eq!(stream.channels, Some(2));
        assert_eq!(stream.channel_layout.as_deref(), Some("stereo"));
        assert!(stream.is_default);
        assert!(!stream.is_forced);
        assert!(!stream.is_external);
        assert!(!stream.is_hearing_impaired);
        assert!(stream.is_text_subtitle_stream);
        assert_eq!(stream.delivery_url.as_deref(), Some("/subs/3"));
        assert_eq!(
            stream.to_string(),
            "JellyfinMediaStream(3 subtitle eng \"English (Full Subtitle)\" ass 2)"
        );

        let sparse = JellyfinMediaStream::from_json(&obj(json!({"Type": "Video"})));
        assert_eq!(sparse.index, -1);
        assert_eq!(sparse.stream_type, JellyfinStreamType::Video);
        assert_eq!(
            sparse.to_string(),
            "JellyfinMediaStream(-1 video null \"null\" null )"
        );

        let junk = JellyfinMediaStream::from_json(&obj(json!({
            "Index": 1.9,
            "Type": "Music",
            "IsDefault": "true",
            "IsExternal": 1
        })));
        assert_eq!(junk.index, 1);
        assert_eq!(junk.stream_type, JellyfinStreamType::Other);
        assert!(!junk.is_default);
        assert!(!junk.is_external);
        assert_eq!(
            JellyfinMediaStream::from_json(&obj(json!({}))),
            JellyfinMediaStream::default()
        );

        let serialized = serde_json::to_value(&stream).unwrap();
        assert_eq!(serialized["Index"], 3);
        assert_eq!(serialized["Type"], "Subtitle");
        assert_eq!(serialized["IsTextSubtitleStream"], true);
        let back: JellyfinMediaStream = parse(serialized);
        assert_eq!(back, stream);
    }

    #[test]
    fn media_source_stream_helpers_and_mpv_mapping() {
        let src = JellyfinMediaSource::from_json(&obj(json!({
            "Id": "src",
            "Name": "Source",
            "Container": "mkv",
            "Size": 1_525_319_390_i64,
            "Bitrate": 9_040_670,
            "RunTimeTicks": 14_201_120_000_i64,
            "SupportsDirectPlay": true,
            "SupportsDirectStream": true,
            "DefaultAudioStreamIndex": 1,
            "DefaultSubtitleStreamIndex": 3,
            "MediaStreams": [
                {"Index": 0, "Type": "Video", "Codec": "h264", "IsDefault": true},
                {"Index": 1, "Type": "Audio", "Language": "jpn", "Codec": "eac3", "Channels": 2, "IsDefault": true},
                {"Index": 2, "Type": "Audio", "Language": "eng", "Codec": "eac3", "Channels": 2},
                {"Index": 5, "Type": "Subtitle", "Language": "eng", "Codec": "subrip"},
                {"Index": 3, "Type": "Subtitle", "Language": "eng", "Codec": "ass", "Title": "English (Full Subtitle)"},
                {"Index": 4, "Type": "Subtitle", "Language": "eng", "Codec": "ass", "IsExternal": true, "DeliveryUrl": "/subs/4"}
            ]
        })));
        assert_eq!(src.id, "src");
        assert_eq!(src.name.as_deref(), Some("Source"));
        assert_eq!(src.container.as_deref(), Some("mkv"));
        assert_eq!(src.size, Some(1_525_319_390));
        assert_eq!(src.bitrate, Some(9_040_670));
        assert_eq!(src.run_time_ticks, Some(14_201_120_000));
        assert!(src.supports_direct_play);
        assert!(src.supports_direct_stream);
        assert_eq!(src.default_audio_stream_index, Some(1));
        assert_eq!(src.default_subtitle_stream_index, Some(3));
        assert_eq!(src.media_streams.len(), 6);

        let audio = src.streams_of(JellyfinStreamType::Audio);
        let audio_languages: Vec<Option<&str>> = audio
            .iter()
            .map(|stream| stream.language.as_deref())
            .collect();
        assert_eq!(audio_languages, vec![Some("jpn"), Some("eng")]);
        assert_eq!(src.streams_of(JellyfinStreamType::Subtitle).len(), 3);
        assert_eq!(src.streams_of(JellyfinStreamType::Video).len(), 1);
        assert!(src.streams_of(JellyfinStreamType::Other).is_empty());

        assert_eq!(
            src.stream_at(3).unwrap().title.as_deref(),
            Some("English (Full Subtitle)")
        );
        assert_eq!(src.stream_at(1).unwrap().language.as_deref(), Some("jpn"));
        assert!(src.stream_at(99).is_none());

        // mpv ids are per type, 1-based, and external streams are excluded.
        assert_eq!(src.mpv_track_id(0), Some(1));
        assert_eq!(src.mpv_track_id(1), Some(1));
        assert_eq!(src.mpv_track_id(2), Some(2));
        assert_eq!(src.mpv_track_id(3), Some(1));
        assert_eq!(src.mpv_track_id(5), Some(2));
        assert_eq!(src.mpv_track_id(4), None);
        assert_eq!(src.mpv_track_id(99), None);

        assert_eq!(
            src.jellyfin_index_for_mpv_track(JellyfinStreamType::Audio, 1),
            Some(1)
        );
        assert_eq!(
            src.jellyfin_index_for_mpv_track(JellyfinStreamType::Audio, 2),
            Some(2)
        );
        assert_eq!(
            src.jellyfin_index_for_mpv_track(JellyfinStreamType::Subtitle, 1),
            Some(3)
        );
        assert_eq!(
            src.jellyfin_index_for_mpv_track(JellyfinStreamType::Subtitle, 2),
            Some(5)
        );
        assert_eq!(
            src.jellyfin_index_for_mpv_track(JellyfinStreamType::Subtitle, 3),
            None
        );
        assert_eq!(
            src.jellyfin_index_for_mpv_track(JellyfinStreamType::Video, 1),
            Some(0)
        );
        assert_eq!(
            src.jellyfin_index_for_mpv_track(JellyfinStreamType::Audio, 0),
            None
        );

        let empty = JellyfinMediaSource::from_json(&obj(json!({})));
        assert_eq!(empty, JellyfinMediaSource::default());
        assert_eq!(empty.id, "");
        assert!(empty.stream_at(0).is_none());
        assert_eq!(empty.mpv_track_id(0), None);
        assert_eq!(
            empty.jellyfin_index_for_mpv_track(JellyfinStreamType::Audio, 1),
            None
        );
    }

    #[test]
    fn playback_info_picks_primary_source() {
        let info = JellyfinPlaybackInfo::from_json(&obj(json!({
            "PlaySessionId": "fc428dbbeb9c46a7885fa053bd46f7e7",
            "MediaSources": [
                {"Id": "a", "SupportsDirectPlay": false, "SupportsDirectStream": true},
                {"Id": "b", "SupportsDirectPlay": true},
                {"Id": "c", "SupportsDirectPlay": true}
            ]
        })));
        assert_eq!(info.play_session_id, "fc428dbbeb9c46a7885fa053bd46f7e7");
        assert_eq!(info.media_sources.len(), 3);
        assert_eq!(info.primary_source().unwrap().id, "b");

        let no_direct_play = JellyfinPlaybackInfo::from_json(&obj(json!({
            "MediaSources": [{"Id": "a"}, {"Id": "b"}]
        })));
        assert_eq!(no_direct_play.play_session_id, "");
        assert_eq!(no_direct_play.primary_source().unwrap().id, "a");

        let empty = JellyfinPlaybackInfo::from_json(&obj(json!({
            "PlaySessionId": 5,
            "MediaSources": "nope"
        })));
        assert_eq!(empty, JellyfinPlaybackInfo::default());
        assert!(empty.primary_source().is_none());

        let serialized = serde_json::to_value(&info).unwrap();
        assert_eq!(
            serialized["PlaySessionId"],
            "fc428dbbeb9c46a7885fa053bd46f7e7"
        );
        assert_eq!(serialized["MediaSources"][1]["Id"], "b");
        let back: JellyfinPlaybackInfo = parse(serialized);
        assert_eq!(back, info);
    }

    #[test]
    fn media_segment_parses_and_helpers() {
        let j = obj(json!({
            "Id": "0c9a8b7d6e5f40312a3b4c5d6e7f8091",
            "ItemId": "b18826be994070a79f9b52bc0f66f052",
            "Type": "Intro",
            "StartTicks": 300_000_000_i64,
            "EndTicks": 1_200_000_000_i64
        }));
        let segment = JellyfinMediaSegment::from_json(&j);
        assert_eq!(segment.id, "0c9a8b7d6e5f40312a3b4c5d6e7f8091");
        assert_eq!(segment.item_id, "b18826be994070a79f9b52bc0f66f052");
        assert_eq!(segment.segment_type, JellyfinSegmentType::Intro);
        assert_eq!(segment.start_ticks, 300_000_000);
        assert_eq!(segment.end_ticks, 1_200_000_000);
        assert_eq!(segment.start(), Duration::from_secs(30));
        assert_eq!(segment.end(), Duration::from_secs(120));
        assert_eq!(
            segment.to_string(),
            "JellyfinMediaSegment(intro 0:00:30.000000-0:02:00.000000)"
        );

        let unknown = JellyfinMediaSegment::from_json(&obj(json!({
            "Id": "x",
            "ItemId": "i",
            "Type": "Something",
            "StartTicks": 12_900_000_000_i64,
            "EndTicks": 13_800_000_000_i64
        })));
        assert_eq!(unknown.segment_type, JellyfinSegmentType::Unknown);
        assert_eq!(unknown.start(), Duration::from_secs(1290));
        assert_eq!(unknown.end(), Duration::from_secs(1380));
        assert_eq!(
            unknown.to_string(),
            "JellyfinMediaSegment(unknown 0:21:30.000000-0:23:00.000000)"
        );

        let defaults = JellyfinMediaSegment::from_json(&obj(json!({})));
        assert_eq!(defaults, JellyfinMediaSegment::default());
        assert_eq!(defaults.segment_type, JellyfinSegmentType::Unknown);
        assert_eq!(defaults.start(), Duration::ZERO);
        assert_eq!(defaults.end(), Duration::ZERO);

        let serialized = serde_json::to_value(&segment).unwrap();
        assert_eq!(serialized["Id"], "0c9a8b7d6e5f40312a3b4c5d6e7f8091");
        assert_eq!(serialized["ItemId"], "b18826be994070a79f9b52bc0f66f052");
        assert_eq!(serialized["Type"], "Intro");
        assert_eq!(serialized["StartTicks"], 300_000_000);
        let back: JellyfinMediaSegment = parse(serialized);
        assert_eq!(back, segment);
    }

    #[test]
    fn serde_round_trip_ignores_unknown_fields_and_errors_on_invalid_json() {
        let item: JellyfinItem = parse(json!({
            "Id": "x",
            "Name": "X",
            "Type": "Movie",
            "UnknownField": {"a": [1, 2, 3]},
            "UserData": {"Played": true, "Unknown": "ignored"}
        }));
        assert_eq!(item.id, "x");
        assert_eq!(item.name, "X");
        assert_eq!(item.kind(), JellyfinItemKind::Movie);
        assert!(item.user_data.played);

        let serialized = serde_json::to_value(&item).unwrap();
        assert_eq!(serialized["Id"], "x");
        assert_eq!(serialized["Type"], "Movie");
        assert_eq!(serialized["UserData"]["Played"], true);
        let round_trip: JellyfinItem = parse(serialized);
        assert_eq!(round_trip, item);

        assert!(serde_json::from_str::<JellyfinItem>("{not json").is_err());
        let non_object: JellyfinServerInfo = parse(json!(null));
        assert_eq!(non_object, JellyfinServerInfo::default());
        let non_object_item: JellyfinItem = parse(json!([1, 2, 3]));
        assert_eq!(non_object_item, JellyfinItem::default());
    }
}
