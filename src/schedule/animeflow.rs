//! AnimeFlow app API client (`animeflow.dart`): the Schedule's optional
//! monitoring/request source. Authenticated with a linked Jellyfin
//! account's token, with per-address ETag/payload caches, `/me` cached a
//! minute, weak ETag revalidation, nginx 429 retry and candidate-token
//! failover.

use chrono::{DateTime, Local, Utc};
use serde_json::{Map as JsonMap, Value, json};
use starsync_core::JellyfinClientInfo;
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    sync::{Arc, Mutex},
    time::Duration,
};


pub const MAX_BODY_BYTES: usize = 16 * 1024;
pub const RATE_LIMIT_RETRIES: u32 = 2;
pub const MAX_SCHEDULE_RANGE_DAYS: i64 = 45;
const LIMIT: u64 = 8 << 20;
const ME_TTL: f64 = 60.0;

#[derive(Clone, Debug)]
pub struct AccountInfo {
    pub server_id: String,
    pub server_name: String,
    pub urls: Vec<String>,
    pub user_id: String,
    pub user_name: String,
    pub token: String,
    pub expired: bool,
    pub client_info: JellyfinClientInfo,
}

impl AccountInfo {
    pub fn base_url(&self) -> &str {
        self.urls.first().map(String::as_str).unwrap_or_default()
    }

    pub fn snap(&self) -> crate::jellyfin::AccountSnap {
        crate::jellyfin::AccountSnap {
            server_id: self.server_id.clone(),
            base_url: self.base_url().to_owned(),
            token: self.token.clone(),
            user_id: self.user_id.clone(),
            client_info: self.client_info.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FlowScope {
    View,
    Request,
    Manage,
}

impl FlowScope {
    pub fn as_str(self) -> &'static str {
        match self {
            FlowScope::View => "view",
            FlowScope::Request => "request",
            FlowScope::Manage => "manage",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowErrorCode {
    MissingToken,
    BadToken,
    Revoked,
    MissingScope,
    OwnAccount,
    JellyfinUnreachable,
    SearchUnavailable,
    InvalidRequest,
    InvalidTime,
    InvalidRange,
    NotFound,
    SeriesNotFound,
    EpisodeNotFound,
    RequestNotFound,
    UserNotFound,
    AlreadyTracked,
    AlreadyAvailable,
    AlreadyRequested,
    InvalidState,
    RateLimited,
    Network,
    NotConfigured,
    Unknown,
}

impl FlowErrorCode {
    pub fn parse_wire(s: &str) -> Self {
        match s {
            "missing_token" => Self::MissingToken,
            "bad_token" => Self::BadToken,
            "revoked" => Self::Revoked,
            "missing_scope" => Self::MissingScope,
            "own_account" => Self::OwnAccount,
            "jellyfin_unreachable" => Self::JellyfinUnreachable,
            "search_unavailable" => Self::SearchUnavailable,
            "invalid_request" => Self::InvalidRequest,
            "invalid_time" => Self::InvalidTime,
            "invalid_range" => Self::InvalidRange,
            "not_found" => Self::NotFound,
            "series_not_found" => Self::SeriesNotFound,
            "episode_not_found" => Self::EpisodeNotFound,
            "request_not_found" => Self::RequestNotFound,
            "user_not_found" => Self::UserNotFound,
            "already_tracked" => Self::AlreadyTracked,
            "already_available" => Self::AlreadyAvailable,
            "already_requested" => Self::AlreadyRequested,
            "invalid_state" => Self::InvalidState,
            "rate_limited" => Self::RateLimited,
            "network" => Self::Network,
            "not_configured" => Self::NotConfigured,
            _ => Self::Unknown,
        }
    }

    pub fn for_status(status: u16) -> Self {
        match status {
            401 => Self::BadToken,
            403 => Self::MissingScope,
            404 => Self::NotFound,
            409 => Self::InvalidState,
            400 => Self::InvalidRequest,
            429 => Self::RateLimited,
            503 => Self::JellyfinUnreachable,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowError {
    pub status_code: u16,
    pub code: FlowErrorCode,
    pub detail: String,
}

impl FlowError {
    pub fn new(status_code: u16, code: FlowErrorCode, detail: impl Into<String>) -> Self {
        Self {
            status_code,
            code,
            detail: detail.into(),
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        self.status_code == 401
    }

    pub fn is_forbidden(&self) -> bool {
        self.status_code == 403
    }

    pub fn is_not_found(&self) -> bool {
        self.status_code == 404
    }

    pub fn is_conflict(&self) -> bool {
        self.status_code == 409
    }

    pub fn is_rate_limited(&self) -> bool {
        self.code == FlowErrorCode::RateLimited
    }

    pub fn is_unavailable(&self) -> bool {
        self.status_code == 503 || self.code == FlowErrorCode::Network
    }

    /// Friendly single-sentence text for toasts (Dart `friendlyError`).
    pub fn friendly(&self) -> String {
        match self.code {
            FlowErrorCode::AlreadyRequested => "Already requested".into(),
            FlowErrorCode::AlreadyTracked => "AnimeFlow already tracks this series".into(),
            FlowErrorCode::AlreadyAvailable => "Already on Jellyfin".into(),
            FlowErrorCode::MissingScope => {
                "The owner has not allowed you to do that on AnimeFlow".into()
            }
            FlowErrorCode::Revoked => "Your AnimeFlow access was revoked".into(),
            FlowErrorCode::MissingToken => "Link the Jellyfin server to use AnimeFlow".into(),
            FlowErrorCode::BadToken => "AnimeFlow: sign in to Jellyfin again".into(),
            FlowErrorCode::OwnAccount => "You cannot change your own account".into(),
            FlowErrorCode::SearchUnavailable => "AniDB search is unavailable right now".into(),
            FlowErrorCode::SeriesNotFound => "AnimeFlow does not know this series".into(),
            FlowErrorCode::EpisodeNotFound => "AnimeFlow does not know this episode".into(),
            FlowErrorCode::RequestNotFound => "That request is gone".into(),
            FlowErrorCode::NotFound => "AnimeFlow: not found".into(),
            FlowErrorCode::InvalidState => "That cannot be done in its current state".into(),
            FlowErrorCode::RateLimited => "AnimeFlow is busy, try again shortly".into(),
            FlowErrorCode::Network => "AnimeFlow is unreachable".into(),
            FlowErrorCode::JellyfinUnreachable => {
                "AnimeFlow cannot reach Jellyfin right now".into()
            }
            _ => format!("AnimeFlow: {}", self.detail),
        }
    }

    /// Snapshot-level text (Dart `ScheduleRepository._text`).
    pub fn snapshot_text(&self) -> String {
        match self.code {
            FlowErrorCode::MissingToken => {
                "Link the Jellyfin server to see AnimeFlow statuses".into()
            }
            FlowErrorCode::BadToken => "AnimeFlow: sign in to Jellyfin again".into(),
            FlowErrorCode::Revoked => "AnimeFlow: access revoked".into(),
            FlowErrorCode::RateLimited => {
                "AnimeFlow: too many requests, try again shortly".into()
            }
            _ => format!("AnimeFlow: {}", self.detail),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Me {
    pub user_id: String,
    pub name: String,
    pub scopes: Vec<String>,
}

impl Me {
    pub fn parse(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        let scopes = v["scopes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| matches!(*s, "view" | "request" | "manage"))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            user_id: str_of(&v["user_id"]).unwrap_or("").to_owned(),
            name: str_of(&v["name"]).unwrap_or("").to_owned(),
            scopes,
        })
    }

    pub fn can(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }

    pub fn can_request(&self) -> bool {
        self.can("request")
    }

    pub fn can_manage(&self) -> bool {
        self.can("manage")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpisodeStatus {
    Upcoming,
    Missing,
    Downloading,
    Available,
    Unmonitored,
    Failed,
}

impl EpisodeStatus {
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("missing") => Self::Missing,
            Some("downloading") => Self::Downloading,
            Some("available") => Self::Available,
            Some("unmonitored") => Self::Unmonitored,
            Some("failed") => Self::Failed,
            _ => Self::Upcoming,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Episode {
    pub season: i64,
    pub episode: i64,
    pub absolute: Option<i64>,
    pub title: Option<String>,
    pub air_date: Option<DateTime<Local>>,
    pub anilist_id: Option<i64>,
    pub anilist_episode: Option<i64>,
    pub status: EpisodeStatus,
    pub progress: Option<f64>,
    pub reason: Option<String>,
    pub last_searched_at: Option<DateTime<Local>>,
}

impl Episode {
    pub fn parse(j: &Value) -> Self {
        Self {
            season: int_of(&j["season"]).unwrap_or(0),
            episode: int_of(&j["episode"]).unwrap_or(0),
            absolute: int_of(&j["absolute"]),
            title: str_of(&j["episode_title"]).map(str::to_owned),
            air_date: time_of(&j["air_date"]),
            anilist_id: int_of(&j["episode_anilist_id"]).or_else(|| int_of(&j["anilist_id"])),
            anilist_episode: int_of(&j["anilist_episode"]),
            status: EpisodeStatus::parse(j["status"].as_str()),
            progress: j["progress"].as_f64(),
            reason: str_of(&j["reason"]).map(str::to_owned),
            last_searched_at: time_of(&j["last_searched_at"]),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScheduleItem {
    pub episode: Episode,
    pub series_id: i64,
    pub title: String,
    pub anidb_id: Option<i64>,
    pub tvdb_id: Option<i64>,
    pub jellyfin_series_id: Option<String>,
}

impl ScheduleItem {
    pub fn parse(j: &Value) -> Self {
        Self {
            episode: Episode::parse(j),
            series_id: int_of(&j["series_id"]).unwrap_or(0),
            title: str_of(&j["title"]).unwrap_or("").to_owned(),
            anidb_id: int_of(&j["anidb_id"]),
            tvdb_id: int_of(&j["tvdb_id"]),
            jellyfin_series_id: str_of(&j["jellyfin_series_id"]).map(str::to_owned),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScheduleWindow {
    pub from: Option<DateTime<Local>>,
    pub to: Option<DateTime<Local>>,
    pub items: Vec<ScheduleItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeriesState {
    Releasing,
    Released,
}

impl SeriesState {
    pub fn parse(s: Option<&str>) -> Self {
        if s == Some("released") {
            Self::Released
        } else {
            Self::Releasing
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Series {
    pub series_id: i64,
    pub title: String,
    pub anidb_id: Option<i64>,
    pub tvdb_id: Option<i64>,
    pub anilist_id: Option<i64>,
    pub jellyfin_series_id: Option<String>,
    pub state: SeriesState,
    pub monitored: bool,
    pub episodes_total: i64,
    pub episodes_available: i64,
    pub next_air_date: Option<DateTime<Local>>,
    pub episodes: Vec<Episode>,
}

impl Series {
    pub fn parse(j: &Value) -> Self {
        Self {
            series_id: int_of(&j["series_id"]).unwrap_or(0),
            title: str_of(&j["title"]).unwrap_or("").to_owned(),
            anidb_id: int_of(&j["anidb_id"]),
            tvdb_id: int_of(&j["tvdb_id"]),
            anilist_id: int_of(&j["anilist_id"]),
            jellyfin_series_id: str_of(&j["jellyfin_series_id"]).map(str::to_owned),
            state: SeriesState::parse(j["state"].as_str()),
            monitored: j["monitored"] == true,
            episodes_total: int_of(&j["episodes_total"]).unwrap_or(0),
            episodes_available: int_of(&j["episodes_available"]).unwrap_or(0),
            next_air_date: time_of(&j["next_air_date"]),
            episodes: j["episodes"]
                .as_array()
                .map(|list| list.iter().map(Episode::parse).collect())
                .unwrap_or_default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AniListRun {
    pub season: i64,
    pub anilist_id: i64,
    pub first_episode: i64,
    pub offset: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryItem {
    pub jellyfin_series_id: String,
    pub name: String,
    pub series_id: Option<i64>,
    /// AniList entry per TVDB season (the first, when a season spans more).
    pub anilist_ids: HashMap<i64, i64>,
    /// Every AniList entry per season with its episode run.
    pub anilist_map: Vec<AniListRun>,
}

impl LibraryItem {
    pub fn parse(j: &Value) -> Self {
        let mut anilist_ids = HashMap::new();
        if let Some(obj) = j["anilist_ids"].as_object() {
            for (season, id) in obj {
                if let (Ok(season), Some(id)) = (season.parse::<i64>(), int_of(id)) {
                    anilist_ids.insert(season, id);
                }
            }
        }
        let anilist_map = j["anilist_map"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|r| {
                        Some(AniListRun {
                            season: int_of(&r["season"])?,
                            anilist_id: int_of(&r["anilist_id"])?,
                            first_episode: int_of(&r["first_episode"]).unwrap_or(1),
                            offset: int_of(&r["offset"]).unwrap_or(0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            jellyfin_series_id: str_of(&j["jellyfin_series_id"])
                .unwrap_or("")
                .to_owned(),
            name: str_of(&j["name"]).unwrap_or("").to_owned(),
            series_id: int_of(&j["series_id"]),
            anilist_ids,
            anilist_map,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub anidb_id: i64,
    pub title: String,
    pub anilist_id: Option<i64>,
    pub series_id: Option<i64>,
}

impl SearchHit {
    pub fn parse(v: &Value) -> Option<Self> {
        Some(Self {
            anidb_id: int_of(&v["anidb_id"])?,
            title: str_of(&v["title"]).unwrap_or("").to_owned(),
            anilist_id: int_of(&v["anilist_id"]),
            series_id: int_of(&v["series_id"]),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub id: i64,
    pub kind: String,
    pub status: String,
    pub title: String,
    pub anidb_id: Option<i64>,
    pub series_id: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub reason: Option<String>,
    pub created_at: Option<DateTime<Local>>,
    pub updated_at: Option<DateTime<Local>>,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
}

impl Request {
    pub fn parse(v: &Value) -> Option<Self> {
        let id = int_of(&v["id"])?;
        let kind = str_of(&v["kind"])
            .filter(|s| matches!(*s, "series" | "season" | "episode"))
            .unwrap_or("series")
            .to_owned();
        let status = str_of(&v["status"])
            .filter(|s| {
                matches!(
                    *s,
                    "pending" | "approved" | "searching" | "done" | "rejected" | "failed"
                )
            })
            .unwrap_or("pending")
            .to_owned();
        Some(Self {
            id,
            kind,
            status,
            title: str_of(&v["title"]).unwrap_or("").to_owned(),
            anidb_id: int_of(&v["anidb_id"]),
            series_id: int_of(&v["series_id"]),
            season: int_of(&v["season"]),
            episode: int_of(&v["episode"]),
            reason: str_of(&v["reason"])
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            created_at: time_of(&v["created_at"]),
            updated_at: time_of(&v["updated_at"]),
            user_id: str_of(&v["user_id"]).map(str::to_owned),
            user_name: str_of(&v["user_name"]).map(str::to_owned),
        })
    }

    pub fn active(&self) -> bool {
        matches!(self.status.as_str(), "pending" | "approved" | "searching")
    }

    /// Dart `requestWhat`.
    pub fn what(&self) -> String {
        match self.kind.as_str() {
            "season" => format!(
                "{} · season {}",
                self.title,
                self.season.map_or("?".to_owned(), |n| n.to_string())
            ),
            "episode" => format!(
                "{} · S{}E{}",
                self.title,
                self.season.map_or("?".to_owned(), |n| n.to_string()),
                self.episode.map_or("?".to_owned(), |n| n.to_string())
            ),
            _ => self.title.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub user_id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub revoked: bool,
    pub last_seen_at: Option<DateTime<Local>>,
}

impl User {
    pub fn parse(j: &Value) -> Self {
        Self {
            user_id: str_of(&j["user_id"]).unwrap_or("").to_owned(),
            name: str_of(&j["name"]).unwrap_or("").to_owned(),
            scopes: j["scopes"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| matches!(*s, "view" | "request" | "manage"))
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            revoked: j["revoked"] == true,
            last_seen_at: time_of(&j["last_seen_at"]),
        }
    }
}

fn int_of(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

fn str_of(v: &Value) -> Option<&str> {
    v.as_str()
}

fn time_of(v: &Value) -> Option<DateTime<Local>> {
    v.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Local))
}

pub fn anime_flow_time(d: DateTime<Utc>) -> String {
    d.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[derive(Default)]
pub struct FlowCache {
    last_base: String,
    last_token: Option<String>,
    etags: HashMap<String, (String, Value)>,
    me: Option<(f64, Me)>,
    refused: HashSet<String>,
}

impl FlowCache {
    pub fn current_token(&self) -> Option<String> {
        self.last_token.clone()
    }

    /// The token currently in use for [base] (None when the cache belongs
    /// to another address).
    pub fn current_token_for(&self, base: &str) -> Option<String> {
        (self.last_base == base).then(|| self.last_token.clone()).flatten()
    }
}

pub struct FlowClient {
    address: String,
    fixed_token: Option<String>,
    token_candidates: Vec<String>,
    has_home_account: bool,
    cache: Arc<Mutex<FlowCache>>,
    delay: Arc<dyn Fn(Duration) + Send + Sync>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    me_ttl: f64,
}

impl FlowClient {
    pub fn new(address: impl Into<String>, cache: Arc<Mutex<FlowCache>>) -> Self {
        Self {
            address: address.into(),
            fixed_token: None,
            token_candidates: Vec::new(),
            has_home_account: true,
            cache,
            delay: Arc::new(|d| std::thread::sleep(d)),
            clock: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0)
            }),
            me_ttl: ME_TTL,
        }
    }

    pub fn with_token(address: impl Into<String>, token: impl Into<String>, cache: Arc<Mutex<FlowCache>>) -> Self {
        Self {
            fixed_token: Some(token.into()),
            has_home_account: true,
            ..Self::new(address, cache)
        }
    }

    pub fn with_candidates(
        address: impl Into<String>,
        candidates: Vec<String>,
        has_home_account: bool,
        cache: Arc<Mutex<FlowCache>>,
    ) -> Self {
        Self {
            token_candidates: candidates,
            has_home_account,
            ..Self::new(address, cache)
        }
    }

    pub fn from_accounts(
        address: &str,
        accounts: &[AccountInfo],
        explicit_server: Option<&str>,
        cache: Arc<Mutex<FlowCache>>,
    ) -> Self {
        if let Some(server_id) = explicit_server {
            let tokens: Vec<String> = accounts
                .iter()
                .filter(|a| a.server_id == server_id && !a.token.is_empty())
                .map(|a| a.token.clone())
                .collect();
            return Self::with_candidates(address, tokens, true, cache);
        }
        let same = same_domain_tokens(accounts, address);
        let home = !same.is_empty();
        Self::with_candidates(address, tokens_for(accounts, address), home, cache)
    }

    pub fn with_clock(
        mut self,
        clock: Arc<dyn Fn() -> f64 + Send + Sync>,
        delay: Arc<dyn Fn(Duration) + Send + Sync>,
    ) -> Self {
        self.clock = clock;
        self.delay = delay;
        self
    }

    pub fn base_url(&self) -> String {
        self.address.trim().trim_end_matches('/').to_owned()
    }

    pub fn configured(&self) -> bool {
        !self.base_url().is_empty()
    }

    pub fn current_token(&self) -> Option<String> {
        self.fixed_token
            .clone()
            .or_else(|| self.cache.lock().unwrap_or_else(|e| e.into_inner()).current_token())
    }

    pub fn has_home_account(&self) -> bool {
        self.has_home_account
    }

    pub fn clear_cache(&self) {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        c.etags.clear();
        c.me = None;
    }

    fn auth_token(&self) -> Result<String, FlowError> {
        let base = self.base_url();
        if base.is_empty() {
            return Err(FlowError::new(
                0,
                FlowErrorCode::NotConfigured,
                "No server has offered AnimeFlow",
            ));
        }
        {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if c.last_base != base {
                c.last_base = base;
                c.etags.clear();
                c.me = None;
                c.refused.clear();
            }
        }
        let token = if let Some(t) = &self.fixed_token {
            Some(t.clone())
        } else {
            let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let t = self
                .token_candidates
                .iter()
                .find(|t| !c.refused.contains(*t))
                .or_else(|| self.token_candidates.first())
                .cloned();
            t
        };
        let Some(t) = token.filter(|t| !t.is_empty()) else {
            return Err(FlowError::new(
                401,
                FlowErrorCode::MissingToken,
                "No linked Jellyfin account for AnimeFlow",
            ));
        };
        {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if c.last_token.as_deref() != Some(t.as_str()) {
                c.last_token = Some(t.clone());
                c.etags.clear();
                c.me = None;
            }
        }
        Ok(t)
    }

    fn url(&self, path: &str, query: Option<&[(&str, String)]>) -> String {
        let mut url = format!("{}{}", self.base_url(), path);
        if let Some(q) = query
            && !q.is_empty()
        {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in q {
                ser.append_pair(k, v);
            }
            url.push('?');
            url.push_str(&ser.finish());
        }
        url
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        query: Option<&[(&str, String)]>,
        body: Option<Value>,
        etag: bool,
    ) -> Result<Value, FlowError> {
        let token = self.auth_token()?;
        let url = self.url(path, query);
        let bytes = match &body {
            Some(b) => {
                let bytes = serde_json::to_vec(b).unwrap_or_default();
                if bytes.len() > MAX_BODY_BYTES {
                    return Err(FlowError::new(
                        400,
                        FlowErrorCode::InvalidRequest,
                        "Request body too large",
                    ));
                }
                Some(bytes)
            }
            None => None,
        };
        for attempt in 0.. {
            let cached = if etag {
                self.cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .etags
                    .get(&url)
                    .cloned()
            } else {
                None
            };
            let sent = self.send(
                method,
                &url,
                &token,
                bytes.as_deref(),
                cached.as_ref().map(|(e, _)| e.as_str()),
            )?;
            if sent.status == 304
                && let Some((_, body)) = &cached
            {
                return Ok(body.clone());
            }
            if (200..300).contains(&sent.status) {
                let value = if sent.text.trim().is_empty() {
                    Value::Null
                } else {
                    serde_json::from_str::<Value>(&sent.text).map_err(|_| {
                        FlowError::new(sent.status, FlowErrorCode::Unknown, "Response is not JSON")
                    })?
                };
                if etag
                    && let Some(tag) = sent.etag.filter(|t| !t.is_empty())
                {
                    let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    c.etags.insert(url.clone(), (tag, value.clone()));
                }
                return Ok(value);
            }
            let err = error_from(sent.status, &sent.text);
            if sent.status == 401 && self.fixed_token.is_none() {
                let mut should_retry = false;
                {
                    let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if c.refused.insert(token.clone()) {
                        should_retry = self
                            .token_candidates
                            .iter()
                            .any(|t| !c.refused.contains(t));
                    }
                }
                if should_retry {
                    return self.call(method, path, query, body, etag);
                }
            }
            if err.is_rate_limited() && attempt < RATE_LIMIT_RETRIES {
                let wait = match sent.retry_after {
                    Some(secs) => Duration::from_secs(secs.clamp(1, 30)),
                    None => Duration::from_secs(1u64 << attempt),
                };
                (self.delay)(wait);
                continue;
            }
            return Err(err);
        }
        unreachable!()
    }

    fn send(
        &self,
        method: &str,
        url: &str,
        token: &str,
        body: Option<&[u8]>,
        if_none_match: Option<&str>,
    ) -> Result<Sent, FlowError> {
        static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
            ureq::Agent::config_builder()
                .max_redirects(0)
                .timeout_global(Some(Duration::from_secs(20)))
                .http_status_as_error(false)
                .user_agent(format!("Starsync/{}", env!("CARGO_PKG_VERSION")))
                .build()
                .new_agent()
        });
        let response = match method {
            "GET" => {
                let mut req = AGENT
                    .get(url)
                    .header("Accept", "application/json")
                    .header("X-Emby-Token", token);
                if let Some(tag) = if_none_match {
                    req = req.header("If-None-Match", tag);
                }
                req.call()
            }
            "POST" => {
                let mut req = AGENT
                    .post(url)
                    .header("Accept", "application/json")
                    .header("X-Emby-Token", token);
                if let Some(tag) = if_none_match {
                    req = req.header("If-None-Match", tag);
                }
                match body {
                    Some(bytes) => req.header("Content-Type", "application/json").send(bytes),
                    None => req.send(""),
                }
            }
            "PUT" => {
                let mut req = AGENT
                    .put(url)
                    .header("Accept", "application/json")
                    .header("X-Emby-Token", token);
                if let Some(tag) = if_none_match {
                    req = req.header("If-None-Match", tag);
                }
                match body {
                    Some(bytes) => req.header("Content-Type", "application/json").send(bytes),
                    None => req.send(""),
                }
            }
            other => {
                return Err(FlowError::new(
                    0,
                    FlowErrorCode::Unknown,
                    format!("unsupported method {other}"),
                ));
            }
        };
        let response = match response {
            Ok(r) => r,
            Err(ureq::Error::Timeout(_)) => {
                return Err(FlowError::new(
                    0,
                    FlowErrorCode::Network,
                    "AnimeFlow timed out",
                ));
            }
            Err(e) => {
                return Err(FlowError::new(
                    0,
                    FlowErrorCode::Network,
                    format!("AnimeFlow unreachable: {e}"),
                ));
            }
        };
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let etag = response
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut data = Vec::new();
        let _ = response
            .into_body()
            .as_reader()
            .take(LIMIT + 1)
            .read_to_end(&mut data);
        if data.len() as u64 > LIMIT {
            data.truncate(LIMIT as usize);
        }
        Ok(Sent {
            status,
            text: String::from_utf8_lossy(&data).into_owned(),
            retry_after,
            etag,
        })
    }

    pub fn me(&self, force: bool) -> Result<Me, FlowError> {
        self.auth_token()?;
        if !force {
            let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, me)) = &c.me
                && (self.clock)() - *at < self.me_ttl
            {
                return Ok(me.clone());
            }
        }
        let value = self.call("GET", "/me", None, None, false)?;
        let me = Me::parse(&value).unwrap_or(Me {
            user_id: String::new(),
            name: String::new(),
            scopes: Vec::new(),
        });
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).me = Some(((self.clock)(), me.clone()));
        Ok(me)
    }

    pub fn schedule(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<ScheduleWindow, FlowError> {
        if !(from < to) || to - from > chrono::Duration::days(MAX_SCHEDULE_RANGE_DAYS) {
            return Err(FlowError::new(
                400,
                FlowErrorCode::InvalidRange,
                "from must be before to, at most 45 days",
            ));
        }
        let query = [
            ("from", anime_flow_time(from)),
            ("to", anime_flow_time(to)),
        ];
        let j = self.call("GET", "/schedule", Some(&query), None, true)?;
        let items = items_of(&j)
            .iter()
            .map(ScheduleItem::parse)
            .collect();
        Ok(ScheduleWindow {
            from: time_of(&j["from"]),
            to: time_of(&j["to"]),
            items,
        })
    }

    pub fn series(&self) -> Result<Vec<Series>, FlowError> {
        let j = self.call("GET", "/series", None, None, true)?;
        Ok(items_of(&j).iter().map(Series::parse).collect())
    }

    pub fn library(&self) -> Result<Vec<LibraryItem>, FlowError> {
        let j = match self.call("GET", "/library", None, None, true) {
            Ok(j) => j,
            Err(e) if e.is_not_found() => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(items_of(&j).iter().map(LibraryItem::parse).collect())
    }

    pub fn series_detail(&self, series_id: i64) -> Result<Series, FlowError> {
        let j = self.call("GET", &format!("/series/{series_id}"), None, None, true)?;
        Ok(Series::parse(&j))
    }

    pub fn search(&self, q: &str) -> Result<Vec<SearchHit>, FlowError> {
        let query = [("q", q.to_owned())];
        let j = self.call("GET", "/search", Some(&query), None, false)?;
        Ok(items_of(&j).iter().filter_map(SearchHit::parse).collect())
    }

    fn request(&self, body: Value) -> Result<Request, FlowError> {
        let j = self.call("POST", "/requests", None, Some(body), false)?;
        Ok(Request::parse(&j).unwrap_or(Request {
            id: 0,
            kind: "series".into(),
            status: "pending".into(),
            title: String::new(),
            anidb_id: None,
            series_id: None,
            season: None,
            episode: None,
            reason: None,
            created_at: None,
            updated_at: None,
            user_id: None,
            user_name: None,
        }))
    }

    pub fn request_series(&self, anidb_id: i64) -> Result<Request, FlowError> {
        self.request(json!({"anidb_id": anidb_id}))
    }

    pub fn request_season(&self, series_id: i64, season: i64) -> Result<Request, FlowError> {
        self.request(json!({"series_id": series_id, "season": season}))
    }

    pub fn request_episode(
        &self,
        series_id: i64,
        season: i64,
        episode: i64,
    ) -> Result<Request, FlowError> {
        self.request(json!({
            "series_id": series_id,
            "season": season,
            "episode": episode,
        }))
    }

    pub fn requests(&self, all: bool) -> Result<Vec<Request>, FlowError> {
        let query = if all {
            Some([("scope", "all".to_owned())])
        } else {
            None
        };
        let j = self.call(
            "GET",
            "/requests",
            query.as_ref().map(|q| q.as_slice()),
            None,
            true,
        )?;
        Ok(items_of(&j).iter().filter_map(Request::parse).collect())
    }

    fn maybe_request(j: &Value) -> Option<Request> {
        if j.is_object() && !j["id"].is_null() {
            Request::parse(j)
        } else {
            None
        }
    }

    pub fn approve(&self, id: i64) -> Result<Option<Request>, FlowError> {
        let j = self.call("POST", &format!("/requests/{id}/approve"), None, None, false)?;
        Ok(Self::maybe_request(&j))
    }

    pub fn reject(&self, id: i64, reason: Option<&str>) -> Result<Option<Request>, FlowError> {
        let mut body = JsonMap::new();
        if let Some(reason) = reason {
            body.insert("reason".into(), Value::String(reason.to_owned()));
        }
        let j = self.call(
            "POST",
            &format!("/requests/{id}/reject"),
            None,
            Some(Value::Object(body)),
            false,
        )?;
        Ok(Self::maybe_request(&j))
    }

    pub fn users(&self) -> Result<Vec<User>, FlowError> {
        let j = self.call("GET", "/users", None, None, false)?;
        Ok(items_of(&j).iter().map(User::parse).collect())
    }

    pub fn set_scopes(
        &self,
        user_id: &str,
        scopes: &[FlowScope],
        revoked: Option<bool>,
    ) -> Result<Option<User>, FlowError> {
        let mut names = Vec::new();
        for s in [FlowScope::View, FlowScope::Request, FlowScope::Manage] {
            if scopes.contains(&s) {
                names.push(s.as_str());
            }
        }
        let mut body = JsonMap::new();
        body.insert(
            "scopes".into(),
            Value::Array(names.into_iter().map(|s| Value::String(s.into())).collect()),
        );
        if let Some(revoked) = revoked {
            body.insert("revoked".into(), Value::Bool(revoked));
        }
        let encoded = encode_component(user_id);
        let j = self.call(
            "PUT",
            &format!("/users/{encoded}/scopes"),
            None,
            Some(Value::Object(body)),
            false,
        )?;
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).me = None;
        Ok(if j.is_object() && !j["user_id"].is_null() {
            Some(User::parse(&j))
        } else {
            None
        })
    }
}

struct Sent {
    status: u16,
    text: String,
    retry_after: Option<u64>,
    etag: Option<String>,
}

fn items_of(j: &Value) -> Vec<Value> {
    j["items"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter(|v| v.is_object())
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn error_from(status: u16, text: &str) -> FlowError {
    if let Ok(j) = serde_json::from_str::<Value>(text)
        && let Some(code_s) = j["code"].as_str()
    {
        let mut code = FlowErrorCode::parse_wire(code_s);
        if code == FlowErrorCode::Unknown {
            code = FlowErrorCode::for_status(status);
        }
        let detail = j["detail"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("HTTP {status}"));
        return FlowError::new(status, code, detail);
    }
    let code = FlowErrorCode::for_status(status);
    let detail = if status == 429 {
        "Too many requests, try again shortly".into()
    } else {
        format!("HTTP {status}")
    };
    FlowError::new(status, code, detail)
}

/// Lowercase letters and digits of host? No: percent-encode one path
/// component like Dart `Uri.encodeComponent`.
fn encode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ------------------------------------------------------------ tokens

pub fn registrable_domain(host: &str) -> String {
    let h = host.to_ascii_lowercase();
    if h.parse::<std::net::IpAddr>().is_ok() {
        return h;
    }
    let labels: Vec<&str> = h.split('.').collect();
    if labels.len() <= 2 {
        return h;
    }
    let tld = labels[labels.len() - 1];
    let second = labels[labels.len() - 2];
    let keep = if tld.len() == 2
        && matches!(second, "co" | "com" | "net" | "org" | "gov" | "edu" | "ac" | "or" | "ne" | "go")
    {
        3
    } else {
        2
    };
    labels[labels.len().saturating_sub(keep)..].join(".")
}

fn host_of_url(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

fn same_domain_tokens(accounts: &[AccountInfo], anime_flow_base: &str) -> Vec<String> {
    let host = host_of_url(anime_flow_base);
    if host.is_empty() {
        return Vec::new();
    }
    let domain = registrable_domain(&host);
    let matches = |url: &str| {
        let h = host_of_url(url);
        !h.is_empty() && (h == domain || h.ends_with(&format!(".{domain}")))
    };
    let mut out = Vec::new();
    for a in accounts {
        if !a.token.is_empty() && a.urls.iter().any(|u| matches(u)) {
            out.push(a.token.clone());
        }
    }
    out
}

pub fn token_for(accounts: &[AccountInfo], anime_flow_base: &str) -> Option<String> {
    same_domain_tokens(accounts, anime_flow_base).into_iter().next()
}

pub fn tokens_for(accounts: &[AccountInfo], anime_flow_base: &str) -> Vec<String> {
    let same = same_domain_tokens(accounts, anime_flow_base);
    let mut out = same.clone();
    for a in accounts {
        if !a.token.is_empty() && !same.contains(&a.token) {
            out.push(a.token.clone());
        }
    }
    out
}

pub fn has_home_account(accounts: &[AccountInfo], anime_flow_base: &str) -> bool {
    !same_domain_tokens(accounts, anime_flow_base).is_empty()
}

/// First account matching the flow's current token, else the default one
/// (Dart `jellyfinAccountFor`).
pub fn jellyfin_account_for<'a>(
    accounts: &'a [AccountInfo],
    current_token: Option<&str>,
    base: &str,
    default_server_id: Option<&str>,
) -> Option<&'a AccountInfo> {
    let token = current_token
        .map(str::to_owned)
        .or_else(|| tokens_for(accounts, base).into_iter().next());
    if let Some(token) = token
        && let Some(a) = accounts.iter().find(|a| a.token == token)
    {
        return Some(a);
    }
    default_server_id
        .and_then(|id| accounts.iter().find(|a| a.server_id == id))
        .or_else(|| accounts.first())
}

