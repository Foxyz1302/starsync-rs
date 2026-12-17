// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/library/release_name.rs
//! Port of `packages/core/lib/src/library/release_name.dart`.
//!
//! Release file and folder names -> show / season / episode / extra / movie,
//! anitomy-style but small: enough to group a downloads folder into shows.
//! Unknown shapes fall back to the cleaned name with no episode, never to a
//! wrong number. Pure and offline (L1 of the library, see ARCHITECTURE.md
//! "Library").
//!
//! Regex notes (Dart RegExp -> `regex` crate):
//! - Dart `\b`, `\d`, `\w` follow ECMAScript (ASCII word chars / digits);
//!   they are written here as `(?-u:\b)` and explicit `[0-9]` / `[A-Za-z0-9]`
//!   classes so the behavior matches the reference exactly.
//! - The `regex` crate has no lookaround; the Dart lookaheads are folded into
//!   consuming groups (or manual checks) without changing which match is
//!   found, only dropping unused end offsets.
//! - `\s` keeps the crate's Unicode whitespace, like Dart's `\s`.

use std::fmt;
use std::sync::LazyLock;

use chrono::Datelike;
use regex::{Captures, Match, Regex};

/// What a release name is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReleaseKind {
    /// A numbered episode.
    Episode,
    /// `Title (2019)`, `Title - Movie 2`, `Gekijouban Title`.
    Movie,
    /// Not an episode of the run: OP/ED (creditless or not), OVA, specials,
    /// PV, menus.
    Extra,
    /// Nothing says which: a clip, a season pack's name, a page title.
    Other,
}

/// What a release file name says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedName {
    /// Title without group, season marker, episode, year or release tags.
    pub series: String,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    /// Release group: leading `[Group]` or scene-style trailing `-GRP`.
    pub group: Option<String>,
    /// Release year, taken out of [`ParsedName::series`] (movies,
    /// `Title (2019)`).
    pub year: Option<i32>,
    /// Non-episode marker (`NCOP1`, `OP2`, `ED`, `OVA 2`, `Special`, `PV1`,
    /// `Menu`): such files carry no [`ParsedName::episode`] so they never
    /// sort among the real ones.
    pub extra: Option<String>,
    /// A movie marker was found (`Movie`, `Movie 01`, `Gekijouban`).
    pub movie: bool,
    /// `Movie 2`: its number in the show's movies.
    pub movie_number: Option<i32>,
    /// From a parenthetical next to the season (`(Season 3 - Alicization)`):
    /// the season's own name.
    pub subtitle: Option<String>,
}

impl ParsedName {
    /// A [`ParsedName`] for [series] with every other field unset, like the
    /// Dart `ParsedName(series)` constructor.
    pub fn new(series: impl Into<String>) -> Self {
        Self {
            series: series.into(),
            season: None,
            episode: None,
            group: None,
            year: None,
            extra: None,
            movie: false,
            movie_number: None,
            subtitle: None,
        }
    }

    pub fn kind(&self) -> ReleaseKind {
        if self.episode.is_some() {
            ReleaseKind::Episode
        } else if self.extra.is_some() {
            ReleaseKind::Extra
        } else if self.movie || self.year.is_some() {
            ReleaseKind::Movie
        } else {
            ReleaseKind::Other
        }
    }

    /// `S01E03`, `E25`, the [extra][ParsedName::extra] marker, `Movie 2`,
    /// `S02` for a season pack, else ''.
    pub fn label(&self) -> String {
        let s = match self.season {
            Some(season) => format!("S{:0>2}", season),
            None => String::new(),
        };
        if let Some(episode) = self.episode {
            return format!("{}E{:0>2}", s, episode);
        }
        if let Some(extra) = &self.extra {
            return extra.clone();
        }
        if self.movie {
            return match self.movie_number {
                Some(n) => format!("Movie {}", n),
                None => "Movie".to_string(),
            };
        }
        s
    }

    /// Grouping key: case, punctuation and spacing do not split a series.
    pub fn series_key(&self) -> String {
        normalize_series(&self.series)
    }
}

impl fmt::Display for ParsedName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ParsedName({}, s={}, e={}, group={}, year={}, extra={}, \
             movie={}/{}, subtitle={})",
            self.series,
            opt_disp(&self.season),
            opt_disp(&self.episode),
            opt_disp(&self.group),
            opt_disp(&self.year),
            opt_disp(&self.extra),
            self.movie,
            opt_disp(&self.movie_number),
            opt_disp(&self.subtitle),
        )
    }
}

/// Lowercase letters and digits of [s], single spaces between words.
pub fn normalize_series(s: &str) -> String {
    let lowered = s.to_lowercase();
    let no_apostrophes: String = lowered
        .chars()
        .filter(|&c| c != '\'' && c != '\u{2019}' && c != '`')
        .collect();
    NON_ALNUM
        .replace_all(&no_apostrophes, " ")
        .trim()
        .to_string()
}

// Release tags: the title ends where the first of these starts.
static JUNK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?-u:\b)(?:2160p|1440p|1080[pi]|720p|576p|480p|4K|UHD|[xh]\.?26[45]|HEVC|AVC|AV1|VP9|WEB(?:-?DL|-?Rip)?|BD(?:Rip|Remux)?|Blu-?Ray|BRRip|DVD(?:Rip)?|HDTV|HDR(?:10)?|DV|REMUX|AAC(?:[0-9]\.[0-9])?|FLAC|Opus|DTS(?:-HD)?|E?-?AC-?3|DDP?[0-9]?|TrueHD|Atmos|10-?bit|8-?bit|Hi10P?|PROPER|REPACK|Dual[ -]Audio|Multi(?:ple)?[ -]Subs?(?:titles?)?|AMZN|NF|CR|DSNP|HMAX|ATVP|Batch|Complete)(?-u:\b)",
    )
    .expect("valid regex")
});
static EXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.([A-Za-z0-9]{2,4})$").expect("valid regex"));
static LEADING_GROUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\[([^\]]+)\]").expect("valid regex"));
static SCENE_GROUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-([A-Za-z0-9]+)$").expect("valid regex"));
static BRACKET_YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[(\[]((?:19|20)[0-9]{2})[)\]]").expect("valid regex"));
static BRACKETS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[[^\]]*\]|\([^)]*\)|\{[^}]*\}|【[^】]*】").expect("valid regex")
});
static PARENTHETICAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\(([^)]*)\)").expect("valid regex"));
// Inside a parenthetical: `Season 3 - Alicization`, `S2: Subtitle`,
// `2nd Season`.
static SEASON_PHRASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\s*(?:Season\s?([0-9]{1,2})|S([0-9]{1,2})|([0-9]{1,2})(?:st|nd|rd|th)\s+Season)(?:\s*[-–:~]\s*(.+?))?\s*$",
    )
    .expect("valid regex")
});
// S01E02, S01.E02, S1 E2; a batch `S01E01-E02` / `S01E01E02` keeps the first.
// The Dart `(?!\d)` becomes a consuming `(?:[^0-9]|$)`; only the match start
// and the two groups are used.
static SXE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)S([0-9]{1,2})[ .]?E([0-9]{1,4})(?:v[0-9])?(?:[^0-9]|$)")
        .expect("valid regex")
});
static NXN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)([0-9]{1,2})x([0-9]{2,3})(?-u:\b)").expect("valid regex")
});
// Anime: `Title - 25`, `- 03v2`, `- 01-02` (batch keeps the first). The Dart
// lookahead `(?=$|[\s\-~.])` becomes a consuming group; only the match start
// and group 1 are used.
static DASH_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s[-–]\s([0-9]{1,4})(?:v[0-9])?(?:$|[\s\-~.])").expect("valid regex")
});
static EPISODE_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(?:Episode|Ep\.?|E)\s?([0-9]{1,4})(?:v[0-9])?(?-u:\b)")
        .expect("valid regex")
});
// A name that is only the number (`01.mkv`, `001v2`; not a year). The Dart
// `^(?!year$)` guard is the separate YEAR_ONLY check below.
static BARE_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]{1,4})(?:v[0-9])?$").expect("valid regex"));
static YEAR_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:19|20)[0-9]{2}(?:v[0-9])?$").expect("valid regex"));
// Extras: unambiguous words anywhere, short ones only right after the dash.
// The Dart trailing lookahead `(?=$|\s)` becomes a capturing group; group 3
// being a one-char separator only changes the match end, which [extra_label]
// compensates for.
static EXTRA_ANYWHERE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|\s)(NCOP|NCED|OVA|OAD|ONA)\s?([0-9]{1,2})?(?:v[0-9])?($|\s)")
        .expect("valid regex")
});
static EXTRA_AFTER_DASH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\s[-–]\s(?:Creditless\s|Clean\s|NC\s)?(OP|ED|SP|Specials?|Extras?|Recap|Preview|PV|CM|Menu|Opening|Ending)\s?([0-9]{1,2})?(?:v[0-9])?($|\s)",
    )
    .expect("valid regex")
});
static CREDITLESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s[-–]\s(?:Creditless|Clean|NC)\s").expect("valid regex"));
// Movies: `Title - Movie 01`, `Title - The Movie`, `Title Movie 2` at the
// end, `Gekijouban Title` in front. `Movie(?=\s\d)` in the Dart _movieAtEnd
// unfolds into the second alternative that requires the number.
static MOVIE_AFTER_DASH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s[-–]\s(?:The\s)?Movie(?:\s([0-9]{1,2}))?(?:$|\s)").expect("valid regex")
});
static MOVIE_AT_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s(?:The\sMovie(?:\s([0-9]{1,2}))?|Movie\s([0-9]{1,2}))$")
        .expect("valid regex")
});
static GEKIJOUBAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*Gekij(?:ou|ō|o)ban\s+").expect("valid regex"));
static SEASON_IN_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\s(?:S([0-9]{1,2})|Season\s?([0-9]{1,2})|([0-9]{1,2})(?:st|nd|rd|th)\s+Season)\s*$",
    )
    .expect("valid regex")
});
// A folder named only for its season: `Season 2`, `S02`, `2nd Season`.
static SEASON_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:S([0-9]{1,2})|Season\s?([0-9]{1,2})|([0-9]{1,2})(?:st|nd|rd|th)\s+Season)$",
    )
    .expect("valid regex")
});
static TRAILING_YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s((?:19|20)[0-9]{2})$").expect("valid regex"));
// A folder's episode range: `Bleach 001-055`, `Show 01~12`.
static RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s([0-9]{1,4})\s?[-~–]\s?([0-9]{1,4})$").expect("valid regex"));
static EXTRAS_FOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:Extras?|Specials?|SPs?|Bonus|NC(?:OP|ED)?s?|Creditless|OP\s?&?\s?ED|Openings?|Endings?|Menus?|PVs?|CMs?|Featurettes?)$",
    )
    .expect("valid regex")
});
// `Dr. Stone` dots: word dot word, ECMAScript `\w`.
static DOTTED_DOT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9_]\.[A-Za-z0-9_]").expect("valid regex"));
static COLLAPSE_WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid regex"));
static NON_ALNUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").expect("valid regex"));
static TRAIL_JUNK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\s\-–:,~]+$").expect("valid regex"));
static DOT_RUNS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[._]+").expect("valid regex"));

/// Dart `\.(?=[a-z0-9]*[a-z])[a-z0-9]{2,4}$` (case-insensitive): the
/// lookahead only demands a letter somewhere in the trailing extension, so
/// [EXT] plus a letter check is equivalent. Applied to the raw name, before
/// trimming, like the reference.
fn strip_ext_and_trim(file_name: &str) -> String {
    let stripped = match EXT.captures(file_name) {
        Some(caps)
            if caps
                .get(1)
                .is_some_and(|g| g.as_str().chars().any(|c| c.is_ascii_alphabetic())) =>
        {
            let whole = caps.get(0).expect("whole match");
            format!(
                "{}{}",
                &file_name[..whole.start()],
                &file_name[whole.end()..]
            )
        }
        _ => file_name.to_string(),
    };
    stripped.trim().to_string()
}

/// Season and season name from parentheticals of [s] (`(Season 3 -
/// Alicization)`), read before the brackets are thrown away.
fn parenthetical_season(s: &str) -> (Option<i32>, Option<String>) {
    for caps in PARENTHETICAL.captures_iter(s) {
        let content = caps.get(1).expect("inner group").as_str();
        let Some(p) = SEASON_PHRASE.captures(content) else {
            continue;
        };
        let season = int_of(p.get(1).or(p.get(2)).or(p.get(3)));
        let subtitle = p
            .get(4)
            .map(|g| g.as_str().trim().to_string())
            .filter(|t| !t.is_empty());
        return (Some(season), subtitle);
    }
    (None, None)
}

/// The Dart `_bareNumber`, whose negative lookahead rejects names that are
/// only a year (`2019`, `2019v1`).
fn bare_number(s: &str) -> Option<Captures<'_>> {
    if YEAR_ONLY.is_match(s) {
        return None;
    }
    BARE_NUMBER.captures(s)
}

/// Parses a file name (with or without the extension, no directories).
pub fn parse_release_name(file_name: &str) -> ParsedName {
    let mut s = strip_ext_and_trim(file_name);
    let original = s.clone();
    let mut group = LEADING_GROUP
        .captures(&s)
        .and_then(|c| c.get(1))
        .map(|g| g.as_str().trim().to_string());
    let mut year: Option<i32> = None;
    if let Some(by) = BRACKET_YEAR.captures(&s) {
        year = Some(int_of(by.get(1)));
    }
    let paren = parenthetical_season(&s);
    s = BRACKETS.replace_all(&s, " ").into_owned();

    // Dots and underscores as separators (scene style), unless the name
    // already has spaces and only the odd `Dr. Stone` dot.
    let dotted = !s.contains(' ') || DOTTED_DOT.find_iter(&s).count() > 2;
    if dotted {
        // `...H264-GRP`, but not `...WEB-DL`.
        let tags: Vec<Match<'_>> = JUNK.find_iter(&s).collect();
        if group.is_none() {
            if let Some(last_tag) = tags.last() {
                if last_tag.end() < s.len() {
                    if let Some(g) = SCENE_GROUP.captures(&s) {
                        let whole = g.get(0).expect("whole match");
                        group = Some(g.get(1).expect("group").as_str().to_string());
                        s = s[..whole.start()].to_string();
                    }
                }
            }
        }
        s = s.replace('.', " ");
    }
    s = s.replace('_', " ");
    s = COLLAPSE_WS.replace_all(&s, " ").trim().to_string();

    // Release tags end the interesting part.
    if let Some(junk) = JUNK.find(&s) {
        if junk.start() > 0 {
            s = s[..junk.start()].trim().to_string();
        }
    }

    let mut movie = false;
    let mut movie_number: Option<i32> = None;
    if let Some(gk) = GEKIJOUBAN.find(&s) {
        movie = true;
        s = s[gk.end()..].to_string();
    }

    let mut season: Option<i32> = None;
    let mut episode: Option<i32> = None;
    let mut extra: Option<String> = None;
    let mut cut = s.len();
    let extra_match = EXTRA_AFTER_DASH
        .captures(&s)
        .or_else(|| EXTRA_ANYWHERE.captures(&s));
    let sxe = SXE.captures(&s);
    let movie_match = MOVIE_AFTER_DASH
        .captures(&s)
        .or_else(|| MOVIE_AT_END.captures(&s));
    if let Some(em) = extra_match.as_ref() {
        extra = Some(extra_label(&s, em));
        cut = em.get(0).expect("whole match").start();
        if let Some(sx) = sxe.as_ref() {
            if sx.get(0).expect("whole match").start() < cut {
                season = Some(int_of(sx.get(1)));
                cut = sx.get(0).expect("whole match").start();
            }
        }
    } else if let Some(sx) = sxe.as_ref() {
        season = Some(int_of(sx.get(1)));
        episode = Some(int_of(sx.get(2)));
        cut = sx.get(0).expect("whole match").start();
    } else if let Some(mm) = movie_match.as_ref() {
        movie = true;
        movie_number = mm
            .get(1)
            .or_else(|| mm.get(2))
            .filter(|g| !g.as_str().is_empty())
            .map(|g| g.as_str().parse().expect("digits"));
        cut = mm.get(0).expect("whole match").start();
    } else if let Some(nxn) = NXN.captures(&s) {
        season = Some(int_of(nxn.get(1)));
        episode = Some(int_of(nxn.get(2)));
        cut = nxn.get(0).expect("whole match").start();
    } else {
        let m = DASH_NUMBER
            .captures(&s)
            .or_else(|| EPISODE_WORD.captures(&s))
            .or_else(|| if movie { None } else { bare_number(&s) });
        if let Some(m) = m {
            episode = Some(int_of(m.get(1)));
            cut = m.get(0).expect("whole match").start();
        }
    }

    let mut series = s[..cut].to_string();
    // Season pack or season marker kept in the title: `Title S2`,
    // `Title Season 2`, `Title 2nd Season`, `Title.S01.1080p`.
    if let Some(s_in) = SEASON_IN_TITLE.captures(&series) {
        if season.is_none() {
            season = Some(int_of(s_in.get(1).or(s_in.get(2)).or(s_in.get(3))));
        }
        series = series[..s_in.get(0).expect("whole match").start()].to_string();
    }
    if season.is_none() {
        season = paren.0;
    }
    series = trim_tail(&series);
    // A trailing year is the release year, unless it is the whole title or
    // too far ahead to be one (`Blade Runner 2049`).
    if let Some(ty) = TRAILING_YEAR.captures(&series) {
        let y = int_of(ty.get(1));
        if y <= current_year_plus_one() {
            if year.is_none() {
                year = Some(y);
            }
            series = series[..ty.get(0).expect("whole match").start()]
                .trim()
                .to_string();
        }
    }
    series = trim_tail(&series);
    // A name that is only an episode or extra (`01.mkv`, `NCOP1.mkv`) has
    // no title: the folder gives one.
    if series.is_empty() && episode.is_none() && extra.is_none() && !movie {
        series = DOT_RUNS.replace_all(&original, " ").trim().to_string();
    }
    ParsedName {
        series,
        season,
        episode,
        group,
        year,
        extra,
        movie,
        movie_number,
        subtitle: paren.1,
    }
}

fn trim_tail(s: &str) -> String {
    TRAIL_JUNK.replace(s, "").trim().to_string()
}

/// `NCOP1`, `OP2`, `ED`, `OVA 2`, `Special 1`, `PV1`: short words joined,
/// long ones spaced; Opening / Ending read as OP / ED, creditless ones as
/// NCOP / NCED.
fn extra_label(s: &str, m: &Captures<'_>) -> String {
    let word = m.get(1).map_or("", |g| g.as_str());
    let lower = word.to_lowercase();
    let mut upper = match lower.as_str() {
        "opening" => "OP".to_string(),
        "ending" => "ED".to_string(),
        w if w.chars().count() <= 3 || w.starts_with("nc") => word.to_uppercase(),
        w => title_case(w),
    };
    let whole = m.get(0).expect("whole match");
    // Dart `_creditless.matchAsPrefix(s, m.start)`: anchored at the match
    // start, i.e. the leftmost match of the slice must start at 0.
    let creditless = CREDITLESS
        .find(&s[whole.start()..])
        .is_some_and(|c| c.start() == 0);
    if creditless && (upper == "OP" || upper == "ED") {
        upper = format!("NC{upper}");
    }
    // `OVA - 02`: the number may follow the dash instead. The Dart match end
    // excludes the zero-width lookahead; drop a captured one-char separator.
    let end = match m.get(3) {
        Some(trail) if !trail.as_str().is_empty() => whole.end() - 1,
        _ => whole.end(),
    };
    let n = m.get(2).map(|g| g.as_str().to_string()).or_else(|| {
        DASH_NUMBER
            .captures(&s[end..])
            .and_then(|c| c.get(1))
            .map(|g| g.as_str().to_string())
    });
    let Some(n) = n else {
        return upper;
    };
    let n: i32 = n.parse().expect("digits");
    if upper.starts_with("NC") || upper.chars().count() <= 2 {
        format!("{upper}{n}")
    } else {
        format!("{upper} {n}")
    }
}

/// The Dart `_title`: first character upper, the rest lower.
fn title_case(w: &str) -> String {
    let mut chars = w.chars();
    match chars.next() {
        Some(first) => {
            let mut out: String = first.to_uppercase().collect();
            out.push_str(chars.as_str().to_lowercase().as_str());
            out
        }
        None => String::new(),
    }
}

/// The release year cutoff: Dart `DateTime.now().year + 1`, local time.
fn current_year_plus_one() -> i32 {
    chrono::Local::now().year() + 1
}

fn int_of(group: Option<Match<'_>>) -> i32 {
    group
        .expect("digit group")
        .as_str()
        .parse()
        .expect("digits")
}

fn opt_disp<T: fmt::Display>(value: &Option<T>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => "null".to_string(),
    }
}

/// What a folder's name says about the videos in it: lower priority than
/// the file's own name (see `groupLocal`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FolderHint {
    /// Show title; '' when the folder names none (`Season 2`, `Extras`).
    pub title: String,
    pub season: Option<i32>,

    /// The season's own name, from a parenthetical (`Alicization`).
    pub subtitle: Option<String>,

    /// An episode range in the name (`Bleach 056-111`).
    pub first_episode: Option<i32>,
    pub last_episode: Option<i32>,
    pub group: Option<String>,
    pub year: Option<i32>,

    /// A folder of extras (`Extras`, `NCOP`, `Specials`).
    pub extras: bool,
}

impl FolderHint {
    /// A hint naming [title], like the Dart `FolderHint(title: ...)`.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }

    pub fn key(&self) -> String {
        normalize_series(&self.title)
    }
}

impl fmt::Display for FolderHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "FolderHint(\"{}\", s={}, sub={}, range={}-{}, extras={})",
            self.title,
            opt_disp(&self.season),
            opt_disp(&self.subtitle),
            opt_disp(&self.first_episode),
            opt_disp(&self.last_episode),
            self.extras,
        )
    }
}

/// Parses one folder name (no separators): `[Judas] Bleach 056-111 [BD
/// 1080p]`, `Sword Art Online (Season 3 - Alicization)`, `Season 2`.
pub fn parse_folder_name(name: &str) -> FolderHint {
    let mut s = name.trim().to_string();
    let group = LEADING_GROUP
        .captures(&s)
        .and_then(|c| c.get(1))
        .map(|g| g.as_str().trim().to_string());
    let by = BRACKET_YEAR
        .captures(&s)
        .and_then(|c| c.get(1))
        .map(|g| g.as_str().parse::<i32>().expect("digits"));
    let paren = parenthetical_season(&s);
    s = BRACKETS.replace_all(&s, " ").into_owned();
    let dotted = !s.contains(' ') || DOTTED_DOT.find_iter(&s).count() > 2;
    if dotted {
        s = s.replace('.', " ");
    }
    s = s.replace('_', " ");
    s = COLLAPSE_WS.replace_all(&s, " ").trim().to_string();
    if let Some(junk) = JUNK.find(&s) {
        if junk.start() > 0 {
            s = s[..junk.start()].trim().to_string();
        }
    }
    s = trim_tail(&s);
    if EXTRAS_FOLDER.is_match(&s) {
        return FolderHint {
            group,
            extras: true,
            ..FolderHint::default()
        };
    }
    if let Some(only) = SEASON_ONLY.captures(&s) {
        return FolderHint {
            season: Some(int_of(only.get(1).or(only.get(2)).or(only.get(3)))),
            group,
            ..FolderHint::default()
        };
    }
    let mut first: Option<i32> = None;
    let mut last: Option<i32> = None;
    if let Some(r) = RANGE.captures(&s) {
        let a = int_of(r.get(1));
        let b = int_of(r.get(2));
        if a <= b && !(a >= 1900 && b <= 2100) {
            first = Some(a);
            last = Some(b);
            s = trim_tail(&s[..r.get(0).expect("whole match").start()]);
        }
    }
    let mut season = paren.0;
    if let Some(s_in) = SEASON_IN_TITLE.captures(&s) {
        if season.is_none() {
            season = Some(int_of(s_in.get(1).or(s_in.get(2)).or(s_in.get(3))));
        }
        s = trim_tail(&s[..s_in.get(0).expect("whole match").start()]);
    }
    let mut year = by;
    if let Some(ty) = TRAILING_YEAR.captures(&s) {
        let whole = ty.get(0).expect("whole match");
        if whole.start() > 0 {
            if year.is_none() {
                year = Some(int_of(ty.get(1)));
            }
            s = trim_tail(&s[..whole.start()]);
        }
    }
    FolderHint {
        title: s,
        season,
        subtitle: paren.1,
        first_episode: first,
        last_episode: last,
        group,
        year,
        extras: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_priority() {
        assert_eq!(ParsedName::new("X").kind(), ReleaseKind::Other);
        let with_year = ParsedName {
            year: Some(2019),
            ..ParsedName::new("X")
        };
        assert_eq!(with_year.kind(), ReleaseKind::Movie);
        let with_extra = ParsedName {
            extra: Some("OP".into()),
            ..ParsedName::new("X")
        };
        assert_eq!(with_extra.kind(), ReleaseKind::Extra);
        let with_episode = ParsedName {
            episode: Some(3),
            extra: Some("OP".into()),
            ..ParsedName::new("X")
        };
        assert_eq!(with_episode.kind(), ReleaseKind::Episode);
    }

    #[test]
    fn label_shapes() {
        let e = ParsedName {
            season: Some(2),
            episode: Some(4),
            ..ParsedName::new("X")
        };
        assert_eq!(e.label(), "S02E04");
        let big = ParsedName {
            episode: Some(1120),
            ..ParsedName::new("X")
        };
        assert_eq!(big.label(), "E1120");
        let pack = ParsedName {
            season: Some(2),
            ..ParsedName::new("X")
        };
        assert_eq!(pack.label(), "S02");
        let movie = ParsedName {
            movie: true,
            movie_number: Some(1),
            ..ParsedName::new("X")
        };
        assert_eq!(movie.label(), "Movie 1");
        let plain_movie = ParsedName {
            movie: true,
            ..ParsedName::new("X")
        };
        assert_eq!(plain_movie.label(), "Movie");
        assert_eq!(ParsedName::new("X").label(), "");
    }

    #[test]
    fn normalize_series_shapes() {
        assert_eq!(normalize_series("Re:Zero"), "re zero");
        assert_eq!(
            normalize_series("Frieren: Beyond Journey's End"),
            "frieren beyond journeys end"
        );
        assert_eq!(normalize_series(" 86 "), "86");
        assert_eq!(normalize_series(""), "");
    }

    #[test]
    fn bare_numbers_and_fallbacks() {
        let p = parse_release_name("01.mkv");
        assert_eq!(
            (p.series.as_str(), p.episode, p.kind()),
            ("", Some(1), ReleaseKind::Episode)
        );
        assert_eq!(parse_release_name("Episode 07.mkv").series, "");
        assert_eq!(parse_release_name("001v2.mkv").episode, Some(1));
        assert_eq!(parse_release_name("2019.mkv").episode, None);
        assert_eq!(parse_release_name("2019v1.mkv").episode, None);
        assert_eq!(parse_release_name("").series, "");
        assert_eq!(parse_release_name("[Grp].mkv").series, "[Grp]");
        assert_eq!(parse_release_name("1080p.mkv").series, "1080p");
        assert_eq!(parse_release_name("vid.mp4").kind(), ReleaseKind::Other);
    }

    #[test]
    fn extras_labels() {
        assert_eq!(
            parse_release_name("Show - NCOP1 [1080p].mkv")
                .extra
                .as_deref(),
            Some("NCOP1")
        );
        assert_eq!(
            parse_release_name("Show - Creditless Opening 2.mkv")
                .extra
                .as_deref(),
            Some("NCOP2")
        );
        assert_eq!(
            parse_release_name("Show OVA - 02 [720p].mkv")
                .extra
                .as_deref(),
            Some("OVA 2")
        );
        assert_eq!(
            parse_release_name("Show - Special 1.mkv").extra.as_deref(),
            Some("Special 1")
        );
        assert_eq!(
            parse_release_name("Show - Opening 1.mkv").kind(),
            ReleaseKind::Extra
        );
    }

    #[test]
    fn movies_and_groups() {
        let k = parse_release_name(
            "[Erai-raws] Kimetsu no Yaiba - Mugenjou Hen - Movie 01 [1080p CR WEBRip HEVC AAC][MultiSub][8E47462C].mkv",
        );
        assert_eq!(k.series, "Kimetsu no Yaiba - Mugenjou Hen");
        assert!(k.movie);
        assert_eq!(k.movie_number, Some(1));
        assert_eq!(k.episode, None);
        assert_eq!(k.group.as_deref(), Some("Erai-raws"));
        assert_eq!(k.kind(), ReleaseKind::Movie);
        assert_eq!(k.label(), "Movie 1");
        let plain = parse_release_name("Some Movie (2019).mkv");
        assert!(!plain.movie);
        assert_eq!(plain.year, Some(2019));
        let geki = parse_release_name("Gekijōban Show.mkv");
        assert!(geki.movie);
        assert_eq!(geki.series, "Show");
    }

    #[test]
    fn dotted_names() {
        assert_eq!(parse_release_name("Dr. Stone - 05.mkv").series, "Dr. Stone");
        // Dart allMatches are non-overlapping: `A.B` then `C.D`, only 2 hits.
        assert_eq!(
            parse_release_name("Show A.B.C.D 1080p.mkv").series,
            "Show A.B.C.D"
        );
        // Three non-overlapping hits -> dotted after all.
        assert_eq!(
            parse_release_name("Show A.B.C.D.E.F 1080p.mkv").series,
            "Show A B C D E F"
        );
        let dr = parse_release_name("The Dr. Who S01.E02 x264.mkv");
        assert_eq!(
            (dr.series.as_str(), dr.season, dr.episode),
            ("The Dr. Who", Some(1), Some(2))
        );
        // `7z` holds a letter, so it strips like an extension; `1234` does not.
        assert_eq!(parse_release_name("Show.7z").series, "Show");
        assert_eq!(parse_release_name("Show.1234").series, "Show 1234");
    }

    #[test]
    fn folders() {
        assert_eq!(parse_folder_name("Season 2").season, Some(2));
        assert_eq!(parse_folder_name("Season 2").title, "");
        assert_eq!(parse_folder_name("S03").season, Some(3));
        assert!(parse_folder_name("Extras").extras);
        assert!(parse_folder_name("NCOP").extras);
        assert!(parse_folder_name("Openings").extras);
        let y = parse_folder_name("Show (2019)");
        assert_eq!((y.title.as_str(), y.year), ("Show", Some(2019)));
        let s2 = parse_folder_name("Show 2nd Season");
        assert_eq!((s2.season, s2.title.as_str()), (Some(2), "Show"));
        let r = parse_folder_name("Bleach 001-055");
        assert_eq!(
            (r.first_episode, r.last_episode, r.title.as_str()),
            (Some(1), Some(55), "Bleach")
        );
        // A year span is not an episode range (and the year is not trailing:
        // no whitespace before it).
        let yrange = parse_folder_name("Show 1970-1980");
        assert_eq!(yrange.first_episode, None);
        assert_eq!(
            (yrange.title.as_str(), yrange.year),
            ("Show 1970-1980", None)
        );
        // Only one bound of the span is a year, so the range is kept.
        let half = parse_folder_name("Show 0650-1980");
        assert_eq!(
            (half.title.as_str(), half.first_episode, half.last_episode),
            ("Show", Some(650), Some(1980))
        );
    }

    #[test]
    fn unicode_title_stays_intact() {
        let p = parse_release_name("[Group] 万輪の花 - 03.mkv");
        assert_eq!(p.series, "万輪の花");
        assert_eq!(p.episode, Some(3));
        assert_eq!(normalize_series("万輪の花"), "万輪の花");
    }

    #[test]
    fn display_matches_dart_to_string() {
        let p = ParsedName {
            season: Some(1),
            ..ParsedName::new("Show")
        };
        assert_eq!(
            p.to_string(),
            "ParsedName(Show, s=1, e=null, group=null, year=null, extra=null, movie=false/null, subtitle=null)"
        );
        let h = FolderHint {
            season: Some(2),
            ..FolderHint::new("Show")
        };
        assert_eq!(
            h.to_string(),
            "FolderHint(\"Show\", s=2, sub=null, range=null-null, extras=false)"
        );
    }
}
