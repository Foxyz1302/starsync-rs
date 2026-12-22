//! Public AniList airing schedule (`anilist.dart`): airings for a range
//! with memory (10 min) and disk (1 h) caches, one 429 retry, and stale
//! cached rows when the request fails.

use chrono::{DateTime, Local, TimeZone, Utc};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufReader, BufWriter, Read, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

pub const ANILIST: &str = "https://graphql.anilist.co";
const LIMIT: u64 = 8 << 20;
const MAX_PAGES: usize = 40;
const MEMORY_WINDOWS: usize = 4;
const MEMORY_TTL: f64 = 600.0;
const DISK_TTL: f64 = 3600.0;

const QUERY: &str = r#"query($from:Int,$to:Int,$page:Int){Page(page:$page,perPage:50){pageInfo{hasNextPage}
airingSchedules(airingAt_greater:$from,airingAt_lesser:$to,sort:TIME){airingAt episode
media{id idMal title{romaji english native} synonyms coverImage{large color} bannerImage isAdult popularity format}}}}"#;

#[derive(Clone, Debug, PartialEq)]
pub struct Airing {
    pub anilist_id: i64,
    /// English title, else romaji, else "?".
    pub title: String,
    pub title_romaji: String,
    pub title_native: String,
    /// Other names (translations, abbreviations), for matching only; not
    /// kept by [`Airing::to_json`].
    pub synonyms: Vec<String>,
    pub id_mal: Option<i64>,
    pub episode: i64,
    pub time: DateTime<Utc>,
    pub cover: Option<String>,
    pub banner: Option<String>,
    pub color: Option<String>,
    pub popularity: u64,
}

impl Airing {
    /// Every name it goes by (English, romaji, native, synonyms), for
    /// matching.
    pub fn names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for t in [
            self.title.as_str(),
            self.title_romaji.as_str(),
            self.title_native.as_str(),
        ]
        .into_iter()
        .chain(self.synonyms.iter().map(String::as_str))
        {
            let t = t.trim();
            if t.is_empty() || t == "?" || out.iter().any(|x: &String| x == t) {
                continue;
            }
            out.push(t.to_owned());
        }
        out
    }

    pub fn from_row(row: &Value) -> Option<Self> {
        let media = &row["media"];
        if media["isAdult"] == true || media["format"] == "MUSIC" {
            return None;
        }
        let id = media["id"].as_i64()?;
        let airing_at = row["airingAt"].as_i64()?;
        let episode = row["episode"].as_i64()?;
        let t = &media["title"];
        let romaji = t["romaji"].as_str().unwrap_or("").to_owned();
        let english = t["english"].as_str().unwrap_or("").to_owned();
        let native = t["native"].as_str().unwrap_or("").to_owned();
        let title = if !english.is_empty() {
            english
        } else if !romaji.is_empty() {
            romaji.clone()
        } else {
            "?".to_owned()
        };
        let synonyms = media["synonyms"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .take(100)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let cover = media["coverImage"]["large"].as_str().map(str::to_owned);
        let banner = media["bannerImage"].as_str().map(str::to_owned);
        let color = media["coverImage"]["color"]
            .as_str()
            .and_then(parse_hex_color);
        Some(Self {
            anilist_id: id,
            title,
            title_romaji: romaji,
            title_native: native,
            synonyms,
            id_mal: media["idMal"].as_i64(),
            episode,
            time: Utc.timestamp_opt(airing_at, 0).single()?,
            cover,
            banner,
            color,
            popularity: media["popularity"].as_u64().unwrap_or(0),
        })
    }

    /// This airing in AniList's row shape: [`Airing::from_row`] reads it
    /// back (the kept schedule, without synonyms).
    pub fn to_json(&self) -> Value {
        let mut title = json!({
            "romaji": self.title_romaji.as_str(),
            "english": self.title.as_str(),
        });
        if !self.title_native.is_empty() {
            title["native"] = json!(self.title_native.as_str());
        }
        let mut cover = json!({});
        if let Some(url) = &self.cover {
            cover["large"] = json!(url.as_str());
        }
        if let Some(c) = &self.color {
            cover["color"] = json!(c.as_str());
        }
        let mut media = json!({
            "id": self.anilist_id,
            "title": title,
            "coverImage": cover,
            "popularity": self.popularity,
        });
        if let Some(mal) = self.id_mal {
            media["idMal"] = json!(mal);
        }
        if let Some(banner) = &self.banner {
            media["bannerImage"] = json!(banner.as_str());
        }
        json!({
            "airingAt": self.time.timestamp(),
            "episode": self.episode,
            "media": media,
        })
    }

    pub fn local_day(&self) -> chrono::NaiveDate {
        self.time.with_timezone(&Local).date_naive()
    }
}

pub fn parse_hex_color(s: &str) -> Option<String> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(h, 16).ok()?;
    Some(format!("#{}", h.to_ascii_lowercase()))
}

#[derive(Clone, Debug)]
pub struct AniListError {
    pub message: String,
    pub status: Option<u16>,
}

impl std::fmt::Display for AniListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Clone, Debug)]
pub struct AniListSchedule {
    pub airings: Vec<Airing>,
    pub fetched_at: f64,
    pub stale_since: Option<f64>,
}

#[derive(Default)]
pub struct AniListCache {
    mem: HashMap<i64, CachedPages>,
}

struct CachedPages {
    fetched: f64,
    from: i64,
    to: i64,
    raw: Arc<[Value]>,
}

struct RawCached {
    fetched: f64,
    raw: Arc<[Value]>,
}

// Borrow the response rows while encoding and take ownership on reload.
// The disk shape stays compatible with existing airings.json files.
#[derive(serde::Serialize, serde::Deserialize)]
struct DiskSchedule<T> {
    from: i64,
    to: i64,
    saved: i64,
    rows: T,
}

/// Each page is bounded independently. The combined cache must also fit
/// the reader's limit, including JSON escaping and envelope fields.
struct CacheWriter<W> {
    output: W,
    remaining: u64,
}

impl<W: Write> Write for CacheWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(std::io::Error::other("airing cache exceeds read limit"));
        }
        let n = self.output.write(bytes)?;
        self.remaining -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.output.flush()
    }
}

pub struct AniListClient {
    endpoint: String,
    cache_dir: Option<PathBuf>,
    cache: Arc<Mutex<AniListCache>>,
    delay: Arc<dyn Fn(Duration) + Send + Sync>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl AniListClient {
    pub fn new(
        endpoint: impl Into<String>,
        cache_dir: Option<PathBuf>,
        cache: Arc<Mutex<AniListCache>>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            cache_dir,
            cache,
            delay: Arc::new(|d| std::thread::sleep(d)),
            clock: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0)
            }),
        }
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

    pub fn schedule(&self, from: i64, to: i64, force: bool) -> Result<AniListSchedule, AniListError> {
        let now = (self.clock)();
        let mem_hit = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .mem
                .get(&from)
                .filter(|c| c.to == to)
                .map(|c| RawCached {
                    fetched: c.fetched,
                    raw: c.raw.clone(),
                })
        };
        if !force
            && let Some(hit) = &mem_hit
            && now - hit.fetched < MEMORY_TTL
        {
            return Ok(result(hit, false));
        }
        let disk = self.read_disk(from, to);
        if !force
            && let Some(hit) = &disk
            && now - hit.fetched < DISK_TTL
        {
            self.remember(from, to, hit);
            return Ok(result(hit, false));
        }
        match self.fetch(from, to) {
            Ok(rows) => {
                let fetched = (self.clock)();
                let hit = RawCached { fetched, raw: rows.into() };
                self.remember(from, to, &hit);
                self.write_disk(from, to, &hit);
                Ok(result(&hit, false))
            }
            Err(err) => {
                let stale = [mem_hit, disk]
                    .into_iter()
                    .flatten()
                    .max_by(|a, b| a.fetched.total_cmp(&b.fetched));
                match stale {
                    Some(hit) => Ok(result(&hit, true)),
                    None => Err(err),
                }
            }
        }
    }

    fn remember(&self, from: i64, to: i64, hit: &RawCached) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.mem.len() == MEMORY_WINDOWS && !cache.mem.contains_key(&from) {
            let oldest = cache.mem.values()
                .min_by(|a, b| a.fetched.total_cmp(&b.fetched).then(a.from.cmp(&b.from)))
                .map(|page| page.from);
            if let Some(key) = oldest {
                cache.mem.remove(&key);
            }
        }
        cache.mem.insert(
            from,
            CachedPages {
                fetched: hit.fetched,
                from,
                to,
                raw: hit.raw.clone(),
            },
        );
    }

    fn file(&self) -> Option<PathBuf> {
        self.cache_dir.as_ref().map(|d| d.join("airings.json"))
    }

    fn read_disk(&self, from: i64, to: i64) -> Option<RawCached> {
        let file = self.file()?;
        let f = std::fs::File::open(file).ok()?;
        // Older builds could publish an oversized aggregate. Skip it
        // without parsing a truncated prefix. The next fitting write
        // replaces it atomically.
        if f.metadata().ok()?.len() > LIMIT {
            return None;
        }
        let data: DiskSchedule<Vec<Value>> = serde_json::from_reader(BufReader::new(f.take(LIMIT))).ok()?;
        if data.from != from || data.to != to {
            return None;
        }
        Some(RawCached {
            fetched: data.saved as f64,
            raw: data.rows.into(),
        })
    }

    fn write_disk(&self, from: i64, to: i64, hit: &RawCached) {
        let Some(file) = self.file() else { return };
        let Some(dir) = file.parent() else { return };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let data = DiskSchedule { from, to, saved: hit.fetched as i64, rows: hit.raw.as_ref() };
        let Ok(mut tmp) = tempfile::NamedTempFile::new_in(dir) else { return };
        {
            let mut writer = CacheWriter { output: BufWriter::new(&mut tmp), remaining: LIMIT };
            if serde_json::to_writer(&mut writer, &data).is_err() || writer.flush().is_err() {
                // Never replace a useful stale copy with partial rows.
                return;
            }
        }
        let _ = tmp.persist(&file);
    }

    fn fetch(&self, from: i64, to: i64) -> Result<Vec<Value>, AniListError> {
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let body = json!({
                "query": QUERY,
                "variables": {"from": from - 1, "to": to, "page": page},
            });
            let (data, body) = self.graphql(&body.to_string())?;
            let p = data
                .get("Page")
                .filter(|p| p.is_object())
                .ok_or_else(|| AniListError {
                    message: format!("AniList: bad response{}", error_text(&body)),
                    status: None,
                })?;
            if let Some(rows) = p["airingSchedules"].as_array() {
                out.extend(rows.iter().cloned());
            }
            if p["pageInfo"]["hasNextPage"] != true {
                break;
            }
        }
        Ok(out)
    }

    fn graphql(&self, body: &str) -> Result<(Value, Value), AniListError> {
        static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
            ureq::Agent::config_builder()
                .max_redirects(0)
                .http_status_as_error(false)
                .timeout_global(Some(Duration::from_secs(20)))
                .user_agent(format!("Starsync/{}", env!("CARGO_PKG_VERSION")))
                .build()
                .new_agent()
        });
        for attempt in 0.. {
            let response = match AGENT
                .post(&self.endpoint)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json")
                .send(body)
            {
                Ok(r) => r,
                Err(ureq::Error::Timeout(_)) => {
                    return Err(AniListError {
                        message: "AniList timed out".into(),
                        status: None,
                    });
                }
                Err(e) => {
                    return Err(AniListError {
                        message: format!("AniList unreachable: {e}"),
                        status: None,
                    });
                }
            };
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            let text = read_text(response);
            let j = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
            if status == 429 && attempt == 0 {
                let wait = retry_after.unwrap_or(60).clamp(1, 65);
                (self.delay)(Duration::from_secs(wait));
                continue;
            }
            if status != 200 {
                return Err(AniListError {
                    message: format!("AniList HTTP {status}{}", error_text(&j)),
                    status: Some(status as u16),
                });
            }
            let data = j
                .get("data")
                .filter(|d| d.is_object())
                .cloned()
                .unwrap_or(Value::Null);
            return Ok((data, j));
        }
        unreachable!()
    }
}

fn read_text(response: ureq::http::Response<ureq::Body>) -> String {
    let mut data = Vec::new();
    let _ = response
        .into_body()
        .as_reader()
        .take(LIMIT + 1)
        .read_to_end(&mut data);
    if data.len() as u64 > LIMIT {
        data.truncate(LIMIT as usize);
    }
    String::from_utf8_lossy(&data).into_owned()
}

fn error_text(j: &Value) -> String {
    let errs = &j["errors"];
    let Some(first) = errs.as_array().and_then(|a| a.first()) else {
        return String::new();
    };
    match first["message"].as_str() {
        Some(m) => format!(": {m}"),
        None => String::new(),
    }
}

fn result(c: &RawCached, stale: bool) -> AniListSchedule {
    AniListSchedule {
        airings: c.raw.iter().filter_map(Airing::from_row).collect(),
        fetched_at: c.fetched,
        stale_since: stale.then_some(c.fetched),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn airing_round_trips_row_shape_without_synonyms() {
        let row = json!({
            "airingAt": 1794067200,
            "episode": 5,
            "media": {
                "id": 7,
                "idMal": 52991,
                "title": {"romaji": "Sousou no Frieren", "english": "Frieren", "native": "葬送のフリーレン"},
                "synonyms": ["Frieren at the Funeral"],
                "coverImage": {"large": "https://img/c.jpg", "color": "#1A2B3C"},
                "bannerImage": "https://img/b.jpg",
                "popularity": 123456,
            },
        });
        let a = Airing::from_row(&row).unwrap();
        assert_eq!(
            (a.anilist_id, a.title.as_str(), a.title_romaji.as_str(), a.episode),
            (7, "Frieren", "Sousou no Frieren", 5)
        );
        assert_eq!(a.title_native, "葬送のフリーレン");
        assert_eq!(a.synonyms, vec!["Frieren at the Funeral"]);
        assert_eq!(a.id_mal, Some(52991));
        assert_eq!(a.color.as_deref(), Some("#1a2b3c"));
        let back = Airing::from_row(&a.to_json()).unwrap();
        assert_eq!(back.anilist_id, 7);
        assert_eq!(back.title, "Frieren");
        assert_eq!(back.title_native, "葬送のフリーレン");
        assert_eq!(back.id_mal, Some(52991));
        assert!(back.synonyms.is_empty(), "matching-only field not kept");
        assert_eq!(back.cover.as_deref(), Some("https://img/c.jpg"));
        assert_eq!(back.banner.as_deref(), Some("https://img/b.jpg"));
        assert_eq!(back.color.as_deref(), Some("#1a2b3c"));
        assert_eq!(back.popularity, 123456);
        assert_eq!(a.names(), vec!["Frieren", "Sousou no Frieren", "葬送のフリーレン", "Frieren at the Funeral"]);
    }

    #[test]
    fn schedule_query_matches_flutter_anilist_dart() {
        // Pinned to `AniListClient.query` in Flutter's anilist.dart. AniList
        // 400s on a malformed query ("Syntax Error: Expected Name, found
        // <EOF>"), which the schedule surfaces only as stale cached data,
        // so a dropped closing brace must fail here, not in production.
        assert_eq!(
            QUERY,
            r#"query($from:Int,$to:Int,$page:Int){Page(page:$page,perPage:50){pageInfo{hasNextPage}
airingSchedules(airingAt_greater:$from,airingAt_lesser:$to,sort:TIME){airingAt episode
media{id idMal title{romaji english native} synonyms coverImage{large color} bannerImage isAdult popularity format}}}}"#
        );
    }

    #[test]
    fn schedule_sends_syntactically_valid_query() {
        use std::io::{BufRead, BufReader, Read as _, Write as _};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut input = BufReader::new(&stream);
            let mut size = 0;
            for line in input.by_ref().lines() {
                let line = line.unwrap().to_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.strip_prefix("content-length: ") {
                    size = n.parse().unwrap();
                }
            }
            let mut bytes = vec![0; size];
            input.read_exact(&mut bytes).unwrap();
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            let query = request["query"].as_str().unwrap().to_owned();
            // Mimic AniList: unbalanced braces are a 400 syntax error.
            let balanced = query.bytes().filter(|b| *b == b'{').count()
                == query.bytes().filter(|b| *b == b'}').count();
            let (status, body) = if balanced {
                (200, r#"{"data":{"Page":{"pageInfo":{"hasNextPage":false},"airingSchedules":[{"airingAt":1796590800,"episode":3,"media":{"id":7,"title":{"romaji":"X"},"popularity":1}}]}}}"#)
            } else {
                (400, r#"{"errors":[{"message":"Syntax Error: Expected Name, found <EOF>"}]}"#)
            };
            write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            query
        });
        let client = AniListClient::new(
            address,
            None,
            Arc::new(Mutex::new(AniListCache::default())),
        );
        let sched = client.schedule(1796590800, 1799010000, true).unwrap();
        assert_eq!(sched.airings.len(), 1);
        assert_eq!(sched.stale_since, None);
        assert_eq!(worker.join().unwrap(), QUERY);
    }

    #[test]
    fn oversized_schedule_keeps_the_full_response_and_previous_disk_cache() {
        let dir = tempfile::tempdir().unwrap();
        let client = AniListClient::new("", Some(dir.path().to_owned()), Default::default())
            .with_clock(Arc::new(|| 30.0), Arc::new(|_| {}));
        let row = json!({"airingAt": 10, "episode": 1, "media": {"id": 7, "synonyms": ["Blue"]}});
        let previous = RawCached { fetched: 10.0, raw: vec![row.clone()].into() };
        client.write_disk(0, 100, &previous);
        let mut large = row.clone();
        large["episode"] = json!(2);
        // Escaping makes the aggregate too large even though the input
        // strings themselves are smaller than the disk limit.
        large["extra"] = Value::String("\n".repeat(LIMIT as usize / 2));
        let latest = RawCached { fetched: 20.0, raw: vec![row, large].into() };
        client.remember(0, 100, &latest);
        client.write_disk(0, 100, &latest);
        let response = client.schedule(0, 100, false).unwrap();
        assert_eq!(response.airings.len(), 2);
        assert_eq!(response.airings[1].episode, 2);
        let disk = client.read_disk(0, 100).unwrap();
        assert_eq!(disk.raw, previous.raw);
        assert_eq!(disk.fetched, 10.0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn oversized_legacy_schedule_is_ignored_and_replaced_privately() {
        let dir = tempfile::tempdir().unwrap();
        let client = AniListClient::new("", Some(dir.path().to_owned()), Default::default());
        let path = client.file().unwrap();
        let old = br#"{"from":1,"to":2,"saved":3,"rows":[]}"#;
        std::fs::write(&path, old).unwrap();
        assert_eq!(client.read_disk(1, 2).unwrap().fetched, 3.0);
        // Even an otherwise valid prefix padded right to the limit must
        // not make the old oversized file look like a usable window.
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&vec![b' '; LIMIT as usize + 1 - old.len()]).unwrap();
        drop(file);
        assert!(client.read_disk(1, 2).is_none());
        client.write_disk(1, 2, &RawCached { fetched: 4.0, raw: Vec::new().into() });
        assert_eq!(client.read_disk(1, 2).unwrap().fetched, 4.0);
        let meta = std::fs::metadata(path).unwrap();
        assert!(meta.len() <= LIMIT);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn schedule_windows_reuse_rows_and_evict_oldest() {
        let cache = Arc::new(Mutex::new(AniListCache::default()));
        let client = AniListClient::new(String::new(), None, cache.clone());
        let raw: Arc<[Value]> = vec![json!({"episode":1})].into();
        for start in 0..=MEMORY_WINDOWS as i64 {
            client.remember(start, start + 1, &RawCached { fetched: start as f64, raw: raw.clone() });
        }
        let cache = cache.lock().unwrap();
        assert_eq!(cache.mem.len(), MEMORY_WINDOWS);
        assert!(!cache.mem.contains_key(&0));
        assert!(Arc::ptr_eq(&raw, &cache.mem[&1].raw));
    }

    #[test]
    fn adult_and_music_rows_are_dropped() {
        let mut row = json!({"airingAt": 1, "episode": 1, "media": {"id": 1, "title": {"romaji": "X"}}});
        row["media"]["isAdult"] = json!(true);
        assert!(Airing::from_row(&row).is_none());
        row["media"]["isAdult"] = json!(false);
        row["media"]["format"] = json!("MUSIC");
        assert!(Airing::from_row(&row).is_none());
    }
}
