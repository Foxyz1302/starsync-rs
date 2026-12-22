//! Device-owned AniList identities for Files. The query contains only a
//! title or a public media ID. Paths, release groups, playback history and offsets stay local.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use starsync_core::library::{
    LocalEpisode, LocalKind, MatchCandidate, match_key, movie_match_key, normalize_series,
    score_match, season_marker,
};
use std::{collections::BTreeMap, io::Read, path::Path, time::Duration};

pub const ENDPOINT: &str = "https://graphql.anilist.co";
macro_rules! query {
    ($var:literal, $arg:literal) => {
        concat!("query(", $var, "){Page(perPage:12){media(type:ANIME,", $arg, r#",isAdult:false){
 relations{edges{relationType node{id type format isAdult}}}
 id format episodes seasonYear title{romaji english native} synonyms
 coverImage{large} bannerImage streamingEpisodes{title}
}}}"#)
    };
}
const SEARCH: &str = query!("$q:String!", "search:$q");
const BY_ID: &str = query!("$id:Int!", "id:$id");

#[derive(Clone, Debug)]
pub struct Target {
    pub key: String,
    pub title: String,
    pub show_key: String,
    pub folder: String,
    season: Option<i32>,
    name: Option<String>,
    year: Option<i32>,
    pub movie: bool,
}
impl Target {
    pub fn for_file(e: &LocalEpisode) -> Option<Self> {
        let movie = e.kind == LocalKind::Movie;
        if !movie && e.kind != LocalKind::Episode {
            return None;
        }
        let title = if movie && !e.parsed.series.is_empty() {
            &e.parsed.series
        } else {
            &e.title
        };
        let normalized = normalize_series(title);
        if normalized.is_empty() {
            return None;
        }
        let key = if movie {
            format!(
                "{}|{:?}",
                movie_match_key(&normalized, e.movie_number),
                e.parsed.year
            )
        } else {
            match_key(&e.show_key, e.season, e.season_name.as_deref())
        };
        Some(Self {
            key: key.to_string(),
            title: title.clone(),
            show_key: e.show_key.clone(),
            folder: e.folder().to_owned(),
            season: e.season,
            name: e.season_name.clone(),
            year: e.parsed.year,
            movie,
        })
    }
    fn names(&self) -> Vec<String> {
        let base = normalize_series(&self.title);
        if let Some(name) = &self.name {
            return vec![normalize_series(&format!("{base} {name}"))];
        }
        match self.season.filter(|n| *n > 1) {
            Some(n) => {
                let suffix = match n % 100 {
                    11..=13 => "th",
                    _ => match n % 10 {
                        1 => "st",
                        2 => "nd",
                        3 => "rd",
                        _ => "th",
                    },
                };
                vec![
                    format!("{base} season {n}"),
                    format!("{base} {n}{suffix} season"),
                    format!("{base} s{n}"),
                    format!("{base} {n}"),
                ]
            }
            None => vec![base],
        }
    }
    pub fn query(&self) -> String {
        if self.name.is_some() || self.season.is_some_and(|n| n > 1) {
            self.names()[0].clone()
        } else {
            self.title.clone()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub id: u64,
    pub title: String,
    /// The romaji title, when AniList gave one (dialog hit subtitle
    /// shows it when it differs from `title`, Dart `AniListEntry.romaji`).
    #[serde(default)]
    pub romaji: String,
    pub format: String,
    pub year: Option<i32>,
    pub episodes: Option<u32>,
    #[serde(default)]
    pub sequel: Option<u64>,
    #[serde(default)]
    pub relations_loaded: bool,
    pub cover: Option<String>,
    pub banner: Option<String>,
    pub titles: BTreeMap<i32, String>,
    #[serde(skip)]
    names: Vec<String>,
}
pub fn safe_art(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.host_str() == Some("s4.anilist.co")
            && u.port().is_none()
            && u.username().is_empty()
            && u.password().is_none()
            && u.path().starts_with("/file/")
    })
}
impl Entry {
    pub fn parse(m: &Value) -> Option<Self> {
        let id = m["id"].as_u64().filter(|id| *id > 0)?;
        let format = m["format"].as_str()?.to_owned();
        if !matches!(
            format.as_str(),
            "TV" | "TV_SHORT" | "ONA" | "MOVIE" | "OVA" | "SPECIAL"
        ) {
            return None;
        }
        let names: Vec<_> = ["english", "romaji", "native"]
            .into_iter()
            .filter_map(|k| m["title"][k].as_str())
            .chain(
                m["synonyms"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            )
            .filter(|n| !n.trim().is_empty())
            .take(40)
            .map(str::to_owned)
            .collect();
        let title = names.first()?.clone();
        let romaji = m["title"]["romaji"].as_str().unwrap_or_default().trim().to_owned();
        let art = |v: &Value| v.as_str().filter(|u| safe_art(u)).map(str::to_owned);
        let titles = m["streamingEpisodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| {
                let (n, t) = v["title"]
                    .as_str()?
                    .strip_prefix("Episode ")?
                    .split_once(" - ")?;
                Some((n.parse().ok()?, t.trim().to_owned()))
            })
            .take(1000)
            .collect();
        let edges = m["relations"]["edges"].as_array();
        let mut sequels = edges.into_iter().flatten().filter_map(|edge| {
            let node = &edge["node"];
            (edge["relationType"] == "SEQUEL" && node["type"] == "ANIME"
                && node["isAdult"] == false
                && matches!(node["format"].as_str(), Some("TV" | "TV_SHORT" | "ONA")))
                .then(|| node["id"].as_u64()).flatten().filter(|n| *n > 0 && *n != id)
        });
        let sequel = sequels.next().filter(|_| sequels.next().is_none());
        Some(Self {
            id,
            sequel,
            relations_loaded: edges.is_some(),
            title,
            romaji,
            format,
            year: m["seasonYear"].as_i64().and_then(|v| v.try_into().ok()),
            episodes: m["episodes"].as_u64().and_then(|v| v.try_into().ok()),
            cover: art(&m["coverImage"]["large"]),
            banner: art(&m["bannerImage"]),
            titles,
            names,
        })
    }
    pub fn label(&self) -> String {
        let mut parts = vec![self.title.clone(), self.format.clone()];
        if let Some(year) = self.year {
            parts.push(year.to_string())
        }
        if let Some(n) = self.episodes {
            parts.push(format!("{n} ep"))
        }
        parts.push(format!("#{}", self.id));
        parts.join(" · ")
    }
    /// Dialog hit subtitle (Dart WrongShowDialog ListTile): romaji
    /// when different, format with spaces, year, "N eps".
    pub fn hit_subtitle(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.romaji.is_empty() && self.romaji != self.title {
            parts.push(self.romaji.clone());
        }
        if !self.format.is_empty() {
            parts.push(self.format.replace('_', " "));
        }
        if let Some(year) = self.year {
            parts.push(year.to_string());
        }
        if let Some(n) = self.episodes {
            parts.push(format!("{n} eps"));
        }
        parts.join(" · ")
    }
}
/// Use the port's title and season hints for ordering. Only a unique
/// exact alias with compatible type and year is safe to apply unattended.
pub type Ranked = (Vec<Entry>, Option<usize>);

pub fn rank(target: &Target, entries: Vec<Entry>) -> Ranked {
    ranked(target, entries).0
}

fn ranked(target: &Target, mut entries: Vec<Entry>) -> (Ranked, bool) {
    let names = target.names();
    let mut ranked = entries
        .drain(..)
        .enumerate()
        .map(|(rank, entry)| {
            let candidate = MatchCandidate {
                names: entry.names.clone(),
                is_movie: entry.format == "MOVIE",
                is_series: matches!(entry.format.as_str(), "TV" | "TV_SHORT" | "ONA"),
            };
            let year = target.year.is_none() || target.year == entry.year;
            let compatible = if target.movie {
                candidate.is_movie
            } else {
                candidate.is_series
                    && season_marker(&candidate.names)
                        .is_none_or(|n| n == target.season.unwrap_or(1))
            };
            let exact = year
                && compatible
                && candidate
                    .names
                    .iter()
                    .any(|n| names.contains(&normalize_series(n)));
            let score = score_match(
                &candidate,
                &target.title,
                target.season,
                target.name.as_deref(),
                target.movie,
                rank,
            );
            (exact, score + if year { 0.15 } else { 0. }, entry)
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.total_cmp(&a.1)));
    let mut exact = ranked.iter().enumerate().filter(|(_, e)| e.0);
    let best = exact
        .next()
        .map(|(i, _)| i)
        .filter(|_| exact.next().is_none());
    let any_exact = ranked.first().is_some_and(|row| row.0);
    ((ranked.into_iter().map(|(_, _, e)| e).collect(), best), any_exact)
}

fn agent() -> &'static ureq::Agent {
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .max_redirects(0)
            .user_agent("Starsync-RS/0.1")
            .build()
            .new_agent()
    });
    &AGENT
}
pub fn search(endpoint: &str, query: &str) -> Result<Vec<Entry>, &'static str> {
    request(endpoint, json!({"query":SEARCH,"variables":{"q":query}}))
}

/// Only auto-searches may fall back to walking a uniquely matched base series.
/// Keep ambiguous results for manual review, including remakes.
pub fn search_season(
    endpoint: &str,
    target: &Target,
    pause: impl Fn(),
) -> Result<Ranked, &'static str> {
    let (initial, exact) = ranked(target, search(endpoint, &target.query())?);
    let Some(season) = target.season.filter(|s| (2..=30).contains(s)) else {
        return Ok(initial);
    };
    if exact || target.name.is_some() || target.movie {
        return Ok(initial);
    }
    pause();
    let hits = search(endpoint, &target.title)?;
    let (direct, exact) = ranked(target, hits.clone());
    if exact { return Ok(direct); }
    let mut base = target.clone();
    base.season = None;
    base.year = None;
    let (mut series, best) = rank(&base, hits);
    let Some(index) = best else { return Ok(initial) };
    let mut entry = series.remove(index);
    let mut visited = vec![entry.id];
    for step in 2..=season {
        let Some(id) = entry.sequel.filter(|id| !visited.contains(id)) else {
            return Ok(initial);
        };
        visited.push(id);
        pause();
        entry = by_id(endpoint, id)?;
        if season_marker(&entry.names).is_some_and(|n| n != step) {
            return Ok(initial);
        }
    }
    if target.year.is_some() && target.year != entry.year {
        return Ok(initial);
    }
    Ok((vec![entry], Some(0)))
}

pub fn by_id(endpoint: &str, id: u64) -> Result<Entry, &'static str> {
    request(endpoint, json!({"query":BY_ID,"variables":{"id":id}}))?
        .into_iter().find(|entry| entry.id == id).ok_or("Missing AniList entry")
}

fn request(endpoint: &str, payload: Value) -> Result<Vec<Entry>, &'static str> {
    let payload = payload.to_string();
    let mut response = agent()
        .post(endpoint)
        .header("Content-Type", "application/json")
        .send(payload.as_str())
        .map_err(|e| match e {
            ureq::Error::StatusCode(429) => "AniList rate limit reached. Try again later.",
            _ => "AniList unavailable. Existing matches are unchanged.",
        })?;
    let data: Value = serde_json::from_reader(response.body_mut().as_reader().take(2 << 20))
        .map_err(|_| "Invalid AniList response")?;
    let rows = data
        .pointer("/data/Page/media")
        .and_then(Value::as_array)
        .ok_or("No search results returned")?;
    Ok(rows.iter().filter_map(Entry::parse).take(12).collect())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Match {
    pub entry: Entry,
    pub offset: i32,
}
pub type Matches = BTreeMap<String, Match>;

/// Everything the Files matcher persists in `file-anilist.json`:
/// manual matches, folder/show pins (full entries so pinned art and
/// titles show even with no match row), and per-season episode
/// offsets (Dart `ShowMatcher`'s `pin:show`, `pin:folder`,
/// `offset:` keys).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Corrections {
    #[serde(default)]
    pub entries: BTreeMap<u64, Entry>,
    #[serde(default)]
    pub matches: Matches,
    #[serde(default)]
    pub show_pins: BTreeMap<String, Entry>,
    #[serde(default)]
    pub folder_pins: BTreeMap<String, Entry>,
    #[serde(default)]
    pub offsets: BTreeMap<String, i32>,
}

/// Loads the matcher store. Old files (a bare `{key: Match}` map)
/// are read as matches with no pins/offsets.
pub fn load_corrections(file: &Path) -> Corrections {
    let raw = std::fs::File::open(file)
        .ok()
        .and_then(|f| serde_json::from_reader::<_, Value>(f.take(8 << 20)).ok());
    let Some(raw) = raw else { return Corrections::default() };
    let is_store = raw
        .as_object()
        .is_some_and(|o| o.contains_key("matches") || o.contains_key("showPins") || o.contains_key("folder_pins") || o.contains_key("show_pins"));
    if is_store {
        let normalized = {
            let mut v = raw;
            if let Some(o) = v.as_object_mut() {
                // Serde field names are the Rust snake_case ones.
                if let Some(m) = o.remove("showPins") {
                    o.entry("show_pins").or_insert(m);
                }
                if let Some(m) = o.remove("folderPins") {
                    o.entry("folder_pins").or_insert(m);
                }
            }
            v
        };
        serde_json::from_value(normalized).unwrap_or_default()
    } else {
        let matches: Matches = serde_json::from_value(raw).unwrap_or_default();
        Corrections { matches, ..Corrections::default() }
    }
}

pub fn save_corrections(file: &Path, data: &Corrections) -> std::io::Result<()> {
    let dir = file.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    {
        use std::io::{BufWriter, Write};
        let mut writer = BufWriter::new(tmp.as_file_mut());
        serde_json::to_writer(&mut writer, data)?;
        writer.flush()?;
    }
    if tmp.as_file().metadata()?.len() > 8 << 20 {
        return Err(std::io::Error::other("match store full"));
    }
    tmp.persist(file)?;
    Ok(())
}

pub fn load(file: &Path) -> Matches {
    std::fs::File::open(file)
        .ok()
        .and_then(|f| serde_json::from_reader(f.take(8 << 20)).ok())
        .unwrap_or_default()
}
pub fn save(file: &Path, data: &Matches) -> std::io::Result<()> {
    let dir = file.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(tmp.as_file_mut(), data)?;
    if tmp.as_file().metadata()?.len() > 8 << 20 {
        return Err(std::io::Error::other("match store full"));
    }
    tmp.persist(file)?;
    Ok(())
}

// Amortize directory scans across inserts. Between cleanups, up to
// 15 additional images (each capped at 4 MiB) can be present.
fn maintain_art_cache(dir: &Path) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static INSERTIONS: AtomicUsize = AtomicUsize::new(0);
    if INSERTIONS.fetch_add(1, Ordering::Relaxed) % 16 == 0 {
        prune_art_cache(dir, 512, 256 << 20);
    }
}

fn prune_art_cache(dir: &Path, max_files: usize, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files = Vec::new();
    let mut size = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(key) = name.to_str() else { continue };
        if key.len() != 64 || !key.bytes().all(|c| c.is_ascii_hexdigit()) { continue; }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() { continue; }
        size = size.saturating_add(meta.len());
        files.push((meta.modified().ok(), entry.path(), meta.len()));
    }
    if files.len() <= max_files && size <= max_bytes { return; }
    files.sort_unstable();
    let mut count = files.len();
    for (_, path, bytes) in files {
        if count <= max_files && size <= max_bytes { break; }
        if std::fs::remove_file(path).is_ok() {
            size = size.saturating_sub(bytes);
            count -= 1;
        }
    }
}

/// Public CDN only. The disk key incorporates the URL so a changed cover
/// cannot reuse old bytes. A cache miss never replaces a local thumbnail.
pub fn artwork(url: &str, dir: &Path) -> Option<Vec<u8>> {
    use sha2::{Digest, Sha256};
    if !safe_art(url) {
        return None;
    }
    let path = dir.join(format!("{:x}", Sha256::digest(url.as_bytes())));
    let read = |r: &mut dyn Read| {
        let mut bytes = vec![];
        r.take((4 << 20) + 1).read_to_end(&mut bytes).ok()?;
        (!bytes.is_empty() && bytes.len() <= 4 << 20).then_some(bytes)
    };
    if let Ok(mut f) = std::fs::File::open(&path) {
        return read(&mut f);
    }
    let mut response = agent().get(url).call().ok()?;
    let bytes = read(&mut response.body_mut().as_reader())?;
    if std::fs::create_dir_all(dir).is_ok() {
        if let Ok(mut f) = tempfile::NamedTempFile::new_in(dir) {
            use std::io::Write;
            if f.write_all(&bytes).is_ok() && f.persist(path).is_ok() {
                maintain_art_cache(dir);
            }
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requests_from_separate_workers_reuse_the_anilist_connection() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut reader = BufReader::new(stream);
            for _ in 0..2 {
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" { break; }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = Some(n.trim().parse::<usize>().unwrap());
                    }
                }
                reader.read_exact(&mut vec![0; length.unwrap()]).unwrap();
                let body = r#"{"data":{"Page":{"media":[]}}}"#;
                write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        for query in ["first", "second"] {
            let endpoint = endpoint.clone();
            std::thread::spawn(move || assert!(search(&endpoint, query).unwrap().is_empty()))
                .join().unwrap();
        }
        server.join().unwrap();
    }

    fn show() -> Target {
        Target {
            key: "blue|2|".into(),
            title: "Blue".into(),
            show_key: "blue".into(),
            folder: "/demo".into(),
            season: Some(2),
            name: None,
            year: None,
            movie: false,
        }
    }
    fn entry(id: u64, alias: &str, format: &str) -> Entry {
        Entry::parse(&json!({"id":id,"format":format,"title":{"english":"Sky"},"synonyms":[alias],
       "seasonYear":2023,"streamingEpisodes":[{"title":"Episode 3 - Moonrise"}],
       "coverImage":{"large":"https://s4.anilist.co/file/cover.png"},"bannerImage":"https://example.org/file/x"})).unwrap()
    }
    #[test]
    fn exact_alias_has_to_be_unique_and_fit_season_and_type() {
        let row = entry(2, "Blue 2nd Season", "TV");
        let (hits, index) = rank(
            &show(),
            vec![
                entry(1, "Blue", "TV"),
                entry(3, "Blue 2nd Season", "MOVIE"),
                row.clone(),
            ],
        );
        assert_eq!(hits[index.unwrap()].id, 2);
        assert_eq!(
            rank(&show(), vec![row, entry(4, "Blue Season 2", "ONA")]).1,
            None
        );
        assert_eq!(rank(&show(), vec![entry(1, "Blue", "TV")]).1, None);
        let film = Target {
            movie: true,
            season: None,
            year: Some(2023),
            ..show()
        };
        assert_eq!(rank(&film, vec![entry(2, "Blue", "MOVIE")]).1, Some(0));
        assert_eq!(
            rank(
                &Target {
                    year: Some(2001),
                    ..film
                },
                vec![entry(2, "Blue", "MOVIE")]
            )
            .1,
            None
        );
    }
    #[test]
    fn persisted_identity_offset_and_episode_title_survive_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("matches");
        let mut data = Matches::new();
        data.insert(
            show().key,
            Match {
                entry: entry(2, "Blue", "TV"),
                offset: 2,
            },
        );
        save(&path, &data).unwrap();
        let m = load(&path).remove(&show().key).unwrap();
        assert_eq!(m.entry.titles[&(1 + m.offset)], "Moonrise");
        assert!(m.entry.cover.is_some() && m.entry.banner.is_none());
        assert!(!safe_art("https://s4.anilist.co.attacker.test/file/x"));
        assert!(!safe_art("http://s4.anilist.co/file/x"));
    }
    #[test]
    fn corrections_persist_pins_offsets_and_read_old_match_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file-anilist.json");
        let mut store = Corrections::default();
        store.matches.insert(
            show().key.clone(),
            Match { entry: entry(2, "Blue", "TV"), offset: 1 },
        );
        store.show_pins.insert("blue".into(), entry(3, "Blue", "TV"));
        store
            .folder_pins
            .insert("/lib/Blue".into(), entry(4, "Blue", "TV"));
        store.offsets.insert(format!("offset:{}|2", show().key), -1);
        save_corrections(&path, &store).unwrap();
        let loaded = load_corrections(&path);
        assert_eq!(loaded.matches[&show().key].offset, 1);
        assert_eq!(loaded.show_pins["blue"].id, 3);
        assert_eq!(loaded.folder_pins["/lib/Blue"].id, 4);
        assert_eq!(loaded.offsets[&format!("offset:{}|2", show().key)], -1);
        // Old bare {key: Match} files still load as matches.
        let old = dir.path().join("old.json");
        let mut matches = Matches::new();
        matches.insert(show().key, Match { entry: entry(5, "Blue", "TV"), offset: 2 });
        save(&old, &matches).unwrap();
        let legacy = load_corrections(&old);
        assert_eq!(legacy.matches[&show().key].entry.id, 5);
        assert!(legacy.show_pins.is_empty() && legacy.folder_pins.is_empty());
    }

    #[test]
    fn lookup_sends_parsed_title_only() {
        use std::io::{BufRead, BufReader, Write};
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
                    size = n.parse().unwrap()
                }
            }
            let mut bytes = vec![0; size];
            input.read_exact(&mut bytes).unwrap();
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            let body = r#"{"data":{"Page":{"media":[{"id":42,"format":"TV","title":{"english":"Blue"}}]}}}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            request
        });
        use starsync_core::library::{LocalFile, read_local_file};
        let file = read_local_file(&LocalFile::new("/private/[Grp] Blue - 03.mkv", 1, 0), &[]);
        let target = Target::for_file(&file).unwrap();
        assert_eq!(search(&address, &target.query()).unwrap()[0].id, 42);
        assert_eq!(worker.join().unwrap()["variables"], json!({"q":"Blue"}));
    }
}

#[cfg(test)]
#[test]
fn artwork_pruning_only_removes_hashed_files_and_bounds_count_and_bytes() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..4 {
        std::fs::write(dir.path().join(format!("{i:064x}")), [1; 8]).unwrap();
    }
    let other = dir.path().join("matches.json");
    std::fs::write(&other, "{}").unwrap();
    prune_art_cache(dir.path(), 3, 1024);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);
    prune_art_cache(dir.path(), 3, 8);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    assert_eq!(std::fs::read_to_string(other).unwrap(), "{}");
}

#[cfg(test)]
#[test]
fn cached_artwork_is_available_without_network() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let url = "https://s4.anilist.co/file/anilistcdn/media/anime/cover/large/demo.png";
    let file = dir
        .path()
        .join(format!("{:x}", Sha256::digest(url.as_bytes())));
    let png = crate::demo_art_png();
    std::fs::write(&file, &png).unwrap();
    assert_eq!(artwork(url, dir.path()).unwrap(), png);
    assert!(artwork("file:///demo", dir.path()).is_none());
}

/// Opt-in production transport check. Only a fixed public title goes
/// over the network. Neither the file library nor its cache is opened.
#[cfg(test)]
#[test]
#[ignore = "contacts AniList and its public image CDN"]
fn live_anilist_lookup_and_artwork() {
    use starsync_core::library::{LocalFile, read_local_file};
    let file = read_local_file(&LocalFile::new("/demo/Cowboy Bebop - 03.mkv", 1, 0), &[]);
    let target = Target::for_file(&file).unwrap();
    assert_eq!(target.query(), "Cowboy Bebop");
    let (entries, best) = rank(&target, search(ENDPOINT, &target.query()).unwrap());
    let entry = &entries[best.expect("unique TV match")];
    assert_eq!(entry.id, 1);
    let dir = tempfile::tempdir().unwrap();
    for url in [entry.cover.as_deref(), entry.banner.as_deref()] {
        let bytes = artwork(url.expect("artwork URL"), dir.path()).expect("CDN response");
        image::load_from_memory(&bytes).expect("decodable image");
    }
}
