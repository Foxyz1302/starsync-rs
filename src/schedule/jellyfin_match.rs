//! The app's own AniList -> Jellyfin matching (`jellyfin_match.dart`),
//! with or without AnimeFlow: series index matching (provider ids first,
//! then names, with a place for each AniList entry's run inside the
//! series) and signature-confirmed episode placement.

use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use starsync_core::library::{normalize_series, season_marker, title_similarity};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
};

use super::{
    anilist::Airing,
    data::{Entry, StatusKind},
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EpisodeWatch {
    pub played: bool,
    pub progress: f64,
}

impl EpisodeWatch {
    pub fn new(played: bool, progress: f64) -> Self {
        Self {
            played,
            progress: progress.clamp(0.0, 1.0),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct JellyfinEpisodeRef {
    pub season: i64,
    pub episode: i64,
    pub premiere: Option<DateTime<Utc>>,
    pub watch: EpisodeWatch,
}

impl JellyfinEpisodeRef {
    pub fn new(season: i64, episode: i64) -> Self {
        Self {
            season,
            episode,
            premiere: None,
            watch: EpisodeWatch::default(),
        }
    }

    pub fn with_premiere(mut self, premiere: DateTime<Utc>) -> Self {
        self.premiere = Some(premiere);
        self
    }

    pub fn with_watch(mut self, watch: EpisodeWatch) -> Self {
        self.watch = watch;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JellyfinSeriesInfo {
    pub server_id: String,
    pub id: String,
    pub name: String,
    pub original_title: Option<String>,
    pub year: Option<i64>,
    pub provider_ids: BTreeMap<String, String>,
}

impl JellyfinSeriesInfo {
    pub fn from_item(server_id: &str, item: &starsync_core::JellyfinItem) -> Self {
        Self {
            server_id: server_id.to_owned(),
            id: item.id.clone(),
            name: item.name.clone(),
            original_title: item.original_title.clone(),
            year: item.production_year,
            provider_ids: item.provider_ids.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeriesMatchKind {
    ProviderId,
    Title,
    WeakTitle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JellyfinSeriesMatch {
    pub series: JellyfinSeriesInfo,
    pub kind: SeriesMatchKind,
}

pub struct JellyfinSeriesMatcher {
    pub series: Vec<JellyfinSeriesInfo>,
    by_anilist: HashMap<i64, usize>,
    by_mal: HashMap<i64, usize>,
    exact: HashMap<String, Vec<usize>>,
    names: Vec<(usize, Vec<String>)>,
    memo: RefCell<HashMap<i64, Option<JellyfinSeriesMatch>>>,
}

impl JellyfinSeriesMatcher {
    pub fn new(series: Vec<JellyfinSeriesInfo>) -> Self {
        let mut by_anilist = HashMap::new();
        let mut by_mal = HashMap::new();
        let mut exact: HashMap<String, Vec<usize>> = HashMap::new();
        let mut names_out = Vec::new();
        for (index, s) in series.iter().enumerate() {
            for (key, value) in &s.provider_ids {
                let Ok(v) = value.trim().parse::<i64>() else {
                    continue;
                };
                match key.to_ascii_lowercase().as_str() {
                    "anilist" => {
                        by_anilist.entry(v).or_insert(index);
                    }
                    "mal" | "myanimelist" => {
                        by_mal.entry(v).or_insert(index);
                    }
                    _ => {}
                }
            }
            let mut names = Vec::new();
            for n in [Some(s.name.as_str()), s.original_title.as_deref()]
                .into_iter()
                .flatten()
            {
                let n = normalize_series(n);
                if !n.is_empty() && !names.contains(&n) {
                    names.push(n);
                }
            }
            for n in &names {
                exact.entry(n.clone()).or_default().push(index);
            }
            names_out.push((index, names));
        }
        Self {
            series,
            by_anilist,
            by_mal,
            exact,
            names: names_out,
            memo: RefCell::new(HashMap::new()),
        }
    }

    pub fn match_airing(&self, a: &Airing) -> Option<JellyfinSeriesMatch> {
        if let Some(m) = self
            .memo
            .borrow()
            .get(&a.anilist_id)
            .cloned()
        {
            return m;
        }
        let m = self.match_uncached(a);
        self.memo
            .borrow_mut()
            .insert(a.anilist_id, m.clone());
        m
    }

    fn match_uncached(&self, a: &Airing) -> Option<JellyfinSeriesMatch> {
        if let Some(&index) = self.by_anilist.get(&a.anilist_id) {
            return Some(JellyfinSeriesMatch {
                series: self.series[index].clone(),
                kind: SeriesMatchKind::ProviderId,
            });
        }
        if let Some(mal) = a.id_mal
            && let Some(&index) = self.by_mal.get(&mal)
        {
            return Some(JellyfinSeriesMatch {
                series: self.series[index].clone(),
                kind: SeriesMatchKind::ProviderId,
            });
        }
        let airing_year = a.time.with_timezone(&Utc).year() as i64;
        let fits = |s: &JellyfinSeriesInfo| s.year.is_none_or(|year| year <= airing_year);
        let mut all = Vec::new();
        for n in a.names() {
            let nn = normalize_series(&n);
            if !nn.is_empty() && !all.contains(&nn) {
                all.push(nn);
            }
        }
        for n in &all {
            if let Some(list) = self.exact.get(n) {
                for &index in list {
                    if fits(&self.series[index]) {
                        return Some(JellyfinSeriesMatch {
                            series: self.series[index].clone(),
                            kind: SeriesMatchKind::Title,
                        });
                    }
                }
            }
        }
        let mut main = Vec::new();
        for n in [&a.title, &a.title_romaji, &a.title_native] {
            let nn = normalize_series(n);
            if !nn.is_empty() && !main.contains(&nn) {
                main.push(nn);
            }
        }
        let mut best: Option<(&JellyfinSeriesInfo, SeriesMatchKind)> = None;
        let mut best_score = 0.0;
        for (index, names) in &self.names {
            let s = &self.series[*index];
            if !fits(s) {
                continue;
            }
            let mut support = 0;
            let mut seasonal = false;
            let mut score: f64 = 0.0;
            for sn in names {
                let mut hit = false;
                for n in &main {
                    let Some(rest) = n.strip_prefix(sn.as_str()).and_then(|tail| tail.strip_prefix(' ')) else {
                        continue;
                    };
                    hit = true;
                    if season_marker(&[rest.to_owned()]).is_some() || season_rest(rest) {
                        seasonal = true;
                    }
                    let sim = title_similarity(n, sn);
                    if sim > score {
                        score = sim;
                    }
                }
                if hit {
                    support += 1;
                }
            }
            if support == 0 {
                continue;
            }
            let kind = if support >= 2 || seasonal {
                SeriesMatchKind::Title
            } else {
                SeriesMatchKind::WeakTitle
            };
            let better = match &best {
                None => true,
                Some((_, previous)) => {
                    (kind == SeriesMatchKind::Title && *previous == SeriesMatchKind::WeakTitle)
                        || (kind == *previous && score > best_score)
                }
            };
            if better {
                best = Some((s, kind));
                best_score = score;
            }
        }
        best.map(|(series, kind)| JellyfinSeriesMatch { series: series.clone(), kind })
    }
}

fn season_rest(rest: &str) -> bool {
    if let Some(tail) = rest
        .strip_prefix("part ")
        .or_else(|| rest.strip_prefix("cour "))
    {
        return tail.chars().next().is_some_and(|c| c.is_ascii_digit());
    }
    if let Some(tail) = rest.strip_prefix('第') {
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let after = &tail[digits.len()..];
            if after.starts_with('期') || after.starts_with("クール") {
                return true;
            }
        }
    }
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        let after = &rest[digits.len()..];
        return after.is_empty() || after.starts_with(' ');
    }
    false
}

pub fn season_hint_of(a: &Airing) -> Option<i64> {
    let main = [a.title.clone(), a.title_romaji.clone(), a.title_native.clone()];
    if let Some(m) = season_marker(&main) {
        return Some(m as i64);
    }
    let chars: Vec<char> = a.title_native.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '第' {
            let start = i + 1;
            let mut end = start;
            while end < chars.len() && end - start < 2 && chars[end].is_ascii_digit() {
                end += 1;
            }
            if end > start && end < chars.len() && chars[end] == '期' {
                let digits: String = chars[start..end].iter().collect();
                if let Ok(n) = digits.parse::<i64>() {
                    return Some(n);
                }
            }
        }
        i += 1;
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunPlacement {
    pub season: i64,
    pub offset: i64,
    pub anchored: bool,
}

impl RunPlacement {
    pub fn new(season: i64, offset: i64, anchored: bool) -> Self {
        Self {
            season,
            offset,
            anchored,
        }
    }
}

pub fn jst_day(t: DateTime<Utc>) -> NaiveDate {
    let j = t + chrono::Duration::hours(9);
    j.date_naive()
}

fn day_key(d: NaiveDate) -> String {
    format!("{}-{}-{}", d.year(), d.month(), d.day())
}

fn air_days(airing_at: DateTime<Utc>) -> Vec<NaiveDate> {
    let j = airing_at + chrono::Duration::hours(9);
    let d = j.date_naive();
    let mut out = vec![d];
    if j.hour() < 5
        && let Some(prev) = d.pred_opt()
    {
        out.push(prev);
    }
    out
}

/// The date-only [air_date] is the broadcast day of [airing_at] (Japan
/// calendar day; a slot before 05:00 JST also matches the day before).
pub fn same_air_day(air_date: DateTime<Utc>, airing_at: DateTime<Utc>) -> bool {
    let d = jst_day(air_date);
    air_days(airing_at).contains(&d)
}

pub fn sane_premiere(d: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    d.filter(|t| t.with_timezone(&Utc).year() >= 1980)
}

pub fn place_run(
    airings: &[Airing],
    have: &[JellyfinEpisodeRef],
    now: DateTime<Utc>,
    season_hint: Option<i64>,
) -> RunPlacement {
    let eps: Vec<&JellyfinEpisodeRef> = have.iter().filter(|x| x.season > 0).collect();
    let mut votes: Vec<((i64, i64), i64)> = Vec::new();
    for a in airings {
        if a.time > now {
            continue;
        }
        let same: Vec<&&JellyfinEpisodeRef> = eps
            .iter()
            .filter(|x| {
                sane_premiere(x.premiere).is_some_and(|p| same_air_day(p, a.time))
            })
            .collect();
        if same.len() != 1 {
            continue;
        }
        let x = same[0];
        let k = (x.season, x.episode - a.episode);
        if let Some(entry) = votes.iter_mut().find(|(key, _)| *key == k) {
            entry.1 += 1;
        } else {
            votes.push((k, 1));
        }
    }
    if !votes.is_empty() {
        let mut best = votes[0];
        for &v in &votes[1..] {
            if v.1 > best.1 {
                best = v;
            }
        }
        return RunPlacement::new(best.0.0, best.0.1, true);
    }
    let seasons: Vec<i64> = eps.iter().map(|x| x.season).collect();
    let season = season_hint.unwrap_or_else(|| seasons.iter().copied().max().unwrap_or(1));
    RunPlacement::new(season, 0, false)
}

#[derive(Clone, Debug, PartialEq)]
pub struct DirectMatch {
    pub series_match: JellyfinSeriesMatch,
    pub placement: Option<RunPlacement>,
}

impl DirectMatch {
    pub fn series(&self) -> &JellyfinSeriesInfo {
        &self.series_match.series
    }
}

fn direct_groups(
    airings: &[Airing],
    matcher: &JellyfinSeriesMatcher,
) -> (HashMap<i64, Vec<Airing>>, HashMap<i64, JellyfinSeriesMatch>) {
    let mut groups: Vec<(i64, Vec<Airing>)> = Vec::new();
    let mut group_index: HashMap<i64, usize> = HashMap::new();
    for a in airings {
        let idx = *group_index.entry(a.anilist_id).or_insert_with(|| {
            groups.push((a.anilist_id, Vec::new()));
            groups.len() - 1
        });
        groups[idx].1.push(a.clone());
    }
    let by_id: HashMap<i64, Vec<Airing>> = groups.iter().cloned().collect();
    let mut matches: HashMap<i64, JellyfinSeriesMatch> = HashMap::new();
    for (id, list) in &groups {
        if let Some(m) = matcher.match_airing(&list[0]) {
            matches.insert(*id, m);
        }
    }
    (by_id, matches)
}

pub fn direct_series_keys(
    airings: &[Airing],
    matcher: &JellyfinSeriesMatcher,
    now: DateTime<Utc>,
) -> Vec<(String, String)> {
    let (by_id, matches) = direct_groups(airings, matcher);
    let mut keys: Vec<(String, String)> = Vec::new();
    for (id, m) in &matches {
        let aired = by_id
            .get(id)
            .is_some_and(|list| list.iter().any(|a| a.time <= now));
        if !aired {
            continue;
        }
        let key = (m.series.server_id.clone(), m.series.id.clone());
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

pub fn match_direct(
    airings: &[Airing],
    matcher: &JellyfinSeriesMatcher,
    lookup: &mut dyn FnMut(&str, &str) -> Option<Vec<JellyfinEpisodeRef>>,
    now: DateTime<Utc>,
) -> HashMap<i64, DirectMatch> {
    let (by_id, matches) = direct_groups(airings, matcher);
    let aired = |id: i64| {
        by_id
            .get(&id)
            .is_some_and(|list| list.iter().any(|a| a.time <= now))
    };
    let mut keys: Vec<(String, String)> = Vec::new();
    for (id, m) in &matches {
        if !aired(*id) {
            continue;
        }
        let key = (m.series.server_id.clone(), m.series.id.clone());
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let mut found: HashMap<(String, String), Vec<JellyfinEpisodeRef>> = HashMap::new();
    for (server, id) in &keys {
        if let Some(eps) = lookup(server, id) {
            found.insert((server.clone(), id.clone()), eps);
        }
    }
    let mut out: HashMap<i64, DirectMatch> = HashMap::new();
    for (id, m) in &matches {
        let have = found.get(&(m.series.server_id.clone(), m.series.id.clone()));
        let list = &by_id[id];
        let placed = have.map(|have| {
            place_run(list, have, now, season_hint_of(&list[0]))
        });
        if m.kind == SeriesMatchKind::WeakTitle && !placed.as_ref().is_some_and(|p| p.anchored) {
            continue;
        }
        out.insert(
            *id,
            DirectMatch {
                series_match: m.clone(),
                placement: placed,
            },
        );
    }
    let claims = |id: i64, d: &DirectMatch| -> Vec<(String, String, i64, i64)> {
        let Some(p) = &d.placement else {
            return Vec::new();
        };
        by_id[&id]
            .iter()
            .filter(|a| a.time <= now)
            .map(|a| {
                (
                    d.series().server_id.clone(),
                    d.series().id.clone(),
                    p.season,
                    a.episode + p.offset,
                )
            })
            .collect()
    };
    let mut claimed: HashSet<(String, String, i64, i64)> = HashSet::new();
    for (id, d) in &out {
        if d.series_match.kind != SeriesMatchKind::WeakTitle {
            claimed.extend(claims(*id, d));
        }
    }
    out.retain(|id, d| {
        d.series_match.kind != SeriesMatchKind::WeakTitle
            || !claims(*id, d).iter().any(|c| claimed.contains(c))
    });
    out
}

pub fn needs_jellyfin_lookup(e: &Entry) -> bool {
    e.jellyfin_series_id.is_some()
        && matches!(e.kind, StatusKind::InLibrary | StatusKind::Available)
}

pub fn jellyfin_episodes_key(server_id: Option<&str>, series_id: &str) -> String {
    match server_id {
        None => series_id.to_owned(),
        Some(s) => format!("{s}|{series_id}"),
    }
}

fn jst_day_utc(t: DateTime<Utc>) -> DateTime<Utc> {
    let j = t + chrono::Duration::hours(9);
    j.date_naive()
        .and_hms_opt(0, 0, 0)
        .map(|d| d.and_utc())
        .unwrap_or(t)
}

fn near_air_day(premiere: DateTime<Utc>, airing_at: DateTime<Utc>) -> bool {
    let p = jst_day_utc(premiere);
    let a = jst_day_utc(airing_at);
    (p - a).num_hours().abs() <= 48
}

fn premiered_that_day(
    have: &[JellyfinEpisodeRef],
    e: &Entry,
) -> Option<JellyfinEpisodeRef> {
    let mut found = have.iter().filter(|x| {
        x.premiere
            .is_some_and(|p| same_air_day(p, e.airing.time))
    });
    let first = found.next()?;
    if found.next().is_some() {
        return None;
    }
    Some(first.clone())
}

fn episode_of(have: &[JellyfinEpisodeRef], e: &Entry) -> Option<JellyfinEpisodeRef> {
    let (Some(season), Some(episode)) = (e.season, e.jellyfin_episode) else {
        return if e.tracked {
            premiered_that_day(have, e)
        } else {
            None
        };
    };
    let by_number = have
        .iter()
        .find(|x| x.season == season && x.episode == episode)
        .cloned();
    if let Some(x) = &by_number
        && e.number_guessed
    {
        if let Some(p) = sane_premiere(x.premiere)
            && !near_air_day(p, e.airing.time)
        {
            return None;
        }
    }
    if by_number.is_some() || !e.tracked {
        return by_number;
    }
    premiered_that_day(have, e)
}

pub fn confirm_on_jellyfin(
    entries: Vec<Entry>,
    episodes: &HashMap<String, Vec<JellyfinEpisodeRef>>,
) -> Vec<Entry> {
    entries
        .into_iter()
        .map(|e| {
            if !needs_jellyfin_lookup(&e) {
                return e;
            }
            let key = e
                .jellyfin_series_id
                .as_deref()
                .map(|id| jellyfin_episodes_key(e.jellyfin_server_id.as_deref(), id))
                .unwrap_or_default();
            let have = episodes.get(&key);
            let mut out = e.clone();
            match (have, e.kind) {
                (None, StatusKind::InLibrary) => out.kind = StatusKind::Aired,
                (None, _) => {}
                (Some(have), _) => match episode_of(have, &e) {
                    Some(x) => out.watch = Some(x.watch),
                    None if e.kind == StatusKind::InLibrary => {
                        out.kind = StatusKind::NotOnJellyfin;
                    }
                    None => {}
                },
            }
            out
        })
        .collect()
}

/// Per-account series index cache (`SeriesIndexCache`): one walk per
/// account, kept for 30 minutes, a failed walk keeps the last one and is
/// retried after 5 minutes.
pub struct SeriesIndex {
    kept: HashMap<String, (f64, Vec<JellyfinSeriesInfo>)>,
    failed_at: HashMap<String, f64>,
    pub ttl: f64,
    pub retry_after: f64,
}

impl Default for SeriesIndex {
    fn default() -> Self {
        Self {
            kept: HashMap::new(),
            failed_at: HashMap::new(),
            ttl: 1800.0,
            retry_after: 300.0,
        }
    }
}

impl SeriesIndex {
    fn due(&self, id: &str, now: f64, force: bool) -> bool {
        let failed = self.failed_at.get(id).copied();
        if !force && failed.is_some_and(|f| now - f < self.retry_after) {
            return false;
        }
        force
            || match self.kept.get(id) {
                None => true,
                Some((at, _)) => now - *at >= self.ttl,
            }
    }

    pub fn due_split(
        &self,
        servers: &[String],
        now: f64,
        force: bool,
    ) -> (Vec<String>, Vec<String>) {
        let mut wait = Vec::new();
        let mut background = Vec::new();
        for id in servers {
            if !self.due(id, now, force) {
                continue;
            }
            if force || !self.kept.contains_key(id) {
                wait.push(id.clone());
            } else {
                background.push(id.clone());
            }
        }
        (wait, background)
    }

    pub fn record(&mut self, id: &str, now: f64, result: Option<Vec<JellyfinSeriesInfo>>) {
        match result {
            Some(series) => {
                self.kept.insert(id.to_owned(), (now, series));
                self.failed_at.remove(id);
            }
            None => {
                self.failed_at.insert(id.to_owned(), now);
            }
        }
    }

    pub fn combined(&self, servers: &[String]) -> Vec<JellyfinSeriesInfo> {
        let mut out = Vec::new();
        for id in servers {
            if let Some((_, series)) = self.kept.get(id) {
                out.extend(series.iter().cloned());
            }
        }
        out
    }

    pub fn series(
        &mut self,
        servers: &[String],
        now: f64,
        force: bool,
        walk: &mut dyn FnMut(&str) -> Option<Vec<JellyfinSeriesInfo>>,
    ) -> Vec<JellyfinSeriesInfo> {
        for id in servers {
            if !self.due(id, now, force) {
                continue;
            }
            let result = walk(id);
            self.record(id, now, result);
        }
        self.combined(servers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn jst_day_utc(month: u32, day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, month, day, 0, 0, 0).unwrap()
            - chrono::Duration::hours(9)
    }

    fn jst_late(month: u32, day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, month, day, 14, 30, 0).unwrap()
    }

    fn airing(id: i64, ep: i64, at: DateTime<Utc>) -> Airing {
        Airing {
            anilist_id: id,
            title: "Show".into(),
            title_romaji: String::new(),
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

    fn named(id: i64, ep: i64, at: DateTime<Utc>, title: &str) -> Airing {
        Airing {
            title: title.into(),
            ..airing(id, ep, at)
        }
    }

    fn series(id: &str, name: &str) -> JellyfinSeriesInfo {
        JellyfinSeriesInfo {
            server_id: "srv".into(),
            id: id.into(),
            name: name.into(),
            original_title: None,
            year: None,
            provider_ids: BTreeMap::new(),
        }
    }

    fn with_ids(mut s: JellyfinSeriesInfo, ids: &[(&str, &str)]) -> JellyfinSeriesInfo {
        for (k, v) in ids {
            s.provider_ids.insert((*k).into(), (*v).into());
        }
        s
    }

    fn with_original(mut s: JellyfinSeriesInfo, original: &str) -> JellyfinSeriesInfo {
        s.original_title = Some(original.into());
        s
    }

    fn with_year(mut s: JellyfinSeriesInfo, year: i64) -> JellyfinSeriesInfo {
        s.year = Some(year);
        s
    }

    fn with_server(mut s: JellyfinSeriesInfo, server: &str) -> JellyfinSeriesInfo {
        s.server_id = server.into();
        s
    }

    #[test]
    fn provider_ids_first_anilist_then_myanimelist_any_case() {
        let m = JellyfinSeriesMatcher::new(vec![
            with_ids(series("a", "Something Else"), &[("AniList", "161645")]),
            with_ids(series("b", "Another"), &[("MyAnimeList", "54492")]),
            series("c", "The Apothecary Diaries"),
        ]);
        let a = m
            .match_airing(&named(161645, 1, Utc::now(), "The Apothecary Diaries"))
            .unwrap();
        assert_eq!((a.series.id.as_str(), a.kind), ("a", SeriesMatchKind::ProviderId));
        let mut mal = named(1, 1, Utc::now(), "The Apothecary Diaries");
        mal.id_mal = Some(54492);
        let b = m.match_airing(&mal).unwrap();
        assert_eq!((b.series.id.as_str(), b.kind), ("b", SeriesMatchKind::ProviderId));
        let m2 = JellyfinSeriesMatcher::new(vec![with_ids(series("d", "X"), &[("mal", "7")])]);
        let mut a2 = named(2, 1, Utc::now(), "X");
        a2.id_mal = Some(7);
        assert_eq!(m2.match_airing(&a2).unwrap().series.id, "d");
    }

    #[test]
    fn same_name_any_of_english_romaji_native_or_synonym() {
        let m = JellyfinSeriesMatcher::new(vec![
            series("a", "Nia Liston: The Merciless Maiden"),
            with_original(series("b", "Overgeared"), "テムパル～アイテムの力～"),
            with_original(series("c", "Totally Different"), "Sousou no Frieren"),
        ]);
        assert_eq!(
            m.match_airing(&named(1, 1, Utc::now(), "Nia Liston - The Merciless Maiden"))
                .unwrap()
                .series
                .id,
            "a"
        );
        let mut native = named(2, 1, Utc::now(), "X");
        native.title_native = "テムパル～アイテムの力～".into();
        assert_eq!(m.match_airing(&native).unwrap().series.id, "b");
        let mut syn = named(3, 1, Utc::now(), "X");
        syn.synonyms = vec!["Sousou no Frieren".into()];
        assert_eq!(m.match_airing(&syn).unwrap().series.id, "c");
        assert!(m.match_airing(&named(4, 1, Utc::now(), "Nothing here")).is_none());
    }

    #[test]
    fn series_that_started_after_the_airing_is_not_it() {
        let m = JellyfinSeriesMatcher::new(vec![
            with_year(series("later", "Rayearth"), 2027),
            with_year(series("old", "Rayearth"), 1994),
        ]);
        let a = named(1, 1, Utc.with_ymd_and_hms(2026, 11, 8, 12, 0, 0).unwrap(), "Rayearth");
        assert_eq!(m.match_airing(&a).unwrap().series.id, "old");
    }

    #[test]
    fn title_prefix_must_end_at_a_word_boundary_and_best_match_wins() {
        let m = JellyfinSeriesMatcher::new(vec![series("a", "Sky"), series("b", "Sky Blue")]);
        assert!(m.match_airing(&named(1, 1, Utc::now(), "Skylight Season 2")).is_none());
        let best = m.match_airing(&named(2, 1, Utc::now(), "Sky Blue Season 2")).unwrap();
        assert_eq!(best.series.id, "b");
    }

    #[test]
    fn season_of_the_show_by_prefix_or_two_names() {
        let m = JellyfinSeriesMatcher::new(vec![
            with_original(series("apo", "The Apothecary Diaries"), "薬屋のひとりごと"),
            with_original(series("sword", "Reincarnated as a Sword"), "転生したら剣でした"),
            series("yoza", "Mission: Yozakura Family"),
            series("jojo", "JoJo's Bizarre Adventure"),
        ]);
        let mut apo = named(1, 5, Utc::now(), "The Apothecary Diaries Season 3");
        apo.title_romaji = "Kusuriya no Hitorigoto 3rd Season".into();
        apo.title_native = "薬屋のひとりごと 第3期".into();
        let apo = m.match_airing(&apo).unwrap();
        assert_eq!((apo.series.id.as_str(), apo.kind), ("apo", SeriesMatchKind::Title));
        assert_eq!(
            m.match_airing(&named(
                2,
                5,
                Utc::now(),
                "Reincarnated as a Sword Season 2"
            ))
            .unwrap()
            .kind,
            SeriesMatchKind::Title
        );
        assert_eq!(
            m.match_airing(&named(
                3,
                4,
                Utc::now(),
                "Mission: Yozakura Family Season 2 Part 2"
            ))
            .unwrap()
            .kind,
            SeriesMatchKind::Title
        );
        let mut jojo = named(
            4,
            6,
            Utc::now(),
            "STEEL BALL RUN JoJo's Bizarre Adventure",
        );
        jojo.title_romaji = "JoJo's Bizarre Adventure: Steel Ball Run 2nd & 3rd Stage".into();
        let j = m.match_airing(&jojo).unwrap();
        assert_eq!((j.series.id.as_str(), j.kind), ("jojo", SeriesMatchKind::WeakTitle));
    }

    #[test]
    fn synonym_never_starts_prefix_and_word_inside_name_is_no_match() {
        let m = JellyfinSeriesMatcher::new(vec![series("m", "Monster")]);
        let mut syn = named(1, 1, Utc::now(), "Doctor of Monsters");
        syn.synonyms = vec!["Monster Doctor Season 2".into()];
        assert!(m.match_airing(&syn).is_none());
        assert!(m.match_airing(&named(2, 1, Utc::now(), "My Monster Season 2")).is_none());
    }

    #[test]
    fn preferred_account_wins_a_tie() {
        let m = JellyfinSeriesMatcher::new(vec![
            with_server(series("mine", "Black Clover"), "mine"),
            with_server(series("friend", "Black Clover"), "friend"),
        ]);
        assert_eq!(
            m.match_airing(&named(1, 1, Utc::now(), "Black Clover"))
                .unwrap()
                .series
                .server_id,
            "mine"
        );
    }

    #[test]
    fn from_a_jellyfin_item() {
        let item = starsync_core::JellyfinItem::from_json(
            json!({
                "Id": "x",
                "Name": "Frieren",
                "OriginalTitle": "葬送のフリーレン",
                "ProductionYear": 2023,
                "Type": "Series",
                "ProviderIds": {"Tvdb": "424536"},
            })
            .as_object()
            .unwrap(),
        );
        let s = JellyfinSeriesInfo::from_item("srv", &item);
        assert_eq!(
            (
                s.server_id.as_str(),
                s.id.as_str(),
                s.name.as_str(),
                s.original_title.as_deref(),
                s.year
            ),
            ("srv", "x", "Frieren", Some("葬送のフリーレン"), Some(2023))
        );
        assert_eq!(s.provider_ids.get("Tvdb").map(String::as_str), Some("424536"));
    }

    #[test]
    fn season_hint_of_main_names_and_native_regex() {
        assert_eq!(
            season_hint_of(&named(
                1,
                1,
                Utc::now(),
                "The Apothecary Diaries Season 3"
            )),
            Some(3)
        );
        let mut a = named(1, 1, Utc::now(), "X");
        a.title_romaji = "Sousou no Frieren 2nd Season".into();
        assert_eq!(season_hint_of(&a), Some(2));
        let mut b = named(1, 1, Utc::now(), "X");
        b.title_native = "転生したら剣でした 第2期".into();
        assert_eq!(season_hint_of(&b), Some(2));
        assert_eq!(season_hint_of(&named(1, 1, Utc::now(), "Overgeared")), None);
    }

    #[test]
    fn place_run_anchors_split_cour_from_premieres() {
        let now = Utc.with_ymd_and_hms(2026, 11, 8, 12, 0, 0).unwrap();
        let p = place_run(
            &[
                airing(1, 1, jst_late(10, 30)),
                airing(1, 2, jst_late(11, 6)),
                airing(1, 3, jst_late(11, 13)),
            ],
            &[
                JellyfinEpisodeRef::new(2, 12).with_premiere(jst_day_utc(10, 23)),
                JellyfinEpisodeRef::new(2, 13).with_premiere(jst_day_utc(10, 30)),
                JellyfinEpisodeRef::new(2, 14).with_premiere(jst_day_utc(11, 6)),
            ],
            now,
            None,
        );
        assert_eq!(p, RunPlacement::new(2, 12, true));
    }

    #[test]
    fn place_run_late_night_and_midnight_utc() {
        let now = Utc.with_ymd_and_hms(2026, 11, 8, 12, 0, 0).unwrap();
        let p = place_run(
            &[airing(1, 5, Utc.with_ymd_and_hms(2026, 11, 6, 16, 30, 0).unwrap())],
            &[JellyfinEpisodeRef::new(1, 4)
                .with_premiere(Utc.with_ymd_and_hms(2026, 11, 6, 0, 0, 0).unwrap())],
            now,
            None,
        );
        assert_eq!(p, RunPlacement::new(1, -1, true));
    }

    #[test]
    fn place_run_unknown_dates_guess() {
        let now = Utc.with_ymd_and_hms(2026, 11, 8, 12, 0, 0).unwrap();
        let have = [
            JellyfinEpisodeRef::new(1, 5)
                .with_premiere(Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap()),
            JellyfinEpisodeRef::new(2, 5),
            JellyfinEpisodeRef::new(0, 1),
        ];
        let aired = [airing(1, 5, jst_late(11, 1))];
        assert_eq!(place_run(&aired, &have, now, None), RunPlacement::new(2, 0, false));
        assert_eq!(
            place_run(&aired, &have, now, Some(3)),
            RunPlacement::new(3, 0, false)
        );
        assert_eq!(place_run(&aired, &[], now, None), RunPlacement::new(1, 0, false));
    }

    #[test]
    fn place_run_two_same_day_decide_nothing_and_upcoming_never_vote() {
        let now = Utc.with_ymd_and_hms(2026, 11, 8, 12, 0, 0).unwrap();
        let p = place_run(
            &[airing(1, 1, jst_late(11, 1)), airing(1, 2, jst_late(11, 15))],
            &[
                JellyfinEpisodeRef::new(1, 1).with_premiere(jst_day_utc(11, 1)),
                JellyfinEpisodeRef::new(1, 2).with_premiere(jst_day_utc(11, 1)),
                JellyfinEpisodeRef::new(3, 9).with_premiere(jst_day_utc(11, 15)),
            ],
            now,
            None,
        );
        assert!(!p.anchored);
    }

    #[test]
    fn match_direct_places_sure_and_anchored_weak_and_drops_others() {
        let now = Utc.with_ymd_and_hms(2026, 11, 8, 12, 0, 0).unwrap();
        let m = JellyfinSeriesMatcher::new(vec![
            series("sum", "I'm Dating a Dark Summoner"),
            series("jojo", "JoJo's Bizarre Adventure"),
            series("cat", "Chainsmoker Cat"),
            series("new", "Brand New Show"),
        ]);
        let mut asked = Vec::new();
        let mut lookup = |server: &str, id: &str| -> Option<Vec<JellyfinEpisodeRef>> {
            asked.push(format!("{server}|{id}"));
            match id {
                "sum" => Some(vec![JellyfinEpisodeRef::new(1, 5).with_premiere(jst_day_utc(11, 2))]),
                "jojo" => Some(vec![JellyfinEpisodeRef::new(6, 7).with_premiere(jst_day_utc(11, 3))]),
                "cat" => Some(vec![JellyfinEpisodeRef::new(1, 9).with_premiere(jst_day_utc(10, 1))]),
                _ => None,
            }
        };
        let airings = [
            named(10, 5, jst_late(11, 2), "I'm Dating a Dark Summoner"),
            named(11, 5, jst_late(11, 2), "I'm Dating a Dark Summoner Omake Shorts"),
            named(20, 6, jst_late(11, 3), "JoJo's Bizarre Adventure: Steel Ball Run"),
            named(30, 2, jst_late(11, 4), "Chainsmoker Cat Minis"),
            named(40, 1, now + chrono::Duration::days(2), "Brand New Show"),
            named(50, 1, jst_late(11, 4), "Unknown"),
        ];
        let out = match_direct(&airings, &m, &mut lookup, now);
        let mut keys: Vec<i64> = out.keys().copied().collect();
        keys.sort();
        assert_eq!(keys, vec![10, 20, 40]);
        assert_eq!(out[&10].placement, Some(RunPlacement::new(1, 0, true)));
        assert_eq!(out[&20].placement, Some(RunPlacement::new(6, 1, true)));
        assert_eq!(out[&40].placement, None);
        asked.sort();
        assert_eq!(asked, vec!["srv|cat", "srv|jojo", "srv|sum"]);
    }

    #[test]
    fn match_direct_failed_lookup_keeps_sure_drops_weak() {
        let now = Utc.with_ymd_and_hms(2026, 11, 8, 12, 0, 0).unwrap();
        let m = JellyfinSeriesMatcher::new(vec![
            series("sum", "I'm Dating a Dark Summoner"),
            series("jojo", "JoJo's Bizarre Adventure"),
        ]);
        let mut lookup = |_: &str, _: &str| -> Option<Vec<JellyfinEpisodeRef>> { None };
        let airings = [
            named(10, 5, jst_late(11, 2), "I'm Dating a Dark Summoner"),
            named(20, 6, jst_late(11, 3), "JoJo's Bizarre Adventure: Steel Ball Run"),
        ];
        let out = match_direct(&airings, &m, &mut lookup, now);
        assert_eq!(out.keys().copied().collect::<Vec<_>>(), vec![10]);
        assert_eq!(out[&10].placement, None);
    }

    #[test]
    fn series_index_walks_once_keeps_on_failure_and_retries() {
        let mut now = 1000.0;
        let walks = RefCell::new(Vec::<String>::new());
        let fail = std::cell::Cell::new(false);
        let mut cache = SeriesIndex::default();
        let servers = vec!["a".to_owned(), "b".to_owned()];
        let mut walk = |id: &str| -> Option<Vec<JellyfinSeriesInfo>> {
            walks.borrow_mut().push(id.to_owned());
            if fail.get() {
                return None;
            }
            Some(vec![with_server(series(&format!("{id}-1"), &format!("Show {id}")), id)])
        };
        let first = cache.series(&servers, now, false, &mut walk);
        assert_eq!(first.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), vec!["a-1", "b-1"]);
        assert_eq!(*walks.borrow(), vec!["a", "b"]);
        now += 60.0;
        cache.series(&servers, now, false, &mut walk);
        assert_eq!(walks.borrow().len(), 2);
        now += 31.0 * 60.0;
        fail.set(true);
        let kept = cache.series(&servers, now, false, &mut walk);
        assert_eq!(kept.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), vec!["a-1", "b-1"]);
        assert_eq!(walks.borrow().len(), 4);
        cache.series(&servers, now, false, &mut walk);
        assert_eq!(walks.borrow().len(), 4);
        fail.set(false);
        now += 6.0 * 60.0;
        cache.series(&servers, now, false, &mut walk);
        assert_eq!(walks.borrow().len(), 6);
        cache.series(&servers, now, true, &mut walk);
        assert_eq!(walks.borrow().len(), 8);
    }
}
