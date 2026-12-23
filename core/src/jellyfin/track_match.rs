//! Carrying the viewer's audio/subtitle choice from one episode to
//! the next (port of Dart
//! `packages/core/lib/src/jellyfin/track_match.dart`). Pure
//! functions, no I/O. Stream indices are not compared: they shift
//! between releases.

use std::collections::HashSet;

use super::models::{MediaStream, StreamType};

/// The traits of a chosen track that are compared against the next
/// episode's tracks (track_match.dart:10-37).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TrackPreference {
    pub stream_type: StreamType,
    pub language: Option<String>,
    pub title: Option<String>,
    pub codec: Option<String>,
    pub channels: Option<i64>,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
    /// 0-based position among same-type, same-language candidates when
    /// several tracks share every trait (e.g. two untitled "English ·
    /// VobSub" streams); breaks the otherwise-arbitrary first-index tie.
    pub ordinal: Option<u32>,
}

impl TrackPreference {
    pub fn from_stream(s: &MediaStream) -> Self {
        Self {
            stream_type: s.stream_type,
            language: s.language.clone(),
            title: s.title.clone(),
            codec: s.codec.clone(),
            channels: s.channels,
            is_forced: s.is_forced,
            is_hearing_impaired: s.is_hearing_impaired,
            ordinal: None,
        }
    }
}

/// Score tuple compared lexicographically (track_match.dart:59-69):
/// title similarity, forced, hearing-impaired, codec, channel
/// closeness, default, lowest index.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Score {
    title: f64,
    forced: i64,
    hearing_impaired: i64,
    codec: i64,
    channels: i64,
    ordinal: i64,
    is_default: i64,
    neg_index: i64,
}

fn compare(a: &Score, b: &Score) -> std::cmp::Ordering {
    a.title
        .partial_cmp(&b.title)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then(a.forced.cmp(&b.forced))
        .then(a.hearing_impaired.cmp(&b.hearing_impaired))
        .then(a.codec.cmp(&b.codec))
        .then(a.channels.cmp(&b.channels))
        .then(a.ordinal.cmp(&b.ordinal))
        .then(a.is_default.cmp(&b.is_default))
        .then(a.neg_index.cmp(&b.neg_index))
}

/// Picks the track in [candidates] that best matches [preference]
/// (track_match.dart:50-81): same type and same language is required
/// (ISO 639-1/639-2 codes equated, missing/"und" only matches
/// missing/"und"); then most similar title, same forced /
/// hearing-impaired flags, same codec, closest channel count, the
/// default stream, then the lowest index. `None` when no candidate
/// has the language: the caller keeps the server/player default.
pub fn match_track<'a>(preference: &TrackPreference, candidates: &'a [MediaStream]) -> Option<&'a MediaStream> {
    let lang = normalize_language(preference.language.as_deref());
    let pool: Vec<&MediaStream> = candidates
        .iter()
        .filter(|s| s.stream_type == preference.stream_type && normalize_language(s.language.as_deref()) == lang)
        .collect();
    if pool.is_empty() {
        return None;
    }
    let pref_tokens = title_tokens(preference.title.as_deref());
    let pref_title = norm_title(preference.title.as_deref());

    let score = |s: &MediaStream, pos: usize| Score {
        title: if norm_title(s.title.as_deref()) == pref_title {
            2.0
        } else {
            jaccard(&pref_tokens, &title_tokens(s.title.as_deref()))
        },
        forced: i64::from(s.is_forced == preference.is_forced),
        hearing_impaired: i64::from(s.is_hearing_impaired == preference.is_hearing_impaired),
        codec: i64::from(eq_ignore_case(s.codec.as_deref(), preference.codec.as_deref())),
        channels: match (preference.channels, s.channels) {
            (Some(want), Some(got)) => -(got - want).abs(),
            _ => 0,
        },
        ordinal: i64::from(preference.ordinal == Some(pos as u32)),
        is_default: i64::from(s.is_default),
        neg_index: -s.index,
    };

    let mut best: Option<&MediaStream> = None;
    let mut best_score: Option<Score> = None;
    for (pos, s) in pool.into_iter().enumerate() {
        let sc = score(s, pos);
        if best_score.is_none_or(|bs| compare(&sc, &bs) == std::cmp::Ordering::Greater) {
            best = Some(s);
            best_score = Some(sc);
        }
    }
    best
}

/// Result of [`match_tracks`]. Indices are Jellyfin stream indices.
/// `subtitle_stream_index` is -1 for "subtitles off"; `None` in
/// either field means no match (use the default)
/// (track_match.dart:83-93).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TrackSelection {
    pub audio_stream_index: Option<i64>,
    pub subtitle_stream_index: Option<i64>,
}

/// Carries a whole choice over: [audio] and [subtitle] are the tracks
/// picked on the previous episode (`None` = nothing picked, keep
/// defaults); [subtitles_off] means the viewer turned subtitles off,
/// which carries over as -1 (track_match.dart:99-113).
pub fn match_tracks(
    audio: Option<&MediaStream>,
    subtitle: Option<&MediaStream>,
    subtitles_off: bool,
    streams: &[MediaStream],
) -> TrackSelection {
    TrackSelection {
        audio_stream_index: audio
            .and_then(|a| match_track(&TrackPreference::from_stream(a), streams))
            .map(|s| s.index),
        subtitle_stream_index: if subtitles_off {
            Some(-1)
        } else {
            subtitle
                .and_then(|s| match_track(&TrackPreference::from_stream(s), streams))
                .map(|s| s.index)
        },
    }
}

const ISO1_TO_2: &[(&str, &str)] = &[
    ("en", "eng"), ("ja", "jpn"), ("de", "deu"), ("fr", "fra"), ("es", "spa"),
    ("it", "ita"), ("pt", "por"), ("ru", "rus"), ("zh", "zho"), ("ko", "kor"),
    ("ar", "ara"), ("nl", "nld"), ("pl", "pol"), ("sv", "swe"), ("no", "nor"),
    ("nb", "nob"), ("da", "dan"), ("fi", "fin"), ("cs", "ces"), ("sk", "slk"),
    ("hu", "hun"), ("ro", "ron"), ("el", "ell"), ("tr", "tur"), ("he", "heb"),
    ("hi", "hin"), ("th", "tha"), ("vi", "vie"), ("id", "ind"), ("ms", "msa"),
    ("uk", "ukr"), ("bg", "bul"), ("hr", "hrv"), ("sr", "srp"), ("fa", "fas"),
    ("ca", "cat"),
];

/// ISO 639-2/B (bibliographic) -> 639-2/T, which Jellyfin mostly
/// reports (track_match.dart:124-130).
const B_TO_T: &[(&str, &str)] = &[
    ("ger", "deu"), ("fre", "fra"), ("chi", "zho"), ("dut", "nld"), ("cze", "ces"),
    ("slo", "slk"), ("gre", "ell"), ("rum", "ron"), ("per", "fas"), ("may", "msa"),
    ("baq", "eus"), ("arm", "hye"), ("geo", "kat"), ("ice", "isl"), ("mac", "mkd"),
    ("alb", "sqi"), ("bur", "mya"), ("wel", "cym"), ("tib", "bod"),
];

fn table_lookup<'a>(table: &[(&'a str, &'a str)], key: &'a str) -> &'a str {
    table
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| *v)
        .unwrap_or(key)
}

/// Lower-case ISO 639-2/T code, or `None` for none / "und"
/// (track_match.dart:133-141).
pub fn normalize_language(language: Option<&str>) -> Option<String> {
    let language = language?;
    let mut l = language.trim().to_lowercase();
    if let Some(dash) = l.find(['-', '_']) {
        if dash > 0 {
            l.truncate(dash); // "en-US" -> "en"
        }
    }
    if l.is_empty() || matches!(l.as_str(), "und" | "unk" | "mis" | "zxx") {
        return None;
    }
    let l = table_lookup(ISO1_TO_2, &l).to_owned();
    Some(table_lookup(B_TO_T, &l).to_owned())
}

const STOP_WORDS: &[&str] = &["and", "the", "of", "a"];

fn norm_title(t: Option<&str>) -> String {
    title_tokens(t).join(" ")
}

/// Dart: lowercase, split on `[^a-z0-9À-￿]+`, drop empties and
/// stop words, singularise words longer than 3 chars ending in `s`
/// (track_match.dart:147-155).
fn title_tokens(title: Option<&str>) -> Vec<String> {
    let Some(title) = title else { return Vec::new() };
    let lower = title.to_lowercase();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let flush = |current: &mut String, tokens: &mut Vec<String>| {
        if current.is_empty() {
            return;
        }
        let word = std::mem::take(current);
        if STOP_WORDS.contains(&word.as_str()) {
            return;
        }
        if word.chars().count() > 3 && word.ends_with('s') {
            tokens.push(word[..word.len() - 1].to_owned());
        } else {
            tokens.push(word);
        }
    };
    for ch in lower.chars() {
        let word_char = ch.is_ascii_lowercase()
            || ch.is_ascii_digit()
            || ('\u{00c0}'..='\u{ffff}').contains(&ch);
        if word_char {
            current.push(ch);
        } else {
            flush(&mut current, &mut tokens);
        }
    }
    flush(&mut current, &mut tokens);
    tokens
}

fn jaccard(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let sa: HashSet<&str> = a.iter().map(String::as_str).collect();
    let sb: HashSet<&str> = b.iter().map(String::as_str).collect();
    let inter = sa.intersection(&sb).count();
    let union = sa.union(&sb).count();
    inter as f64 / union as f64
}

fn eq_ignore_case(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.to_lowercase() == b.to_lowercase(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(i: i64, lang: Option<&str>, title: Option<&str>, codec: &str, ch: i64, def: bool) -> MediaStream {
        MediaStream {
            index: i,
            stream_type: StreamType::Audio,
            language: lang.map(str::to_owned),
            title: title.map(str::to_owned),
            codec: Some(codec.to_owned()),
            channels: Some(ch),
            is_default: def,
            ..MediaStream::default()
        }
    }

    fn sub(
        i: i64,
        lang: Option<&str>,
        title: Option<&str>,
        codec: &str,
        forced: bool,
        def: bool,
        hi: bool,
    ) -> MediaStream {
        MediaStream {
            index: i,
            stream_type: StreamType::Subtitle,
            language: lang.map(str::to_owned),
            title: title.map(str::to_owned),
            codec: Some(codec.to_owned()),
            is_forced: forced,
            is_default: def,
            is_hearing_impaired: hi,
            ..MediaStream::default()
        }
    }

    fn at(streams: &[MediaStream], i: i64) -> &MediaStream {
        streams.iter().find(|s| s.index == i).unwrap()
    }

    /// Synthetic e6 streams in the captured fixture's shape
    /// (jellyfin_track_match_test.dart:24-29 uses the real
    /// bs_episodes.json; the indices/titles asserted there are
    /// reproduced here): 1 jpn audio, 2 eng audio, 3 eng "Full
    /// Subtitles", 4 eng "Signs & Songs", 5 eng CC, 7 deu, 10 fra.
    fn e6() -> Vec<MediaStream> {
        vec![
            MediaStream {
                index: 0,
                stream_type: StreamType::Video,
                codec: Some("h264".to_owned()),
                ..MediaStream::default()
            },
            audio(1, Some("jpn"), Some("Japanese"), "eac3", 2, true),
            audio(2, Some("eng"), Some("English"), "eac3", 2, false),
            sub(3, Some("eng"), Some("Full Subtitles"), "ass", false, true, false),
            sub(4, Some("eng"), Some("Signs & Songs"), "ass", true, false, false),
            sub(5, Some("eng"), Some("English (CC)"), "subrip", false, false, true),
            sub(7, Some("deu"), Some("German"), "ass", false, false, false),
            sub(10, Some("fra"), Some("French"), "ass", false, false, false),
        ]
    }

    fn e7_same() -> Vec<MediaStream> {
        e6()
    }

    #[test]
    fn duplicate_identical_tracks_use_the_saved_ordinal() {
        // Two untitled "English · VobSub" streams with identical traits:
        // a saved second-pick must not collapse back to the first.
        let dup = vec![
            sub(3, Some("eng"), None, "dvd_subtitle", false, false, false),
            sub(4, Some("eng"), None, "dvd_subtitle", false, false, false),
        ];
        let mut pref = TrackPreference::from_stream(&dup[1]);
        assert_eq!(match_track(&pref, &dup).unwrap().index, 3, "no ordinal: first");
        pref.ordinal = Some(1);
        assert_eq!(match_track(&pref, &dup).unwrap().index,4, "ordinal 1 picks second");
        pref.ordinal = Some(0);
        assert_eq!(match_track(&pref, &dup).unwrap().index, 3, "ordinal 0 picks first");
        pref.ordinal = Some(7);
        assert_eq!(match_track(&pref, &dup).unwrap().index, 3, "missing ordinal falls back");
    }

    #[test]
    fn captured_episodes_each_track_carries_over() {
        // jellyfin_track_match_test.dart:32-52 (same-release lists).
        let e6 = e6();
        let e7 = e7_same();
        for s in e6.iter().filter(|s| s.stream_type != StreamType::Video) {
            assert_eq!(
                match_track(&TrackPreference::from_stream(s), &e7).unwrap().index,
                s.index,
                "stream {s:?}"
            );
        }
        let r = match_tracks(Some(at(&e6, 1)), Some(at(&e6, 4)), false, &e7);
        assert_eq!((r.audio_stream_index, r.subtitle_stream_index), (Some(1), Some(4)));
        let r = match_tracks(Some(at(&e6, 2)), None, true, &e7);
        assert_eq!((r.audio_stream_index, r.subtitle_stream_index), (Some(2), Some(-1)));
        let r = match_tracks(None, None, false, &e7);
        assert_eq!((r.audio_stream_index, r.subtitle_stream_index), (None, None));
    }

    /// The other-group release (jellyfin_track_match_test.dart:57-68).
    fn next_release() -> Vec<MediaStream> {
        vec![
            MediaStream {
                index: 0,
                stream_type: StreamType::Video,
                codec: Some("hevc".to_owned()),
                ..MediaStream::default()
            },
            audio(1, Some("ja"), None, "aac", 2, true),
            audio(2, Some("en"), Some("English 5.1"), "eac3", 6, false),
            audio(3, Some("en"), Some("English Stereo"), "aac", 2, false),
            sub(4, Some("eng"), Some("Signs & Songs"), "ass", true, false, false),
            sub(5, Some("eng"), Some("Full"), "ass", false, true, false),
            sub(6, Some("eng"), Some("Full [SDH]"), "subrip", false, false, true),
            sub(7, Some("ger"), Some("Vollständig"), "ass", false, false, false),
            sub(8, Some("spa"), Some("Español (España)"), "ass", false, false, false),
            sub(9, Some("spa"), Some("Español (Latinoamérica)"), "ass", false, false, false),
        ]
    }

    #[test]
    fn different_release_matching() {
        // jellyfin_track_match_test.dart:70-116.
        let e6 = e6();
        let next = next_release();
        let pick = |i: i64| match_track(&TrackPreference::from_stream(at(&e6, i)), &next).unwrap().index;
        assert_eq!(pick(3), 5, "Full Subtitles -> \"Full\", not \"Signs & Songs\"");
        assert_eq!(pick(4), 4, "Signs -> \"Signs & Songs\"");
        assert_eq!(pick(5), 6, "CC (hearing impaired, subrip) -> SDH");
        assert_eq!(pick(1), 1, "jpn -> ja");
        assert_eq!(pick(7), 7, "deu -> ger");
        assert_eq!(
            match_track(&TrackPreference::from_stream(at(&e6, 10)), &next),
            None,
            "fra: none"
        );
        let regional = TrackPreference {
            stream_type: StreamType::Subtitle,
            language: Some("spa".to_owned()),
            title: Some("Spanish (Latin America) Latinoamérica".to_owned()),
            ..TrackPreference::default()
        };
        assert_eq!(match_track(&regional, &next).unwrap().index, 9);
        assert_eq!(pick(2), 3, "\"English\" eac3 stereo -> English Stereo");
        // Same titles: codec beats channel count.
        let same = vec![
            audio(1, Some("eng"), Some("English"), "aac", 2, false),
            audio(2, Some("eng"), Some("English"), "eac3", 6, false),
        ];
        assert_eq!(pick_from(at(&e6, 2), &same), 2);
        // No codec match: closest channel count.
        let opus2 = TrackPreference {
            stream_type: StreamType::Audio,
            language: Some("eng".to_owned()),
            codec: Some("opus".to_owned()),
            channels: Some(2),
            ..TrackPreference::default()
        };
        assert_eq!(match_track(&opus2, &next).unwrap().index, 3);
        let opus8 = TrackPreference {
            channels: Some(8),
            ..opus2.clone()
        };
        assert_eq!(match_track(&opus8, &next).unwrap().index, 2);
        // Type is respected.
        let wrong_type = TrackPreference {
            stream_type: StreamType::Audio,
            language: Some("spa".to_owned()),
            ..TrackPreference::default()
        };
        assert_eq!(match_track(&wrong_type, &next), None);
    }

    fn pick_from(stream: &MediaStream, candidates: &[MediaStream]) -> i64 {
        match_track(&TrackPreference::from_stream(stream), candidates).unwrap().index
    }

    #[test]
    fn normalize_language_cases() {
        // jellyfin_track_match_test.dart:118-125,127-130.
        assert_eq!(normalize_language(Some("en")).as_deref(), Some("eng"));
        assert_eq!(normalize_language(Some("en-US")).as_deref(), Some("eng"));
        assert_eq!(normalize_language(Some("FRE")).as_deref(), Some("fra"));
        assert_eq!(normalize_language(Some("und")), None);
        assert_eq!(normalize_language(Some("")), None);
        assert_eq!(normalize_language(Some("tlh")).as_deref(), Some("tlh"));
        assert_eq!(normalize_language(None), None);

        let streams = vec![
            audio(1, None, None, "aac", 2, false),
            audio(2, Some("eng"), None, "aac", 2, false),
        ];
        let und = TrackPreference {
            stream_type: StreamType::Audio,
            language: Some("und".to_owned()),
            ..TrackPreference::default()
        };
        assert_eq!(match_track(&und, &streams).unwrap().index, 1);
    }
}
