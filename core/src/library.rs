//! L1 of the local library: release file/folder names -> show /
//! season / episode / extra / movie, grouped deterministically
//! offline, plus the pure scoring core of the L2 show matcher
//! (AniList matching itself is deferred with Schedule/AniList).
//!
//! Ports Dart `packages/core/lib/src/library/release_name.dart`
//! (417 lines) and `local_library.dart` (549), and the pure
//! functions of desktop `library/show_matcher.dart` (scoring) and
//! `library/local_next.dart` (`nextAfter` over a grouped library).
//! A file's own name wins; folders above it (up to the watched
//! root) are lower-priority hints. Numbering is kept as found
//! (absolute or per season) and holes are known, so "next" can say
//! what is missing. Pure: no filesystem, no UI, no player types.
//!
//! Divergences from Dart (documented):
//! - Dart indexes strings in UTF-16 code units and ranges in
//!   `substring`; here byte indices from regex matches (always on
//!   char boundaries). Non-BMP titles can slice differently.
//! - `DateTime.now().year` for the trailing-year cutoff is the
//!   current UTC year here (Dart: local year); [`parse_release_name_at`]
//!   takes the year explicitly for deterministic tests.
//! - Regexes are Dart's verbatim, run on `fancy-regex` (it supports
//!   the lookahead Dart patterns use; `regex` cannot).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use fancy_regex::Regex;

// Each literal has one lazy, process-wide compiled pattern. Scanners
// run on short-lived threads and must not own their own pattern cache.
macro_rules! pattern {
    ($name:ident, $source:literal) => {
        static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($source).expect("library regex compiles"));
    };
}

fn first_match<'a>(pattern: &Regex, s: &'a str) -> Option<fancy_regex::Match<'a>> {
    pattern.find(s).ok().flatten()
}

fn captures<'a>(pattern: &Regex, s: &'a str) -> Option<fancy_regex::Captures<'a>> {
    pattern.captures(s).ok().flatten()
}

fn all_matches<'a>(pattern: &Regex, s: &'a str) -> Vec<fancy_regex::Match<'a>> {
    pattern.find_iter(s).filter_map(|r| r.ok()).collect()
}

fn replace_all(pattern: &Regex, s: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0usize;
    for m in all_matches(pattern, s) {
        if m.start() < last {
            continue;
        }
        out.push_str(&s[last..m.start()]);
        out.push_str(replacement);
        last = m.end();
    }
    out.push_str(&s[last..]);
    out
}

fn replace_first(pattern: &Regex, s: &str, replacement: &str) -> String {
    match first_match(pattern, s) {
        Some(m) => format!(
            "{}{}{}",
            &s[..m.start()],
            replacement,
            &s[m.end()..]
        ),
        None => s.to_owned(),
    }
}

// ---------------------------------------------------------------------
// release_name.dart

/// What a release name is about (Dart `ReleaseKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseKind {
    Episode,
    Movie,
    Extra,
    Other,
}

/// What a release file name says (Dart `ParsedName`).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedName {
    /// Title without group, season marker, episode, year or tags.
    pub series: String,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    /// Release group: leading `[Group]` or scene-style trailing `-GRP`.
    pub group: Option<String>,
    /// Release year, taken out of `series`.
    pub year: Option<i32>,
    /// Non-episode marker (`NCOP1`, `OP2`, `ED`, `OVA 2`, `Special`, …).
    pub extra: Option<String>,
    /// A movie marker was found.
    pub movie: bool,
    /// `Movie 2`: its number in the show's movies.
    pub movie_number: Option<i32>,
    /// From a parenthetical next to the season: the season's own name.
    pub subtitle: Option<String>,
}

impl ParsedName {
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

    /// `S01E03`, `E25`, the extra marker, `Movie 2`, `S02`, else ''.
    pub fn label(&self) -> String {
        let s = match self.season {
            Some(n) => format!("S{n:02}"),
            None => String::new(),
        };
        if let Some(ep) = self.episode {
            return format!("{s}E{ep:02}");
        }
        if let Some(extra) = &self.extra {
            return extra.clone();
        }
        if self.movie {
            return match self.movie_number {
                Some(n) => format!("Movie {n}"),
                None => "Movie".to_owned(),
            };
        }
        s
    }

    /// Grouping key: case, punctuation and spacing do not split a series.
    pub fn series_key(&self) -> String {
        normalize_series(&self.series)
    }
}

/// Lowercase letters and digits of [s], single spaces between words
/// (Dart `normalizeSeries`).
pub fn normalize_series(s: &str) -> String {
    let lowered = s.to_lowercase();
    let_no_apos(&lowered)
}

fn let_no_apos(s: &str) -> String {
    let cleaned: String = s.chars().filter(|c| !matches!(c, '\'' | '’' | '`')).collect();
    replace_all(&P_NON_WORD, &cleaned, " ")
        .trim()
        .to_owned()
}

// Release tags: the title ends where the first of these starts.
pattern!(P_NON_WORD, r"[^\p{L}\p{N}]+");
pattern!(P_SEASON_KEY, r"\|s(\d*)\|e(\d+)$");
pattern!(P_NORMALIZED_SEASON, r"\b(?:season (\d{1,2})|(\d{1,2})(?:st|nd|rd|th) season|s(\d{1,2}))\b");
pattern!(P_JUNK, r"(?i)\b(?:2160p|1440p|1080[pi]|720p|576p|480p|4K|UHD|[xh]\.?26[45]|HEVC|AVC|AV1|VP9|WEB(?:-?DL|-?Rip)?|BD(?:Rip|Remux)?|Blu-?Ray|BRRip|DVD(?:Rip)?|HDTV|HDR(?:10)?|DV|REMUX|AAC(?:\d\.\d)?|FLAC|Opus|DTS(?:-HD)?|E?-?AC-?3|DDP?\d?|TrueHD|Atmos|10-?bit|8-?bit|Hi10P?|PROPER|REPACK|Dual[ -]Audio|Multi(?:ple)?[ -]Subs?(?:titles?)?|AMZN|NF|CR|DSNP|HMAX|ATVP|Batch|Complete)\b");
pattern!(P_EXT, r"(?i)\.(?=[a-z0-9]*[a-z])[a-z0-9]{2,4}$");
pattern!(P_LEADING_GROUP, r"^\s*\[([^\]]+)\]");
pattern!(P_SCENE_GROUP, r"-([A-Za-z0-9]+)$");
pattern!(P_BRACKET_YEAR, r"[(\[]((?:19|20)\d{2})[)\]]");
pattern!(P_BRACKETS, r"\[[^\]]*\]|\([^)]*\)|\{[^}]*\}|【[^】]*】");
pattern!(P_PARENTHETICAL, r"\(([^)]*)\)");
pattern!(P_SEASON_PHRASE, r"(?i)^\s*(?:Season\s?(\d{1,2})|S(\d{1,2})|(\d{1,2})(?:st|nd|rd|th)\s+Season)(?:\s*[-–:~]\s*(.+?))?\s*$");
pattern!(P_SXE, r"(?i)\bS(\d{1,2})[ .]?E(\d{1,4})(?:v\d)?(?!\d)");
pattern!(P_NXN, r"\b(\d{1,2})x(\d{2,3})\b");
pattern!(P_DASH_NUMBER, r"\s[-–]\s(\d{1,4})(?:v\d)?(?=$|[\s\-~.])");
pattern!(P_EPISODE_WORD, r"(?i)\b(?:Episode|Ep\.?|E)\s?(\d{1,4})(?:v\d)?\b");
pattern!(P_BARE_NUMBER, r"^(?!(?:19|20)\d\d(?:v\d)?$)(\d{1,4})(?:v\d)?$");
pattern!(P_EXTRA_ANYWHERE, r"(?i)(?:^|\s)(NCOP|NCED|OVA|OAD|ONA)\s?(\d{1,2})?(?:v\d)?(?=$|\s)");
pattern!(P_EXTRA_AFTER_DASH, r"(?i)\s[-–]\s(?:Creditless\s|Clean\s|NC\s)?(OP|ED|SP|Specials?|Extras?|Recap|Preview|PV|CM|Menu|Opening|Ending)\s?(\d{1,2})?(?:v\d)?(?=$|\s)");
pattern!(P_CREDITLESS, r"(?i)^\s[-–]\s(?:Creditless|Clean|NC)\s");
pattern!(P_MOVIE_AFTER_DASH, r"(?i)\s[-–]\s(?:The\s)?Movie(?:\s(\d{1,2}))?(?=$|\s)");
pattern!(P_GEKIJOBAN, r"(?i)^\s*Gekij(?:ou|ō|o)ban\s+");
pattern!(P_SEASON_IN_TITLE, r"(?i)\s(?:S(\d{1,2})|Season\s?(\d{1,2})|(\d{1,2})(?:st|nd|rd|th)\s+Season)\s*$");
pattern!(P_SEASON_ONLY, r"(?i)^(?:S(\d{1,2})|Season\s?(\d{1,2})|(\d{1,2})(?:st|nd|rd|th)\s+Season)$");
pattern!(P_TRAILING_YEAR, r"\s((?:19|20)\d{2})$");
pattern!(P_RANGE, r"\s(\d{1,4})\s?[-~–]\s?(\d{1,4})$");
pattern!(P_EXTRAS_FOLDER, r"(?i)^(?:Extras?|Specials?|SPs?|Bonus|NC(?:OP|ED)?s?|Creditless|OP\s?&?\s?ED|Openings?|Endings?|Menus?|PVs?|CMs?|Featurettes?)$");
pattern!(P_WORD_DOT_WORD, r"\w\.\w");
pattern!(P_WS_RUN, r"\s+");
pattern!(P_TRIM_TAIL, r"[\s\-–:,~]+$");
pattern!(P_DOT_UNDS, r"[._]+");

fn parse_i32(s: &str) -> Option<i32> {
    s.parse::<i32>().ok()
}

fn group_int(caps: &fancy_regex::Captures<'_>, idx: usize) -> Option<i32> {
    caps.get(idx).and_then(|m| parse_i32(m.as_str()))
}

/// Season and season name from parentheticals (Dart
/// `_parentheticalSeason`).
fn parenthetical_season(s: &str) -> (Option<i32>, Option<String>) {
    for m in all_matches(&P_PARENTHETICAL, s) {
        let inner = m.as_str();
        // inner includes the parens; Dart reads group(1).
        let text = &inner[1..inner.len().saturating_sub(1)];
        if let Some(p) = captures(&P_SEASON_PHRASE, text) {
            let n = group_int(&p, 1).or_else(|| group_int(&p, 2)).or_else(|| group_int(&p, 3));
            let sub = p.get(4).map(|m| m.as_str().trim().to_owned());
            let sub = sub.filter(|t| !t.is_empty());
            return (n, sub);
        }
    }
    (None, None)
}

fn trim_tail(s: &str) -> String {
    replace_first(&P_TRIM_TAIL, s, "").trim().to_owned()
}

fn title_word(w: &str) -> String {
    let mut chars = w.chars();
    match chars.next() {
        Some(first) => {
            first.to_uppercase().collect::<String>()
                + &chars.as_str().to_lowercase()
        }
        None => String::new(),
    }
}

/// `NCOP1`, `OP2`, `ED`, `OVA 2`, `Special 1`, `PV1` (Dart `_extraLabel`).
fn extra_label(s: &str, m_start: usize, m_end: usize, caps: &fancy_regex::Captures<'_>) -> String {
    let word = caps.get(1).map(|m| m.as_str().to_owned()).unwrap_or_default();
    let lower = word.to_lowercase();
    let mut upper = match lower.as_str() {
        "opening" => "OP".to_owned(),
        "ending" => "ED".to_owned(),
        _ if word.chars().count() <= 3 || lower.starts_with("nc") => {
            word.to_uppercase()
        }
        _ => title_word(&word),
    };
    // Creditless prefix at the match start (Dart matchAsPrefix).
    let rest = &s[m_start..];
    let creditless = P_CREDITLESS
        .find_from_pos(rest, 0)
        .ok()
        .flatten()
        .is_some_and(|m| m.start() == 0);
    if creditless && (upper == "OP" || upper == "ED") {
        upper = format!("NC{upper}");
    }
    // `OVA - 02`: the number may follow the dash instead.
    let n = caps.get(2).map(|m| m.as_str().to_owned()).or_else(|| {
        captures(&P_DASH_NUMBER, &s[m_end..]).and_then(|c| c.get(1).map(|m| m.as_str().to_owned()))
    });
    match n.and_then(|t| parse_i32(&t)) {
        None => upper,
        Some(n) => {
            if upper.starts_with("NC") || upper.chars().count() <= 2 {
                format!("{upper}{n}")
            } else {
                format!("{upper} {n}")
            }
        }
    }
}

/// Movie marker at the very end (Dart `_movieAtEnd`, written without
/// the lookahead so `regex`-style reasoning stays visible):
/// ` Title Movie 2`, ` Title The Movie`, optional number.
fn movie_at_end(s: &str) -> Option<(usize, Option<i32>)> {
    // ` Movie(?=\s\d)(?:\s(\d{1,2}))?$`
    // ASCII folding preserves the byte offsets used to slice the original title.
    let folded = s.to_ascii_lowercase();
    for (needle, numbered) in [(" the movie", false), (" movie", true)] {
        if let Some(pos) = folded.rfind(needle) {
            let after = &s[pos + needle.len()..];
            if numbered {
                // Must be `<space><digits>` to the end.
                let digits = after.strip_prefix(' ')?;
                if !digits.is_empty()
                    && digits.len() <= 2
                    && digits.bytes().all(|b| b.is_ascii_digit())
                {
                    return Some((pos, parse_i32(digits)));
                }
                continue;
            }
            if after.is_empty() {
                return Some((pos, None));
            }
            if let Some(digits) = after.strip_prefix(' ') {
                if !digits.is_empty()
                    && digits.len() <= 2
                    && digits.bytes().all(|b| b.is_ascii_digit())
                {
                    return Some((pos, parse_i32(digits)));
                }
            }
        }
    }
    None
}

/// Current UTC year (the `DateTime.now().year` stand-in; see module docs).
pub fn current_year() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    civil_from_days(secs.div_euclid(86_400)).0
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil_from_days.
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Parses a file name (with or without extension, no directories)
/// (Dart `parseReleaseName`).
pub fn parse_release_name(file_name: &str) -> ParsedName {
    parse_release_name_at(file_name, current_year())
}

/// [`parse_release_name`] with the "current year" explicit (Dart
/// reads `DateTime.now().year + 1` for the trailing-year cutoff).
pub fn parse_release_name_at(file_name: &str, current_year: i64) -> ParsedName {
    let mut s = replace_first(&P_EXT, file_name, "").trim().to_owned();
    let original = s.clone();
    let mut group = captures(&P_LEADING_GROUP, &s)
        .and_then(|c| c.get(1).map(|m| m.as_str().trim().to_owned()));
    let mut year = captures(&P_BRACKET_YEAR, &s).and_then(|c| group_int(&c, 1));
    let paren = parenthetical_season(&s);
    s = replace_all(&P_BRACKETS, &s, " ");

    // Dots and underscores as separators (scene style), unless the name
    // already has spaces and only the odd `Dr. Stone` dot.
    let dotted = !s.contains(' ') || all_matches(&P_WORD_DOT_WORD, &s).len() > 2;
    if dotted {
        // `...H264-GRP`, but not `...WEB-DL`.
        let tags = all_matches(&P_JUNK, &s);
        if group.is_none() {
            if let Some(last) = tags.last() {
                if last.end() < s.len() {
                    if let Some(g) = captures(&P_SCENE_GROUP, &s) {
                        if let Some(gm) = g.get(1) {
                            group = Some(gm.as_str().to_owned());
                        }
                        if let Some(m0) = g.get(0) {
                            s = s[..m0.start()].to_owned();
                        }
                    }
                }
            }
        }
        s = s.replace('.', " ");
    }
    s = replace_all(&P_WS_RUN, &s.replace('_', " "), " ").trim().to_owned();

    // Release tags end the interesting part.
    if let Some(junk) = first_match(&P_JUNK, &s) {
        if junk.start() > 0 {
            s = s[..junk.start()].trim().to_owned();
        }
    }

    let mut movie = false;
    let mut movie_number: Option<i32> = None;
    if let Some(gk) = first_match(&P_GEKIJOBAN, &s) {
        movie = true;
        s = s[gk.end()..].to_owned();
    }

    let mut season: Option<i32> = None;
    let mut episode: Option<i32> = None;
    let mut extra: Option<String> = None;
    let mut cut = s.len();

    let extra_caps = captures(&P_EXTRA_AFTER_DASH, &s).or_else(|| captures(&P_EXTRA_ANYWHERE, &s));
    let sxe_caps = captures(&P_SXE, &s);
    let movie_caps = captures(&P_MOVIE_AFTER_DASH, &s);
    let movie_end = movie_at_end(&s);

    if let Some(ec) = extra_caps {
        let m0 = ec.get(0).expect("extra match");
        extra = Some(extra_label(&s, m0.start(), m0.end(), &ec));
        cut = m0.start();
        if let Some(sx) = &sxe_caps {
            let sm = sx.get(0).expect("sxe match");
            if sm.start() < cut {
                season = group_int(sx, 1);
                cut = sm.start();
            }
        }
    } else if let Some(sx) = &sxe_caps {
        season = group_int(sx, 1);
        episode = group_int(sx, 2);
        cut = sx.get(0).expect("sxe match").start();
    } else if let Some(mc) = &movie_caps {
        movie = true;
        movie_number = group_int(mc, 1);
        cut = mc.get(0).expect("movie match").start();
    } else if let Some((pos, num)) = movie_end {
        movie = true;
        movie_number = num;
        cut = pos;
    } else if let Some(nxn) = captures(&P_NXN, &s) {
        season = group_int(&nxn, 1);
        episode = group_int(&nxn, 2);
        cut = nxn.get(0).expect("nxn match").start();
    } else {
        let m = captures(&P_DASH_NUMBER, &s)
            .or_else(|| captures(&P_EPISODE_WORD, &s))
            .or_else(|| if movie { None } else { captures(&P_BARE_NUMBER, &s) });
        if let Some(m) = m {
            episode = group_int(&m, 1);
            cut = m.get(0).expect("episode match").start();
        }
    }

    let mut series = s[..cut].to_owned();
    // Season pack or season marker kept in the title.
    if let Some(s_in) = captures(&P_SEASON_IN_TITLE, &series) {
        if season.is_none() {
            season = group_int(&s_in, 1)
                .or_else(|| group_int(&s_in, 2))
                .or_else(|| group_int(&s_in, 3));
        }
        let start = s_in.get(0).expect("season in title").start();
        series = series[..start].to_owned();
    }
    season = season.or(paren.0);
    series = trim_tail(&series);
    // A trailing year is the release year, unless it is too far ahead.
    if let Some(ty) = captures(&P_TRAILING_YEAR, &series) {
        if let Some(y) = group_int(&ty, 1) {
            if (y as i64) <= current_year + 1 {
                if year.is_none() {
                    year = Some(y);
                }
                let start = ty.get(0).expect("trailing year").start();
                series = series[..start].trim().to_owned();
            }
        }
    }
    series = trim_tail(&series);
    // A name that is only an episode or extra has no title.
    if series.is_empty() && episode.is_none() && extra.is_none() && !movie {
        series = replace_all(&P_DOT_UNDS, &original, " ").trim().to_owned();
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

/// What a folder's name says about the videos in it (Dart `FolderHint`).
#[derive(Debug, Clone, PartialEq)]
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

impl Default for FolderHint {
    fn default() -> Self {
        Self {
            title: String::new(),
            season: None,
            subtitle: None,
            first_episode: None,
            last_episode: None,
            group: None,
            year: None,
            extras: false,
        }
    }
}

impl FolderHint {
    pub fn key(&self) -> String {
        normalize_series(&self.title)
    }
}

/// Parses one folder name (no separators) (Dart `parseFolderName`).
pub fn parse_folder_name(name: &str) -> FolderHint {
    let mut s = name.trim().to_owned();
    let group = captures(&P_LEADING_GROUP, &s)
        .and_then(|c| c.get(1).map(|m| m.as_str().trim().to_owned()));
    let bracket_year = captures(&P_BRACKET_YEAR, &s).and_then(|c| group_int(&c, 1));
    let paren = parenthetical_season(&s);
    s = replace_all(&P_BRACKETS, &s, " ");
    let dotted = !s.contains(' ') || all_matches(&P_WORD_DOT_WORD, &s).len() > 2;
    if dotted {
        s = s.replace('.', " ");
    }
    s = replace_all(&P_WS_RUN, &s.replace('_', " "), " ").trim().to_owned();
    if let Some(junk) = first_match(&P_JUNK, &s) {
        if junk.start() > 0 {
            s = s[..junk.start()].trim().to_owned();
        }
    }
    s = trim_tail(&s);
    if first_match(&P_EXTRAS_FOLDER, &s).is_some() {
        return FolderHint {
            group,
            extras: true,
            ..FolderHint::default()
        };
    }
    if let Some(only) = captures(&P_SEASON_ONLY, &s) {
        let season = group_int(&only, 1)
            .or_else(|| group_int(&only, 2))
            .or_else(|| group_int(&only, 3));
        return FolderHint {
            season,
            group,
            ..FolderHint::default()
        };
    }
    let mut first: Option<i32> = None;
    let mut last: Option<i32> = None;
    if let Some(r) = captures(&P_RANGE, &s) {
        if let (Some(a), Some(b)) = (group_int(&r, 1), group_int(&r, 2)) {
            if a <= b && !(a >= 1900 && b <= 2100) {
                first = Some(a);
                last = Some(b);
                let start = r.get(0).expect("range").start();
                s = trim_tail(&s[..start]);
            }
        }
    }
    let mut season = paren.0;
    if let Some(s_in) = captures(&P_SEASON_IN_TITLE, &s) {
        if season.is_none() {
            season = group_int(&s_in, 1)
                .or_else(|| group_int(&s_in, 2))
                .or_else(|| group_int(&s_in, 3));
        }
        let start = s_in.get(0).expect("season in title").start();
        s = trim_tail(&s[..start]);
    }
    let mut year = bracket_year;
    if let Some(ty) = captures(&P_TRAILING_YEAR, &s) {
        let m0 = ty.get(0).expect("trailing year");
        if m0.start() > 0 {
            if year.is_none() {
                year = group_int(&ty, 1);
            }
            s = trim_tail(&s[..m0.start()]);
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

// ---------------------------------------------------------------------
// local_library.dart

pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "webm", "avi", "mov", "m4v", "ts", "m2ts", "wmv", "flv",
];
pub const SUBTITLE_EXTENSIONS: &[&str] = &["ass", "ssa", "srt", "vtt", "sup"];

/// A file's kind by extension (Dart `FileKind`/`kindOf`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Video,
    Subtitle,
    Other,
}

pub fn kind_of(path: &str) -> FileKind {
    let ext = extension_of(&base_name(path));
    if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        FileKind::Video
    } else if SUBTITLE_EXTENSIONS.contains(&ext.as_str()) {
        FileKind::Subtitle
    } else {
        FileKind::Other
    }
}

fn extension_of(name: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[dot + 1..].to_lowercase(),
        _ => String::new(),
    }
}

fn split_path(path: &str) -> Vec<&str> {
    path.split(['/', '\\']).filter(|p| !p.is_empty()).collect()
}

fn base_name(path: &str) -> &str {
    split_path(path).last().copied().unwrap_or(path)
}

fn parent_of(path: &str) -> &str {
    match path.rfind(['/', '\\']) {
        Some(i) if i > 0 => &path[..i],
        Some(0) => &path[..1],
        _ => "",
    }
}

/// A file found in a folder (Dart `LocalFile`). `modified_ms` is
/// epoch milliseconds (Dart `DateTime`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFile {
    pub path: String,
    pub size: u64,
    pub modified_ms: i64,
}

impl LocalFile {
    pub fn new(path: impl Into<String>, size: u64, modified_ms: i64) -> Self {
        Self {
            path: path.into(),
            size,
            modified_ms,
        }
    }
    pub fn name(&self) -> &str {
        base_name(&self.path)
    }
    pub fn folder(&self) -> &str {
        parent_of(&self.path)
    }
}

/// A run of episode numbers that are not in the folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpisodeGap {
    pub first: i32,
    pub last: i32,
}

impl EpisodeGap {
    pub fn length(&self) -> i32 {
        self.last - self.first + 1
    }
    /// `66–107`, or `5` for one.
    pub fn label(&self) -> String {
        if self.first == self.last {
            format!("{}", self.first)
        } else {
            format!("{}–{}", self.first, self.last)
        }
    }
}

/// What a local file is in its show (Dart `LocalKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalKind {
    Episode,
    Movie,
    Extra,
    Other,
}

/// One video as L1 sees it (Dart `LocalEpisode`).
#[derive(Debug, Clone, PartialEq)]
pub struct LocalEpisode {
    pub file: LocalFile,
    /// The file name's own reading.
    pub parsed: ParsedName,
    pub kind: LocalKind,
    /// Its show ([LocalShow::key]); '' for [`LocalKind::Other`].
    pub show_key: String,
    /// Display title (file name, else folder).
    pub title: String,
    /// File's season, else the folder's; None: absolute or none.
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
    pub fn path(&self) -> &str {
        &self.file.path
    }
    pub fn name(&self) -> &str {
        self.file.name()
    }
    pub fn folder(&self) -> &str {
        self.file.folder()
    }

    /// Stable across rescans: show, season and number (or extra,
    /// movie, or path). Two copies of one episode share it.
    pub fn key(&self) -> String {
        match self.kind {
            LocalKind::Episode => {
                format!(
                    "{}|s{}|e{}",
                    self.show_key,
                    self.season.map(|n| n.to_string()).unwrap_or_default(),
                    self.episode.unwrap_or_default()
                )
            }
            LocalKind::Extra => format!(
                "{}|s{}|x{}",
                self.show_key,
                self.season.map(|n| n.to_string()).unwrap_or_default(),
                self.extra.as_deref().unwrap_or("").to_lowercase()
            ),
            LocalKind::Movie => format!(
                "{}|m{}",
                self.show_key,
                self.movie_number.map(|n| n.to_string()).unwrap_or_default()
            ),
            LocalKind::Other => format!("|f|{}", self.file.path),
        }
    }

    /// `E056`, `S03E01`, `OP1`, `Movie 1`, else ''.
    pub fn label(&self) -> String {
        match self.kind {
            LocalKind::Episode => {
                let mut out = String::new();
                if let Some(s) = self.season {
                    out.push_str(&format!("S{s:02}"));
                }
                out.push_str(&format!("E{:02}", self.episode.unwrap_or_default()));
                out
            }
            LocalKind::Extra => self.extra.clone().unwrap_or_default(),
            LocalKind::Movie => match self.movie_number {
                Some(n) => format!("Movie {n}"),
                None => "Movie".to_owned(),
            },
            LocalKind::Other => String::new(),
        }
    }
}

/// One season of a show as found: numbered, or the absolute run.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalSeason {
    pub number: Option<i32>,
    pub name: Option<String>,
    /// In episode order; a second copy follows the first (newest
    /// release name first).
    pub episodes: Vec<LocalEpisode>,
    /// Numbers before, between and (by a folder's range) after the
    /// episodes that are not there.
    pub gaps: Vec<EpisodeGap>,
}

impl LocalSeason {
    pub fn absolute(&self) -> bool {
        self.number.is_none()
    }
    /// One file per episode number (the first copy), in order.
    pub fn distinct(&self) -> Vec<&LocalEpisode> {
        let mut seen: HashSet<i32> = HashSet::new();
        self.episodes
            .iter()
            .filter(|e| seen.insert(e.episode.unwrap_or_default()))
            .collect()
    }
    /// "Season 3 · Alicization", "Season 1", "Episodes".
    pub fn title(&self) -> String {
        match self.number {
            None => self.name.clone().unwrap_or_else(|| "Episodes".to_owned()),
            Some(n) => match &self.name {
                None => format!("Season {n}"),
                Some(name) => format!("Season {n} · {name}"),
            },
        }
    }
}

/// What to play after an episode: the next one there is, and the
/// numbers skipped to reach it.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalNext {
    pub episode: LocalEpisode,
    pub skipped: Option<EpisodeGap>,
}

/// A show found in the folders (Dart `LocalShow`).
#[derive(Debug, Clone, PartialEq)]
pub struct LocalShow {
    /// [`normalize_series`] of its title.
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
    pub fn episodes(&self) -> Vec<&LocalEpisode> {
        self.seasons.iter().flat_map(|s| s.episodes.iter()).collect()
    }
    /// Every file of the show: episodes, extras, movies.
    pub fn files(&self) -> Vec<&LocalEpisode> {
        let mut out = self.episodes();
        out.extend(self.extras.iter());
        out.extend(self.movies.iter());
        out
    }
    pub fn episode_count(&self) -> usize {
        self.seasons.iter().map(|s| s.distinct().len()).sum()
    }
    pub fn season(&self, number: Option<i32>) -> Option<&LocalSeason> {
        self.seasons.iter().find(|s| s.number == number)
    }

    /// The episode after [last_key] (a [`LocalEpisode::key`]; None:
    /// nothing watched yet, so the first one), with the numbers
    /// skipped on the way; None when there is nothing after it. The
    /// next season follows the last episode of one.
    pub fn next_after(&self, last_key: Option<&str>) -> Option<LocalNext> {
        let all: Vec<(usize, &LocalEpisode)> = self
            .seasons
            .iter()
            .enumerate()
            .flat_map(|(i, s)| s.distinct().into_iter().map(move |e| (i, e)))
            .collect();
        if all.is_empty() {
            return None;
        }
        let lead_gap = |season_idx: usize, ep: i32| -> Option<EpisodeGap> {
            self.seasons[season_idx]
                .gaps
                .iter()
                .find(|g| g.last < ep)
                .copied()
        };
        match last_key {
            None => {
                let (si, e) = all[0];
                let skipped = lead_gap(si, e.episode.unwrap_or_default());
                Some(LocalNext {
                    episode: e.clone(),
                    skipped,
                })
            }
            Some(key) => {
                let at = all.iter().position(|(_, e)| e.key() == key);
                match at {
                    None => {
                        // Gone from the folders: first one after its number.
                        let (season, ep) = parse_episode_key(key)?;
                        let next = all
                            .iter()
                            .position(|(si, e)| {
                                self.seasons[*si].number == season
                                    && e.episode.unwrap_or_default() > ep
                            })?;
                        let (_, e) = all[next];
                        let en = e.episode.unwrap_or_default();
                        Some(LocalNext {
                            episode: e.clone(),
                            skipped: if en > ep + 1 {
                                Some(EpisodeGap {
                                    first: ep + 1,
                                    last: en - 1,
                                })
                            } else {
                                None
                            },
                        })
                    }
                    Some(at) => {
                        if at + 1 >= all.len() {
                            return None;
                        }
                        let (s0, e0) = all[at];
                        let (s1, e1) = all[at + 1];
                        if s0 != s1 {
                            let skipped =
                                lead_gap(s1, e1.episode.unwrap_or_default());
                            return Some(LocalNext {
                                episode: e1.clone(),
                                skipped,
                            });
                        }
                        let from = e0.episode.unwrap_or_default() + 1;
                        let to = e1.episode.unwrap_or_default() - 1;
                        Some(LocalNext {
                            episode: e1.clone(),
                            skipped: if to >= from {
                                Some(EpisodeGap { first: from, last: to })
                            } else {
                                None
                            },
                        })
                    }
                }
            }
        }
    }
}

fn parse_episode_key(key: &str) -> Option<(Option<i32>, i32)> {
    let caps = captures(&P_SEASON_KEY, key)?;
    let season_text = caps.get(1)?.as_str();
    let season = if season_text.is_empty() {
        None
    } else {
        Some(parse_i32(season_text)?)
    };
    Some((season, parse_i32(caps.get(2)?.as_str())?))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum FileLocation {
    Episode(usize, usize, usize),
    Extra(usize, usize),
    ShowMovie(usize, usize),
    Movie(usize),
    Other(usize),
}

/// The folders' videos, grouped (Dart `LocalLibrary`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LocalLibrary {
    shows: Vec<LocalShow>,
    /// Movies of no show found here.
    movies: Vec<LocalEpisode>,
    /// Videos that are not episodes, extras of a show or movies.
    other: Vec<LocalEpisode>,
    // The grouped lists are read-only so these positions stay valid until rescan.
    paths: HashMap<String, FileLocation>,
    /// Files left out: not videos (`.lnk`, `.nfo`, pictures).
    pub ignored: usize,
}

impl LocalLibrary {
    pub fn shows(&self) -> &[LocalShow] {
        &self.shows
    }
    pub fn movies(&self) -> &[LocalEpisode] {
        &self.movies
    }
    pub fn other(&self) -> &[LocalEpisode] {
        &self.other
    }

    pub fn empty() -> Self {
        Self::default()
    }
    pub fn show(&self, key: &str) -> Option<&LocalShow> {
        self.shows.iter().find(|s| s.key == key)
    }
    /// Every video of the library (shows' files, then movies, then other).
    pub fn files(&self) -> Vec<&LocalEpisode> {
        let mut out: Vec<&LocalEpisode> = Vec::new();
        for s in &self.shows {
            out.extend(s.files());
        }
        out.extend(self.movies.iter());
        out.extend(self.other.iter());
        out
    }
    pub fn by_path(&self, path: &str) -> Option<&LocalEpisode> {
        Some(match *self.paths.get(path)? {
            FileLocation::Episode(i, j, k) => &self.shows[i].seasons[j].episodes[k],
            FileLocation::Extra(i, j) => &self.shows[i].extras[j],
            FileLocation::ShowMovie(i, j) => &self.shows[i].movies[j],
            FileLocation::Movie(i) => &self.movies[i],
            FileLocation::Other(i) => &self.other[i],
        })
    }

    /// Navigation needs only paths. Episodes are sorted with copies adjacent,
    /// and each grouped season contains at least one episode.
    pub fn next_episode_path(&self, path: &str) -> Option<&str> {
        let FileLocation::Episode(i, j, k) = *self.paths.get(path)? else { return None };
        let seasons = &self.shows[i].seasons;
        let episodes = &seasons[j].episodes;
        episodes[k + 1..].iter()
            .find(|e| e.episode != episodes[k].episode)
            .or_else(|| seasons.get(j + 1)?.episodes.first())
            .map(LocalEpisode::path)
    }

    /// Only the first copy participates in the player's previous order.
    pub fn previous_episode_path(&self, path: &str) -> Option<&str> {
        let FileLocation::Episode(i, j, k) = *self.paths.get(path)? else { return None };
        let seasons = &self.shows[i].seasons;
        let episodes = &seasons[j].episodes;
        if k > 0 && episodes[k - 1].episode == episodes[k].episode {
            return None;
        }
        let before = if k == 0 {
            &seasons.get(j.checked_sub(1)?)?.episodes[..]
        } else {
            &episodes[..k]
        };
        let number = before.last()?.episode;
        let first = before.partition_point(|e| e.episode < number);
        Some(before[first].path())
    }

    /// Includes extras and movies belonging to a show.
    pub fn show_for_path(&self, path: &str) -> Option<&LocalShow> {
        match *self.paths.get(path)? {
            FileLocation::Episode(i, ..) | FileLocation::Extra(i, _) | FileLocation::ShowMovie(i, _) => {
                Some(&self.shows[i])
            }
            _ => None,
        }
    }
}

/// The next episode of the file at [path] in [library] (the pure core
/// of Dart `LocalNextFinder.nextAfter` when the library has seen the
/// file this run): None for the last episode, a non-episode, or a
/// file the library does not know.
pub fn next_after_path(library: &LocalLibrary, path: &str) -> Option<LocalNext> {
    let show = library.show_for_path(path)?;
    let at = library.by_path(path)?;
    if at.kind != LocalKind::Episode {
        return None;
    }
    show.next_after(Some(&at.key()))
}

/// The show and season a file names, with its folders as hints
/// (Dart `readLocalFile`).
pub fn read_local_file(file: &LocalFile, roots: &[String]) -> LocalEpisode {
    read_with_hints(file, &folder_hints_for(file, roots))
}

fn folder_hints_for(file: &LocalFile, roots: &[String]) -> Vec<FolderHint> {
    folders_below(&file.path, roots).iter().map(|d| parse_folder_name(d)).collect()
}

fn read_with_hints(file: &LocalFile, hints: &[FolderHint]) -> LocalEpisode {
    let p = parse_release_name(file.name());
    let titled = hints
        .iter()
        .find(|h| !h.title.is_empty() && h.title.chars().any(|c| c.is_alphabetic()));
    let season_hint = hints.iter().find(|h| h.season.is_some());
    let nearest = hints.first();

    let mut kind = match p.kind() {
        ReleaseKind::Episode => LocalKind::Episode,
        ReleaseKind::Extra => LocalKind::Extra,
        ReleaseKind::Movie => LocalKind::Movie,
        ReleaseKind::Other => LocalKind::Other,
    };
    let mut extra = p.extra.clone();
    let mut own_title = p.series.trim().to_owned();
    // A file in an `Extras` / `NCOP` folder is an extra of the show above.
    if let Some(nearest) = nearest {
        if nearest.extras && kind != LocalKind::Movie {
            if kind == LocalKind::Episode {
                extra = Some(format!("Extra {}", p.episode.unwrap_or_default()));
            }
            if kind == LocalKind::Other {
                extra = Some(own_title.clone());
                own_title = String::new();
            }
            kind = LocalKind::Extra;
        }
    }
    let uses_folder = kind != LocalKind::Other && own_title.is_empty();
    let title = if uses_folder {
        titled.map(|h| h.title.clone()).unwrap_or(own_title)
    } else {
        own_title
    };
    let season = p
        .season
        .or_else(|| {
            if kind == LocalKind::Movie {
                None
            } else {
                season_hint.and_then(|h| h.season)
            }
        });
    let season_name = p.subtitle.clone().or_else(|| {
        if season.is_some() && season_hint.is_some_and(|h| h.season == season) {
            season_hint.and_then(|h| h.subtitle.clone())
        } else {
            None
        }
    });
    let episode = if kind == LocalKind::Episode { p.episode } else { None };
    let movie_number = if kind == LocalKind::Movie {
        p.movie_number
    } else {
        None
    };
    LocalEpisode {
        file: file.clone(),
        parsed: p,
        kind,
        show_key: if kind == LocalKind::Other {
            String::new()
        } else {
            normalize_series(&title)
        },
        title: if title.is_empty() {
            file.name().to_owned()
        } else {
            title
        },
        season,
        season_name,
        episode,
        extra: if kind == LocalKind::Extra {
            Some(extra.unwrap_or_else(|| "Extra".to_owned()))
        } else {
            None
        },
        movie_number,
    }
}

/// Groups [files] (any kind; only videos are kept) into shows
/// (Dart `groupLocal`). [roots]: the watched folders the files were
/// found under; folders below them give hints, the root itself last.
pub fn group_local(files: &[LocalFile], roots: &[String]) -> LocalLibrary {
    let mut ignored = 0usize;
    let mut read: Vec<LocalEpisode> = Vec::new();
    // Roots are fixed for one scan. Use full parent paths so identical
    // season names under different shows never share their ancestry.
    let mut folders = HashMap::new();
    for f in files {
        if kind_of(&f.path) != FileKind::Video {
            ignored += 1;
            continue;
        }
        let hints = folders.entry(f.folder()).or_insert_with(|| folder_hints_for(f, roots));
        read.push(read_with_hints(f, hints));
    }
    let mut by_key: HashMap<String, Vec<LocalEpisode>> = HashMap::new();
    let mut extras_map: HashMap<String, Vec<LocalEpisode>> = HashMap::new();
    let mut movies_map: HashMap<String, Vec<LocalEpisode>> = HashMap::new();
    let mut other: Vec<LocalEpisode> = Vec::new();
    for e in read.iter() {
        if e.kind != LocalKind::Other && e.show_key.is_empty() {
            other.push(e.clone());
            continue;
        }
        match e.kind {
            LocalKind::Episode => by_key.entry(e.show_key.clone()).or_default().push(e.clone()),
            LocalKind::Extra => {
                extras_map.entry(e.show_key.clone()).or_default().push(e.clone())
            }
            LocalKind::Movie => {
                movies_map.entry(e.show_key.clone()).or_default().push(e.clone())
            }
            LocalKind::Other => other.push(e.clone()),
        }
    }
    // Ranges in folder names (`Bleach 112-150`) say where a run should end.
    let mut ranges: HashMap<String, i32> = HashMap::new();
    for e in read.iter() {
        if e.kind != LocalKind::Episode {
            continue;
        }
        let Some(h) = folders[e.folder()].first() else { continue };
        let Some(last) = h.last_episode else { continue };
        let folder_key = h.key();
        if folder_key != e.show_key && !folder_key.is_empty() {
            continue;
        }
        let k = format!("{}|{}", e.show_key, season_key_part(e.season));
        let slot = ranges.entry(k).or_insert(0);
        if last > *slot {
            *slot = last;
        }
    }
    let mut shows: Vec<LocalShow> = Vec::new();
    for (key, eps) in &by_key {
        let mut by_season: HashMap<Option<i32>, Vec<LocalEpisode>> = HashMap::new();
        for e in eps {
            by_season.entry(e.season).or_default().push(e.clone());
        }
        let mut numbers: Vec<Option<i32>> = by_season.keys().copied().collect();
        numbers.sort_by(|a, b| null_first(*a, *b));
        let seasons: Vec<LocalSeason> = numbers
            .iter()
            .map(|n| {
                let rk = format!("{key}|{}", season_key_part(*n));
                build_season(*n, by_season.get(n).cloned().unwrap_or_default(), ranges.get(&rk).copied())
            })
            .collect();
        let mut x = extras_map.remove(key).unwrap_or_default();
        x.sort_by(by_extra);
        let mut m = movies_map.remove(key).unwrap_or_default();
        m.sort_by(by_movie);
        let mut all: Vec<LocalEpisode> = eps.clone();
        all.extend(x.iter().cloned());
        all.extend(m.iter().cloned());
        let mut folders: Vec<String> = Vec::new();
        for e in &all {
            let f = e.folder().to_owned();
            if !folders.contains(&f) {
                folders.push(f);
            }
        }
        folders.sort();
        // Dart collects into a set then sorts: same result.
        let group = most_common(
            all.iter()
                .filter_map(|e| e.parsed.group.clone())
                .collect::<Vec<_>>(),
        );
        shows.push(LocalShow {
            key: key.clone(),
            title: most_common(eps.iter().map(|e| e.title.clone()).collect::<Vec<_>>())
                .unwrap_or_default(),
            seasons,
            extras: x,
            movies: m,
            folders,
            group,
        });
    }
    shows.sort_by(|a, b| {
        let t = a.title.to_lowercase().cmp(&b.title.to_lowercase());
        if t != std::cmp::Ordering::Equal {
            t
        } else {
            a.key.cmp(&b.key)
        }
    });
    // Extras of no show here are just videos; movies of none stand alone.
    for list in extras_map.values() {
        other.extend(list.iter().cloned());
    }
    let mut standalone: Vec<LocalEpisode> =
        movies_map.values().flat_map(|l| l.iter().cloned()).collect();
    standalone.sort_by(|a, b| {
        let t = a.title.to_lowercase().cmp(&b.title.to_lowercase());
        if t != std::cmp::Ordering::Equal {
            t
        } else {
            by_movie(a, b)
        }
    });
    other.sort_by(by_name);
    // Follow files() order and keep the first match for overlapping roots.
    let mut paths = HashMap::with_capacity(read.len());
    let mut index = |file: &LocalEpisode, location| {
        paths.entry(file.path().to_owned()).or_insert(location);
    };
    for (i, show) in shows.iter().enumerate() {
        for (j, season) in show.seasons.iter().enumerate() {
            for (k, episode) in season.episodes.iter().enumerate() {
                index(episode, FileLocation::Episode(i, j, k));
            }
        }
        for (j, extra) in show.extras.iter().enumerate() {
            index(extra, FileLocation::Extra(i, j));
        }
        for (j, movie) in show.movies.iter().enumerate() {
            index(movie, FileLocation::ShowMovie(i, j));
        }
    }
    for (i, movie) in standalone.iter().enumerate() {
        index(movie, FileLocation::Movie(i));
    }
    for (i, file) in other.iter().enumerate() {
        index(file, FileLocation::Other(i));
    }
    LocalLibrary {
        paths,
        shows,
        movies: standalone,
        other,
        ignored,
    }
}

fn season_key_part(season: Option<i32>) -> String {
    // Dart interpolates the nullable int: `null` for absolute.
    match season {
        Some(n) => n.to_string(),
        None => "null".to_owned(),
    }
}

fn build_season(number: Option<i32>, mut eps: Vec<LocalEpisode>, range_end: Option<i32>) -> LocalSeason {
    eps.sort_by(by_episode);
    let mut present: Vec<i32> = eps.iter().filter_map(|e| e.episode).collect::<HashSet<i32>>().into_iter().collect();
    present.sort_unstable();
    let mut gaps: Vec<EpisodeGap> = Vec::new();
    let mut expect = 1i32;
    for n in &present {
        if *n > expect {
            gaps.push(EpisodeGap {
                first: expect,
                last: n - 1,
            });
        }
        expect = n + 1;
    }
    if let Some(end) = range_end {
        if end >= expect {
            gaps.push(EpisodeGap {
                first: expect,
                last: end,
            });
        }
    }
    LocalSeason {
        number,
        name: most_common(
            eps.iter()
                .filter_map(|e| e.season_name.clone())
                .collect::<Vec<_>>(),
        ),
        episodes: eps,
        gaps,
    }
}

fn null_first(a: Option<i32>, b: Option<i32>) -> std::cmp::Ordering {
    match (a, b) {
        (x, y) if x == y => std::cmp::Ordering::Equal,
        (None, _) => std::cmp::Ordering::Less,
        (_, None) => std::cmp::Ordering::Greater,
        (Some(x), Some(y)) => x.cmp(&y),
    }
}

fn by_name(a: &LocalEpisode, b: &LocalEpisode) -> std::cmp::Ordering {
    let t = a.name().to_lowercase().cmp(&b.name().to_lowercase());
    if t != std::cmp::Ordering::Equal {
        t
    } else {
        a.path().cmp(b.path())
    }
}

fn by_episode(a: &LocalEpisode, b: &LocalEpisode) -> std::cmp::Ordering {
    let e = a.episode.cmp(&b.episode);
    if e != std::cmp::Ordering::Equal {
        return e;
    }
    // Same episode twice (v2, another group): newest release name first.
    let n = b.name().cmp(a.name());
    if n != std::cmp::Ordering::Equal {
        n
    } else {
        a.path().cmp(b.path())
    }
}

fn trailing_digits(s: &str) -> (String, i32) {
    let cut = s
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let (word, digits) = s.split_at(cut);
    (word.to_owned(), digits.parse::<i32>().unwrap_or(0))
}

fn extra_order(word: &str) -> i32 {
    match word {
        "op" | "ncop" => 0,
        "ed" | "nced" => 1,
        _ => 2,
    }
}

fn by_extra(a: &LocalEpisode, b: &LocalEpisode) -> std::cmp::Ordering {
    let s = null_first(a.season, b.season);
    if s != std::cmp::Ordering::Equal {
        return s;
    }
    let word = |e: &LocalEpisode| {
        let (w, _) = trailing_digits(e.extra.as_deref().unwrap_or(""));
        w.trim().to_lowercase()
    };
    let number = |e: &LocalEpisode| trailing_digits(e.extra.as_deref().unwrap_or("")).1;
    let w = extra_order(&word(a)).cmp(&extra_order(&word(b)));
    if w != std::cmp::Ordering::Equal {
        return w;
    }
    let ww = word(a).cmp(&word(b));
    if ww != std::cmp::Ordering::Equal {
        return ww;
    }
    let n = number(a).cmp(&number(b));
    if n != std::cmp::Ordering::Equal {
        n
    } else {
        by_name(a, b)
    }
}

fn by_movie(a: &LocalEpisode, b: &LocalEpisode) -> std::cmp::Ordering {
    let n = a.movie_number.unwrap_or(0).cmp(&b.movie_number.unwrap_or(0));
    if n != std::cmp::Ordering::Equal {
        n
    } else {
        by_name(a, b)
    }
}

/// The most frequent of [values]; ties go to the first in sort order.
fn most_common(values: Vec<String>) -> Option<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for v in &values {
        *counts.entry(v.clone()).or_insert(0) += 1;
    }
    if counts.is_empty() {
        return None;
    }
    let mut keys: Vec<&String> = counts.keys().collect();
    keys.sort();
    let mut best = keys[0].clone();
    for k in keys {
        if counts[k] > counts[&best] {
            best = k.clone();
        }
    }
    Some(best)
}

/// Folder names between the watched folder [roots] holding [path] and
/// the file, nearest first, then the watched folder's own name; just
/// the parent when no root holds it (Dart `_foldersBelow`).
fn folders_below(path: &str, roots: &[String]) -> Vec<String> {
    let parts = split_path(path);
    if parts.len() < 2 {
        return Vec::new();
    }
    let dirs = &parts[..parts.len() - 1];
    let mut best: Option<Vec<&str>> = None;
    for r in roots {
        let rp = split_path(r);
        if rp.len() > dirs.len() {
            continue;
        }
        if rp.iter().zip(dirs.iter()).all(|(a, b)| a == b) {
            if best.as_ref().is_none_or(|b| rp.len() > b.len()) {
                best = Some(rp);
            }
        }
    }
    match best {
        None => vec![dirs.last().copied().unwrap_or("").to_owned()],
        Some(best) => {
            let mut below: Vec<String> =
                dirs[best.len()..].iter().rev().map(|s| s.to_string()).collect();
            if let Some(last) = best.last() {
                below.push(last.to_string());
            }
            below
        }
    }
}

// ---------------------------------------------------------------------
// show_matcher.dart pure scoring (AniList lookup itself deferred)

/// The match cache key for a season (Dart `ShowMatcher.matchKey`).
pub fn match_key(show_key: &str, season: Option<i32>, season_name: Option<&str>) -> String {
    format!(
        "{}|{}|{}",
        show_key,
        season.map(|n| n.to_string()).unwrap_or_default(),
        normalize_series(season_name.unwrap_or(""))
    )
}

/// The match cache key for a movie (Dart `ShowMatcher._movieKey`).
pub fn movie_match_key(show_key: &str, movie_number: Option<i32>) -> String {
    format!(
        "{show_key}|movie|{}",
        movie_number.map(|n| n.to_string()).unwrap_or_default()
    )
}

/// What scoring needs of a candidate entry (Dart `AniListEntry`'s
/// `names`/`isMovie`/`isSeries`): the deferred AniList slice fills
/// these from its entries.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchCandidate {
    pub names: Vec<String>,
    pub is_movie: bool,
    pub is_series: bool,
}

/// The season number an entry's names carry (`Season 2`, `2nd Season`,
/// roman `II` last; `Part 2` is not one); None when none does
/// (Dart `seasonMarker`/`_seasonOf`).
pub fn season_marker(names: &[String]) -> Option<i32> {
    for n in names {
        if let Some(s) = season_of(&normalize_series(n)) {
            return Some(s);
        }
    }
    None
}

fn season_of(normalized: &str) -> Option<i32> {
    if let Some(m) = captures(
        &P_NORMALIZED_SEASON,
        normalized,
    ) {
        return group_int(&m, 1).or_else(|| group_int(&m, 2)).or_else(|| group_int(&m, 3));
    }
    let last = normalized.split(' ').last().unwrap_or("");
    match last {
        "ii" => Some(2),
        "iii" => Some(3),
        "iv" => Some(4),
        "v" => Some(5),
        "vi" => Some(6),
        _ => None,
    }
}

/// How alike two normalized titles are, 0..1 (Dart `titleSimilarity`).
pub fn title_similarity(a: &str, b: &str) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let ratio = short.len() as f64 / long.len() as f64;
    if long.starts_with(&format!("{short} ")) {
        return 0.8 + 0.2 * ratio;
    }
    if long.contains(&format!(" {short} ")) || long.ends_with(&format!(" {short}")) {
        return 0.6 + 0.2 * ratio;
    }
    // Dice over letter pairs, spaces ignored.
    let pairs = |s: &str| -> HashSet<String> {
        let t: String = s.chars().filter(|c| *c != ' ').collect();
        t.chars()
            .collect::<Vec<_>>()
            .windows(2)
            .map(|w| w.iter().collect::<String>())
            .collect()
    };
    let pa = pairs(a);
    let pb = pairs(b);
    if pa.is_empty() || pb.is_empty() {
        return 0.0;
    }
    let both = pa.intersection(&pb).count();
    2.0 * both as f64 / (pa.len() + pb.len()) as f64
}

/// Scores [candidate] as the answer for a show called [title]
/// (Dart `scoreMatch`); [rank]: its place in the search's own order.
pub fn score_match(
    candidate: &MatchCandidate,
    title: &str,
    season: Option<i32>,
    season_name: Option<&str>,
    movie: bool,
    rank: usize,
) -> f64 {
    let q = normalize_series(title);
    let full = match season_name {
        None => q.clone(),
        Some(name) => normalize_series(&format!("{title} {name}")),
    };
    let mut best = 0.0f64;
    for n in &candidate.names {
        let nn = normalize_series(n);
        let s = title_similarity(&nn, &q).max(title_similarity(&nn, &full));
        if s > best {
            best = s;
        }
    }
    let mut score = best;
    if let Some(name) = season_name {
        let sub = normalize_series(name);
        if candidate
            .names
            .iter()
            .any(|n| normalize_series(n).contains(&sub))
        {
            score += 0.25;
        }
    } else if !movie {
        let wanted = season.unwrap_or(1);
        match season_marker(&candidate.names) {
            Some(marker) if marker == wanted => score += 0.2,
            Some(_) => score -= 0.25,
            None if wanted > 1 => score -= 0.1,
            None => {}
        }
    }
    if movie {
        score += if candidate.is_movie { 0.15 } else { -0.25 };
    } else {
        score += if candidate.is_series {
            0.05
        } else if candidate.is_movie {
            -0.3
        } else {
            -0.1
        };
    }
    score - rank as f64 * 0.02
}

/// The best of [hits] for a show called [title], if any is good enough
/// (Dart `pickMatch`: strictly above 0.55).
pub fn pick_match<'a>(
    hits: &'a [MatchCandidate],
    title: &str,
    season: Option<i32>,
    season_name: Option<&str>,
    movie: bool,
) -> Option<&'a MatchCandidate> {
    let mut best: Option<&MatchCandidate> = None;
    let mut best_score = 0.55f64;
    for (i, hit) in hits.iter().enumerate() {
        let s = score_match(hit, title, season, season_name, movie, i);
        if s > best_score {
            best = Some(hit);
            best_score = s;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect_name(
        name: &str,
        series: &str,
        season: Option<i32>,
        episode: Option<i32>,
        group: Option<&str>,
        year: Option<i32>,
        extra: Option<&str>,
    ) {
        // Dart tests ran in their run year; pin 2026 like the fixtures.
        let p = parse_release_name_at(name, 2026);
        assert_eq!(p.series, series, "{name} -> {p:?}");
        assert_eq!(p.season, season, "{name} -> {p:?}");
        assert_eq!(p.episode, episode, "{name} -> {p:?}");
        assert_eq!(p.group.as_deref(), group, "{name} -> {p:?}");
        assert_eq!(p.year, year, "{name} -> {p:?}");
        assert_eq!(p.extra.as_deref(), extra, "{name} -> {p:?}");
    }

    // release_name_test.dart (anime group)
    #[test]
    fn anime_names() {
        expect_name(
            "[SubsPlease] Sousou no Frieren - 25 (1080p) [A1B2C3D4].mkv",
            "Sousou no Frieren", None, Some(25), Some("SubsPlease"), None, None,
        );
        assert_eq!(
            parse_release_name_at("[SubsPlease] Sousou no Frieren - 25 (1080p) [A1B2C3D4].mkv", 2026).label(),
            "E25"
        );
        expect_name(
            "[Erai-raws] Kusuriya no Hitorigoto 2nd Season - 04 [1080p][Multiple Subtitle].mkv",
            "Kusuriya no Hitorigoto", Some(2), Some(4), Some("Erai-raws"), None, None,
        );
        expect_name("One Piece - 1120 [1080p].mkv", "One Piece", None, Some(1120), None, None, None);
        expect_name("[Judas] Vinland Saga - S01E28.mkv", "Vinland Saga", Some(1), Some(28), Some("Judas"), None, None);
        expect_name("Mushoku Tensei S2 - 03v2 [1080p].mkv", "Mushoku Tensei", Some(2), Some(3), None, None, None);
        expect_name("[Group] Spy x Family Season 2 - 07 [720p].mkv", "Spy x Family", Some(2), Some(7), Some("Group"), None, None);
        expect_name("Cowboy Bebop - Episode 12.mkv", "Cowboy Bebop", None, Some(12), None, None, None);
        expect_name("Cowboy Bebop Ep.05.mkv", "Cowboy Bebop", None, Some(5), None, None, None);
        expect_name("Cowboy Bebop EP07.mkv", "Cowboy Bebop", None, Some(7), None, None, None);
        expect_name("[SubsPlease] 86 - 05 (1080p).mkv", "86", None, Some(5), Some("SubsPlease"), None, None);
        expect_name("Mob Psycho 100 - 03 [1080p].mkv", "Mob Psycho 100", None, Some(3), None, None, None);
        expect_name("Mob Psycho 100 III - 03.mkv", "Mob Psycho 100 III", None, Some(3), None, None, None);
        // batches keep the first episode
        expect_name("Show.S01E01-E02.1080p.WEB.mkv", "Show", Some(1), Some(1), None, None, None);
        expect_name("Show S01E05E06.mkv", "Show", Some(1), Some(5), None, None, None);
        expect_name("[Grp] Show - 01-02 [1080p].mkv", "Show", None, Some(1), Some("Grp"), None, None);
        expect_name("[Grp] Show - 01~12 [1080p].mkv", "Show", None, Some(1), Some("Grp"), None, None);
        expect_name("Show E01-E02.mkv", "Show", None, Some(1), None, None, None);
        // tags never become episodes
        expect_name("[Grp] Show [1080p][HEVC][ABCD1234].mkv", "Show", None, None, Some("Grp"), None, None);
        expect_name("Show (1920x1080 x264 AAC 5.1).mkv", "Show", None, None, None, None, None);
        expect_name("Show 1080p x265 10bit.mkv", "Show", None, None, None, None, None);
        expect_name("Show.720p.HDTV.x264-GRP.mkv", "Show", None, None, Some("GRP"), None, None);
    }

    #[test]
    fn extras_names() {
        expect_name("[Grp] Show - NCOP1 [1080p].mkv", "Show", None, None, Some("Grp"), None, Some("NCOP1"));
        expect_name("[Grp] Show - NCED [1080p].mkv", "Show", None, None, Some("Grp"), None, Some("NCED"));
        expect_name("[Grp] Show S2 NCOP 2 [BD 1080p].mkv", "Show", Some(2), None, Some("Grp"), None, Some("NCOP2"));
        expect_name("[Grp] Show - OVA [720p].mkv", "Show", None, None, Some("Grp"), None, Some("OVA"));
        expect_name("[Grp] Show OVA - 02 [720p].mkv", "Show", None, None, Some("Grp"), None, Some("OVA 2"));
        expect_name("Show - OAD 3.mkv", "Show", None, None, None, None, Some("OAD 3"));
        expect_name("Show - Special 1.mkv", "Show", None, None, None, None, Some("Special 1"));
        expect_name("Show - SP2.mkv", "Show", None, None, None, None, Some("SP2"));
        expect_name("Show - OP1 [1080p].mkv", "Show", None, None, None, None, Some("OP1"));
        expect_name("Show - ED.mkv", "Show", None, None, None, None, Some("ED"));
        expect_name("[Judas] Sword Art Online S3 - Opening 1.mkv", "Sword Art Online", Some(3), None, Some("Judas"), None, Some("OP1"));
        expect_name("[Judas] Sword Art Online S3 - Ending 2.mkv", "Sword Art Online", Some(3), None, Some("Judas"), None, Some("ED2"));
        expect_name("Show - Creditless Opening 2.mkv", "Show", None, None, None, None, Some("NCOP2"));
        expect_name("Show - PV 3.mkv", "Show", None, None, None, None, Some("PV3"));
        expect_name("Show - Menu 1.mkv", "Show", None, None, None, None, Some("Menu 1"));
        expect_name("Special Operations Unit - 04.mkv", "Special Operations Unit", None, Some(4), None, None, None);
        assert_eq!(
            parse_release_name_at("Show - Opening 1.mkv", 2026).kind(),
            ReleaseKind::Extra
        );
    }

    #[test]
    fn scene_and_movie_names() {
        expect_name("The.Expanse.S01E07.1080p.WEB.H264-GRP.mkv", "The Expanse", Some(1), Some(7), Some("GRP"), None, None);
        expect_name("Doctor.Who.2005.S02E03.720p.mkv", "Doctor Who", Some(2), Some(3), None, Some(2005), None);
        expect_name("Fargo (2014) - S03E01.mkv", "Fargo", Some(3), Some(1), None, Some(2014), None);
        expect_name("Friends 1x03 The One.avi", "Friends", Some(1), Some(3), None, None, None);
        expect_name("Show.S02.1080p.BluRay.x264-GRP.mkv", "Show", Some(2), None, Some("GRP"), None, None);
        expect_name("show.name.s01e02.mkv", "show name", Some(1), Some(2), None, None, None);
        expect_name("Movie.Title.2023.1080p.BluRay.x264.mkv", "Movie Title", None, None, None, Some(2023), None);
        expect_name("Movie Title (2019) [1080p].mkv", "Movie Title", None, None, None, Some(2019), None);
        expect_name("Blade.Runner.2049.2017.1080p.BluRay.mkv", "Blade Runner 2049", None, None, None, Some(2017), None);
        expect_name("Blade Runner 2049.mkv", "Blade Runner 2049", None, None, None, None, None);
        expect_name("1917.2019.1080p.WEB-DL.mkv", "1917", None, None, None, Some(2019), None);
        expect_name("Some.Movie.2021.1080p.WEB-DL.mkv", "Some Movie", None, None, None, Some(2021), None);
        expect_name("Spider-Man.2002.1080p.BluRay.mkv", "Spider-Man", None, None, None, Some(2002), None);
        let k = parse_release_name_at(
            "[Erai-raws] Kimetsu no Yaiba - Mugenjou Hen - Movie 01 [1080p CR WEBRip HEVC AAC][MultiSub][8E47462C].mkv",
            2026,
        );
        assert_eq!(k.series, "Kimetsu no Yaiba - Mugenjou Hen");
        assert!(k.movie);
        assert_eq!(k.movie_number, Some(1));
        assert_eq!(k.episode, None);
        assert_eq!(k.group.as_deref(), Some("Erai-raws"));
        assert_eq!(k.kind(), ReleaseKind::Movie);
        assert_eq!(k.label(), "Movie 1");
        for marker in ["movie 02", "THE MOVIE 02", "MoViE 02"] {
            let parsed = parse_release_name_at(&format!("Étoile - {marker}.mkv"), 2026);
            assert_eq!((parsed.series.as_str(), parsed.movie_number), ("Étoile", Some(2)));
        }
        let t = parse_release_name_at("Show - The Movie [BD].mkv", 2026);
        assert_eq!((t.series.as_str(), t.movie, t.movie_number), ("Show", true, None));
        let g = parse_release_name_at("Gekijouban Bleach Fade to Black.mkv", 2026);
        assert_eq!(
            (g.series.as_str(), g.movie, g.kind()),
            ("Bleach Fade to Black", true, ReleaseKind::Movie)
        );
        let s = parse_release_name_at("Some Movie (2019).mkv", 2026);
        assert_eq!(
            (s.series.as_str(), s.movie, s.year, s.kind()),
            ("Some Movie", false, Some(2019), ReleaseKind::Movie)
        );
    }

    #[test]
    fn unstructured_names() {
        expect_name("vid_2024_final.mp4", "vid 2024 final", None, None, None, None, None);
        expect_name("holiday video.mov", "holiday video", None, None, None, None, None);
        expect_name("Dr. Stone - 05.mkv", "Dr. Stone", None, Some(5), None, None, None);
        assert!(!parse_release_name_at("[Grp].mkv", 2026).series.is_empty());
        assert_eq!(parse_release_name_at("1080p.mkv", 2026).series, "1080p");
        assert_eq!(parse_release_name_at("", 2026).series, "");
        let p = parse_release_name_at("01.mkv", 2026);
        assert_eq!((p.series.as_str(), p.episode, p.kind()), ("", Some(1), ReleaseKind::Episode));
        assert_eq!(parse_release_name_at("Episode 07.mkv", 2026).series, "");
        assert_eq!(parse_release_name_at("2019.mkv", 2026).episode, None);
        assert_eq!(parse_release_name_at("vid.mp4", 2026).kind(), ReleaseKind::Other);
        let p = parse_release_name_at(
            "Sword Art Online (Season 3 - Alicization) - 05.mkv",
            2026,
        );
        assert_eq!(
            (p.series.as_str(), p.season, p.subtitle.as_deref(), p.episode),
            ("Sword Art Online", Some(3), Some("Alicization"), Some(5))
        );
    }

    #[test]
    fn folder_names() {
        let b = parse_folder_name("[Judas] Bleach 056-111 [BD 1080p][HEVC x265 10bit]");
        assert_eq!(
            (b.title.as_str(), b.first_episode, b.last_episode, b.group.as_deref(), b.season),
            ("Bleach", Some(56), Some(111), Some("Judas"), None)
        );
        let c = parse_folder_name("[Judas] Bleach 112-139 [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs]");
        assert_eq!((c.title.as_str(), c.first_episode, c.last_episode), ("Bleach", Some(112), Some(139)));
        let s = parse_folder_name("[Judas] Sword Art Online (Season 3 - Alicization) [BD 1080p][HEVC x265 10bit][Eng-Subs]");
        assert_eq!(
            (s.title.as_str(), s.season, s.subtitle.as_deref(), s.group.as_deref()),
            ("Sword Art Online", Some(3), Some("Alicization"), Some("Judas"))
        );
        assert_eq!(parse_folder_name("Season 2").season, Some(2));
        assert_eq!(parse_folder_name("Season 2").title, "");
        assert_eq!(parse_folder_name("S03").season, Some(3));
        assert!(parse_folder_name("Extras").extras);
        assert!(parse_folder_name("NCOP").extras);
        let y = parse_folder_name("Show (2019)");
        assert_eq!((y.title.as_str(), y.year), ("Show", Some(2019)));
        assert_eq!(parse_folder_name("Show 2nd Season").season, Some(2));
        assert_eq!(parse_folder_name("Show 2nd Season").title, "Show");
    }

    #[test]
    fn series_key_ignores_case_and_punctuation() {
        assert_eq!(
            parse_release_name_at("Re:Zero - 01.mkv", 2026).series_key(),
            parse_release_name_at("re zero - 02.mkv", 2026).series_key()
        );
        assert_eq!(
            parse_release_name_at("Frieren: Beyond Journey's End - 01.mkv", 2026).series_key(),
            "frieren beyond journeys end"
        );
    }

    // local_library_test.dart (the Binux folder)
    const ROOT: &str = "/lib/Binux";
    const BLEACH1: &str = "/lib/Binux/[Judas] Bleach 001-055 [BD 1080p][HEVC x265 10bit]";
    const BLEACH2: &str = "/lib/Binux/[Judas] Bleach 056-111 [BD 1080p][HEVC x265 10bit]";
    const BLEACH3: &str = "/lib/Binux/[Judas] Bleach 112-139 [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs]";
    const SAO: &str = "/lib/Binux/[Judas] Sword Art Online (Season 3 - Alicization) [BD 1080p][HEVC x265 10bit][Eng-Subs]";

    fn binux() -> Vec<String> {
        let mut v = vec![
            format!("{ROOT}/[Erai-raws] Kimetsu no Yaiba - Mugenjou Hen - Movie 01 [1080p CR WEBRip HEVC AAC][MultiSub][8E47462C].mkv")
        ];
        for junk in ["Amine", "App", "Audio", "Document", "Download", "Image", "Recent", "Video"] {
            v.push(format!("{BLEACH1}/{junk}#DfopghDGLvYAG.lnk"));
        }
        for n in [56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 108, 109, 110, 111] {
            v.push(format!("{BLEACH2}/[Judas] Bleach - {n:03}.mkv"));
        }
        for n in (112..=139).rev() {
            v.push(format!("{BLEACH3}/[Judas] Bleach - {n:03}.mkv"));
        }
        v.push(format!("{ROOT}/[Judas] Re.Zero - S04E17.mkv"));
        for n in 1..=24 {
            v.push(format!("{SAO}/[Judas] Sword Art Online S3 - {n:02}.mkv"));
        }
        for x in ["Ending 1", "Ending 2", "Opening 1", "Opening 2", "Opening 3"] {
            v.push(format!("{SAO}/[Judas] Sword Art Online S3 - {x}.mkv"));
        }
        v
    }

    fn group(paths: &[String]) -> LocalLibrary {
        let files: Vec<LocalFile> = paths
            .iter()
            .map(|p| LocalFile::new(p.clone(), 1 << 30, 0))
            .collect();
        group_local(&files, &[ROOT.to_owned()])
    }

    #[test]
    fn indexed_paths_match_first_file_in_grouped_order() {
        let mut paths = binux();
        paths.extend(["Show - 01.mkv", "Show - 01.mkv", "Show - Movie 2.mkv", "notes.mkv"]
            .map(|name| format!("{ROOT}/{name}")));
        let lib = group(&paths);
        let files = lib.files();
        for file in &files {
            let first = files.iter().copied().find(|e| e.path() == file.path()).unwrap();
            assert!(std::ptr::eq(lib.by_path(file.path()).unwrap(), first));
            let owner = lib.shows().iter().find(|s| s.files().contains(file));
            assert_eq!(lib.show_for_path(file.path()), owner);
            let next = next_after_path(&lib, file.path());
            assert_eq!(lib.next_episode_path(file.path()), next.as_ref().map(|n| n.episode.path()));
        }
        assert!(lib.by_path("missing").is_none());
        assert!(LocalLibrary::empty().by_path(files[0].path()).is_none());
    }

    #[test]
    fn binux_grouping() {
        let lib = group(&binux());
        let titles: Vec<&str> = lib.shows.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["Bleach", "Re.Zero", "Sword Art Online"]);
        assert_eq!(lib.movies.len(), 1);
        assert_eq!(
            (lib.movies[0].title.as_str(), lib.movies[0].label().as_str()),
            ("Kimetsu no Yaiba - Mugenjou Hen", "Movie 1")
        );
        assert!(lib.other.is_empty());
        assert_eq!(lib.ignored, 8);
    }

    #[test]
    fn binux_bleach_next_and_gaps() {
        let lib = group(&binux());
        let bleach = lib.show("bleach").expect("bleach");
        assert_eq!(bleach.folders, [BLEACH2, BLEACH3]);
        assert_eq!(bleach.group.as_deref(), Some("Judas"));
        let run = &bleach.seasons[0];
        assert!(run.absolute());
        assert_eq!(run.number, None);
        let eps: Vec<i32> = run.distinct().iter().filter_map(|e| e.episode).collect();
        let mut want: Vec<i32> = (56..=65).collect();
        want.extend(108..=139);
        assert_eq!(eps, want);
        assert_eq!(
            run.gaps,
            [
                EpisodeGap { first: 1, last: 55 },
                EpisodeGap { first: 66, last: 107 }
            ]
        );
        assert_eq!(bleach.episode_count(), 42);
        assert_eq!(run.episodes[0].label(), "E56");
        assert_eq!(run.episodes[0].key(), "bleach|s|e56");

        let start = bleach.next_after(None).expect("start");
        assert_eq!(start.episode.episode, Some(56));
        assert_eq!(start.skipped, Some(EpisodeGap { first: 1, last: 55 }));
        let at65 = run.episodes.iter().find(|e| e.episode == Some(65)).unwrap();
        let skip = bleach.next_after(Some(&at65.key())).expect("skip");
        assert_eq!(skip.episode.episode, Some(108));
        assert_eq!(skip.skipped.map(|g| g.label()), Some("66–107".to_owned()));
        let at111 = run.episodes.iter().find(|e| e.episode == Some(111)).unwrap();
        let after111 = bleach.next_after(Some(&at111.key())).expect("112");
        assert_eq!(after111.episode.episode, Some(112));
        assert_eq!(after111.skipped, None);
        assert!(bleach.next_after(Some("bleach|s|e139")).is_none());
        assert_eq!(
            bleach.next_after(Some("bleach|s|e70")).expect("gone").episode.episode,
            Some(108)
        );
    }

    #[test]
    fn binux_sao_and_rezero() {
        let lib = group(&binux());
        let s = lib.show("sword art online").expect("sao");
        let season = &s.seasons[0];
        assert_eq!(
            (season.number, season.name.as_deref(), season.title().as_str()),
            (Some(3), Some("Alicization"), "Season 3 · Alicization")
        );
        let eps: Vec<i32> = season.distinct().iter().filter_map(|e| e.episode).collect();
        assert_eq!(eps, (1..=24).collect::<Vec<i32>>());
        assert!(season.gaps.is_empty());
        let labels: Vec<String> = s.extras.iter().map(|e| e.label()).collect();
        assert_eq!(labels, ["OP1", "OP2", "OP3", "ED1", "ED2"]);
        assert!(s.extras.iter().all(|e| e.kind == LocalKind::Extra && e.season == Some(3)));
        assert_eq!(season.episodes[0].label(), "S03E01");
        let first = s.next_after(None).expect("first");
        assert_eq!((first.episode.episode, first.skipped), (Some(1), None));

        let re = lib.show("re zero").expect("re");
        let s4 = &re.seasons[0];
        assert_eq!(s4.number, Some(4));
        assert_eq!(s4.distinct()[0].episode, Some(17));
        assert_eq!(s4.gaps, [EpisodeGap { first: 1, last: 16 }]);
        assert_eq!(re.folders, [ROOT]);
    }

    #[test]
    fn grouping_is_deterministic() {
        let dump = |l: &LocalLibrary| -> String {
            let mut out = String::new();
            for s in &l.shows {
                out.push_str(&format!(
                    "{}:{}\n",
                    s.key,
                    s.files().iter().map(|e| e.path()).collect::<Vec<_>>().join(",")
                ));
            }
            for m in &l.movies {
                out.push_str(&format!("{}\n", m.path()));
            }
            out
        };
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
    fn scan_threads_share_compiled_release_patterns() {
        let worker = std::thread::spawn(|| {
            assert_eq!(parse_release_name("Example S02E03.mkv").episode, Some(3));
            LazyLock::force(&P_SXE)
        });
        assert!(std::ptr::eq(worker.join().unwrap(), LazyLock::force(&P_SXE)));
    }

    #[test]
    fn folder_cache_respects_ancestry_and_watched_root_changes() {
        let files: Vec<_> = ["Blue/Season 2/01", "Green/Season 2/01", "Blue/Season 2/02"]
            .iter().map(|p| LocalFile::new(format!("{ROOT}/{p}.mkv"), 1, 0)).collect();
        for roots in [vec![ROOT.to_owned()], vec![format!("{ROOT}/Blue/Season 2")]] {
            let library = group_local(&files, &roots);
            for file in &files {
                assert_eq!(library.by_path(&file.path), Some(&read_local_file(file, &roots)));
            }
        }
    }

    #[test]
    fn folder_hints() {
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
        let f = lib.show("frieren").expect("frieren");
        let numbers: Vec<Option<i32>> = f.seasons.iter().map(|s| s.number).collect();
        assert_eq!(numbers, [None, Some(2)]);
        let eps: Vec<i32> = f
            .season(Some(2))
            .expect("s2")
            .distinct()
            .iter()
            .filter_map(|e| e.episode)
            .collect();
        assert_eq!(eps, [1, 2]);
        assert_eq!(f.extras.len(), 1);
        assert_eq!(f.extras[0].extra.as_deref(), Some("Creditless Opening"));
        assert_eq!(
            lib.show("show").expect("show").seasons[0].gaps,
            [EpisodeGap { first: 3, last: 12 }]
        );
        let names: Vec<&str> = lib.other.iter().map(|e| e.name()).collect();
        assert_eq!(names, ["[A] Lonely - OVA.mkv", "clip.mp4"]);
    }

    #[test]
    fn copies_share_key_newest_name_first() {
        let lib = group(&[
            format!("{ROOT}/a/[A] Show - 01.mkv"),
            format!("{ROOT}/a/[A] Show - 01v2.mkv"),
            format!("{ROOT}/a/[A] Show - 02.mkv"),
        ]);
        let s = &lib.shows[0].seasons[0];
        let names: Vec<&str> = s.episodes.iter().map(|e| e.name()).collect();
        assert_eq!(names, ["[A] Show - 01v2.mkv", "[A] Show - 01.mkv", "[A] Show - 02.mkv"]);
        let distinct: Vec<&str> = s.distinct().iter().map(|e| e.name()).collect();
        assert_eq!(distinct, ["[A] Show - 01v2.mkv", "[A] Show - 02.mkv"]);
        assert_eq!(s.episodes[0].key(), s.episodes[1].key());
        let path = |i: usize| s.episodes[i].path();
        assert_eq!(lib.next_episode_path(path(0)), Some(path(2)));
        assert_eq!(lib.next_episode_path(path(1)), Some(path(2)));
        assert_eq!(lib.previous_episode_path(path(2)), Some(path(0)));
        assert_eq!(lib.previous_episode_path(path(0)), None);
        assert_eq!(lib.next_episode_path(path(2)), None);
    }

    // queue_logic_test.dart LocalNextFinder cases (pure core)
    #[test]
    fn next_after_path_cases() {
        let dir = "/lib/Bleach";
        let ep = |n: i32| format!("{dir}/[Judas] Bleach - {n:03}.mkv");
        let files: Vec<LocalFile> = [63, 64, 65, 108, 109]
            .iter()
            .map(|n| LocalFile::new(ep(*n), 1 << 30, 0))
            .collect();
        let lib = group_local(&files, &["/lib".to_owned()]);
        let n64 = next_after_path(&lib, &ep(64)).expect("65");
        assert_eq!(n64.episode.path(), ep(65));
        assert_eq!(n64.skipped, None);
        let n65 = next_after_path(&lib, &ep(65)).expect("108");
        assert_eq!(n65.episode.path(), ep(108));
        assert_eq!(n65.skipped.map(|g| g.label()), Some("66–107".to_owned()));
        assert!(next_after_path(&lib, &ep(109)).is_none());
        assert!(next_after_path(&lib, &format!("{dir}/notes.mkv")).is_none());
    }

    #[test]
    fn matcher_pure_scoring() {
        // match keys (show_matcher.dart matchKey/_movieKey)
        assert_eq!(match_key("bleach", None, None), "bleach||");
        assert_eq!(match_key("sao", Some(3), Some("Alicization")), "sao|3|alicization");
        assert_eq!(movie_match_key("bleach", Some(2)), "bleach|movie|2");
        // season markers
        assert_eq!(season_marker(&["Show Season 2".into()]), Some(2));
        assert_eq!(season_marker(&["Show 2nd Season".into()]), Some(2));
        assert_eq!(season_marker(&["Show II".into()]), Some(2));
        assert_eq!(season_marker(&["Show Part 2".into()]), None);
        // similarity: exact, prefix, contained, unrelated
        assert_eq!(title_similarity("bleach", "bleach"), 1.0);
        assert!(title_similarity("bleach", "bleach movie") > 0.8);
        assert_eq!(title_similarity("", "bleach"), 0.0);
        assert!(title_similarity("bleach", "naruto") < 0.5);
        // scoring: exact series wins; wrong-season marker penalized;
        // a movie candidate for a series query loses.
        let series = MatchCandidate {
            names: vec!["Bleach".into(), "ブリーチ".into()],
            is_movie: false,
            is_series: true,
        };
        let s2 = MatchCandidate {
            names: vec!["Bleach Season 2".into()],
            is_movie: false,
            is_series: true,
        };
        let mov = MatchCandidate {
            names: vec!["Bleach".into()],
            is_movie: true,
            is_series: false,
        };
        let hits = vec![s2.clone(), mov.clone(), series.clone()];
        let picked = pick_match(&hits, "Bleach", Some(1), None, false);
        assert_eq!(picked, Some(&series));
        let picked2 = pick_match(&hits, "Bleach", Some(2), None, false);
        assert_eq!(picked2, Some(&s2));
        // nothing good enough
        let junk = vec![MatchCandidate {
            names: vec!["Completely Different".into()],
            is_movie: false,
            is_series: true,
        }];
        assert!(pick_match(&junk, "Bleach", None, None, false).is_none());
        // movie query prefers the movie entry
        let picked_m = pick_match(&hits, "Bleach", None, None, true);
        assert_eq!(picked_m, Some(&mov));
    }
}
