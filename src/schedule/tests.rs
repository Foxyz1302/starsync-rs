use super::*;
use super::anilist::Airing;
use super::animeflow::{self, FlowErrorCode, FlowScope, RATE_LIMIT_RETRIES};
use super::data::{Entry, Snapshot, StatusKind, match_schedule, untracked_entry};
use super::jellyfin_match::{
    self, JellyfinEpisodeRef, JellyfinSeriesInfo, confirm_on_jellyfin,
};
use super::store;
use crate::jellyfin::AccountsStore;
use chrono::{DateTime, Days, Local, TimeZone, Utc};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;

// ------------------------------------------------------------- fake server

#[derive(Clone, Debug)]
struct SeenReq {
    method: String,
    target: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: String,
}

impl SeenReq {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn query_param(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

fn reply_json(status: u16, body: Value) -> Reply {
    Reply {
        status,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: body.to_string(),
    }
}

fn reply_json_etag(status: u16, body: Value, etag: &str) -> Reply {
    Reply {
        status,
        headers: vec![
            ("Content-Type".into(), "application/json".into()),
            ("ETag".into(), etag.into()),
        ],
        body: body.to_string(),
    }
}

fn reply_empty(status: u16) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: String::new(),
    }
}

type Handler = Arc<dyn Fn(&SeenReq) -> Reply + Send + Sync>;

struct FakeServer {
    url: String,
    addr: SocketAddr,
    seen: Arc<std::sync::Mutex<Vec<SeenReq>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl FakeServer {
    fn start(handler: impl Fn(&SeenReq) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let seen2 = Arc::clone(&seen);
        let stop2 = Arc::clone(&stop);
        let handler: Handler = Arc::new(handler);
        let join = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let handler = Arc::clone(&handler);
                let seen = Arc::clone(&seen2);
                std::thread::spawn(move || handle_conn(stream, &handler, &seen));
            }
        });
        Self {
            url,
            addr,
            seen,
            stop,
            join: Some(join),
        }
    }

    fn seen(&self) -> Vec<SeenReq> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn handle_conn(
    stream: TcpStream,
    handler: &Handler,
    seen: &Arc<std::sync::Mutex<Vec<SeenReq>>>,
) {
    let mut reader = BufReader::new(&stream);
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0].to_owned();
    let target = parts[1].to_owned();
    let mut len = 0usize;
    let mut headers = Vec::new();
    for line in (&mut reader).lines() {
        let line = line.unwrap_or_default();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim().to_owned();
            if k == "content-length" {
                len = v.parse().unwrap_or(0);
            }
            headers.push((k, v));
        }
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        let _ = reader.read_exact(&mut body);
    }
    let parsed = url::Url::parse(&format!("http://localhost{target}")).ok();
    let path = parsed
        .as_ref()
        .map(|u| u.path().to_owned())
        .unwrap_or_else(|| target.clone());
    let query: Vec<(String, String)> = parsed
        .as_ref()
        .map(|u| {
            u.query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        })
        .unwrap_or_default();
    let req = SeenReq {
        method,
        target,
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    seen.lock().unwrap().push(req.clone());
    let reply = handler(&req);
    let mut out = stream;
    let mut head = format!(
        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.body.len()
    );
    for (k, v) in reply.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = out.write_all(head.as_bytes());
    let _ = out.write_all(reply.body.as_bytes());
    let _ = out.flush();
}

fn account(server_id: &str, url: &str, token: &str, user_id: &str) -> AccountInfo {
    AccountInfo {
        server_id: server_id.into(),
        server_name: server_id.into(),
        urls: vec![url.into()],
        user_id: user_id.into(),
        user_name: "n".into(),
        token: token.into(),
        expired: false,
        client_info: AccountsStore::ephemeral().client_info(),
    }
}

// ------------------------------------------------------------- time helpers

fn local_time(y: i32, m: u32, d: u32, h: u32, min: u32) -> chrono::DateTime<Utc> {
    Local
        .with_ymd_and_hms(y, m, d, h, min, 0)
        .single()
        .unwrap()
        .with_timezone(&Utc)
}

fn airing(id: i64, ep: i64, at: chrono::DateTime<Utc>) -> Airing {
    Airing {
        anilist_id: id,
        title: format!("Show {id}"),
        title_romaji: format!("Show {id}"),
        title_native: String::new(),
        synonyms: Vec::new(),
        id_mal: None,
        episode: ep,
        time: at,
        cover: None,
        banner: None,
        color: None,
        popularity: 0,
    }
}

#[allow(clippy::too_many_arguments)]
fn item(
    anilist_id: Option<i64>,
    ep: i64,
    status: animeflow::EpisodeStatus,
    season: i64,
    absolute: Option<i64>,
    air: Option<chrono::DateTime<Utc>>,
    series_id: i64,
    progress: Option<f64>,
    reason: Option<&str>,
) -> animeflow::ScheduleItem {
    animeflow::ScheduleItem {
        episode: animeflow::Episode {
            season,
            episode: ep,
            absolute,
            title: None,
            air_date: air.map(|t| t.with_timezone(&Local)),
            anilist_id,
            anilist_episode: None,
            status,
            progress,
            reason: reason.map(str::to_owned),
            last_searched_at: None,
        },
        series_id,
        title: "Show".into(),
        anidb_id: None,
        tvdb_id: None,
        jellyfin_series_id: Some(format!("jf{series_id}")),
    }
}

// ------------------------------------------------------------- animeflow client tests

#[test]
fn flow_me_token_header_scopes_cached_for_a_minute() {
    let server = FakeServer::start(|req| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/api/app/v1/me");
        reply_json(
            200,
            json!({"user_id": "u1", "name": "Foxyz", "scopes": ["view", "request", "bogus"]}),
        )
    });
    let now = Arc::new(std::sync::Mutex::new(1000.0f64));
    let now2 = Arc::clone(&now);
    let delays = Arc::new(std::sync::Mutex::new(Vec::<Duration>::new()));
    let delays2 = Arc::clone(&delays);
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token(format!("{}/api/app/v1", server.url), "test-token", cache)
        .with_clock(
            Arc::new(move || *now2.lock().unwrap()),
            Arc::new(move |d| delays2.lock().unwrap().push(d)),
        );
    let me = c.me(false).unwrap();
    let seen = server.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].header("x-emby-token"), Some("test-token"));
    assert!(seen[0].header("user-agent").unwrap().starts_with("Starsync/"));
    assert_eq!(me.user_id, "u1");
    assert_eq!(me.name, "Foxyz");
    assert_eq!(me.scopes, vec!["view", "request"]);
    assert!(!me.can_manage());
    c.me(false).unwrap();
    assert_eq!(server.seen().len(), 1);
    *now.lock().unwrap() += 61.0;
    c.me(false).unwrap();
    assert_eq!(server.seen().len(), 2);
}

#[test]
fn flow_schedule_query_etag_304_returns_cached_body() {
    let etag_hits = Arc::new(AtomicUsize::new(0));
    let hits2 = Arc::clone(&etag_hits);
    let server = FakeServer::start(move |req| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/api/app/v1/schedule");
        if req.header("if-none-match") == Some("W/\"s1\"") {
            hits2.fetch_add(1, Ordering::SeqCst);
            return reply_empty(304);
        }
        reply_json_etag(
            200,
            json!({
                "from": req.query_param("from"),
                "to": req.query_param("to"),
                "items": [{
                    "season": 2, "episode": 3, "absolute": 15, "episode_title": "Three",
                    "air_date": "2026-10-08T19:36:32Z", "anilist_id": 222,
                    "status": "downloading", "progress": 0.5,
                    "series_id": 7, "title": "Show", "anidb_id": 70, "tvdb_id": 700,
                    "jellyfin_series_id": "jf7",
                }],
            }),
            "W/\"s1\"",
        )
    });
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token(format!("{}/api/app/v1", server.url), "t", cache);
    let from = Utc.with_ymd_and_hms(2026, 9, 28, 0, 0, 0).unwrap();
    let to = Utc.with_ymd_and_hms(2026, 10, 26, 0, 0, 0).unwrap();
    let w = c.schedule(from, to).unwrap();
    let seen = server.seen();
    assert_eq!(seen[0].query_param("from"), Some("2026-09-28T00:00:00Z"));
    assert_eq!(seen[0].query_param("to"), Some("2026-10-26T00:00:00Z"));
    assert_eq!(w.from, Some(from.with_timezone(&Local)));
    let it = &w.items[0];
    assert_eq!(it.series_id, 7);
    assert_eq!(it.title, "Show");
    assert_eq!(it.anidb_id, Some(70));
    assert_eq!(it.tvdb_id, Some(700));
    assert_eq!(it.jellyfin_series_id.as_deref(), Some("jf7"));
    let e = &it.episode;
    assert_eq!((e.season, e.episode, e.absolute), (2, 3, Some(15)));
    assert_eq!(e.title.as_deref(), Some("Three"));
    assert_eq!(e.anilist_id, Some(222));
    assert_eq!(
        e.air_date.map(|d| d.with_timezone(&Utc)),
        Some(Utc.with_ymd_and_hms(2026, 10, 8, 19, 36, 32).unwrap())
    );
    assert_eq!(e.status, animeflow::EpisodeStatus::Downloading);
    assert_eq!(e.progress, Some(0.5));
    let again = c.schedule(from, to).unwrap();
    assert_eq!(etag_hits.load(Ordering::SeqCst), 1);
    assert_eq!(again.items[0].episode.anilist_id, Some(222));
}

#[test]
fn flow_schedule_range_checked_locally() {
    let server = FakeServer::start(|_| reply_json(200, json!({"items": []})));
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token(format!("{}/api/app/v1", server.url), "t", cache);
    let from = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap();
    let err = c.schedule(from, from).unwrap_err();
    assert_eq!(err.code, FlowErrorCode::InvalidRange);
    let err = c
        .schedule(from, from + chrono::Duration::days(46))
        .unwrap_err();
    assert_eq!(err.code, FlowErrorCode::InvalidRange);
    assert!(server.seen().is_empty());
}

#[test]
fn flow_series_and_series_detail() {
    let server = FakeServer::start(|req| match req.path.as_str() {
        "/api/app/v1/series" => reply_json_etag(
            200,
            json!({"items": [{
                "series_id": 7, "title": "Show", "anidb_id": 70, "tvdb_id": 700,
                "anilist_id": 111, "jellyfin_series_id": "jf7", "state": "released",
                "monitored": true, "episodes_total": 24, "episodes_available": 20,
                "next_air_date": null,
            }]}),
            "W/\"a\"",
        ),
        "/api/app/v1/series/7" => reply_json_etag(
            200,
            json!({
                "series_id": 7, "title": "Show", "jellyfin_series_id": "jf7",
                "episodes": [
                    {"season": 0, "episode": 1, "status": "available"},
                    {"season": 1, "episode": 1, "status": "failed", "reason": "No release"},
                ],
            }),
            "W/\"b\"",
        ),
        _ => reply_json(404, json!({"code": "not_found", "detail": "Not found"})),
    });
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token(format!("{}/api/app/v1", server.url), "t", cache);
    let s = c.series().unwrap().into_iter().next().unwrap();
    assert_eq!(s.series_id, 7);
    assert_eq!(s.anilist_id, Some(111));
    assert_eq!(s.state, animeflow::SeriesState::Released);
    assert!(s.monitored);
    assert_eq!((s.episodes_total, s.episodes_available), (24, 20));
    assert_eq!(s.next_air_date, None);
    let d = c.series_detail(7).unwrap();
    assert_eq!(d.episodes.len(), 2);
    assert_eq!(d.episodes[0].season, 0);
    assert_eq!(d.episodes[1].status, animeflow::EpisodeStatus::Failed);
    assert_eq!(d.episodes[1].reason.as_deref(), Some("No release"));
}

#[test]
fn flow_search_and_three_request_bodies() {
    let server = FakeServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/app/v1/search") => reply_json(
            200,
            json!({"items": [
                {"anidb_id": 70, "title": "Show", "anilist_id": 111, "series_id": 7},
                {"anidb_id": 71, "title": "Other"},
            ]}),
        ),
        ("POST", "/api/app/v1/requests") => {
            let mut body: Value = serde_json::from_str(&req.body).unwrap();
            let map = body.as_object_mut().unwrap();
            map.insert("id".into(), json!(9));
            map.insert("kind".into(), json!("season"));
            map.insert("status".into(), json!("searching"));
            reply_json(202, body)
        }
        _ => reply_json(404, json!({"code": "not_found"})),
    });
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token(format!("{}/api/app/v1", server.url), "t", cache);
    let hits = c.search("show").unwrap();
    let seen = server.seen();
    assert_eq!(seen[0].query_param("q"), Some("show"));
    assert_eq!(
        hits.iter()
            .map(|h| (h.anidb_id, h.title.as_str(), h.anilist_id, h.series_id))
            .collect::<Vec<_>>(),
        vec![
            (70, "Show", Some(111), Some(7)),
            (71, "Other", None, None)
        ]
    );
    let r = c.request_series(70).unwrap();
    assert_eq!(r.id, 9);
    assert_eq!(r.status, "searching");
    c.request_season(7, 2).unwrap();
    c.request_episode(7, 2, 3).unwrap();
    let seen = server.seen();
    let bodies: Vec<Value> = seen[1..]
        .iter()
        .map(|r| serde_json::from_str(&r.body).unwrap())
        .collect();
    assert_eq!(
        bodies,
        vec![
            json!({"anidb_id": 70}),
            json!({"series_id": 7, "season": 2}),
            json!({"series_id": 7, "season": 2, "episode": 3}),
        ]
    );
    assert_eq!(
        seen.last().unwrap().header("content-type"),
        Some("application/json")
    );
}

#[test]
fn flow_requests_own_all_approve_reject() {
    let server = FakeServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/app/v1/requests") => {
            let mut item = json!({
                "id": 9, "kind": "season", "title": "Show S2", "series_id": 7,
                "season": 2, "status": "searching",
                "created_at": "2026-10-01T10:00:00Z",
                "updated_at": "2026-10-02T10:00:00Z",
            });
            if req.query_param("scope") == Some("all") {
                item["user_id"] = json!("u2");
                item["user_name"] = json!("Bob");
            }
            reply_json(200, json!({"items": [item]}))
        }
        ("POST", "/api/app/v1/requests/9/approve") => reply_json(
            200,
            json!({"id": 9, "kind": "season", "status": "approved", "title": "Show S2"}),
        ),
        ("POST", "/api/app/v1/requests/9/reject") => reply_empty(204),
        _ => reply_json(404, json!({"code": "not_found"})),
    });
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token(format!("{}/api/app/v1", server.url), "t", cache);
    let own = c.requests(false).unwrap();
    assert_eq!(own.len(), 1);
    let r = &own[0];
    assert_eq!(r.kind, "season");
    assert_eq!(
        (r.series_id, r.season, r.episode, r.user_name.clone()),
        (Some(7), Some(2), None, None)
    );
    assert_eq!(
        r.created_at.map(|t| t.with_timezone(&Utc)),
        Some(Utc.with_ymd_and_hms(2026, 10, 1, 10, 0, 0).unwrap())
    );
    let all = c.requests(true).unwrap();
    assert_eq!(all[0].user_name.as_deref(), Some("Bob"));
    let approved = c.approve(9).unwrap().unwrap();
    assert_eq!(approved.status, "approved");
    assert!(c.reject(9, Some("nope")).unwrap().is_none());
    let seen = server.seen();
    assert_eq!(
        serde_json::from_str::<Value>(&seen.last().unwrap().body).unwrap(),
        json!({"reason": "nope"})
    );
    c.reject(9, None).unwrap();
    let seen = server.seen();
    assert_eq!(
        serde_json::from_str::<Value>(&seen.last().unwrap().body).unwrap(),
        json!({})
    );
}

#[test]
fn flow_users_and_set_scopes() {
    let server = FakeServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/app/v1/users") => reply_json(
            200,
            json!({"items": [{
                "user_id": "u2", "name": "Bob", "scopes": ["view"],
                "revoked": true, "last_seen_at": "2026-10-07T08:00:00Z",
            }]}),
        ),
        ("PUT", "/api/app/v1/users/u2/scopes") => reply_empty(204),
        _ => reply_json(404, json!({"code": "not_found"})),
    });
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token(format!("{}/api/app/v1", server.url), "t", cache);
    let u = c.users().unwrap().into_iter().next().unwrap();
    assert_eq!(
        (u.user_id.as_str(), u.name.as_str(), u.revoked),
        ("u2", "Bob", true)
    );
    assert_eq!(u.scopes, vec!["view"]);
    assert_eq!(
        u.last_seen_at.map(|t| t.with_timezone(&Utc)),
        Some(Utc.with_ymd_and_hms(2026, 10, 7, 8, 0, 0).unwrap())
    );
    c.set_scopes("u2", &[FlowScope::Request, FlowScope::View], Some(false))
        .unwrap();
    let seen = server.seen();
    assert_eq!(
        serde_json::from_str::<Value>(&seen.last().unwrap().body).unwrap(),
        json!({"scopes": ["view", "request"], "revoked": false})
    );
}

#[test]
fn flow_error_codes_map_to_typed_errors() {
    let next = Arc::new(std::sync::Mutex::new(json!({})));
    let next2 = Arc::clone(&next);
    let status = Arc::new(AtomicUsize::new(200));
    let status2 = Arc::clone(&status);
    let server = FakeServer::start(move |_| {
        let body = next2.lock().unwrap().clone();
        reply_json(status2.load(Ordering::SeqCst) as u16, body)
    });
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token(format!("{}/api/app/v1", server.url), "t", cache);
    let cases: Vec<(&str, u16, FlowErrorCode)> = vec![
        ("missing_token", 401, FlowErrorCode::MissingToken),
        ("bad_token", 401, FlowErrorCode::BadToken),
        ("revoked", 403, FlowErrorCode::Revoked),
        ("missing_scope", 403, FlowErrorCode::MissingScope),
        ("own_account", 403, FlowErrorCode::OwnAccount),
        ("jellyfin_unreachable", 503, FlowErrorCode::JellyfinUnreachable),
        ("search_unavailable", 503, FlowErrorCode::SearchUnavailable),
        ("invalid_request", 400, FlowErrorCode::InvalidRequest),
        ("invalid_time", 400, FlowErrorCode::InvalidTime),
        ("invalid_range", 400, FlowErrorCode::InvalidRange),
        ("not_found", 404, FlowErrorCode::NotFound),
        ("series_not_found", 404, FlowErrorCode::SeriesNotFound),
        ("episode_not_found", 404, FlowErrorCode::EpisodeNotFound),
        ("request_not_found", 404, FlowErrorCode::RequestNotFound),
        ("user_not_found", 404, FlowErrorCode::UserNotFound),
        ("already_tracked", 409, FlowErrorCode::AlreadyTracked),
        ("already_available", 409, FlowErrorCode::AlreadyAvailable),
        ("already_requested", 409, FlowErrorCode::AlreadyRequested),
        ("invalid_state", 409, FlowErrorCode::InvalidState),
        ("something_new", 409, FlowErrorCode::InvalidState),
    ];
    for (wire, st, code) in cases {
        *next.lock().unwrap() = json!({"detail": format!("because {wire}"), "code": wire});
        status.store(st as usize, Ordering::SeqCst);
        let err = c.series().unwrap_err();
        assert_eq!(
            (err.status_code, err.code, err.detail.as_str()),
            (st, code, format!("because {wire}").as_str()),
            "{wire}"
        );
    }
}

#[test]
fn flow_nginx_html_429_backs_off_then_succeeds_or_gives_up() {
    let count = Arc::new(AtomicUsize::new(0));
    let count2 = Arc::clone(&count);
    let server = FakeServer::start(move |_| {
        if count2.fetch_add(1, Ordering::SeqCst) < 2 {
            Reply {
                status: 429,
                headers: vec![("Content-Type".into(), "text/html".into())],
                body: "<html><body><h1>429 Too Many Requests</h1></body></html>".into(),
            }
        } else {
            reply_json(200, json!({"items": []}))
        }
    });
    let delays = Arc::new(std::sync::Mutex::new(Vec::<Duration>::new()));
    let delays2 = Arc::clone(&delays);
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token(format!("{}/api/app/v1", server.url), "t", cache)
        .with_clock(
            Arc::new(|| 1000.0),
            Arc::new(move |d| delays2.lock().unwrap().push(d)),
        );
    assert!(c.series().unwrap().is_empty());
    assert_eq!(
        *delays.lock().unwrap(),
        vec![Duration::from_secs(1), Duration::from_secs(2)]
    );
    let always = FakeServer::start(|_| Reply {
        status: 429,
        headers: vec![("Content-Type".into(), "text/html".into())],
        body: "<html>429</html>".into(),
    });
    delays.lock().unwrap().clear();
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let delays3 = Arc::clone(&delays);
    let c = FlowClient::with_token(format!("{}/api/app/v1", always.url), "t", cache)
        .with_clock(
            Arc::new(|| 1000.0),
            Arc::new(move |d| delays3.lock().unwrap().push(d)),
        );
    let err = c.series().unwrap_err();
    assert!(err.is_rate_limited());
    assert_eq!(err.status_code, 429);
    assert_eq!(delays.lock().unwrap().len(), RATE_LIMIT_RETRIES as usize);
}

#[test]
fn flow_missing_token_and_oversized_body_sent_nothing() {
    let server = FakeServer::start(|_| reply_json(200, json!({"items": []})));
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::new(format!("{}/api/app/v1", server.url), Arc::clone(&cache));
    let err = c.series().unwrap_err();
    assert_eq!(err.code, FlowErrorCode::MissingToken);
    let c = FlowClient::with_token(format!("{}/api/app/v1", server.url), "t", cache);
    let huge = "x".repeat(17000);
    let err = c.reject(1, Some(&huge)).unwrap_err();
    assert_eq!(err.code, FlowErrorCode::InvalidRequest);
    assert!(server.seen().is_empty());
}

#[test]
fn flow_unreachable_is_network_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token(format!("http://{addr}/api/app/v1"), "t", cache);
    let err = c.me(false).unwrap_err();
    assert_eq!(err.code, FlowErrorCode::Network);
}

#[test]
fn flow_refused_token_tries_next_linked_account_and_keeps_working_one() {
    let server = FakeServer::start(|req| {
        if req.path == "/api/app/v1/me" && req.header("x-emby-token") == Some("good") {
            reply_json(
                200,
                json!({"user_id": "u1", "name": "Foxyz", "scopes": ["view"]}),
            )
        } else {
            reply_json(
                401,
                json!({"detail": "Invalid token", "code": "invalid_token"}),
            )
        }
    });
    let now = Arc::new(std::sync::Mutex::new(1000.0f64));
    let now2 = Arc::clone(&now);
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_candidates(
        format!("{}/api/app/v1", server.url),
        vec!["other-jellyfin".into(), "good".into()],
        true,
        cache,
    )
    .with_clock(Arc::new(move || *now2.lock().unwrap()), Arc::new(|_| {}));
    let me = c.me(false).unwrap();
    assert_eq!(me.name, "Foxyz");
    assert_eq!(c.current_token().as_deref(), Some("good"));
    let tokens: Vec<String> = server
        .seen()
        .iter()
        .map(|r| r.header("x-emby-token").unwrap_or("").to_owned())
        .collect();
    assert_eq!(tokens, vec!["other-jellyfin", "good"]);
    *now.lock().unwrap() += 61.0;
    c.me(false).unwrap();
    let seen = server.seen();
    assert_eq!(seen.last().unwrap().header("x-emby-token"), Some("good"));
}

#[test]
fn flow_tokens_for_same_domain_first_then_others() {
    let a = account("a", "https://jelly.example.net", "tok-a", "u");
    let b = account("b", "https://media.example.org", "tok-b", "u");
    let accounts = vec![a.clone(), b.clone()];
    assert_eq!(
        animeflow::tokens_for(&accounts, "https://anime.example.org/api"),
        vec!["tok-b", "tok-a"]
    );
    assert_eq!(
        animeflow::tokens_for(&[a.clone()], "https://anime.example.org/api"),
        vec!["tok-a"]
    );
    let base = "https://anime.example.org/api/app/v1";
    let a2 = account("c", "https://example.org", "tok-c", "u");
    let a3 = account("d", "https://notexample.org", "tok-d", "u");
    assert_eq!(animeflow::token_for(&[a3.clone()], base), None);
    assert_eq!(
        animeflow::token_for(
            &[account("e", "https://jf.home.example.org", "tok-e", "u")],
            base
        ),
        Some("tok-e".into())
    );
    assert_eq!(
        animeflow::token_for(&[a2.clone()], "https://anime.example.net/api"),
        None
    );
    assert_eq!(animeflow::token_for(&accounts, ""), None);
    assert_eq!(
        animeflow::registrable_domain("anime.example.org"),
        "example.org"
    );
    assert_eq!(
        animeflow::registrable_domain("a.b.Example.org"),
        "example.org"
    );
    assert_eq!(
        animeflow::registrable_domain("anime.example.co.uk"),
        "example.co.uk"
    );
    assert_eq!(
        animeflow::registrable_domain("flow.example.de"),
        "example.de"
    );
    assert_eq!(
        animeflow::registrable_domain("192.168.1.5"),
        "192.168.1.5"
    );
    assert_eq!(animeflow::registrable_domain("localhost"), "localhost");
}

#[test]
fn flow_not_configured_and_base_url_trims_trailing_slashes() {
    let server = FakeServer::start(|_| {
        reply_json(
            200,
            json!({"user_id": "u1", "name": "Ann", "scopes": ["view"]}),
        )
    });
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let c = FlowClient::with_token("", "tok", Arc::clone(&cache));
    assert!(!c.configured());
    let err = c.me(false).unwrap_err();
    assert_eq!(err.code, FlowErrorCode::NotConfigured);
    assert!(server.seen().is_empty());
    let c = FlowClient::with_token(format!("{}/api/app/v1/", server.url), "tok", cache);
    assert_eq!(c.base_url(), format!("{}/api/app/v1", server.url));
    assert_eq!(c.me(false).unwrap().name, "Ann");
}

// ------------------------------------------------------------- model tests

#[test]
fn match_schedule_library_anilist_map_and_confirm() {
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let out = match_schedule(
        vec![
            airing(172192, 1, Utc.with_ymd_and_hms(2026, 10, 6, 9, 0, 0).unwrap()),
            airing(172192, 2, Utc.with_ymd_and_hms(2026, 10, 13, 9, 0, 0).unwrap()),
            airing(999, 1, Utc.with_ymd_and_hms(2026, 10, 6, 9, 0, 0).unwrap()),
        ],
        &[],
        &[],
        &[animeflow::LibraryItem::parse(&json!({
            "jellyfin_series_id": "jfR", "name": "Returner",
            "anilist_ids": {"1": 163142, "2": 172192},
        }))],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(
        out.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![
            StatusKind::InLibrary,
            StatusKind::Upcoming,
            StatusKind::NotTracked
        ]
    );
    assert_eq!(out[0].jellyfin_series_id.as_deref(), Some("jfR"));
    assert_eq!(out[0].season, Some(2));
    assert!(!out[0].tracked);
    assert!(out[1].on_jellyfin());
    assert!(!out[2].on_jellyfin());

    let item = animeflow::LibraryItem::parse(&json!({
        "jellyfin_series_id": "jfJ", "name": "JoJo",
        "anilist_ids": {"6": 190327},
        "anilist_map": [
            {"season": 6, "anilist_id": 190327, "first_episode": 1, "offset": 0},
            {"season": 6, "anilist_id": 210482, "first_episode": 2, "offset": 1},
        ],
    }));
    let out = match_schedule(
        vec![airing(210482, 3, Utc.with_ymd_and_hms(2026, 10, 6, 9, 0, 0).unwrap())],
        &[],
        &[],
        &[item],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(out[0].kind, StatusKind::InLibrary);
    assert_eq!(out[0].jellyfin_series_id.as_deref(), Some("jfJ"));
    assert_eq!(out[0].season, Some(6));
}

#[test]
fn confirm_on_jellyfin_requires_episode_with_run_offset() {
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let lib = animeflow::LibraryItem::parse(&json!({
        "jellyfin_series_id": "jfJ", "name": "JoJo",
        "anilist_map": [{"season": 6, "anilist_id": 210482, "first_episode": 13, "offset": 12}],
    }));
    let matched = match_schedule(
        vec![
            airing(210482, 1, Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap()),
            airing(210482, 2, Utc.with_ymd_and_hms(2026, 10, 8, 2, 0, 0).unwrap()),
            airing(172192, 3, Utc.with_ymd_and_hms(2026, 10, 6, 9, 0, 0).unwrap()),
        ],
        &[],
        &[],
        &[
            lib,
            animeflow::LibraryItem::parse(&json!({
                "jellyfin_series_id": "jfR", "name": "Returner",
                "anilist_ids": {"2": 172192},
            })),
        ],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(
        matched
            .iter()
            .map(|e| e.jellyfin_episode)
            .collect::<Vec<_>>(),
        vec![Some(13), Some(14), Some(3)]
    );
    let mut episodes = HashMap::new();
    episodes.insert(
        "jfJ".to_owned(),
        vec![
            JellyfinEpisodeRef::new(6, 12),
            JellyfinEpisodeRef::new(6, 13).with_watch(EpisodeWatch::new(false, 0.4)),
            JellyfinEpisodeRef::new(1, 14),
        ],
    );
    let out = confirm_on_jellyfin(matched, &episodes);
    assert_eq!(
        out.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![
            StatusKind::InLibrary,
            StatusKind::NotOnJellyfin,
            StatusKind::Aired
        ]
    );
    assert_eq!(out[1].jellyfin_series_id.as_deref(), Some("jfJ"));
    assert_eq!(
        out.iter().map(|e| e.watch).collect::<Vec<_>>(),
        vec![Some(EpisodeWatch::new(false, 0.4)), None, None]
    );
}

#[test]
fn match_schedule_available_watched_and_anilist_episode_wins() {
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let row = |ep: i64, abs: Option<i64>, status| {
        let mut it = item(Some(100), ep, status, 1, abs, None, 7, None, None);
        it.episode.episode = ep;
        it.episode.absolute = abs;
        it
    };
    let mut it200 = item(
        Some(200),
        1,
        animeflow::EpisodeStatus::Available,
        1,
        None,
        None,
        7,
        None,
        None,
    );
    it200.episode.anilist_id = Some(200);
    let matched = match_schedule(
        vec![
            airing(100, 3, Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap()),
            airing(100, 4, Utc.with_ymd_and_hms(2026, 10, 7, 5, 0, 0).unwrap()),
            airing(200, 1, Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap()),
        ],
        &[
            row(3, None, animeflow::EpisodeStatus::Available),
            row(40, Some(4), animeflow::EpisodeStatus::Available),
            it200,
        ],
        &[],
        &[],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(
        matched
            .iter()
            .map(|e| e.jellyfin_episode)
            .collect::<Vec<_>>(),
        vec![Some(3), Some(40), Some(1)]
    );
    let mut episodes = HashMap::new();
    episodes.insert(
        "jf7".to_owned(),
        vec![
            JellyfinEpisodeRef::new(1, 3).with_watch(EpisodeWatch::new(true, 0.0)),
            JellyfinEpisodeRef::new(1, 4)
                .with_premiere(Utc.with_ymd_and_hms(2026, 10, 6, 15, 0, 0).unwrap())
                .with_watch(EpisodeWatch::new(false, 0.5)),
        ],
    );
    let out = confirm_on_jellyfin(matched, &episodes);
    assert_eq!(
        out.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![
            StatusKind::Available,
            StatusKind::Available,
            StatusKind::Available
        ]
    );
    assert_eq!(
        out.iter().map(|e| e.watch).collect::<Vec<_>>(),
        vec![
            Some(EpisodeWatch::new(true, 0.0)),
            Some(EpisodeWatch::new(false, 0.5)),
            None
        ]
    );

    let mut split = item(
        Some(300),
        13,
        animeflow::EpisodeStatus::Available,
        2,
        None,
        None,
        7,
        None,
        None,
    );
    split.episode.anilist_episode = Some(1);
    split.episode.anilist_id = Some(300);
    let out = match_schedule(
        vec![airing(300, 1, Utc.with_ymd_and_hms(2026, 10, 7, 11, 0, 0).unwrap())],
        &[split],
        &[],
        &[],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(out[0].kind, StatusKind::Available);
    assert_eq!(out[0].season, Some(2));
    let mut board = Board::default();
    let request = |season, episode| animeflow::Request::parse(&json!({
        "id": 9, "series_id": 7, "kind": "episode", "season": season, "episode": episode
    })).unwrap();
    board.requests = Some(RequestList::new(vec![request(1, 13), request(2, 1)]));
    assert!(!board.is_requested(&out[0]));
    board.requests = Some(RequestList::new(vec![request(2, 13)]));
    assert!(board.is_requested(&out[0]));
}

#[test]
fn request_index_tracks_status_titles_and_season_defaults() {
    let now = Utc::now();
    let mut entry = untracked_entry(airing(30, 7, now), now);
    entry.airing.title_romaji = "Romaji".into();
    let mut state = State::default();
    let board = &mut state.schedule;
    board.demo = true;
    board.requests = Some(RequestList::new(vec![
        Request::parse(&json!({"id": 1, "kind": "series", "title": "Romaji", "status": "failed"})).unwrap(),
        Request::parse(&json!({"id": 2, "kind": "season", "series_id": 9, "season": 1, "status": "searching"})).unwrap(),
        Request::parse(&json!({"id": 3, "kind": "episode", "series_id": 9, "episode": 7})).unwrap(),
    ]));
    assert!(!board.is_requested(&entry));
    state.schedule_decide_request(1, true, 0.0);
    assert!(state.schedule.is_requested(&entry));
    state.schedule_decide_request(1, false, 0.0);
    assert!(!state.schedule.is_requested(&entry));
    assert_eq!(state.schedule.request_rows()[0].id, 1);

    entry.tracked = true;
    entry.series_id = Some(9);
    entry.season = None;
    assert!(state.schedule.is_requested(&entry));
    entry.season = Some(2);
    assert!(!state.schedule.is_requested(&entry));
    entry.season = Some(1);
    state.schedule_decide_request(2, false, 0.0);
    assert!(!state.schedule.is_requested(&entry), "missing request season cannot match");
    state.schedule.requests = None;
    state.schedule.requested.insert(entry.request_key());
    assert!(state.schedule.is_requested(&entry), "local request survives refresh");
}

#[test]
fn match_schedule_numbering_split_cour_and_absolute_day() {
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let row = |tvdb_ep: i64, ani_ep: i64, st: animeflow::EpisodeStatus| {
        let mut it = item(Some(210482), tvdb_ep, st, 6, None, None, 40, None, None);
        it.episode.anilist_episode = Some(ani_ep);
        it.episode.anilist_id = Some(210482);
        it.jellyfin_series_id = Some("jfJ".into());
        it
    };
    let out = match_schedule(
        vec![
            airing(210482, 3, Utc.with_ymd_and_hms(2026, 10, 9, 2, 0, 0).unwrap()),
            airing(210482, 4, Utc.with_ymd_and_hms(2026, 10, 16, 2, 0, 0).unwrap()),
        ],
        &[
            row(4, 3, animeflow::EpisodeStatus::Available),
            row(5, 4, animeflow::EpisodeStatus::Upcoming),
        ],
        &[],
        &[],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(
        out.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![StatusKind::Available, StatusKind::Upcoming]
    );

    let out = match_schedule(
        vec![
            airing(100, 3, Utc.with_ymd_and_hms(2026, 10, 1, 11, 0, 0).unwrap()),
            airing(200, 3, Utc.with_ymd_and_hms(2026, 10, 9, 11, 0, 0).unwrap()),
        ],
        &[
            item(
                Some(100),
                3,
                animeflow::EpisodeStatus::Available,
                1,
                None,
                None,
                7,
                None,
                None,
            ),
            item(
                Some(200),
                3,
                animeflow::EpisodeStatus::Downloading,
                2,
                None,
                None,
                7,
                Some(0.4),
                None,
            ),
        ],
        &[animeflow::Series::parse(&json!({
            "series_id": 7, "title": "Show", "anilist_id": 100, "jellyfin_series_id": "jf7",
        }))],
        &[],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(
        out.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![StatusKind::Available, StatusKind::Downloading]
    );
    assert_eq!(out[1].progress, Some(0.4));
    assert!(out.iter().all(|e| e.tracked && e.series_id == Some(7)));
    assert!(out
        .iter()
        .all(|e| e.jellyfin_series_id.as_deref() == Some("jf7")));

    let out = match_schedule(
        vec![airing(200, 1, Utc.with_ymd_and_hms(2026, 10, 2, 11, 0, 0).unwrap())],
        &[item(
            Some(100),
            1,
            animeflow::EpisodeStatus::Available,
            1,
            None,
            None,
            7,
            None,
            None,
        )],
        &[],
        &[],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(out[0].kind, StatusKind::NotTracked);
    assert!(!out[0].tracked);
}

#[test]
fn match_schedule_absolute_and_japan_air_day() {
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let out = match_schedule(
        vec![
            airing(300, 1100, Utc.with_ymd_and_hms(2026, 10, 5, 0, 0, 0).unwrap()),
            airing(400, 13, Utc.with_ymd_and_hms(2026, 10, 6, 14, 30, 0).unwrap()),
            airing(401, 13, Utc.with_ymd_and_hms(2026, 10, 7, 16, 30, 0).unwrap()),
        ],
        &[
            item(
                Some(300),
                5,
                animeflow::EpisodeStatus::Available,
                22,
                Some(1100),
                None,
                7,
                None,
                None,
            ),
            item(
                Some(400),
                1,
                animeflow::EpisodeStatus::Failed,
                2,
                None,
                Some(Utc.with_ymd_and_hms(2026, 10, 5, 15, 0, 0).unwrap()),
                7,
                None,
                Some("No release"),
            ),
            item(
                Some(401),
                1,
                animeflow::EpisodeStatus::Available,
                1,
                None,
                Some(Utc.with_ymd_and_hms(2026, 10, 7, 0, 0, 0).unwrap()),
                7,
                None,
                None,
            ),
        ],
        &[],
        &[],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(out[0].kind, StatusKind::Available);
    assert_eq!(out[0].season, Some(22));
    assert_eq!(out[1].kind, StatusKind::Failed);
    assert_eq!(out[1].reason.as_deref(), Some("No release"));
    assert_eq!(out[2].kind, StatusKind::Available);

    let out = match_schedule(
        vec![airing(400, 13, Utc.with_ymd_and_hms(2026, 10, 7, 11, 0, 0).unwrap())],
        &[item(
            Some(400),
            1,
            animeflow::EpisodeStatus::Available,
            1,
            None,
            Some(Utc.with_ymd_and_hms(2026, 10, 5, 15, 0, 0).unwrap()),
            7,
            None,
            None,
        )],
        &[],
        &[],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(out[0].kind, StatusKind::Missing);
    assert!(out[0].tracked);
}

#[test]
fn match_schedule_tracked_unmatched_missing_or_upcoming() {
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let out = match_schedule(
        vec![
            airing(500, 2, Utc.with_ymd_and_hms(2026, 10, 7, 11, 0, 0).unwrap()),
            airing(500, 3, Utc.with_ymd_and_hms(2026, 10, 14, 11, 0, 0).unwrap()),
        ],
        &[],
        &[animeflow::Series::parse(&json!({
            "series_id": 9, "title": "S", "anilist_id": 500,
        }))],
        &[],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(
        out.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![StatusKind::Missing, StatusKind::Upcoming]
    );
    assert!(out.iter().all(|e| e.series_id == Some(9)));
}

#[test]
fn match_schedule_own_match_without_animeflow() {
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let series = |id: &str| JellyfinSeriesInfo {
        server_id: "mine".into(),
        id: id.into(),
        name: "S".into(),
        original_title: None,
        year: None,
        provider_ids: BTreeMap::new(),
    };
    let on = |id: &str, placement: Option<jellyfin_match::RunPlacement>| {
        jellyfin_match::DirectMatch {
            series_match: jellyfin_match::JellyfinSeriesMatch {
                series: series(id),
                kind: jellyfin_match::SeriesMatchKind::Title,
            },
            placement,
        }
    };
    let mut direct = HashMap::new();
    direct.insert(
        10,
        on("jfA", Some(jellyfin_match::RunPlacement::new(2, 12, true))),
    );
    direct.insert(20, on("jfB", None));
    let matched = match_schedule(
        vec![
            airing(10, 5, Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap()),
            airing(10, 6, Utc.with_ymd_and_hms(2026, 10, 8, 2, 0, 0).unwrap()),
            airing(10, 7, Utc.with_ymd_and_hms(2026, 10, 15, 2, 0, 0).unwrap()),
            airing(20, 1, Utc.with_ymd_and_hms(2026, 10, 6, 9, 0, 0).unwrap()),
            airing(30, 1, Utc.with_ymd_and_hms(2026, 10, 6, 9, 0, 0).unwrap()),
            airing(30, 2, Utc.with_ymd_and_hms(2026, 10, 13, 9, 0, 0).unwrap()),
        ],
        &[],
        &[],
        &[],
        &direct,
        false,
        now,
    );
    assert_eq!(
        matched.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![
            StatusKind::InLibrary,
            StatusKind::InLibrary,
            StatusKind::Upcoming,
            StatusKind::InLibrary,
            StatusKind::Aired,
            StatusKind::Upcoming
        ]
    );
    assert_eq!(
        matched
            .iter()
            .map(|e| e.jellyfin_episode)
            .collect::<Vec<_>>(),
        vec![Some(17), Some(18), Some(19), None, None, None]
    );
    assert_eq!(matched[0].season, Some(2));
    assert_eq!(matched[0].jellyfin_server_id.as_deref(), Some("mine"));
    assert_eq!(matched[0].jellyfin_key().as_deref(), Some("mine|jfA"));
    assert!(matched
        .iter()
        .take(4)
        .all(|e| e.on_jellyfin() && !e.tracked));
    let mut episodes = HashMap::new();
    episodes.insert(
        "mine|jfA".to_owned(),
        vec![JellyfinEpisodeRef::new(2, 17).with_watch(EpisodeWatch::new(true, 0.0))],
    );
    episodes.insert("mine|jfB".to_owned(), vec![JellyfinEpisodeRef::new(1, 1)]);
    let out = confirm_on_jellyfin(matched, &episodes);
    assert_eq!(
        out.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![
            StatusKind::InLibrary,
            StatusKind::NotOnJellyfin,
            StatusKind::Upcoming,
            StatusKind::NotOnJellyfin,
            StatusKind::Aired,
            StatusKind::Upcoming
        ]
    );
    assert_eq!(out[0].watch, Some(EpisodeWatch::new(true, 0.0)));
}

#[test]
fn confirm_guessed_number_premiered_weeks_away_is_another_episode() {
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let mk = |id: i64, jf: &str| {
        let _ = id;
        jellyfin_match::DirectMatch {
            series_match: jellyfin_match::JellyfinSeriesMatch {
                series: JellyfinSeriesInfo {
                    server_id: "mine".into(),
                    id: jf.into(),
                    name: "S".into(),
                    original_title: None,
                    year: None,
                    provider_ids: BTreeMap::new(),
                },
                kind: jellyfin_match::SeriesMatchKind::Title,
            },
            placement: Some(jellyfin_match::RunPlacement::new(1, 0, false)),
        }
    };
    let mut direct = HashMap::new();
    direct.insert(10, mk(10, "jfA"));
    direct.insert(11, mk(11, "jfB"));
    let matched = match_schedule(
        vec![
            airing(10, 3, Utc.with_ymd_and_hms(2026, 10, 1, 5, 30, 0).unwrap()),
            airing(11, 3, Utc.with_ymd_and_hms(2026, 10, 1, 5, 30, 0).unwrap()),
        ],
        &[],
        &[],
        &[],
        &direct,
        false,
        now,
    );
    assert!(matched.iter().all(|e| e.number_guessed));
    let mut episodes = HashMap::new();
    episodes.insert(
        "mine|jfA".to_owned(),
        vec![JellyfinEpisodeRef::new(1, 3)
            .with_premiere(Utc.with_ymd_and_hms(2026, 4, 15, 0, 0, 0).unwrap())],
    );
    episodes.insert(
        "mine|jfB".to_owned(),
        vec![JellyfinEpisodeRef::new(1, 3)
            .with_premiere(Utc.with_ymd_and_hms(2026, 10, 2, 15, 0, 0).unwrap())],
    );
    let out = confirm_on_jellyfin(matched, &episodes);
    assert_eq!(
        out.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![StatusKind::NotOnJellyfin, StatusKind::InLibrary]
    );
    let mut unknown = HashMap::new();
    unknown.insert(
        "mine|jfA".to_owned(),
        vec![JellyfinEpisodeRef::new(1, 3)
            .with_premiere(Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap())],
    );
    let matched = match_schedule(
        vec![airing(10, 3, Utc.with_ymd_and_hms(2026, 10, 1, 5, 30, 0).unwrap())],
        &[],
        &[],
        &[],
        &direct,
        false,
        now,
    );
    let unknown = confirm_on_jellyfin(matched, &unknown);
    assert_eq!(unknown[0].kind, StatusKind::InLibrary);
}

#[test]
fn match_schedule_with_animeflow_one_status_per_episode() {
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let on = |id: &str, placement: Option<jellyfin_match::RunPlacement>| {
        jellyfin_match::DirectMatch {
            series_match: jellyfin_match::JellyfinSeriesMatch {
                series: JellyfinSeriesInfo {
                    server_id: "mine".into(),
                    id: id.into(),
                    name: "S".into(),
                    original_title: None,
                    year: None,
                    provider_ids: BTreeMap::new(),
                },
                kind: jellyfin_match::SeriesMatchKind::Title,
            },
            placement,
        }
    };
    let mut direct = HashMap::new();
    direct.insert(100, on("jfOurs100", None));
    direct.insert(
        200,
        on(
            "jfOurs200",
            Some(jellyfin_match::RunPlacement::new(1, 0, true)),
        ),
    );
    direct.insert(300, on("jfOurs300", None));
    direct.insert(
        400,
        on(
            "jfOurs400",
            Some(jellyfin_match::RunPlacement::new(1, 0, true)),
        ),
    );
    let out = match_schedule(
        vec![
            airing(100, 3, Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap()),
            airing(200, 1, Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap()),
            airing(300, 1, Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap()),
            airing(400, 1, Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap()),
            airing(500, 1, Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap()),
        ],
        &[item(
            Some(100),
            3,
            animeflow::EpisodeStatus::Downloading,
            1,
            None,
            None,
            7,
            Some(0.5),
            None,
        )],
        &[animeflow::Series::parse(&json!({
            "series_id": 3, "title": "T", "anilist_id": 300,
        }))],
        &[animeflow::LibraryItem::parse(&json!({
            "jellyfin_series_id": "jfLib", "name": "L", "anilist_ids": {"4": 200},
        }))],
        &direct,
        true,
        now,
    );
    assert_eq!(
        out.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![
            StatusKind::Downloading,
            StatusKind::InLibrary,
            StatusKind::Missing,
            StatusKind::InLibrary,
            StatusKind::NotTracked
        ]
    );
    assert_eq!(
        out.iter()
            .map(|e| e.jellyfin_series_id.as_deref())
            .collect::<Vec<_>>(),
        vec![
            Some("jf7"),
            Some("jfLib"),
            Some("jfOurs300"),
            Some("jfOurs400"),
            None
        ]
    );
    assert_eq!(
        out.iter()
            .map(|e| e.jellyfin_server_id.as_deref())
            .collect::<Vec<_>>(),
        vec![None, None, Some("mine"), Some("mine"), None]
    );
    assert_eq!(out[1].season, Some(4));
}

#[test]
fn match_schedule_progress_only_downloading_reason_only_failed() {
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let out = match_schedule(
        vec![airing(600, 1, Utc.with_ymd_and_hms(2026, 10, 1, 11, 0, 0).unwrap())],
        &[item(
            Some(600),
            1,
            animeflow::EpisodeStatus::Available,
            1,
            None,
            None,
            7,
            Some(1.0),
            Some("x"),
        )],
        &[],
        &[],
        &HashMap::new(),
        true,
        now,
    );
    assert_eq!(out[0].progress, None);
    assert_eq!(out[0].reason, None);
}

#[test]
fn default_window_is_last_monday_to_four_weeks_later() {
    let thursday = Local.with_ymd_and_hms(2026, 10, 8, 15, 0, 0).unwrap();
    let (from, to) = data::default_window(thursday);
    assert_eq!(from, chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap());
    assert_eq!(to, chrono::NaiveDate::from_ymd_opt(2026, 10, 26).unwrap());
    let monday = Local.with_ymd_and_hms(2026, 10, 5, 1, 0, 0).unwrap();
    let (from, _) = data::default_window(monday);
    assert_eq!(from, chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap());
}

// ------------------------------------------------------------- load tests

fn anilist_row(id: i64, ep: i64, at: chrono::DateTime<Utc>, title: &str) -> Value {
    json!({
        "airingAt": at.timestamp(),
        "episode": ep,
        "media": {
            "id": id,
            "title": {"romaji": format!("R{id}"), "english": title},
            "isAdult": false,
            "format": "TV",
        },
    })
}

#[test]
fn load_both_ok_merged_sorted_and_kept_per_account() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => {
            let page = serde_json::from_str::<Value>(&req.body).unwrap()["variables"]["page"]
                .as_i64()
                .unwrap();
            if page != 1 {
                return reply_json(200, json!({"data": {"Page": {"pageInfo": {"hasNextPage": false}, "airingSchedules": []}}}));
            }
            reply_json(
                200,
                json!({"data": {"Page": {
                    "pageInfo": {"hasNextPage": false},
                    "airingSchedules": [
                        anilist_row(100, 3, at, "R100"),
                        anilist_row(900, 1, at + chrono::Duration::days(20), "R900"),
                        anilist_row(901, 1, at, "R901"),
                    ],
                }}}),
            )
        }
        "/flow/me" => reply_json(
            200,
            json!({"user_id": "u", "name": "Me", "scopes": ["view"]}),
        ),
        "/flow/schedule" => reply_json(
            200,
            json!({"items": [{
                "season": 1, "episode": 3, "anilist_id": 100, "status": "available",
                "series_id": 7, "title": "Show", "jellyfin_series_id": "jf7",
            }]}),
        ),
        "/flow/series" => reply_json(200, json!({"items": []})),
        "/flow/library" => reply_json(200, json!({"items": []})),
        "/Shows/jf7/Episodes" => {
            reply_json(200, json!({"Items": [], "TotalRecordCount": 0}))
        }
        _ => reply_json(404, json!({"detail": "Not found", "code": "not_found"})),
    });
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    let caches = Arc::new(ScheduleCaches::default());
    let mut req = LoadRequest::new(start, Arc::clone(&caches));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.cache_dir = Some(cache_dir.clone());
    req.anilist_url = format!("{}/anilist", server.url);
    req.flow_address = format!("{}/flow", server.url);
    req.accounts = vec![account("srv", &server.url, "tok", "u")];
    let s = data::load(req).unwrap();
    assert_eq!(s.ani_list_error, None);
    assert_eq!(s.anime_flow_error, None);
    assert_eq!(s.me.as_ref().map(|m| m.name.as_str()), Some("Me"));
    assert_eq!(
        s.entries
            .iter()
            .map(|e| (e.airing.anilist_id, e.kind))
            .collect::<Vec<_>>(),
        vec![
            (100, StatusKind::Available),
            (901, StatusKind::NotTracked),
            (900, StatusKind::NotTracked)
        ]
    );
    let seen = server.seen();
    let ani_req = seen.iter().find(|r| r.path == "/anilist").unwrap();
    let vars = &serde_json::from_str::<Value>(&ani_req.body).unwrap()["variables"];
    let from_local = Local
        .with_ymd_and_hms(2026, 9, 28, 0, 0, 0)
        .single()
        .unwrap()
        .timestamp();
    assert_eq!(vars["from"].as_i64(), Some(from_local - 1));
    let sched = seen.iter().find(|r| r.path == "/flow/schedule").unwrap();
    let want_from = Local
        .with_ymd_and_hms(2026, 9, 28, 0, 0, 0)
        .single()
        .unwrap()
        .with_timezone(&Utc)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    assert_eq!(sched.query_param("from"), Some(want_from.as_str()));

    let base = format!("{}/flow", server.url);
    let key = store::schedule_key_for(&base, Some("srv"), Some("u"));
    let kept = store::read_kept(&cache_dir, &key).unwrap();
    assert_eq!(kept.saved_at.timestamp(), now.timestamp());
    assert_eq!(
        kept.snapshot.me.as_ref().map(|m| m.name.as_str()),
        Some("Me")
    );
    let entries = kept
        .snapshot
        .entries
        .iter()
        .map(|e| (e.airing.anilist_id, e.kind))
        .collect::<Vec<_>>();
    assert_eq!(
        entries,
        vec![
            (100, StatusKind::Available),
            (901, StatusKind::NotTracked),
            (900, StatusKind::NotTracked)
        ]
    );
    assert!(
        store::read_kept(
            &cache_dir,
            &store::schedule_key_for(&base, Some("srv"), Some("other"))
        )
        .is_none()
    );
}

#[test]
fn load_animeflow_failure_uses_anilist_only_statuses_and_error() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => reply_json(
            200,
            json!({"data": {"Page": {
                "pageInfo": {"hasNextPage": false},
                "airingSchedules": [
                    anilist_row(100, 3, at, "R100"),
                    anilist_row(901, 1, at, "R901"),
                    anilist_row(900, 1, at + chrono::Duration::days(20), "R900"),
                ],
            }}}),
        ),
        "/flow/me" | "/flow/schedule" | "/flow/series" => reply_json(
            503,
            json!({"detail": "Jellyfin is down", "code": "jellyfin_unreachable"}),
        ),
        _ => reply_json(404, json!({"detail": "Not found", "code": "not_found"})),
    });
    let mut req = LoadRequest::new(start, Arc::new(ScheduleCaches::default()));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.anilist_url = format!("{}/anilist", server.url);
    req.flow_address = format!("{}/flow", server.url);
    req.accounts = vec![account("srv", &server.url, "tok", "u")];
    req.keep = false;
    let s = data::load(req).unwrap();
    assert_eq!(
        s.anime_flow_exception.as_ref().map(|e| e.code),
        Some(FlowErrorCode::JellyfinUnreachable)
    );
    assert!(
        s.anime_flow_error
            .as_deref()
            .unwrap()
            .contains("Jellyfin is down")
    );
    assert!(s.me.is_none());
    assert_eq!(
        s.entries
            .iter()
            .map(|e| (e.airing.anilist_id, e.kind, e.tracked))
            .collect::<Vec<_>>(),
        vec![
            (100, StatusKind::Aired, false),
            (901, StatusKind::Aired, false),
            (900, StatusKind::Upcoming, false)
        ]
    );
}

#[test]
fn load_no_account_animeflow_takes_says_nothing_and_keeps() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => reply_json(
            200,
            json!({"data": {"Page": {
                "pageInfo": {"hasNextPage": false},
                "airingSchedules": [anilist_row(100, 3, at, "R100")],
            }}}),
        ),
        "/flow/me" => reply_json(
            401,
            json!({"detail": "Invalid token", "code": "bad_token"}),
        ),
        _ => reply_json(404, json!({"detail": "Not found", "code": "not_found"})),
    });
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    let base = format!("{}/flow", server.url);
    for (accounts, expected_key) in [
        (Vec::new(), store::schedule_key_for(&base, None, None)),
        (
            vec![account("other", "http://localhost:1", "their-own-jellyfin", "u")],
            store::schedule_key_for(&base, Some("other"), Some("u")),
        ),
    ] {
        let mut req = LoadRequest::new(start, Arc::new(ScheduleCaches::default()));
        req.now = now;
        req.now_secs = now.timestamp() as f64;
        req.cache_dir = Some(cache_dir.clone());
        req.anilist_url = format!("{}/anilist", server.url);
        req.flow_address = base.clone();
        req.accounts = accounts;
        let s = data::load(req).unwrap();
        assert_eq!(s.anime_flow_error, None);
        assert_eq!(s.anime_flow_exception, None);
        assert_eq!(s.entries[0].kind, StatusKind::Aired);
        assert!(
            store::read_kept(&cache_dir, &expected_key).is_some(),
            "kept for {}",
            expected_key
        );
    }
    // AnimeFlow's own Jellyfin refuses: worth saying.
    let mut req = LoadRequest::new(start, Arc::new(ScheduleCaches::default()));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.anilist_url = format!("{}/anilist", server.url);
    req.flow_address = base.clone();
    req.accounts = vec![account("srv", &server.url, "expired", "u")];
    req.keep = false;
    let s = data::load(req).unwrap();
    assert_eq!(
        s.anime_flow_error.as_deref(),
        Some("AnimeFlow: sign in to Jellyfin again")
    );
}

#[test]
fn load_without_animeflow_matches_and_places_linked_jellyfin() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let later = local_time(2026, 10, 21, 20, 0);
    let asked_series = Arc::new(AtomicUsize::new(0));
    let asked_eps = Arc::new(AtomicUsize::new(0));
    let walk = Arc::clone(&asked_series);
    let eps_count = Arc::clone(&asked_eps);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => reply_json(
            200,
            json!({"data": {"Page": {
                "pageInfo": {"hasNextPage": false},
                "airingSchedules": [
                    anilist_row(100, 3, at, "R100"),
                    anilist_row(901, 1, at, "R901"),
                    anilist_row(900, 1, later, "R900"),
                ],
            }}}),
        ),
        "/Items" => {
            walk.fetch_add(1, Ordering::SeqCst);
            reply_json(
                200,
                json!({"Items": [
                    {"Id": "jf100", "Name": "R100", "Type": "Series", "ProviderIds": {}},
                    {"Id": "jf900", "Name": "Other", "Type": "Series", "ProviderIds": {"AniList": "900"}},
                ], "TotalRecordCount": 2}),
            )
        }
        "/Shows/jf100/Episodes" => {
            eps_count.fetch_add(1, Ordering::SeqCst);
            reply_json(
                200,
                json!({"Items": [
                    {"Id": "ep3", "Name": "Three", "Type": "Episode",
                     "ParentIndexNumber": 1, "IndexNumber": 3,
                     "PremiereDate": at.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                     "UserData": {"Played": true}},
                ], "TotalRecordCount": 1}),
            )
        }
        "/Shows/jf900/Episodes" => {
            eps_count.fetch_add(1, Ordering::SeqCst);
            reply_json(200, json!({"Items": [], "TotalRecordCount": 0}))
        }
        _ => reply_json(404, json!({"detail": "Not found", "code": "not_found"})),
    });
    let caches = Arc::new(ScheduleCaches::default());
    let mut req = LoadRequest::new(start, Arc::clone(&caches));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.anilist_url = format!("{}/anilist", server.url);
    req.accounts = vec![account("mine", &server.url, "tok", "u")];
    req.keep = false;
    let s = data::load(req).unwrap();
    assert_eq!(s.anime_flow_error, None);
    assert_eq!(
        s.entries
            .iter()
            .map(|e| (
                e.airing.anilist_id,
                e.kind,
                e.jellyfin_series_id.as_deref()
            ))
            .collect::<Vec<_>>(),
        vec![
            (100, StatusKind::InLibrary, Some("jf100")),
            (901, StatusKind::Aired, None),
            (900, StatusKind::Upcoming, Some("jf900")),
        ]
    );
    assert_eq!(s.entries[0].watch, Some(EpisodeWatch::new(true, 0.0)));
    assert_eq!(s.entries[0].jellyfin_server_id.as_deref(), Some("mine"));
    let seen = server.seen();
    assert_eq!(asked_series.load(Ordering::SeqCst), 1);
    assert_eq!(asked_eps.load(Ordering::SeqCst), 1);
    assert!(!seen.iter().any(|r| r.path == "/Shows/jf900/Episodes"));
    let mut req2 = LoadRequest::new(start, Arc::clone(&caches));
    req2.now = now;
    req2.now_secs = now.timestamp() as f64;
    req2.anilist_url = format!("{}/anilist", server.url);
    req2.accounts = vec![account("mine", &server.url, "tok", "u")];
    req2.keep = false;
    data::load(req2).unwrap();
    assert_eq!(asked_series.load(Ordering::SeqCst), 1, "series index kept");
}

#[test]
fn load_no_animeflow_no_address_anilist_only() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => reply_json(
            200,
            json!({"data": {"Page": {
                "pageInfo": {"hasNextPage": false},
                "airingSchedules": [
                    anilist_row(100, 3, at, "R100"),
                    anilist_row(901, 1, at, "R901"),
                    anilist_row(900, 1, local_time(2026, 10, 21, 20, 0), "R900"),
                ],
            }}}),
        ),
        _ => reply_json(404, json!({})),
    });
    let mut req = LoadRequest::new(start, Arc::new(ScheduleCaches::default()));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.anilist_url = format!("{}/anilist", server.url);
    req.flow_address = String::new();
    req.keep = false;
    let s = data::load(req).unwrap();
    assert_eq!(s.anime_flow_error, None);
    assert!(s.me.is_none());
    assert_eq!(s.entries.len(), 3);
    assert_eq!(
        s.entries.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![StatusKind::Aired, StatusKind::Aired, StatusKind::Upcoming]
    );
}

#[test]
fn load_anilist_stale_cache_then_error_and_kept_survives_failures() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let ani_down = Arc::new(AtomicBool::new(false));
    let ani_down2 = Arc::clone(&ani_down);
    let flow_status = Arc::new(AtomicUsize::new(200));
    let flow_status2 = Arc::clone(&flow_status);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => {
            if ani_down2.load(Ordering::SeqCst) {
                reply_json(500, json!({"errors": [{"message": "down"}]}))
            } else {
                reply_json(
                    200,
                    json!({"data": {"Page": {
                        "pageInfo": {"hasNextPage": false},
                        "airingSchedules": [
                            anilist_row(100, 3, at, "R100"),
                            anilist_row(901, 1, at, "R901"),
                            anilist_row(900, 1, local_time(2026, 10, 21, 20, 0), "R900"),
                        ],
                    }}}),
                )
            }
        }
        "/flow/me" => {
            if flow_status2.load(Ordering::SeqCst) == 200 {
                reply_json(
                    200,
                    json!({"user_id": "u", "name": "Me", "scopes": ["view"]}),
                )
            } else {
                reply_json(
                    503,
                    json!({"detail": "Jellyfin is down", "code": "jellyfin_unreachable"}),
                )
            }
        }
        "/flow/schedule" => {
            if flow_status2.load(Ordering::SeqCst) == 200 {
                reply_json(
                    200,
                    json!({"items": [{
                        "season": 1, "episode": 3, "anilist_id": 100, "status": "available",
                        "series_id": 7, "title": "Show", "jellyfin_series_id": "jf7",
                    }]}),
                )
            } else {
                reply_json(
                    503,
                    json!({"detail": "Jellyfin is down", "code": "jellyfin_unreachable"}),
                )
            }
        }
        "/flow/series" => reply_json(200, json!({"items": []})),
        "/flow/library" => reply_json(200, json!({"items": []})),
        "/Shows/jf7/Episodes" => reply_json(200, json!({"Items": [], "TotalRecordCount": 0})),
        _ => reply_json(404, json!({"detail": "Not found", "code": "not_found"})),
    });
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    let caches = Arc::new(ScheduleCaches::default());
    let mk = |force: bool| {
        let mut req = LoadRequest::new(start, Arc::clone(&caches));
        req.now = now;
        req.now_secs = now.timestamp() as f64;
        req.cache_dir = Some(cache_dir.clone());
        req.anilist_url = format!("{}/anilist", server.url);
        req.flow_address = format!("{}/flow", server.url);
        req.accounts = vec![account("srv", &server.url, "tok", "u")];
        req.force = force;
        req
    };
    let base = format!("{}/flow", server.url);
    let key = store::schedule_key_for(&base, Some("srv"), Some("u"));
    ani_down.store(true, Ordering::SeqCst);
    let fail = data::load(mk(false)).unwrap();
    assert!(fail.entries.is_empty());
    assert!(fail.ani_list_error.as_deref().unwrap().contains("500"));
    assert!(store::read_kept(&cache_dir, &key).is_none());
    ani_down.store(false, Ordering::SeqCst);
    let ok = data::load(mk(false)).unwrap();
    assert_eq!(ok.entries[0].kind, StatusKind::Available);
    assert!(store::read_kept(&cache_dir, &key).is_some());
    flow_status.store(503, Ordering::SeqCst);
    let degraded = data::load(mk(true)).unwrap();
    assert!(degraded.anime_flow_error.is_some());
    assert_eq!(
        store::read_kept(&cache_dir, &key)
            .unwrap()
            .snapshot
            .me
            .as_ref()
            .unwrap()
            .name,
        "Me"
    );
    flow_status.store(200, Ordering::SeqCst);
    ani_down.store(true, Ordering::SeqCst);
    let stale = data::load(mk(true)).unwrap();
    assert!(stale.ani_list_stale_since.is_some());
    assert_eq!(stale.entries.len(), 3);
    assert_eq!(
        store::read_kept(&cache_dir, &key)
            .unwrap()
            .snapshot
            .me
            .as_ref()
            .unwrap()
            .name,
        "Me"
    );
}

#[test]
fn load_overlaps_anilist_animeflow_and_jellyfin_series() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => {
            std::thread::sleep(Duration::from_millis(250));
            reply_json(
                200,
                json!({"data": {"Page": {
                    "pageInfo": {"hasNextPage": false},
                    "airingSchedules": [anilist_row(100, 3, at, "R100")],
                }}}),
            )
        }
        "/flow/me" => {
            std::thread::sleep(Duration::from_millis(80));
            reply_json(
                200,
                json!({"user_id": "u", "name": "Me", "scopes": ["view"]}),
            )
        }
        "/flow/schedule" => {
            std::thread::sleep(Duration::from_millis(250));
            reply_json(200, json!({"items": []}))
        }
        "/flow/series" => {
            std::thread::sleep(Duration::from_millis(250));
            reply_json(200, json!({"items": []}))
        }
        "/flow/library" => {
            std::thread::sleep(Duration::from_millis(150));
            reply_json(200, json!({"items": []}))
        }
        "/Items" => {
            std::thread::sleep(Duration::from_millis(250));
            reply_json(200, json!({"Items": [], "TotalRecordCount": 0}))
        }
        _ => reply_json(404, json!({})),
    });
    let mut req = LoadRequest::new(start, Arc::new(ScheduleCaches::default()));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.anilist_url = format!("{}/anilist", server.url);
    req.flow_address = format!("{}/flow", server.url);
    req.accounts = vec![account("srv", &server.url, "tok", "u")];
    req.keep = false;
    let began = Instant::now();
    let s = data::load(req).unwrap();
    let elapsed = began.elapsed();
    assert_eq!(s.entries.len(), 1);
    assert_eq!(s.me.as_ref().map(|m| m.name.as_str()), Some("Me"));
    assert!(
        elapsed < Duration::from_millis(850),
        "components must overlap, not sum (serial ~1230ms): took {elapsed:?}"
    );
    let seen = server.seen();
    for path in [
        "/anilist",
        "/flow/me",
        "/flow/schedule",
        "/flow/series",
        "/flow/library",
        "/Items",
    ] {
        assert!(seen.iter().any(|r| r.path == path), "{path} called");
    }
}

#[test]
fn load_jellyfin_episode_lookups_run_concurrently_bounded() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let inflight = Arc::new(AtomicUsize::new(0));
    let max_inflight = Arc::new(AtomicUsize::new(0));
    let inflight2 = Arc::clone(&inflight);
    let max2 = Arc::clone(&max_inflight);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => {
            let rows: Vec<Value> = (0..8)
                .map(|i| anilist_row(100 + i, 1, at, &format!("R{}", 100 + i)))
                .collect();
            reply_json(
                200,
                json!({"data": {"Page": {
                    "pageInfo": {"hasNextPage": false},
                    "airingSchedules": rows,
                }}}),
            )
        }
        "/Items" => {
            let items: Vec<Value> = (0..8)
                .map(|i| {
                    json!({
                        "Id": format!("jf{i}"),
                        "Name": format!("R{}", 100 + i),
                        "Type": "Series",
                        "ProviderIds": {"AniList": format!("{}", 100 + i)},
                    })
                })
                .collect();
            reply_json(200, json!({"Items": items, "TotalRecordCount": 8}))
        }
        path if path.starts_with("/Shows/jf") && path.ends_with("/Episodes") => {
            let cur = inflight2.fetch_add(1, Ordering::SeqCst) + 1;
            max2.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(120));
            inflight2.fetch_sub(1, Ordering::SeqCst);
            reply_json(
                200,
                json!({"Items": [
                    {"Id": "ep1", "Name": "One", "Type": "Episode",
                     "ParentIndexNumber": 1, "IndexNumber": 1,
                     "PremiereDate": at.format("%Y-%m-%dT%H:%M:%SZ").to_string()}
                ], "TotalRecordCount": 1}),
            )
        }
        _ => reply_json(404, json!({})),
    });
    let mut req = LoadRequest::new(start, Arc::new(ScheduleCaches::default()));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.anilist_url = format!("{}/anilist", server.url);
    req.accounts = vec![account("mine", &server.url, "tok", "u")];
    req.keep = false;
    let began = Instant::now();
    let s = data::load(req).unwrap();
    let elapsed = began.elapsed();
    assert_eq!(s.entries.len(), 8);
    let peak = max_inflight.load(Ordering::SeqCst);
    assert!(peak > 1, "episode lookups ran serially: peak {peak}");
    assert!(peak <= 6, "episode lookups must be bounded: peak {peak}");
    assert!(
        elapsed < Duration::from_millis(650),
        "8 x 120ms serial is 960ms; took {elapsed:?}"
    );
}

#[test]
fn load_confirm_episode_lookups_run_concurrently_bounded() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let inflight = Arc::new(AtomicUsize::new(0));
    let max_inflight = Arc::new(AtomicUsize::new(0));
    let inflight2 = Arc::clone(&inflight);
    let max2 = Arc::clone(&max_inflight);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => {
            let rows: Vec<Value> = (0..8)
                .map(|i| anilist_row(500 + i, 1, at, &format!("Main Show {i}")))
                .collect();
            reply_json(
                200,
                json!({"data": {"Page": {
                    "pageInfo": {"hasNextPage": false},
                    "airingSchedules": rows,
                }}}),
            )
        }
        "/flow/me" => reply_json(
            200,
            json!({"user_id": "u", "name": "Me", "scopes": ["view"]}),
        ),
        "/flow/schedule" => {
            let items: Vec<Value> = (0..8)
                .map(|i| {
                    json!({
                        "season": 1, "episode": 1, "anilist_id": 500 + i, "anilist_episode": 1,
                        "status": "available", "series_id": 20 + i,
                        "title": format!("S{i}"), "jellyfin_series_id": format!("cf{i}"),
                    })
                })
                .collect();
            reply_json(200, json!({"items": items}))
        }
        "/flow/series" => reply_json(200, json!({"items": []})),
        "/flow/library" => reply_json(200, json!({"items": []})),
        "/Items" => reply_json(200, json!({"Items": [], "TotalRecordCount": 0})),
        path if path.starts_with("/Shows/cf") && path.ends_with("/Episodes") => {
            let cur = inflight2.fetch_add(1, Ordering::SeqCst) + 1;
            max2.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(120));
            inflight2.fetch_sub(1, Ordering::SeqCst);
            reply_json(
                200,
                json!({"Items": [
                    {"Id": "ep1", "Name": "One", "Type": "Episode",
                     "ParentIndexNumber": 1, "IndexNumber": 1}
                ], "TotalRecordCount": 1}),
            )
        }
        _ => reply_json(404, json!({})),
    });
    let mut req = LoadRequest::new(start, Arc::new(ScheduleCaches::default()));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.anilist_url = format!("{}/anilist", server.url);
    req.flow_address = format!("{}/flow", server.url);
    req.accounts = vec![account("srv", &server.url, "tok", "u")];
    req.keep = false;
    let began = Instant::now();
    let s = data::load(req).unwrap();
    let elapsed = began.elapsed();
    assert_eq!(s.entries.len(), 8);
    assert!(
        s.entries
            .iter()
            .all(|e| e.kind == StatusKind::Available && e.jellyfin_series_id.is_some())
    );
    let peak = max_inflight.load(Ordering::SeqCst);
    assert!(peak > 1, "confirm lookups ran serially: peak {peak}");
    assert!(peak <= 6, "confirm lookups must be bounded: peak {peak}");
    assert!(
        elapsed < Duration::from_millis(650),
        "8 x 120ms serial is 960ms; took {elapsed:?}"
    );
}

#[test]
fn load_anilist_disk_cache_fresh_then_stale_after_ttl() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let calls = Arc::new(AtomicUsize::new(0));
    let down = Arc::new(AtomicBool::new(false));
    let calls2 = Arc::clone(&calls);
    let down2 = Arc::clone(&down);
    let server = FakeServer::start(move |req| {
        if req.path != "/anilist" {
            return reply_json(404, json!({}));
        }
        calls2.fetch_add(1, Ordering::SeqCst);
        if down2.load(Ordering::SeqCst) {
            reply_json(500, json!({"errors": [{"message": "down"}]}))
        } else {
            reply_json(
                200,
                json!({"data": {"Page": {
                    "pageInfo": {"hasNextPage": false},
                    "airingSchedules": [anilist_row(100, 1, at, "R100")],
                }}}),
            )
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    let mk = |now: DateTime<Utc>, caches: Arc<ScheduleCaches>| {
        let mut req = LoadRequest::new(start, caches);
        req.now = now;
        req.now_secs = now.timestamp() as f64;
        req.cache_dir = Some(cache_dir.clone());
        req.anilist_url = format!("{}/anilist", server.url);
        req.keep = false;
        req
    };
    let first = data::load(mk(now, Arc::new(ScheduleCaches::default()))).unwrap();
    assert_eq!(first.entries.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let cached = data::load(mk(
        now + chrono::Duration::minutes(30),
        Arc::new(ScheduleCaches::default()),
    ))
    .unwrap();
    assert_eq!(cached.entries.len(), 1);
    assert_eq!(cached.ani_list_stale_since, None);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "fresh disk cache must not hit the network"
    );
    down.store(true, Ordering::SeqCst);
    let stale = data::load(mk(
        now + chrono::Duration::hours(2),
        Arc::new(ScheduleCaches::default()),
    ))
    .unwrap();
    assert_eq!(stale.entries.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2, "expired disk cache refetches");
    assert_eq!(
        stale.ani_list_stale_since.map(|t| t.timestamp()),
        Some(now.timestamp())
    );
}

#[test]
fn load_deferred_writes_kept_in_background() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => reply_json(
            200,
            json!({"data": {"Page": {
                "pageInfo": {"hasNextPage": false},
                "airingSchedules": [anilist_row(100, 3, at, "R100")],
            }}}),
        ),
        "/flow/me" => reply_json(200, json!({"user_id": "u", "name": "Me", "scopes": ["view"]})),
        "/flow/schedule" => reply_json(
            200,
            json!({"items": [{
                "season": 1, "episode": 3, "anilist_id": 100, "status": "available",
                "series_id": 7, "title": "Show", "jellyfin_series_id": "jf7",
            }]}),
        ),
        "/flow/series" => reply_json(200, json!({"items": []})),
        "/flow/library" => reply_json(200, json!({"items": []})),
        "/Shows/jf7/Episodes" => reply_json(200, json!({"Items": [], "TotalRecordCount": 0})),
        _ => reply_json(404, json!({})),
    });
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    let mut req = LoadRequest::new(start, Arc::new(ScheduleCaches::default()));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.cache_dir = Some(cache_dir.clone());
    req.anilist_url = format!("{}/anilist", server.url);
    req.flow_address = format!("{}/flow", server.url);
    req.accounts = vec![account("srv", &server.url, "tok", "u")];
    let s = data::load_deferred(req).unwrap();
    assert_eq!(s.entries.len(), 1);
    let key = store::schedule_key_for(
        &format!("{}/flow", server.url),
        Some("srv"),
        Some("u"),
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(kept) = store::read_kept(&cache_dir, &key) {
            assert_eq!(kept.snapshot.entries.len(), 1);
            break;
        }
        assert!(Instant::now() < deadline, "kept not written in background");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn flow_numbering_uses_fresh_series_detail_and_resolves_episode() {
    let server = FakeServer::start(|req| match req.path.as_str() {
        "/api/app/v1/series/8" => reply_json(
            200,
            json!({
                "series_id": 8, "title": "Missing Show",
                "episodes": [
                    {"season": 2, "episode": 1, "absolute": 5, "anilist_id": 222, "status": "missing"},
                ],
            }),
        ),
        "/Shows/jf7/Episodes" => reply_json(
            200,
            json!({"Items": [
                {"Id": "ep2", "Name": "Two", "Type": "Episode", "SeriesName": "Avail Show",
                 "IndexNumber": 2, "ParentIndexNumber": 1, "UserData": {"Played": true}},
                {"Id": "ep3", "Name": "Three", "Type": "Episode", "SeriesName": "Avail Show",
                 "IndexNumber": 1, "ParentIndexNumber": 2, "RunTimeTicks": 1000,
                 "UserData": {"PlaybackPositionTicks": 250}},
            ], "TotalRecordCount": 2}),
        ),
        _ => reply_json(404, json!({"code": "not_found", "detail": "nope"})),
    });
    let base = format!("{}/api/app/v1", server.url);
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let flow = FlowClient::with_token(base.clone(), "t", cache);
    let mut entry = untracked_entry(airing(222, 5, Utc::now()), Utc::now());
    entry.tracked = true;
    entry.series_id = Some(8);
    entry.season = Some(1);
    entry.jellyfin_episode = Some(5);
    assert_eq!(data::flow_numbering(Some(&flow), &entry).unwrap(), (2, 1));

    // Fallback when the detail cannot be read (non-auth error).
    let bad = entry.clone();
    let mut bad2 = bad.clone();
    bad2.series_id = Some(999);
    bad2.season = Some(3);
    bad2.jellyfin_episode = Some(7);
    assert_eq!(
        data::flow_numbering(Some(&flow), &bad2).unwrap(),
        (3, 7)
    );

    // Auth errors rethrow.
    let auth_server = FakeServer::start(|_| {
        reply_json(401, json!({"detail": "Invalid token", "code": "bad_token"}))
    });
    let cache2 = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let auth_flow = FlowClient::with_token(
        format!("{}/api/app/v1", auth_server.url),
        "t",
        cache2,
    );
    let err = data::flow_numbering(Some(&auth_flow), &bad).unwrap_err();
    assert_eq!(err.code, FlowErrorCode::BadToken);

    // Resolve a fresh Jellyfin episode using AnimeFlow's numbering.
    let accounts = vec![account("srv", &server.url, "tok", "uid")];
    entry.airing.anilist_id = 222;
    entry.airing.episode = 5;
    entry.jellyfin_series_id = Some("jf7".into());
    let resolved = data::resolve_jellyfin_episode(
        &accounts,
        None,
        &base,
        Some("t"),
        Some(&flow),
        &entry,
    )
    .unwrap();
    assert_eq!(resolved.item_id, "ep3");
    assert_eq!(resolved.server_id, "srv");
}

// ------------------------------------------------------------- UI and drag tests

fn schedule_runtime() -> rune::Runtime<crate::state::State> {
    let env = rune::Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = rune::Runtime::new(
        crate::state::State::default(),
        crate::view::view,
        (1280.0, 720.0),
        env,
    );
    rt.set_wheel_glide(false);
    rt.frame(0.0);
    rt.update(|s, _| demo(s));
    rt.frame(0.0);
    rt.update(|s, tx| {
        let x = s.schedule_today_x();
        tx.scroll_to_instant("schedule-board", x, 0.0);
    });
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    rt
}

#[test]
fn day_index_follows_snapshot_replacement_and_preserves_entry_indices() {
    let mut s = State::default();
    demo(&mut s);
    let b = &mut s.schedule;
    b.filter = Filter::All;
    b.niche = true;
    let mut snap = b.snapshot.clone().unwrap();
    let day = snap.entries[0].airing.local_day();
    assert_eq!(b.day_entries(day).next().unwrap().0, 0);
    snap.entries[0].airing.time = at_local_day(day + Days::new(1), 12);
    b.replace_snapshot(Some(snap));
    assert!(b.day_entries(day).all(|(index, _)| index != 0));
    assert_eq!(b.day_entries(day + Days::new(1)).next().unwrap().0, 0);
    b.replace_snapshot(None);
    assert_eq!(b.day_entries(day).count(), 0);
}

fn wrap_runtime(width: f32) -> rune::Runtime<crate::state::State> {
    wrap_runtime_with(width, |_| {})
}

fn wrap_runtime_with(
    width: f32,
    edit: impl FnOnce(&mut crate::state::State),
) -> rune::Runtime<crate::state::State> {
    let env = rune::Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = rune::Runtime::new(
        crate::state::State::default(),
        crate::view::view,
        (width, 720.0),
        env,
    );
    rt.set_wheel_glide(false);
    rt.frame(0.0);
    rt.update(|s, _| {
        demo(s);
        s.schedule.wrap = true;
        edit(s);
    });
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    rt.update(|s, tx| {
        let x = s.schedule_today_x();
        tx.scroll_to_instant("schedule-board", x, 0.0);
    });
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    rt
}

fn at_local_day(day: chrono::NaiveDate, hour: u32) -> DateTime<Utc> {
    Local
        .from_local_datetime(&day.and_hms_opt(hour, 0, 0).expect("valid local time"))
        .single()
        .expect("unambiguous local time")
        .with_timezone(&Utc)
}

fn demo_today_entries(s: &mut crate::state::State, take: usize) {
    let today = Local::now().date_naive();
    let snap = s.schedule.snapshot.as_mut().expect("demo snapshot");
    snap.entries = snap
        .entries
        .iter()
        .take(take)
        .cloned()
        .map(|mut e| {
            e.airing.time = at_local_day(today, 9 + e.airing.anilist_id as u32);
            e
        })
        .collect();
}

fn day_card_key(day: chrono::NaiveDate, col: usize) -> String {
    format!(
        "day-col-{}-{}-{}-{col}",
        chrono::Datelike::year(&day),
        chrono::Datelike::month(&day),
        chrono::Datelike::day(&day)
    )
}

fn day_cards_key(day: chrono::NaiveDate) -> String {
    format!(
        "schedule-cards-{}-{}-{}",
        chrono::Datelike::year(&day),
        chrono::Datelike::month(&day),
        chrono::Datelike::day(&day)
    )
}

fn element_scroll_axes(
    rt: &rune::Runtime<crate::state::State>,
    key: &str,
) -> Option<[bool; 2]> {
    rt.elements()
        .iter()
        .find(|e| e.key.as_deref() == Some(key))
        .map(|e| e.scroll_axes)
}

fn rects_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] < b[0] + b[2] - 0.5
        && b[0] < a[0] + a[2] - 0.5
        && a[1] < b[1] + b[3] - 0.5
        && b[1] < a[1] + a[3] - 0.5
}

fn element_rect(rt: &rune::Runtime<crate::state::State>, key: &str) -> Option<[f32; 4]> {
    rt.elements()
        .iter()
        .find(|e| e.key.as_deref() == Some(key))
        .map(|e| e.rect)
}

fn tap_key(rt: &mut rune::Runtime<crate::state::State>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is mounted"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    for _ in 0..6 {
        rt.frame(1.0 / 60.0);
    }
}

fn drag_left(
    rt: &mut rune::Runtime<crate::state::State>,
    x: f32,
    y: f32,
    steps: usize,
) {
    rt.pointer_down(x, y);
    for step in 1..=steps {
        rt.pointer_move(x - step as f32 * 20.0, y);
        rt.frame(1.0 / 60.0);
    }
    rt.pointer_up(x - steps as f32 * 20.0, y);
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
}

#[test]
fn schedule_long_day_mounts_only_nearby_cards_and_reaches_the_last_row() {
    let mut rt = schedule_runtime();
    let today = Local::now().date_naive();
    let key = day_cards_key(today);
    rt.update(|s, _| {
        let mut snap = s.schedule.snapshot.clone().unwrap();
        let first = snap.entries[0].clone();
        snap.entries = (0..100).map(|i| {
            let mut entry = first.clone();
            entry.airing.anilist_id = 900 + i;
            entry.airing.episode = 1;
            entry.airing.time = at_local_day(today, 12);
            entry
        }).collect();
        s.schedule.replace_snapshot(Some(snap));
    });
    for _ in 0..4 { rt.frame(1.0 / 60.0); }
    assert!(rt.find("card-900-1").is_some());
    assert!(rt.find("card-950-1").is_none());
    assert!(rt.find("card-999-1").is_none());
    let normal = rt.scroll_max_f64(&key).unwrap().1;
    assert!(normal > 17000.0);
    rt.update(|_, tx| tx.scroll_to_instant(&key, 0.0, 50000.0));
    for _ in 0..4 { rt.frame(1.0 / 60.0); }
    assert!(rt.find("card-999-1").is_some());
    assert!(rt.find("card-900-1").is_none());
    tap_key(&mut rt, "schedule-compact");
    for _ in 0..20 { rt.frame(1.0 / 60.0); }
    let compact = rt.scroll_max_f64(&key).unwrap().1;
    assert!(compact > 5000.0 && compact < normal / 2.0);
    rt.update(|_, tx| tx.scroll_to_instant(&key, 0.0, 50000.0));
    for _ in 0..4 { rt.frame(1.0 / 60.0); }
    assert!(rt.find("card-999-1").is_some());
    assert!(rt.find("card-950-1").is_none());
}

#[test]
fn schedule_page_mounts_controls_cards_and_toggles_views() {
    let mut rt = schedule_runtime();
    for key in [
        "schedule-screen",
        "schedule-header",
        "schedule-filter",
        "schedule-filter-jellyfin",
        "schedule-filter-all",
        "schedule-compact",
        "schedule-today",
        "schedule-refresh",
        "schedule-requests",
        "schedule-animeflow",
        "schedule-board",
        "card-1-7",
        "action-1-7",
        "watched-1-7",
        "card-2-3",
        "card-3-12",
        "card-4-4",
    ] {
        assert!(rt.find(key).is_some(), "{key} mounted");
    }
    assert!(rt.find("card-7-1").is_none());
    assert!(rt.find("card-12-1").is_none());
    assert!(rt.find("schedule-niche").is_none());

    assert!(rt.find("action-6-2").is_some(), "Request button mounted");
    tap_key(&mut rt, "action-6-2");
    assert!(rt
        .state
        .schedule
        .requested
        .contains(&"6#2".to_owned()));

    tap_key(&mut rt, "schedule-filter-all");
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("card-7-1").is_some());
    assert!(rt.find("card-12-1").is_some());
    assert!(rt.find("schedule-niche").is_some());
    assert!(
        rt.find("action-7-1").is_some(),
        "Request series button mounted"
    );
    tap_key(&mut rt, "action-7-1");
    assert!(rt
        .state
        .schedule
        .requested
        .contains(&"series:7".to_owned()));

    let (tall, _) = rt.presented("card-1-7").expect("normal card presented");
    assert!(tall[3] > 100.0, "normal card height {}", tall[3]);
    tap_key(&mut rt, "schedule-compact");
    assert!(rt.state.schedule.compact, "compact toggled");
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
    let (short, _) = rt.presented("card-1-7").expect("compact card presented");
    assert!(short[3] < 80.0, "compact card height {}", short[3]);
    assert!(
        rt.find("action-1-7").is_none(),
        "compact play has no big action button"
    );

    tap_key(&mut rt, "schedule-requests");
    for key in [
        "requests-sheet",
        "request-1",
        "request-2",
        "retry-1",
        "decline-2",
    ] {
        assert!(rt.find(key).is_some(), "{key} mounted in sheet");
    }
    assert!(rt.find("retry-2").is_none());
    assert!(rt.find("decline-1").is_none());
    tap_key(&mut rt, "retry-1");
    assert!(
        rt.find("retry-1").is_none(),
        "retry approved the failed request"
    );
    assert!(
        rt.find("decline-1").is_some(),
        "approved request can now be declined"
    );
    tap_key(&mut rt, "requests-close");
    assert!(rt.find("requests-sheet").is_none());
}

fn poll_at(rt: &mut rune::Runtime<crate::state::State>, t: f64) {
    rt.update(|s, tx| {
        s.poll_schedule(t, tx);
    });
    rt.frame(1.0 / 60.0);
}

#[test]
fn schedule_board_and_columns_scroll_independently() {
    let mut rt = schedule_runtime();
    let today = Local::now().date_naive();
    let cards_key = format!(
        "schedule-cards-{}-{}-{}",
        chrono::Datelike::year(&today),
        chrono::Datelike::month(&today),
        chrono::Datelike::day(&today)
    );
    let (board_x, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!(board_x > 0.0, "opened on today: board x={board_x}");
    let (_, cards_y0) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    assert_eq!(cards_y0, 0.0);

    rt.wheel(120.0, 360.0, -160.0);
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let (_, cards_y) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    assert!(cards_y > 20.0, "column scrolled vertically: {cards_y}");
    let (board_x2, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!(
        (board_x2 - board_x).abs() < 0.5,
        "board did not move: {board_x2}"
    );

    rt.wheel_xy(600.0, 360.0, -200.0, 0.0);
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let (board_x3, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!(
        board_x3 > board_x2 + 10.0,
        "board scrolled sideways: {board_x3}"
    );
    let (_, cards_y2) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    assert!(
        (cards_y2 - cards_y).abs() < 0.5,
        "column stayed put: {cards_y2}"
    );

    rt.update(|_, tx| tx.scroll_to_instant("schedule-board", 0.0, 0.0));
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    let (at_zero, _) = rt.scroll_offset_f64("schedule-board").unwrap_or((0.0, 0.0));
    assert_eq!(at_zero, 0.0);
    tap_key(&mut rt, "schedule-today");
    for _ in 0..200 {
        rt.frame(1.0 / 60.0);
    }
    let (back, _) = rt.scroll_offset_f64("schedule-board").unwrap_or((0.0, 0.0));
    let want = f64::from(rt.state.schedule_today_x());
    assert!((back - want).abs() < 2.0, "today jump back: {back} vs {want}");
}

#[test]
fn schedule_board_mouse_drag_scrolls_sideways_not_columns() {
    let mut rt = schedule_runtime();
    let today = Local::now().date_naive();
    let cards_key = format!(
        "schedule-cards-{}-{}-{}",
        chrono::Datelike::year(&today),
        chrono::Datelike::month(&today),
        chrono::Datelike::day(&today)
    );
    let (board_x, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    let (_, cards_y) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    rt.pointer_down(220.0, 360.0);
    for step in 1..=6 {
        rt.pointer_move(220.0 - step as f32 * 20.0, 360.0);
        rt.frame(1.0 / 60.0);
    }
    rt.pointer_up(100.0, 360.0);
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let (board_after, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!(
        board_after > board_x + 10.0,
        "board mouse drag: {board_x} -> {board_after}"
    );
    let (_, cards_y_after) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    assert!((cards_y_after - cards_y).abs() < 0.5);
    let (bx, _) = (board_after, 0.0);
    rt.pointer_down(320.0, 320.0);
    for step in 1..=5 {
        rt.pointer_move(320.0, 320.0 + step as f32 * 20.0);
        rt.frame(1.0 / 60.0);
    }
    rt.pointer_up(320.0, 420.0);
    for _ in 0..6 {
        rt.frame(1.0 / 60.0);
    }
    let (_, cards_y_after2) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    assert!((cards_y_after2 - cards_y_after).abs() < 0.5);
    let (board_after2, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!((board_after2 - bx).abs() < 5.0);
    // A mouse drag past the left edge clamps at 0 (no rubber-band overscroll).
    rt.update(|_, tx| tx.scroll_to_instant("schedule-board", 0.0, 0.0));
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    rt.pointer_down(300.0, 360.0);
    for step in 1..=5 {
        rt.pointer_move(300.0 + step as f32 * 20.0, 360.0);
        rt.frame(1.0 / 60.0);
    }
    rt.pointer_up(400.0, 360.0);
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let (clamped, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!(clamped.abs() < 0.5, "drag at left bound clamps at 0: {clamped}");
}

#[test]
fn schedule_drag_tracks_one_to_one_then_coasts_and_wheel_takes_over() {
    let mut rt = schedule_runtime();
    rt.update(|s, _| {
        s.schedule.was_visible = true;
        s.schedule.pending_jump = false;
    });
    let (start_x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(start_x > 100.0);
    rt.pointer_down(600.0, 360.0);
    for step in 1..=6 {
        rt.pointer_move(600.0 - step as f32 * 20.0, 360.0);
        rt.frame(1.0 / 60.0);
        let (x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
        let want = start_x + step as f64 * 20.0;
        assert!((x - want).abs() < 1.0, "drag step {step}: {x} vs {want}");
    }
    let release_x = start_x + 120.0;
    rt.pointer_up(480.0, 360.0);
    rt.frame(1.0 / 60.0);
    let mut t = 0.1;
    let mut coast_x = release_x;
    for _ in 0..6 {
        poll_at(&mut rt, t);
        t += 1.0 / 60.0;
        let (x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
        coast_x = x;
    }
    assert!(
        coast_x > release_x + 20.0,
        "momentum coasted: release {release_x} -> {coast_x}"
    );
    let before_wheel = coast_x;
    rt.wheel_event(
        rune::WheelEvent::new(-120.0, 0.0)
            .at(600.0, 360.0)
            .notch(true),
    );
    rt.frame(1.0 / 60.0);
    let (after_one, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(
        after_one >= before_wheel - 1.0 && after_one <= before_wheel + 120.0 + 1.0,
        "wheel handoff smooth: before {before_wheel}, after {after_one}"
    );
    for _ in 0..120 {
        rt.frame(1.0 / 60.0);
    }
    let (settled, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(
        settled > before_wheel + 10.0,
        "wheel moved board sideways: {before_wheel} -> {settled}"
    );
    let mut t2 = 10.0;
    for _ in 0..10 {
        poll_at(&mut rt, t2);
        t2 += 1.0 / 60.0;
    }
    let (after_poll, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(
        (after_poll - settled).abs() < 1.0,
        "coast stopped after wheel: {settled} -> {after_poll}"
    );
}

#[test]
fn schedule_drag_fling_paused_before_release_does_not_coast() {
    let mut rt = schedule_runtime();
    rt.update(|s, _| {
        s.schedule.was_visible = true;
        s.schedule.pending_jump = false;
    });
    let (start_x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(start_x > 100.0);
    rt.pointer_down(600.0, 360.0);
    for step in 1..=6 {
        rt.pointer_move(600.0 - step as f32 * 20.0, 360.0);
        rt.frame(1.0 / 60.0);
    }
    let (moved_x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!((moved_x - (start_x + 120.0)).abs() < 1.0);
    for _ in 0..12 {
        rt.frame(1.0 / 60.0);
    }
    rt.pointer_up(480.0, 360.0);
    rt.frame(1.0 / 60.0);
    let mut t = 1.0;
    for _ in 0..20 {
        poll_at(&mut rt, t);
        t += 1.0 / 60.0;
    }
    let (after, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(
        (after - moved_x).abs() < 1.0,
        "paused release must not coast: {moved_x} -> {after}"
    );
}

#[test]
fn schedule_drag_slowing_movements_reduce_momentum() {
    let coast = |step_px: f32| -> f64 {
        let mut rt = schedule_runtime();
        rt.update(|s, _| {
            s.schedule.was_visible = true;
            s.schedule.pending_jump = false;
        });
        rt.pointer_down(600.0, 360.0);
        for step in 1..=6 {
            rt.pointer_move(600.0 - step as f32 * step_px, 360.0);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(600.0 - 6.0 * step_px, 360.0);
        rt.frame(1.0 / 60.0);
        let (release_x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
        let mut t = 1.0;
        for _ in 0..30 {
            poll_at(&mut rt, t);
            t += 1.0 / 60.0;
        }
        let (end_x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
        end_x - release_x
    };
    let fast = coast(20.0);
    let slow = coast(4.0);
    assert!(fast > 20.0, "fast fling continues: {fast}");
    assert!(
        slow < fast * 0.5,
        "slowing movement reduces momentum: slow {slow} vs fast {fast}"
    );
}

#[test]
fn schedule_card_tap_still_activates_after_drag_physics() {
    let mut rt = schedule_runtime();
    assert!(rt.find("action-6-2").is_some());
    tap_key(&mut rt, "action-6-2");
    assert!(rt.state.schedule.requested.contains(&"6#2".to_owned()));
    let (cx, cy) = rt.find("card-1-7").unwrap();
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    for _ in 0..6 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(
        rt.state.toasts.current().map(|t| t.text.as_str()),
        Some("Demo: playing episode")
    );
}

#[test]
fn schedule_board_drag_from_play_button_scrolls_without_playing() {
    let mut rt = schedule_runtime();
    let (board_x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    let (px, py) = rt.find("action-1-7").expect("Play button mounted");
    drag_left(&mut rt, px, py, 6);
    let (board_after, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(
        board_after > board_x + 80.0,
        "drag from Play scrolled the board: {board_x} -> {board_after}"
    );
    assert!(
        rt.state.toasts.current().is_none(),
        "drag from Play did not play: {:?}",
        rt.state.toasts.current().map(|t| t.text.as_str())
    );
    rt.update(|s, tx| {
        let x = s.schedule_today_x();
        tx.scroll_to_instant("schedule-board", x, 0.0);
    });
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    tap_key(&mut rt, "action-1-7");
    assert_eq!(
        rt.state.toasts.current().map(|t| t.text.as_str()),
        Some("Demo: playing episode"),
        "plain Play click still fires after drag physics"
    );
}

#[test]
fn schedule_board_drag_from_request_button_scrolls_without_requesting() {
    let mut rt = schedule_runtime();
    let (board_x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    let (px, py) = rt.find("action-6-2").expect("Request button mounted");
    drag_left(&mut rt, px, py, 6);
    let (board_after, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(
        board_after > board_x + 80.0,
        "drag from Request scrolled the board: {board_x} -> {board_after}"
    );
    assert!(
        !rt.state.schedule.requested.contains(&"6#2".to_owned()),
        "drag from Request did not request"
    );
    assert!(rt.state.toasts.current().is_none());
    rt.update(|s, tx| {
        let x = s.schedule_today_x();
        tx.scroll_to_instant("schedule-board", x, 0.0);
    });
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    tap_key(&mut rt, "action-6-2");
    assert!(
        rt.state.schedule.requested.contains(&"6#2".to_owned()),
        "plain Request click still fires"
    );
}

#[test]
fn schedule_board_drag_from_compact_request_icon_scrolls_without_requesting() {
    let mut rt = schedule_runtime();
    rt.update(|s, _| s.schedule.compact = true);
    for _ in 0..6 {
        rt.frame(1.0 / 60.0);
    }
    let (board_x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    let (px, py) = rt.find("action-6-2").expect("compact request icon mounted");
    drag_left(&mut rt, px, py, 6);
    let (board_after, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(
        board_after > board_x + 80.0,
        "drag from compact request icon scrolled the board: {board_x} -> {board_after}"
    );
    assert!(
        !rt.state.schedule.requested.contains(&"6#2".to_owned()),
        "drag from compact request icon did not request"
    );
    rt.update(|s, tx| {
        let x = s.schedule_today_x();
        tx.scroll_to_instant("schedule-board", x, 0.0);
    });
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    tap_key(&mut rt, "action-6-2");
    assert!(
        rt.state.schedule.requested.contains(&"6#2".to_owned()),
        "compact request icon click still fires"
    );
}

#[test]
fn wrapped_day_reuses_packing_until_geometry_filter_or_snapshot_changes() {
    let mut s = State::default();
    demo(&mut s);
    demo_today_entries(&mut s, 5);
    s.schedule.filter = Filter::All;
    s.schedule.niche = true;
    s.schedule.board_h = 250.0;
    let index = today_index(s.schedule.start) as usize;
    let first = s.wrapped_day(index);
    assert_eq!(first.columns.len(), 5);
    assert_eq!(s.schedule_wrap_day_width(index), wrap_day_width(5));
    assert!(Arc::ptr_eq(&first, &s.wrapped_day(index)));
    s.schedule.board_h = 2000.0;
    let tall = s.wrapped_day(index);
    assert_eq!(tall.columns.len(), 1);
    s.schedule.compact = !s.schedule.compact;
    let compact = s.wrapped_day(index);
    assert!(!Arc::ptr_eq(&tall, &compact));
    s.schedule.niche = false;
    let popular = s.wrapped_day(index);
    assert!(!Arc::ptr_eq(&compact, &popular));
    s.schedule.filter = Filter::Jellyfin;
    let filtered = s.wrapped_day(index);
    assert!(!Arc::ptr_eq(&popular, &filtered));
    assert_eq!(s.schedule.wrapped.borrow().len(), 1);
    s.schedule.replace_snapshot(None);
    assert!(s.wrapped_day(index).columns.is_empty());
}

#[test]
fn schedule_wrap_packs_day_cards_into_columns_without_inner_scroll() {
    let mut rt = wrap_runtime_with(1280.0, |s| demo_today_entries(s, 5));
    let today = Local::now().date_naive();
    let start = rt.state.schedule.start;
    assert!(rt.state.schedule.board_h > 0.0, "board height measured");
    assert_eq!(
        wrap_day_columns(
            &[
                CARD_H_ACTION,
                CARD_H_NORMAL,
                CARD_H_NORMAL,
                CARD_H_NORMAL,
                CARD_H_NORMAL
            ],
            false,
            wrap_avail_h(rt.state.schedule.board_h),
        ),
        2,
        "5 demo cards pack into 2 columns at 1280x720"
    );
    let day_rect = element_rect(&rt, &day_column_key(today)).expect("today day mounted");
    assert!(
        day_rect[2] > COLUMN_WIDTH + 100.0,
        "today with 5 cards widens to card columns: {}",
        day_rect[2]
    );
    assert!(
        (day_rect[2] - wrap_day_width(2)).abs() < 1.0,
        "today width {} vs two card columns {}",
        day_rect[2],
        wrap_day_width(2)
    );
    let col0 = element_rect(&rt, &day_card_key(today, 0)).expect("first card column");
    let col1 = element_rect(&rt, &day_card_key(today, 1)).expect("second card column");
    assert!(
        rt.find(&day_card_key(today, 2)).is_none(),
        "no third card column for 5 cards"
    );
    assert!(
        (col0[2] - CARD_WIDTH).abs() < 1.0 && (col1[2] - CARD_WIDTH).abs() < 1.0,
        "card columns keep 236pt card width: {col0:?} {col1:?}"
    );
    assert!(
        (col1[0] - (col0[0] + CARD_WIDTH + CARD_COL_GAP)).abs() < 1.0,
        "card columns separated by inner gap: {col0:?} {col1:?}"
    );
    assert!(
        (col0[1] - col1[1]).abs() < 1.0,
        "card columns top-aligned: {col0:?} {col1:?}"
    );
    let card_keys = [
        "card-1-7", "card-2-3", "card-3-12", "card-4-4", "card-5-1",
    ];
    let cards: Vec<[f32; 4]> = card_keys
        .iter()
        .map(|k| element_rect(&rt, k).unwrap_or_else(|| panic!("{k} mounted")))
        .collect();
    assert!(
        (cards[0][3] - CARD_H_ACTION).abs() < 0.75,
        "action card height {} vs {}",
        cards[0][3],
        CARD_H_ACTION
    );
    assert!(
        (cards[1][3] - CARD_H_NORMAL).abs() < 0.75,
        "plain card height {} vs {}",
        cards[1][3],
        CARD_H_NORMAL
    );
    for (key, r) in card_keys.iter().zip(&cards) {
        assert!(
            r[0] >= day_rect[0] - 0.5
                && r[0] + r[2] <= day_rect[0] + day_rect[2] + 0.5
                && r[1] >= day_rect[1] - 0.5
                && r[1] + r[3] <= day_rect[1] + day_rect[3] + 0.5,
            "{key} clipped outside day: card {r:?} day {day_rect:?}"
        );
    }
    for i in 0..cards.len() {
        for j in (i + 1)..cards.len() {
            assert!(
                !rects_overlap(cards[i], cards[j]),
                "cards overlap: {i} {:?} vs {j} {:?}",
                cards[i],
                cards[j]
            );
        }
    }
    // Column-major: cards 1-3 fill column 0 down, cards 4-5 start column 1 at the top.
    for idx in 0..3 {
        let r = cards[idx];
        assert!(
            r[0] >= col0[0] - 0.5 && r[0] + r[2] <= col0[0] + col0[2] + 0.5,
            "card {idx} in column 0: {r:?} vs {col0:?}"
        );
    }
    assert!(cards[1][1] > cards[0][1] + cards[0][3] - 0.5);
    assert!(cards[2][1] > cards[1][1] + cards[1][3] - 0.5);
    for idx in 3..5 {
        let r = cards[idx];
        assert!(
            r[0] >= col1[0] - 0.5 && r[0] + r[2] <= col1[0] + col1[2] + 0.5,
            "card {idx} in column 1: {r:?} vs {col1:?}"
        );
    }
    assert!(
        (cards[3][1] - cards[0][1]).abs() < 1.0,
        "second column starts at the top: {:?} vs {:?}",
        cards[3],
        cards[0]
    );
    assert!(cards[4][1] > cards[3][1] + cards[3][3] - 0.5);

    let cards_key = day_cards_key(today);
    assert_eq!(
        element_scroll_axes(&rt, &cards_key),
        Some([false, false]),
        "wrapped day cards have no inner vertical scroll"
    );
    assert_eq!(rt.state.scroll_values(&cards_key), [0.0; 4]);
    assert_eq!(
        element_scroll_axes(&rt, "schedule-board"),
        Some([true, false]),
        "board remains horizontal scroll"
    );

    let next_day = today + Days::new(1);
    if next_day < start + Days::new(28) {
        let next = element_rect(&rt, &day_column_key(next_day)).expect("neighbor day mounted");
        assert!(
            (next[2] - COLUMN_WIDTH).abs() < 1.0,
            "empty neighbor keeps 252pt width: {}",
            next[2]
        );
        assert!(
            (next[0] - (day_rect[0] + day_rect[2] + COLUMN_GAP)).abs() < 1.0,
            "neighbor follows widened day: {next:?} after {day_rect:?}"
        );
        assert!(
            (next[1] - day_rect[1]).abs() < 1.0,
            "neighbors share one horizontal strip: {next:?} {day_rect:?}"
        );
    }
}

#[test]
fn schedule_wrap_single_card_day_keeps_252_width() {
    let mut rt = wrap_runtime_with(1280.0, |s| demo_today_entries(s, 1));
    let today = Local::now().date_naive();
    let day_rect = element_rect(&rt, &day_column_key(today)).expect("today day mounted");
    assert!(
        (day_rect[2] - COLUMN_WIDTH).abs() < 1.0,
        "single-card day stays 252pt: {}",
        day_rect[2]
    );
    let col0 = element_rect(&rt, &day_card_key(today, 0)).expect("one card column");
    assert!(
        (col0[2] - CARD_WIDTH).abs() < 1.0,
        "single card column keeps 236pt card width: {col0:?}"
    );
    assert!(
        rt.find(&day_card_key(today, 1)).is_none(),
        "single-card day has one card column"
    );
    let card = element_rect(&rt, "card-1-7").expect("single card mounted");
    assert!(card[0] >= day_rect[0] - 0.5);
    assert!(card[0] + card[2] <= day_rect[0] + day_rect[2] + 0.5);
    assert_eq!(
        element_scroll_axes(&rt, &day_cards_key(today)),
        Some([false, false]),
        "single-card wrapped day has no inner scroll"
    );
}

#[test]
fn schedule_wrap_compact_packs_more_cards_into_columns() {
    let mut rt = wrap_runtime_with(1280.0, |s| {
        let today = Local::now().date_naive();
        let snap = s.schedule.snapshot.as_mut().expect("demo snapshot");
        let base = snap.entries[0].clone();
        let mut list = Vec::new();
        for i in 0..10i64 {
            let mut e = base.clone();
            e.airing.anilist_id = 900 + i;
            e.airing.episode = 1;
            e.airing.title = format!("Compact {i}");
            e.airing.time = at_local_day(today, 10 + i as u32);
            e.kind = StatusKind::Missing;
            e.reason = None;
            e.last_searched = None;
            e.watch = None;
            e.jellyfin_series_id = None;
            e.tracked = true;
            list.push(e);
        }
        snap.entries = list;
        s.schedule.compact = true;
    });
    let today = Local::now().date_naive();
    let day_rect = element_rect(&rt, &day_column_key(today)).expect("today day mounted");
    assert!(
        day_rect[2] > COLUMN_WIDTH + 100.0,
        "10 compact cards widen the day: {}",
        day_rect[2]
    );
    assert!(
        rt.find(&day_card_key(today, 1)).is_some(),
        "compact day uses a second card column"
    );
    let card = element_rect(&rt, "card-900-1").expect("compact card mounted");
    assert!(
        (card[3] - CARD_H_COMPACT).abs() < 0.75,
        "compact wrap card height {} vs {}",
        card[3],
        CARD_H_COMPACT
    );
    let col1 = element_rect(&rt, &day_card_key(today, 1)).expect("second compact column");
    let col0 = element_rect(&rt, &day_card_key(today, 0)).expect("first compact column");
    assert!(col1[0] > col0[0] + CARD_WIDTH);
    let top_of_col1 = element_rect(&rt, "card-908-1").expect("9th card starts column 1");
    let bottom_of_col0 = element_rect(&rt, "card-907-1").expect("8th card ends column 0");
    assert!(
        top_of_col1[0] >= col1[0] - 0.5 && top_of_col1[0] + top_of_col1[2] <= col1[0] + col1[2] + 0.5,
        "9th compact card flows to column 1: {top_of_col1:?} {col1:?}"
    );
    assert!(
        bottom_of_col0[0] >= col0[0] - 0.5 && bottom_of_col0[0] + bottom_of_col0[2] <= col0[0] + col0[2] + 0.5,
        "8th compact card stays in column 0: {bottom_of_col0:?} {col0:?}"
    );
    assert!((top_of_col1[1] - card[1]).abs() < 1.0, "column 1 starts at top");
    for i in 0..10 {
        let r = element_rect(&rt, &format!("card-{}-1", 900 + i)).expect("compact card mounted");
        assert!(
            r[0] >= day_rect[0] - 0.5
                && r[0] + r[2] <= day_rect[0] + day_rect[2] + 0.5
                && r[1] >= day_rect[1] - 0.5
                && r[1] + r[3] <= day_rect[1] + day_rect[3] + 0.5,
            "compact card {i} clipped outside day: {r:?} day {day_rect:?}"
        );
    }
    assert_eq!(
        element_scroll_axes(&rt, &day_cards_key(today)),
        Some([false, false]),
        "compact wrapped day has no inner scroll"
    );
}

#[test]
fn schedule_wrap_scrolls_horizontally_and_today_jumps() {
    let mut rt = wrap_runtime(1280.0);
    let start = rt.state.schedule.start;
    let today = Local::now().date_naive();
    let (max_x, max_y) = rt.scroll_max_f64("schedule-board").expect("board scrolls");
    assert!(max_x > 0.0, "wrapped board scrolls horizontally: max_x={max_x}");
    assert_eq!(max_y, 0.0, "wrapped board never scrolls vertically");
    let today_x = f64::from(rt.state.schedule_today_x());
    let (x0, y0) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!((x0 - today_x).abs() < 1.0, "opened on wrapped today x {x0} vs {today_x}");
    assert_eq!(y0, 0.0);

    // Horizontal wheel and drag move the board sideways, never vertically.
    rt.wheel_xy(600.0, 360.0, -200.0, 0.0);
    for _ in 0..12 {
        rt.frame(1.0 / 60.0);
    }
    let (x_wheel, y_wheel) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(x_wheel > x0 + 10.0, "wheel moved wrapped board sideways: {x0} -> {x_wheel}");
    assert_eq!(y_wheel, 0.0);

    rt.update(|_, tx| tx.scroll_to_instant("schedule-board", 100000.0, 0.0));
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let (x_end, y_end) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert_eq!(y_end, 0.0);
    let vals = rt.state.scroll_values("schedule-board");
    let want_end = f64::from(rt.state.schedule_max_offset(vals[2]));
    assert!(
        (x_end - want_end).abs() < 2.0,
        "horizontal max matches widened day widths: {x_end} vs {want_end}"
    );
    let last = element_rect(&rt, &day_column_key(start + Days::new(27)))
        .expect("last day mounted at right end");
    let board_rect = element_rect(&rt, "schedule-board").unwrap();
    assert!(
        last[0] + last[2] > board_rect[0] && last[0] < board_rect[0] + board_rect[2],
        "last day visible at the right end: last {last:?} board {board_rect:?}"
    );

    rt.update(|_, tx| tx.scroll_to_instant("schedule-board", 0.0, 0.0));
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    tap_key(&mut rt, "schedule-today");
    for _ in 0..240 {
        rt.frame(1.0 / 60.0);
    }
    let (x_today, y_today) = rt.scroll_offset_f64("schedule-board").unwrap();
    let today_x = f64::from(rt.state.schedule_today_x());
    assert!(
        (x_today - today_x).abs() < 2.0,
        "Today jumped horizontally to wrapped today: {x_today} vs {today_x}"
    );
    assert_eq!(y_today, 0.0);
    let today_col = element_rect(&rt, &day_column_key(today)).unwrap();
    assert!(
        (today_col[0] - BOARD_PAD_X).abs() < 1.5,
        "today column at the board inset: {today_col:?}"
    );
}

#[test]
fn schedule_wrap_today_x_accounts_for_widened_preceding_days() {
    let mut rt = wrap_runtime_with(1280.0, |s| {
        let today = Local::now().date_naive();
        let start = today - Days::new(3);
        let snap = s.schedule.snapshot.as_mut().expect("demo snapshot");
        s.schedule.start = start;
        snap.from = start;
        let base = snap.entries[0].clone();
        let mut list = Vec::new();
        for i in 0..5i64 {
            let mut e = base.clone();
            e.airing.anilist_id = 500 + i;
            e.airing.episode = 1;
            e.airing.title = format!("Wide {i}");
            e.airing.time = at_local_day(start, 10 + i as u32);
            e.kind = StatusKind::Missing;
            e.tracked = true;
            e.watch = None;
            e.jellyfin_series_id = None;
            list.push(e);
        }
        snap.entries = list;
    });
    let today = Local::now().date_naive();
    let start = today - Days::new(3);
    let expected = wrap_day_width(2)
        + COLUMN_GAP
        + 2.0 * (COLUMN_WIDTH + COLUMN_GAP);
    let today_x = rt.state.schedule_today_x();
    assert!(
        (today_x - expected).abs() < 1.0,
        "today x uses widened preceding day: {today_x} vs {expected}"
    );
    assert!(
        today_x > 3.0 * COLUMN_PITCH,
        "today x exceeds uniform pitch when a preceding day widens: {today_x}"
    );

    rt.update(|_, tx| tx.scroll_to_instant("schedule-board", 0.0, 0.0));
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let wide = element_rect(&rt, &day_column_key(start)).expect("start day mounted");
    assert!((wide[2] - wrap_day_width(2)).abs() < 1.0, "start day widened: {wide:?}");
    let next = element_rect(&rt, &day_column_key(start + Days::new(1))).unwrap();
    assert!(
        (next[0] - (wide[0] + wide[2] + COLUMN_GAP)).abs() < 1.0,
        "next day follows widened start day: {next:?} after {wide:?}"
    );

    tap_key(&mut rt, "schedule-today");
    for _ in 0..240 {
        rt.frame(1.0 / 60.0);
    }
    let (x, y) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(
        (x - f64::from(expected)).abs() < 2.0,
        "Today scrolled to widened-accounted x: {x} vs {expected}"
    );
    assert_eq!(y, 0.0);
    let today_col = element_rect(&rt, &day_column_key(today)).unwrap();
    assert!(
        (today_col[0] - BOARD_PAD_X).abs() < 1.5,
        "today column aligned at board inset: {today_col:?}"
    );
}

#[test]
fn schedule_wrap_toggle_persists_and_restores_scroll_layout() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("schedule_prefs.json");
    let mut rt = schedule_runtime();
    rt.update(|s, _| {
        s.schedule.demo = false;
        s.schedule.prefs_loaded = true;
        s.schedule.prefs_path = Some(path.clone());
        s.schedule.wrap = false;
    });
    rt.frame(0.0);
    let default_today_x = f64::from(rt.state.schedule_today_x());
    let today = Local::now().date_naive();
    let cards_key = day_cards_key(today);
    assert_eq!(
        element_scroll_axes(&rt, &cards_key),
        Some([false, true]),
        "default day cards have their own vertical scroll"
    );

    tap_key(&mut rt, "schedule-wrap");
    assert!(rt.state.schedule.wrap, "Wrap chip turns wrap on");
    assert!(super::prefs::load(&path).wrap, "wrap choice persisted");
    for _ in 0..40 {
        rt.frame(1.0 / 60.0);
    }
    let (wrap_x, wrap_y) = rt.scroll_offset_f64("schedule-board").unwrap();
    let wrap_max = rt.scroll_max_f64("schedule-board").unwrap_or((0.0, 0.0));
    let wrap_today_x = f64::from(rt.state.schedule_today_x());
    assert!(
        (wrap_x - wrap_today_x).abs() < 2.0,
        "wrap toggle lands on wrapped today x: {wrap_x} vs {wrap_today_x}"
    );
    assert_eq!(wrap_y, 0.0);
    assert_eq!(wrap_max.1, 0.0, "wrap board has no vertical scroll");
    let today_col = element_rect(&rt, &day_column_key(today)).unwrap();
    assert!(
        (today_col[0] - BOARD_PAD_X).abs() < 1.5,
        "today column at board inset in wrap: {today_col:?}"
    );
    assert_eq!(
        element_scroll_axes(&rt, &cards_key),
        Some([false, false]),
        "wrapped day cards have no inner scroll"
    );

    tap_key(&mut rt, "schedule-wrap");
    assert!(!rt.state.schedule.wrap, "Wrap chip turns wrap off");
    assert!(!super::prefs::load(&path).wrap, "scroll choice persisted");
    for _ in 0..40 {
        rt.frame(1.0 / 60.0);
    }
    let (scroll_x, scroll_y) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(
        (scroll_x - default_today_x).abs() < 2.0 && scroll_y == 0.0,
        "returning to scroll mode lands on today: ({scroll_x}, {scroll_y}) vs {default_today_x}"
    );
    let today_col = element_rect(&rt, &day_column_key(today)).unwrap();
    assert!(
        (today_col[0] - BOARD_PAD_X).abs() < 1.5,
        "today column at board inset after switching back: {today_col:?}"
    );
    assert_eq!(
        element_scroll_axes(&rt, &cards_key),
        Some([false, true]),
        "default Flutter-identical day scroll restored"
    );
    let (_, cards_max_y) = rt
        .scroll_max_f64(&cards_key)
        .expect("restored day list scrolls");
    assert!(
        cards_max_y > 0.0,
        "restored default today list overflows vertically: max_y={cards_max_y}"
    );

    super::prefs::save(&path, super::prefs::SchedulePrefs { wrap: true });
    let mut rt2 = schedule_runtime();
    rt2.update(|s, _| {
        s.schedule.demo = false;
        s.schedule.prefs_loaded = false;
        s.schedule.prefs_path = Some(path.clone());
        s.schedule.wrap = false;
    });
    let mut loaded = false;
    rt2.update(|s, _| loaded = s.schedule_prefs_load());
    assert!(loaded, "persisted choice applied");
    assert!(rt2.state.schedule.wrap, "wrap survives restart");
    for _ in 0..8 {
        rt2.frame(1.0 / 60.0);
    }
    assert!(rt2.find("card-1-7").is_some());
    assert_eq!(
        element_scroll_axes(&rt2, &day_cards_key(today)),
        Some([false, false]),
        "restored wrap layout has no inner scroll"
    );
}

#[test]
fn schedule_wrap_keeps_filters_compact_actions_requests_and_menu() {
    let mut rt = wrap_runtime(1280.0);
    assert!(rt.find("card-7-1").is_none(), "Jellyfin filter hides untracked");
    tap_key(&mut rt, "schedule-filter-all");
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("schedule-niche").is_some());
    assert!(rt.find("card-7-1").is_some(), "All airing shows untracked");
    assert!(rt.find("card-12-1").is_some());
    let normal = element_rect(&rt, "card-1-7").expect("normal card height");
    assert!(normal[3] > 140.0, "normal wrap card height {}", normal[3]);
    tap_key(&mut rt, "schedule-compact");
    assert!(rt.state.schedule.compact);
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
    let compact = element_rect(&rt, "card-1-7").expect("compact card height");
    assert!(
        compact[3] < 80.0,
        "compact wrap card height {}",
        compact[3]
    );
    assert!(rt.find("action-1-7").is_none());
    assert!(rt.find("action-6-2").is_some());
    tap_key(&mut rt, "action-6-2");
    assert!(rt.state.schedule.requested.contains(&"6#2".to_owned()));
    tap_key(&mut rt, "schedule-requests");
    assert!(rt.find("requests-sheet").is_some());
    tap_key(&mut rt, "requests-close");
    assert!(rt.find("requests-sheet").is_none());
    rt.update(|s, _| s.schedule_open_menu(0, 300.0, 220.0));
    rt.frame(0.0);
    assert!(rt.find("schedule-menu").is_some());
    tap_key(&mut rt, "schedule-menu-queue");
    assert!(rt.find("schedule-menu").is_none());
    rt.update(|s, _| {
        s.schedule.chooser = Some(Chooser {
            key: s.schedule.snapshot.as_ref().unwrap().entries[0].request_key(),
            title: "The Midnight Observatory".into(),
            hits: vec![SearchHit {
                anidb_id: 77,
                title: "Close Enough".into(),
                anilist_id: None,
                series_id: None,
            }],
        });
    });
    rt.frame(0.0);
    assert!(rt.find("anidb-choose").is_some());
    tap_key(&mut rt, "anidb-cancel");
    assert!(rt.find("anidb-choose").is_none());
    tap_key(&mut rt, "schedule-filter-jellyfin");
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("card-7-1").is_none());
    assert!(rt.state.schedule.wrap, "filter and compact keep wrap on");
}

#[test]
fn schedule_wrap_drag_from_play_button_scrolls_without_playing() {
    let mut rt = wrap_runtime_with(1280.0, |s| demo_today_entries(s, 5));
    let (board_x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    let (px, py) = rt.find("action-1-7").expect("Play button mounted in wrap");
    drag_left(&mut rt, px, py, 6);
    let (board_after, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    assert!(
        board_after > board_x + 80.0,
        "drag from wrap Play scrolled the board: {board_x} -> {board_after}"
    );
    assert!(
        rt.state.toasts.current().is_none(),
        "drag from wrap Play did not play: {:?}",
        rt.state.toasts.current().map(|t| t.text.as_str())
    );
    rt.update(|s, tx| {
        let x = s.schedule_today_x();
        tx.scroll_to_instant("schedule-board", x, 0.0);
    });
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    tap_key(&mut rt, "action-1-7");
    assert_eq!(
        rt.state.toasts.current().map(|t| t.text.as_str()),
        Some("Demo: playing episode"),
        "plain Play click still fires in wrap mode"
    );
}

#[test]
fn schedule_wrap_recomputes_columns_on_resize() {
    let mut rt = wrap_runtime_with(1280.0, |s| demo_today_entries(s, 5));
    let today = Local::now().date_naive();
    let day_rect = element_rect(&rt, &day_column_key(today)).expect("today day mounted");
    assert!(
        (day_rect[2] - wrap_day_width(2)).abs() < 1.0,
        "1280x720 packs 5 cards into 2 columns: {day_rect:?}"
    );
    assert!(rt.find(&day_card_key(today, 1)).is_some());

    rt.set_viewport((1280.0, 1000.0), 1.0);
    for _ in 0..20 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.state.schedule.board_h > 700.0, "taller board measured: {}", rt.state.schedule.board_h);
    let tall = element_rect(&rt, &day_column_key(today)).expect("today day mounted after grow");
    assert!(
        (tall[2] - COLUMN_WIDTH).abs() < 1.0,
        "taller viewport fits all 5 cards in one 252pt column: {tall:?}"
    );
    assert!(
        rt.find(&day_card_key(today, 1)).is_none(),
        "extra card column removed after growing"
    );
    let single_col = element_rect(&rt, &day_card_key(today, 0)).expect("single column");
    assert!((single_col[2] - CARD_WIDTH).abs() < 1.0);
    let last = element_rect(&rt, "card-5-1").expect("last card mounted");
    assert!(
        last[1] >= single_col[1] && last[1] + last[3] <= tall[1] + tall[3] + 0.5,
        "last card fits the single column in tall viewport: {last:?} day {tall:?}"
    );

    rt.set_viewport((1280.0, 600.0), 1.0);
    for _ in 0..20 {
        rt.frame(1.0 / 60.0);
    }
    let short = element_rect(&rt, &day_column_key(today)).expect("today day mounted after shrink");
    assert!(
        (short[2] - wrap_day_width(3)).abs() < 1.0,
        "shorter viewport needs 3 card columns: {short:?}"
    );
    assert!(
        rt.find(&day_card_key(today, 2)).is_some(),
        "5 mixed cards need 3 columns on a 600pt window"
    );
    let col2 = element_rect(&rt, &day_card_key(today, 2)).expect("third column");
    assert!(col2[0] >= short[0] && col2[0] + col2[2] <= short[0] + short[2] + 0.5);
    for k in ["card-1-7", "card-2-3", "card-3-12", "card-4-4", "card-5-1"] {
        let r = element_rect(&rt, k).unwrap_or_else(|| panic!("{k} mounted"));
        assert!(
            r[0] >= short[0] - 0.5
                && r[0] + r[2] <= short[0] + short[2] + 0.5
                && r[1] >= short[1] - 0.5
                && r[1] + r[3] <= short[1] + short[3] + 0.5,
            "{k} clipped after shrink: {r:?} day {short:?}"
        );
    }
}

#[test]
fn schedule_cover_prefetch_follows_vertical_scroll_and_handles_wrap() {
    let mut rt = schedule_runtime();
    let day = Local::now().date_naive();
    let index = today_index(rt.state.schedule.start) as usize;
    rt.update(|s, _| {
        let mut snap = s.schedule.snapshot.clone().unwrap();
        let first = snap.entries[0].clone();
        snap.entries = (0..100).map(|i| {
            let mut e = first.clone();
            e.airing.anilist_id = 900 + i;
            e.airing.time = at_local_day(day, 12);
            e
        }).collect();
        s.schedule.replace_snapshot(Some(snap));
    });
    for _ in 0..4 { rt.frame(1.0 / 60.0); }
    let ids = |s: &State| s.schedule_poster_entries(index, s.scroll_values("schedule-board"))
        .map(|e| e.airing.anilist_id).collect::<Vec<_>>();
    let first = ids(&rt.state);
    assert_eq!(first.first(), Some(&900));
    assert!(first.len() < 10);
    rt.update(|_, tx| tx.scroll_to_instant(&day_cards_key(day), 0.0, 50000.0));
    for _ in 0..4 { rt.frame(1.0 / 60.0); }
    let last = ids(&rt.state);
    assert_eq!(last.last(), Some(&999));
    assert!(last.len() < 10);
    rt.update(|s, _| s.schedule.wrap = true);
    for _ in 0..8 { rt.frame(1.0 / 60.0); }
    let start = rt.state.schedule_today_x();
    rt.update(|_, tx| tx.scroll_to_instant("schedule-board", start, 0.0));
    for _ in 0..8 { rt.frame(1.0 / 60.0); }
    let first = ids(&rt.state);
    assert_eq!(first.first(), Some(&900));
    assert!(first.len() < 40);
    assert!(rt.find(&day_card_key(day, 0)).is_some());
    let layout = rt.state.wrapped_day(index);
    let width = wrap_day_width(layout.columns.len());
    let middle = layout.columns.len() / 2;
    let mid_x = start + middle as f32 * (CARD_WIDTH + CARD_COL_GAP);
    let viewport = rt.state.scroll_values("schedule-board")[2];
    for x in [mid_x, start + width - viewport + BOARD_PAD_X, start] {
        rt.update(|_, tx| tx.scroll_to_instant("schedule-board", x, 0.0));
        for _ in 0..8 { rt.frame(1.0 / 60.0); }
        let visible = ids(&rt.state);
        assert!(!visible.is_empty() && visible.len() < 40, "{visible:?}");
        let day_rect = element_rect(&rt, &day_column_key(day)).expect("wide day mounted");
        assert!((day_rect[2] - width).abs() < 1.0);
        for (column, entries) in layout.columns.iter().enumerate() {
            let rect = element_rect(&rt, &day_card_key(day, column));
            let id = 900 + entries[0] as i64;
            assert_eq!(rect.is_some(), visible.contains(&id), "column {column} at {x}");
            if let Some(rect) = rect {
                let offset = CARD_PAD_X + column as f32 * (CARD_WIDTH + CARD_COL_GAP);
                assert!((rect[0] - day_rect[0] - offset).abs() < 1.5, "{rect:?} {day_rect:?}");
            }
        }
        if x == mid_x {
            assert!(visible.contains(&(900 + layout.columns[middle][0] as i64)));
        } else if x == start {
            assert_eq!(visible, first);
        } else {
            assert_eq!(visible.last(), Some(&999));
        }
    }
}

#[test]
fn schedule_refetches_evicted_cover_when_scrolled_back_into_view() {
    let server = FakeServer::start(|_| reply_empty(200));
    let url = format!("{}/cover.jpg", server.url);
    let day = Local::now().date_naive();
    let mut rt = schedule_runtime();
    rt.update(|s, _| {
        let mut snap = s.schedule.snapshot.clone().unwrap();
        let first = snap.entries[0].clone();
        snap.entries = (0..40).map(|i| {
            let mut e = first.clone();
            e.airing.anilist_id = 900 + i;
            e.airing.time = at_local_day(day, 12);
            e.airing.cover = (i < 2).then(|| url.clone());
            e
        }).collect();
        s.schedule.replace_snapshot(Some(snap));
        // Poll the real board without starting a schedule refresh.
        s.schedule.demo = false;
        s.schedule.initialized = true;
        // Keep the vertical list regardless of saved wrap preferences, and
        // let the test position the board without a first-visit jump.
        s.schedule.prefs_loaded = true;
        s.schedule.wrap = false;
        s.schedule.was_visible = true;
        let env = s.schedule_env();
        s.schedule.configured = env.configured();
        s.schedule.flow_address = env.address.trim().to_owned();
        s.schedule.window_start = data::window(day);
        s.schedule.next = 3600.0;
        s.waker = Some(Arc::new(|| {}));
        s.jellyfin_service = Some(crate::jellyfin::JellyfinService::new(Arc::new(|| {})));
    });
    let scroll = |rt: &mut rune::Runtime<State>, y| {
        rt.update(|s, tx| {
            tx.scroll_to_instant("schedule-board", s.schedule_today_x(), 0.0);
            tx.scroll_to_instant(&day_cards_key(day), 0.0, y);
        });
        for _ in 0..4 { rt.frame(1.0 / 60.0); }
        let cols = visible_columns(rt.state.scroll_values("schedule-board"), BOARD_COLUMNS);
        let today = today_index(rt.state.schedule.start) as usize;
        assert!(cols.contains(&today), "today {today} outside {cols:?}");
        rt.update(|s, tx| { s.poll_schedule(1.0, tx); });
    };
    scroll(&mut rt, 0.0);
    assert_eq!(rt.state.image_inflight.len(), 1, "shared cover requested once");
    let generation = rt.state.jf_image_gen;
    assert_eq!(rt.state.image_inflight[&generation].0, url);
    // Supply a successful landing without depending on worker timing.
    let png = crate::demo_bright_art_png("cover");
    assert!(rt.state.apply_image_result(generation, Ok(png.clone()), 1.0));
    scroll(&mut rt, 0.0);
    assert!(rt.state.image_inflight.is_empty(), "already cached");

    scroll(&mut rt, 50000.0);
    let image = rt.state.image_cache.as_ref().unwrap().load_scaled(png, 100.0, 1.0);
    for i in 0..512 {
        rt.state.insert_image(format!("other-{i}"), image.clone());
    }
    assert!(!rt.state.images.contains_key(&url));
    scroll(&mut rt, 50000.0);
    assert!(rt.state.image_inflight.is_empty(), "still off screen");
    scroll(&mut rt, 0.0);
    assert_eq!(rt.state.image_inflight.len(), 1, "evicted cover requested again");
    assert_eq!(rt.state.image_inflight[&rt.state.jf_image_gen].0, url);
    let retry = rt.state.jf_image_gen;
    scroll(&mut rt, 0.0);
    assert_eq!(rt.state.jf_image_gen, retry, "no duplicate while in flight");

    rt.state.image_inflight.remove(&retry);
    rt.state.record_image_failed(url, crate::sync::now_ms(), Some(503));
    scroll(&mut rt, 0.0);
    assert!(rt.state.image_inflight.is_empty(), "respect failure backoff");
}

#[test]
fn schedule_wrap_prefetch_uses_visible_day_range() {
    let mut rt = wrap_runtime(1280.0);
    rt.update(|_, tx| tx.scroll_to_instant("schedule-board", 0.0, 0.0));
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let vals = rt.state.scroll_values("schedule-board");
    assert!(vals[2] > 0.0);
    let range = wrap_visible_columns(&rt.state, vals);
    assert_eq!(range.start, 0, "starts at visible first day: {range:?}");
    assert!(
        range.end > 0 && range.end < BOARD_COLUMNS,
        "visible day range is bounded, not all 28 days: {range:?}"
    );
    rt.update(|_, tx| tx.scroll_to_instant("schedule-board", 100000.0, 0.0));
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let vals = rt.state.scroll_values("schedule-board");
    let range = wrap_visible_columns(&rt.state, vals);
    assert_eq!(range.end, BOARD_COLUMNS, "reaches last day at the end: {range:?}");
    assert!(range.start > 0, "drops early days at the end: {range:?}");
}

#[test]
fn schedule_chooser_menu_and_error_states() {
    let mut rt = schedule_runtime();
    rt.update(|s, _| {
        s.schedule.chooser = Some(Chooser {
            key: s.schedule.snapshot.as_ref().unwrap().entries[6].request_key(),
            title: "City of Clouds".into(),
            hits: vec![SearchHit {
                anidb_id: 77,
                title: "Close Enough".into(),
                anilist_id: None,
                series_id: None,
            }],
        });
    });
    rt.frame(0.0);
    for key in ["anidb-choose", "anidb-77", "anidb-cancel"] {
        assert!(rt.find(key).is_some(), "{key} mounted");
    }
    tap_key(&mut rt, "anidb-77");
    assert!(rt.find("anidb-choose").is_none(), "chooser closes on pick");
    rt.update(|s, _| {
        s.schedule.chooser = Some(Chooser {
            key: s.schedule.snapshot.as_ref().unwrap().entries[6].request_key(),
            title: "City of Clouds".into(),
            hits: vec![],
        });
    });
    rt.frame(0.0);
    assert!(rt.find("anidb-ok").is_some());
    assert!(rt.find("anidb-cancel").is_none());
    tap_key(&mut rt, "anidb-ok");
    assert!(rt.find("anidb-choose").is_none());

    rt.update(|s, _| {
        s.schedule.menu = Some(Menu {
            index: 0,
            x: 300.0,
            y: 220.0,
        });
    });
    rt.frame(0.0);
    for key in [
        "schedule-menu",
        "schedule-menu-play",
        "schedule-menu-queue",
        "schedule-menu-next",
    ] {
        assert!(rt.find(key).is_some(), "{key} mounted");
    }
    tap_key(&mut rt, "schedule-menu-queue");
    assert!(rt.find("schedule-menu").is_none(), "menu closes on pick");

    rt.update(|s, _| {
        s.schedule.snapshot = None;
        s.schedule.kept_at = None;
    });
    rt.frame(0.0);
    assert!(rt.find("schedule-loading").is_some());
    rt.update(|s, _| {
        let now = Local::now();
        s.schedule.snapshot = Some(Snapshot {
            from: data::window(now.date_naive()),
            to: data::window(now.date_naive()) + Days::new(28),
            entries: vec![],
            ani_list_error: Some("AniList unreachable: boom".into()),
            ani_list_stale_since: None,
            anime_flow_error: None,
            anime_flow_exception: None,
            me: None,
        });
    });
    rt.frame(0.0);
    assert!(rt.find("schedule-error").is_some());
    assert!(rt.find("schedule-try-again").is_some());
}

#[test]
fn schedule_kept_pill_shows_and_hides() {
    let mut rt = schedule_runtime();
    let now = Local::now();
    rt.update(|s, _| {
        s.schedule.kept_at = Some(now);
        s.schedule.kept_failed = false;
    });
    rt.frame(0.0);
    assert!(rt.find("schedule-kept").is_some(), "kept pill shown");
    rt.update(|s, _| {
        s.schedule.kept_at = Some(now - Days::new(1));
        s.schedule.kept_failed = true;
    });
    rt.frame(0.0);
    assert!(rt.find("schedule-kept").is_some(), "kept failed pill shown");
    rt.update(|s, _| {
        s.schedule.kept_at = None;
        s.schedule.kept_failed = false;
    });
    rt.frame(0.0);
    assert!(rt.find("schedule-kept").is_none());
}

fn kept_test_snapshot(id: i64, from: chrono::NaiveDate) -> Snapshot {
    let mut a = airing(id, 1, Utc::now());
    a.title = format!("Kept {id}");
    Snapshot {
        from,
        to: from + Days::new(28),
        entries: vec![Entry {
            airing: a,
            kind: StatusKind::Upcoming,
            progress: None,
            reason: None,
            last_searched: None,
            tracked: false,
            series_id: None,
            season: None,
            jellyfin_episode: None,
            jellyfin_series_id: None,
            jellyfin_server_id: None,
            number_guessed: false,
            watch: None,
        }],
        ani_list_error: None,
        ani_list_stale_since: None,
        anime_flow_error: None,
        anime_flow_exception: None,
        me: None,
    }
}

fn poll_schedule_runtime(
    server_url: &str,
    cache_dir: PathBuf,
    add_account: bool,
) -> rune::Runtime<crate::state::State> {
    let mut state = crate::state::State::default();
    state.tab = ShellTab::Schedule;
    state.waker = Some(Arc::new(|| {}));
    state.settings.anime_flow_address.clear();
    state.schedule.cache_dir = Some(cache_dir);
    state.schedule.anilist_url = Some(format!("{server_url}/anilist"));
    if add_account
        && let Some(store) = &state.jellyfin_accounts
    {
        store
            .lock()
            .unwrap()
            .upsert(crate::jellyfin::accounts::JellyfinAccount {
                server_id: "srv".into(),
                server_name: "Home".into(),
                server_version: String::new(),
                urls: vec![server_url.into()],
                user_id: "u".into(),
                user_name: "me".into(),
                user_image_tag: None,
                token: "tok".into(),
                expired: false,
            });
    }
    let env = rune::Env {
        system_dark: true,
        scale: 1.0,
    };
    rune::Runtime::new(state, crate::view::view, (1100.0, 700.0), env)
}

#[test]
fn schedule_watch_refresh_bypasses_episode_cache() {
    check_watch_change(false);
}

#[test]
fn schedule_watch_switch_user_on_same_server() {
    check_watch_change(true);
}

fn check_watch_change(switch_user: bool) {
    let at = Utc::now() - chrono::Duration::days(1);
    let played = Arc::new(AtomicBool::new(true));
    let remote = Arc::clone(&played);
    let server = FakeServer::start(move |req| match req.path.as_str() {
        "/anilist" => reply_json(200, json!({"data": {"Page": {
            "pageInfo": {"hasNextPage": false},
            "airingSchedules": [anilist_row(100, 3, at, "R100")],
        }}})),
        "/Items" => reply_json(200, json!({"Items": [
            {"Id": "jf100", "Name": "R100", "Type": "Series", "ProviderIds": {"AniList": "100"}}
        ], "TotalRecordCount": 1})),
        "/Shows/jf100/Episodes" => reply_json(200, json!({"Items": [{
            "Id": "ep3", "Name": "Three", "Type": "Episode",
            "ParentIndexNumber": 1, "IndexNumber": 3,
            "PremiereDate": at.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "UserData": {"Played": req.query_param("userId") == Some("u") && remote.load(Ordering::SeqCst)}
        }], "TotalRecordCount": 1})),
        _ => reply_json(404, json!({})),
    });
    let dir = tempfile::tempdir().unwrap();
    let mut rt = poll_schedule_runtime(&server.url, dir.path().to_path_buf(), true);
    rt.frame(0.0);
    let load = |rt: &mut rune::Runtime<crate::state::State>, now| {
        let deadline = Instant::now() + Duration::from_secs(4);
        poll_at(rt, now);
        while rt.state.schedule.load.is_some() {
            assert!(Instant::now() < deadline, "schedule load stalled");
            std::thread::sleep(Duration::from_millis(5));
            poll_at(rt, now);
        }
        rt.state.schedule.snapshot.as_ref().unwrap().entries[0].watch
    };
    assert_eq!(load(&mut rt, 1.0), Some(EpisodeWatch::new(true, 0.0)));
    // An automatic poll inside the memo lifetime should reuse the result.
    assert_eq!(load(&mut rt, 62.0), Some(EpisodeWatch::new(true, 0.0)));
    assert!(rt.find("watched-100-3").is_some());
    if switch_user {
        rt.state.jellyfin_accounts =
            state_with_account(account("srv", &server.url, "tok2", "u2")).jellyfin_accounts;
    } else {
        played.store(false, Ordering::SeqCst);
        tap_key(&mut rt, "schedule-refresh");
    }
    assert_eq!(load(&mut rt, 63.0), Some(EpisodeWatch::new(false, 0.0)));
    assert!(rt.find("watched-100-3").is_none());
    let calls = server.seen().iter().filter(|r| r.path.ends_with("/Episodes")).count();
    assert_eq!(calls, 2);
}

#[test]
fn schedule_poll_applies_kept_snapshot_async_and_retains_it() {
    let server = FakeServer::start(|req| match req.path.as_str() {
        "/anilist" => {
            std::thread::sleep(Duration::from_millis(150));
            reply_json(500, json!({"errors": [{"message": "busy"}]}))
        }
        "/Items" => reply_json(200, json!({"Items": [], "TotalRecordCount": 0})),
        _ => reply_json(404, json!({})),
    });
    let dir = tempfile::tempdir().unwrap();
    let today = Local::now().date_naive();
    let from = data::window(today);
    let saved = Local::now();
    let key = store::schedule_key_for("", Some("srv"), Some("u"));
    store::write_kept(dir.path(), &key, &kept_test_snapshot(77, from), saved);
    let mut rt = poll_schedule_runtime(&server.url, dir.path().to_path_buf(), true);
    rt.frame(0.0);
    assert!(rt.state.schedule.snapshot.is_none());
    let began = Instant::now();
    rt.update(|s, tx| {
        s.poll_schedule(0.0, tx);
    });
    let elapsed = began.elapsed();
    assert!(
        rt.state.schedule.snapshot.is_none(),
        "kept read must not run synchronously in poll"
    );
    assert!(
        elapsed < Duration::from_millis(100),
        "poll blocked on the kept read: {elapsed:?}"
    );
    assert!(rt.state.schedule.kept_load.is_some());
    let mut t = 0.01;
    let deadline = Instant::now() + Duration::from_secs(2);
    while rt.state.schedule.snapshot.is_none() {
        assert!(Instant::now() < deadline, "kept snapshot did not apply");
        std::thread::sleep(Duration::from_millis(5));
        rt.update(|s, tx| {
            s.poll_schedule(t, tx);
        });
        t += 0.01;
    }
    let snap = rt.state.schedule.snapshot.as_ref().unwrap();
    assert_eq!(snap.entries.len(), 1);
    assert_eq!(snap.entries[0].airing.anilist_id, 77);
    assert_eq!(
        rt.state.schedule.kept_at.map(|at| at.timestamp_millis()),
        Some(saved.timestamp_millis())
    );
    rt.update(|s, _| s.tab = ShellTab::Library);
    rt.update(|s, tx| {
        s.poll_schedule(t, tx);
    });
    assert_eq!(
        rt.state.schedule.snapshot.as_ref().unwrap().entries[0]
            .airing
            .anilist_id,
        77,
        "retained snapshot stays across tab switches"
    );
    rt.update(|s, _| s.tab = ShellTab::Schedule);
    rt.update(|s, tx| {
        s.poll_schedule(t + 0.01, tx);
    });
    assert_eq!(
        rt.state.schedule.snapshot.as_ref().unwrap().entries[0]
            .airing
            .anilist_id,
        77
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !rt.state.schedule.kept_failed && rt.state.schedule.load.is_some() {
        assert!(Instant::now() < deadline, "load result did not arrive");
        std::thread::sleep(Duration::from_millis(5));
        t += 0.01;
        rt.update(|s, tx| {
            s.poll_schedule(t, tx);
        });
    }
    rt.update(|s, tx| {
        s.poll_schedule(t + 0.01, tx);
    });
    assert!(
        rt.state.schedule.kept_failed,
        "failed refresh keeps the kept snapshot marked"
    );
    assert_eq!(
        rt.state.schedule.snapshot.as_ref().unwrap().entries[0]
            .airing
            .anilist_id,
        77
    );
}

#[test]
fn schedule_poll_drops_kept_read_from_previous_account() {
    let server = FakeServer::start(|req| match req.path.as_str() {
        "/anilist" => {
            std::thread::sleep(Duration::from_millis(400));
            reply_json(500, json!({"errors": [{"message": "busy"}]}))
        }
        "/Items" => reply_json(200, json!({"Items": [], "TotalRecordCount": 0})),
        _ => reply_json(404, json!({})),
    });
    let dir = tempfile::tempdir().unwrap();
    let today = Local::now().date_naive();
    let from = data::window(today);
    let key_a = store::schedule_key_for("", Some("srv"), Some("u"));
    let snap_a = kept_test_snapshot(11, from);
    let saved_a = Local::now();
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let started = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let gate2 = Arc::clone(&gate);
    let started2 = Arc::clone(&started);
    let mut rt = poll_schedule_runtime(&server.url, dir.path().to_path_buf(), true);
    rt.update(move |s, _| {
        let key_a = key_a.clone();
        s.schedule.kept_reader = Some(Arc::new(move |_dir, key| {
            if key == key_a {
                {
                    let (m, c) = &*started2;
                    *m.lock().unwrap() = true;
                    c.notify_all();
                }
                {
                    let (m, c) = &*gate2;
                    let mut released = m.lock().unwrap();
                    while !*released {
                        released = c.wait(released).unwrap();
                    }
                }
                Some(store::KeptSchedule {
                    snapshot: snap_a.clone(),
                    saved_at: saved_a.clone(),
                })
            } else {
                None
            }
        }));
    });
    rt.frame(0.0);
    rt.update(|s, tx| {
        s.poll_schedule(0.0, tx);
    });
    {
        let (m, c) = &*started;
        let mut started_flag = m.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !*started_flag {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "kept read worker did not start");
            let (g, _) = c.wait_timeout(started_flag, Duration::from_millis(20)).unwrap();
            started_flag = g;
        }
    }
    assert!(rt.state.schedule.snapshot.is_none());
    rt.update(|s, tx| {
        if let Some(store) = &s.jellyfin_accounts {
            store
                .lock()
                .unwrap()
                .upsert(crate::jellyfin::accounts::JellyfinAccount {
                    server_id: "srv".into(),
                    server_name: "Home".into(),
                    server_version: String::new(),
                    urls: vec![server.url.clone()],
                    user_id: "u2".into(),
                    user_name: "me2".into(),
                    user_image_tag: None,
                    token: "tok2".into(),
                    expired: false,
                });
        }
        s.poll_schedule(0.01, tx);
    });
    let mut t = 0.02;
    let deadline = Instant::now() + Duration::from_secs(1);
    while rt.state.schedule.kept_load.is_some() {
        assert!(Instant::now() < deadline, "new kept read did not finish");
        std::thread::sleep(Duration::from_millis(5));
        rt.update(|s, tx| {
            s.poll_schedule(t, tx);
        });
        t += 0.01;
    }
    assert!(rt.state.schedule.kept_checked);
    assert!(rt.state.schedule.snapshot.is_none());
    {
        let (m, c) = &*gate;
        *m.lock().unwrap() = true;
        c.notify_all();
    }
    std::thread::sleep(Duration::from_millis(40));
    rt.update(|s, tx| {
        s.poll_schedule(t + 0.01, tx);
    });
    assert!(
        rt.state.schedule.snapshot.is_none(),
        "stale kept read must be dropped after an account change"
    );
    assert!(rt.state.schedule.kept_at.is_none());
}

#[test]
fn board_snapshot_apply_jumps_or_shifts() {
    let mut rt = schedule_runtime();
    rt.update(|s, tx| {
        s.schedule.jumped = false;
        s.schedule.pending_jump = false;
        let snap = s.schedule.snapshot.clone().unwrap();
        s.schedule_show_snapshot(snap, None, tx);
    });
    assert!(rt.state.schedule.pending_jump);

    // Window moves a week later: the board shifts to keep the same days on screen.
    let mut rt = schedule_runtime();
    let (at, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    rt.update(|s, tx| {
        let from = data::window(Local::now().date_naive());
        s.schedule_show_snapshot(
            Snapshot {
                from: from + Days::new(7),
                to: from + Days::new(35),
                entries: s.schedule.snapshot.as_ref().unwrap().entries.clone(),
                ani_list_error: None,
                ani_list_stale_since: None,
                anime_flow_error: None,
                anime_flow_exception: None,
                me: None,
            },
            None,
            tx,
        );
    });
    rt.frame(1.0 / 60.0);
    let (shifted, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    let want = at - 7.0 * f64::from(COLUMN_PITCH);
    assert!(
        (shifted - want.max(0.0)).abs() < 2.0,
        "scroll shifted with window: {at} -> {shifted}, want {want}"
    );
}

#[test]
fn flow_requests_decide_and_search_endpoints() {
    let server = FakeServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/app/v1/requests") => {
            if req.query_param("scope") == Some("all") {
                reply_json(200, json!({"items": []}))
            } else {
                reply_json(
                    200,
                    json!({"items": [{"id": 3, "kind": "episode", "status": "failed", "title": "Req 3",
                        "series_id": 8, "season": 1, "episode": 3, "reason": "no release", "user_name": "Alice"}]}),
                )
            }
        }
        ("POST", "/api/app/v1/requests/3/approve") => reply_json(200, json!({"id": 3})),
        ("POST", "/api/app/v1/requests/3/reject") => reply_json(200, json!({"id": 3})),
        ("GET", "/api/app/v1/search") => reply_json(
            200,
            json!({"items": [{"anidb_id": 77, "title": "Some Show", "anilist_id": 9}]}),
        ),
        ("POST", "/api/app/v1/requests") => reply_json(200, json!({"id": 4})),
        _ => reply_json(404, json!({"code": "not_found"})),
    });
    let cache = Arc::new(std::sync::Mutex::new(FlowCache::default()));
    let flow = FlowClient::with_token(format!("{}/api/app/v1", server.url), "fixture", cache);
    let list = flow.requests(false).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].what(), "Req 3 · S1E3");
    assert_eq!(list[0].status, "failed");
    assert_eq!(list[0].reason.as_deref(), Some("no release"));
    assert_eq!(list[0].user_name.as_deref(), Some("Alice"));
    assert!(flow.requests(true).unwrap().is_empty());
    flow.approve(3).unwrap();
    flow.reject(3, None).unwrap();
    let hits = flow.search("Some Show").unwrap();
    assert_eq!(hits[0].anidb_id, 77);
    flow.request_series(77).unwrap();
}

#[test]
fn animeflow_card_builder_states_and_hidden() {
    fn view(s: &crate::state::State, _: &mut rune::Cx<crate::state::State>) -> rune::El {
        let t = rune::tok::theme(true);
        crate::schedule::view::animeflow_settings_card(s, &t, true)
    }
    let env = rune::Env::default();
    let state = crate::state::State::default();
    let mut rt = rune::Runtime::new(state, view, (700.0, 500.0), env);
    rt.frame(0.0);
    assert!(
        rt.find("animeflow-status").is_none(),
        "hidden with no address"
    );
    rt.update(|s, _| {
        s.settings.anime_flow_address = "https://anime.example.org/api/app/v1".into();
        s.schedule.flow_card.result = Some(Ok(Me {
            user_id: "u1".into(),
            name: "Foxy".into(),
            scopes: vec!["view".into(), "request".into(), "manage".into()],
        }));
    });
    rt.frame(0.0);
    assert!(rt.find("animeflow-status").is_some());
    assert!(rt.find("animeflow-check").is_some());
    rt.update(|s, _| {
        s.schedule.flow_card.result = Some(Err(FlowError::new(
            401,
            FlowErrorCode::BadToken,
            "Invalid token",
        )));
    });
    rt.frame(0.0);
    assert!(rt.find("animeflow-status").is_some());
}

#[test]
fn animeflow_card_state_checks_and_rechecks_again_server() {
    let connected = Arc::new(AtomicBool::new(true));
    let connected2 = Arc::clone(&connected);
    let server = FakeServer::start(move |req| {
        if req.path == "/api/app/v1/me" && connected2.load(Ordering::SeqCst) {
            reply_json(
                200,
                json!({"user_id": "u1", "name": "Foxyz", "scopes": ["view", "request"]}),
            )
        } else {
            reply_json(400, json!({"detail": "Invalid token", "code": "bad_token"}))
        }
    });
    let env = rune::Env::default();
    let mut state = crate::state::State::default();
    state.tab = ShellTab::Settings;
    state.settings_section = SettingsSection::Library;
    state.settings.anime_flow_address = format!("{}/api/app/v1", server.url);
    if let Some(store) = &state.jellyfin_accounts {
        store.lock().unwrap().upsert(crate::jellyfin::accounts::JellyfinAccount {
            server_id: "srv".into(),
            server_name: "Home".into(),
            server_version: String::new(),
            urls: vec![server.url.clone()],
            user_id: "uid".into(),
            user_name: "me".into(),
            user_image_tag: None,
            token: "tok".into(),
            expired: false,
        });
    }
    let mut rt = rune::Runtime::new(state, crate::view::view, (1100.0, 700.0), env);
    rt.frame(0.0);
    let mut result = None;
    for _ in 0..200 {
        std::thread::sleep(Duration::from_millis(5));
        rt.update(|s, tx| {
            s.poll_schedule(0.0, tx);
        });
        rt.frame(1.0 / 60.0);
        if let Some(res) = rt.state.schedule.flow_card.result.clone() {
            result = Some(res);
            break;
        }
    }
    let me = result.expect("flow card checked").unwrap();
    assert_eq!(me.name, "Foxyz");
    connected.store(false, Ordering::SeqCst);
    rt.update(|s, _| s.schedule_flow_card_recheck());
    let mut err = None;
    for _ in 0..200 {
        std::thread::sleep(Duration::from_millis(5));
        rt.update(|s, tx| {
            s.poll_schedule(0.0, tx);
        });
        rt.frame(1.0 / 60.0);
        if let Some(res) = rt.state.schedule.flow_card.result.clone() {
            err = Some(res);
            break;
        }
    }
    let err = err.expect("flow card rechecked").unwrap_err();
    assert_eq!(err.code, FlowErrorCode::BadToken);
}

#[test]
fn store_write_replaces_existing_kept_file() {
    let dir = tempfile::tempdir().unwrap();
    use super::store::{kept_from_json, kept_to_json, read_kept, schedule_key_for, write_kept};
    let key = schedule_key_for("https://a", Some("s"), Some("u"));
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let snap = |name: &str| Snapshot {
        from: start,
        to: start + Days::new(28),
        entries: Vec::new(),
        ani_list_error: None,
        ani_list_stale_since: None,
        anime_flow_error: None,
        anime_flow_exception: None,
        me: Some(Me {
            user_id: "u".into(),
            name: name.into(),
            scopes: vec!["view".into()],
        }),
    };
    let at1 = Local.with_ymd_and_hms(2026, 11, 7, 21, 40, 0).unwrap();
    let at2 = at1 + chrono::Duration::minutes(5);
    write_kept(dir.path(), &key, &snap("First"), at1);
    write_kept(dir.path(), &key, &snap("Second"), at2);
    let back = read_kept(dir.path(), &key).expect("replaced file reads back");
    assert_eq!(back.saved_at, at2);
    assert_eq!(back.snapshot.me.unwrap().name, "Second");
    let j = kept_to_json(&snap("X"), at1, &key);
    assert_eq!(kept_from_json(&j, &key).unwrap().snapshot.me.unwrap().name, "X");
}

#[test]
fn load_anilist_429_retries_once_and_500_reports_message() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 28).unwrap();
    let now = local_time(2026, 10, 8, 12, 0);
    let at = local_time(2026, 10, 1, 20, 0);
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = Arc::clone(&calls);
    let down = Arc::new(AtomicBool::new(false));
    let down2 = Arc::clone(&down);
    let server = FakeServer::start(move |req| {
        if req.path != "/anilist" {
            return reply_json(404, json!({}));
        }
        let n = calls2.fetch_add(1, Ordering::SeqCst);
        if down2.load(Ordering::SeqCst) {
            return reply_json(500, json!({"errors": [{"message": "down"}]}));
        }
        if n == 0 {
            return Reply {
                status: 429,
                headers: vec![("Retry-After".into(), "3".into())],
                body: "<html>429</html>".into(),
            };
        }
        reply_json(
            200,
            json!({"data": {"Page": {
                "pageInfo": {"hasNextPage": false},
                "airingSchedules": [anilist_row(100, 3, at, "R100")],
            }}}),
        )
    });
    let delays = Arc::new(std::sync::Mutex::new(Vec::<Duration>::new()));
    let delays2 = Arc::clone(&delays);
    let mut req = LoadRequest::new(start, Arc::new(ScheduleCaches::default()));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.anilist_url = format!("{}/anilist", server.url);
    req.keep = false;
    req.delay_anilist = Some(Arc::new(move |d| delays2.lock().unwrap().push(d)));
    let s = data::load(req).unwrap();
    assert_eq!(s.entries.len(), 1);
    assert_eq!(*delays.lock().unwrap(), vec![Duration::from_secs(3)]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // A 500 with an AniList error body carries its message.
    down.store(true, Ordering::SeqCst);
    let mut req = LoadRequest::new(start, Arc::new(ScheduleCaches::default()));
    req.now = now;
    req.now_secs = now.timestamp() as f64;
    req.anilist_url = format!("{}/anilist", server.url);
    req.keep = false;
    let s = data::load(req).unwrap();
    assert_eq!(s.ani_list_error.as_deref(), Some("AniList HTTP 500: down"));
}

#[test]
fn flow_error_snapshot_text_and_friendly_mapping() {
    let check = |code, status, detail: &str, snapshot: &str, friendly: &str| {
        let e = FlowError::new(status, code, detail);
        assert_eq!(e.snapshot_text(), snapshot, "{code:?}");
        assert_eq!(e.friendly(), friendly, "{code:?}");
    };
    check(
        FlowErrorCode::MissingToken,
        401,
        "No linked Jellyfin account for AnimeFlow",
        "Link the Jellyfin server to see AnimeFlow statuses",
        "Link the Jellyfin server to use AnimeFlow",
    );
    check(
        FlowErrorCode::BadToken,
        401,
        "Invalid token",
        "AnimeFlow: sign in to Jellyfin again",
        "AnimeFlow: sign in to Jellyfin again",
    );
    check(
        FlowErrorCode::Revoked,
        403,
        "Revoked",
        "AnimeFlow: access revoked",
        "Your AnimeFlow access was revoked",
    );
    check(
        FlowErrorCode::RateLimited,
        429,
        "Too many requests, try again shortly",
        "AnimeFlow: too many requests, try again shortly",
        "AnimeFlow is busy, try again shortly",
    );
    check(
        FlowErrorCode::JellyfinUnreachable,
        503,
        "Jellyfin is down",
        "AnimeFlow: Jellyfin is down",
        "AnimeFlow cannot reach Jellyfin right now",
    );
    check(
        FlowErrorCode::AlreadyRequested,
        409,
        "dup",
        "AnimeFlow: dup",
        "Already requested",
    );
    check(
        FlowErrorCode::MissingScope,
        403,
        "scope",
        "AnimeFlow: scope",
        "The owner has not allowed you to do that on AnimeFlow",
    );
    check(
        FlowErrorCode::SearchUnavailable,
        503,
        "search",
        "AnimeFlow: search",
        "AniDB search is unavailable right now",
    );
    check(
        FlowErrorCode::InvalidState,
        409,
        "state",
        "AnimeFlow: state",
        "That cannot be done in its current state",
    );
    check(
        FlowErrorCode::Network,
        0,
        "AnimeFlow unreachable: boom",
        "AnimeFlow: AnimeFlow unreachable: boom",
        "AnimeFlow is unreachable",
    );
}

#[test]
fn board_max_offset_matches_the_scroll_viewport() {
    let mut rt = schedule_runtime();
    rt.update(|_, tx| tx.scroll_to_instant("schedule-board", 100000.0, 0.0));
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    let (x, _) = rt.scroll_offset_f64("schedule-board").unwrap();
    let vals = rt.state.scroll_values("schedule-board");
    assert!(vals[2] > 0.0);
    let want = f64::from(board_max_offset(vals[2]));
    assert!(
        (x - want).abs() < 1.0,
        "board content width matches engine max: {x} vs {want} (viewport {})",
        vals[2]
    );
}

fn state_with_account(account: AccountInfo) -> crate::state::State {
    let mut s = crate::state::State::default();
    let store = s.jellyfin_accounts.as_ref().unwrap();
    store.lock().unwrap().upsert(crate::jellyfin::accounts::JellyfinAccount {
        server_id: account.server_id.clone(),
        server_name: account.server_name.clone(),
        server_version: String::new(),
        urls: account.urls.clone(),
        user_id: account.user_id.clone(),
        user_name: account.user_name.clone(),
        user_image_tag: None,
        token: account.token.clone(),
        expired: false,
    });
    s.waker = Some(Arc::new(|| {}));
    s
}

#[test]
fn schedule_reuses_accounts_until_credentials_or_server_selection_change() {
    let mut state = state_with_account(account("srv", "https://example.org", "first", "one"));
    let first = state.schedule_accounts();
    state.schedule.account_snapshot = Some(first.clone());
    let store = state.jellyfin_accounts.as_ref().unwrap();
    store.lock().unwrap().save_browse_location("srv", serde_json::Value::Null);
    assert!(Arc::ptr_eq(&first, &state.schedule_accounts()));
    store.lock().unwrap().mark_expired("srv");
    let expired = state.schedule_accounts();
    assert!(expired.list[0].expired);
    assert!(!Arc::ptr_eq(&first, &expired));
    state.schedule.account_snapshot = Some(expired);
    store.lock().unwrap().apply_validated("srv", "https://new.example.org", None, None);
    let fresh = state.schedule_accounts();
    assert!(!fresh.list[0].expired);
    assert_eq!(fresh.list[0].urls[0], "https://new.example.org");
    state.schedule.account_snapshot = Some(fresh);
    store.lock().unwrap().remove("srv");
    assert!(state.schedule_accounts().list.is_empty());
}

#[test]
fn schedule_action_requests_episode_with_flow_numbering() {
    for mapped in [false, true] {
        check_episode_request(mapped);
    }
}

fn check_episode_request(mapped: bool) {
    let server = FakeServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/app/v1/series/8") => reply_json(
            200,
            json!({
                "series_id": 8, "title": "Missing Show",
                "episodes": [
                    {"season": 2, "episode": 1, "absolute": 5, "anilist_id": 222, "status": "missing"},
                    {"season": 3, "episode": 17, "anilist_id": 222, "anilist_episode": mapped.then_some(5), "status": "missing"},
                ],
            }),
        ),
        ("POST", "/api/app/v1/requests") => reply_json(200, json!({"id": 50})),
        _ => reply_json(404, json!({"detail": "nope", "code": "not_found"})),
    });
    let mut s = state_with_account(account("srv", &server.url, "t", "uid"));
    s.settings.anime_flow_address = format!("{}/api/app/v1", server.url);
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let mut a = airing(222, 5, now + chrono::Duration::hours(1));
    a.title = "Missing Show".into();
    let entry = Entry {
        airing: a,
        kind: StatusKind::Unmonitored,
        progress: None,
        reason: None,
        last_searched: None,
        tracked: true,
        series_id: Some(8),
        season: Some(1),
        jellyfin_episode: Some(5),
        jellyfin_series_id: Some("jf8".into()),
        jellyfin_server_id: None,
        number_guessed: false,
        watch: None,
    };
    let from = data::window(now.with_timezone(&Local).date_naive());
    s.schedule.snapshot = Some(Snapshot {
        from,
        to: from + Days::new(28),
        entries: vec![entry],
        ani_list_error: None,
        ani_list_stale_since: None,
        anime_flow_error: None,
        anime_flow_exception: None,
        me: Some(Me {
            user_id: "u".into(),
            name: "Foxy".into(),
            scopes: vec!["view".into(), "request".into()],
        }),
    });
    s.schedule_action(0, ActionMode::Request, 0.0);
    assert!(s.schedule.busy.contains("222#5"));
    let rx = &s.schedule.request.as_ref().expect("request worker").2;
    rx_wait(rx).unwrap();
    let seen = server.seen();
    let post = seen
        .iter()
        .find(|r| r.method == "POST" && r.path == "/api/app/v1/requests")
        .expect("request POST");
    assert_eq!(
        serde_json::from_str::<Value>(&post.body).unwrap(),
        if mapped {
            json!({"series_id": 8, "season": 3, "episode": 17})
        } else {
            json!({"series_id": 8, "season": 2, "episode": 1})
        }
    );
}

fn rx_wait<T>(rx: &std::sync::mpsc::Receiver<T>) -> T {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match rx.try_recv() {
            Ok(v) => return v,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                assert!(std::time::Instant::now() < deadline, "worker reply timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => panic!("worker gone"),
        }
    }
}

#[test]
fn schedule_action_play_resolves_fresh_jellyfin_episode() {
    let server = FakeServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/app/v1/series/8") => reply_json(
            200,
            json!({
                "series_id": 8, "title": "Avail Show",
                "episodes": [
                    {"season": 1, "episode": 3, "anilist_id": 111, "status": "available"},
                ],
            }),
        ),
        ("GET", "/Shows/jf7/Episodes") => reply_json(
            200,
            json!({"Items": [
                {"Id": "ep3", "Name": "Three", "Type": "Episode", "SeriesName": "Avail Show",
                 "IndexNumber": 3, "ParentIndexNumber": 1},
            ], "TotalRecordCount": 1}),
        ),
        _ => reply_json(404, json!({"detail": "nope", "code": "not_found"})),
    });
    let mut s = state_with_account(account("srv", &server.url, "t", "uid"));
    s.settings.anime_flow_address = format!("{}/api/app/v1", server.url);
    let now = Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap();
    let mut a = airing(111, 3, now);
    a.title = "Avail Show".into();
    let entry = Entry {
        airing: a,
        kind: StatusKind::Available,
        progress: None,
        reason: None,
        last_searched: None,
        tracked: true,
        series_id: Some(8),
        season: Some(1),
        jellyfin_episode: Some(3),
        jellyfin_series_id: Some("jf7".into()),
        jellyfin_server_id: None,
        number_guessed: false,
        watch: None,
    };
    let from = data::window(now.with_timezone(&Local).date_naive());
    s.schedule.snapshot = Some(Snapshot {
        from,
        to: from + Days::new(28),
        entries: vec![entry],
        ani_list_error: None,
        ani_list_stale_since: None,
        anime_flow_error: None,
        anime_flow_exception: None,
        me: None,
    });
    s.schedule_action(0, ActionMode::PlayOrPutUp, 0.0);
    assert!(s.schedule.busy.contains("play:111#3"));
    let result = {
        let job = s.schedule.resolve.as_ref().expect("resolve worker");
        rx_wait(&job.rx)
    };
    let item = result.expect("resolved Jellyfin episode");
    assert_eq!(item.item_id, "ep3");
    assert_eq!(item.server_id, "srv");
    let seen = server.seen();
    assert!(seen.iter().any(|r| r.path == "/api/app/v1/series/8"));
    assert!(seen.iter().any(|r| r.path == "/Shows/jf7/Episodes"));
}

/// Share the loopback HTTP fixture with the local Files matcher.
pub(crate) fn fixture(handler: impl Fn(&str, &str) -> Value + Send + Sync + 'static) -> (String, impl Drop) {
    let server = FakeServer::start(move |req| reply_json(200, handler(&req.path, &req.body)));
    (server.url.clone(), server)
}


#[test]
fn disconnected_request_and_reordered_chooser() {
    let (tx, rx) = mpsc::channel::<Result<()>>();
    drop(tx);
    assert!(matches!(ready(&rx), Some(Err(_))));
    let mut rt = schedule_runtime();
    rt.update(|s, _| {
        s.schedule.chooser = Some(Chooser {
            key: "series:7".into(), title: "Original".into(), hits: vec![],
        });
        s.schedule.snapshot.as_mut().unwrap().entries.reverse();
        let (_tx, rx) = mpsc::channel();
        s.schedule.series_request = Some(("other".into(), String::new(), rx));
        s.schedule_choose_hit(1, "Original".into());
        assert!(s.schedule.chooser.is_some());
        s.schedule.series_request = None;
        s.schedule_choose_hit(1, "Original".into());
        assert!(s.schedule.requested.contains("series:7"));
    });
}

#[test]
fn schedule_menu_stays_inside_body_at_bottom_right() {
    let mut rt = wrap_runtime(1280.0);
    rt.update(|s, _| s.schedule_open_menu(0, 5000., 5000.));
    for _ in 0..30 { rt.frame(1.0 / 60.0); }
    let [x, y, w, h] = element_rect(&rt, "schedule-menu").unwrap();
    let [bx, by, bw, bh] = element_rect(&rt, "schedule-main").unwrap();
    assert!(x >= bx && y >= by && x + w <= bx + bw + 1. && y + h <= by + bh + 1.);
}
