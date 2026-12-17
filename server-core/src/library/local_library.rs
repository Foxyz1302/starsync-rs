// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/library/local_library.rs
//! Port of `packages/core/lib/src/library/local_library.dart` — L1 of the
//! library (ARCHITECTURE.md "Library"): the videos found in the user's
//! folders grouped into shows, offline and deterministic. A file's own name
//! wins; the folders above it (up to the watched folder) are lower-priority
//! hints for the title, the season, the season's name and an episode range.
//! One show spread over several folders (`Bleach 001-055`,
//! `Bleach 056-111`) is one show. Numbering is kept as found (absolute or
//! per season) and holes in it are known, so "next" can say what is
//! missing. Matching to AniList (L2) is the app's.
//!
//! Pure and offline: nothing here touches the disk. The app's scanner
//! (`files/scanner.dart`, APP-21) walks folders and feeds [`LocalFile`]s to
//! [`group_local`].

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use regex::Regex;

use crate::library::release_name::{
    FolderHint, ParsedName, ReleaseKind, normalize_series, parse_folder_name, parse_release_name,
};

/// Video file extensions (`videoExtensions`).
pub const VIDEO_EXTENSIONS: [&str; 10] = [
    "mkv", "mp4", "webm", "avi", "mov", "m4v", "ts", "m2ts", "wmv", "flv",
];

/// Sidecar subtitle extensions (`subtitleExtensions`).
pub const SUBTITLE_EXTENSIONS: [&str; 5] = ["ass", "ssa", "srt", "vtt", "sup"];

/// What a file is by its extension (`FileKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileKind {
    Video,
    Subtitle,
    Other,
}

/// `kindOf`: the extension of the file's own name decides.
pub fn kind_of(path: &str) -> FileKind {
    let ext = extension(&base_name(path));
    if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        FileKind::Video
    } else if SUBTITLE_EXTENSIONS.contains(&ext.as_str()) {
        FileKind::Subtitle
    } else {
        FileKind::Other
    }
}

/// A file found in a folder (`LocalFile`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LocalFile {
    pub path: String,
    pub size: u64,
    pub modified: DateTime<Utc>,
}

impl LocalFile {
    pub fn new(path: impl Into<String>, size: u64, modified: DateTime<Utc>) -> Self {
        Self {
            path: path.into(),
            size,
            modified,
        }
    }

    pub fn name(&self) -> String {
        base_name(&self.path)
    }

    /// The folder it is in.
    pub fn folder(&self) -> String {
        parent(&self.path)
    }
}

/// A run of episode numbers that are not in the folders (`66–107`,
/// `EpisodeGap`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EpisodeGap {
    pub first: i32,
    pub last: i32,
}

impl EpisodeGap {
    pub const fn new(first: i32, last: i32) -> Self {
        Self { first, last }
    }

    pub fn length(&self) -> i32 {
        self.last - self.first + 1
    }

    /// `66–107`, or `5` for one.
    pub fn label(&self) -> String {
        if self.first == self.last {
            self.first.to_string()
        } else {
            format!("{}–{}", self.first, self.last)
        }
    }
}

impl fmt::Display for EpisodeGap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EpisodeGap({})", self.label())
    }
}

/// What a local file is in its show (`LocalKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LocalKind {
    Episode,
    Movie,
    Extra,
    Other,
}

/// One video as L1 sees it (`LocalEpisode`).
#[derive(Clone, Debug)]
pub struct LocalEpisode {
    pub file: LocalFile,
    /// The file name's own reading.
    pub parsed: ParsedName,
    pub kind: LocalKind,
    /// Its show ([`LocalShow::key`]); '' for [`LocalKind::Other`].
    pub show_key: String,
    /// Display title of what it belongs to (file name, else folder).
    pub title: String,
    /// File's season, else the folder's; null: absolute or none.
    pub season: Option<i32>,
    /// The season's own name (`Alicization`), from a parenthetical.
    pub season_name: Option<String>,
    pub episode: Option<i32>,
    /// `OP1`, `NCED2`, `OVA 2` for extras.
    pub extra: Option<String>,
    /// `Movie 2`'s number.
    pub movie_number: Option<i32>,
}

impl LocalEpisode {
    /// The fields of the Dart constructor with optional parameters unset.
    pub fn new(
        file: LocalFile,
        parsed: ParsedName,
        kind: LocalKind,
        show_key: String,
        title: String,
    ) -> Self {
        Self {
            file,
            parsed,
            kind,
            show_key,
            title,
            season: None,
            season_name: None,
            episode: None,
            extra: None,
            movie_number: None,
        }
    }

    pub fn path(&self) -> &str {
        &self.file.path
    }

    pub fn name(&self) -> String {
        self.file.name()
    }

    pub fn folder(&self) -> String {
        self.file.folder()
    }

    /// Stable across rescans: the show, season and number (or the extra,
    /// the movie, or the path for anything else). Two copies of one episode
    /// share it.
    pub fn key(&self) -> String {
        match self.kind {
            LocalKind::Episode => format!(
                "{}|s{}|e{}",
                self.show_key,
                num_or_empty(self.season),
                num_or_empty(self.episode)
            ),
            LocalKind::Extra => format!(
                "{}|s{}|x{}",
                self.show_key,
                num_or_empty(self.season),
                self.extra.as_deref().unwrap_or("").to_lowercase()
            ),
            LocalKind::Movie => {
                format!("{}|m{}", self.show_key, num_or_empty(self.movie_number))
            }
            LocalKind::Other => format!("|f|{}", self.file.path),
        }
    }

    /// `E056`, `S03E01`, `OP1`, `Movie 1`, else ''.
    pub fn label(&self) -> String {
        match self.kind {
            LocalKind::Episode => {
                let mut label = String::new();
                if let Some(season) = self.season {
                    label.push_str(&format!("S{season:0>2}"));
                }
                match self.episode {
                    Some(episode) => label.push_str(&format!("E{episode:0>2}")),
                    // Unreachable for episode-kind files; mirrors Dart's null
                    // string interpolation.
                    None => label.push_str("Enull"),
                }
                label
            }
            LocalKind::Extra => self.extra.clone().unwrap_or_default(),
            LocalKind::Movie => match self.movie_number {
                None => "Movie".to_string(),
                Some(n) => format!("Movie {n}"),
            },
            LocalKind::Other => String::new(),
        }
    }
}

impl fmt::Display for LocalEpisode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LocalEpisode({}, {})", self.key(), self.name())
    }
}

/// One season of a show as found: a numbered season, or the absolute run
/// ([`LocalSeason::number`] null).
#[derive(Clone, Debug)]
pub struct LocalSeason {
    pub number: Option<i32>,
    pub name: Option<String>,
    /// In episode order; a second copy of an episode follows the first
    /// (newest release name first).
    pub episodes: Vec<LocalEpisode>,
    /// Numbers before, between and (by a folder's range) after the episodes
    /// that are not there.
    pub gaps: Vec<EpisodeGap>,
}

impl LocalSeason {
    pub fn new(
        number: Option<i32>,
        name: Option<String>,
        episodes: Vec<LocalEpisode>,
        gaps: Vec<EpisodeGap>,
    ) -> Self {
        Self {
            number,
            name,
            episodes,
            gaps,
        }
    }

    pub fn absolute(&self) -> bool {
        self.number.is_none()
    }

    /// One file per episode number (the first copy), in order.
    pub fn distinct(&self) -> Vec<&LocalEpisode> {
        let mut seen = HashSet::new();
        self.episodes
            .iter()
            .filter(|e| e.episode.is_some_and(|n| seen.insert(n)))
            .collect()
    }

    /// "Season 3 · Alicization", "Season 1", "Episodes".
    pub fn title(&self) -> String {
        match (self.number, &self.name) {
            (None, None) => "Episodes".to_string(),
            (None, Some(name)) => name.clone(),
            (Some(number), None) => format!("Season {number}"),
            (Some(number), Some(name)) => format!("Season {number} · {name}"),
        }
    }
}

/// What to play after an episode: the next one there is, and the numbers
/// skipped to reach it (not in the folders).
#[derive(Clone, Debug)]
pub struct LocalNext {
    pub episode: LocalEpisode,
    pub skipped: Option<EpisodeGap>,
}

impl LocalNext {
    pub fn new(episode: LocalEpisode, skipped: Option<EpisodeGap>) -> Self {
        Self { episode, skipped }
    }
}

/// A show found in the folders.
#[derive(Clone, Debug)]
pub struct LocalShow {
    /// [`normalize_series`](crate::library::release_name::normalize_series)
    /// of its title: stable across rescans and folders.
    pub key: String,
    /// The most common spelling among its files.
    pub title: String,
    pub seasons: Vec<LocalSeason>,
    /// OP/ED, OVA, specials: by season, then kind, then number.
    pub extras: Vec<LocalEpisode>,
    /// Its movies (`Title - Movie 2`).
    pub movies: Vec<LocalEpisode>,
    /// The folders its files are in, sorted.
    pub folders: Vec<String>,
    /// The most common release group.
    pub group: Option<String>,
}

impl LocalShow {
    /// The Dart constructor with the optional parameters unset.
    pub fn new(key: String, title: String, seasons: Vec<LocalSeason>) -> Self {
        Self {
            key,
            title,
            seasons,
            extras: Vec::new(),
            movies: Vec::new(),
            folders: Vec::new(),
            group: None,
        }
    }

    pub fn episodes(&self) -> Vec<&LocalEpisode> {
        let mut out = Vec::new();
        for season in &self.seasons {
            out.extend(season.episodes.iter());
        }
        out
    }

    /// Every file of the show: episodes, extras, movies.
    pub fn files(&self) -> impl Iterator<Item = &LocalEpisode> + '_ {
        let mut out: Vec<&LocalEpisode> = self.episodes();
        out.extend(self.extras.iter());
        out.extend(self.movies.iter());
        out.into_iter()
    }

    pub fn episode_count(&self) -> usize {
        self.seasons
            .iter()
            .map(|s| {
                let mut seen = HashSet::new();
                s.episodes
                    .iter()
                    .filter(|e| e.episode.is_some_and(|n| seen.insert(n)))
                    .count()
            })
            .sum()
    }

    pub fn season(&self, number: Option<i32>) -> Option<&LocalSeason> {
        self.seasons.iter().find(|s| s.number == number)
    }

    /// The episode after `last_key` (a [`LocalEpisode::key`]; null: nothing
    /// watched yet, so the first one), with the numbers skipped on the way;
    /// null when there is nothing after it. The next season follows the last
    /// episode of one.
    pub fn next_after(&self, last_key: Option<&str>) -> Option<LocalNext> {
        // (season index, episode) in season order, one file per episode
        // number; the season index stands in for Dart's `identical(s0, s1)`.
        let mut all: Vec<(usize, &LocalEpisode)> = Vec::new();
        for (index, season) in self.seasons.iter().enumerate() {
            for e in season.distinct() {
                all.push((index, e));
            }
        }
        if all.is_empty() {
            return None;
        }
        let Some(last_key) = last_key else {
            let &(index, e) = all.first()?;
            let number = episode_number(e);
            let lead = self.seasons[index]
                .gaps
                .iter()
                .find(|gap| gap.last < number)
                .copied();
            return Some(LocalNext::new(e.clone(), lead));
        };
        let at = all.iter().position(|(_, e)| e.key() == last_key);
        let Some(at) = at else {
            // Gone from the folders: the first one after its number.
            let captures = EPISODE_KEY.captures(last_key)?;
            let season_text = captures.get(1)?.as_str();
            let season = if season_text.is_empty() {
                None
            } else {
                match season_text.parse::<i32>() {
                    Ok(n) => Some(n),
                    Err(_) => return None,
                }
            };
            let ep: i32 = captures.get(2)?.as_str().parse().ok()?;
            let &(_index, e) = all.iter().find(|(index, e)| {
                self.seasons[*index].number == season && episode_number(e) > ep
            })?;
            let number = episode_number(e);
            let skipped = (number > ep + 1).then(|| EpisodeGap::new(ep + 1, number - 1));
            return Some(LocalNext::new(e.clone(), skipped));
        };
        if at + 1 >= all.len() {
            return None;
        }
        let (index0, e0) = all[at];
        let (index1, e1) = all[at + 1];
        if index0 != index1 {
            let number = episode_number(e1);
            let lead = self.seasons[index1]
                .gaps
                .iter()
                .find(|gap| gap.last < number)
                .copied();
            return Some(LocalNext::new(e1.clone(), lead));
        }
        let from = episode_number(e0) + 1;
        let to = episode_number(e1) - 1;
        let skipped = (to >= from).then(|| EpisodeGap::new(from, to));
        Some(LocalNext::new(e1.clone(), skipped))
    }
}

impl fmt::Display for LocalShow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LocalShow({}, {} seasons)", self.key, self.seasons.len())
    }
}

/// The folders' videos, grouped (`LocalLibrary`).
#[derive(Clone, Debug, Default)]
pub struct LocalLibrary {
    pub shows: Vec<LocalShow>,
    /// Movies of no show found here.
    pub movies: Vec<LocalEpisode>,
    /// Videos that are not episodes, extras of a show or movies.
    pub other: Vec<LocalEpisode>,
    /// Files left out: not videos (`.lnk`, `.nfo`, pictures).
    pub ignored: usize,
}

impl LocalLibrary {
    pub fn new(
        shows: Vec<LocalShow>,
        movies: Vec<LocalEpisode>,
        other: Vec<LocalEpisode>,
        ignored: usize,
    ) -> Self {
        Self {
            shows,
            movies,
            other,
            ignored,
        }
    }

    /// Dart's `LocalLibrary.empty`.
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn show(&self, key: &str) -> Option<&LocalShow> {
        self.shows.iter().find(|s| s.key == key)
    }

    /// Every video of the library.
    pub fn files(&self) -> impl Iterator<Item = &LocalEpisode> + '_ {
        let mut out: Vec<&LocalEpisode> = Vec::new();
        for show in &self.shows {
            out.extend(show.files());
        }
        out.extend(self.movies.iter());
        out.extend(self.other.iter());
        out.into_iter()
    }

    pub fn by_path(&self, path: &str) -> Option<&LocalEpisode> {
        self.files().find(|e| e.path() == path)
    }
}

/// The show and season a file names, with its folders as hints
/// (`readLocalFile`).
pub fn read_local_file<S: AsRef<str>>(file: &LocalFile, roots: &[S]) -> LocalEpisode {
    let p = parse_release_name(&file.name());
    let hints: Vec<FolderHint> = folders_below(&file.path, roots)
        .iter()
        .map(|d| parse_folder_name(d))
        .collect();
    let titled = hints
        .iter()
        .find(|h| !h.title.is_empty() && h.title.chars().any(char::is_alphabetic));
    let season_hint = hints.iter().find(|h| h.season.is_some());
    let nearest = hints.first();
    let mut kind = match p.kind() {
        ReleaseKind::Episode => LocalKind::Episode,
        ReleaseKind::Extra => LocalKind::Extra,
        ReleaseKind::Movie => LocalKind::Movie,
        ReleaseKind::Other => LocalKind::Other,
    };
    let mut extra = p.extra.clone();
    let mut own_title = p.series.trim().to_string();
    // A file in an `Extras` / `NCOP` folder is an extra of the show above;
    // a name that says nothing else (`Creditless Opening`) is its label.
    if let Some(nearest) = nearest {
        if nearest.extras && kind != LocalKind::Movie {
            match kind {
                LocalKind::Episode => {
                    extra = Some(match p.episode {
                        Some(n) => format!("Extra {n}"),
                        // Unreachable in practice: an episode-kind parse
                        // always has a number.
                        None => "Extra".to_string(),
                    });
                }
                LocalKind::Other => {
                    extra = Some(std::mem::take(&mut own_title));
                }
                _ => {}
            }
            kind = LocalKind::Extra;
        }
    }
    let uses_folder = kind != LocalKind::Other && own_title.is_empty();
    let title = if uses_folder {
        match titled {
            Some(h) => h.title.clone(),
            None => own_title.clone(),
        }
    } else {
        own_title.clone()
    };
    let season = p.season.or(if kind == LocalKind::Movie {
        None
    } else {
        season_hint.and_then(|h| h.season)
    });
    let season_name = p.subtitle.clone().or_else(|| match (season, season_hint) {
        (Some(s), Some(h)) if h.season == Some(s) => h.subtitle.clone(),
        _ => None,
    });
    LocalEpisode {
        show_key: if kind == LocalKind::Other {
            String::new()
        } else {
            normalize_series(&title)
        },
        title: if title.is_empty() { file.name() } else { title },
        season,
        season_name,
        episode: if kind == LocalKind::Episode {
            p.episode
        } else {
            None
        },
        extra: if kind == LocalKind::Extra {
            Some(extra.unwrap_or_else(|| "Extra".to_string()))
        } else {
            None
        },
        movie_number: if kind == LocalKind::Movie {
            p.movie_number
        } else {
            None
        },
        file: file.clone(),
        parsed: p,
        kind,
    }
}

/// Groups `files` (any kind; only videos are kept) into shows. `roots`: the
/// watched folders the files were found under; folders below them give
/// hints, the root itself last (`groupLocal`).
pub fn group_local<S: AsRef<str>>(files: &[LocalFile], roots: &[S]) -> LocalLibrary {
    let mut ignored = 0usize;
    let mut read: Vec<LocalEpisode> = Vec::new();
    for f in files {
        if kind_of(&f.path) != FileKind::Video {
            ignored += 1;
            continue;
        }
        read.push(read_local_file(f, roots));
    }

    // Ranges in folder names (`Bleach 112-150`) say where a run should end.
    let mut ranges: HashMap<(String, Option<i32>), i32> = HashMap::new();
    for e in &read {
        if e.kind != LocalKind::Episode {
            continue;
        }
        let h = parse_folder_name(&base_name(&e.folder()));
        let Some(last) = h.last_episode else {
            continue;
        };
        if h.key() != e.show_key && !h.key().is_empty() {
            continue;
        }
        let slot = ranges.entry((e.show_key.clone(), e.season)).or_insert(0);
        if last > *slot {
            *slot = last;
        }
    }

    let mut by_key: HashMap<String, Vec<LocalEpisode>> = HashMap::new();
    let mut extras: HashMap<String, Vec<LocalEpisode>> = HashMap::new();
    let mut movies: HashMap<String, Vec<LocalEpisode>> = HashMap::new();
    let mut other: Vec<LocalEpisode> = Vec::new();
    for e in read {
        if e.kind != LocalKind::Other && e.show_key.is_empty() {
            other.push(e);
            continue;
        }
        match e.kind {
            LocalKind::Episode => by_key.entry(e.show_key.clone()).or_default().push(e),
            LocalKind::Extra => extras.entry(e.show_key.clone()).or_default().push(e),
            LocalKind::Movie => movies.entry(e.show_key.clone()).or_default().push(e),
            LocalKind::Other => other.push(e),
        }
    }

    let mut shows: Vec<LocalShow> = Vec::new();
    for (key, eps) in by_key {
        let title = most_common(eps.iter().map(|e| e.title.as_str()))
            .expect("a show's episode list is never empty");
        let mut group_values: Vec<String> =
            eps.iter().filter_map(|e| e.parsed.group.clone()).collect();
        let mut folders: Vec<String> = eps.iter().map(|e| e.folder()).collect();
        let mut by_season: HashMap<Option<i32>, Vec<LocalEpisode>> = HashMap::new();
        for e in eps {
            by_season.entry(e.season).or_default().push(e);
        }
        let mut numbers: Vec<Option<i32>> = by_season.keys().copied().collect();
        numbers.sort_by(|a, b| null_first(*a, *b));
        let mut seasons = Vec::with_capacity(numbers.len());
        for n in numbers {
            let list = by_season.remove(&n).unwrap_or_default();
            let range_end = ranges.get(&(key.clone(), n)).copied();
            seasons.push(build_season(n, list, range_end));
        }
        let mut x = extras.remove(&key).unwrap_or_default();
        x.sort_by(by_extra);
        let mut m = movies.remove(&key).unwrap_or_default();
        m.sort_by(by_movie);
        folders.extend(x.iter().map(|e| e.folder()));
        folders.extend(m.iter().map(|e| e.folder()));
        folders.sort();
        folders.dedup();
        group_values.extend(x.iter().filter_map(|e| e.parsed.group.clone()));
        group_values.extend(m.iter().filter_map(|e| e.parsed.group.clone()));
        let group = most_common(group_values.iter().map(|s| s.as_str()));
        shows.push(LocalShow {
            key,
            title,
            seasons,
            extras: x,
            movies: m,
            folders,
            group,
        });
    }
    shows.sort_by(|a, b| {
        let t = a.title.to_lowercase().cmp(&b.title.to_lowercase());
        if t == Ordering::Equal {
            a.key.cmp(&b.key)
        } else {
            t
        }
    });
    // Extras of no show here are just videos; movies of none stand alone.
    for (_key, list) in extras {
        other.extend(list);
    }
    let mut standalone: Vec<LocalEpisode> = movies.into_values().flatten().collect();
    standalone.sort_by(|a, b| {
        let t = a.title.to_lowercase().cmp(&b.title.to_lowercase());
        if t == Ordering::Equal {
            by_movie(a, b)
        } else {
            t
        }
    });
    other.sort_by(by_name);
    LocalLibrary {
        shows,
        movies: standalone,
        other,
        ignored,
    }
}

/// `_season`: sorts the episodes, finds the gaps, picks the season name.
fn build_season(
    number: Option<i32>,
    mut eps: Vec<LocalEpisode>,
    range_end: Option<i32>,
) -> LocalSeason {
    eps.sort_by(by_episode);
    let mut present: Vec<i32> = eps.iter().filter_map(|e| e.episode).collect();
    present.sort_unstable();
    present.dedup();
    let mut gaps: Vec<EpisodeGap> = Vec::new();
    let mut expect = 1;
    for n in present {
        if n > expect {
            gaps.push(EpisodeGap::new(expect, n - 1));
        }
        expect = n + 1;
    }
    if let Some(range_end) = range_end {
        if range_end >= expect {
            gaps.push(EpisodeGap::new(expect, range_end));
        }
    }
    let name = most_common(eps.iter().filter_map(|e| e.season_name.as_deref()));
    LocalSeason::new(number, name, eps, gaps)
}

/// `_nullFirst`: no season (an absolute run) sorts first.
fn null_first(a: Option<i32>, b: Option<i32>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(x), Some(y)) => x.cmp(&y),
    }
}

/// `_byName`.
fn by_name(a: &LocalEpisode, b: &LocalEpisode) -> Ordering {
    let t = a.name().to_lowercase().cmp(&b.name().to_lowercase());
    if t == Ordering::Equal {
        a.path().cmp(b.path())
    } else {
        t
    }
}

/// `_byEpisode`. Same episode twice (v2, another group): newest release name
/// first.
fn by_episode(a: &LocalEpisode, b: &LocalEpisode) -> Ordering {
    let e = episode_number(a).cmp(&episode_number(b));
    if e != Ordering::Equal {
        return e;
    }
    let n = b.name().cmp(&a.name());
    if n != Ordering::Equal {
        return n;
    }
    a.path().cmp(b.path())
}

/// `_byExtra`: by season, then kind (OP before ED, creditless with them),
/// then the word, then the number, then the name.
fn by_extra(a: &LocalEpisode, b: &LocalEpisode) -> Ordering {
    let s = null_first(a.season, b.season);
    if s != Ordering::Equal {
        return s;
    }
    let (wa, wb) = (extra_word(a), extra_word(b));
    let w = extra_order(&wa).cmp(&extra_order(&wb));
    if w != Ordering::Equal {
        return w;
    }
    let ww = wa.cmp(&wb);
    if ww != Ordering::Equal {
        return ww;
    }
    let n = extra_number(a).cmp(&extra_number(b));
    if n != Ordering::Equal {
        return n;
    }
    by_name(a, b)
}

fn extra_word(e: &LocalEpisode) -> String {
    let extra = e.extra.as_deref().unwrap_or("");
    let stripped = &extra[..extra.len() - trailing_digits_len(extra)];
    stripped.trim().to_lowercase()
}

fn extra_number(e: &LocalEpisode) -> i32 {
    let extra = e.extra.as_deref().unwrap_or("");
    let digits = &extra[extra.len() - trailing_digits_len(extra)..];
    digits.parse().unwrap_or(0)
}

fn trailing_digits_len(s: &str) -> usize {
    s.bytes().rev().take_while(|b| b.is_ascii_digit()).count()
}

/// `_extraOrder`: OP before ED (creditless with them), then the rest by
/// name.
fn extra_order(word: &str) -> i32 {
    match word {
        "op" | "ncop" => 0,
        "ed" | "nced" => 1,
        _ => 2,
    }
}

/// `_byMovie`.
fn by_movie(a: &LocalEpisode, b: &LocalEpisode) -> Ordering {
    let n = a
        .movie_number
        .unwrap_or(0)
        .cmp(&b.movie_number.unwrap_or(0));
    if n != Ordering::Equal {
        return n;
    }
    by_name(a, b)
}

/// The most frequent of `values`; ties go to the first in sort order
/// (`_mostCommon`).
fn most_common<'a, I>(values: I) -> Option<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut counts: BTreeMap<&'a str, usize> = BTreeMap::new();
    for v in values {
        *counts.entry(v).or_default() += 1;
    }
    let mut best: Option<&'a str> = None;
    for (k, count) in &counts {
        match best {
            None => best = Some(k),
            Some(b) if *count > counts[b] => best = Some(k),
            _ => {}
        }
    }
    best.map(str::to_string)
}

/// Folder names between the watched folder `roots` holding `path` and the
/// file, nearest first, then the watched folder's own name; just the parent
/// when no root holds it (`_foldersBelow`).
fn folders_below<S: AsRef<str>>(path: &str, roots: &[S]) -> Vec<String> {
    let parts = split_path(path);
    if parts.len() < 2 {
        return Vec::new();
    }
    let dirs = &parts[..parts.len() - 1];
    let mut best: Option<(usize, Option<String>)> = None;
    for r in roots {
        let rp = split_path(r.as_ref());
        if rp.len() > dirs.len() {
            continue;
        }
        if !rp.iter().zip(dirs.iter()).all(|(a, b)| a == b) {
            continue;
        }
        if best.as_ref().is_none_or(|(len, _)| rp.len() > *len) {
            best = Some((rp.len(), rp.last().cloned()));
        }
    }
    let Some((len, last)) = best else {
        return vec![dirs.last().expect("at least one directory").clone()];
    };
    let mut below: Vec<String> = dirs[len..].iter().rev().cloned().collect();
    if let Some(last) = last {
        below.push(last);
    }
    below
}

/// `_split`: path segments over `/` and `\`, empty ones dropped.
fn split_path(path: &str) -> Vec<String> {
    path.split(['/', '\\'])
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// `_baseName`.
fn base_name(path: &str) -> String {
    match split_path(path).last() {
        Some(p) => p.clone(),
        None => path.to_string(),
    }
}

/// `_parent`.
fn parent(path: &str) -> String {
    match path.rfind(['/', '\\']) {
        Some(0) => path[..1].to_string(),
        Some(i) => path[..i].to_string(),
        None => String::new(),
    }
}

/// `_extension`, lowercase, '' when there is none.
fn extension(name: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[dot + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// `episode!`: episodes grouped into seasons always carry their number (the
/// Dart code asserts it with `!`).
fn episode_number(e: &LocalEpisode) -> i32 {
    e.episode.expect("season episodes always carry a number")
}

fn num_or_empty(v: Option<i32>) -> String {
    v.map(|n| n.to_string()).unwrap_or_default()
}

/// `\|s(\d*)\|e(\d+)$` (`_episodeKey`): an episode key back into its season
/// and number.
static EPISODE_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\|s(\d*)\|e(\d+)$").unwrap());

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/lib/Binux";
    const BLEACH1: &str = "/lib/Binux/[Judas] Bleach 001-055 [BD 1080p][HEVC x265 10bit]";
    const BLEACH2: &str = "/lib/Binux/[Judas] Bleach 056-111 [BD 1080p][HEVC x265 10bit]";
    const BLEACH3: &str =
        "/lib/Binux/[Judas] Bleach 112-139 [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs]";
    const SAO: &str = "/lib/Binux/[Judas] Sword Art Online (Season 3 - Alicization) [BD 1080p][HEVC x265 10bit][Eng-Subs]";

    fn three(n: i32) -> String {
        format!("{n:0>3}")
    }

    fn two(n: i32) -> String {
        format!("{n:0>2}")
    }

    /// The Binux names (and order as `find` lists them: not sorted).
    fn binux() -> Vec<String> {
        let mut paths = vec![
            "/lib/Binux/[Erai-raws] Kimetsu no Yaiba - Mugenjou Hen - Movie 01 [1080p CR WEBRip HEVC AAC][MultiSub][8E47462C].mkv".to_string(),
        ];
        for junk in [
            "Amine", "App", "Audio", "Document", "Download", "Image", "Recent", "Video",
        ] {
            paths.push(format!("{BLEACH1}/{junk}#DfopghDGLvYAG.lnk"));
        }
        let mut b2: Vec<i32> = (56..66).collect();
        b2.extend([108, 109, 110, 111]);
        for n in b2 {
            paths.push(format!("{BLEACH2}/[Judas] Bleach - {}.mkv", three(n)));
        }
        for n in (112..=139).rev() {
            paths.push(format!("{BLEACH3}/[Judas] Bleach - {}.mkv", three(n)));
        }
        paths.push(format!("{ROOT}/[Judas] Re.Zero - S04E17.mkv"));
        for n in 1..=24 {
            paths.push(format!(
                "{SAO}/[Judas] Sword Art Online S3 - {}.mkv",
                two(n)
            ));
        }
        for x in [
            "Ending 1",
            "Ending 2",
            "Opening 1",
            "Opening 2",
            "Opening 3",
        ] {
            paths.push(format!("{SAO}/[Judas] Sword Art Online S3 - {x}.mkv"));
        }
        paths
    }

    fn group(paths: &[String]) -> LocalLibrary {
        let files: Vec<LocalFile> = paths
            .iter()
            .map(|p| LocalFile::new(p.clone(), 1 << 30, DateTime::UNIX_EPOCH))
            .collect();
        group_local(&files, &[ROOT])
    }

    fn episode_at(library: &LocalShow, n: i32) -> LocalEpisode {
        library
            .episodes()
            .into_iter()
            .find(|e| e.episode == Some(n))
            .expect("episode present")
            .clone()
    }

    #[test]
    fn kind_of_extensions() {
        assert_eq!(kind_of("a/b/video.mkv"), FileKind::Video);
        assert_eq!(kind_of("video.MP4"), FileKind::Video);
        assert_eq!(kind_of("video.TS"), FileKind::Video);
        assert_eq!(kind_of("a.b.m2ts"), FileKind::Video);
        assert_eq!(kind_of("sub.ass"), FileKind::Subtitle);
        assert_eq!(kind_of("sub.SSA"), FileKind::Subtitle);
        assert_eq!(kind_of("sub.vtt"), FileKind::Subtitle);
        assert_eq!(kind_of("notes.txt"), FileKind::Other);
        assert_eq!(kind_of("shortcut.lnk"), FileKind::Other);
        assert_eq!(kind_of("noext"), FileKind::Other);
        // A leading dot is no extension separator.
        assert_eq!(kind_of(".mkv"), FileKind::Other);
        assert_eq!(kind_of("trailing."), FileKind::Other);
    }

    #[test]
    fn path_helpers() {
        assert_eq!(base_name("/lib/Binux/a.mkv"), "a.mkv");
        assert_eq!(base_name("a.mkv"), "a.mkv");
        assert_eq!(base_name("/lib/Binux/"), "Binux");
        assert_eq!(base_name(""), "");
        assert_eq!(parent("/lib/Binux/a.mkv"), "/lib/Binux");
        assert_eq!(parent("/a.mkv"), "/");
        assert_eq!(parent("a.mkv"), "");
        assert_eq!(parent("C:\\shows\\a.mkv"), "C:\\shows");
        assert_eq!(parent("C:\\a.mkv"), "C:");
        assert_eq!(parent(""), "");
        assert_eq!(split_path("/a//b\\c.mkv"), vec!["a", "b", "c.mkv"]);
        assert_eq!(extension("a.mkv"), "mkv");
        assert_eq!(extension("A.MKV"), "mkv");
        assert_eq!(extension(".hidden"), "");
        assert_eq!(extension("noext"), "");
        assert_eq!(extension("a."), "");
    }

    #[test]
    fn folders_below_hints() {
        // Nearest folder first, then the watched folder's own name.
        assert_eq!(
            folders_below("/lib/Binux/Show/Season 2/a.mkv", &["/lib/Binux"]),
            vec!["Season 2", "Show", "Binux"]
        );
        // A file directly in the watched folder: just its name.
        assert_eq!(
            folders_below("/lib/Binux/a.mkv", &["/lib/Binux"]),
            vec!["Binux"]
        );
        // The deepest holding root wins.
        assert_eq!(
            folders_below("/a/b/c/d/e.mkv", &["/a", "/a/b/c"]),
            vec!["d", "c"]
        );
        // No root holds the file: just the parent.
        assert_eq!(folders_below("/x/y/z.mkv", &["/lib"]), vec!["y"]);
        // Not enough folders above the file: nothing.
        assert_eq!(folders_below("/z.mkv", &["/lib"]), Vec::<String>::new());
        // A root that is only a prefix of another path segment does not hold.
        assert_eq!(
            folders_below("/lib/Binux2/a.mkv", &["/lib/Binux"]),
            vec!["Binux2"]
        );
    }

    #[test]
    fn gap_label_and_length() {
        let gap = EpisodeGap::new(66, 107);
        assert_eq!(gap.length(), 42);
        assert_eq!(gap.label(), "66\u{2013}107");
        assert_eq!(gap.to_string(), "EpisodeGap(66\u{2013}107)");
        let one = EpisodeGap::new(5, 5);
        assert_eq!(one.length(), 1);
        assert_eq!(one.label(), "5");
        assert_eq!(EpisodeGap::new(1, 55), EpisodeGap::new(1, 55));
    }

    #[test]
    fn episode_keys_and_labels() {
        let file = LocalFile::new("/x/a.mkv", 1, DateTime::UNIX_EPOCH);
        let parsed = parse_release_name("a.mkv");
        let mut e = LocalEpisode::new(
            file.clone(),
            parsed,
            LocalKind::Episode,
            "bleach".to_string(),
            "Bleach".to_string(),
        );
        e.season = None;
        e.episode = Some(56);
        assert_eq!(e.key(), "bleach|s|e56");
        assert_eq!(e.label(), "E56");
        e.season = Some(3);
        e.episode = Some(1);
        assert_eq!(e.key(), "bleach|s3|e1");
        assert_eq!(e.label(), "S03E01");
        e.season = Some(3);
        e.episode = Some(17);
        assert_eq!(e.key(), "bleach|s3|e17");
        e.season = Some(12);
        e.episode = Some(345);
        assert_eq!(e.label(), "S12E345");

        let mut x = LocalEpisode::new(
            file.clone(),
            parse_release_name("a.mkv"),
            LocalKind::Extra,
            "k".to_string(),
            "K".to_string(),
        );
        x.season = Some(3);
        x.extra = Some("OP1".to_string());
        assert_eq!(x.key(), "k|s3|xop1");
        assert_eq!(x.label(), "OP1");
        x.season = None;
        assert_eq!(x.key(), "k|s|xop1");

        let mut m = LocalEpisode::new(
            file.clone(),
            parse_release_name("a.mkv"),
            LocalKind::Movie,
            "k".to_string(),
            "K".to_string(),
        );
        m.movie_number = Some(2);
        assert_eq!(m.key(), "k|m2");
        assert_eq!(m.label(), "Movie 2");
        m.movie_number = None;
        assert_eq!(m.key(), "k|m");
        assert_eq!(m.label(), "Movie");

        let o = LocalEpisode::new(
            LocalFile::new("/p/x.mkv", 1, DateTime::UNIX_EPOCH),
            parse_release_name("x.mkv"),
            LocalKind::Other,
            String::new(),
            "x.mkv".to_string(),
        );
        assert_eq!(o.key(), "|f|/p/x.mkv");
        assert_eq!(o.label(), "");
    }

    #[test]
    fn season_titles() {
        let season = |number: Option<i32>, name: Option<&str>| {
            LocalSeason::new(number, name.map(str::to_string), Vec::new(), Vec::new())
        };
        assert_eq!(season(None, None).title(), "Episodes");
        assert_eq!(season(None, Some("Run")).title(), "Run");
        assert_eq!(season(Some(2), None).title(), "Season 2");
        assert_eq!(
            season(Some(3), Some("Alicization")).title(),
            "Season 3 \u{00B7} Alicization"
        );
        assert!(season(None, None).absolute());
        assert!(!season(Some(1), None).absolute());
    }

    #[test]
    fn season_distinct_and_episode_count() {
        let mk = |name: &str, n: i32| {
            let mut e = LocalEpisode::new(
                LocalFile::new(format!("/x/{name}"), 1, DateTime::UNIX_EPOCH),
                parse_release_name(name),
                LocalKind::Episode,
                "k".to_string(),
                "K".to_string(),
            );
            e.episode = Some(n);
            e
        };
        let season = LocalSeason::new(
            None,
            None,
            vec![
                mk("a.mkv", 1),
                mk("b.mkv", 1),
                mk("c.mkv", 2),
                mk("d.mkv", 3),
            ],
            Vec::new(),
        );
        let names: Vec<String> = season.distinct().iter().map(|e| e.name()).collect();
        assert_eq!(names, vec!["a.mkv", "c.mkv", "d.mkv"]);
        let show = LocalShow::new("k".to_string(), "K".to_string(), vec![season]);
        assert_eq!(show.episode_count(), 3);
    }

    #[test]
    fn most_common_ties_go_to_first_sorted() {
        assert_eq!(most_common(["b", "a", "b", "a"]), Some("a".to_string()));
        assert_eq!(most_common(["b", "b", "a"]), Some("b".to_string()));
        assert_eq!(most_common([]), None);
        assert_eq!(most_common(["x"]), Some("x".to_string()));
    }

    #[test]
    fn extras_ordering_op_before_ed() {
        let mk = |name: &str, season: Option<i32>, extra: &str| {
            let mut e = LocalEpisode::new(
                LocalFile::new(format!("/x/{name}"), 1, DateTime::UNIX_EPOCH),
                parse_release_name(name),
                LocalKind::Extra,
                "k".to_string(),
                "K".to_string(),
            );
            e.season = season;
            e.extra = Some(extra.to_string());
            e
        };
        let mut list = [
            mk("ed2.mkv", None, "ED2"),
            mk("op1.mkv", None, "OP1"),
            mk("ova.mkv", None, "OVA"),
            mk("ed1.mkv", None, "ED1"),
            mk("ncop1.mkv", Some(1), "NCOP1"),
        ];
        list.sort_by(by_extra);
        let labels: Vec<&str> = list.iter().map(|e| e.extra.as_deref().unwrap()).collect();
        // Seasonless extras sort first (null season first), then by kind
        // (OP before ED), then the rest by name.
        assert_eq!(labels, vec!["OP1", "ED1", "ED2", "OVA", "NCOP1"]);
    }

    #[test]
    fn read_local_file_hints() {
        // A bare number takes the folder's title, and a season folder its
        // season.
        let e = read_local_file(
            &LocalFile::new(
                "/lib/Binux/Frieren/Season 2/01.mkv",
                1,
                DateTime::UNIX_EPOCH,
            ),
            &["/lib/Binux"],
        );
        assert_eq!(e.kind, LocalKind::Episode);
        assert_eq!(e.show_key, "frieren");
        assert_eq!(e.title, "Frieren");
        assert_eq!(e.season, Some(2));
        assert_eq!(e.episode, Some(1));
        assert_eq!(e.label(), "S02E01");

        // The file's own name wins over the folders.
        let e = read_local_file(
            &LocalFile::new(
                "/lib/Binux/Frieren/Frieren - 05.mkv",
                1,
                DateTime::UNIX_EPOCH,
            ),
            &["/lib/Binux"],
        );
        assert_eq!(e.season, None);
        assert_eq!(e.episode, Some(5));

        // A file in an extras folder is an extra of the show above.
        let e = read_local_file(
            &LocalFile::new(
                "/lib/Binux/Frieren/Season 2/Extras/Creditless Opening.mkv",
                1,
                DateTime::UNIX_EPOCH,
            ),
            &["/lib/Binux"],
        );
        assert_eq!(e.kind, LocalKind::Extra);
        assert_eq!(e.extra.as_deref(), Some("Creditless Opening"));
        assert_eq!(e.show_key, "frieren");
        assert_eq!(e.title, "Frieren");
        assert_eq!(e.season, Some(2));

        // An episode in an extras folder becomes `Extra <n>`.
        let e = read_local_file(
            &LocalFile::new(
                "/lib/Binux/Show/Extras/Show - 05.mkv",
                1,
                DateTime::UNIX_EPOCH,
            ),
            &["/lib/Binux"],
        );
        assert_eq!(e.kind, LocalKind::Extra);
        assert_eq!(e.extra.as_deref(), Some("Extra 5"));

        // A movie ignores a season hint.
        let e = read_local_file(
            &LocalFile::new(
                "/lib/Binux/Show (Season 3 - X)/Show - Movie 2.mkv",
                1,
                DateTime::UNIX_EPOCH,
            ),
            &["/lib/Binux"],
        );
        assert_eq!(e.kind, LocalKind::Movie);
        assert_eq!(e.season, None);
        assert_eq!(e.movie_number, Some(2));

        // Without roots the parent folder is still a hint.
        let e = read_local_file(
            &LocalFile::new("/somewhere/Nameless/01.mkv", 1, DateTime::UNIX_EPOCH),
            &[] as &[&str],
        );
        assert_eq!(e.title, "Nameless");
    }

    #[test]
    fn the_binux_folder_three_shows_a_movie_junk_left_out() {
        let lib = group(&binux());
        let titles: Vec<&str> = lib.shows.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, vec!["Bleach", "Re.Zero", "Sword Art Online"]);
        let movies: Vec<(String, String)> = lib
            .movies
            .iter()
            .map(|m| (m.title.clone(), m.label()))
            .collect();
        assert_eq!(
            movies,
            vec![(
                "Kimetsu no Yaiba - Mugenjou Hen".to_string(),
                "Movie 1".to_string()
            )]
        );
        assert!(lib.other.is_empty());
        assert_eq!(lib.ignored, 8, "the .lnk shortcuts");
    }

    #[test]
    fn bleach_one_show_across_folders_absolute_numbering_the_hole_known() {
        let lib = group(&binux());
        let bleach = lib.show("bleach").expect("bleach present");
        assert_eq!(
            bleach.folders,
            vec![BLEACH2.to_string(), BLEACH3.to_string()]
        );
        assert_eq!(bleach.group.as_deref(), Some("Judas"));
        assert_eq!(bleach.seasons.len(), 1);
        let run = &bleach.seasons[0];
        assert!(run.absolute());
        assert_eq!(run.number, None);
        let mut expected: Vec<i32> = (56..66).collect();
        expected.extend(108..140);
        let numbers: Vec<i32> = run.distinct().iter().filter_map(|e| e.episode).collect();
        assert_eq!(numbers, expected);
        assert_eq!(
            run.gaps,
            vec![EpisodeGap::new(1, 55), EpisodeGap::new(66, 107)]
        );
        assert_eq!(bleach.episode_count(), 42);
        assert_eq!(run.episodes.first().unwrap().label(), "E56");
        assert_eq!(run.episodes.first().unwrap().key(), "bleach|s|e56");

        // Next: from nothing it starts at 56 (1–55 missing); after 65 it
        // skips 66–107; after 111 it is 112, nothing skipped; 139 is the end.
        let start = bleach.next_after(None).unwrap();
        assert_eq!(start.episode.episode, Some(56));
        assert_eq!(start.skipped, Some(EpisodeGap::new(1, 55)));
        let at65 = episode_at(bleach, 65);
        let skip = bleach.next_after(Some(&at65.key())).unwrap();
        assert_eq!(skip.episode.episode, Some(108));
        assert_eq!(
            skip.skipped.as_ref().map(|g| g.label()),
            Some("66\u{2013}107".to_string())
        );
        let at111 = episode_at(bleach, 111);
        let after111 = bleach.next_after(Some(&at111.key())).unwrap();
        assert_eq!(after111.episode.episode, Some(112));
        assert_eq!(after111.skipped, None);
        assert!(bleach.next_after(Some("bleach|s|e139")).is_none());
        // An episode no longer in the folders: the next one after its number.
        assert_eq!(
            bleach
                .next_after(Some("bleach|s|e70"))
                .unwrap()
                .episode
                .episode,
            Some(108)
        );
    }

    #[test]
    fn sword_art_online_season_and_name_from_folder_op_ed_extras() {
        let lib = group(&binux());
        let s = lib.show("sword art online").expect("sao present");
        assert_eq!(s.seasons.len(), 1);
        let season = &s.seasons[0];
        assert_eq!(season.number, Some(3));
        assert_eq!(season.name.as_deref(), Some("Alicization"));
        assert_eq!(season.title(), "Season 3 \u{00B7} Alicization");
        let numbers: Vec<i32> = season.distinct().iter().filter_map(|e| e.episode).collect();
        assert_eq!(numbers, Vec::from_iter(1..=24));
        assert!(season.gaps.is_empty());
        let labels: Vec<&str> = s
            .extras
            .iter()
            .map(|e| e.extra.as_deref().unwrap())
            .collect();
        assert_eq!(labels, vec!["OP1", "OP2", "OP3", "ED1", "ED2"]);
        assert!(
            s.extras
                .iter()
                .all(|e| e.kind == LocalKind::Extra && e.season == Some(3))
        );
        assert_eq!(season.episodes.first().unwrap().label(), "S03E01");
        let first = s.next_after(None).unwrap();
        assert_eq!(first.episode.episode, Some(1));
        assert_eq!(first.skipped, None);
    }

    #[test]
    fn re_zero_a_loose_sxe_is_a_show_of_its_own() {
        let lib = group(&binux());
        let re = lib.show("re zero").expect("re zero present");
        assert_eq!(re.seasons.len(), 1);
        let s4 = &re.seasons[0];
        assert_eq!(s4.number, Some(4));
        assert_eq!(s4.distinct().len(), 1);
        assert_eq!(s4.distinct()[0].episode, Some(17));
        assert_eq!(s4.gaps, vec![EpisodeGap::new(1, 16)]);
        assert_eq!(re.folders, vec![ROOT.to_string()]);
    }

    #[test]
    fn deterministic_any_input_order_gives_the_same_library() {
        fn dump(l: &LocalLibrary) -> String {
            let mut lines: Vec<String> = l
                .shows
                .iter()
                .map(|s| {
                    format!(
                        "{}:{}",
                        s.key,
                        s.files().map(|e| e.path()).collect::<Vec<_>>().join(",")
                    )
                })
                .collect();
            lines.extend(l.movies.iter().map(|m| m.path().to_string()));
            lines.join("\n")
        }
        let a = group(&binux());
        let mut reversed = binux();
        reversed.reverse();
        let b = group(&reversed);
        let mut sorted = binux();
        sorted.sort();
        let c = group(&sorted);
        assert_eq!(dump(&b), dump(&a));
        assert_eq!(dump(&c), dump(&a));
    }

    #[test]
    fn folder_hints_titles_season_folders_extras_folders_ranges() {
        let lib = group(&[
            format!("{ROOT}/Frieren/Season 2/01.mkv"),
            format!("{ROOT}/Frieren/Season 2/02.mkv"),
            format!("{ROOT}/Frieren/Season 2/Extras/Creditless Opening.mkv"),
            format!("{ROOT}/Frieren/Frieren - 05.mkv"),
            format!("{ROOT}/Show 01-12/Show - 01.mkv"),
            format!("{ROOT}/Show 01-12/Show - 02.mkv"),
            format!("{ROOT}/clip.mp4"),
            format!("{ROOT}/Lonely/[A] Lonely - OVA.mkv"),
        ]);
        let f = lib.show("frieren").expect("frieren present");
        let numbers: Vec<Option<i32>> = f.seasons.iter().map(|s| s.number).collect();
        assert_eq!(numbers, vec![None, Some(2)]);
        let season2 = f.season(Some(2)).unwrap();
        let numbers: Vec<i32> = season2
            .distinct()
            .iter()
            .filter_map(|e| e.episode)
            .collect();
        assert_eq!(numbers, vec![1, 2]);
        assert_eq!(f.extras.len(), 1);
        assert_eq!(f.extras[0].extra.as_deref(), Some("Creditless Opening"));
        // A range in the folder name: what should follow is missing too.
        let show = lib.show("show").expect("show present");
        assert_eq!(show.seasons[0].gaps, vec![EpisodeGap::new(3, 12)]);
        // An extra of no show here, and a clip: just videos.
        let names: Vec<String> = lib.other.iter().map(|e| e.name()).collect();
        assert_eq!(names, vec!["[A] Lonely - OVA.mkv", "clip.mp4"]);
    }

    #[test]
    fn copies_of_one_episode_share_its_key_newest_name_first() {
        let lib = group(&[
            format!("{ROOT}/a/[A] Show - 01.mkv"),
            format!("{ROOT}/a/[A] Show - 01v2.mkv"),
            format!("{ROOT}/a/[A] Show - 02.mkv"),
        ]);
        assert_eq!(lib.shows.len(), 1);
        let s = &lib.shows[0];
        assert_eq!(s.seasons.len(), 1);
        let season = &s.seasons[0];
        let names: Vec<String> = season.episodes.iter().map(|e| e.name()).collect();
        assert_eq!(
            names,
            vec![
                "[A] Show - 01v2.mkv".to_string(),
                "[A] Show - 01.mkv".to_string(),
                "[A] Show - 02.mkv".to_string(),
            ]
        );
        let distinct: Vec<String> = season.distinct().iter().map(|e| e.name()).collect();
        assert_eq!(
            distinct,
            vec![
                "[A] Show - 01v2.mkv".to_string(),
                "[A] Show - 02.mkv".to_string(),
            ]
        );
        assert_eq!(season.episodes[0].key(), season.episodes[1].key());
    }

    #[test]
    fn library_lookups() {
        let lib = group(&binux());
        assert!(lib.show("missing").is_none());
        let bleach = lib.show("bleach").unwrap();
        assert_eq!(bleach.season(None).map(|s| s.number), Some(None));
        assert_eq!(bleach.season(Some(1)).map(|s| s.number), None);
        let total: usize = lib.shows.iter().map(|s| s.files().count()).sum::<usize>()
            + lib.movies.len()
            + lib.other.len();
        assert_eq!(lib.files().count(), total);
        let path = lib.movies[0].path().to_string();
        assert_eq!(lib.by_path(&path).unwrap().path(), path);
        assert!(lib.by_path("/nowhere.mkv").is_none());
        assert_eq!(LocalLibrary::empty().ignored, 0);
    }

    #[test]
    fn next_after_season_change_uses_the_leading_gap() {
        // Season 1 has 1-2 with a folder range up to 4 (gap 3-4 at the head
        // of season 2's episodes 5..).
        let mk = |path: &str, season: Option<i32>, n: i32| {
            let mut e = LocalEpisode::new(
                LocalFile::new(path.to_string(), 1, DateTime::UNIX_EPOCH),
                parse_release_name(
                    &LocalFile::new(path.to_string(), 1, DateTime::UNIX_EPOCH).name(),
                ),
                LocalKind::Episode,
                "k".to_string(),
                "K".to_string(),
            );
            e.season = season;
            e.episode = Some(n);
            e
        };
        let s1 = LocalSeason::new(
            Some(1),
            None,
            vec![mk("/x/s1e1.mkv", Some(1), 1), mk("/x/s1e2.mkv", Some(1), 2)],
            vec![],
        );
        let s2 = LocalSeason::new(
            Some(2),
            None,
            vec![mk("/x/s2e5.mkv", Some(2), 5), mk("/x/s2e6.mkv", Some(2), 6)],
            vec![EpisodeGap::new(3, 4)],
        );
        let show = LocalShow::new("k".to_string(), "K".to_string(), vec![s1, s2]);
        let next = show.next_after(Some("k|s1|e2")).unwrap();
        assert_eq!(next.episode.season, Some(2));
        assert_eq!(next.episode.episode, Some(5));
        assert_eq!(next.skipped, Some(EpisodeGap::new(3, 4)));
        let last = show.next_after(Some("k|s2|e6"));
        assert!(last.is_none());
        // Gone from the folders, in a numbered season.
        let gone = show.next_after(Some("k|s1|e1")).unwrap();
        assert_eq!(gone.episode.season, Some(1));
        assert_eq!(gone.episode.episode, Some(2));
        assert_eq!(gone.skipped, None);
        let gone = show.next_after(Some("k|s1|e2")).unwrap();
        assert_eq!(gone.episode.episode, Some(5));
        assert_eq!(gone.skipped, Some(EpisodeGap::new(3, 4)));
        assert!(show.next_after(Some("k|s9|e1")).is_none());
    }
}
