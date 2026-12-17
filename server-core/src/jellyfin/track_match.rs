// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/jellyfin/track_match.rs
//! Carrying the viewer's audio/subtitle choice from one episode to the
//! next. Pure functions, no I/O.
//!
//! Port of `packages/core/lib/src/jellyfin/track_match.dart`.
//!
//! Types come from `crate::jellyfin::models`: [`JellyfinMediaStream`] carries
//! `index: i64`, `stream_type: JellyfinStreamType`, `language`/`title`/`codec`
//! and `channels: Option<i64>`, plus the default/forced/hearing-impaired
//! flags; `stream_type` corresponds to Dart's `type` field (a Rust keyword).

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;

use crate::jellyfin::models::{JellyfinMediaStream, JellyfinStreamType};

/// The traits of a chosen track that are compared against the next
/// episode's tracks. Stream indices are not compared: they shift between
/// releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackPreference {
    /// Stream type to match (`type` in Dart).
    pub stream_type: JellyfinStreamType,
    /// Language code as carried by Jellyfin (normalised while matching).
    pub language: Option<String>,
    /// Track title, if any.
    pub title: Option<String>,
    /// Track codec, compared case-insensitively.
    pub codec: Option<String>,
    /// Channel count, if any.
    pub channels: Option<i64>,
    /// Forced subtitle flag.
    pub is_forced: bool,
    /// Hearing-impaired / SDH flag.
    pub is_hearing_impaired: bool,
}

impl TrackPreference {
    /// Builds a preference from a Jellyfin media stream, mirroring Dart's
    /// `TrackPreference.fromStream`.
    pub fn from_stream(stream: &JellyfinMediaStream) -> Self {
        Self {
            stream_type: stream.stream_type,
            language: stream.language.clone(),
            title: stream.title.clone(),
            codec: stream.codec.clone(),
            channels: stream.channels,
            is_forced: stream.is_forced,
            is_hearing_impaired: stream.is_hearing_impaired,
        }
    }
}

/// Picks the track in `candidates` that best matches `preference`:
///
/// 1. same type and same language (required; ISO 639-1/639-2 codes are
///    equated, so "en" = "eng" and "ger" = "deu"; a missing or "und"
///    language only matches another missing/"und" one);
/// 2. most similar title (exact match first, then shared words, so "Full
///    Subtitles" keeps "Full" over "Signs & Songs");
/// 3. same forced / hearing-impaired flags;
/// 4. same codec, then the closest channel count;
/// 5. the stream marked default, then the lowest index.
///
/// Returns `None` when no candidate has the language: the caller then keeps
/// the server/player default.
pub fn match_track<'a>(
    preference: &TrackPreference,
    candidates: &'a [JellyfinMediaStream],
) -> Option<&'a JellyfinMediaStream> {
    let language = normalize_language(preference.language.as_deref());
    let pref_tokens = title_tokens(preference.title.as_deref());
    let pref_title = pref_tokens.join(" ");

    let mut best: Option<&'a JellyfinMediaStream> = None;
    let mut best_score: Option<MatchScore> = None;

    for stream in candidates {
        if stream.stream_type != preference.stream_type {
            continue;
        }
        if normalize_language(stream.language.as_deref()) != language {
            continue;
        }
        let candidate_tokens = title_tokens(stream.title.as_deref());
        let candidate_title = candidate_tokens.join(" ");
        let title_score = if candidate_title == pref_title {
            2.0
        } else {
            jaccard(&pref_tokens, &candidate_tokens)
        };
        let channels = match (preference.channels, stream.channels) {
            (Some(pref), Some(candidate)) => {
                let distance = (i128::from(candidate) - i128::from(pref)).abs();
                -i64::try_from(distance).unwrap_or(i64::MAX)
            }
            _ => 0,
        };
        let score = MatchScore {
            title: title_score,
            forced: (stream.is_forced == preference.is_forced) as i64,
            hearing_impaired: (stream.is_hearing_impaired == preference.is_hearing_impaired) as i64,
            codec: codec_eq(stream.codec.as_deref(), preference.codec.as_deref()) as i64,
            channels,
            default: stream.is_default as i64,
            negative_index: stream.index.saturating_neg(),
        };
        let better = match best_score {
            None => true,
            Some(ref current) => score.compare(current) == Ordering::Greater,
        };
        if better {
            best = Some(stream);
            best_score = Some(score);
        }
    }
    best
}

/// Result of [`match_tracks`]. Indices are Jellyfin stream indices (also
/// what progress reports carry). `subtitle_stream_index` is `-1` for
/// "subtitles off"; `None` in either field means no match (use the default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackSelection {
    /// Matching audio stream index, if any.
    pub audio_stream_index: Option<i64>,
    /// Matching subtitle stream index, or `Some(-1)` when subtitles are off.
    pub subtitle_stream_index: Option<i64>,
}

impl fmt::Display for TrackSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "TrackSelection(audio: {}, subtitle: {})",
            option_text(self.audio_stream_index),
            option_text(self.subtitle_stream_index)
        )
    }
}

fn option_text(value: Option<i64>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "null".to_string(),
    }
}

/// Carries a whole choice over: `audio` and `subtitle` are the tracks picked
/// on the previous episode (`None` = nothing picked, keep defaults);
/// `subtitles_off` means the viewer turned subtitles off, which carries over
/// as `-1`. `streams` are the next episode's streams.
pub fn match_tracks(
    audio: Option<&JellyfinMediaStream>,
    subtitle: Option<&JellyfinMediaStream>,
    subtitles_off: bool,
    streams: &[JellyfinMediaStream],
) -> TrackSelection {
    let audio_stream_index = audio.and_then(|stream| {
        match_track(&TrackPreference::from_stream(stream), streams).map(|found| found.index)
    });
    let subtitle_stream_index = if subtitles_off {
        Some(-1)
    } else {
        subtitle.and_then(|stream| {
            match_track(&TrackPreference::from_stream(stream), streams).map(|found| found.index)
        })
    };
    TrackSelection {
        audio_stream_index,
        subtitle_stream_index,
    }
}

/// Lower-case ISO 639-2/T code, or `None` for none / "und" / "unk" /
/// "mis" / "zxx".
pub fn normalize_language(language: Option<&str>) -> Option<String> {
    let Some(language) = language else {
        return None;
    };
    let mut normalized = language.trim().to_lowercase();
    if let Some(dash) = normalized.find(|c| c == '-' || c == '_') {
        if dash > 0 {
            normalized.truncate(dash); // "en-US" -> "en"
        }
    }
    if normalized.is_empty() || matches!(normalized.as_str(), "und" | "unk" | "mis" | "zxx") {
        return None;
    }
    let normalized = match normalized.as_str() {
        "en" => "eng",
        "ja" => "jpn",
        "de" => "deu",
        "fr" => "fra",
        "es" => "spa",
        "it" => "ita",
        "pt" => "por",
        "ru" => "rus",
        "zh" => "zho",
        "ko" => "kor",
        "ar" => "ara",
        "nl" => "nld",
        "pl" => "pol",
        "sv" => "swe",
        "no" => "nor",
        "nb" => "nob",
        "da" => "dan",
        "fi" => "fin",
        "cs" => "ces",
        "sk" => "slk",
        "hu" => "hun",
        "ro" => "ron",
        "el" => "ell",
        "tr" => "tur",
        "he" => "heb",
        "hi" => "hin",
        "th" => "tha",
        "vi" => "vie",
        "id" => "ind",
        "ms" => "msa",
        "uk" => "ukr",
        "bg" => "bul",
        "hr" => "hrv",
        "sr" => "srp",
        "fa" => "fas",
        "ca" => "cat",
        other => other,
    };
    // ISO 639-2/B (bibliographic) -> 639-2/T, which Jellyfin mostly reports.
    let normalized = match normalized {
        "ger" => "deu",
        "fre" => "fra",
        "chi" => "zho",
        "dut" => "nld",
        "cze" => "ces",
        "slo" => "slk",
        "gre" => "ell",
        "rum" => "ron",
        "per" => "fas",
        "may" => "msa",
        "baq" => "eus",
        "arm" => "hye",
        "geo" => "kat",
        "ice" => "isl",
        "mac" => "mkd",
        "alb" => "sqi",
        "bur" => "mya",
        "wel" => "cym",
        "tib" => "bod",
        other => other,
    };
    Some(normalized.to_string())
}

const STOP_WORDS: [&str; 4] = ["and", "the", "of", "a"];

#[allow(dead_code)]
fn norm_title(title: Option<&str>) -> String {
    title_tokens(title).join(" ")
}

/// Dart's `title.toLowerCase().split(RegExp(r'[^a-z0-9À-￿]+'))` with
/// empty/stop-word filtering and naive trailing-`s` singularisation.
fn title_tokens(title: Option<&str>) -> Vec<String> {
    let Some(title) = title else {
        return Vec::new();
    };
    title
        .to_lowercase()
        .split(is_title_separator)
        .filter(|word| !word.is_empty() && !STOP_WORDS.contains(word))
        .map(|word| {
            // Dart length counts UTF-16 code units.
            if word.encode_utf16().count() > 3 && word.ends_with('s') {
                word[..word.len() - 1].to_string()
            } else {
                word.to_string()
            }
        })
        .collect()
}

/// Characters matched by Dart `RegExp(r'[^a-z0-9À-￿]+')`: anything that is
/// not an ASCII lowercase letter/digit or at/above U+00C0.
fn is_title_separator(c: char) -> bool {
    !(matches!(c, 'a'..='z' | '0'..='9') || (c as u32) >= 0x00C0)
}

fn jaccard(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let sa: HashSet<&str> = a.iter().map(String::as_str).collect();
    let sb: HashSet<&str> = b.iter().map(String::as_str).collect();
    let intersection = sa.intersection(&sb).count();
    let union = sa.union(&sb).count();
    intersection as f64 / union as f64
}

fn codec_eq(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.to_lowercase() == b.to_lowercase(),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy)]
struct MatchScore {
    title: f64,
    forced: i64,
    hearing_impaired: i64,
    codec: i64,
    channels: i64,
    default: i64,
    negative_index: i64,
}

impl MatchScore {
    fn compare(&self, other: &Self) -> Ordering {
        self.title
            .partial_cmp(&other.title)
            .unwrap_or(Ordering::Equal)
            .then_with(|| self.forced.cmp(&other.forced))
            .then_with(|| self.hearing_impaired.cmp(&other.hearing_impaired))
            .then_with(|| self.codec.cmp(&other.codec))
            .then_with(|| self.channels.cmp(&other.channels))
            .then_with(|| self.default.cmp(&other.default))
            .then_with(|| self.negative_index.cmp(&other.negative_index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn stream(
        index: i64,
        stream_type: JellyfinStreamType,
        language: Option<&str>,
        title: Option<&str>,
        codec: Option<&str>,
        channels: Option<i64>,
        is_default: bool,
        is_forced: bool,
        is_hearing_impaired: bool,
        is_text_subtitle_stream: bool,
    ) -> JellyfinMediaStream {
        JellyfinMediaStream {
            index,
            stream_type,
            codec: codec.map(str::to_string),
            language: language.map(str::to_string),
            title: title.map(str::to_string),
            display_title: None,
            channels,
            channel_layout: None,
            is_default,
            is_forced,
            is_external: false,
            is_hearing_impaired,
            is_text_subtitle_stream,
            delivery_url: None,
        }
    }

    fn video(index: i64, codec: &str) -> JellyfinMediaStream {
        stream(
            index,
            JellyfinStreamType::Video,
            None,
            None,
            Some(codec),
            None,
            false,
            false,
            false,
            false,
        )
    }

    fn audio(
        index: i64,
        language: Option<&str>,
        title: Option<&str>,
        codec: &str,
        channels: i64,
        is_default: bool,
    ) -> JellyfinMediaStream {
        stream(
            index,
            JellyfinStreamType::Audio,
            language,
            title,
            Some(codec),
            Some(channels),
            is_default,
            false,
            false,
            false,
        )
    }

    fn sub(
        index: i64,
        language: Option<&str>,
        title: Option<&str>,
        codec: &str,
        is_forced: bool,
        is_default: bool,
        is_hearing_impaired: bool,
    ) -> JellyfinMediaStream {
        stream(
            index,
            JellyfinStreamType::Subtitle,
            language,
            title,
            Some(codec),
            None,
            is_default,
            is_forced,
            is_hearing_impaired,
            true,
        )
    }

    fn at<'a>(streams: &'a [JellyfinMediaStream], index: i64) -> &'a JellyfinMediaStream {
        streams
            .iter()
            .find(|stream| stream.index == index)
            .expect("stream index present")
    }

    fn tokens(expected: &[&str]) -> Vec<String> {
        expected.iter().map(|token| (*token).to_string()).collect()
    }

    /// Captured Black Summoner S1E6/S1E7 streams from
    /// `packages/core/test/fixtures/jellyfin/bs_episodes.json`.
    fn captured_streams() -> Vec<JellyfinMediaStream> {
        let mut streams = vec![
            stream(
                0,
                JellyfinStreamType::Video,
                None,
                Some("CR WEB-DL"),
                Some("h264"),
                None,
                true,
                false,
                false,
                false,
            ),
            audio(1, Some("jpn"), Some("Japanese"), "eac3", 2, true),
            audio(2, Some("eng"), Some("English"), "eac3", 2, true),
            sub(
                3,
                Some("eng"),
                Some("English (Full Subtitle)"),
                "ass",
                false,
                true,
                false,
            ),
            sub(
                4,
                Some("eng"),
                Some("English (Signs) [Generated]"),
                "ass",
                true,
                false,
                false,
            ),
            sub(
                5,
                Some("eng"),
                Some("English (CC)"),
                "subrip",
                false,
                false,
                true,
            ),
        ];
        for (index, language, title) in [
            (6, "ara", "Arabic (Saudi Arabia)"),
            (7, "deu", "German"),
            (8, "spa", "Spanish (Latin America)"),
            (9, "spa", "Spanish (Spain)"),
            (10, "fra", "French"),
            (11, "ind", "Indonesian"),
            (12, "ita", "Italian"),
            (13, "msa", "Malay"),
            (14, "por", "Portuguese (Brazil)"),
            (15, "rus", "Russian"),
            (16, "tha", "Thai"),
            (17, "vie", "Vietnamese"),
            (18, "zho", "Chinese (Simplified)"),
            (19, "zho", "Chinese (Traditional)"),
        ] {
            streams.push(sub(
                index,
                Some(language),
                Some(title),
                "ass",
                false,
                true,
                false,
            ));
        }
        streams
    }

    fn different_release() -> Vec<JellyfinMediaStream> {
        // Next episode from another group: indices shift, titles differ.
        vec![
            video(0, "hevc"),
            audio(1, Some("ja"), None, "aac", 2, true),
            audio(2, Some("en"), Some("English 5.1"), "eac3", 6, false),
            audio(3, Some("en"), Some("English Stereo"), "aac", 2, false),
            sub(
                4,
                Some("eng"),
                Some("Signs & Songs"),
                "ass",
                true,
                false,
                false,
            ),
            sub(5, Some("eng"), Some("Full"), "ass", false, true, false),
            sub(
                6,
                Some("eng"),
                Some("Full [SDH]"),
                "subrip",
                false,
                false,
                true,
            ),
            sub(
                7,
                Some("ger"),
                Some("Vollständig"),
                "ass",
                false,
                false,
                false,
            ),
            sub(
                8,
                Some("spa"),
                Some("Español (España)"),
                "ass",
                false,
                false,
                false,
            ),
            sub(
                9,
                Some("spa"),
                Some("Español (Latinoamérica)"),
                "ass",
                false,
                false,
                false,
            ),
        ]
    }

    #[test]
    fn captured_episodes_each_track_carries_over_to_the_same_track() {
        let e6 = captured_streams();
        let e7 = captured_streams();
        for s in e6
            .iter()
            .filter(|s| s.stream_type != JellyfinStreamType::Video)
        {
            let found = match_track(&TrackPreference::from_stream(s), &e7)
                .expect("track should carry over");
            assert_eq!(found.index, s.index);
        }
    }

    #[test]
    fn captured_episodes_jpn_audio_and_signs_subs() {
        let e6 = captured_streams();
        let e7 = captured_streams();
        let selection = match_tracks(Some(at(&e6, 1)), Some(at(&e6, 4)), false, &e7);
        assert_eq!(
            (
                selection.audio_stream_index,
                selection.subtitle_stream_index
            ),
            (Some(1), Some(4))
        );
    }

    #[test]
    fn captured_episodes_subtitles_off_carries_over_as_minus_one() {
        let e6 = captured_streams();
        let e7 = captured_streams();
        let selection = match_tracks(Some(at(&e6, 2)), None, true, &e7);
        assert_eq!(
            (
                selection.audio_stream_index,
                selection.subtitle_stream_index
            ),
            (Some(2), Some(-1))
        );
    }

    #[test]
    fn captured_episodes_nothing_picked_no_override() {
        let e7 = captured_streams();
        let selection = match_tracks(None, None, false, &e7);
        assert_eq!(
            (
                selection.audio_stream_index,
                selection.subtitle_stream_index
            ),
            (None, None)
        );
    }

    #[test]
    fn full_subtitles_match_full_not_signs_and_songs() {
        let e6 = captured_streams();
        let next = different_release();
        assert_eq!(
            match_track(&TrackPreference::from_stream(at(&e6, 3)), &next)
                .expect("match")
                .index,
            5
        );
    }

    #[test]
    fn signs_match_signs_and_songs() {
        let e6 = captured_streams();
        let next = different_release();
        assert_eq!(
            match_track(&TrackPreference::from_stream(at(&e6, 4)), &next)
                .expect("match")
                .index,
            4
        );
    }

    #[test]
    fn hearing_impaired_cc_matches_sdh_when_titles_do_not_help() {
        let e6 = captured_streams();
        let next = different_release();
        assert_eq!(
            match_track(&TrackPreference::from_stream(at(&e6, 5)), &next)
                .expect("match")
                .index,
            6
        );
    }

    #[test]
    fn language_is_required_and_639_variants_are_equated() {
        let e6 = captured_streams();
        let next = different_release();
        assert_eq!(
            match_track(&TrackPreference::from_stream(at(&e6, 1)), &next)
                .expect("jpn -> ja")
                .index,
            1
        );
        assert_eq!(
            match_track(&TrackPreference::from_stream(at(&e6, 7)), &next)
                .expect("deu -> ger")
                .index,
            7
        );
        assert_eq!(
            match_track(&TrackPreference::from_stream(at(&e6, 10)), &next),
            None
        );
    }

    #[test]
    fn title_picks_the_regional_variant() {
        let next = different_release();
        let preference = TrackPreference {
            stream_type: JellyfinStreamType::Subtitle,
            language: Some("spa".to_string()),
            title: Some("Spanish (Latin America) Latinoamérica".to_string()),
            codec: None,
            channels: None,
            is_forced: false,
            is_hearing_impaired: false,
        };
        assert_eq!(match_track(&preference, &next).expect("match").index, 9);
    }

    #[test]
    fn codec_then_channels_break_ties() {
        let e6 = captured_streams();
        let next = different_release();
        // "English" eac3 stereo: title comes first, "English Stereo" is
        // closer than "English 5.1" even though the codec differs.
        assert_eq!(
            match_track(&TrackPreference::from_stream(at(&e6, 2)), &next)
                .expect("match")
                .index,
            3
        );
        // Same titles: codec beats channel count.
        let same = vec![
            audio(1, Some("eng"), Some("English"), "aac", 2, false),
            audio(2, Some("eng"), Some("English"), "eac3", 6, false),
        ];
        assert_eq!(
            match_track(&TrackPreference::from_stream(at(&e6, 2)), &same)
                .expect("match")
                .index,
            2
        );
        // No codec match: closest channel count.
        let opus_stereo = TrackPreference {
            stream_type: JellyfinStreamType::Audio,
            language: Some("eng".to_string()),
            title: None,
            codec: Some("opus".to_string()),
            channels: Some(2),
            is_forced: false,
            is_hearing_impaired: false,
        };
        assert_eq!(match_track(&opus_stereo, &next).expect("match").index, 3);
        let opus_8 = TrackPreference {
            channels: Some(8),
            ..opus_stereo
        };
        assert_eq!(match_track(&opus_8, &next).expect("match").index, 2);
    }

    #[test]
    fn type_is_respected() {
        let next = different_release();
        let preference = TrackPreference {
            stream_type: JellyfinStreamType::Audio,
            language: Some("spa".to_string()),
            title: None,
            codec: None,
            channels: None,
            is_forced: false,
            is_hearing_impaired: false,
        };
        assert!(match_track(&preference, &next).is_none());
    }

    #[test]
    fn normalize_language_cases() {
        assert_eq!(normalize_language(Some("en")).as_deref(), Some("eng"));
        assert_eq!(normalize_language(Some("en-US")).as_deref(), Some("eng"));
        assert_eq!(normalize_language(Some("FRE")).as_deref(), Some("fra"));
        assert_eq!(normalize_language(Some("und")), None);
        assert_eq!(normalize_language(Some("")), None);
        assert_eq!(normalize_language(Some("tlh")).as_deref(), Some("tlh"));
        assert_eq!(normalize_language(None), None);
        assert_eq!(
            normalize_language(Some("  EN-us  ")).as_deref(),
            Some("eng")
        );
        assert_eq!(normalize_language(Some("en_US")).as_deref(), Some("eng"));
        assert_eq!(normalize_language(Some("ger-DE")).as_deref(), Some("deu"));
        assert_eq!(normalize_language(Some("-en")).as_deref(), Some("-en"));
        assert_eq!(normalize_language(Some("en-")).as_deref(), Some("eng"));
        assert_eq!(normalize_language(Some("und-US")), None);
        assert_eq!(normalize_language(Some("unk")), None);
        assert_eq!(normalize_language(Some("mis")), None);
        assert_eq!(normalize_language(Some("zxx")), None);
        assert_eq!(normalize_language(Some("zh-Hant")).as_deref(), Some("zho"));
        assert_eq!(
            normalize_language(Some("english")).as_deref(),
            Some("english")
        );
    }

    #[test]
    fn normalize_language_covers_dart_maps() {
        let iso1_to_2 = [
            ("en", "eng"),
            ("ja", "jpn"),
            ("de", "deu"),
            ("fr", "fra"),
            ("es", "spa"),
            ("it", "ita"),
            ("pt", "por"),
            ("ru", "rus"),
            ("zh", "zho"),
            ("ko", "kor"),
            ("ar", "ara"),
            ("nl", "nld"),
            ("pl", "pol"),
            ("sv", "swe"),
            ("no", "nor"),
            ("nb", "nob"),
            ("da", "dan"),
            ("fi", "fin"),
            ("cs", "ces"),
            ("sk", "slk"),
            ("hu", "hun"),
            ("ro", "ron"),
            ("el", "ell"),
            ("tr", "tur"),
            ("he", "heb"),
            ("hi", "hin"),
            ("th", "tha"),
            ("vi", "vie"),
            ("id", "ind"),
            ("ms", "msa"),
            ("uk", "ukr"),
            ("bg", "bul"),
            ("hr", "hrv"),
            ("sr", "srp"),
            ("fa", "fas"),
            ("ca", "cat"),
        ];
        for (code, want) in iso1_to_2 {
            assert_eq!(
                normalize_language(Some(code)).as_deref(),
                Some(want),
                "{code}"
            );
        }
        let b_to_t = [
            ("ger", "deu"),
            ("fre", "fra"),
            ("chi", "zho"),
            ("dut", "nld"),
            ("cze", "ces"),
            ("slo", "slk"),
            ("gre", "ell"),
            ("rum", "ron"),
            ("per", "fas"),
            ("may", "msa"),
            ("baq", "eus"),
            ("arm", "hye"),
            ("geo", "kat"),
            ("ice", "isl"),
            ("mac", "mkd"),
            ("alb", "sqi"),
            ("bur", "mya"),
            ("wel", "cym"),
            ("tib", "bod"),
        ];
        for (code, want) in b_to_t {
            assert_eq!(
                normalize_language(Some(code)).as_deref(),
                Some(want),
                "{code}"
            );
        }
    }

    #[test]
    fn undetermined_language_only_matches_undetermined() {
        let streams = vec![
            audio(1, None, None, "aac", 2, false),
            audio(2, Some("eng"), None, "aac", 2, false),
        ];
        let preference = TrackPreference {
            stream_type: JellyfinStreamType::Audio,
            language: Some("und".to_string()),
            title: None,
            codec: None,
            channels: None,
            is_forced: false,
            is_hearing_impaired: false,
        };
        assert_eq!(match_track(&preference, &streams).expect("match").index, 1);
        // A missing preference language also only matches missing/"und".
        let no_language = TrackPreference {
            language: None,
            ..preference
        };
        assert_eq!(match_track(&no_language, &streams).expect("match").index, 1);
        let only_eng = vec![audio(1, Some("eng"), None, "aac", 2, false)];
        assert!(match_track(&no_language, &only_eng).is_none());
    }

    #[test]
    fn tie_breaks_prefer_default_then_lowest_index() {
        // Lowest index wins regardless of candidate order.
        let candidates = vec![
            audio(5, Some("eng"), Some("English"), "aac", 2, false),
            audio(2, Some("eng"), Some("English"), "aac", 2, false),
        ];
        let preference = TrackPreference {
            stream_type: JellyfinStreamType::Audio,
            language: Some("eng".to_string()),
            title: Some("English".to_string()),
            codec: None,
            channels: None,
            is_forced: false,
            is_hearing_impaired: false,
        };
        assert_eq!(
            match_track(&preference, &candidates).expect("match").index,
            2
        );
        // Default flag beats a lower non-default index.
        let candidates = vec![
            audio(2, Some("eng"), Some("English"), "aac", 2, false),
            audio(5, Some("eng"), Some("English"), "aac", 2, true),
        ];
        assert_eq!(
            match_track(&preference, &candidates).expect("match").index,
            5
        );
    }

    #[test]
    fn forced_and_hearing_impaired_flags_break_ties() {
        let candidates = vec![
            sub(1, Some("eng"), None, "ass", false, false, false),
            sub(2, Some("eng"), None, "ass", true, false, false),
        ];
        let forced = TrackPreference {
            stream_type: JellyfinStreamType::Subtitle,
            language: Some("eng".to_string()),
            title: None,
            codec: None,
            channels: None,
            is_forced: true,
            is_hearing_impaired: false,
        };
        assert_eq!(match_track(&forced, &candidates).expect("match").index, 2);
        let candidates = vec![
            sub(1, Some("eng"), None, "ass", false, false, false),
            sub(2, Some("eng"), None, "ass", false, true, true),
        ];
        let sdh = TrackPreference {
            stream_type: JellyfinStreamType::Subtitle,
            language: Some("eng".to_string()),
            title: None,
            codec: None,
            channels: None,
            is_forced: false,
            is_hearing_impaired: true,
        };
        assert_eq!(match_track(&sdh, &candidates).expect("match").index, 2);
    }

    #[test]
    fn empty_and_stop_word_titles_normalise_to_empty() {
        let candidates = vec![
            sub(1, Some("eng"), Some("The"), "ass", false, false, false),
            sub(2, Some("eng"), Some("Signs"), "ass", false, false, false),
        ];
        let preference = TrackPreference {
            stream_type: JellyfinStreamType::Subtitle,
            language: Some("eng".to_string()),
            title: Some("a".to_string()),
            codec: None,
            channels: None,
            is_forced: false,
            is_hearing_impaired: false,
        };
        assert_eq!(
            match_track(&preference, &candidates).expect("match").index,
            1
        );
        // Both missing titles also compare as exact (empty) matches.
        let candidates = vec![
            audio(1, Some("eng"), None, "aac", 2, true),
            audio(2, Some("eng"), None, "aac", 2, false),
        ];
        let preference = TrackPreference {
            stream_type: JellyfinStreamType::Audio,
            language: Some("eng".to_string()),
            title: None,
            codec: None,
            channels: None,
            is_forced: false,
            is_hearing_impaired: false,
        };
        assert_eq!(
            match_track(&preference, &candidates).expect("match").index,
            1
        );
    }

    #[test]
    fn exact_title_beats_same_words_in_other_order() {
        let candidates = vec![
            sub(
                1,
                Some("eng"),
                Some("Subtitles Full"),
                "ass",
                false,
                true,
                false,
            ),
            sub(
                2,
                Some("eng"),
                Some("Full Subtitles"),
                "ass",
                false,
                false,
                false,
            ),
        ];
        let preference = TrackPreference {
            stream_type: JellyfinStreamType::Subtitle,
            language: Some("eng".to_string()),
            title: Some("Full Subtitles".to_string()),
            codec: None,
            channels: None,
            is_forced: false,
            is_hearing_impaired: false,
        };
        // Both are a Jaccard 1.0, but the exact title scores 2.
        assert_eq!(
            match_track(&preference, &candidates).expect("match").index,
            2
        );
    }

    #[test]
    fn title_beats_default_and_codec_is_case_insensitive() {
        let candidates = vec![
            audio(1, Some("eng"), Some("English Stereo"), "aac", 2, true),
            audio(2, Some("eng"), Some("English 5.1"), "eac3", 6, false),
        ];
        let preference = TrackPreference {
            stream_type: JellyfinStreamType::Audio,
            language: Some("eng".to_string()),
            title: Some("English Stereo".to_string()),
            codec: None,
            channels: None,
            is_forced: false,
            is_hearing_impaired: false,
        };
        assert_eq!(
            match_track(&preference, &candidates).expect("match").index,
            1
        );

        let candidates = vec![
            audio(1, Some("eng"), Some("English"), "aac", 2, true),
            audio(2, Some("eng"), Some("English"), "EAC3", 6, false),
        ];
        let preference = TrackPreference {
            stream_type: JellyfinStreamType::Audio,
            language: Some("eng".to_string()),
            title: Some("English".to_string()),
            codec: Some("eac3".to_string()),
            channels: None,
            is_forced: false,
            is_hearing_impaired: false,
        };
        assert_eq!(
            match_track(&preference, &candidates).expect("match").index,
            2
        );
    }

    #[test]
    fn match_tracks_subtitles_off_wins_over_subtitle() {
        let e6 = captured_streams();
        let e7 = captured_streams();
        let selection = match_tracks(Some(at(&e6, 2)), Some(at(&e6, 4)), true, &e7);
        assert_eq!(
            (
                selection.audio_stream_index,
                selection.subtitle_stream_index
            ),
            (Some(2), Some(-1))
        );
        // No audio match becomes None; subtitles off stays -1.
        let missing = TrackPreference {
            stream_type: JellyfinStreamType::Audio,
            language: Some("fra".to_string()),
            title: None,
            codec: None,
            channels: None,
            is_forced: false,
            is_hearing_impaired: false,
        };
        let foreign_audio = stream(
            9,
            JellyfinStreamType::Audio,
            Some("fra"),
            None,
            Some("aac"),
            Some(2),
            false,
            false,
            false,
            false,
        );
        let selection = match_tracks(Some(&foreign_audio), None, true, &e7);
        assert_eq!(
            (
                selection.audio_stream_index,
                selection.subtitle_stream_index
            ),
            (None, Some(-1))
        );
        assert!(match_track(&missing, &e7).is_none());
    }

    #[test]
    fn track_preference_from_stream_copies_fields() {
        let source = sub(4, Some("eng"), Some("Signs"), "ass", true, false, true);
        assert_eq!(
            TrackPreference::from_stream(&source),
            TrackPreference {
                stream_type: JellyfinStreamType::Subtitle,
                language: Some("eng".to_string()),
                title: Some("Signs".to_string()),
                codec: Some("ass".to_string()),
                channels: None,
                is_forced: true,
                is_hearing_impaired: true,
            }
        );
    }

    #[test]
    fn selection_and_title_helpers() {
        assert_eq!(
            TrackSelection {
                audio_stream_index: Some(1),
                subtitle_stream_index: Some(4),
            }
            .to_string(),
            "TrackSelection(audio: 1, subtitle: 4)"
        );
        assert_eq!(
            TrackSelection {
                audio_stream_index: None,
                subtitle_stream_index: Some(-1),
            }
            .to_string(),
            "TrackSelection(audio: null, subtitle: -1)"
        );

        assert_eq!(title_tokens(None), Vec::<String>::new());
        assert_eq!(
            title_tokens(Some("The English (Full Subtitle)")),
            tokens(&["english", "full", "subtitle"])
        );
        assert_eq!(
            title_tokens(Some("Signs & Songs")),
            tokens(&["sign", "song"])
        );
        assert_eq!(title_tokens(Some("Full [SDH]")), tokens(&["full", "sdh"]));
        assert_eq!(
            title_tokens(Some("English 5.1")),
            tokens(&["english", "5", "1"])
        );
        assert_eq!(
            title_tokens(Some("Español (Latinoamérica)")),
            tokens(&["español", "latinoamérica"])
        );
        assert_eq!(title_tokens(Some("a the of and")), Vec::<String>::new());
        assert_eq!(
            title_tokens(Some("Subtitles Subtitle")),
            tokens(&["subtitle", "subtitle"])
        );
        assert_eq!(title_tokens(Some("as is")), tokens(&["as", "is"]));
        // U+00B7 is a separator; é/ñ are token characters.
        assert_eq!(title_tokens(Some("A·B é")), tokens(&["b", "é"]));
        assert_eq!(title_tokens(Some("x\u{00A0}y")), tokens(&["x", "y"]));
        assert_eq!(norm_title(Some("The Signs")), "sign");
        assert_eq!(norm_title(None), "");

        assert_eq!(jaccard(&[], &[]), 1.0);
        assert_eq!(jaccard(&["a".to_string()], &[]), 0.0);
        assert_eq!(
            jaccard(
                &["a".to_string(), "b".to_string()],
                &["b".to_string(), "c".to_string()]
            ),
            1.0 / 3.0
        );
        assert!(codec_eq(Some("EAC3"), Some("eac3")));
        assert!(!codec_eq(Some("eac3"), None));
        assert!(!codec_eq(None, Some("eac3")));
    }
}
