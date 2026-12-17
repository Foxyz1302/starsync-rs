//! Flutter schedule_model.dart / anilist.dart / animeflow.dart subset.
//! Persist only public AniList rows. Account-specific matches are rebuilt
//! in memory.
use crate::jellyfin::{AccountSnap, client::JellyfinClient};
use chrono::{DateTime, Days, Local, NaiveDate, TimeZone, Timelike, Utc};
use serde_json::{Value, json};
use starsync_core::JellyfinRef;
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    path::Path,
    time::Duration,
};

pub type Result<T> = std::result::Result<T, &'static str>;
pub const ANILIST: &str = "https://graphql.anilist.co";
const QUERY: &str = r#"query($from:Int,$to:Int,$page:Int){Page(page:$page,perPage:50){pageInfo{hasNextPage}
 airingSchedules(airingAt_greater:$from,airingAt_lesser:$to,sort:TIME){airingAt episode
 media{id title{romaji english} coverImage{large color} isAdult popularity format}}}}"#;
const ERROR: &str = "Could not load AniList. Try refreshing.";
const FLOW_ERROR: &str = "AnimeFlow unavailable. Showing AniList airings.";
const LIMIT: u64 = 8 << 20;

/// Dart `ScheduleStatus`. `None` on an entry means the source was not
/// available (no AnimeFlow, no Jellyfin lookup): the card falls back to
/// upcoming/aired by air time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Available,
    Downloading,
    Upcoming,
    Missing,
    Failed,
    Unmonitored,
    NotTracked,
    InLibrary,
    NotOnJellyfin,
    Aired,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: i64,
    pub episode: i64,
    pub title: String,
    pub romaji: String,
    pub time: DateTime<Local>,
    pub cover: Option<String>,
    pub color: Option<String>,
    pub popularity: u64,
    pub tracked: bool,
    /// Display summary kept for provider tests and old callers.
    pub status: Option<String>,
    pub kind: Option<StatusKind>,
    pub progress: Option<f64>,
    pub reason: Option<String>,
    pub last_searched: Option<DateTime<Local>>,
    pub play: Option<JellyfinRef>,
    pub watched: bool,
    pub watch_progress: f64,
    pub jellyfin_series_id: Option<String>,
    pub series_id: Option<i64>,
    pub season: Option<i64>,
    pub request: Option<[i64; 3]>,
}

impl Entry {
    pub fn parse(row: &Value) -> Option<Self> {
        let media = &row["media"];
        if media["isAdult"] == true || media["format"] == "MUSIC" {
            return None;
        }
        let title = ["english", "romaji"]
            .iter()
            .find_map(|key| media["title"][*key].as_str().filter(|s| !s.is_empty()))?;
        let romaji = media["title"]["romaji"].as_str().unwrap_or("").to_owned();
        Some(Self {
            id: media["id"].as_i64()?,
            episode: row["episode"].as_i64()?,
            title: title.into(),
            romaji,
            time: Local.timestamp_opt(row["airingAt"].as_i64()?, 0).single()?,
            cover: media["coverImage"]["large"]
                .as_str()
                .filter(|u| {
                    u.starts_with("https://s4.anilist.co/")
                        || u.starts_with("https://s.anilist.co/")
                })
                .map(str::to_owned),
            color: media["coverImage"]["color"]
                .as_str()
                .filter(|c| {
                    c.len() == 7
                        && c.starts_with('#')
                        && c[1..].bytes().all(|b| b.is_ascii_hexdigit())
                })
                .map(str::to_owned),
            popularity: media["popularity"].as_u64().unwrap_or(0),
            tracked: false,
            status: None,
            kind: None,
            progress: None,
            reason: None,
            last_searched: None,
            play: None,
            watched: false,
            watch_progress: 0.0,
            jellyfin_series_id: None,
            series_id: None,
            season: None,
            request: None,
        })
    }

    pub fn on_jellyfin(&self) -> bool {
        self.jellyfin_series_id.is_some()
            || matches!(
                self.kind,
                Some(StatusKind::Available | StatusKind::InLibrary | StatusKind::NotOnJellyfin)
            )
            || self.play.is_some()
    }

    /// Dart `_key`: tracked episodes by AniList id + episode, untracked
    /// series by AniList id.
    pub fn request_key(&self) -> String {
        if self.tracked {
            format!("{}#{}", self.id, self.episode)
        } else {
            format!("series:{}", self.id)
        }
    }
}

pub fn window(today: NaiveDate) -> NaiveDate {
    use chrono::Datelike;
    today - Days::new(7 + today.weekday().num_days_from_monday() as u64)
}

fn midnight(day: NaiveDate) -> Result<DateTime<Local>> {
    (0..24)
        .find_map(|hour| {
            Local
                .from_local_datetime(&day.and_hms_opt(hour, 0, 0)?)
                .earliest()
        })
        .ok_or(ERROR)
}

fn json_body(response: ureq::http::Response<ureq::Body>) -> Option<Value> {
    if !response.status().is_success() {
        return None;
    }
    json_body_any(response)
}

fn json_body_any(mut response: ureq::http::Response<ureq::Body>) -> Option<Value> {
    let mut data = vec![];
    response
        .body_mut()
        .as_reader()
        .take(LIMIT + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > LIMIT {
        return None;
    }
    serde_json::from_slice(&data).ok()
}

pub fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(20)))
        .user_agent("Starsync-RS/0.1")
        .build()
        .new_agent()
}

fn fetch(agent: &ureq::Agent, endpoint: &str, from: i64, to: i64) -> Result<Vec<Value>> {
    let mut all = vec![];
    for page in 1..=32 {
        let body = json!({"query":QUERY,"variables":{"from":from-1,"to":to,"page":page}});
        let data = agent
            .post(endpoint)
            .header("Content-Type", "application/json")
            .send(body.to_string().as_str())
            .ok()
            .and_then(json_body)
            .ok_or(ERROR)?;
        let page = &data["data"]["Page"];
        let rows = page["airingSchedules"].as_array().ok_or(ERROR)?;
        all.extend(rows.iter().cloned());
        if page["pageInfo"]["hasNextPage"] != true {
            return Ok(all);
        }
        if rows.is_empty() {
            return Err(ERROR);
        }
    }
    Err(ERROR)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Me {
    pub user_id: String,
    pub name: String,
    pub scopes: Vec<String>,
}

impl Me {
    pub fn parse(v: &Value) -> Option<Self> {
        if !v.is_object() || v.as_object().is_some_and(|o| o.is_empty()) {
            return None;
        }
        let scopes = v["scopes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            user_id: v["user_id"].as_str().unwrap_or("").to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub id: i64,
    pub kind: String,
    pub status: String,
    pub title: String,
    pub series_id: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub reason: Option<String>,
    pub user_name: Option<String>,
}

impl Request {
    pub fn parse(v: &Value) -> Option<Self> {
        let id = v["id"].as_i64()?;
        let kind = v["kind"]
            .as_str()
            .filter(|s| matches!(*s, "series" | "season" | "episode"))
            .unwrap_or("series")
            .to_owned();
        let status = v["status"]
            .as_str()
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
            title: v["title"].as_str().unwrap_or("").to_owned(),
            series_id: v["series_id"].as_i64(),
            season: v["season"].as_i64(),
            episode: v["episode"].as_i64(),
            reason: v["reason"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            user_name: v["user_name"].as_str().map(str::to_owned),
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
pub struct SearchHit {
    pub anidb_id: i64,
    pub title: String,
    pub anilist_id: Option<i64>,
    pub series_id: Option<i64>,
}

impl SearchHit {
    pub fn parse(v: &Value) -> Option<Self> {
        Some(Self {
            anidb_id: v["anidb_id"].as_i64()?,
            title: v["title"].as_str().unwrap_or("").to_owned(),
            anilist_id: v["anilist_id"].as_i64(),
            series_id: v["series_id"].as_i64(),
        })
    }
}

pub struct Overlay {
    pub me: Option<Me>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub entries: Vec<Entry>,
    pub notice: Option<String>,
    /// AnimeFlow answered for this account.
    pub flow: bool,
    /// AnimeFlow address + linked account were configured.
    pub configured: bool,
    pub me: Option<Me>,
    /// AniList fetch failed and these rows are the saved fallback, fetched then.
    pub stale_since: Option<DateTime<Local>>,
}

pub fn load(
    start: NaiveDate,
    cache: &Path,
    endpoint: &str,
    flow: Option<&Flow>,
    force: bool,
) -> Result<Snapshot> {
    let agent = agent();
    let from = midnight(start)?.timestamp();
    let to = midnight(start + Days::new(28))?.timestamp();
    let file = cache.join("airings.json");
    let saved = std::fs::File::open(&file)
        .ok()
        .and_then(|f| serde_json::from_reader::<_, Value>(f.take(LIMIT)).ok())
        .filter(|v| v["from"] == from && v["to"] == to && v["rows"].is_array());
    let now = Utc::now().timestamp();
    let fresh = saved
        .as_ref()
        .and_then(|v| v["saved"].as_i64())
        .is_some_and(|s| (0..3600).contains(&now.saturating_sub(s)));
    let mut notice: Option<String> = None;
    let mut stale_since = None;
    let rows = if !force && fresh {
        saved.unwrap()["rows"].take()
    } else {
        match fetch(&agent, endpoint, from, to) {
            Ok(rows) => {
                let mut data = json!({"from":from,"to":to,"saved":now});
                data["rows"] = Value::Array(rows);
                if std::fs::create_dir_all(cache).is_ok() {
                    if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(cache) {
                        if serde_json::to_writer(&mut tmp, &data).is_ok() && tmp.flush().is_ok() {
                            let _ = tmp.persist(&file);
                        }
                    }
                }
                data["rows"].take()
            }
            Err(e) => {
                notice = Some("Refresh failed. Showing saved airings.".into());
                let mut saved = saved.ok_or(e)?;
                stale_since = saved["saved"]
                    .as_i64()
                    .and_then(|s| Local.timestamp_opt(s, 0).single());
                saved["rows"].take()
            }
        }
    };
    let mut seen = HashSet::new();
    let mut entries: Vec<_> = rows
        .as_array()
        .ok_or(ERROR)?
        .iter()
        .filter_map(Entry::parse)
        .filter(|e| {
            (from..to).contains(&e.time.timestamp())
                && seen.insert((e.id, e.episode, e.time.timestamp()))
        })
        .collect();
    entries.sort_by_key(|e| e.time);
    let mut connected = false;
    let mut me = None;
    if let Some(flow) = flow {
        match flow.overlay(&agent, from, to, &mut entries) {
            Ok(overlay) => {
                connected = true;
                me = overlay.me;
            }
            Err(e) => notice = Some(e.to_owned()),
        }
    }
    Ok(Snapshot {
        entries,
        notice,
        flow: connected,
        configured: flow.is_some(),
        me,
        stale_since,
    })
}

#[derive(Clone, PartialEq, Eq)]
pub struct Flow {
    pub base: String,
    pub account: AccountSnap,
}

impl Flow {
    // A welcome is untrusted. Never send the linked Jellyfin token to
    // an arbitrary host it advertises. Separate origins require a local,
    // explicit pairing of the API URL and the linked server ID.
    pub fn paired(address: &str, account: AccountSnap, explicit: bool) -> Option<Self> {
        let url = url::Url::parse(address).ok()?;
        let jf = url::Url::parse(&account.base_url).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || account.token.is_empty()
            || (!explicit && url.origin() != jf.origin())
        {
            return None;
        }
        Some(Self {
            base: url.as_str().trim_end_matches('/').into(),
            account,
        })
    }

    pub(super) fn overlay(
        &self,
        agent: &ureq::Agent,
        from: i64,
        to: i64,
        entries: &mut [Entry],
    ) -> Result<Overlay> {
        let stamp = |n| {
            DateTime::<Utc>::from_timestamp(n, 0)
                .unwrap()
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string()
        };
        let get = |path: &str| {
            agent
                .get(format!("{}{path}", self.base))
                .header("X-Emby-Token", self.account.token.as_str())
                .call()
                .ok()
                .and_then(json_body)
        };
        let data = get(&format!("/schedule?from={}&to={}", stamp(from), stamp(to)))
            .ok_or(FLOW_ERROR)?;
        let rows = data["items"].as_array().ok_or(FLOW_ERROR)?;
        let library = get("/library").unwrap_or_default();
        let lookup = match_rows(
            entries,
            rows,
            library["items"].as_array().map_or(&[], Vec::as_slice),
        );
        let me_json = get("/me").unwrap_or_default();
        let me = Me::parse(&me_json);
        if !me.as_ref().is_some_and(Me::can_request) {
            for e in entries.iter_mut() {
                e.request = None;
            }
        }
        let a = &self.account;
        let client = JellyfinClient::with_auth(
            &a.base_url,
            a.client_info.clone(),
            Some(a.token.clone()),
            Some(a.user_id.clone()),
            Duration::from_secs(10),
        );
        // Do not let one slow media server hold up the entire board.
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        for (series, targets) in lookup {
            if std::time::Instant::now() > deadline {
                break;
            }
            let Ok(items) = client.episodes(&series, None, false) else {
                continue;
            };
            for (index, season, number) in targets {
                let entry = &mut entries[index];
                let item = items.iter().find(|i| {
                    i.parent_index_number == Some(season) && i.index_number == Some(number)
                });
                let item = item.or_else(|| {
                    if !entry.tracked {
                        return None;
                    }
                    let mut same_day = items.iter().filter(|i| {
                        i.premiere_date_ms
                            .and_then(DateTime::<Utc>::from_timestamp_millis)
                            .is_some_and(|t| {
                                air_day(
                                    entry.time,
                                    &(t + chrono::Duration::hours(9)).date_naive().to_string(),
                                )
                            })
                    });
                    let first = same_day.next()?;
                    same_day.next().is_none().then_some(first)
                });
                if let Some(item) = item {
                    entry.watched = item.user_data.played;
                    entry.watch_progress = if entry.watched {
                        0.0
                    } else {
                        watch_progress(item)
                    };
                    entry.play = Some(JellyfinRef::from_item(item, &a.server_id));
                    entry.jellyfin_series_id = Some(series.clone());
                    entry.season = Some(season);
                    if !entry.tracked {
                        entry.kind = Some(StatusKind::InLibrary);
                    }
                    entry.status = Some(
                        if entry.watched {
                            "Watched"
                        } else {
                            "On Jellyfin"
                        }
                        .into(),
                    );
                } else if !entry.tracked {
                    entry.kind = Some(StatusKind::NotOnJellyfin);
                    entry.status = Some("Not on Jellyfin yet".into());
                }
            }
        }
        Ok(Overlay { me })
    }

    fn post(&self, path: &str, body: &str) -> Result<()> {
        let response = agent()
            .post(format!("{}{path}", self.base))
            .header("X-Emby-Token", self.account.token.as_str())
            .header("Content-Type", "application/json")
            .send(body)
            .ok();
        let Some(response) = response else {
            return Err("AnimeFlow is unreachable");
        };
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let data = json_body_any(response).unwrap_or_default();
        Err(friendly(&data, status.as_u16()))
    }

    fn get_checked(&self, agent: &ureq::Agent, path: &str) -> Result<Value> {
        let response = agent
            .get(format!("{}{path}", self.base))
            .header("X-Emby-Token", self.account.token.as_str())
            .call();
        let Ok(response) = response else {
            return Err("AnimeFlow is unreachable");
        };
        let status = response.status().as_u16();
        if response.status().is_client_error() || response.status().is_server_error() {
            let data = json_body_any(response).unwrap_or_default();
            return Err(friendly(&data, status));
        }
        let Some(data) = json_body_any(response) else {
            return Err("AnimeFlow: bad response");
        };
        if data["code"].is_string() || data["detail"].is_string() {
            return Err(friendly(&data, status));
        }
        Ok(data)
    }

    pub fn request(&self, [series, season, episode]: [i64; 3]) -> Result<()> {
        let body = json!({"series_id":series,"season":season,"episode":episode});
        self.post("/requests", body.to_string().as_str())
    }

    pub fn request_series(&self, anidb_id: i64) -> Result<()> {
        let body = json!({"anidb_id": anidb_id});
        self.post("/requests", body.to_string().as_str())
    }

    pub fn requests(&self, all: bool) -> Result<Vec<Request>> {
        let path = if all { "/requests?scope=all" } else { "/requests" };
        let data = self.get_checked(&agent(), path)?;
        let items = items_of(&data).ok_or("AnimeFlow: bad response")?;
        Ok(items.iter().filter_map(Request::parse).collect())
    }

    pub fn decide(&self, id: i64, approve: bool) -> Result<()> {
        let path = format!(
            "/requests/{id}/{}",
            if approve { "approve" } else { "reject" }
        );
        self.post(&path, "{}")
    }

    pub fn search(&self, query: &str) -> Result<Vec<SearchHit>> {
        let encoded: String =
            url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
        let data = self.get_checked(&agent(), &format!("/search?q={encoded}"))?;
        let items = items_of(&data).ok_or("AnimeFlow: bad response")?;
        Ok(items.iter().filter_map(SearchHit::parse).collect())
    }

    /// Dart `findOnAniDb`: search English then romaji by title; a hit
    /// with the same AniList id wins, else every distinct hit found.
    pub fn find_series(
        &self,
        title: &str,
        romaji: &str,
        anilist_id: i64,
    ) -> Result<(Option<SearchHit>, Vec<SearchHit>)> {
        let mut hits: Vec<SearchHit> = Vec::new();
        let mut queries = vec![title.to_owned()];
        if !romaji.is_empty() && romaji != title {
            queries.push(romaji.to_owned());
        }
        for query in queries {
            let found = self.search(&query)?;
            if let Some(hit) = found
                .iter()
                .find(|h| h.anilist_id == Some(anilist_id))
                .cloned()
            {
                return Ok((Some(hit), found));
            }
            for hit in found {
                if hits.iter().all(|h| h.anidb_id != hit.anidb_id) {
                    hits.push(hit);
                }
            }
        }
        Ok((None, hits))
    }
}

fn items_of(v: &Value) -> Option<&Vec<Value>> {
    if let Some(a) = v.as_array() {
        Some(a)
    } else {
        v["items"].as_array()
    }
}

fn friendly(data: &Value, status: u16) -> &'static str {
    match data["code"].as_str().unwrap_or("") {
        "already_requested" => "Already requested",
        "already_tracked" => "AnimeFlow already tracks this series",
        "already_available" => "Already on Jellyfin",
        "missing_scope" => "The owner has not allowed you to do that on AnimeFlow",
        "revoked" => "Your AnimeFlow access was revoked",
        "missing_token" => "Link the Jellyfin server to use AnimeFlow",
        "bad_token" => "AnimeFlow: sign in to Jellyfin again",
        "own_account" => "You cannot change your own account",
        "search_unavailable" => "AniDB search is unavailable right now",
        "series_not_found" => "AnimeFlow does not know this series",
        "episode_not_found" => "AnimeFlow does not know this episode",
        "request_not_found" => "That request is gone",
        "not_found" => "AnimeFlow: not found",
        "invalid_state" => "That cannot be done in its current state",
        "rate_limited" => "AnimeFlow is busy, try again shortly",
        "network" => "AnimeFlow is unreachable",
        "jellyfin_unreachable" => "AnimeFlow cannot reach Jellyfin right now",
        _ => match status {
            401 => "AnimeFlow: sign in to Jellyfin again",
            403 => "The owner has not allowed you to do that on AnimeFlow",
            409 => "Already requested",
            429 => "AnimeFlow is busy, try again shortly",
            _ => "AnimeFlow request failed",
        },
    }
}

fn watch_progress(item: &starsync_core::JellyfinItem) -> f64 {
    let run = item.run_time_ticks.unwrap_or(0);
    let pos = item.user_data.playback_position_ticks;
    if run <= 0 || pos <= 0 {
        return 0.0;
    }
    (pos as f64 / run as f64).clamp(0.0, 1.0)
}

fn air_day(t: DateTime<Local>, date: &str) -> bool {
    let japan = t.with_timezone(&Utc) + chrono::Duration::hours(9);
    let Some(day) = date.get(..10).and_then(|s| s.parse::<NaiveDate>().ok()) else {
        return false;
    };
    day == japan.date_naive() || (japan.hour() < 5 && day.succ_opt() == Some(japan.date_naive()))
}

type Lookup = HashMap<String, Vec<(usize, i64, i64)>>;
pub(super) fn match_rows(entries: &mut [Entry], rows: &[Value], library: &[Value]) -> Lookup {
    let mut lookup = Lookup::new();
    let mut lib: HashMap<i64, (String, i64, i64)> = HashMap::new();
    for series in library {
        let Some(jf) = series["jellyfin_series_id"].as_str() else {
            continue;
        };
        if jf.is_empty() {
            continue;
        }
        for r in series["anilist_map"].as_array().into_iter().flatten() {
            if let (Some(id), Some(season)) = (r["anilist_id"].as_i64(), r["season"].as_i64()) {
                lib.entry(id)
                    .or_insert((jf.to_owned(), season, r["offset"].as_i64().unwrap_or(0)));
            }
        }
        for (season, id) in series["anilist_ids"].as_object().into_iter().flatten() {
            if let (Ok(season), Some(id)) = (season.parse::<i64>(), id.as_i64()) {
                lib.entry(id).or_insert((jf.to_owned(), season, 0));
            }
        }
    }
    let now = Local::now();
    for (index, e) in entries.iter_mut().enumerate() {
        let candidates: Vec<_> = rows
            .iter()
            .filter(|r| {
                r["episode_anilist_id"]
                    .as_i64()
                    .or_else(|| r["anilist_id"].as_i64())
                    == Some(e.id)
            })
            .collect();
        let numbered = candidates.iter().any(|r| r["anilist_episode"].is_i64());
        let by = |key: &str| candidates.iter().copied().find(|r| r[key] == e.episode);
        let row = if numbered {
            by("anilist_episode")
        } else {
            by("episode").or_else(|| by("absolute")).or_else(|| {
                candidates
                    .iter()
                    .copied()
                    .find(|r| r["air_date"].as_str().is_some_and(|d| air_day(e.time, d)))
            })
        };
        let lib_match = lib.get(&e.id).cloned();
        e.tracked = !candidates.is_empty();
        let mut target = None;
        if let Some(r) = row {
            let status = r["status"].as_str().unwrap_or("");
            e.kind = match status {
                "missing" => Some(StatusKind::Missing),
                "failed" => Some(StatusKind::Failed),
                "downloading" => Some(StatusKind::Downloading),
                "unmonitored" => Some(StatusKind::Unmonitored),
                "available" => Some(StatusKind::Available),
                _ => None,
            };
            e.progress = if status == "downloading" {
                r["progress"].as_f64().map(|p| p.clamp(0.0, 1.0))
            } else {
                None
            };
            e.reason = if matches!(status, "failed" | "missing") {
                r["reason"].as_str().filter(|s| !s.is_empty()).map(str::to_owned)
            } else {
                None
            };
            e.last_searched = r["last_searched_at"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|t| t.with_timezone(&Local));
            e.status = match status {
                "missing" => Some("Waiting for release".into()),
                "failed" => Some("Failed".into()),
                "downloading" => Some(r["progress"].as_f64().map_or("Downloading".into(), |p| {
                    format!("Downloading {:.0}%", p.clamp(0., 1.) * 100.)
                })),
                "unmonitored" => Some("Not monitored".into()),
                "available" => Some("Available".into()),
                _ => None,
            };
            e.series_id = r["series_id"].as_i64();
            e.season = r["season"].as_i64();
            if let (Some(season), Some(episode)) = (r["season"].as_i64(), r["episode"].as_i64()) {
                if status == "unmonitored" {
                    e.request = r["series_id"].as_i64().map(|id| [id, season, episode]);
                }
                if status == "available" {
                    let jf = r["jellyfin_series_id"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| lib_match.as_ref().map(|x| x.0.clone()));
                    e.jellyfin_series_id = jf.clone();
                    if let Some(jf) = jf.filter(|id| valid_jf_id(id)) {
                        target = Some((jf, season, episode));
                    }
                }
            }
        } else if e.tracked {
            e.kind = Some(if e.time > now {
                StatusKind::Upcoming
            } else {
                StatusKind::Missing
            });
            if let Some((jf, season, offset)) = &lib_match {
                e.jellyfin_series_id = Some(jf.clone());
                e.season = Some(*season);
                if e.time <= now {
                    target = Some((jf.clone(), *season, e.episode.saturating_add(*offset)));
                }
            }
        } else if let Some((jf, season, offset)) = &lib_match {
            e.jellyfin_series_id = Some(jf.clone());
            e.season = Some(*season);
            e.kind = Some(if e.time > now {
                StatusKind::Upcoming
            } else {
                StatusKind::InLibrary
            });
            if e.time <= now {
                target = Some((jf.clone(), *season, e.episode.saturating_add(*offset)));
            }
        } else {
            e.kind = Some(StatusKind::NotTracked);
        }
        if let Some((id, season, number)) = target.filter(|(id, _, _)| valid_jf_id(id)) {
            lookup
                .entry(id)
                .or_default()
                .push((index, season, number));
        }
    }
    lookup
}

fn valid_jf_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
