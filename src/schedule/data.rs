//! Flutter schedule_model.dart and anilist.dart. Persist only public
//! AniList rows. Account-specific matches are rebuilt in memory.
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
media{id title{romaji english} coverImage{large} isAdult popularity format}}}}"#;
const ERROR: &str = "Could not load AniList. Try refreshing.";
const FLOW_ERROR: &str = "AnimeFlow unavailable. Showing AniList airings.";
const LIMIT: u64 = 8 << 20;

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: i64,
    pub episode: i64,
    pub title: String,
    pub time: DateTime<Local>,
    pub cover: Option<String>,
    pub popularity: u64,
    pub tracked: bool,
    pub status: Option<String>,
    pub play: Option<JellyfinRef>,
    pub watched: bool,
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
        Some(Self {
            id: media["id"].as_i64()?,
            episode: row["episode"].as_i64()?,
            title: title.into(),
            time: Local.timestamp_opt(row["airingAt"].as_i64()?, 0).single()?,
            cover: media["coverImage"]["large"]
                .as_str()
                .filter(|u| {
                    u.starts_with("https://s4.anilist.co/")
                        || u.starts_with("https://s.anilist.co/")
                })
                .map(str::to_owned),
            popularity: media["popularity"].as_u64().unwrap_or(0),
            tracked: false,
            status: None,
            play: None,
            watched: false,
            request: None,
        })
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

fn json_body(mut response: ureq::http::Response<ureq::Body>) -> Option<Value> {
    if !response.status().is_success() {
        return None;
    }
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

pub struct Snapshot {
    pub entries: Vec<Entry>,
    pub notice: Option<&'static str>,
    pub flow: bool,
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
    let mut notice = None;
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
                notice = Some("Refresh failed. Showing saved airings.");
                saved.ok_or(e)?["rows"].take()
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
    if let Some(flow) = flow {
        match flow.overlay(&agent, from, to, &mut entries) {
            Ok(()) => connected = true,
            Err(e) => notice = Some(e),
        }
    }
    Ok(Snapshot {
        entries,
        notice,
        flow: connected,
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
    ) -> Result<()> {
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
        let data =
            get(&format!("/schedule?from={}&to={}", stamp(from), stamp(to))).ok_or(FLOW_ERROR)?;
        let rows = data["items"].as_array().ok_or(FLOW_ERROR)?;
        let library = get("/library").unwrap_or_default();
        let lookup = match_rows(
            entries,
            rows,
            library["items"].as_array().map_or(&[], Vec::as_slice),
        );
        if entries.iter().any(|e| e.request.is_some()) {
            let me = get("/me").unwrap_or_default();
            if !me["scopes"]
                .as_array()
                .is_some_and(|scopes| scopes.iter().any(|s| s == "request"))
            {
                for e in entries.iter_mut() {
                    e.request = None;
                }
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
                    entry.play = Some(JellyfinRef::from_item(item, &a.server_id));
                    entry.status = Some(
                        if entry.watched {
                            "Watched"
                        } else {
                            "On Jellyfin"
                        }
                        .into(),
                    );
                } else {
                    entry.status = Some("Not on Jellyfin yet".into());
                }
            }
        }
        Ok(())
    }

    pub fn request(&self, [series, season, episode]: [i64; 3]) -> Result<()> {
        let body = json!({"series_id":series,"season":season,"episode":episode});
        agent()
            .post(format!("{}/requests", self.base))
            .header("X-Emby-Token", self.account.token.as_str())
            .header("Content-Type", "application/json")
            .send(body.to_string().as_str())
            .ok()
            .filter(|r| r.status().is_success())
            .map(|_| ())
            .ok_or("Could not request this episode")
    }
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
    let mut runs = HashMap::new();
    for series in library {
        let Some(jf) = series["jellyfin_series_id"].as_str() else {
            continue;
        };
        for r in series["anilist_map"].as_array().into_iter().flatten() {
            if let (Some(id), Some(season)) = (r["anilist_id"].as_i64(), r["season"].as_i64()) {
                runs.entry(id)
                    .or_insert((jf, season, r["offset"].as_i64().unwrap_or(0)));
            }
        }
        for (season, id) in series["anilist_ids"].as_object().into_iter().flatten() {
            if let (Ok(season), Some(id)) = (season.parse::<i64>(), id.as_i64()) {
                runs.entry(id).or_insert((jf, season, 0));
            }
        }
    }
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
        let run = runs.get(&e.id).copied();
        e.tracked = !candidates.is_empty() || run.is_some();
        let target = if let Some(r) = row {
            let status = r["status"].as_str().unwrap_or("");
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
            let (Some(season), Some(episode)) = (r["season"].as_i64(), r["episode"].as_i64())
            else {
                continue;
            };
            if status == "unmonitored" {
                e.request = r["series_id"].as_i64().map(|id| [id, season, episode]);
            }
            if status != "available" {
                continue;
            }
            r["jellyfin_series_id"]
                .as_str()
                .or_else(|| run.map(|x| x.0))
                .map(|id| (id, season, episode))
        } else if e.time <= Local::now() {
            run.map(|(id, season, offset)| (id, season, e.episode.saturating_add(offset)))
        } else {
            None
        };
        if let Some((id, season, number)) = target.filter(|(id, _, _)| {
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }) {
            lookup
                .entry(id.to_owned())
                .or_default()
                .push((index, season, number));
        }
    }
    lookup
}
