//! Kept schedule snapshots (`schedule_store.dart`): the last merged board
//! per account and AnimeFlow address, written to the cache folder as
//! `schedule-kept-<fnv1a>.json` so the tab opens on it immediately while a
//! fresh one loads.

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
use serde_json::{Map as JsonMap, Value, json};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

use super::{
    anilist::Airing,
    data::{Entry, Snapshot, StatusKind},
    jellyfin_match::EpisodeWatch,
    animeflow::Me,
};

pub const KEPT_VERSION: i64 = 1;
const KEPT_FRESH_SECONDS: i64 = 3600;
const KEPT_LIMIT: u64 = 32 << 20;

#[derive(Clone, Debug, PartialEq)]
pub struct KeptSchedule {
    pub snapshot: Snapshot,
    pub saved_at: DateTime<Local>,
}

/// Last week's Monday 00:00 local .. 4 weeks later.
pub fn default_window(now: DateTime<Local>) -> (NaiveDate, NaiveDate) {
    super::data::default_window(now)
}

/// [saved_at] is old by [now]: past an hour, or another local day.
pub fn kept_schedule_is_old(saved_at: DateTime<Local>, now: DateTime<Local>) -> bool {
    let a = saved_at.with_timezone(&Local);
    let b = now.with_timezone(&Local);
    now.signed_duration_since(saved_at) > chrono::Duration::hours(1)
        || (a.year(), a.month(), a.day()) != (b.year(), b.month(), b.day())
}

/// Which schedule is whose: AnimeFlow address + Jellyfin account.
pub fn schedule_key_for(
    anime_flow_base: &str,
    server_id: Option<&str>,
    user_id: Option<&str>,
) -> String {
    format!(
        "{}|{}|{}",
        anime_flow_base,
        server_id.unwrap_or("-"),
        user_id.unwrap_or("-")
    )
}

fn fnv1a_hex(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:x}")
}

fn kept_file(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("schedule-kept-{}.json", fnv1a_hex(key)))
}

pub fn kept_when(at: DateTime<Local>, now: DateTime<Local>) -> String {
    let a = at.with_timezone(&Local);
    let n = now.with_timezone(&Local);
    let days = (n.date_naive() - a.date_naive()).num_days();
    let clock = a.format("%H:%M").to_string();
    if days == 0 {
        return clock;
    }
    if days == 1 {
        return format!("yesterday {clock}");
    }
    const WD: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MO: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let wd = WD[a.weekday().num_days_from_monday() as usize];
    let mo = MO[a.month0() as usize];
    format!("{wd} {} {mo}, {clock}", a.day())
}

fn local_midnight_ms(day: NaiveDate) -> i64 {
    (0..24)
        .find_map(|hour| {
            Local
                .from_local_datetime(&day.and_hms_opt(hour, 0, 0)?)
                .earliest()
        })
        .unwrap_or_else(Local::now)
        .timestamp_millis()
}

fn date_of_ms(ms: i64) -> Option<NaiveDate> {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.date_naive())
}

pub fn kept_to_json(snapshot: &Snapshot, saved_at: DateTime<Local>, key: &str) -> Value {
    let mut me = None;
    if let Some(m) = &snapshot.me {
        me = Some(json!({
            "user_id": m.user_id,
            "name": m.name,
            "scopes": m.scopes,
        }));
    }
    let entries: Vec<Value> = snapshot.entries.iter().map(entry_to_json).collect();
    let mut root = JsonMap::new();
    root.insert("version".into(), json!(KEPT_VERSION));
    root.insert("key".into(), json!(key));
    root.insert("savedAt".into(), json!(saved_at.timestamp_millis()));
    root.insert("from".into(), json!(local_midnight_ms(snapshot.from)));
    root.insert("to".into(), json!(local_midnight_ms(snapshot.to)));
    root.insert(
        "aniListStaleSince".into(),
        snapshot
            .ani_list_stale_since
            .map_or(Value::Null, |t| json!(t.timestamp_millis())),
    );
    root.insert(
        "animeFlowError".into(),
        snapshot
            .anime_flow_error
            .clone()
            .map_or(Value::Null, Value::String),
    );
    if let Some(me) = me {
        root.insert("me".into(), me);
    }
    root.insert("entries".into(), Value::Array(entries));
    Value::Object(root)
}

fn entry_to_json(e: &Entry) -> Value {
    let mut map = JsonMap::new();
    map.insert("airing".into(), e.airing.to_json());
    map.insert("status".into(), json!(e.kind.as_name()));
    if let Some(p) = e.progress {
        map.insert("progress".into(), json!(p));
    }
    if let Some(r) = &e.reason {
        map.insert("reason".into(), json!(r));
    }
    if let Some(t) = e.last_searched {
        map.insert("lastSearchedAt".into(), json!(t.timestamp_millis()));
    }
    if e.tracked {
        map.insert("tracked".into(), json!(true));
    }
    if let Some(v) = e.series_id {
        map.insert("seriesId".into(), json!(v));
    }
    if let Some(v) = e.season {
        map.insert("season".into(), json!(v));
    }
    if let Some(v) = e.jellyfin_episode {
        map.insert("jellyfinEpisode".into(), json!(v));
    }
    if let Some(v) = &e.jellyfin_series_id {
        map.insert("jellyfinSeriesId".into(), json!(v));
    }
    if let Some(v) = &e.jellyfin_server_id {
        map.insert("jellyfinServerId".into(), json!(v));
    }
    if let Some(w) = e.watch {
        map.insert(
            "watch".into(),
            json!({"played": w.played, "progress": w.progress}),
        );
    }
    Value::Object(map)
}

pub fn kept_from_json(j: &Value, key: &str) -> Option<KeptSchedule> {
    if j["version"] != KEPT_VERSION || j["key"].as_str() != Some(key) {
        return None;
    }
    let saved_at_ms = j["savedAt"].as_i64()?;
    let from_ms = j["from"].as_i64()?;
    let to_ms = j["to"].as_i64()?;
    let rows = j["entries"].as_array()?;
    let saved_at = Local.timestamp_millis_opt(saved_at_ms).single()?;
    let from = date_of_ms(from_ms)?;
    let to = date_of_ms(to_ms)?;
    let entries: Vec<Entry> = rows.iter().filter_map(entry_from_json).collect();
    let me = j
        .get("me")
        .filter(|v| v.is_object())
        .and_then(Me::parse);
    let stale = j["aniListStaleSince"]
        .as_i64()
        .and_then(|ms| Local.timestamp_millis_opt(ms).single());
    let anime_flow_error = j["animeFlowError"].as_str().map(str::to_owned);
    Some(KeptSchedule {
        snapshot: Snapshot {
            from,
            to,
            entries,
            ani_list_error: None,
            ani_list_stale_since: stale,
            anime_flow_error,
            anime_flow_exception: None,
            me,
        },
        saved_at,
    })
}

fn entry_from_json(j: &Value) -> Option<Entry> {
    if !j.is_object() {
        return None;
    }
    let airing = Airing::from_row(&j["airing"])?;
    let kind = StatusKind::from_name(j["status"].as_str()?)?;
    let last_searched = j["lastSearchedAt"]
        .as_i64()
        .and_then(DateTime::<Utc>::from_timestamp_millis);
    let watch = j
        .get("watch")
        .filter(|w| w.is_object())
        .map(|w| {
            EpisodeWatch::new(
                w["played"] == true,
                w["progress"].as_f64().unwrap_or(0.0),
            )
        });
    Some(Entry {
        airing,
        kind,
        progress: j["progress"].as_f64(),
        reason: j["reason"].as_str().map(str::to_owned),
        last_searched,
        tracked: j["tracked"] == true,
        series_id: j["seriesId"].as_i64(),
        season: j["season"].as_i64(),
        jellyfin_episode: j["jellyfinEpisode"].as_i64(),
        jellyfin_series_id: j["jellyfinSeriesId"].as_str().map(str::to_owned),
        jellyfin_server_id: j["jellyfinServerId"].as_str().map(str::to_owned),
        number_guessed: false,
        watch,
    })
}

pub fn write_kept(dir: &Path, key: &str, snapshot: &Snapshot, saved_at: DateTime<Local>) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let value = kept_to_json(snapshot, saved_at, key);
    let file = kept_file(dir, key);
    if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(dir) {
        use std::io::Write;
        if serde_json::to_writer(&mut tmp, &value).is_ok() && tmp.flush().is_ok() {
            let _ = tmp.persist(&file);
        }
    }
}

pub fn read_kept(dir: &Path, key: &str) -> Option<KeptSchedule> {
    let file = kept_file(dir, key);
    let f = std::fs::File::open(file).ok()?;
    let mut text = String::new();
    f.take(KEPT_LIMIT).read_to_string(&mut text).ok()?;
    let j: Value = serde_json::from_str(&text).ok()?;
    kept_from_json(&j, key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::anilist::Airing;
    use chrono::TimeZone;
    use serde_json::json;

    fn airing() -> Airing {
        Airing {
            anilist_id: 7,
            title: "Frieren".into(),
            title_romaji: "Sousou no Frieren".into(),
            title_native: "葬送のフリーレン".into(),
            synonyms: vec!["Frieren at the Funeral".into()],
            id_mal: Some(52991),
            episode: 5,
            time: DateTime::parse_from_rfc3339("2026-11-06T15:30:00Z")
                .unwrap()
                .with_timezone(&Utc),
            cover: Some("https://img/c.jpg".into()),
            banner: Some("https://img/b.jpg".into()),
            color: Some("#1a2b3c".into()),
            popularity: 123456,
        }
    }

    #[test]
    fn kept_schedule_reads_back_as_it_was() {
        let snapshot = Snapshot {
            from: NaiveDate::from_ymd_opt(2026, 10, 26).unwrap(),
            to: NaiveDate::from_ymd_opt(2026, 11, 23).unwrap(),
            entries: vec![
                Entry {
                    airing: airing(),
                    kind: StatusKind::Available,
                    progress: None,
                    reason: None,
                    last_searched: None,
                    tracked: true,
                    series_id: Some(3),
                    season: Some(2),
                    jellyfin_episode: Some(5),
                    jellyfin_series_id: Some("jf3".into()),
                    jellyfin_server_id: Some("mine".into()),
                    number_guessed: false,
                    watch: Some(EpisodeWatch::new(false, 0.4)),
                },
                Entry {
                    airing: airing(),
                    kind: StatusKind::Missing,
                    progress: Some(0.25),
                    reason: Some("release rejected".into()),
                    last_searched: Some(
                        DateTime::parse_from_rfc3339("2026-11-07T09:00:00Z")
                            .unwrap()
                            .with_timezone(&Utc),
                    ),
                    tracked: false,
                    series_id: None,
                    season: None,
                    jellyfin_episode: None,
                    jellyfin_series_id: None,
                    jellyfin_server_id: None,
                    number_guessed: false,
                    watch: None,
                },
            ],
            ani_list_error: None,
            ani_list_stale_since: None,
            anime_flow_error: None,
            anime_flow_exception: None,
            me: Some(Me {
                user_id: "u1".into(),
                name: "Foxy".into(),
                scopes: vec!["view".into(), "request".into()],
            }),
        };
        let saved = Local.with_ymd_and_hms(2026, 11, 7, 21, 40, 0).unwrap();
        let j = kept_to_json(&snapshot, saved, "k");
        let j = serde_json::from_str::<Value>(&j.to_string()).unwrap();
        let back = kept_from_json(&j, "k").unwrap();
        assert_eq!(back.saved_at, saved);
        let s = &back.snapshot;
        assert_eq!((s.from, s.to), (snapshot.from, snapshot.to));
        assert_eq!(s.me.as_ref().unwrap().name, "Foxy");
        assert_eq!(s.me.as_ref().unwrap().scopes, vec!["view", "request"]);
        let a = &s.entries[0].airing;
        assert_eq!(
            (
                a.anilist_id,
                a.title.as_str(),
                a.title_romaji.as_str(),
                a.episode,
                a.time,
                a.cover.as_deref(),
                a.banner.as_deref(),
                a.color.as_deref(),
                a.popularity
            ),
            (
                7,
                "Frieren",
                "Sousou no Frieren",
                5,
                airing().time,
                Some("https://img/c.jpg"),
                Some("https://img/b.jpg"),
                Some("#1a2b3c"),
                123456
            )
        );
        assert_eq!((a.title_native.as_str(), a.id_mal), ("葬送のフリーレン", Some(52991)));
        assert!(a.synonyms.is_empty(), "for matching only");
        let e = &s.entries[0];
        let m = &s.entries[1];
        assert_eq!(
            (
                e.kind,
                e.tracked,
                e.series_id,
                e.season,
                e.jellyfin_episode,
                e.jellyfin_series_id.as_deref(),
                e.watch
            ),
            (
                StatusKind::Available,
                true,
                Some(3),
                Some(2),
                Some(5),
                Some("jf3"),
                Some(EpisodeWatch::new(false, 0.4))
            )
        );
        assert_eq!(
            (e.jellyfin_server_id.as_deref(), m.jellyfin_server_id.as_deref()),
            (Some("mine"), None)
        );
        assert_eq!(m.kind, StatusKind::Missing);
        assert_eq!(m.reason.as_deref(), Some("release rejected"));
        assert_eq!(m.last_searched, snapshot.entries[1].last_searched);
        assert_eq!(m.progress, Some(0.25));
        assert!(!m.tracked);
        assert_eq!(m.watch, None);
        assert!(kept_from_json(&j, "other").is_none());
        let mut wrong = j.clone();
        wrong["version"] = json!(0);
        assert!(kept_from_json(&wrong, "k").is_none());
    }

    #[test]
    fn kept_on_disk_per_key() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = Snapshot {
            from: NaiveDate::from_ymd_opt(2026, 10, 26).unwrap(),
            to: NaiveDate::from_ymd_opt(2026, 11, 23).unwrap(),
            entries: Vec::new(),
            ani_list_error: None,
            ani_list_stale_since: None,
            anime_flow_error: None,
            anime_flow_exception: None,
            me: None,
        };
        let at = Local.with_ymd_and_hms(2026, 11, 7, 21, 40, 0).unwrap();
        let key = schedule_key_for("https://a/api", Some("s"), Some("u"));
        write_kept(dir.path(), &key, &snapshot, at);
        assert_eq!(read_kept(dir.path(), &key).unwrap().saved_at, at);
        assert!(
            read_kept(
                dir.path(),
                &schedule_key_for("https://a/api", Some("s"), Some("other"))
            )
            .is_none()
        );
    }

    #[test]
    fn old_past_hour_or_another_day() {
        let now = Local.with_ymd_and_hms(2026, 11, 7, 12, 0, 0).unwrap();
        assert!(!kept_schedule_is_old(
            Local.with_ymd_and_hms(2026, 11, 7, 11, 30, 0).unwrap(),
            now
        ));
        assert!(kept_schedule_is_old(
            Local.with_ymd_and_hms(2026, 11, 7, 10, 30, 0).unwrap(),
            now
        ));
        assert!(kept_schedule_is_old(
            Local.with_ymd_and_hms(2026, 11, 6, 23, 50, 0).unwrap(),
            Local.with_ymd_and_hms(2026, 11, 7, 0, 10, 0).unwrap()
        ));
    }

    #[test]
    fn kept_when_in_words() {
        let now = Local.with_ymd_and_hms(2026, 11, 7, 12, 0, 0).unwrap();
        assert_eq!(
            kept_when(Local.with_ymd_and_hms(2026, 11, 7, 9, 5, 0).unwrap(), now),
            "09:05"
        );
        assert_eq!(
            kept_when(Local.with_ymd_and_hms(2026, 11, 6, 21, 40, 0).unwrap(), now),
            "yesterday 21:40"
        );
        assert_eq!(
            kept_when(Local.with_ymd_and_hms(2026, 11, 3, 8, 0, 0).unwrap(), now),
            "Tue 3 Nov, 08:00"
        );
    }
}
