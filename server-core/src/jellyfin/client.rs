// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/jellyfin/client.rs
//! Port of `packages/core/lib/src/jellyfin/client.dart` and
//! `packages/core/lib/src/jellyfin/http.dart`.
//!
//! A Jellyfin REST client for one server and (once signed in) one user. The
//! HTTP transport sits behind the [`JellyfinHttp`] trait so tests inject a
//! fake; [`IoJellyfinHttp`] is the `reqwest` default.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use url::Url;

use crate::errors::SyncRelayException;
use crate::jellyfin::client_info::JellyfinClientInfo;
use crate::jellyfin::links::normalize_server_url;
use crate::jellyfin::models::{
    JellyfinAuthResult, JellyfinImageRef, JellyfinImageType, JellyfinItem, JellyfinItemPage,
    JellyfinJson, JellyfinMediaSegment, JellyfinPlaybackInfo, JellyfinServerInfo, JellyfinUser,
    JellyfinUserData, QuickConnectSession,
};

/// Sort keys for [`JellyfinItemQuery::sort_by`] (Jellyfin `ItemSortBy`).
pub struct JellyfinSortBy;

impl JellyfinSortBy {
    pub const SORT_NAME: &'static str = "SortName";
    pub const NAME: &'static str = "Name";
    pub const DATE_CREATED: &'static str = "DateCreated";
    pub const DATE_PLAYED: &'static str = "DatePlayed";
    pub const PREMIERE_DATE: &'static str = "PremiereDate";
    pub const PRODUCTION_YEAR: &'static str = "ProductionYear";
    pub const COMMUNITY_RATING: &'static str = "CommunityRating";
    pub const RUNTIME: &'static str = "Runtime";
    pub const RANDOM: &'static str = "Random";
    pub const DATE_LAST_CONTENT_ADDED: &'static str = "DateLastContentAdded";
    pub const SERIES_DATE_PLAYED: &'static str = "SeriesDatePlayed";
}

/// Filters for [`JellyfinItemQuery::filters`] (Jellyfin `ItemFilter`).
pub struct JellyfinFilter;

impl JellyfinFilter {
    pub const IS_FOLDER: &'static str = "IsFolder";
    pub const IS_NOT_FOLDER: &'static str = "IsNotFolder";
    pub const IS_PLAYED: &'static str = "IsPlayed";
    pub const IS_UNPLAYED: &'static str = "IsUnplayed";
    pub const IS_FAVORITE: &'static str = "IsFavorite";
    pub const IS_RESUMABLE: &'static str = "IsResumable";
}

/// Item types for [`JellyfinItemQuery::include_item_types`].
pub struct JellyfinItemType;

impl JellyfinItemType {
    pub const MOVIE: &'static str = "Movie";
    pub const SERIES: &'static str = "Series";
    pub const SEASON: &'static str = "Season";
    pub const EPISODE: &'static str = "Episode";
    pub const FOLDER: &'static str = "Folder";
    pub const BOX_SET: &'static str = "BoxSet";
    pub const VIDEO: &'static str = "Video";
}

/// A library listing (`GET /Items`). Typical uses:
/// - all series of a TV library: `parent_id: lib_id, include_item_types:
///   [JellyfinItemType::SERIES], recursive: true`;
/// - all movies: same with `[JellyfinItemType::MOVIE]`;
/// - browsing a folder library level by level: `parent_id: folder_id`,
///   `recursive: false` (sub-folders and videos mixed);
/// - paging: `query.page(start_index, limit)` until
///   [`JellyfinItemPage::has_more`] is false.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JellyfinItemQuery {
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

impl Default for JellyfinItemQuery {
    fn default() -> Self {
        Self {
            parent_id: None,
            include_item_types: Vec::new(),
            recursive: false,
            search_term: None,
            sort_by: vec![JellyfinSortBy::SORT_NAME.to_string()],
            descending: false,
            filters: Vec::new(),
            start_index: 0,
            limit: None,
        }
    }
}

impl JellyfinItemQuery {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn page(&self, start_index: i64, limit: i64) -> JellyfinItemQuery {
        JellyfinItemQuery {
            parent_id: self.parent_id.clone(),
            include_item_types: self.include_item_types.clone(),
            recursive: self.recursive,
            search_term: self.search_term.clone(),
            sort_by: self.sort_by.clone(),
            descending: self.descending,
            filters: self.filters.clone(),
            start_index,
            limit: Some(limit),
        }
    }
}

/// One Playing / Progress / Stopped report. Build it from
/// [`JellyfinPlaybackInfo`] (play session id, source id) and the player
/// state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JellyfinPlaybackReport {
    pub item_id: String,
    pub media_source_id: String,
    pub play_session_id: String,
    /// `None` leaves it out: a Progress without it does not touch the saved
    /// position or played state; a Stopped without it marks the item played.
    pub position_ticks: Option<i64>,
    pub is_paused: bool,
    /// Jellyfin stream index (see models' `JellyfinMediaStream::index`) of the
    /// audio track.
    pub audio_stream_index: Option<i64>,
    /// Jellyfin stream index of the subtitle track; -1 = subtitles off.
    pub subtitle_stream_index: Option<i64>,
    pub can_seek: bool,
    /// Always "DirectPlay" for this app (no transcoding).
    pub play_method: String,
}

impl JellyfinPlaybackReport {
    pub fn new(
        item_id: impl Into<String>,
        media_source_id: impl Into<String>,
        play_session_id: impl Into<String>,
    ) -> Self {
        Self {
            item_id: item_id.into(),
            media_source_id: media_source_id.into(),
            play_session_id: play_session_id.into(),
            position_ticks: Some(0),
            is_paused: false,
            audio_stream_index: None,
            subtitle_stream_index: None,
            can_seek: true,
            play_method: "DirectPlay".to_string(),
        }
    }

    /// A copy with the fields set in `patch` replaced; unset (`None`) fields
    /// keep their current value, like the Dart `copyWith`.
    pub fn copy_with(&self, patch: JellyfinPlaybackReportPatch) -> Self {
        Self {
            item_id: self.item_id.clone(),
            media_source_id: self.media_source_id.clone(),
            play_session_id: self.play_session_id.clone(),
            position_ticks: patch.position_ticks.or(self.position_ticks),
            is_paused: patch.is_paused.unwrap_or(self.is_paused),
            audio_stream_index: patch.audio_stream_index.or(self.audio_stream_index),
            subtitle_stream_index: patch.subtitle_stream_index.or(self.subtitle_stream_index),
            can_seek: self.can_seek,
            play_method: self.play_method.clone(),
        }
    }

    /// Body of `/Sessions/Playing` and `/Sessions/Playing/Progress`.
    pub fn to_progress_json(&self) -> JellyfinJson {
        let mut body = JellyfinJson::new();
        body.insert("ItemId".to_string(), Value::String(self.item_id.clone()));
        body.insert(
            "MediaSourceId".to_string(),
            Value::String(self.media_source_id.clone()),
        );
        body.insert(
            "PlaySessionId".to_string(),
            Value::String(self.play_session_id.clone()),
        );
        if let Some(ticks) = self.position_ticks {
            body.insert("PositionTicks".to_string(), Value::from(ticks));
        }
        body.insert("IsPaused".to_string(), Value::Bool(self.is_paused));
        body.insert("CanSeek".to_string(), Value::Bool(self.can_seek));
        body.insert(
            "PlayMethod".to_string(),
            Value::String(self.play_method.clone()),
        );
        if let Some(index) = self.audio_stream_index {
            body.insert("AudioStreamIndex".to_string(), Value::from(index));
        }
        if let Some(index) = self.subtitle_stream_index {
            body.insert("SubtitleStreamIndex".to_string(), Value::from(index));
        }
        body
    }

    /// Body of `/Sessions/Playing/Stopped`.
    pub fn to_stopped_json(&self) -> JellyfinJson {
        let mut body = JellyfinJson::new();
        body.insert("ItemId".to_string(), Value::String(self.item_id.clone()));
        body.insert(
            "MediaSourceId".to_string(),
            Value::String(self.media_source_id.clone()),
        );
        body.insert(
            "PlaySessionId".to_string(),
            Value::String(self.play_session_id.clone()),
        );
        if let Some(ticks) = self.position_ticks {
            body.insert("PositionTicks".to_string(), Value::from(ticks));
        }
        body
    }
}

/// Fields [`JellyfinPlaybackReport::copy_with`] may replace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JellyfinPlaybackReportPatch {
    pub position_ticks: Option<i64>,
    pub is_paused: Option<bool>,
    pub audio_stream_index: Option<i64>,
    pub subtitle_stream_index: Option<i64>,
}

/// The episodes before and after one in its series (see
/// [`episode_before`] / [`episode_after`]).
#[derive(Debug, Clone)]
pub struct AdjacentEpisodes {
    pub previous: Option<JellyfinItem>,
    pub next: Option<JellyfinItem>,
}

/// A failed Jellyfin request. `status_code` is `None` for network errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JellyfinException {
    pub message: String,
    pub status_code: Option<u16>,
}

impl JellyfinException {
    pub fn new(message: impl Into<String>, status_code: Option<u16>) -> Self {
        Self {
            message: message.into(),
            status_code,
        }
    }

    /// 401: the token is missing, expired or was revoked (sign in again).
    pub fn is_unauthorized(&self) -> bool {
        self.status_code == Some(401)
    }
}

impl fmt::Display for JellyfinException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status_code {
            Some(code) => write!(f, "JellyfinException {code}: {}", self.message),
            None => write!(f, "JellyfinException: {}", self.message),
        }
    }
}

impl std::error::Error for JellyfinException {}

impl SyncRelayException for JellyfinException {
    fn message(&self) -> &str {
        &self.message
    }
}

/// One response from a [`JellyfinHttp`] transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JellyfinHttpResponse {
    pub status_code: u16,
    pub body: String,
}

impl JellyfinHttpResponse {
    pub fn new(status_code: u16, body: impl Into<String>) -> Self {
        Self {
            status_code,
            body: body.into(),
        }
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status_code)
    }
}

/// The transport [`JellyfinClient`] talks through. Tests inject a fake; the
/// default is [`IoJellyfinHttp`].
///
/// A POST always carries a Content-Length, even when empty: Jellyfin behind
/// nginx answers 400 to a body-less POST without one (seen on
/// `/QuickConnect/Initiate`).
#[async_trait]
pub trait JellyfinHttp: Send + Sync {
    /// Sends one request. `body` is sent as-is (JSON when non-null).
    async fn send(
        &self,
        method: &str,
        uri: &Url,
        headers: &HashMap<String, String>,
        body: Option<&str>,
    ) -> Result<JellyfinHttpResponse, JellyfinException>;

    fn close(&self);
}

/// The default [`JellyfinHttp`]: `reqwest` over HTTP/HTTPS (rustls).
pub struct IoJellyfinHttp {
    client: Mutex<Option<reqwest::Client>>,
    pub timeout: Duration,
}

impl IoJellyfinHttp {
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

    pub fn new() -> Self {
        Self::with_timeout(Self::DEFAULT_TIMEOUT)
    }

    /// A transport with the default `reqwest` client and a custom timeout
    /// (applied to opening the request and to reading the body separately,
    /// like the Dart client).
    pub fn with_timeout(timeout: Duration) -> Self {
        let client = reqwest::Client::builder()
            .build()
            .expect("build reqwest HTTP client");
        Self::with_client(client, timeout)
    }

    /// A transport over a caller-configured `reqwest::Client` (for custom TLS
    /// roots, proxies or connection settings).
    pub fn with_client(client: reqwest::Client, timeout: Duration) -> Self {
        Self {
            client: Mutex::new(Some(client)),
            timeout,
        }
    }
}

impl Default for IoJellyfinHttp {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl JellyfinHttp for IoJellyfinHttp {
    async fn send(
        &self,
        method: &str,
        uri: &Url,
        headers: &HashMap<String, String>,
        body: Option<&str>,
    ) -> Result<JellyfinHttpResponse, JellyfinException> {
        let path = uri.path();
        let client = self.client.lock().clone().ok_or_else(|| {
            JellyfinException::new(format!("{method} {path}: client closed"), None)
        })?;

        let http_method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|e| JellyfinException::new(format!("{method} {path}: {e}"), None))?;
        let mut req = client.request(http_method, uri.clone());
        for (name, value) in headers {
            req = req.header(name.as_str(), value.as_str());
        }

        if body.is_some() {
            req = req.header(
                reqwest::header::CONTENT_TYPE,
                "application/json; charset=utf-8",
            );
        }
        let bytes = match body {
            Some(text) => text.as_bytes().to_vec(),
            None => Vec::new(),
        };
        let upper = method.to_ascii_uppercase();
        if upper != "GET" && upper != "HEAD" {
            // Jellyfin behind nginx rejects a body-less POST without a
            // Content-Length; send it for every non-GET/HEAD request.
            let length = reqwest::header::HeaderValue::from_str(&bytes.len().to_string())
                .unwrap_or_else(|_| reqwest::header::HeaderValue::from_static("0"));
            req = req.header(reqwest::header::CONTENT_LENGTH, length);
            req = req.body(bytes);
        }

        let response = match tokio::time::timeout(self.timeout, req.send()).await {
            Ok(Ok(response)) => response,
            Ok(Err(e)) => {
                return Err(JellyfinException::new(
                    format!("{method} {path}: {e}"),
                    None,
                ));
            }
            Err(_) => {
                return Err(JellyfinException::new(
                    format!("{method} {path}: request timed out"),
                    None,
                ));
            }
        };
        let status_code = response.status().as_u16();
        let payload = match tokio::time::timeout(self.timeout, response.bytes()).await {
            Ok(Ok(payload)) => payload,
            Ok(Err(e)) => {
                return Err(JellyfinException::new(
                    format!("{method} {path}: {e}"),
                    None,
                ));
            }
            Err(_) => {
                return Err(JellyfinException::new(
                    format!("{method} {path}: response timed out"),
                    None,
                ));
            }
        };
        let body = String::from_utf8(payload.to_vec())
            .map_err(|e| JellyfinException::new(format!("{method} {path}: {e}"), None))?;
        Ok(JellyfinHttpResponse::new(status_code, body))
    }

    fn close(&self) {
        *self.client.lock() = None;
    }
}

/// Default poll interval of [`JellyfinClient::wait_for_quick_connect`].
pub const QUICK_CONNECT_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Default timeout of [`JellyfinClient::wait_for_quick_connect`].
pub const QUICK_CONNECT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Error from [`JellyfinClient::wait_for_quick_connect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickConnectError {
    /// A request failed (network or HTTP error).
    Jellyfin(JellyfinException),
    /// The Quick Connect code was not approved within the timeout.
    Timeout { message: String, timeout: Duration },
}

impl fmt::Display for QuickConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Jellyfin(error) => write!(f, "{error}"),
            Self::Timeout { message, .. } => write!(f, "TimeoutException: {message}"),
        }
    }
}

impl std::error::Error for QuickConnectError {}

impl From<JellyfinException> for QuickConnectError {
    fn from(error: JellyfinException) -> Self {
        Self::Jellyfin(error)
    }
}

#[derive(Debug, Clone, Default)]
struct QueryParams {
    pairs: Vec<(String, String)>,
}

impl QueryParams {
    fn new() -> Self {
        Self::default()
    }

    fn field(mut self, key: &str, value: impl ToString) -> Self {
        self.pairs.push((key.to_string(), value.to_string()));
        self
    }

    fn opt<T: ToString>(mut self, key: &str, value: Option<T>) -> Self {
        if let Some(value) = value {
            self.pairs.push((key.to_string(), value.to_string()));
        }
        self
    }
}

/// Jellyfin REST client for one server and (once signed in) one user.
///
/// Lifecycle:
/// 1. `JellyfinClient::new(normalize_server_url(input)?, client_info)`;
///    [`public_info`](Self::public_info) gives the ServerId to key the
///    account by.
/// 2. Sign in with
///    [`quick_connect_initiate`](Self::quick_connect_initiate) +
///    [`wait_for_quick_connect`](Self::wait_for_quick_connect), or
///    [`authenticate_by_name`](Self::authenticate_by_name). Both store the
///    token and user id on the client and return them in a
///    [`JellyfinAuthResult`] to persist. A saved login is restored with
///    `with_access_token` / `with_user_id` (or [`with_parts`](Self::with_parts))
///    and checked with [`validate_token`](Self::validate_token).
/// 3. Browse, get [`playback_info`](Self::playback_info), play
///    [`stream_url`](Self::stream_url) in mpv, report with
///    [`report_playback_start`](Self::report_playback_start) /
///    [`report_playback_progress`](Self::report_playback_progress) /
///    [`report_playback_stopped`](Self::report_playback_stopped).
///
/// Every user-scoped call needs `user_id`; calls that need a token fail with
/// [`JellyfinException`] (401) when it is missing or revoked. [`close`](Self::close)
/// releases the HTTP client.
pub struct JellyfinClient {
    /// Normalised server base URL, no trailing slash.
    pub base_url: String,
    pub client_info: JellyfinClientInfo,
    pub access_token: Option<String>,
    pub user_id: Option<String>,
    http: OnceLock<Arc<dyn JellyfinHttp>>,
}

impl JellyfinClient {
    /// Fields requested for list items: enough for cards and detail headers.
    pub const LIST_FIELDS: &'static str =
        "PrimaryImageAspectRatio,Overview,ChildCount,RecursiveItemCount,DateCreated,ProviderIds";
    const IMAGE_PARAMS: [(&'static str, &'static str); 2] = [
        ("enableImageTypes", "Primary,Backdrop,Thumb,Logo"),
        ("imageTypeLimit", "1"),
    ];

    /// A client over `base_url` with the default `reqwest` transport and no
    /// saved login.
    pub fn new(base_url: impl Into<String>, client_info: JellyfinClientInfo) -> Self {
        Self::with_parts(base_url, client_info, None, None, None)
    }

    /// The full constructor (Dart named arguments): optional saved login and
    /// an injected [`JellyfinHttp`] transport.
    pub fn with_parts(
        base_url: impl Into<String>,
        client_info: JellyfinClientInfo,
        access_token: Option<String>,
        user_id: Option<String>,
        http: Option<Arc<dyn JellyfinHttp>>,
    ) -> Self {
        let raw = base_url.into();
        let base_url = normalize_server_url(&raw).unwrap_or(raw);
        let http_cell = OnceLock::new();
        if let Some(http) = http {
            let _ = http_cell.set(http);
        }
        Self {
            base_url,
            client_info,
            access_token,
            user_id,
            http: http_cell,
        }
    }

    /// Uses an injected transport.
    pub fn with_http(mut self, http: Arc<dyn JellyfinHttp>) -> Self {
        self.http = OnceLock::new();
        let _ = self.http.set(http);
        self
    }

    /// Restores a saved token.
    pub fn with_access_token(mut self, access_token: impl Into<String>) -> Self {
        self.access_token = Some(access_token.into());
        self
    }

    /// Restores a saved user id.
    pub fn with_user_id(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = Some(user_id.into());
        self
    }

    pub fn is_authenticated(&self) -> bool {
        self.access_token.is_some() && self.user_id.is_some()
    }

    pub fn close(&self) {
        if let Some(http) = self.http.get() {
            http.close();
        }
    }

    fn http(&self) -> Arc<dyn JellyfinHttp> {
        self.http.get_or_init(default_http).clone()
    }

    // ---------------------------------------------------------------- server

    /// `GET /System/Info/Public` (no auth): ServerId, name, version. Also the
    /// cheap way to check that an address is a Jellyfin server.
    pub async fn public_info(&self) -> Result<JellyfinServerInfo, JellyfinException> {
        let value = self
            .request_json(
                "GET",
                "/System/Info/Public",
                QueryParams::new(),
                None,
                false,
            )
            .await?;
        Ok(JellyfinServerInfo::from_json(&json_map(value)))
    }

    // ------------------------------------------------------------------ auth

    /// Whether the server has Quick Connect turned on.
    pub async fn quick_connect_enabled(&self) -> Result<bool, JellyfinException> {
        let value = self
            .request_json(
                "GET",
                "/QuickConnect/Enabled",
                QueryParams::new(),
                None,
                false,
            )
            .await?;
        Ok(value == Value::Bool(true))
    }

    /// `POST /QuickConnect/Initiate`: starts a request and returns the code
    /// to show. Needs the full client header (see [`JellyfinClientInfo`]) and
    /// a Content-Length (see [`JellyfinHttp`]); 401 means Quick Connect is
    /// disabled on the server.
    pub async fn quick_connect_initiate(&self) -> Result<QuickConnectSession, JellyfinException> {
        let value = self
            .request_json(
                "POST",
                "/QuickConnect/Initiate",
                QueryParams::new(),
                None,
                false,
            )
            .await?;
        Ok(QuickConnectSession::from_json(&json_map(value)))
    }

    /// `GET /QuickConnect/Connect?secret=`: current state of the request.
    /// Fails with status 404 once the request expired (Jellyfin drops them
    /// after ~10 min).
    pub async fn quick_connect_check(
        &self,
        secret: &str,
    ) -> Result<QuickConnectSession, JellyfinException> {
        let query = QueryParams::new().field("secret", secret);
        let value = self
            .request_json("GET", "/QuickConnect/Connect", query, None, false)
            .await?;
        Ok(QuickConnectSession::from_json(&json_map(value)))
    }

    /// `POST /Users/AuthenticateWithQuickConnect` once the request is
    /// authorised. Stores the token on this client.
    pub async fn authenticate_with_quick_connect(
        &mut self,
        secret: &str,
    ) -> Result<JellyfinAuthResult, JellyfinException> {
        let mut body = JellyfinJson::new();
        body.insert("Secret".to_string(), Value::String(secret.to_string()));
        let value = self
            .request_json(
                "POST",
                "/Users/AuthenticateWithQuickConnect",
                QueryParams::new(),
                Some(body),
                false,
            )
            .await?;
        let result = JellyfinAuthResult::from_json(&json_map(value));
        Ok(self.apply_auth(result))
    }

    /// Polls [`quick_connect_check`](Self::quick_connect_check) every
    /// [`QUICK_CONNECT_POLL_INTERVAL`] until the user approves the code, then
    /// signs in. Returns `Ok(None)` if `is_cancelled` turns true (checked
    /// before and after each poll); fails with [`QuickConnectError::Timeout`]
    /// after [`QUICK_CONNECT_TIMEOUT`].
    pub async fn wait_for_quick_connect(
        &mut self,
        session: &QuickConnectSession,
    ) -> Result<Option<JellyfinAuthResult>, QuickConnectError> {
        self.wait_for_quick_connect_with(
            session,
            QUICK_CONNECT_POLL_INTERVAL,
            QUICK_CONNECT_TIMEOUT,
            None,
        )
        .await
    }

    /// [`wait_for_quick_connect`](Self::wait_for_quick_connect) with an
    /// explicit poll interval, timeout and cancellation callback.
    pub async fn wait_for_quick_connect_with(
        &mut self,
        session: &QuickConnectSession,
        interval: Duration,
        timeout: Duration,
        is_cancelled: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<Option<JellyfinAuthResult>, QuickConnectError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if is_cancelled.is_some_and(|cancelled| cancelled()) {
                return Ok(None);
            }
            let state = self.quick_connect_check(&session.secret).await?;
            if is_cancelled.is_some_and(|cancelled| cancelled()) {
                return Ok(None);
            }
            if state.authenticated {
                let result = self
                    .authenticate_with_quick_connect(&session.secret)
                    .await?;
                return Ok(Some(result));
            }
            if tokio::time::Instant::now() > deadline {
                return Err(QuickConnectError::Timeout {
                    message: "Quick Connect code was not approved".to_string(),
                    timeout,
                });
            }
            tokio::time::sleep(interval).await;
        }
    }

    /// `POST /Users/AuthenticateByName`. Stores the token on this client.
    /// Wrong credentials give a [`JellyfinException`] with status 401.
    pub async fn authenticate_by_name(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<JellyfinAuthResult, JellyfinException> {
        let mut body = JellyfinJson::new();
        body.insert("Username".to_string(), Value::String(username.to_string()));
        body.insert("Pw".to_string(), Value::String(password.to_string()));
        let value = self
            .request_json(
                "POST",
                "/Users/AuthenticateByName",
                QueryParams::new(),
                Some(body),
                false,
            )
            .await?;
        let result = JellyfinAuthResult::from_json(&json_map(value));
        Ok(self.apply_auth(result))
    }

    /// `GET /Users/Me`: the token's user. Also sets `user_id`.
    pub async fn current_user(&mut self) -> Result<JellyfinUser, JellyfinException> {
        let value = self
            .request_json("GET", "/Users/Me", QueryParams::new(), None, true)
            .await?;
        let user = JellyfinUser::from_json(&json_map(value));
        self.user_id = Some(user.id.clone());
        Ok(user)
    }

    /// Checks a saved token: the user, or `None` when the server says 401
    /// (expired or revoked; sign in again). Other failures are errors, so an
    /// offline server does not look like a logout.
    pub async fn validate_token(&mut self) -> Result<Option<JellyfinUser>, JellyfinException> {
        match self.current_user().await {
            Ok(user) => Ok(Some(user)),
            Err(error) if error.is_unauthorized() => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// `POST /Sessions/Logout`: revokes the token server-side, then forgets
    /// it.
    pub async fn logout(&mut self) -> Result<(), JellyfinException> {
        let result = self
            .request_json("POST", "/Sessions/Logout", QueryParams::new(), None, true)
            .await;
        self.access_token = None;
        self.user_id = None;
        result.map(|_| ())
    }

    fn apply_auth(&mut self, result: JellyfinAuthResult) -> JellyfinAuthResult {
        self.access_token = Some(result.access_token.clone());
        self.user_id = Some(result.user.id.clone());
        result
    }

    // -------------------------------------------------------------- browsing

    /// The user's libraries (`GET /UserViews`). `JellyfinItem.collection_type`
    /// tells movies / tvshows / homevideos / ... apart.
    pub async fn user_views(&self) -> Result<Vec<JellyfinItem>, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new().field("userId", uid.as_str());
        let value = self
            .request_json("GET", "/UserViews", query, None, true)
            .await?;
        Ok(JellyfinItemPage::from_json(&json_map(value)).items)
    }

    /// Continue Watching: videos with a resume position, most recent first.
    pub async fn resume(
        &self,
        limit: i64,
        parent_id: Option<&str>,
    ) -> Result<Vec<JellyfinItem>, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new()
            .field("userId", uid.as_str())
            .field("mediaTypes", "Video")
            .field("limit", limit)
            .opt("parentId", parent_id)
            .field("fields", Self::LIST_FIELDS);
        let query = Self::add_image_params(query);
        let value = self
            .request_json("GET", "/UserItems/Resume", query, None, true)
            .await?;
        Ok(JellyfinItemPage::from_json(&json_map(value)).items)
    }

    /// Next Up: per series, the first unwatched episode after the last
    /// watched one. Not "the episode after X": use
    /// [`next_episode`](Self::next_episode) for that. `enable_resumable`
    /// false leaves out episodes already in [`resume`](Self::resume).
    pub async fn next_up(
        &self,
        limit: i64,
        series_id: Option<&str>,
        parent_id: Option<&str>,
        enable_resumable: bool,
    ) -> Result<Vec<JellyfinItem>, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new()
            .field("userId", uid.as_str())
            .field("limit", limit)
            .opt("seriesId", series_id)
            .opt("parentId", parent_id)
            .field("enableResumable", enable_resumable)
            .field("fields", Self::LIST_FIELDS);
        let query = Self::add_image_params(query);
        let value = self
            .request_json("GET", "/Shows/NextUp", query, None, true)
            .await?;
        Ok(JellyfinItemPage::from_json(&json_map(value)).items)
    }

    /// Recently added in one library. Episodes are grouped into their series
    /// (as the web UI shows them) unless `group_items` is false.
    pub async fn latest(
        &self,
        parent_id: &str,
        limit: i64,
        group_items: bool,
    ) -> Result<Vec<JellyfinItem>, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new()
            .field("userId", uid.as_str())
            .field("parentId", parent_id)
            .field("limit", limit)
            .field("groupItems", group_items)
            .field("fields", Self::LIST_FIELDS);
        let query = Self::add_image_params(query);
        let value = self
            .request_json("GET", "/Items/Latest", query, None, true)
            .await?;
        let mut items = Vec::new();
        if let Value::Array(entries) = value {
            for entry in entries {
                if let Value::Object(map) = entry {
                    items.push(JellyfinItem::from_json(&map));
                }
            }
        }
        Ok(items)
    }

    /// Episodes and movies the user finished, most recently played first
    /// (`JellyfinUserData.last_played_date` set): when each series was last
    /// watched, which [`resume`](Self::resume) and [`next_up`](Self::next_up)
    /// do not tell for fully played episodes.
    pub async fn recently_played(
        &self,
        limit: i64,
    ) -> Result<Vec<JellyfinItem>, JellyfinException> {
        let query = JellyfinItemQuery {
            include_item_types: vec![
                JellyfinItemType::EPISODE.to_string(),
                JellyfinItemType::MOVIE.to_string(),
            ],
            recursive: true,
            filters: vec![JellyfinFilter::IS_PLAYED.to_string()],
            sort_by: vec![JellyfinSortBy::DATE_PLAYED.to_string()],
            descending: true,
            limit: Some(limit),
            ..JellyfinItemQuery::default()
        };
        Ok(self.items(&query).await?.items)
    }

    /// A page of library items; see [`JellyfinItemQuery`].
    pub async fn items(
        &self,
        q: &JellyfinItemQuery,
    ) -> Result<JellyfinItemPage, JellyfinException> {
        self.items_with_fields(q, Self::LIST_FIELDS).await
    }

    /// Fetch stream metadata without making one detail request per item.
    pub async fn items_with_streams(
        &self,
        q: &JellyfinItemQuery,
    ) -> Result<JellyfinItemPage, JellyfinException> {
        self.items_with_fields(q, "MediaStreams").await
    }

    async fn items_with_fields(
        &self,
        q: &JellyfinItemQuery,
        fields: &str,
    ) -> Result<JellyfinItemPage, JellyfinException> {
        let uid = self.uid()?;
        let mut query = QueryParams::new().field("userId", uid.as_str());
        query = query.opt("parentId", q.parent_id.as_deref());
        if !q.include_item_types.is_empty() {
            query = query.field("includeItemTypes", q.include_item_types.join(","));
        }
        query = query.field("recursive", q.recursive);
        if let Some(term) = q.search_term.as_deref().filter(|term| !term.is_empty()) {
            query = query.field("searchTerm", term);
        }
        if !q.sort_by.is_empty() {
            query = query.field("sortBy", q.sort_by.join(","));
        }
        query = query.field(
            "sortOrder",
            if q.descending {
                "Descending"
            } else {
                "Ascending"
            },
        );
        if !q.filters.is_empty() {
            query = query.field("filters", q.filters.join(","));
        }
        query = query.field("startIndex", q.start_index);
        query = query.opt("limit", q.limit);
        query = query.field("enableTotalRecordCount", "true");
        query = query.field("fields", fields);
        query = Self::add_image_params(query);

        let value = self
            .request_json("GET", "/Items", query, None, true)
            .await?;
        let mut map = json_map(value);
        // Jellyfin echoes StartIndex; older servers omit it.
        map.insert("StartIndex".to_string(), serde_json::json!(q.start_index));
        Ok(JellyfinItemPage::from_json(&map))
    }

    /// Search movies, series and episodes by name across all libraries.
    pub async fn search(
        &self,
        term: &str,
        limit: i64,
        types: &[&str],
    ) -> Result<Vec<JellyfinItem>, JellyfinException> {
        let query = JellyfinItemQuery {
            search_term: Some(term.to_string()),
            recursive: true,
            include_item_types: types.iter().map(|t| t.to_string()).collect(),
            limit: Some(limit),
            ..JellyfinItemQuery::default()
        };
        Ok(self.items(&query).await?.items)
    }

    /// Full item (detail page): overview, user data, media sources/streams.
    pub async fn item(&self, item_id: &str) -> Result<JellyfinItem, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new().field("userId", uid.as_str());
        let path = format!("/Items/{item_id}");
        let value = self.request_json("GET", &path, query, None, true).await?;
        Ok(JellyfinItem::from_json(&json_map(value)))
    }

    /// Seasons of a series, with user data (played, unplayed count).
    pub async fn seasons(&self, series_id: &str) -> Result<Vec<JellyfinItem>, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new()
            .field("userId", uid.as_str())
            .field("enableUserData", "true")
            .field("fields", Self::LIST_FIELDS);
        let query = Self::add_image_params(query);
        let path = format!("/Shows/{series_id}/Seasons");
        let value = self.request_json("GET", &path, query, None, true).await?;
        Ok(JellyfinItemPage::from_json(&json_map(value)).items)
    }

    /// Episodes of a series in airing order (all seasons, or one `season_id`),
    /// with user data. Missing (virtual) episodes are left out. Pass
    /// `with_media_streams` to get each episode's tracks in the same call.
    pub async fn episodes(
        &self,
        series_id: &str,
        season_id: Option<&str>,
        with_media_streams: bool,
    ) -> Result<Vec<JellyfinItem>, JellyfinException> {
        let uid = self.uid()?;
        let fields = if with_media_streams {
            format!("{},MediaStreams", Self::LIST_FIELDS)
        } else {
            Self::LIST_FIELDS.to_string()
        };
        let query = QueryParams::new()
            .field("userId", uid.as_str())
            .opt("seasonId", season_id)
            .field("isMissing", "false")
            .field("enableUserData", "true")
            .field("fields", fields);
        let query = Self::add_image_params(query);
        let path = format!("/Shows/{series_id}/Episodes");
        let value = self.request_json("GET", &path, query, None, true).await?;
        Ok(JellyfinItemPage::from_json(&json_map(value)).items)
    }

    /// The episode after `episode` in its series (crossing seasons), or
    /// `None` for the last one. See [`episode_after`] for the rule.
    pub async fn next_episode(
        &self,
        episode: &JellyfinItem,
        with_media_streams: bool,
    ) -> Result<Option<JellyfinItem>, JellyfinException> {
        let Some(series_id) = episode.series_id.as_deref() else {
            return Ok(None);
        };
        let list = self.episodes(series_id, None, with_media_streams).await?;
        Ok(episode_after(&list, &episode.id))
    }

    /// The episodes before and after `episode` in its series (one
    /// `/Shows/{id}/Episodes` call; see [`episode_before`] /
    /// [`episode_after`]).
    pub async fn adjacent_episodes(
        &self,
        episode: &JellyfinItem,
    ) -> Result<AdjacentEpisodes, JellyfinException> {
        let Some(series_id) = episode.series_id.as_deref() else {
            return Ok(AdjacentEpisodes {
                previous: None,
                next: None,
            });
        };
        let list = self.episodes(series_id, None, false).await?;
        Ok(AdjacentEpisodes {
            previous: episode_before(&list, &episode.id),
            next: episode_after(&list, &episode.id),
        })
    }

    // -------------------------------------------------------------- images

    /// Image URL for caching and display. Images need no token on Jellyfin,
    /// so this URL is safe to share. `tag` makes the URL change when the image
    /// does; `max_width` / `max_height` let the server scale down.
    pub fn image_url(
        &self,
        image: &JellyfinImageRef,
        max_width: Option<i64>,
        max_height: Option<i64>,
        quality: i64,
    ) -> Result<Url, JellyfinException> {
        let index = if image.image_type == JellyfinImageType::Backdrop {
            format!("/{}", image.index)
        } else {
            String::new()
        };
        let path = format!(
            "/Items/{}/Images/{}{}",
            image.item_id,
            image.image_type.api_name(),
            index
        );
        let query = QueryParams::new()
            .field("tag", image.tag.as_str())
            .opt("maxWidth", max_width)
            .opt("maxHeight", max_height)
            .field("quality", quality);
        self.build_uri(&path, &query)
    }

    /// User avatar URL, or `None` if the user has none.
    pub fn user_image_url(
        &self,
        user: &JellyfinUser,
        max_width: i64,
    ) -> Result<Option<Url>, JellyfinException> {
        let Some(tag) = user.primary_image_tag.as_deref() else {
            return Ok(None);
        };
        let path = format!("/Users/{}/Images/Primary", user.id);
        let query = QueryParams::new()
            .field("tag", tag)
            .field("maxWidth", max_width);
        let url = self.build_uri(&path, &query)?;
        Ok(Some(url))
    }

    // ------------------------------------------------------------ playback

    /// `POST /Items/{id}/PlaybackInfo` asking for direct play only. The
    /// `JellyfinPlaybackInfo.play_session_id` ties the progress reports
    /// together; pick the source with `primary_source`.
    pub async fn playback_info(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
    ) -> Result<JellyfinPlaybackInfo, JellyfinException> {
        let uid = self.uid()?;
        let mut query = QueryParams::new().field("userId", uid.as_str());
        let mut body = JellyfinJson::new();
        body.insert("UserId".to_string(), Value::String(uid.clone()));
        if let Some(source_id) = media_source_id {
            query = query.field("mediaSourceId", source_id);
            body.insert(
                "MediaSourceId".to_string(),
                Value::String(source_id.to_string()),
            );
        }
        body.insert("EnableDirectPlay".to_string(), Value::Bool(true));
        body.insert("EnableDirectStream".to_string(), Value::Bool(true));
        body.insert("EnableTranscoding".to_string(), Value::Bool(false));
        let path = format!("/Items/{item_id}/PlaybackInfo");
        let value = self
            .request_json("POST", &path, query, Some(body), true)
            .await?;
        Ok(JellyfinPlaybackInfo::from_json(&json_map(value)))
    }

    /// The original file, byte-range capable (206), for mpv:
    /// `/Videos/{id}/stream?static=true&mediaSourceId=...&api_key=TOKEN`.
    /// The token is in the URL, so do not log or share it; mpv can instead
    /// take [`shareable_stream_url`](Self::shareable_stream_url) plus
    /// [`auth_headers`](Self::auth_headers) as http-header-fields.
    pub fn stream_url(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
    ) -> Result<Url, JellyfinException> {
        let shareable = self.shareable_stream_url(item_id, media_source_id)?;
        self.authorize_url(&shareable)
    }

    /// Same as [`stream_url`](Self::stream_url) without credentials: safe to
    /// send to other viewers or the sync server, each of which adds its own
    /// ([`authorize_url`](Self::authorize_url)).
    pub fn shareable_stream_url(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
    ) -> Result<Url, JellyfinException> {
        let query = QueryParams::new()
            .field("static", "true")
            .field("mediaSourceId", media_source_id.unwrap_or(item_id));
        self.build_uri(&format!("/Videos/{item_id}/stream"), &query)
    }

    /// `url` plus this client's token as `api_key` (replacing any present).
    pub fn authorize_url(&self, url: &Url) -> Result<Url, JellyfinException> {
        let Some(token) = self.access_token.as_deref() else {
            return Err(JellyfinException::new("not signed in", Some(401)));
        };
        let mut pairs: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| key != "api_key")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        pairs.push(("api_key".to_string(), token.to_string()));
        let mut out = url.clone();
        out.set_query(None);
        {
            let mut query = out.query_pairs_mut();
            for (key, value) in pairs {
                query.append_pair(&key, &value);
            }
        }
        Ok(out)
    }

    /// Headers that authenticate a request without a token in the URL.
    pub fn auth_headers(&self) -> HashMap<String, String> {
        let mut headers = HashMap::new();
        headers.insert(
            "Authorization".to_string(),
            self.client_info
                .authorization_header(self.access_token.as_deref()),
        );
        headers
    }

    /// `GET /MediaSegments/{itemId}` (Jellyfin 10.10+): the item's intro,
    /// outro, recap, preview and commercial ranges, in start order. Empty
    /// when no segment provider has marked it, and on servers without the
    /// endpoint (404).
    pub async fn media_segments(
        &self,
        item_id: &str,
    ) -> Result<Vec<JellyfinMediaSegment>, JellyfinException> {
        let path = format!("/MediaSegments/{item_id}");
        let value = match self
            .request_json("GET", &path, QueryParams::new(), None, true)
            .await
        {
            Ok(value) => value,
            Err(error) if error.status_code == Some(404) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let map = json_map(value);
        let mut segments = Vec::new();
        if let Some(Value::Array(items)) = map.get("Items") {
            for entry in items {
                if let Value::Object(segment) = entry {
                    segments.push(JellyfinMediaSegment::from_json(segment));
                }
            }
        }
        segments.sort_by(|a, b| a.start_ticks.cmp(&b.start_ticks));
        Ok(segments)
    }

    // ------------------------------------------------------------ progress

    /// `POST /Sessions/Playing`: playback started (Jellyfin shows the session
    /// as playing and starts tracking the item).
    pub async fn report_playback_start(
        &self,
        report: &JellyfinPlaybackReport,
    ) -> Result<(), JellyfinException> {
        self.report("POST", "/Sessions/Playing", report.to_progress_json())
            .await
    }

    /// `POST /Sessions/Playing/Progress`: position, pause state and tracks.
    pub async fn report_playback_progress(
        &self,
        report: &JellyfinPlaybackReport,
    ) -> Result<(), JellyfinException> {
        self.report(
            "POST",
            "/Sessions/Playing/Progress",
            report.to_progress_json(),
        )
        .await
    }

    /// `POST /Sessions/Playing/Stopped`: ends the session. The server then
    /// marks the item played if the position is past its "max resume" share,
    /// keeps it as a resume point in between, and clears the position below
    /// it. Without a position it marks the item played and clears the
    /// position.
    pub async fn report_playback_stopped(
        &self,
        report: &JellyfinPlaybackReport,
    ) -> Result<(), JellyfinException> {
        self.report(
            "POST",
            "/Sessions/Playing/Stopped",
            report.to_stopped_json(),
        )
        .await
    }

    async fn report(
        &self,
        method: &str,
        path: &str,
        body: JellyfinJson,
    ) -> Result<(), JellyfinException> {
        self.request_json(method, path, QueryParams::new(), Some(body), true)
            .await?;
        Ok(())
    }

    /// The user's state for one item.
    pub async fn user_data(&self, item_id: &str) -> Result<JellyfinUserData, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new().field("userId", uid.as_str());
        let path = format!("/UserItems/{item_id}/UserData");
        let value = self.request_json("GET", &path, query, None, true).await?;
        Ok(JellyfinUserData::from_json(&json_map(value)))
    }

    /// Marks an item (or a whole season/series) watched.
    pub async fn mark_played(&self, item_id: &str) -> Result<JellyfinUserData, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new().field("userId", uid.as_str());
        let path = format!("/UserPlayedItems/{item_id}");
        let value = self.request_json("POST", &path, query, None, true).await?;
        Ok(JellyfinUserData::from_json(&json_map(value)))
    }

    /// Marks an item unwatched. This also resets play count, last played date
    /// and resume position.
    pub async fn mark_unplayed(
        &self,
        item_id: &str,
    ) -> Result<JellyfinUserData, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new().field("userId", uid.as_str());
        let path = format!("/UserPlayedItems/{item_id}");
        let value = self
            .request_json("DELETE", &path, query, None, true)
            .await?;
        Ok(JellyfinUserData::from_json(&json_map(value)))
    }

    /// Marks an item as a favorite (`POST /UserFavoriteItems/{itemId}`).
    pub async fn mark_favorite(
        &self,
        item_id: &str,
    ) -> Result<JellyfinUserData, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new().field("userId", uid.as_str());
        let path = format!("/UserFavoriteItems/{item_id}");
        let value = self.request_json("POST", &path, query, None, true).await?;
        Ok(JellyfinUserData::from_json(&json_map(value)))
    }

    /// Removes an item from favorites (`DELETE /UserFavoriteItems/{itemId}`).
    pub async fn mark_unfavorite(
        &self,
        item_id: &str,
    ) -> Result<JellyfinUserData, JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new().field("userId", uid.as_str());
        let path = format!("/UserFavoriteItems/{item_id}");
        let value = self
            .request_json("DELETE", &path, query, None, true)
            .await?;
        Ok(JellyfinUserData::from_json(&json_map(value)))
    }

    /// Sets the resume position without a playback session.
    pub async fn set_resume_position(
        &self,
        item_id: &str,
        position_ticks: i64,
    ) -> Result<(), JellyfinException> {
        let uid = self.uid()?;
        let query = QueryParams::new().field("userId", uid.as_str());
        let mut body = JellyfinJson::new();
        body.insert(
            "PlaybackPositionTicks".to_string(),
            Value::from(position_ticks),
        );
        let path = format!("/UserItems/{item_id}/UserData");
        self.request_json("POST", &path, query, Some(body), true)
            .await?;
        Ok(())
    }

    /// Removes the item from Continue Watching.
    pub async fn clear_resume_position(&self, item_id: &str) -> Result<(), JellyfinException> {
        self.set_resume_position(item_id, 0).await
    }

    // ------------------------------------------------------------- plumbing

    fn uid(&self) -> Result<String, JellyfinException> {
        self.user_id
            .clone()
            .ok_or_else(|| JellyfinException::new("not signed in", Some(401)))
    }

    fn add_image_params(mut query: QueryParams) -> QueryParams {
        for (key, value) in Self::IMAGE_PARAMS {
            query = query.field(key, value);
        }
        query
    }

    fn build_uri(&self, path: &str, query: &QueryParams) -> Result<Url, JellyfinException> {
        let mut url = Url::parse(&format!("{}{}", self.base_url, path))
            .map_err(|e| JellyfinException::new(format!("{path}: {e}"), None))?;
        if !query.pairs.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in &query.pairs {
                pairs.append_pair(key, value);
            }
        }
        Ok(url)
    }

    async fn request_json(
        &self,
        method: &str,
        path: &str,
        query: QueryParams,
        body: Option<JellyfinJson>,
        auth: bool,
    ) -> Result<Value, JellyfinException> {
        let uri = self.build_uri(path, &query)?;
        let mut headers = HashMap::new();
        headers.insert(
            "Authorization".to_string(),
            self.client_info.authorization_header(if auth {
                self.access_token.as_deref()
            } else {
                None
            }),
        );
        headers.insert("Accept".to_string(), "application/json".to_string());

        let body_text = match body {
            Some(map) => Some(
                serde_json::to_string(&map)
                    .map_err(|e| JellyfinException::new(format!("{method} {path}: {e}"), None))?,
            ),
            None => None,
        };
        let http = self.http();
        let response = http
            .send(method, &uri, &headers, body_text.as_deref())
            .await?;
        if !response.ok() {
            let detail: String = response.body.chars().take(200).collect();
            let message = format!("{method} {path} -> {} {detail}", response.status_code);
            return Err(JellyfinException::new(
                message.trim(),
                Some(response.status_code),
            ));
        }
        if response.body.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str::<Value>(&response.body).map_err(|_| {
            JellyfinException::new(
                format!("{method} {path}: response is not JSON"),
                Some(response.status_code),
            )
        })
    }
}

/// The successor of `episode_id` in `episodes` (a series' episode list in
/// airing order, as `/Shows/{id}/Episodes` returns it), crossing seasons.
/// Other copies of the same episode (same season and episode number, e.g.
/// two files of one episode) are skipped. `None` when `episode_id` is last or
/// not in the list.
pub fn episode_after(episodes: &[JellyfinItem], episode_id: &str) -> Option<JellyfinItem> {
    let at = episodes.iter().position(|e| e.id == episode_id)?;
    let current = &episodes[at];
    for episode in &episodes[at + 1..] {
        let same_episode = current.index_number.is_some()
            && episode.index_number == current.index_number
            && episode.parent_index_number == current.parent_index_number;
        if !same_episode {
            return Some(episode.clone());
        }
    }
    None
}

/// The predecessor of `episode_id` in `episodes`, the mirror of
/// [`episode_after`]: crossing seasons, skipping other copies of the same
/// episode. `None` when it is first or not in the list.
pub fn episode_before(episodes: &[JellyfinItem], episode_id: &str) -> Option<JellyfinItem> {
    let at = episodes.iter().position(|e| e.id == episode_id)?;
    let current = &episodes[at];
    for episode in episodes[..at].iter().rev() {
        let same_episode = current.index_number.is_some()
            && episode.index_number == current.index_number
            && episode.parent_index_number == current.parent_index_number;
        if !same_episode {
            return Some(episode.clone());
        }
    }
    None
}

fn json_map(value: Value) -> JellyfinJson {
    match value {
        Value::Object(map) => map,
        _ => JellyfinJson::new(),
    }
}

fn default_http() -> Arc<dyn JellyfinHttp> {
    Arc::new(IoJellyfinHttp::new())
}
