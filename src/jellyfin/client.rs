//! Blocking Jellyfin REST client on ureq 3 (rustls + webpki-roots —
//! the feature posture of `src/media/source.rs` and
//! `docs/notes/2026-12-16-rust-libs-net.md`), plus the worker-thread
//! service the app talks to. A port of Dart
//! `packages/core/lib/src/jellyfin/client.dart` call shapes and
//! `http.dart` transport behaviour:
//!
//! - Every request carries `Authorization: MediaBrowser Client=...,
//!   Device=..., DeviceId=..., Version=...` (+ `Token=...` when
//!   signed in) and `Accept: application/json` (client.dart:620-628);
//!   unauthenticated calls still send the four client fields with no
//!   token (client_info.dart:1-10 — Jellyfin 10.11 rejects a 400 on
//!   sign-in without them).
//! - A POST always carries a Content-Length, even an empty one
//!   (http.dart:61-68: Jellyfin behind nginx 400s a body-less POST
//!   without one).
//! - Failures are `JellyfinException`s in Dart's words: HTTP errors
//!   `'<METHOD> <path> -> <status> <body…>'` (body cut at 200 chars,
//!   client.dart:630-632), non-JSON `'<METHOD> <path>: response is
//!   not JSON'`, network errors `'<METHOD> <path>: <error>'`
//!   (http.dart:73), and `'not signed in'` with status 401 for
//!   token/user-scoped calls made anonymously.
//! - Timeouts default to 20 s per stage (http.dart:48); the worker
//!   jobs tighten them per Dart call sites (probe 6 s
//!   session_media.dart:81, resolve 15 s :254, reports 10 s
//!   progress.dart:204).
//!
//! TLS policy — mirrors Dart exactly, by evidence: Dart's transport
//! is a plain `HttpClient()` (http.dart:49) with no `SecurityContext`
//! override and no `onBadCertificate` callback anywhere in the
//! Jellyfin or desktop-session code (searched 2026-12-17), i.e.
//! system-root verification with hostname checks, self-signed
//! certificates rejected. This client does the same with ureq's
//! rustls + webpki-roots stack: a user-entered server with a
//! self-signed cert fails the same way it does in the Flutter app.
//! No danger-accept mode is offered; the tradeoff is that LAN
//! self-signed Jellyfin servers need a real certificate (or http),
//! in both apps alike.

use std::collections::HashMap;
use std::io::Read as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use rune::Waker;
use serde_json::{Map as JsonMap, Value};
use starsync_core::jellyfin::links::{encode_query_component, normalize_server_url};
use starsync_core::jellyfin::{filter, item_type, sort_by};
use starsync_core::{
    AuthResult, ImageRef, ImageType, ItemPage, ItemQuery, JellyfinClientInfo, JellyfinItem, JellyfinUser,
    MediaSegment, MediaSource, PlaybackInfo, PlaybackReport, QuickConnectSession, ServerInfo, UserData,
    episode_after, episode_before,
};

use super::progress::ReportKind;

/// Fields requested for list items (client.dart:185-186).
pub const LIST_FIELDS: &str =
    "PrimaryImageAspectRatio,Overview,ChildCount,RecursiveItemCount,DateCreated,ProviderIds";
/// Image params on list calls (client.dart:187-190).
const IMAGE_PARAMS: &[(&str, &str)] = &[
    ("enableImageTypes", "Primary,Backdrop,Thumb,Logo"),
    ("imageTypeLimit", "1"),
];

/// A failed Jellyfin request (Dart `JellyfinException`, http.dart:7-17).
/// `status` is `None` for network errors. The message never carries
/// the access token (tokens ride the Authorization header and the
/// `api_key` stream parameter, neither of which is logged here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JellyfinError {
    pub message: String,
    pub status: Option<u16>,
}

impl JellyfinError {
    pub fn new(message: impl Into<String>, status: Option<u16>) -> Self {
        Self {
            message: message.into(),
            status,
        }
    }

    pub fn not_signed_in() -> Self {
        Self::new("not signed in", Some(401))
    }

    /// 401: the token is missing, expired or was revoked.
    pub fn is_unauthorized(&self) -> bool {
        self.status == Some(401)
    }
}

impl std::fmt::Display for JellyfinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "JellyfinException {status}: {}", self.message),
            None => write!(f, "JellyfinException: {}", self.message),
        }
    }
}

impl std::error::Error for JellyfinError {}

type JResult<T> = Result<T, JellyfinError>;

// Room references and server metadata are data, never URL syntax.
// Dot segments can be normalized even when percent-encoded.
fn path_id(id: &str) -> JResult<String> {
    if matches!(id, "" | "." | "..") {
        return Err(JellyfinError::new("invalid Jellyfin ID", None));
    }
    Ok(encode_query_component(id).replace('+', "%20"))
}

fn agent_with_timeout(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(timeout))
        .timeout_send_request(Some(timeout))
        .timeout_recv_response(Some(timeout))
        .timeout_recv_body(Some(timeout))
        .max_redirects(5)
        .http_status_as_error(false)
        .user_agent("Starsync/0.1")
        .build()
        .new_agent()
}

// Create the pool on the first HTTP request. Building image URLs on the UI
// thread does not initialize a transport. Short-lived schedule and artwork
// workers share connections, with credentials and timeouts set per request.
static REST_AGENT: std::sync::LazyLock<ureq::Agent> =
    std::sync::LazyLock::new(|| agent_with_timeout(Duration::from_secs(20)));

/// Jellyfin REST client for one server and (once signed in) one user
/// (client.dart:176-199). Synchronous: callers run it on worker
/// threads (see [`JellyfinService`]); the browse API is ready for the
/// library-shell slice to consume the same way.
pub struct JellyfinClient {
    /// Normalised server base URL, no trailing slash.
    pub base_url: String,
    pub client_info: JellyfinClientInfo,
    pub access_token: Option<String>,
    pub user_id: Option<String>,
    timeout: Duration,
}

impl JellyfinClient {
    pub fn new(base_url: &str, client_info: JellyfinClientInfo) -> Self {
        Self::with_auth(base_url, client_info, None, None, Duration::from_secs(20))
    }

    pub fn with_auth(
        base_url: &str,
        client_info: JellyfinClientInfo,
        access_token: Option<String>,
        user_id: Option<String>,
        timeout: Duration,
    ) -> Self {
        let base = normalize_server_url(base_url)
            .unwrap_or_else(|| base_url.trim_end_matches('/').to_owned());
        Self {
            base_url: base,
            client_info,
            access_token,
            user_id,
            timeout,
        }
    }

    pub fn is_authenticated(&self) -> bool {
        self.access_token.is_some() && self.user_id.is_some()
    }

    fn uid(&self) -> JResult<&str> {
        self.user_id.as_deref().ok_or_else(JellyfinError::not_signed_in)
    }

    fn build_url(&self, path: &str, query: &[(String, String)]) -> String {
        let mut url = format!("{}{}", self.base_url, path);
        if !query.is_empty() {
            let encoded: Vec<String> = query
                .iter()
                .map(|(k, v)| format!("{}={}", encode_query_component(k), encode_query_component(v)))
                .collect();
            url.push('?');
            url.push_str(&encoded.join("&"));
        }
        url
    }

    /// One JSON request (client.dart `_json`, :612-640).
    fn timed<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        request.config()
            .timeout_connect(Some(self.timeout))
            .timeout_send_request(Some(self.timeout))
            .timeout_recv_response(Some(self.timeout))
            .timeout_recv_body(Some(self.timeout))
            .build()
    }

    fn request_json(
        &self,
        method: &str,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
        auth: bool,
    ) -> JResult<Value> {
        let url = self.build_url(path, query);
        let authorization = self.client_info.authorization_header(if auth {
            self.access_token.as_deref()
        } else {
            None
        });
        let body_text = body.map(|b| serde_json::to_string(b).unwrap_or_default());
        let result = match method {
            "GET" => self.timed(REST_AGENT.get(&url))
                .header("Authorization", &authorization)
                .header("Accept", "application/json")
                .call(),
            "POST" => self.timed(REST_AGENT.post(&url))
                .header("Authorization", &authorization)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                // Always a body, even empty: Content-Length rides
                // along (http.dart:65-68).
                .send(body_text.as_deref().unwrap_or("")),
            "DELETE" => self.timed(REST_AGENT.delete(&url))
                .header("Authorization", &authorization)
                .header("Accept", "application/json")
                .call(),
            other => {
                return Err(JellyfinError::new(format!("{other} {path}: unsupported method"), None));
            }
        };
        let mut resp = result.map_err(|e| JellyfinError::new(format!("{method} {path}: {e}"), None))?;
        let status = resp.status().as_u16();
        // A failed or oversized read must never look like an empty success.
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(16 * 1024 * 1024)
            .read_to_vec()
            .map_err(|e| JellyfinError::new(format!("{method} {path}: response body: {e}"), Some(status)))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if !(200..300).contains(&status) {
            let detail: String = text.chars().take(200).collect();
            let message = format!("{method} {path} -> {status} {detail}");
            return Err(JellyfinError::new(message.trim(), Some(status)));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .map_err(|_| JellyfinError::new(format!("{method} {path}: response is not JSON"), Some(status)))
    }

    fn get_map(
        &self,
        method: &str,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
        auth: bool,
    ) -> JResult<JsonMap<String, Value>> {
        let value = self.request_json(method, path, query, body, auth)?;
        Ok(match value {
            Value::Object(map) => map,
            _ => JsonMap::new(),
        })
    }

    fn apply_auth(&mut self, result: AuthResult) -> AuthResult {
        self.access_token = Some(result.access_token.clone());
        self.user_id = Some(result.user.id.clone());
        result
    }

    // ------------------------------------------------------------- server

    /// `GET /System/Info/Public` (no auth) (client.dart:209-210).
    pub fn public_info(&self) -> JResult<ServerInfo> {
        Ok(ServerInfo::from_json(
            &self.get_map("GET", "/System/Info/Public", &[], None, false)?,
        ))
    }

    // --------------------------------------------------------------- auth

    /// Whether the server has Quick Connect turned on
    /// (client.dart:215-216).
    pub fn quick_connect_enabled(&self) -> JResult<bool> {
        Ok(self.request_json("GET", "/QuickConnect/Enabled", &[], None, false)? == Value::Bool(true))
    }

    /// `POST /QuickConnect/Initiate` (client.dart:222-223).
    pub fn quick_connect_initiate(&mut self) -> JResult<QuickConnectSession> {
        Ok(QuickConnectSession::from_json(
            &self.get_map("POST", "/QuickConnect/Initiate", &[], None, false)?,
        ))
    }

    /// `GET /QuickConnect/Connect?secret=` (client.dart:227-229).
    pub fn quick_connect_check(&self, secret: &str) -> JResult<QuickConnectSession> {
        Ok(QuickConnectSession::from_json(&self.get_map(
            "GET",
            "/QuickConnect/Connect",
            &[("secret".to_owned(), secret.to_owned())],
            None,
            false,
        )?))
    }

    /// `POST /Users/AuthenticateWithQuickConnect` (client.dart:233-236).
    pub fn authenticate_with_quick_connect(&mut self, secret: &str) -> JResult<AuthResult> {
        let body = serde_json::json!({"Secret": secret});
        let result = AuthResult::from_json(
            &self.get_map("POST", "/Users/AuthenticateWithQuickConnect", &[], Some(&body), false)?,
        );
        Ok(self.apply_auth(result))
    }

    /// `POST /Users/AuthenticateByName` (client.dart:262-265). Wrong
    /// credentials give a 401 error.
    pub fn authenticate_by_name(&mut self, username: &str, password: &str) -> JResult<AuthResult> {
        let body = serde_json::json!({"Username": username, "Pw": password});
        let result = AuthResult::from_json(
            &self.get_map("POST", "/Users/AuthenticateByName", &[], Some(&body), false)?,
        );
        Ok(self.apply_auth(result))
    }

    /// `GET /Users/Me` (client.dart:268-272).
    pub fn current_user(&mut self) -> JResult<JellyfinUser> {
        let user = JellyfinUser::from_json(&self.get_map("GET", "/Users/Me", &[], None, true)?);
        self.user_id = Some(user.id.clone());
        Ok(user)
    }

    /// Checks a saved token: the user, or `None` on 401; other
    /// failures throw (client.dart:277-284).
    pub fn validate_token(&mut self) -> JResult<Option<JellyfinUser>> {
        match self.current_user() {
            Ok(user) => Ok(Some(user)),
            Err(e) if e.is_unauthorized() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `POST /Sessions/Logout`: revokes the token server-side, then
    /// forgets it locally either way (client.dart:287-294).
    pub fn logout(&mut self) -> JResult<()> {
        let result = self.request_json("POST", "/Sessions/Logout", &[], None, true);
        self.access_token = None;
        self.user_id = None;
        result.map(|_| ())
    }

    // ----------------------------------------------------------- browsing

    fn page_items(&self, value: &Value) -> Vec<JellyfinItem> {
        match value.as_object() {
            Some(map) => ItemPage::from_json(map).items,
            None => Vec::new(),
        }
    }

    /// The user's libraries (`GET /UserViews`) (client.dart:306-307).
    pub fn user_views(&self) -> JResult<Vec<JellyfinItem>> {
        let uid = self.uid()?.to_owned();
        Ok(self.page_items(&self.request_json("GET", "/UserViews", &[("userId".into(), uid)], None, true)?))
    }

    /// Continue Watching (client.dart:310-318).
    pub fn resume(&self, limit: i64, parent_id: Option<&str>) -> JResult<Vec<JellyfinItem>> {
        let uid = self.uid()?.to_owned();
        let mut query: Vec<(String, String)> = vec![
            ("userId".into(), uid),
            ("mediaTypes".into(), "Video".into()),
            ("recursive".into(), "true".into()),
            ("enableTotalRecordCount".into(), "false".into()),
            ("limit".into(), limit.to_string()),
        ];
        if let Some(parent) = parent_id {
            query.push(("parentId".into(), parent.to_owned()));
        }
        query.push(("fields".into(), LIST_FIELDS.into()));
        query.extend(IMAGE_PARAMS.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Ok(self.page_items(&self.request_json("GET", "/UserItems/Resume", &query, None, true)?))
    }

    /// Next Up (client.dart:323-337).
    pub fn next_up(
        &self,
        limit: i64,
        series_id: Option<&str>,
        parent_id: Option<&str>,
        enable_resumable: bool,
    ) -> JResult<Vec<JellyfinItem>> {
        let uid = self.uid()?.to_owned();
        let mut query: Vec<(String, String)> = vec![
            ("userId".into(), uid),
            ("limit".into(), limit.to_string()),
        ];
        if let Some(series) = series_id {
            query.push(("seriesId".into(), series.to_owned()));
        }
        if let Some(parent) = parent_id {
            query.push(("parentId".into(), parent.to_owned()));
        }
        query.push(("enableResumable".into(), enable_resumable.to_string()));
        query.push(("fields".into(), LIST_FIELDS.into()));
        query.extend(IMAGE_PARAMS.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Ok(self.page_items(&self.request_json("GET", "/Shows/NextUp", &query, None, true)?))
    }

    /// Episodes and movies the user finished, most recently played
    /// first (client.dart:360-370).
    pub fn recently_played(&self, limit: i64) -> JResult<Vec<JellyfinItem>> {
        let query = ItemQuery {
            include_item_types: vec![item_type::EPISODE.into(), item_type::MOVIE.into()],
            recursive: true,
            filters: vec![filter::IS_PLAYED.into()],
            sort_by: vec![sort_by::DATE_PLAYED.into()],
            descending: true,
            limit: Some(limit),
            ..ItemQuery::default()
        };
        Ok(self.items(&query)?.items)
    }

    /// Recently added in one library (client.dart:341-354).
    pub fn latest(&self, parent_id: &str, limit: i64, group_items: bool) -> JResult<Vec<JellyfinItem>> {
        let uid = self.uid()?.to_owned();
        let mut query: Vec<(String, String)> = vec![
            ("userId".into(), uid),
            ("parentId".into(), parent_id.to_owned()),
            ("limit".into(), limit.to_string()),
            ("groupItems".into(), group_items.to_string()),
            ("fields".into(), LIST_FIELDS.into()),
        ];
        query.extend(IMAGE_PARAMS.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let value = self.request_json("GET", "/Items/Latest", &query, None, true)?;
        Ok(match &value {
            Value::Array(list) => list
                .iter()
                .filter_map(Value::as_object)
                .map(JellyfinItem::from_json)
                .collect(),
            _ => Vec::new(),
        })
    }

    /// One bounded request supplies both Latest dates and Continue counts.
    fn series_info(&self, series_ids: &[String]) -> JResult<Vec<JellyfinItem>> {
        if series_ids.is_empty() { return Ok(Vec::new()); }
        let uid = self.uid()?.to_owned();
        let query = vec![
            ("userId".into(), uid),
            ("ids".into(), series_ids.join(",")),
            ("includeItemTypes".into(), item_type::SERIES.into()),
            ("recursive".into(), "true".into()),
            ("fields".into(), "DateCreated".into()),
            ("enableImages".into(), "false".into()),
            ("enableUserData".into(), "true".into()),
        ];
        Ok(ItemPage::from_json(&self.get_map("GET", "/Items", &query, None, true)?).items)
    }

    /// The episode's season row (unplayed count) for the Continue cards'
    /// remaining count: one bounded request per batch, memoized.
    fn seasons_info(&self, season_ids: &[String]) -> JResult<Vec<JellyfinItem>> {
        if season_ids.is_empty() { return Ok(Vec::new()); }
        let uid = self.uid()?.to_owned();
        let query = vec![
            ("userId".into(), uid),
            ("ids".into(), season_ids.join(",")),
            ("includeItemTypes".into(), item_type::SEASON.into()),
            ("enableImages".into(), "false".into()),
            ("enableUserData".into(), "true".into()),
        ];
        Ok(ItemPage::from_json(&self.get_map("GET", "/Items", &query, None, true)?).items)
    }

    /// A page of library items (client.dart:373-392).
    pub fn items(&self, q: &ItemQuery) -> JResult<ItemPage> {
        let uid = self.uid()?.to_owned();
        let mut query: Vec<(String, String)> = vec![("userId".into(), uid)];
        if let Some(parent) = &q.parent_id {
            query.push(("parentId".into(), parent.clone()));
        }
        if !q.include_item_types.is_empty() {
            query.push(("includeItemTypes".into(), q.include_item_types.join(",")));
        }
        query.push(("recursive".into(), q.recursive.to_string()));
        if let Some(term) = &q.search_term {
            if !term.is_empty() {
                query.push(("searchTerm".into(), term.clone()));
            }
        }
        if !q.sort_by.is_empty() {
            query.push(("sortBy".into(), q.sort_by.join(",")));
        }
        query.push((
            "sortOrder".into(),
            if q.descending { "Descending" } else { "Ascending" }.into(),
        ));
        if !q.filters.is_empty() {
            query.push(("filters".into(), q.filters.join(",")));
        }
        query.push(("startIndex".into(), q.start_index.to_string()));
        if let Some(limit) = q.limit {
            query.push(("limit".into(), limit.to_string()));
        }
        query.push(("enableTotalRecordCount".into(), "true".into()));
        query.push(("fields".into(), LIST_FIELDS.into()));
        query.extend(IMAGE_PARAMS.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let page = ItemPage::from_json(&self.get_map("GET", "/Items", &query, None, true)?);
        // Jellyfin echoes StartIndex; older servers omit it — the
        // query's own start wins (client.dart:389-391).
        Ok(ItemPage {
            start_index: q.start_index,
            ..page
        })
    }

    /// Every series in the user's libraries, light (client.dart:397-405).
    pub fn all_series(&self) -> JResult<Vec<JellyfinItem>> {
        let uid = self.uid()?.to_owned();
        let query = vec![
            ("userId".into(), uid),
            ("includeItemTypes".into(), item_type::SERIES.into()),
            ("recursive".into(), "true".into()),
            ("fields".into(), "ProviderIds,OriginalTitle".into()),
            ("enableImages".into(), "false".into()),
            ("enableUserData".into(), "false".into()),
        ];
        Ok(self.page_items(&self.request_json("GET", "/Items", &query, None, true)?))
    }

    /// Search movies, series and episodes by name (client.dart:408-423).
    pub fn search(&self, term: &str, limit: i64, types: &[&str]) -> JResult<Vec<JellyfinItem>> {
        let query = ItemQuery {
            search_term: Some(term.to_owned()),
            recursive: true,
            include_item_types: types.iter().map(|t| t.to_string()).collect(),
            limit: Some(limit),
            ..ItemQuery::default()
        };
        Ok(self.items(&query)?.items)
    }

    /// Full item (detail page) (client.dart:426-427).
    pub fn item(&self, item_id: &str) -> JResult<JellyfinItem> {
        self.item_map(item_id).map(|map| JellyfinItem::from_json(&map))
    }

    fn item_map(&self, item_id: &str) -> JResult<JsonMap<String, Value>> {
        let uid = self.uid()?.to_owned();
        self.get_map(
            "GET",
            &format!("/Items/{}", path_id(item_id)?),
            &[("userId".into(), uid)],
            None,
            true,
        )
    }

    /// Seasons of a series, with user data (client.dart:430-436).
    pub fn seasons(&self, series_id: &str) -> JResult<Vec<JellyfinItem>> {
        let uid = self.uid()?.to_owned();
        let mut query: Vec<(String, String)> = vec![
            ("userId".into(), uid),
            ("enableUserData".into(), "true".into()),
            ("fields".into(), LIST_FIELDS.into()),
        ];
        query.extend(IMAGE_PARAMS.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Ok(self.page_items(&self.request_json(
            "GET",
            &format!("/Shows/{}/Seasons", path_id(series_id)?),
            &query,
            None,
            true,
        )?))
    }

    /// Episodes of a series in airing order (client.dart:441-450).
    pub fn episodes(
        &self,
        series_id: &str,
        season_id: Option<&str>,
        with_media_streams: bool,
    ) -> JResult<Vec<JellyfinItem>> {
        let uid = self.uid()?.to_owned();
        let mut query: Vec<(String, String)> = vec![("userId".into(), uid)];
        if let Some(season) = season_id {
            query.push(("seasonId".into(), season.to_owned()));
        }
        query.push(("isMissing".into(), "false".into()));
        query.push(("enableUserData".into(), "true".into()));
        let fields = if with_media_streams {
            format!("{LIST_FIELDS},MediaStreams")
        } else {
            LIST_FIELDS.to_owned()
        };
        query.push(("fields".into(), fields));
        query.extend(IMAGE_PARAMS.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Ok(self.page_items(&self.request_json(
            "GET",
            &format!("/Shows/{}/Episodes", path_id(series_id)?),
            &query,
            None,
            true,
        )?))
    }

    /// The episode after [episode] in its series, or `None` for the
    /// last one (client.dart:454-459).
    pub fn next_episode(&self, episode: &JellyfinItem, with_media_streams: bool) -> JResult<Option<JellyfinItem>> {
        let Some(series_id) = &episode.series_id else {
            return Ok(None);
        };
        let list = self.episodes(series_id, None, with_media_streams)?;
        Ok(episode_after(&list, &episode.id).cloned())
    }

    /// One series request supplies both player navigation and Up next.
    fn neighbourhood(&self, episode: &JellyfinItem, ctx: &MemoCtx<'_>) -> JResult<(Option<JellyfinItem>, Vec<JellyfinItem>)> {
        let Some(series_id) = &episode.series_id else {
            return Ok((None, Vec::new()));
        };
        let list = ctx.shared_items(self, &format!("episodes:{series_id}"), |client| {
            client.episodes(series_id, None, false)
        })?;
        let previous = episode_before(&list, &episode.id).cloned();
        let mut following = Vec::new();
        let mut cursor = episode.id.as_str();
        while following.len() < 4 {
            let Some(next) = episode_after(&list, cursor) else { break };
            if next.id.is_empty() || next.id == episode.id
                || following.iter().any(|e: &JellyfinItem| e.id == next.id)
            {
                break;
            }
            cursor = &next.id;
            following.push(next.clone());
        }
        Ok((previous, following))
    }

    // -------------------------------------------------------------- images

    /// Image URL for caching and display; images need no token
    /// (client.dart:476-484).
    pub fn image_url(&self, image_ref: &ImageRef, max_width: Option<i64>, max_height: Option<i64>, quality: i64) -> String {
        Self::image_url_for(&self.base_url, image_ref, max_width, max_height, quality)
    }

    /// Build an image URL without constructing a client/agent (the
    /// view and poster requester used to create a fresh ureq Agent
    /// per card per frame; audit §3.1 point 6).
    pub fn image_url_for(
        base_url: &str,
        image_ref: &ImageRef,
        max_width: Option<i64>,
        max_height: Option<i64>,
        quality: i64,
    ) -> String {
        Self::image_url_at(&Self::image_base(base_url), image_ref, max_width, max_height, quality)
    }

    pub(crate) fn image_base(base_url: &str) -> String {
        normalize_server_url(base_url).unwrap_or_else(|| base_url.trim_end_matches('/').to_owned())
    }

    /// Build another image URL for a batch sharing a normalized image_base.
    pub(crate) fn image_url_at(
        base: &str,
        image_ref: &ImageRef,
        max_width: Option<i64>,
        max_height: Option<i64>,
        quality: i64,
    ) -> String {
        use std::fmt::Write as _;
        let Ok(item_id) = path_id(&image_ref.item_id) else {
            return String::new();
        };
        let mut url = String::with_capacity(base.len() + item_id.len() + image_ref.tag.len() + 80);
        write!(url, "{base}/Items/{item_id}/Images/{}", image_ref.image_type.api_name()).unwrap();
        if image_ref.image_type == ImageType::Backdrop {
            write!(url, "/{}", image_ref.index).unwrap();
        }
        url.push_str("?tag=");
        url.push_str(&encode_query_component(&image_ref.tag));
        if let Some(w) = max_width {
            write!(url, "&maxWidth={w}").unwrap();
        }
        if let Some(h) = max_height {
            write!(url, "&maxHeight={h}").unwrap();
        }
        write!(url, "&quality={quality}").unwrap();
        url
    }

    /// User avatar URL, or `None` if the user has none
    /// (client.dart:487-489).
    pub fn user_image_url(&self, user: &JellyfinUser) -> Option<String> {
        let tag = user.primary_image_tag.as_ref()?;
        Some(self.build_url(
            &format!("/Users/{}/Images/Primary", path_id(&user.id).ok()?),
            &[("tag".into(), tag.clone()), ("maxWidth".into(), "96".into())],
        ))
    }

    // ------------------------------------------------------------ playback

    /// `POST /Items/{id}/PlaybackInfo` asking for direct play only
    /// (client.dart:496-506).
    pub fn playback_info(&self, item_id: &str, media_source_id: Option<&str>) -> JResult<PlaybackInfo> {
        let uid = self.uid()?.to_owned();
        let mut query = vec![("userId".to_owned(), uid.clone())];
        let mut body = serde_json::json!({
            "UserId": uid,
            "EnableDirectPlay": true,
            "EnableDirectStream": true,
            "EnableTranscoding": false,
        });
        if let Some(source) = media_source_id {
            query.push(("mediaSourceId".into(), source.to_owned()));
            body["MediaSourceId"] = Value::String(source.to_owned());
        }
        Ok(PlaybackInfo::from_json(&self.get_map(
            "POST",
            &format!("/Items/{}/PlaybackInfo", path_id(item_id)?),
            &query,
            Some(&body),
            true,
        )?))
    }

    /// The original file, byte-range capable, for mpv WITHOUT the
    /// token: `/Videos/{id}/stream?static=true&mediaSourceId=...`
    /// (client.dart:517-521). Send this to the relay/server; add the
    /// token with [`Self::authorize_url`] (or [`Self::stream_url`])
    /// for our own player. The token must never be logged.
    pub fn shareable_stream_url(&self, item_id: &str, media_source_id: Option<&str>) -> JResult<String> {
        Ok(self.build_url(
            &format!("/Videos/{}/stream", path_id(item_id)?),
            &[
                ("static".into(), "true".into()),
                ("mediaSourceId".into(), media_source_id.unwrap_or(item_id).to_owned()),
            ],
        ))
    }

    /// [url] plus this client's token as `api_key` (replacing any
    /// present) (client.dart:524-528).
    pub fn authorize_url(&self, url: &str) -> JResult<String> {
        let token = self.access_token.as_deref().ok_or_else(JellyfinError::not_signed_in)?;
        let (base, query) = match url.split_once('?') {
            Some((base, query)) => (base, query),
            None => (url, ""),
        };
        let kept: Vec<&str> = query
            .split('&')
            .filter(|pair| !pair.is_empty() && pair.split('=').next() != Some("api_key"))
            .collect();
        let mut out = format!("{base}?");
        if !kept.is_empty() {
            out.push_str(&kept.join("&"));
            out.push('&');
        }
        out.push_str(&format!("api_key={}", encode_query_component(token)));
        Ok(out)
    }

    /// [`Self::shareable_stream_url`] with this client's `api_key`
    /// (client.dart:512-513). The token is in the URL: do not log or
    /// share it. (Dart's own playback passes the token in an
    /// `Authorization` http-header instead, session_media.dart:282-283;
    /// mpv's `http-header-fields` cannot carry that header's commas
    /// through mpv-session's header filter, so this port puts the
    /// token in the URL like Dart's `streamUrl` does — a documented
    /// divergence; the server sees the same authentication.)
    pub fn stream_url(&self, item_id: &str, media_source_id: Option<&str>) -> JResult<String> {
        let shareable = self.shareable_stream_url(item_id, media_source_id)?;
        self.authorize_url(&shareable)
    }

    /// Headers that authenticate a request without a token in the URL
    /// (client.dart:531-532).
    pub fn auth_headers(&self) -> Vec<(String, String)> {
        vec![(
            "Authorization".to_owned(),
            self.client_info.authorization_header(self.access_token.as_deref()),
        )]
    }

    /// `GET /MediaSegments/{itemId}` (client.dart:538-553): ranges
    /// in start order; empty on servers without the endpoint (404).
    pub fn media_segments(&self, item_id: &str) -> JResult<Vec<MediaSegment>> {
        let value = match self.request_json("GET", &format!("/MediaSegments/{}", path_id(item_id)?), &[], None, true) {
            Ok(value) => value,
            Err(e) if e.status == Some(404) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut segments: Vec<MediaSegment> = match value.as_object().and_then(|m| m.get("Items")) {
            Some(Value::Array(list)) => list
                .iter()
                .filter_map(Value::as_object)
                .map(MediaSegment::from_json)
                .collect(),
            _ => Vec::new(),
        };
        segments.sort_by_key(|s| s.start_ticks);
        Ok(segments)
    }

    // ------------------------------------------------------------ progress

    /// `POST /Sessions/Playing` (client.dart:560-561).
    pub fn report_playback_start(&self, report: &PlaybackReport) -> JResult<()> {
        self.request_json("POST", "/Sessions/Playing", &[], Some(&report.to_progress_json()), true)
            .map(|_| ())
    }

    /// `POST /Sessions/Playing/Progress` (client.dart:567-568).
    pub fn report_playback_progress(&self, report: &PlaybackReport) -> JResult<()> {
        self.request_json("POST", "/Sessions/Playing/Progress", &[], Some(&report.to_progress_json()), true)
            .map(|_| ())
    }

    /// `POST /Sessions/Playing/Stopped` (client.dart:575-576).
    pub fn report_playback_stopped(&self, report: &PlaybackReport) -> JResult<()> {
        self.request_json("POST", "/Sessions/Playing/Stopped", &[], Some(&report.to_stopped_json()), true)
            .map(|_| ())
    }

    /// The user's state for one item (client.dart:579-580).
    pub fn user_data(&self, item_id: &str) -> JResult<UserData> {
        let uid = self.uid()?.to_owned();
        Ok(UserData::from_json(&self.get_map(
            "GET",
            &format!("/UserItems/{}/UserData", path_id(item_id)?),
            &[("userId".into(), uid)],
            None,
            true,
        )?))
    }

    /// Marks an item watched (client.dart:583-584).
    pub fn mark_played(&self, item_id: &str) -> JResult<UserData> {
        let uid = self.uid()?.to_owned();
        Ok(UserData::from_json(&self.get_map(
            "POST",
            &format!("/UserPlayedItems/{}", path_id(item_id)?),
            &[("userId".into(), uid)],
            None,
            true,
        )?))
    }

    /// Marks an item unwatched (client.dart:588-589).
    pub fn mark_unplayed(&self, item_id: &str) -> JResult<UserData> {
        let uid = self.uid()?.to_owned();
        Ok(UserData::from_json(&self.get_map(
            "DELETE",
            &format!("/UserPlayedItems/{}", path_id(item_id)?),
            &[("userId".into(), uid)],
            None,
            true,
        )?))
    }

    /// Sets the resume position without a playback session
    /// (client.dart:592-594).
    pub fn set_resume_position(&self, item_id: &str, position_ticks: i64) -> JResult<()> {
        let uid = self.uid()?.to_owned();
        let body = serde_json::json!({"PlaybackPositionTicks": position_ticks});
        self.request_json(
            "POST",
            &format!("/UserItems/{}/UserData", path_id(item_id)?),
            &[("userId".into(), uid)],
            Some(&body),
            true,
        )
        .map(|_| ())
    }

    /// Removes the item from Continue Watching (client.dart:597).
    pub fn clear_resume_position(&self, item_id: &str) -> JResult<()> {
        self.set_resume_position(item_id, 0)
    }
}

// ---------------------------------------------------------------------------
// The worker service. One FIFO handles playback, reports and account changes.
// A second, lazy FIFO handles library reads without delaying playback.
// Results land on per-kind channels the app drains without blocking,
// waking the UI through the Rune Waker as they arrive — the same
// shape as the yt-dlp resolver (src/media/ytdlp.rs).

/// A snapshot of one linked account for worker jobs. Carries the
/// token — never logged, redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountSnap {
    pub server_id: String,
    pub base_url: String,
    pub token: String,
    pub user_id: String,
    pub client_info: JellyfinClientInfo,
}

impl std::fmt::Debug for AccountSnap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSnap")
            .field("server_id", &self.server_id)
            .field("base_url", &self.base_url)
            .field("token", &"<redacted>")
            .field("user_id", &self.user_id)
            .field("client_info", &self.client_info)
            .finish()
    }
}

/// What a finished resolve learned (Dart `OwnPlay` fields the player
/// and the progress reporter need, session_media.dart:191-212).
#[derive(Debug, Clone)]
pub struct ResolvedOwn {
    pub play_session_id: String,
    pub source: MediaSource,
    /// Full item (series, episode numbers); `None` if that call failed.
    pub item: Option<JellyfinItem>,
    /// Resume/played state before this open; `None` if that call failed.
    pub user_data: Option<UserData>,
    /// Direct stream URL with this account's `api_key`.
    pub stream_url: String,
}

/// A finished authentication (sign-in or startup validate).
pub enum AuthEvent {
    Authenticated {
        id: u64,
        result: Result<AuthDone, JellyfinError>,
    },
    Validated {
        server_id: String,
        result: Result<ValidateDone, JellyfinError>,
    },
}

pub struct AuthDone {
    /// The normalised base URL the sign-in went through.
    pub base_url: String,
    pub server: ServerInfo,
    pub auth: AuthResult,
}

/// A finished sign-in-flow step (Settings → Library & accounts;
/// Dart `JellyfinSignIn`'s probe/Quick Connect calls, sign_in.dart).
pub enum SignInEvent {
    /// `/System/Info/Public` + Quick Connect availability.
    ProbeDone {
        generation: u64,
        result: Result<ProbeDoneData, JellyfinError>,
    },
    /// `POST /QuickConnect/Initiate`: the code to show.
    QcInitiated {
        generation: u64,
        result: Result<QuickConnectSession, JellyfinError>,
    },
    /// One `GET /QuickConnect/Connect` check (the app polls this
    /// every 3 s; Dart's `waitForQuickConnect` loop, driven here by
    /// the app's poll so the worker thread never blocks for minutes).
    QcChecked {
        generation: u64,
        result: Result<QuickConnectSession, JellyfinError>,
    },
    /// `POST /Users/AuthenticateWithQuickConnect` after approval.
    QcAuthenticated {
        generation: u64,
        result: Result<AuthDone, JellyfinError>,
    },
    /// `POST /Sessions/Logout` (sign-out / replaced-token revoke).
    LoggedOut {
        server_id: String,
        result: Result<(), JellyfinError>,
    },
}

/// What a sign-in probe learned.
pub struct ProbeDoneData {
    /// The normalised base URL that answered.
    pub base_url: String,
    pub server: ServerInfo,
    pub quick_connect: bool,
}

pub struct ValidateDone {
    /// The URL that answered, when the token was accepted.
    pub url_used: Option<String>,
    /// `None` = the server said 401 (expired).
    pub user: Option<JellyfinUser>,
}

pub enum ResolveEvent {
    Resolved {
        generation: u64,
        result: Result<ResolvedOwn, JellyfinError>,
    },
}

pub(crate) const HOME_PLAYBACK_LIMIT: usize = 40;

/// One library-home load (views, Continue Watching, Next Up and Latest):
/// the library shell's start page (home_page.dart).
#[derive(Debug, Clone)]
pub struct HomeData {
    pub views: Vec<JellyfinItem>,
    pub resume: Vec<JellyfinItem>,
    pub next_up: Vec<JellyfinItem>,
    /// Finished episodes/movies, most recently played first
    /// (ordering input for the Continue merge; fetch failure → []).
    pub recently_played: Vec<JellyfinItem>,
    /// (view id, view name, items) per video view, in view order.
    pub latest: Vec<(String, String, Vec<JellyfinItem>)>,
    /// Series id -> when the series entered the library (`DateCreated`,
    /// epoch ms), for series referenced by latest-row episodes. Missing
    /// entries mean the lookup failed or the server had no date; the
    /// Latest re-release rule then keeps those episodes visible.
    pub series_created: HashMap<String, i64>,
    pub series_remaining: HashMap<String, i64>,
    /// Season id -> unplayed episodes in that season (from the season
    /// row), for the Continue card's "+ N more" count.
    pub season_remaining: HashMap<String, i64>,
}

/// One details-panel load (item + seasons + next-up episode).
#[derive(Debug, Clone)]
pub struct DetailsData {
    pub item: JellyfinItem,
    /// The series item when [item] is an episode (details_panel.dart
    /// `_load` loads `item:<seriesId>`); `None` otherwise.
    pub series: Option<JellyfinItem>,
    pub seasons: Vec<JellyfinItem>,
    pub next: Option<JellyfinItem>,
}

/// What playing an item with our own account learns about its
/// neighbourhood (the player's adjacent episodes and media segments;
/// Dart `findAdjacentEpisodes` + `_loadSegments`). No cover art here:
/// playable art arrives as the swapping client's Art message (Dart
/// `jellyfinArt` via `_sendArt`). Best-effort.
#[derive(Debug, Clone)]
pub struct AdjacentData {
    pub further: Vec<JellyfinItem>,
    pub previous: Option<JellyfinItem>,
    pub next: Option<JellyfinItem>,
    pub segments: Vec<MediaSegment>,
}

/// A finished browse job for the library shell.
#[derive(Debug)]
pub enum BrowseEvent {
    Home {
        generation: u64,
        result: Result<HomeData, JellyfinError>,
    },
    Search {
        generation: u64,
        result: Result<Vec<JellyfinItem>, JellyfinError>,
    },
    Details {
        generation: u64,
        result: Result<DetailsData, JellyfinError>,
    },
    Episodes {
        generation: u64,
        result: Result<Vec<JellyfinItem>, JellyfinError>,
    },
    /// The series page's `_SeriesData` load (item + seasons + next-up).
    Series {
        generation: u64,
        result: Result<DetailsData, JellyfinError>,
    },
    /// One series-page season's episodes.
    SeriesEpisodes {
        generation: u64,
        result: Result<Vec<JellyfinItem>, JellyfinError>,
    },
    /// A put-up/queue target resolved for a series (Dart
    /// `playableFor`: next-up else first unplayed else first).
    Playable {
        generation: u64,
        result: Result<Option<JellyfinItem>, JellyfinError>,
    },
    Adjacent {
        generation: u64,
        result: Result<AdjacentData, JellyfinError>,
    },
    /// One browse-library page (`client.items`, library_page.dart).
    Library {
        generation: u64,
        result: Result<ItemPage, JellyfinError>,
    },
}

pub enum ReportEvent {
    Done {
        id: u64,
        kind: ReportKind,
        server_id: String,
        result: Result<(), JellyfinError>,
    },
}

enum Job {
    Authenticate {
        id: u64,
        base_url: String,
        username: String,
        password: String,
        info: JellyfinClientInfo,
    },
    Validate {
        server_id: String,
        urls: Vec<String>,
        token: String,
        user_id: String,
        info: JellyfinClientInfo,
    },
    ProbePublic {
        generation: u64,
        base_url: String,
        info: JellyfinClientInfo,
    },
    ResolveOwn {
        generation: u64,
        account: AccountSnap,
        item_id: String,
        media_source_id: Option<String>,
    },
    /// One item fetch for a pasted Jellyfin link's title/runtime
    /// (mediaForLink's `client.item`).
    FetchItem {
        generation: u64,
        account: AccountSnap,
        item_id: String,
    },
    Report {
        id: u64,
        account: AccountSnap,
        kind: ReportKind,
        report: PlaybackReport,
    },
    BrowseHome {
        generation: u64,
        account: AccountSnap,
    },
    BrowseSearch {
        generation: u64,
        account: AccountSnap,
        term: String,
    },
    BrowseDetails {
        generation: u64,
        account: AccountSnap,
        item_id: String,
    },
    BrowseEpisodes {
        generation: u64,
        account: AccountSnap,
        series_id: String,
        season_id: String,
    },
    BrowseSeries {
        generation: u64,
        account: AccountSnap,
        item_id: String,
    },
    BrowseSeriesEpisodes {
        generation: u64,
        account: AccountSnap,
        series_id: String,
        season_id: String,
    },
    ResolvePlayable {
        generation: u64,
        account: AccountSnap,
        item_id: String,
    },
    BrowseAdjacent {
        generation: u64,
        account: AccountSnap,
        item_id: String,
    },
    BrowseLibrary {
        generation: u64,
        account: AccountSnap,
        query: ItemQuery,
    },
    BrowseMark {
        account: AccountSnap,
        item_id: String,
        played: bool,
    },
    // -- sign-in flow (Settings → Library & accounts) ------------------
    SignInProbe {
        generation: u64,
        base_url: String,
        info: JellyfinClientInfo,
    },
    QcInitiate {
        generation: u64,
        base_url: String,
        info: JellyfinClientInfo,
    },
    QcCheck {
        generation: u64,
        base_url: String,
        info: JellyfinClientInfo,
        secret: String,
    },
    QcAuthenticate {
        generation: u64,
        base_url: String,
        info: JellyfinClientInfo,
        secret: String,
    },
    /// Revoke [account]'s token (best effort; the app unlinks
    /// locally either way, Dart `_revoke`).
    Logout {
        account: AccountSnap,
    },
}

/// One image fetch on the dedicated image pool. Kept off the JSON
/// worker so posters never queue behind browse/home/details calls and
/// can overlap (Dart: Flutter's shared HttpClient fires every visible
/// image concurrently, `painting/_network_image_io.dart:97-120`).
struct ImageJob {
    generation: u64,
    url: String,
}

/// A cached browse response (Dart `JellyfinAccounts._memo` values are
/// untyped futures; the Rust port caches the landed JSON models).
#[derive(Debug, Clone)]
pub enum MemoValue {
    Item(JellyfinItem),
    Items(Arc<Vec<JellyfinItem>>),
    Page(ItemPage),
    SeriesInfo(Option<i64>, Option<i64>),
}

/// Dart's 3-minute browse memo TTL (`accounts.dart:531`).
pub const MEMO_TTL_MS: i64 = 3 * 60 * 1000;

/// Per-server in-memory request memo (Dart `_memo`, accounts.dart:182,
/// 530-551): key is `serverId|key`, entries expire after
/// [`MEMO_TTL_MS`], failures are never stored (callers only insert
/// `Ok` results), and invalidation clears a server's keys and bumps
/// its epoch so an in-flight request started before the invalidation
/// cannot repopulate stale data when it lands.
#[derive(Default)]
pub struct RequestMemo {
    entries: HashMap<String, (i64, MemoValue)>,
    epochs: HashMap<String, u64>,
}

impl RequestMemo {
    pub fn get(&self, server_id: &str, key: &str, now_ms: i64) -> Option<MemoValue> {
        let full = format!("{server_id}|{key}");
        let (at, value) = self.entries.get(&full)?;
        if now_ms - *at < MEMO_TTL_MS && now_ms >= *at {
            Some(value.clone())
        } else {
            None
        }
    }

    pub fn put(&mut self, server_id: &str, key: &str, now_ms: i64, value: MemoValue) {
        self.entries.insert(format!("{server_id}|{key}"), (now_ms, value));
    }

    pub fn epoch(&self, server_id: &str) -> u64 {
        *self.epochs.get(server_id).unwrap_or(&0)
    }

    /// Drop every cached key of [server_id] and invalidate any request
    /// already in flight for it (`invalidate` / `_clearMemo`).
    pub fn invalidate_server(&mut self, server_id: &str) {
        let prefix = format!("{server_id}|");
        self.entries.retain(|k, _| !k.starts_with(&prefix));
        *self.epochs.entry(server_id.to_owned()).or_default() += 1;
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        for epoch in self.epochs.values_mut() {
            *epoch += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

struct ImagePool {
    jobs: mpsc::Sender<ImageJob>,
    workers: Vec<JoinHandle<()>>,
}

impl ImagePool {
    fn start(inner: &Inner) -> Self {
        let (jobs, img_job_rx) = mpsc::channel::<ImageJob>();
        const IMAGE_WORKERS: usize = 4;
        let img_rx = Arc::new(Mutex::new(img_job_rx));
        let image_agent = agent_with_timeout(Duration::from_secs(10));
        let mut image_joins = Vec::new();
        for index in 0..IMAGE_WORKERS {
            let rx = Arc::clone(&img_rx);
            let agent = image_agent.clone();
            let tx = inner.image_results.clone();
            let waker = inner.waker.clone();
            let shutdown = Arc::clone(&inner.shutdown);
            if let Ok(handle) = std::thread::Builder::new()
                .name(format!("starsync-jf-img-{index}"))
                .spawn(move || image_worker_loop(rx, agent, tx, waker, shutdown))
            {
                image_joins.push(handle);
            }
        }
        Self { jobs, workers: image_joins }
    }
}

enum CommandWorker {
    Dormant(Box<JobOut>),
    Running(mpsc::Sender<Job>, JoinHandle<()>),
    Closed,
}

struct Inner {
    worker: Mutex<CommandWorker>,
    images: std::sync::OnceLock<ImagePool>,
    image_results: mpsc::Sender<(u64, Result<Vec<u8>, JellyfinError>)>,
    waker: Waker,
    memo: Arc<Mutex<RequestMemo>>,
    auth_rx: Mutex<mpsc::Receiver<AuthEvent>>,
    signin_rx: Mutex<mpsc::Receiver<SignInEvent>>,
    probe_rx: Mutex<mpsc::Receiver<(u64, Result<ServerInfo, JellyfinError>)>>,
    resolve_rx: Mutex<mpsc::Receiver<ResolveEvent>>,
    item_rx: Mutex<mpsc::Receiver<(u64, Result<JellyfinItem, JellyfinError>)>>,
    report_rx: Mutex<mpsc::Receiver<ReportEvent>>,
    browse_rx: Mutex<mpsc::Receiver<BrowseEvent>>,
    image_rx: Mutex<mpsc::Receiver<(u64, Result<Vec<u8>, JellyfinError>)>>,
    mark_rx: Mutex<mpsc::Receiver<(String, bool, Result<UserData, JellyfinError>)>>,
    shutdown: Arc<AtomicBool>,
}

/// Blocking HTTP runs off the UI thread. Dropping the last service
/// clone joins the workers, including any outstanding library read.
#[derive(Clone)]
pub struct JellyfinService {
    inner: Arc<Inner>,
}

impl JellyfinService {
    pub fn new(waker: Waker) -> Self {
        let (auth_tx, auth_rx) = mpsc::channel::<AuthEvent>();
        let (signin_tx, signin_rx) = mpsc::channel::<SignInEvent>();
        let (probe_tx, probe_rx) = mpsc::channel::<(u64, Result<ServerInfo, JellyfinError>)>();
        let (resolve_tx, resolve_rx) = mpsc::channel::<ResolveEvent>();
        let (item_tx, item_rx) = mpsc::channel::<(u64, Result<JellyfinItem, JellyfinError>)>();
        let (report_tx, report_rx) = mpsc::channel::<ReportEvent>();
        let (browse_tx, browse_rx) = mpsc::channel::<BrowseEvent>();
        let (image_tx, image_rx) = mpsc::channel::<(u64, Result<Vec<u8>, JellyfinError>)>();
        let (mark_tx, mark_rx) = mpsc::channel::<(String, bool, Result<UserData, JellyfinError>)>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let memo = Arc::new(Mutex::new(RequestMemo::default()));
        let output = JobOut {
            item_lookup: ItemLookup::default(),
            auth_tx,
            signin_tx,
            probe_tx,
            resolve_tx,
            item_tx,
            report_tx,
            browse_tx,
            mark_tx,
            memo: memo.clone(),
        };
        Self {
            inner: Arc::new(Inner {
                worker: Mutex::new(CommandWorker::Dormant(Box::new(output))),
                images: std::sync::OnceLock::new(),
                image_results: image_tx,
                waker,
                memo,
                auth_rx: Mutex::new(auth_rx),
                signin_rx: Mutex::new(signin_rx),
                probe_rx: Mutex::new(probe_rx),
                resolve_rx: Mutex::new(resolve_rx),
                item_rx: Mutex::new(item_rx),
                report_rx: Mutex::new(report_rx),
                browse_rx: Mutex::new(browse_rx),
                image_rx: Mutex::new(image_rx),
                mark_rx: Mutex::new(mark_rx),
                shutdown,
            }),
        }
    }

    fn send(&self, job: Job) -> bool {
        // Serialize first use across service clones. Empty result polls
        // and image-only work leave the command thread dormant.
        let mut worker = self.inner.worker.lock().unwrap_or_else(|e| e.into_inner());
        if let CommandWorker::Running(tx, _) = &*worker {
            return tx.send(job).is_ok();
        }
        let CommandWorker::Dormant(output) = std::mem::replace(&mut *worker, CommandWorker::Closed) else {
            return false;
        };
        let (tx, rx) = mpsc::channel();
        let shutdown = self.inner.shutdown.clone();
        let wake = self.inner.waker.clone();
        let Ok(join) = std::thread::Builder::new()
            .name("starsync-jellyfin".to_owned())
            .spawn(move || worker_loop(rx, *output, wake, shutdown))
        else { return false };
        let sent = tx.send(job).is_ok();
        *worker = CommandWorker::Running(tx, join);
        sent
    }

    /// `POST /Users/AuthenticateByName` (+ best-effort public info
    /// for the account's server name/version), off-thread.
    pub fn start_authenticate(&self, id: u64, base_url: &str, username: &str, password: &str, info: JellyfinClientInfo) {
        let _ = self.send(Job::Authenticate {
            id,
            base_url: base_url.to_owned(),
            username: username.to_owned(),
            password: password.to_owned(),
            info,
        });
    }

    /// Validate a saved token against each known URL in order
    /// (Dart `validate`, accounts.dart:334-369).
    pub fn start_validate(&self, server_id: &str, urls: &[String], token: &str, user_id: &str, info: JellyfinClientInfo) {
        let _ = self.send(Job::Validate {
            server_id: server_id.to_owned(),
            urls: urls.to_vec(),
            token: token.to_owned(),
            user_id: user_id.to_owned(),
            info,
        });
    }

    /// Probe `/System/Info/Public` for a pasted link's ServerId
    /// (6 s, mediaForLink's timeout).
    pub fn start_probe(&self, generation: u64, base_url: &str, info: JellyfinClientInfo) {
        let _ = self.send(Job::ProbePublic {
            generation,
            base_url: base_url.to_owned(),
            info,
        });
    }

    /// Resolve a ref with [account] (PlaybackInfo + item + user
    /// data, 15 s stages — resolveJellyfinRef's timeout).
    pub fn start_resolve(&self, generation: u64, account: AccountSnap, item_id: &str, media_source_id: Option<&str>) {
        let _ = self.send(Job::ResolveOwn {
            generation,
            account,
            item_id: item_id.to_owned(),
            media_source_id: media_source_id.map(str::to_owned),
        });
    }

    /// Queue one progress report (Playing/Progress/Stopped/mark/
    /// clear). FIFO with playback jobs, so a Stopped queued before
    /// a later resolve still goes out first.
    pub fn enqueue_report(&self, account: AccountSnap, kind: ReportKind, report: PlaybackReport) -> u64 {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let _ = self.send(Job::Report {
            id,
            account,
            kind,
            report,
        });
        id
    }

    pub fn poll_auth(&self) -> Vec<AuthEvent> {
        drain(&self.inner.auth_rx)
    }

    // -- sign-in flow (Settings → Library & accounts) ------------------

    /// Probe an address for the sign-in flow: public info + whether
    /// Quick Connect is on (Dart `JellyfinSignIn.probe`).
    pub fn start_signin_probe(&self, generation: u64, base_url: &str, info: JellyfinClientInfo) {
        let _ = self.send(Job::SignInProbe {
            generation,
            base_url: base_url.to_owned(),
            info,
        });
    }

    pub fn start_qc_initiate(&self, generation: u64, base_url: &str, info: JellyfinClientInfo) {
        let _ = self.send(Job::QcInitiate {
            generation,
            base_url: base_url.to_owned(),
            info,
        });
    }

    /// One Quick Connect poll (the app schedules these every 3 s).
    pub fn start_qc_check(&self, generation: u64, base_url: &str, info: JellyfinClientInfo, secret: &str) {
        let _ = self.send(Job::QcCheck {
            generation,
            base_url: base_url.to_owned(),
            info,
            secret: secret.to_owned(),
        });
    }

    pub fn start_qc_authenticate(&self, generation: u64, base_url: &str, info: JellyfinClientInfo, secret: &str) {
        let _ = self.send(Job::QcAuthenticate {
            generation,
            base_url: base_url.to_owned(),
            info,
            secret: secret.to_owned(),
        });
    }

    /// Revoke [account]'s token server-side (best effort).
    pub fn start_logout(&self, account: AccountSnap) {
        let _ = self.send(Job::Logout { account });
    }

    pub fn poll_signin_events(&self) -> Vec<SignInEvent> {
        drain(&self.inner.signin_rx)
    }

    pub fn poll_probes(&self) -> Vec<(u64, Result<ServerInfo, JellyfinError>)> {
        drain(&self.inner.probe_rx)
    }

    pub fn poll_resolves(&self) -> Vec<ResolveEvent> {
        drain(&self.inner.resolve_rx)
    }

    /// Start fetching one item (a pasted link's title/runtime).
    pub fn start_fetch_item(&self, generation: u64, account: AccountSnap, item_id: &str) {
        let _ = self.send(Job::FetchItem {
            generation,
            account,
            item_id: item_id.to_owned(),
        });
    }

    pub fn poll_items(&self) -> Vec<(u64, Result<JellyfinItem, JellyfinError>)> {
        drain(&self.inner.item_rx)
    }

    pub fn poll_reports(&self) -> Vec<ReportEvent> {
        drain(&self.inner.report_rx)
    }

    // -- library-shell browsing --------------------------------------

    pub fn start_browse_home(&self, generation: u64, account: AccountSnap) {
        let _ = self.send(Job::BrowseHome { generation, account });
    }

    pub fn start_search(&self, generation: u64, account: AccountSnap, term: &str) {
        let _ = self.send(Job::BrowseSearch {
            generation,
            account,
            term: term.to_owned(),
        });
    }

    pub fn start_details(&self, generation: u64, account: AccountSnap, item_id: &str) {
        let _ = self.send(Job::BrowseDetails {
            generation,
            account,
            item_id: item_id.to_owned(),
        });
    }

    pub fn start_episodes(&self, generation: u64, account: AccountSnap, series_id: &str, season_id: &str) {
        let _ = self.send(Job::BrowseEpisodes {
            generation,
            account,
            series_id: series_id.to_owned(),
            season_id: season_id.to_owned(),
        });
    }

    pub fn start_series(&self, generation: u64, account: AccountSnap, item_id: &str) {
        let _ = self.send(Job::BrowseSeries {
            generation,
            account,
            item_id: item_id.to_owned(),
        });
    }

    pub fn start_series_episodes(&self, generation: u64, account: AccountSnap, series_id: &str, season_id: &str) {
        let _ = self.send(Job::BrowseSeriesEpisodes {
            generation,
            account,
            series_id: series_id.to_owned(),
            season_id: season_id.to_owned(),
        });
    }

    pub fn start_resolve_playable(&self, generation: u64, account: AccountSnap, item_id: &str) {
        let _ = self.send(Job::ResolvePlayable {
            generation,
            account,
            item_id: item_id.to_owned(),
        });
    }

    /// The neighbourhood of the item this member plays with its own
    /// account (player adjacent episodes + segments).
    pub fn start_adjacent(&self, generation: u64, account: AccountSnap, item_id: &str) {
        let _ = self.send(Job::BrowseAdjacent {
            generation,
            account,
            item_id: item_id.to_owned(),
        });
    }

    /// One browse-library page (library_page.dart's paged `items`).
    pub fn start_browse_library(&self, generation: u64, account: AccountSnap, query: ItemQuery) {
        let _ = self.send(Job::BrowseLibrary { generation, account, query });
    }

    pub fn start_image(&self, generation: u64, url: &str) {
        let pool = self.inner.images.get_or_init(|| ImagePool::start(&self.inner));
        if pool.jobs.send(ImageJob { generation, url: url.to_owned() }).is_err() {
            // Don't leave this URL in flight if no worker could start.
            let error = JellyfinError::new("image worker unavailable", None);
            let _ = self.inner.image_results.send((generation, Err(error)));
            (self.inner.waker)();
        }
    }

    /// Drop [server_id]'s cached browse responses (refresh, sign-out,
    /// watched changes, re-link) and fence in-flight requests so their
    /// late answers are not cached.
    pub fn invalidate_cache(&self, server_id: &str) {
        let mut memo = self.inner.memo.lock().unwrap_or_else(|e| e.into_inner());
        memo.invalidate_server(server_id);
    }

    /// Test/diagnostic view of how many browse responses are memoized.
    pub fn memo_len(&self) -> usize {
        self.inner.memo.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn start_mark(&self, account: AccountSnap, item_id: &str, played: bool) {
        let _ = self.send(Job::BrowseMark {
            account,
            item_id: item_id.to_owned(),
            played,
        });
    }

    pub fn poll_browse(&self) -> Vec<BrowseEvent> {
        drain(&self.inner.browse_rx)
    }

    pub fn poll_images(&self) -> Vec<(u64, Result<Vec<u8>, JellyfinError>)> {
        drain(&self.inner.image_rx)
    }

    pub fn poll_marks(&self) -> Vec<(String, bool, Result<UserData, JellyfinError>)> {
        drain(&self.inner.mark_rx)
    }
}

/// Libraries that hold videos (home_page.dart `isVideoLibrary`).
fn is_video_library(item: &JellyfinItem) -> bool {
    matches!(
        item.collection_type.as_deref(),
        Some("movies" | "tvshows" | "homevideos" | "boxsets" | "mixed" | "musicvideos") | None
    )
}

fn browse_client(account: &AccountSnap) -> JellyfinClient {
    JellyfinClient::with_auth(
        &account.base_url,
        account.client_info.clone(),
        Some(account.token.clone()),
        Some(account.user_id.clone()),
        Duration::from_secs(20),
    )
}

/// Per-job view of the shared browse memo: checks `serverId|key`,
/// only stores when the server's invalidation epoch is unchanged
/// (Dart `cached` + `invalidate`).
struct MemoCtx<'a> {
    memo: &'a Arc<Mutex<RequestMemo>>,
    server_id: &'a str,
    epoch: u64,
}

impl<'a> MemoCtx<'a> {
    fn new(memo: &'a Arc<Mutex<RequestMemo>>, server_id: &'a str) -> Self {
        let epoch = memo.lock().unwrap_or_else(|e| e.into_inner()).epoch(server_id);
        Self { memo, server_id, epoch }
    }

    fn get(&self, key: &str) -> Option<MemoValue> {
        self.memo
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(self.server_id, key, crate::sync::now_ms())
    }

    fn store(&self, key: &str, value: MemoValue) {
        let mut memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        if memo.epoch(self.server_id) == self.epoch {
            memo.put(self.server_id, key, crate::sync::now_ms(), value);
        }
    }

    fn items(
        &self,
        client: &JellyfinClient,
        key: &str,
        load: impl FnOnce(&JellyfinClient) -> JResult<Vec<JellyfinItem>>,
    ) -> JResult<Vec<JellyfinItem>> {
        self.shared_items(client, key, load).map(|items| items.as_ref().clone())
    }

    // Navigation needs at most five entries from a potentially large series.
    // Only clone the handle under the memo lock.
    fn shared_items(
        &self,
        client: &JellyfinClient,
        key: &str,
        load: impl FnOnce(&JellyfinClient) -> JResult<Vec<JellyfinItem>>,
    ) -> JResult<Arc<Vec<JellyfinItem>>> {
        if let Some(MemoValue::Items(items)) = self.get(key) {
            return Ok(items);
        }
        let items = Arc::new(load(client)?);
        self.store(key, MemoValue::Items(items.clone()));
        Ok(items)
    }

    fn item(
        &self,
        client: &JellyfinClient,
        key: &str,
        load: impl FnOnce(&JellyfinClient) -> JResult<JellyfinItem>,
    ) -> JResult<JellyfinItem> {
        if let Some(MemoValue::Item(item)) = self.get(key) {
            return Ok(item);
        }
        let item = load(client)?;
        self.store(key, MemoValue::Item(item.clone()));
        Ok(item)
    }

    fn page(
        &self,
        client: &JellyfinClient,
        key: &str,
        load: impl FnOnce(&JellyfinClient) -> JResult<ItemPage>,
    ) -> JResult<ItemPage> {
        if let Some(MemoValue::Page(page)) = self.get(key) {
            return Ok(page);
        }
        let page = load(client)?;
        self.store(key, MemoValue::Page(page.clone()));
        Ok(page)
    }
}

/// Series ids per `/Items` batch request (keep the URL comfortably
/// under common proxy header limits even percent-encoded).
const SERIES_CREATED_BATCH: usize = 50;

/// Resolve each series' library-added time, serving memo hits and
/// loading the rest in bounded batch requests. Failures leave entries
/// missing (callers treat missing conservatively).
fn load_season_info(
    client: &JellyfinClient, ctx: &MemoCtx<'_>, season_ids: &[String],
) -> HashMap<String, i64> {
    let mut counts = HashMap::new();
    let mut missing = Vec::new();
    for id in season_ids {
        match ctx.get(&format!("season-info:{id}")) {
            Some(MemoValue::SeriesInfo(_, Some(count))) => {
                counts.insert(id.clone(), count);
            }
            _ => missing.push(id.clone()),
        }
    }
    for chunk in missing.chunks(SERIES_CREATED_BATCH) {
        let Ok(found) = client.seasons_info(chunk) else { continue };
        for item in found {
            if !chunk.contains(&item.id) { continue; }
            if let Some(count) = item.user_data.unplayed_item_count {
                ctx.store(&format!("season-info:{}", item.id), MemoValue::SeriesInfo(None, Some(count)));
                counts.insert(item.id, count);
            }
        }
    }
    counts
}

fn load_series_info(
    client: &JellyfinClient, ctx: &MemoCtx<'_>, series_ids: &[String],
) -> (HashMap<String, i64>, HashMap<String, i64>) {
    let mut dates = HashMap::new();
    let mut counts = HashMap::new();
    let mut missing = Vec::new();
    let mut record = |id: &str, date: Option<i64>, count: Option<i64>| {
        if let Some(value) = date { dates.insert(id.to_owned(), value); }
        if let Some(value) = count { counts.insert(id.to_owned(), value); }
    };
    for id in series_ids {
        match ctx.get(&format!("series-info:{id}")) {
            Some(MemoValue::SeriesInfo(date, count)) => record(id, date, count),
            _ => missing.push(id.clone()),
        }
    }
    for chunk in missing.chunks(SERIES_CREATED_BATCH) {
        let Ok(found) = client.series_info(chunk) else { continue };
        for item in found {
            if !chunk.contains(&item.id) { continue; }
            let date = item.date_created_ms;
            let count = item.user_data.unplayed_item_count;
            record(&item.id, date, count);
            ctx.store(&format!("series-info:{}", item.id), MemoValue::SeriesInfo(date, count));
        }
    }
    (dates, counts)
}

/// Use the browse worker plus at most two helpers. Only missing rows
/// enter the queue, so warm loads never start extra threads.
fn load_home_rows<T: Send>(missing: Vec<T>, fetch: impl Fn(T) + Sync) {
    let helpers = missing.len().saturating_sub(1).min(2);
    let pending = Mutex::new(missing.into_iter());
    let load = || loop {
        let job = pending.lock().unwrap_or_else(|e| e.into_inner()).next();
        let Some(job) = job else { break };
        fetch(job);
    };
    std::thread::scope(|scope| {
        for _ in 0..helpers {
            // If a helper can't start, the browse worker drains the queue.
            let _ = std::thread::Builder::new().spawn_scoped(scope, &load);
        }
        load();
    });
}

fn run_home(account: &AccountSnap, memo: &Arc<Mutex<RequestMemo>>) -> Result<HomeData, JellyfinError> {
    let client = browse_client(account);
    let ctx = MemoCtx::new(memo, &account.server_id);
    // Resolve the three mandatory rows together. Keep their original
    // error priority and start no optional requests if any of them fails.
    type Load = fn(&JellyfinClient) -> JResult<Vec<JellyfinItem>>;
    let requests: [(&str, Load); 3] = [
        ("views", JellyfinClient::user_views),
        ("resume", |c| c.resume(HOME_PLAYBACK_LIMIT as i64, None)),
        ("nextup", |c| c.next_up(HOME_PLAYBACK_LIMIT as i64, None, None, true)),
    ];
    let mut required = [Ok(Vec::new()), Ok(Vec::new()), Ok(Vec::new())];
    let mut missing = Vec::new();
    for ((key, fetch), slot) in requests.into_iter().zip(&mut required) {
        if let Some(MemoValue::Items(items)) = ctx.get(key) {
            *slot = Ok(items.as_ref().clone());
        } else {
            missing.push((key, fetch, slot));
        }
    }
    load_home_rows(missing, |(key, fetch, slot)| {
        *slot = ctx.items(&client, key, fetch);
    });
    let [all_views, resume, next_up] = required;
    let views: Vec<JellyfinItem> = all_views?.into_iter().filter(is_video_library).collect();
    let resume = resume?;
    let next_up = next_up?;
    // The remaining rows are independent and optional. Keep their output
    // slots in library order, even when requests complete out of order.
    let mut recently_played = Vec::new();
    let mut latest: Vec<_> = views.iter()
        .map(|view| (view.id.clone(), view.name.clone(), Vec::new()))
        .collect();
    let rows = std::iter::once(("played".to_owned(), None, &mut recently_played))
        .chain(latest.iter_mut().map(|(id, _, items)| {
            (format!("latest:{id}"), Some(id.as_str()), items)
        }));
    let mut missing = Vec::new();
    for (key, parent, slot) in rows {
        if let Some(MemoValue::Items(items)) = ctx.get(&key) {
            *slot = items.as_ref().clone();
        } else {
            missing.push((key, parent, slot));
        }
    }
    load_home_rows(missing, |(key, parent, slot)| {
        // A failed ordering request leaves the row as-is (home_page.dart:114-116).
        // Failed rows stay empty and are retried on the next load.
        *slot = ctx.items(&client, &key, |c| match parent {
            Some(id) => c.latest(id, 100, false),
            None => c.recently_played(150),
        }).unwrap_or_default();
    });
    let mut series_ids: Vec<String> = Vec::new();
    for (_, _, items) in &latest {
        for item in items {
            if item.kind() == starsync_core::ItemKind::Episode {
                if let Some(series_id) = &item.series_id {
                    series_ids.push(series_id.clone());
                }
            }
        }
    }
    series_ids.extend(resume.iter().chain(&next_up)
        .filter(|item| item.kind() == starsync_core::ItemKind::Episode)
        .filter_map(|item| item.series_id.clone()));
    series_ids.sort_unstable();
    series_ids.dedup();
    let mut season_ids: Vec<String> = resume.iter().chain(&next_up)
        .filter(|item| item.kind() == starsync_core::ItemKind::Episode)
        .filter_map(|item| item.season_id.clone())
        .collect();
    season_ids.sort_unstable();
    season_ids.dedup();
    let (series_created, series_remaining) = load_series_info(&client, &ctx, &series_ids);
    let season_remaining = load_season_info(&client, &ctx, &season_ids);
    Ok(HomeData {
        views,
        resume,
        next_up,
        recently_played,
        latest,
        series_created,
        series_remaining,
        season_remaining,
    })
}

fn run_details(account: &AccountSnap, item_id: &str, memo: &Arc<Mutex<RequestMemo>>) -> Result<DetailsData, JellyfinError> {
    let client = browse_client(account);
    let ctx = MemoCtx::new(memo, &account.server_id);
    let key = format!("item:{item_id}");
    let item = ctx.item(&client, &key, |c| c.item(item_id))?;
    let series_id = if item.kind() == starsync_core::ItemKind::Series {
        Some(item.id.clone())
    } else {
        item.series_id.clone()
    };
    let series = match item.kind() {
        starsync_core::ItemKind::Episode => match &item.series_id {
            Some(sid) => {
                let key = format!("item:{sid}");
                ctx.item(&client, &key, |c| c.item(sid)).ok()
            }
            None => None,
        },
        _ => None,
    };
    let (seasons, next) = match item.kind() {
        starsync_core::ItemKind::Series => {
            let sid = item_id.to_owned();
            let skey = format!("seasons:{sid}");
            let seasons = ctx.items(&client, &skey, |c| c.seasons(&sid)).unwrap_or_default();
            let nkey = format!("next:{sid}");
            let next = ctx
                .items(&client, &nkey, |c| c.next_up(1, Some(&sid), None, true))
                .ok()
                .and_then(|mut v| if v.is_empty() { None } else { Some(v.remove(0)) });
            (seasons, next)
        }
        starsync_core::ItemKind::Episode => match &series_id {
            Some(sid) => {
                let skey = format!("seasons:{sid}");
                let seasons = ctx.items(&client, &skey, |c| c.seasons(sid)).unwrap_or_default();
                let nkey = format!("next:{sid}");
                let next = ctx
                    .items(&client, &nkey, |c| c.next_up(1, Some(sid), None, true))
                    .ok()
                    .and_then(|mut v| if v.is_empty() { None } else { Some(v.remove(0)) });
                (seasons, next)
            }
            None => (Vec::new(), None),
        },
        _ => (Vec::new(), None),
    };
    Ok(DetailsData { item, series, seasons, next })
}

fn run_playable(
    account: &AccountSnap,
    item_id: &str,
    memo: &Arc<Mutex<RequestMemo>>,
) -> Result<Option<JellyfinItem>, JellyfinError> {
    use starsync_core::ItemKind;
    let client = browse_client(account);
    let ctx = MemoCtx::new(memo, &account.server_id);
    let key = format!("item:{item_id}");
    let item = ctx.item(&client, &key, |c| c.item(item_id))?;
    let playable = matches!(item.kind(), ItemKind::Movie | ItemKind::Episode | ItemKind::Video)
        || (!item.is_folder && item.media_type.as_deref() == Some("Video"));
    if playable {
        return Ok(Some(item));
    }
    if item.kind() != ItemKind::Series {
        return Ok(None);
    }
    let nkey = format!("next:{item_id}");
    if let Ok(list) = ctx.items(&client, &nkey, |c| c.next_up(1, Some(item_id), None, true)) {
        if let Some(first) = list.into_iter().next() {
            return Ok(Some(first));
        }
    }
    let ekey = format!("episodes:{item_id}");
    let eps = ctx.items(&client, &ekey, |c| c.episodes(item_id, None, false))?;
    Ok(eps.iter().find(|e| !e.user_data.played).cloned().or_else(|| eps.first().cloned()))
}

fn run_adjacent(account: &AccountSnap, item_id: &str, memo: &Arc<Mutex<RequestMemo>>) -> Result<AdjacentData, JellyfinError> {
    let client = browse_client(account);
    let ctx = MemoCtx::new(memo, &account.server_id);
    let item = ctx.item(&client, &format!("item:{item_id}"), |c| c.item(item_id))?;
    let (previous, following) = client.neighbourhood(&item, &ctx).unwrap_or_default();
    let mut following = following.into_iter();
    let next = following.next();
    let further = following.collect();
    // MediaSegments (own account only; a server without the endpoint
    // or a segment provider gives none — Dart `_loadSegments`).
    let segments = client.media_segments(item_id).unwrap_or_default();
    Ok(AdjacentData { previous, next, further, segments })
}

/// Fetch one image URL's bytes, bounded (take, never read-to-EOF on
/// an unbounded body: 4 MiB+1 then fail honestly).
pub(crate) fn fetch_image(url: &str) -> Result<Vec<u8>, JellyfinError> {
    static AGENT: std::sync::LazyLock<ureq::Agent> =
        std::sync::LazyLock::new(|| agent_with_timeout(Duration::from_secs(10)));
    fetch_image_with_agent(&AGENT, url)
}

/// One image fetch reusing a long-lived agent (keep-alive connection
/// reuse across posters; audit §3.1 point 2).
fn fetch_image_with_agent(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, JellyfinError> {
    let mut resp = agent
        .get(url)
        .call()
        .map_err(|e| JellyfinError::new(format!("GET image: {e}"), None))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(JellyfinError::new(format!("GET image -> {status}"), Some(status)));
    }
    let mut bytes = Vec::new();
    resp.body_mut()
        .as_reader()
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| JellyfinError::new(format!("GET image: {e}"), None))?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(JellyfinError::new("image too large", None));
    }
    Ok(bytes)
}

// Arc runs this once, even if the last service clones drop concurrently.
impl Drop for Inner {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Disconnect both queues before joining their blocking receivers.
        let worker = self.worker.get_mut().unwrap_or_else(|e| e.into_inner());
        let command = std::mem::replace(worker, CommandWorker::Closed);
        let workers = self.images.take().map(|pool| pool.workers).unwrap_or_default();
        if let CommandWorker::Running(tx, join) = command {
            drop(tx);
            let _ = join.join();
        }
        for worker in workers {
            let _ = worker.join();
        }
    }
}

fn drain<T>(rx: &Mutex<mpsc::Receiver<T>>) -> Vec<T> {
    let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    while let Ok(item) = guard.try_recv() {
        out.push(item);
    }
    out
}

struct JobOut {
    item_lookup: ItemLookup,
    auth_tx: mpsc::Sender<AuthEvent>,
    signin_tx: mpsc::Sender<SignInEvent>,
    probe_tx: mpsc::Sender<(u64, Result<ServerInfo, JellyfinError>)>,
    resolve_tx: mpsc::Sender<ResolveEvent>,
    item_tx: mpsc::Sender<(u64, Result<JellyfinItem, JellyfinError>)>,
    report_tx: mpsc::Sender<ReportEvent>,
    browse_tx: mpsc::Sender<BrowseEvent>,
    mark_tx: mpsc::Sender<(String, bool, Result<UserData, JellyfinError>)>,
    memo: Arc<Mutex<RequestMemo>>,
}

fn worker_loop(cmd_rx: mpsc::Receiver<Job>, out: JobOut, waker: Waker, shutdown: Arc<AtomicBool>) {
    let execute = |job| {
        run_job(job, &out);
        if !shutdown.load(Ordering::Acquire) {
            waker();
        }
    };
    std::thread::scope(|scope| {
        let mut browse = None;
        while !shutdown.load(Ordering::Acquire) {
            let Ok(mut job) = cmd_rx.recv() else { break };
            // Dispatch here, not from the UI. A read submitted after a mark
            // or Stopped report must wait for the write to finish. Playback
            // never waits behind an already dispatched library read.
            if matches!(job, Job::BrowseHome { .. } | Job::BrowseSearch { .. }
                | Job::BrowseDetails { .. } | Job::BrowseEpisodes { .. }
                | Job::BrowseSeries { .. } | Job::BrowseSeriesEpisodes { .. }
                | Job::BrowseLibrary { .. })
            {
                if browse.is_none() {
                    let (tx, rx) = mpsc::channel();
                    let execute = &execute;
                    let shutdown = &shutdown;
                    browse = std::thread::Builder::new()
                        .name("starsync-jellyfin-browse".into())
                        .spawn_scoped(scope, move || {
                            while let Ok(job) = rx.recv() {
                                if shutdown.load(Ordering::Acquire) { break; }
                                execute(job);
                            }
                        })
                        .ok().map(|worker| (tx, worker));
                }
                if let Some((tx, _)) = &browse {
                    match tx.send(job) {
                        Ok(()) => continue,
                        Err(err) => job = err.0,
                    }
                }
                // Fall back to the original worker if spawning failed.
            } else if matches!(job, Job::Logout { .. }) {
                // Do not let queued reads use a token after revocation.
                if let Some((tx, worker)) = browse.take() {
                    drop(tx);
                    let _ = worker.join();
                }
            }
            execute(job);
        }
    });
}

fn run_job(job: Job, out: &JobOut) {
    match job {
        Job::Authenticate {
            id,
            base_url,
            username,
            password,
            info,
        } => {
            let result = (|| {
                let mut client = JellyfinClient::new(&base_url, info);
                let auth = client.authenticate_by_name(&username, &password)?;
                // Best effort: a sign-in that worked stores fewer
                // pretty fields if the probe then fails.
                let server = client.public_info().unwrap_or_default();
                Ok(AuthDone {
                    base_url: client.base_url.clone(),
                    server,
                    auth,
                })
            })();
            let _ = out.auth_tx.send(AuthEvent::Authenticated { id, result });
        }
        Job::Validate {
            server_id,
            urls,
            token,
            user_id,
            info,
        } => {
            let result = run_validate(&server_id, &urls, &token, &user_id, info);
            let _ = out.auth_tx.send(AuthEvent::Validated { server_id, result });
        }
        Job::ProbePublic {
            generation,
            base_url,
            info,
        } => {
            let client = JellyfinClient::with_auth(&base_url, info, None, None, Duration::from_secs(6));
            let result = client.public_info();
            let _ = out.probe_tx.send((generation, result));
        }
        Job::ResolveOwn {
            generation,
            account,
            item_id,
            media_source_id,
        } => {
            let result = run_resolve(&account, &item_id, media_source_id.as_deref(), &out.item_lookup);
            let _ = out.resolve_tx.send(ResolveEvent::Resolved { generation, result });
        }
        Job::FetchItem {
            generation,
            account,
            item_id,
        } => {
            let client = JellyfinClient::with_auth(
                &account.base_url,
                account.client_info.clone(),
                Some(account.token.clone()),
                Some(account.user_id.clone()),
                Duration::from_secs(6),
            );
            let result = client.item(&item_id);
            let _ = out.item_tx.send((generation, result));
        }
        Job::Report {
            id,
            account,
            kind,
            report,
        } => {
            let result = run_report(&account, kind, &report);
            let _ = out.report_tx.send(ReportEvent::Done {
                id,
                kind,
                server_id: account.server_id.clone(),
                result,
            });
        }
        Job::BrowseHome { generation, account } => {
            let result = run_home(&account, &out.memo);
            let _ = out.browse_tx.send(BrowseEvent::Home { generation, result });
        }
        Job::BrowseSearch {
            generation,
            account,
            term,
        } => {
            let client = browse_client(&account);
            let ctx = MemoCtx::new(&out.memo, &account.server_id);
            let key = format!("search:{term}");
            let result = ctx.items(&client, &key, |c| c.search(&term, 80, &["Movie", "Series", "Episode"]));
            let _ = out.browse_tx.send(BrowseEvent::Search { generation, result });
        }
        Job::BrowseDetails {
            generation,
            account,
            item_id,
        } => {
            let result = run_details(&account, &item_id, &out.memo);
            let _ = out.browse_tx.send(BrowseEvent::Details { generation, result });
        }
        Job::BrowseEpisodes {
            generation,
            account,
            series_id,
            season_id,
        } => {
            let client = browse_client(&account);
            let ctx = MemoCtx::new(&out.memo, &account.server_id);
            let key = format!("episodes:{series_id}:{season_id}");
            let result = ctx.items(&client, &key, |c| c.episodes(&series_id, Some(&season_id), false));
            let _ = out.browse_tx.send(BrowseEvent::Episodes { generation, result });
        }
        Job::BrowseSeries {
            generation,
            account,
            item_id,
        } => {
            let result = run_details(&account, &item_id, &out.memo);
            let _ = out.browse_tx.send(BrowseEvent::Series { generation, result });
        }
        Job::BrowseSeriesEpisodes {
            generation,
            account,
            series_id,
            season_id,
        } => {
            let client = browse_client(&account);
            let ctx = MemoCtx::new(&out.memo, &account.server_id);
            let key = format!("episodes:{series_id}:{season_id}");
            let result = ctx.items(&client, &key, |c| c.episodes(&series_id, Some(&season_id), false));
            let _ = out.browse_tx.send(BrowseEvent::SeriesEpisodes { generation, result });
        }
        Job::ResolvePlayable {
            generation,
            account,
            item_id,
        } => {
            let result = run_playable(&account, &item_id, &out.memo);
            let _ = out.browse_tx.send(BrowseEvent::Playable { generation, result });
        }
        Job::BrowseAdjacent {
            generation,
            account,
            item_id,
        } => {
            let result = run_adjacent(&account, &item_id, &out.memo);
            let _ = out.browse_tx.send(BrowseEvent::Adjacent { generation, result });
        }
        Job::BrowseLibrary {
            generation,
            account,
            query,
        } => {
            let client = browse_client(&account);
            let result = client.items(&query);
            let _ = out.browse_tx.send(BrowseEvent::Library { generation, result });
        }
        Job::BrowseMark {
            account,
            item_id,
            played,
        } => {
            let client = browse_client(&account);
            let result = if played {
                client.mark_played(&item_id)
            } else {
                client.mark_unplayed(&item_id)
            };
            let _ = out.mark_tx.send((item_id, played, result));
        }
        Job::SignInProbe {
            generation,
            base_url,
            info,
        } => {
            let result = (|| {
                let client = JellyfinClient::new(&base_url, info);
                let server = client.public_info()?;
                if server.id.is_empty() {
                    return Err(JellyfinError::new("not a Jellyfin server", None));
                }
                let quick_connect = client.quick_connect_enabled().unwrap_or(false);
                Ok(ProbeDoneData {
                    base_url: client.base_url.clone(),
                    server,
                    quick_connect,
                })
            })();
            let _ = out.signin_tx.send(SignInEvent::ProbeDone { generation, result });
        }
        Job::QcInitiate {
            generation,
            base_url,
            info,
        } => {
            let mut client = JellyfinClient::new(&base_url, info);
            let result = client.quick_connect_initiate();
            let _ = out.signin_tx.send(SignInEvent::QcInitiated { generation, result });
        }
        Job::QcCheck {
            generation,
            base_url,
            info,
            secret,
        } => {
            let client = JellyfinClient::new(&base_url, info);
            let result = client.quick_connect_check(&secret);
            let _ = out.signin_tx.send(SignInEvent::QcChecked { generation, result });
        }
        Job::QcAuthenticate {
            generation,
            base_url,
            info,
            secret,
        } => {
            let result = (|| {
                let mut client = JellyfinClient::new(&base_url, info);
                let auth = client.authenticate_with_quick_connect(&secret)?;
                let server = client.public_info().unwrap_or_default();
                Ok(AuthDone {
                    base_url: client.base_url.clone(),
                    server,
                    auth,
                })
            })();
            let _ = out.signin_tx.send(SignInEvent::QcAuthenticated { generation, result });
        }
        Job::Logout { account } => {
            out.item_lookup.finish();
            let mut client = JellyfinClient::with_auth(
                &account.base_url,
                account.client_info.clone(),
                Some(account.token.clone()),
                Some(account.user_id.clone()),
                Duration::from_secs(8),
            );
            let result = client.logout();
            let _ = out.signin_tx.send(SignInEvent::LoggedOut {
                server_id: account.server_id.clone(),
                result,
            });
        }
    }
}

fn image_worker_loop(
    rx: Arc<Mutex<mpsc::Receiver<ImageJob>>>,
    agent: ureq::Agent,
    tx: mpsc::Sender<(u64, Result<Vec<u8>, JellyfinError>)>,
    waker: Waker,
    shutdown: Arc<AtomicBool>,
) {
    while !shutdown.load(Ordering::Acquire) {
        let job = {
            let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
            guard.recv()
        };
        match job {
            Ok(ImageJob { generation, url }) => {
                let result = fetch_image_with_agent(&agent, &url);
                let _ = tx.send((generation, result));
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                waker();
            }
            Err(_) => break,
        }
    }
}

fn run_validate(
    server_id: &str,
    urls: &[String],
    token: &str,
    user_id: &str,
    info: JellyfinClientInfo,
) -> JResult<ValidateDone> {
    let _ = server_id;
    let mut last_error: Option<JellyfinError> = None;
    for url in urls {
        let mut client = JellyfinClient::with_auth(
            url,
            info.clone(),
            Some(token.to_owned()),
            Some(user_id.to_owned()),
            Duration::from_secs(20),
        );
        match client.validate_token() {
            Ok(user) => {
                return Ok(ValidateDone {
                    url_used: Some(url.clone()),
                    user,
                });
            }
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.unwrap_or_else(|| JellyfinError::new("no address to validate", None)))
}

// At most one speculative item read per service. A PlaybackInfo error can
// return immediately even while its best-effort GET is still in flight.
// Only the playback worker starts lookups. Logout and shutdown join them.
#[derive(Default)]
struct ItemLookup(Mutex<Option<JoinHandle<()>>>);

impl ItemLookup {
    fn start(&self, client: Arc<JellyfinClient>, id: &str)
        -> Option<mpsc::Receiver<Option<JsonMap<String, Value>>>>
    {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|worker| !worker.is_finished()) {
            return None;
        }
        let id = id.to_owned();
        let (tx, rx) = mpsc::channel();
        *slot = Some(std::thread::Builder::new()
            .name("starsync-jellyfin-item".into())
            .spawn(move || { let _ = tx.send(client.item_map(&id).ok()); }).ok()?);
        Some(rx)
    }

    fn finish(&self) {
        let worker = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }
}

impl Drop for ItemLookup {
    fn drop(&mut self) { self.finish(); }
}

fn run_resolve(
    account: &AccountSnap,
    item_id: &str,
    media_source_id: Option<&str>,
    lookup: &ItemLookup,
) -> JResult<ResolvedOwn> {
    let client = JellyfinClient::with_auth(
        &account.base_url,
        account.client_info.clone(),
        Some(account.token.clone()),
        Some(account.user_id.clone()),
        Duration::from_secs(15),
    );
    // PlaybackInfo + item in Dart run concurrently; the item is
    // best-effort either way (session_media.dart:264-268).
    let client = Arc::new(client);
    let pending = lookup.start(client.clone(), item_id);
    let info = client.playback_info(item_id, media_source_id)?;
    let source = media_source_id
        .and_then(|want| info.media_sources.iter().find(|s| s.id == want))
        .or_else(|| info.primary_source())
        .ok_or_else(|| JellyfinError::new("no playable source", None))?
        .clone();
    let stream_url = client.stream_url(item_id, Some(&source.id))?;
    // The authenticated item often already includes both resume fields.
    // Check the wire values before parsing can default missing fields to zero.
    let map = match pending {
        Some(rx) => rx.recv().ok().flatten(),
        None => client.item_map(item_id).ok(),
    };
    let item = map.as_ref().map(JellyfinItem::from_json);
    let user_data = map.as_ref()
        .and_then(|map| map.get("UserData"))
        .filter(|data| data.get("Played").is_some_and(Value::is_boolean)
            && data.get("PlaybackPositionTicks").is_some_and(Value::is_i64))
        .and_then(|_| item.as_ref().map(|item| item.user_data.clone()))
        .or_else(|| client.user_data(item_id).ok());
    Ok(ResolvedOwn {
        play_session_id: info.play_session_id.clone(),
        source,
        item,
        user_data,
        stream_url,
    })
}

fn run_report(account: &AccountSnap, kind: ReportKind, report: &PlaybackReport) -> JResult<()> {
    let client = JellyfinClient::with_auth(
        &account.base_url,
        account.client_info.clone(),
        Some(account.token.clone()),
        Some(account.user_id.clone()),
        Duration::from_secs(10),
    );
    match kind {
        ReportKind::Playing => client.report_playback_start(report),
        ReportKind::Progress => client.report_playback_progress(report),
        ReportKind::Stopped => client.report_playback_stopped(report),
        ReportKind::MarkPlayed => client.mark_played(&report.item_id).map(|_| ()),
        ReportKind::ClearResume => client.clear_resume_position(&report.item_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    /// A loopback stub Jellyfin: records each request (head + body)
    /// on a channel and answers routes keyed by `METHOD path`.
    struct Stub {
        base: String,
        requests: mpsc::Receiver<(String, String, String)>,
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    fn make_stub(routes: HashMap<String, (u16, String)>) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut head = String::new();
                        loop {
                            let mut line = String::new();
                            match reader.read_line(&mut line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let done = line == "\r\n" || line == "\n";
                                    head.push_str(&line);
                                    if done {
                                        break;
                                    }
                                }
                            }
                        }
                        let mut length = 0usize;
                        for line in head.lines() {
                            if line.to_ascii_lowercase().starts_with("content-length:") {
                                length = line.split(':').nth(1).unwrap_or("0").trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; length];
                        let _ = reader.read_exact(&mut body);
                        let _ = tx.send((head.clone(), String::from_utf8_lossy(&body).into_owned(), String::new()));
                        let first = head.lines().next().unwrap_or("");
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let target = parts.next().unwrap_or("");
                        let path = target.split('?').next().unwrap_or(target);
                        let (status, payload) = routes
                            .get(&format!("{method} {path}"))
                            .cloned()
                            .unwrap_or((404, String::new()));
                        let reason = match status {
                            200 => "OK",
                            204 => "No Content",
                            401 => "Unauthorized",
                            404 => "Not Found",
                            _ => "Error",
                        };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Stub {
            base: format!("http://{addr}"),
            requests: rx,
            stop,
            join: Some(join),
        }
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    impl Stub {
        fn next(&self) -> (String, String) {
            let (head, body, _) = self
                .requests
                .recv_timeout(Duration::from_secs(10))
                .expect("a request reached the stub");
            (head, body)
        }
        fn header(&self, head: &str, name: &str) -> Option<String> {
            head.lines()
                .find(|l| l.to_ascii_lowercase().starts_with(&format!("{name}:")))
                .map(|l| l.split_once(':').unwrap().1.trim().to_owned())
        }
    }

    fn info() -> JellyfinClientInfo {
        JellyfinClientInfo {
            client: "Watch Together".into(),
            device: "Test PC".into(),
            device_id: "dev-1".into(),
            version: "1.2.3".into(),
        }
    }

    const UID: &str = "95b50af4ac466551c3887fd2f9f3e785";
    const AUTH_BODY: &str = r#"{"User":{"Name":"testuser","ServerId":"sid1","Id":"95b50af4ac466551c3887fd2f9f3e785","Policy":{"IsAdministrator":false}},"AccessToken":"TEST_ACCESS_TOKEN","ServerId":"a3c3646f1fc722c7a34e0e47e5450b05"}"#;

    fn routes(pairs: &[(&str, u16, &str)]) -> HashMap<String, (u16, String)> {
        pairs
            .iter()
            .map(|(k, s, b)| (k.to_string(), (*s, b.to_string())))
            .collect()
    }

    #[test]
    fn successive_rest_jobs_reuse_one_connection_with_distinct_credentials() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut reader = BufReader::new(stream);
            for token in ["first", "second"] {
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut head).unwrap() > 0, "connection closed between jobs");
                }
                assert!(head.contains(&format!("Token=\"{token}\"")));
                reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").unwrap();
            }
        });
        for (token, seconds) in [("first", 2), ("second", 3)] {
            let client = JellyfinClient::with_auth(
                &base, info(), Some(token.into()), Some(UID.into()), Duration::from_secs(seconds),
            );
            std::thread::spawn(move || {
                client.request_json("GET", "/Users/Me", &[], None, true).unwrap();
            }).join().unwrap();
        }
        server.join().unwrap();
    }

    #[test]
    fn public_info_sends_client_fields_without_token() {
        // jellyfin_client_test.dart:56-63.
        let stub = make_stub(routes(&[(
            "GET /System/Info/Public",
            200,
            r#"{"Id":"a3c3646f1fc722c7a34e0e47e5450b05","ServerName":"Example Server","Version":"10.11.11"}"#,
        )]));
        let client = JellyfinClient::with_auth(&stub.base, info(), Some("TOK".into()), Some(UID.into()), Duration::from_secs(5));
        let server = client.public_info().unwrap();
        assert_eq!(server.id, "a3c3646f1fc722c7a34e0e47e5450b05");
        assert_eq!(server.version, "10.11.11");
        let (head, _) = stub.next();
        let auth = stub.header(&head, "authorization").unwrap();
        assert!(
            auth.starts_with("MediaBrowser Client=\"Watch%20Together\", Device=\"Test%20PC\", DeviceId=\"dev-1\", Version=\"1.2.3\""),
            "{auth}"
        );
        assert!(!auth.contains("Token="), "public info carries no token: {auth}");
        assert_eq!(stub.header(&head, "accept").as_deref(), Some("application/json"));
    }

    #[test]
    fn authenticate_by_name_posts_credentials_and_stores_token() {
        // jellyfin_client_test.dart:103-109.
        let stub = make_stub(routes(&[("POST /Users/AuthenticateByName", 200, AUTH_BODY)]));
        let mut client = JellyfinClient::new(&stub.base, info());
        let auth = client.authenticate_by_name("testuser", "pw \"x\"").unwrap();
        assert_eq!(auth.access_token, "TEST_ACCESS_TOKEN");
        assert_eq!(auth.user.name, "testuser");
        assert_eq!(auth.server_id, "a3c3646f1fc722c7a34e0e47e5450b05");
        assert_eq!(client.access_token.as_deref(), Some("TEST_ACCESS_TOKEN"));
        assert!(client.is_authenticated());
        let (head, body) = stub.next();
        assert!(head.starts_with("POST /Users/AuthenticateByName"), "{head}");
        let sent: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(sent, serde_json::json!({"Username": "testuser", "Pw": "pw \"x\""}));
        assert_eq!(stub.header(&head, "content-type").as_deref(), Some("application/json"));
    }

    #[test]
    fn authenticate_failure_is_401_with_status() {
        let stub = make_stub(routes(&[("POST /Users/AuthenticateByName", 401, "")]));
        let mut client = JellyfinClient::new(&stub.base, info());
        let err = client.authenticate_by_name("testuser", "wrong").unwrap_err();
        assert_eq!(err.status, Some(401));
        assert!(err.is_unauthorized());
        assert!(err.message.starts_with("POST /Users/AuthenticateByName -> 401"), "{}", err.message);
        assert!(!client.is_authenticated());
        let _ = stub.next();
    }

    #[test]
    fn validate_token_user_on_200_none_on_401_throws_otherwise() {
        // jellyfin_client_test.dart:111-119.
        let stub = make_stub(routes(&[
            ("GET /Users/Me", 200, r#"{"Name":"testuser","Id":"95b50af4ac466551c3887fd2f9f3e785","ServerId":"sid1"}"#),
        ]));
        let mut client = JellyfinClient::with_auth(&stub.base, info(), Some("TOK".into()), Some(UID.into()), Duration::from_secs(5));
        assert_eq!(client.validate_token().unwrap().unwrap().name, "testuser");
        let (head, _) = stub.next();
        assert!(stub.header(&head, "authorization").unwrap().contains("Token=\"TOK\""));
        drop(stub);

        let stub = make_stub(routes(&[("GET /Users/Me", 401, "")]));
        let mut client = JellyfinClient::with_auth(&stub.base, info(), Some("TOK".into()), Some(UID.into()), Duration::from_secs(5));
        assert_eq!(client.validate_token().unwrap(), None);
        drop(stub);

        let stub = make_stub(routes(&[("GET /Users/Me", 502, "bad gateway")]));
        let mut client = JellyfinClient::with_auth(&stub.base, info(), Some("TOK".into()), Some(UID.into()), Duration::from_secs(5));
        let err = client.validate_token().unwrap_err();
        assert_eq!(err.status, Some(502));
    }

    #[test]
    fn search_and_items_query_params_mirror_dart() {
        // jellyfin_client_test.dart:189-221.
        let stub = make_stub(routes(&[(
            "GET /Items",
            200,
            r#"{"Items":[{"Id":"s1","Name":"Lanternfall","Type":"Series"}],"TotalRecordCount":218,"StartIndex":0}"#,
        )]));
        let client = JellyfinClient::with_auth(&stub.base, info(), Some("TOK".into()), Some(UID.into()), Duration::from_secs(5));
        let found = client.search("lanternfall", 30, &[item_type::MOVIE, item_type::SERIES, item_type::EPISODE]).unwrap();
        assert_eq!(found.len(), 1);
        let (head, _) = stub.next();
        let target = head.lines().next().unwrap();
        assert!(target.contains("searchTerm=lanternfall"), "{target}");
        assert!(target.contains("includeItemTypes=Movie%2CSeries%2CEpisode"), "{target}");
        assert!(target.contains(&format!("userId={UID}")), "{target}");
        assert!(target.contains("recursive=true"), "{target}");

        let page = client
            .items(
                &ItemQuery {
                    parent_id: Some("lib1".into()),
                    include_item_types: vec![item_type::SERIES.into()],
                    recursive: true,
                    filters: vec![filter::IS_UNPLAYED.into()],
                    ..ItemQuery::default()
                }
                .page(0, 5),
            )
            .unwrap();
        assert_eq!(page.total_record_count, 218);
        assert!(page.has_more());
        let (head, _) = stub.next();
        let target = head.lines().next().unwrap();
        for want in [
            "parentId=lib1",
            "includeItemTypes=Series",
            "sortBy=SortName",
            "sortOrder=Ascending",
            "filters=IsUnplayed",
            "startIndex=0",
            "limit=5",
            "enableTotalRecordCount=true",
        ] {
            assert!(target.contains(want), "{want} in {target}");
        }
    }

    #[test]
    fn user_scoped_calls_need_a_user_id() {
        // jellyfin_client_test.dart:463-467.
        let client = JellyfinClient::new("http://127.0.0.1:1", info());
        let err = client.user_views().unwrap_err();
        assert_eq!(err.status, Some(401));
        assert_eq!(err.message, "not signed in");
        let err = client.stream_url("item1", None).unwrap_err();
        assert_eq!(err.status, Some(401));
    }

    #[test]
    fn interrupted_json_body_is_not_an_empty_success() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = JellyfinClient::new(&format!("http://{}", listener.local_addr().unwrap()), info());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for line in BufReader::new(&stream).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\n").unwrap();
        });
        let result = client.request_json("GET", "/Items", &[], None, false);
        server.join().unwrap();
        assert!(result.unwrap_err().to_string().contains("response body"));
    }

    #[test]
    fn jellyfin_polls_leave_the_command_worker_dormant_until_first_request() {
        let service = JellyfinService::new(Arc::new(|| {}));
        let other = service.clone();
        assert!(service.poll_auth().is_empty());
        assert!(other.poll_browse().is_empty());
        assert!(other.poll_images().is_empty());
        assert!(matches!(*service.inner.worker.lock().unwrap(), CommandWorker::Dormant(_)));
        let worker_id = || match &*service.inner.worker.lock().unwrap() {
            CommandWorker::Running(_, join) => join.thread().id(),
            _ => panic!("expected the shared worker"),
        };
        // Empty URL lists exercise the real queue without a network request.
        other.start_validate("one", &[], "", "", info());
        let first = worker_id();
        service.start_validate("two", &[], "", "", info());
        assert_eq!(worker_id(), first);
        assert!(service.inner.images.get().is_none());
    }

    #[test]
    fn concurrent_final_service_drops_signal_worker_shutdown() {
        let service = JellyfinService::new(Arc::new(|| {}));
        service.start_validate("one", &[], "", "", info());
        let shutdown = service.inner.shutdown.clone();
        let other = service.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let wait = barrier.clone();
        let thread = std::thread::spawn(move || {
            wait.wait();
            drop(other);
        });
        assert!(!shutdown.load(Ordering::Acquire));
        barrier.wait();
        drop(service);
        thread.join().unwrap();
        assert!(shutdown.load(Ordering::Acquire));
    }

    #[test]
    fn ids_stay_inside_one_path_segment() {
        let client = JellyfinClient::with_auth(
            "https://example.invalid/jf", info(), Some("TOK".into()), Some(UID.into()),
            Duration::from_secs(5),
        );
        for id in ["", ".", ".."] {
            assert!(client.stream_url(id, None).is_err());
            assert!(client.image_url(&ImageRef::new(id, ImageType::Logo, "t"), None, None, 90).is_empty());
            let err = client.playback_info(id, None).err().unwrap();
            assert!(err.to_string().contains("invalid Jellyfin ID"));
        }
        let id = "a b/c?#%+";
        assert_eq!(path_id(id).unwrap(), "a%20b%2Fc%3F%23%25%2B");
        assert!(client.stream_url(id, None).unwrap().starts_with(
            "https://example.invalid/jf/Videos/a%20b%2Fc%3F%23%25%2B/stream?"
        ));
        assert!(client.image_url(&ImageRef::new(id, ImageType::Logo, "t"), None, None, 90)
            .starts_with("https://example.invalid/jf/Items/a%20b%2Fc%3F%23%25%2B/Images/Logo?"));
    }

    #[test]
    fn stream_url_shapes_and_api_key_replacement() {
        // jellyfin_client_test.dart:383-394.
        let client = JellyfinClient::with_auth("https://example.invalid/", info(), Some("TOK".into()), Some(UID.into()), Duration::from_secs(5));
        assert_eq!(client.base_url, "https://example.invalid");
        let shared = client.shareable_stream_url("item1", Some("src1")).unwrap();
        assert_eq!(shared, "https://example.invalid/Videos/item1/stream?static=true&mediaSourceId=src1");
        assert_eq!(
            client.stream_url("item1", Some("src1")).unwrap(),
            "https://example.invalid/Videos/item1/stream?static=true&mediaSourceId=src1&api_key=TOK"
        );
        assert!(client.stream_url("item1", None).unwrap().contains("mediaSourceId=item1"));
        let other = JellyfinClient::with_auth("https://example.invalid", info(), Some("OTHER".into()), None, Duration::from_secs(5));
        assert!(
            other.authorize_url(&client.stream_url("item1", None).unwrap()).unwrap().ends_with("api_key=OTHER"),
            "existing api_key replaced"
        );
        assert!(client.auth_headers()[0].1.contains("Token=\"TOK\""));
        // Base path kept (jellyfin_client_test.dart:314-319).
        let sub = JellyfinClient::new("https://example.invalid/jf/web/", info());
        assert_eq!(sub.base_url, "https://example.invalid/jf");
        assert!(sub
            .image_url(&ImageRef::new("a", ImageType::Logo, "t"), None, None, 90)
            .starts_with("https://example.invalid/jf/Items/a/Images/Logo?tag=t"));
    }

    #[test]
    fn poster_batch_keeps_base_path_index_and_query_encoding() {
        let base = JellyfinClient::image_base("https://example.invalid/jf/web/");
        let mut image = ImageRef::new("a b/c", ImageType::Backdrop, "x=y & z");
        image.index = 3;
        assert_eq!(
            JellyfinClient::image_url_at(&base, &image, Some(320), Some(180), 85),
            "https://example.invalid/jf/Items/a%20b%2Fc/Images/Backdrop/3?tag=x%3Dy+%26+z&maxWidth=320&maxHeight=180&quality=85"
        );
        image.item_id = "..".into();
        assert!(JellyfinClient::image_url_at(&base, &image, None, None, 85).is_empty());
    }

    #[test]
    fn playback_info_body_and_progress_posts_captured() {
        // jellyfin_client_test.dart:355-363,407-431.
        let stub = make_stub(routes(&[
            (
                "POST /Items/abc/PlaybackInfo",
                200,
                r#"{"PlaySessionId":"ps1","MediaSources":[{"Id":"src1","SupportsDirectPlay":true,"DefaultAudioStreamIndex":1}]}"#,
            ),
            ("POST /Sessions/Playing", 204, ""),
            ("POST /Sessions/Playing/Progress", 204, ""),
            ("POST /Sessions/Playing/Stopped", 204, ""),
            ("POST /UserPlayedItems/x", 200, r#"{"Played":true,"PlayCount":1}"#),
            ("POST /UserItems/x/UserData", 200, r#"{"Played":false,"PlaybackPositionTicks":0,"PlayCount":0}"#),
        ]));
        let client = JellyfinClient::with_auth(&stub.base, info(), Some("TOK".into()), Some(UID.into()), Duration::from_secs(5));
        let pi = client.playback_info("abc", None).unwrap();
        assert_eq!(pi.play_session_id, "ps1");
        assert_eq!(pi.primary_source().unwrap().id, "src1");
        let (head, body) = stub.next();
        assert!(head.starts_with("POST /Items/abc/PlaybackInfo"), "{head}");
        let sent: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({"UserId": UID, "EnableDirectPlay": true, "EnableDirectStream": true, "EnableTranscoding": false})
        );

        let mut report = PlaybackReport::new("i", "m", "p");
        report.position_ticks = Some(300_000_000);
        report.audio_stream_index = Some(1);
        report.subtitle_stream_index = Some(3);
        client.report_playback_start(&report).unwrap();
        let (head, body) = stub.next();
        assert!(head.starts_with("POST /Sessions/Playing "), "{head}");
        let sent: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({"ItemId":"i","MediaSourceId":"m","PlaySessionId":"p","PositionTicks":300000000,"IsPaused":false,"CanSeek":true,"PlayMethod":"DirectPlay","AudioStreamIndex":1,"SubtitleStreamIndex":3})
        );
        client.report_playback_progress(&report).unwrap();
        let (head, _) = stub.next();
        assert!(head.starts_with("POST /Sessions/Playing/Progress"), "{head}");
        client.report_playback_stopped(&report).unwrap();
        let (head, body) = stub.next();
        assert!(head.starts_with("POST /Sessions/Playing/Stopped"), "{head}");
        let sent: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(sent, serde_json::json!({"ItemId":"i","MediaSourceId":"m","PlaySessionId":"p","PositionTicks":300000000}));

        let played = client.mark_played("x").unwrap();
        assert!(played.played);
        let (head, _) = stub.next();
        assert!(head.lines().next().unwrap().contains(&format!("userId={UID}")), "{head}");
        client.set_resume_position("x", 42).unwrap();
        let (_, body) = stub.next();
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), serde_json::json!({"PlaybackPositionTicks": 42}));
    }

    #[test]
    fn http_error_carries_status_and_body_detail() {
        // jellyfin_client_test.dart:454-461.
        let stub = make_stub(routes(&[("GET /Items/zzz", 404, "Not found")]));
        let client = JellyfinClient::with_auth(&stub.base, info(), Some("TOK".into()), Some(UID.into()), Duration::from_secs(5));
        let err = client.item("zzz").unwrap_err();
        assert_eq!(err.status, Some(404));
        assert!(!err.is_unauthorized());
        assert_eq!(err.message, "GET /Items/zzz -> 404 Not found");
        let _ = stub.next();
    }

    #[test]
    fn resolve_overlaps_requests_and_does_not_wait_on_item_after_playback_error() {
        for fail in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let account = home_account(&format!("http://{}", listener.local_addr().unwrap()));
            let (tx, rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let lookup = ItemLookup::default();
                tx.send(run_resolve(&account, "ep1", None, &lookup)).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut playback = None;
            let mut item = None;
            // Neither endpoint replies until both requests arrive.
            while playback.is_none() || item.is_none() {
                assert!(Instant::now() < deadline, "requests did not overlap");
                let Ok((stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut head = String::new();
                reader.read_line(&mut head).unwrap();
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" { break; }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse::<usize>().unwrap();
                    }
                }
                std::io::Read::read_exact(&mut reader, &mut vec![0; len]).unwrap();
                if head.starts_with("POST /Items/ep1/PlaybackInfo") {
                    playback = Some(stream);
                } else {
                    assert!(head.starts_with("GET /Items/ep1?"));
                    item = Some(stream);
                }
            }
            let respond = |mut socket: std::net::TcpStream, status: &str, body: &str| {
                write!(socket, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            };
            if fail {
                respond(playback.unwrap(), "401 Unauthorized", "{}");
                assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap().is_err());
                drop(item);
            } else {
                respond(playback.unwrap(), "200 OK", r#"{"MediaSources":[{"Id":"ep1","SupportsDirectPlay":true}]}"#);
                respond(item.unwrap(), "200 OK", r#"{"Id":"ep1","UserData":{"Played":false,"PlaybackPositionTicks":42}}"#);
                let resolved = rx.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
                assert_eq!(resolved.user_data.unwrap().playback_position_ticks, 42);
            }
            worker.join().unwrap();
        }
    }

    #[test]
    fn resolve_reuses_complete_resume_data_and_fetches_missing_fields() {
        for (data, requests, ticks) in [
            (r#"{"Played":false,"PlaybackPositionTicks":0}"#, 2, 0),
            (r#"{"Played":false,"PlaybackPositionTicks":42}"#, 2, 42),
            (r#"{"Played":false}"#, 3, 99),
            ("null", 3, 99),
        ] {
            let item = format!(r#"{{"Id":"ep1","UserData":{data}}}"#);
            let stub = make_stub(routes(&[
                ("POST /Items/ep1/PlaybackInfo", 200,
                    r#"{"MediaSources":[{"Id":"ep1","SupportsDirectPlay":true}]}"#),
                ("GET /Items/ep1", 200, &item),
                ("GET /UserItems/ep1/UserData", 200,
                    r#"{"Played":true,"PlaybackPositionTicks":99}"#),
            ]));
            let resolved = run_resolve(&home_account(&stub.base), "ep1", None, &ItemLookup::default()).unwrap();
            let user = resolved.user_data.unwrap();
            assert_eq!(user.playback_position_ticks, ticks);
            assert_eq!(user.played, requests == 3);
            assert_eq!(stub.requests.try_iter().count(), requests);
        }
    }

    #[test]
    fn blocked_search_allows_stop_then_resolve_in_order() {
        let slow = TcpListener::bind("127.0.0.1:0").unwrap();
        slow.set_nonblocking(true).unwrap();
        let stub = make_stub(routes(&[
            ("POST /Sessions/Playing/Stopped", 204, ""),
            ("POST /Items/ep1/PlaybackInfo", 200,
                r#"{"PlaySessionId":"ps9","MediaSources":[{"Id":"ep1","SupportsDirectPlay":true}]}"#),
            ("GET /Items/ep1", 200,
                r#"{"Id":"ep1","UserData":{"Played":false,"PlaybackPositionTicks":5}}"#),
        ]));
        let service = JellyfinService::new(Arc::new(|| {}));
        let account = home_account(&stub.base);
        service.start_search(1, home_account(&format!("http://{}", slow.local_addr().unwrap())), "show");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            if let Ok((stream, _)) = slow.accept() { break stream; }
            assert!(Instant::now() < deadline, "search did not start");
            std::thread::sleep(Duration::from_millis(5));
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        for line in BufReader::new(&stream).lines() {
            if line.unwrap().is_empty() { break; }
        }
        service.enqueue_report(account.clone(), ReportKind::Stopped, PlaybackReport::new("ep1", "ep1", "old"));
        service.start_resolve(2, account, "ep1", None);
        loop {
            if let Some(ResolveEvent::Resolved { generation, result }) = service.poll_resolves().pop() {
                assert_eq!(generation, 2);
                assert_eq!(result.unwrap().play_session_id, "ps9");
                break;
            }
            assert!(Instant::now() < deadline, "playback blocked by search");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(stub.next().0.starts_with("POST /Sessions/Playing/Stopped"));
        let reads = [stub.next().0, stub.next().0];
        assert!(reads.iter().any(|r| r.starts_with("POST /Items/ep1/PlaybackInfo")));
        assert!(reads.iter().any(|r| r.starts_with("GET /Items/ep1?")));
        assert!(service.poll_browse().is_empty());
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{{\"Items\":[]}}").unwrap();
        loop {
            if let Some(BrowseEvent::Search { generation, result }) = service.poll_browse().pop() {
                assert_eq!(generation, 1);
                assert!(result.unwrap().is_empty());
                break;
            }
            assert!(Instant::now() < deadline, "search did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn worker_auth_resolve_and_report_round_trip() {
        let stub = make_stub(routes(&[
            ("POST /Users/AuthenticateByName", 200, AUTH_BODY),
            (
                "GET /System/Info/Public",
                200,
                r#"{"Id":"a3c3646f1fc722c7a34e0e47e5450b05","ServerName":"Example Server","Version":"10.11.11"}"#,
            ),
            (
                "POST /Items/ep1/PlaybackInfo",
                200,
                r#"{"PlaySessionId":"ps9","MediaSources":[{"Id":"ep1","SupportsDirectPlay":true,"MediaStreams":[{"Index":1,"Type":"Audio","Language":"jpn"}]}]}"#,
            ),
            ("GET /Items/ep1", 200, r#"{"Id":"ep1","Name":"Pilot","Type":"Episode"}"#),
            ("GET /UserItems/ep1/UserData", 200, r#"{"Played":true,"PlaybackPositionTicks":50000000,"PlayCount":1}"#),
            ("POST /Sessions/Playing", 204, ""),
        ]));
        let waker: Waker = Arc::new(|| {});
        let service = JellyfinService::new(waker);
        service.start_authenticate(7, &stub.base, "testuser", "pw", info());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut auth_done = None;
        while Instant::now() < deadline {
            for event in service.poll_auth() {
                if let AuthEvent::Authenticated { id, result } = event {
                    assert_eq!(id, 7);
                    auth_done = Some(result.unwrap());
                }
            }
            if auth_done.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let done = auth_done.expect("auth event");
        assert_eq!(done.auth.access_token, "TEST_ACCESS_TOKEN");
        assert_eq!(done.server.name, "Example Server");

        let snap = AccountSnap {
            server_id: done.auth.server_id.clone(),
            base_url: stub.base.clone(),
            token: done.auth.access_token.clone(),
            user_id: done.auth.user.id.clone(),
            client_info: info(),
        };
        assert!(!format!("{snap:?}").contains("TEST_ACCESS_TOKEN"));
        service.start_resolve(3, snap.clone(), "ep1", None);
        let mut resolved = None;
        while Instant::now() < deadline {
            for event in service.poll_resolves() {
                if let ResolveEvent::Resolved { generation, result } = event {
                    assert_eq!(generation, 3);
                    resolved = Some(result.unwrap());
                }
            }
            if resolved.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let resolved = resolved.expect("resolve event");
        assert_eq!(resolved.play_session_id, "ps9");
        assert_eq!(resolved.source.id, "ep1");
        assert_eq!(resolved.item.unwrap().name, "Pilot");
        assert!(resolved.user_data.unwrap().played);
        assert!(
            resolved.stream_url.ends_with("api_key=TEST_ACCESS_TOKEN"),
            "{}",
            resolved.stream_url
        );

        let report = PlaybackReport::new("ep1", "ep1", "ps9");
        service.enqueue_report(snap, ReportKind::Playing, report);
        let mut reported = false;
        while Instant::now() < deadline {
            for event in service.poll_reports() {
                if let ReportEvent::Done { kind, result, .. } = event {
                    assert_eq!(kind, ReportKind::Playing);
                    result.unwrap();
                    reported = true;
                }
            }
            if reported {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(reported, "report event");
    }

    #[test]
    fn series_created_batches_ids_into_one_request() {
        let stub = make_stub(routes(&[(
            "GET /Items",
            200,
            r#"{"Items":[{"Id":"s1","Type":"Series","DateCreated":"2020-01-01T00:00:00.0000000Z"},{"Id":"s2","Type":"Series","DateCreated":"2021-06-01T12:00:00Z"}]}"#,
        )]));
        let client =
            JellyfinClient::with_auth(&stub.base, info(), Some("TOK".into()), Some(UID.into()), Duration::from_secs(5));
        let ids = vec!["s1".to_owned(), "s2".to_owned()];
        let map: HashMap<_, _> = client.series_info(&ids).unwrap().into_iter()
            .map(|item| (item.id, item.date_created_ms.unwrap())).collect();
        assert_eq!(map.get("s1"), Some(&1_577_836_800_000));
        assert_eq!(map.get("s2"), Some(&1_622_548_800_000));
        let (head, _) = stub.next();
        let target = head.lines().next().unwrap();
        assert!(target.starts_with("GET /Items?"), "{target}");
        assert!(target.contains(&format!("userId={UID}")), "{target}");
        for want in [
            "ids=s1%2Cs2",
            "includeItemTypes=Series",
            "recursive=true",
            "fields=DateCreated",
            "enableImages=false",
            "enableUserData=true",
        ] {
            assert!(target.contains(want), "{want} in {target}");
        }
        assert!(client.series_info(&[]).unwrap().is_empty());
        assert!(stub.requests.try_recv().is_err(), "empty id list sends no request");
    }

    fn home_account(base: &str) -> AccountSnap {
        AccountSnap {
            server_id: "srv1".to_owned(),
            base_url: base.to_owned(),
            token: "TOK".to_owned(),
            user_id: UID.to_owned(),
            client_info: info(),
        }
    }

    #[test]
    fn next_up_for_series_still_finds_old_resume_points() {
        let stub = make_stub(routes(&[("GET /Shows/NextUp", 200, r#"{"Items":[]}"#)]));
        let client = browse_client(&home_account(&stub.base));
        client.next_up(1, Some("show"), None, true).unwrap();
        let (head, _) = stub.next();
        assert!(head.contains("seriesId=show") && head.contains("enableResumable=true"));
        assert!(!head.contains("nextUpDateCutoff"));
    }

    #[test]
    fn run_home_loads_series_created_in_batch_and_memoizes() {
        let stub = make_stub(routes(&[
            (
                "GET /UserViews",
                200,
                r#"{"Items":[{"Id":"tv1","Name":"Shows","Type":"CollectionFolder","CollectionType":"tvshows"}]}"#,
            ),
            ("GET /UserItems/Resume", 200, r#"{"Items":[{"Id":"e","Type":"Episode","SeriesId":"s2"}]}"#),
            ("GET /Shows/NextUp", 200, r#"{"Items":[]}"#),
            (
                "GET /Items/Latest",
                200,
                r#"[{"Id":"ep1","Name":"Pilot","Type":"Episode","SeriesId":"s1","SeriesName":"Kenichi","PremiereDate":"2006-10-03T00:00:00Z","DateCreated":"2026-12-01T00:00:00Z"}]"#,
            ),
            (
                "GET /Items",
                200,
                r#"{"Items":[{"Id":"s1","Type":"Series","DateCreated":"2020-01-01T00:00:00Z"},{"Id":"s2","Type":"Series","UserData":{"UnplayedItemCount":8}}]}"#,
            ),
        ]));
        let account = home_account(&stub.base);
        let memo = Arc::new(Mutex::new(RequestMemo::default()));
        let data = run_home(&account, &memo).unwrap();
        assert_eq!(data.series_remaining.get("s2"), Some(&8));
        assert_eq!(data.views.len(), 1);
        assert_eq!(data.latest.len(), 1);
        assert_eq!(data.latest[0].2[0].id, "ep1");
        assert_eq!(data.series_created.get("s1"), Some(&1_577_836_800_000));
        let mut heads = Vec::new();
        while let Ok((head, _, _)) = stub.requests.try_recv() {
            heads.push(head);
        }
        assert!(
            heads.iter().any(|h| {
                h.starts_with("GET /Items?")
                    && h.contains("ids=s1")
                    && h.contains("fields=DateCreated")
            }),
            "one batched series-created request: {heads:?}"
        );
        assert!(
            heads.iter().any(|h| h.starts_with("GET /Items/Latest?") && h.contains("groupItems=false")),
            "latest request present: {heads:?}"
        );
        let resume = heads.iter().find(|h| h.starts_with("GET /UserItems/Resume?")).unwrap();
        assert!(resume.contains("limit=40") && resume.contains("mediaTypes=Video") && resume.contains("recursive=true"));
        let next = heads.iter().find(|h| h.starts_with("GET /Shows/NextUp?")).unwrap();
        assert!(next.contains("limit=40") && next.contains("enableResumable=true"));
        assert!(
            !next.contains("nextUpDateCutoff") && !next.contains("enableRewatching"),
            "no date cutoff hides older titles: {next}"
        );
        assert!(
            heads.iter().any(|h| h.contains("filters=IsPlayed")),
            "recently-played ordering request present: {heads:?}"
        );
        // Within the memo TTL the second home load issues no HTTP and
        // keeps the same series-created map.
        let again = run_home(&account, &memo).unwrap();
        assert_eq!(again.series_created, data.series_created);
        assert!(stub.requests.try_recv().is_err(), "memo hit made no request");
    }

    #[test]
    fn run_home_preserves_required_error_order_and_skips_optional_rows() {
        let stub = make_stub(routes(&[
            ("GET /UserViews", 403, "views denied"),
            ("GET /UserItems/Resume", 500, "resume failed"),
            ("GET /Shows/NextUp", 500, "next failed"),
        ]));
        let memo = Arc::new(Mutex::new(RequestMemo::default()));
        let result = run_home(&home_account(&stub.base), &memo);
        let Err(err) = result else { panic!("required errors must fail Home") };
        assert!(err.to_string().contains("views denied"));
        assert_eq!(stub.requests.try_iter().count(), 3);
    }

    #[test]
    fn run_home_overlaps_required_and_optional_rows_and_preserves_failed_slots() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let account = home_account(&format!("http://{}", listener.local_addr().unwrap()));
        let server = std::thread::spawn(move || {
            let start = Instant::now();
            let accept = || loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                        let mut lines = BufReader::new(&stream).lines();
                        let head = lines.next().unwrap().unwrap();
                        for line in lines {
                            if line.unwrap().is_empty() { break; }
                        }
                        return (head, stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(start.elapsed() < Duration::from_secs(5), "requests serialized");
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            let reply = |mut stream: std::net::TcpStream, status: &str, body: &str| {
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            };
            let required: Vec<_> = (0..3).map(|_| accept()).collect();
            for (head, stream) in required.into_iter().rev() {
                let body = if head.starts_with("GET /UserViews") {
                    r#"{"Items":[{"Id":"a","Name":"A"},{"Id":"b","Name":"B"},{"Id":"c","Name":"C"}]}"#
                } else if head.starts_with("GET /UserItems/Resume") {
                    r#"{"Items":[{"Id":"resume"}]}"#
                } else {
                    assert!(head.starts_with("GET /Shows/NextUp"));
                    r#"{"Items":[{"Id":"next"}]}"#
                };
                reply(stream, "200 OK", body);
            }
            // Withhold all replies until three independent requests are in flight.
            let mut batch: Vec<_> = (0..3).map(|_| accept()).collect();
            let respond = |(head, stream): (String, std::net::TcpStream)| {
                if head.contains("parentId=a") {
                    reply(stream, "200 OK", r#"[{"Id":"first"}]"#);
                } else if head.contains("parentId=b") {
                    reply(stream, "500 Error", "{}");
                } else if head.contains("parentId=c") {
                    reply(stream, "200 OK", r#"[{"Id":"last"}]"#);
                } else {
                    reply(stream, "200 OK", r#"{"Items":[{"Id":"seen"}]}"#);
                }
            };
            respond(batch.pop().unwrap());
            respond(accept());
            for request in batch.into_iter().rev() { respond(request); }
        });
        let data = run_home(&account, &Arc::new(Mutex::new(RequestMemo::default()))).unwrap();
        server.join().unwrap();
        assert_eq!(data.resume[0].id, "resume");
        assert_eq!(data.next_up[0].id, "next");
        assert_eq!(data.recently_played[0].id, "seen");
        assert_eq!(data.latest[0].2[0].id, "first");
        assert!(data.latest[1].2.is_empty());
        assert_eq!(data.latest[2].2[0].id, "last");
    }

    #[test]
    fn run_home_falls_back_when_series_created_lookup_fails() {
        let stub = make_stub(routes(&[
            (
                "GET /UserViews",
                200,
                r#"{"Items":[{"Id":"tv1","Name":"Shows","Type":"CollectionFolder","CollectionType":"tvshows"}]}"#,
            ),
            ("GET /UserItems/Resume", 200, r#"{"Items":[]}"#),
            ("GET /Shows/NextUp", 200, r#"{"Items":[]}"#),
            (
                "GET /Items/Latest",
                200,
                r#"[{"Id":"ep1","Name":"Pilot","Type":"Episode","SeriesId":"s1","PremiereDate":"2006-10-03T00:00:00Z","DateCreated":"2026-12-01T00:00:00Z"}]"#,
            ),
        ]));
        let account = home_account(&stub.base);
        let memo = Arc::new(Mutex::new(RequestMemo::default()));
        let data = run_home(&account, &memo).unwrap();
        assert_eq!(data.latest[0].2.len(), 1, "latest row still loads");
        assert!(data.series_created.is_empty(), "missing series dates fall back conservatively");
    }
}


#[cfg(test)]
mod memo_and_image_pool_tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn item(id: &str) -> JellyfinItem {
        JellyfinItem { id: id.to_owned(), name: id.to_owned(), item_type: "Movie".to_owned(), ..JellyfinItem::default() }
    }

    #[test]
    fn request_memo_ttl_expiry_failure_and_invalidation_with_fake_clock() {
        let mut memo = RequestMemo::default();
        let now = 1_000_000i64;
        memo.put("srv1", "item:x", now, MemoValue::Item(item("x")));
        memo.put("srv2", "item:x", now, MemoValue::Item(item("x")));
        assert!(matches!(memo.get("srv1", "item:x", now + 1000), Some(MemoValue::Item(i)) if i.id == "x"));
        // Still inside the Dart 3-minute TTL (inclusive boundary).
        assert!(memo.get("srv1", "item:x", now + MEMO_TTL_MS - 1).is_some());
        // Expired after 3 min: no background sweep, lookup misses.
        assert!(memo.get("srv1", "item:x", now + MEMO_TTL_MS).is_none());
        assert_eq!(memo.len(), 2, "expired entry overwritten lazily");
        // Failure is represented by absence: a result never put is never a hit.
        assert!(memo.get("srv1", "item:missing", now).is_none());
        // Invalidation clears only that server and bumps its epoch.
        let before = memo.epoch("srv1");
        memo.invalidate_server("srv1");
        assert!(memo.get("srv1", "item:x", now).is_none());
        assert!(memo.get("srv2", "item:x", now).is_some(), "other server untouched");
        assert_eq!(memo.epoch("srv1"), before + 1);
        assert_eq!(memo.epoch("srv2"), 0);
        // Epoch fence: an in-flight request started before the
        // invalidation must not store its stale answer when it lands.
        let shared = Arc::new(Mutex::new(RequestMemo::default()));
        let ctx = MemoCtx::new(&shared, "srv1");
        shared.lock().unwrap().invalidate_server("srv1");
        ctx.store("item:x", MemoValue::Item(item("x")));
        assert!(shared.lock().unwrap().get("srv1", "item:x", now).is_none(), "stale in-flight answer fenced");
    }

    #[test]
    fn adjacent_lookup_returns_neighbours_without_fetching_art() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hits_thread = Arc::clone(&hits);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        listener.set_nonblocking(true).unwrap();
        let join = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        let _ = reader.read_line(&mut line);
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                                break;
                            }
                        }
                        let target = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                        let path = target.split('?').next().unwrap_or("").to_owned();
                        hits_thread.lock().unwrap().push(path.clone());
                        let payload = match path.as_str() {
                            "/Items/ep1" => r#"{"Id":"ep1","Name":"Ep 2","Type":"Episode","SeriesId":"show1","SeriesPrimaryImageTag":"seriesTag","ImageTags":{"Primary":"stillTag"},"IndexNumber":2,"ParentIndexNumber":1}"#.to_owned(),
                            "/Shows/show1/Episodes" => r#"{"Items":[{"Id":"ep0","Name":"Ep 1","Type":"Episode","SeriesId":"show1","IndexNumber":1,"ParentIndexNumber":1},{"Id":"ep1","Name":"Ep 2","Type":"Episode","SeriesId":"show1","IndexNumber":2,"ParentIndexNumber":1},{"Id":"ep2","Name":"Ep 3","Type":"Episode","SeriesId":"show1","IndexNumber":3,"ParentIndexNumber":1}]}"#.to_owned(),
                            "/MediaSegments/ep1" => r#"{"Items":[]}"#.to_owned(),
                            _ => r#"{"Items":[]}"#.to_owned(),
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(4)),
                    Err(_) => break,
                }
            }
        });
        let account = AccountSnap {
            server_id: "srv1".to_owned(),
            base_url: format!("http://{addr}"),
            token: "TOK".to_owned(),
            user_id: "u1".to_owned(),
            client_info: JellyfinClientInfo { client: "Watch Together".into(), device: "T".into(), device_id: "d".into(), version: "1".into() },
        };
        let memo = Arc::new(Mutex::new(RequestMemo::default()));
        let data = run_adjacent(&account, "ep1", &memo).unwrap();
        let again = run_adjacent(&account, "ep1", &memo).unwrap();
        assert_eq!(again.next.as_ref().unwrap().id, "ep2");
        {
            let hits = hits.lock().unwrap();
            assert_eq!(hits.iter().filter(|p| *p == "/Items/ep1").count(), 1);
            assert_eq!(hits.iter().filter(|p| *p == "/Shows/show1/Episodes").count(), 1);
            assert_eq!(hits.iter().filter(|p| *p == "/MediaSegments/ep1").count(), 2);
        }
        memo.lock().unwrap().invalidate_server("srv1");
        run_adjacent(&account, "ep1", &memo).unwrap();
        assert_eq!(data.previous.as_ref().map(|i| i.id.as_str()), Some("ep0"));
        assert_eq!(data.next.as_ref().map(|i| i.id.as_str()), Some("ep2"));
        assert!(data.segments.is_empty());
        let hits = hits.lock().unwrap().clone();
        assert_eq!(hits.iter().filter(|p| *p == "/Items/ep1").count(), 2);
        assert_eq!(hits.iter().filter(|p| *p == "/Shows/show1/Episodes").count(), 2);
        assert!(
            !hits.iter().any(|p| p.contains("/Images/")),
            "adjacent lookup fetches no cover/still art: {hits:?}"
        );
        stop.store(true, Ordering::Release);
        let _ = join.join();
    }

    #[test]
    fn cached_browse_calls_hit_memo_and_invalidation_refetches() {
        // Loopback stub with a request counter per path.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits: Arc<std::sync::Mutex<HashMap<String, usize>>> = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let hits_thread = Arc::clone(&hits);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        listener.set_nonblocking(true).unwrap();
        let join = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        let _ = reader.read_line(&mut line);
                        let target = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                        // drain headers
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                                break;
                            }
                        }
                        let path = target.split('?').next().unwrap_or("");
                        *hits_thread.lock().unwrap().entry(path.to_owned()).or_default() += 1;
                        let payload = match path {
                            "/Items/series1" => r#"{"Id":"series1","Name":"Show","Type":"Series"}"#,
                            "/Items/series2" => r#"{"Id":"series2","Name":"Show 2","Type":"Series"}"#,
                            _ => r#"{"Items":[]}"#,
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(4)),
                    Err(_) => break,
                }
            }
        });
        let account = AccountSnap {
            server_id: "srv1".to_owned(),
            base_url: format!("http://{addr}"),
            token: "TOK".to_owned(),
            user_id: "u1".to_owned(),
            client_info: JellyfinClientInfo { client: "Watch Together".into(), device: "T".into(), device_id: "d".into(), version: "1".into() },
        };
        let memo = Arc::new(Mutex::new(RequestMemo::default()));
        // First details load: item + seasons + next.
        let first = run_details(&account, "series1", &memo).unwrap();
        assert_eq!(first.item.id, "series1");
        let after_first = hits.lock().unwrap().clone();
        assert_eq!(after_first.get("/Items/series1"), Some(&1));
        assert_eq!(after_first.get("/Shows/series1/Seasons"), Some(&1));
        // Second load within TTL: no HTTP at all (cache hit).
        let second = run_details(&account, "series1", &memo).unwrap();
        assert_eq!(second.item.id, "series1");
        assert_eq!(*hits.lock().unwrap(), after_first, "memo hit refetched nothing");
        // Invalidate: refetch.
        memo.lock().unwrap().invalidate_server("srv1");
        let third = run_details(&account, "series1", &memo).unwrap();
        assert_eq!(third.item.id, "series1");
        let after_invalidate = hits.lock().unwrap().clone();
        assert_eq!(after_invalidate.get("/Items/series1"), Some(&2));
        assert_eq!(after_invalidate.get("/Shows/series1/Seasons"), Some(&2));
        // Two identical queued details jobs share one in-flight HTTP
        // fetch (Dart memo caches the Future): the second job finds the
        // first's cached answer and issues no second request.
        let service = JellyfinService::new(Arc::new(|| {}));
        service.start_details(1, account.clone(), "series2");
        service.start_details(2, account.clone(), "series2");
        let mut details_seen = 0usize;
        let deadline = Instant::now() + Duration::from_secs(5);
        while details_seen < 2 && Instant::now() < deadline {
            for event in service.poll_browse() {
                if matches!(event, BrowseEvent::Details { result: Ok(d), .. } if d.item.id == "series2") {
                    details_seen += 1;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(details_seen, 2, "both queued jobs answered");
        assert_eq!(
            hits.lock().unwrap().get("/Items/series2"),
            Some(&1),
            "in-flight/queued duplicate shared one request"
        );
        stop.store(true, Ordering::Release);
        let _ = join.join();
    }

    #[test]
    fn image_pool_fetches_concurrently_with_shared_agent() {
        // Stub that holds every image response for 200 ms and records
        // concurrent in-flight count.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let active_thread = Arc::clone(&active);
        let max_thread = Arc::clone(&max_active);
        let join = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let a = Arc::clone(&active_thread);
                        let m = Arc::clone(&max_thread);
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut line = String::new();
                            let _ = reader.read_line(&mut line);
                            loop {
                                let mut h = String::new();
                                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                                    break;
                                }
                            }
                            let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                            m.fetch_max(cur, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(200));
                            let payload = b"not-an-image";
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.write_all(payload);
                            let _ = stream.flush();
                            a.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(2)),
                    Err(_) => break,
                }
            }
        });
        let service = JellyfinService::new(Arc::new(|| {}));
        assert!(service.inner.images.get().is_none());
        assert!(service.poll_images().is_empty());
        assert!(service.inner.images.get().is_none());
        let start = Instant::now();
        for i in 0..8u64 {
            service.start_image(i, &format!("http://{addr}/Items/x{i}/Images/Primary"));
        }
        let mut results = 0usize;
        while results < 8 {
            results += service.poll_images().len();
            if start.elapsed() > Duration::from_secs(5) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let elapsed = start.elapsed();
        assert_eq!(service.inner.images.get().unwrap().workers.len(), 4);
        assert_eq!(results, 8, "all eight image results landed");
        assert!(
            elapsed < Duration::from_millis(900),
            "8 x 200ms images with 4 workers should finish in ~400ms (2 waves), got {elapsed:?}"
        );
        assert!(max_active.load(Ordering::SeqCst) >= 3, "parallel fetches overlapped: max {}", max_active.load(Ordering::SeqCst));
        stop.store(true, Ordering::Release);
        let _ = join.join();
    }
}
