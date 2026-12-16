//! Chapter and track lists of the playing source, read on demand
//! through mpv's expanded scalar properties (`chapter-list/N/time`,
//! `track-list/N/id`, …): the engine's typed property getter speaks
//! only bool/i64/f64/String (the vendor crate's sealed
//! `PropertyGet`), so the node-valued `chapter-list`/`track-list`
//! properties themselves are never read — each expanded entry is a
//! scalar read instead. There is no `chapter-list-count` property
//! (verified against this box's mpv, 2026-12-17: "property not
//! found" while `chapter-list/0/time` reads fine), so entries are
//! walked from 0 until the first missing one.
//!
//! Cost: a read is O(count) property gets (chapters: ~2 per entry;
//! tracks: ~10 per entry, plus the one failing probe past the end).
//! Nothing polls this in the crate; consumers read when a menu
//! opens, when marks are needed, or on their own sample cadence,
//! and cache/compare. Empty when nothing is loaded or the
//! properties are unavailable.

use mpv_engine::Engine;

/// One chapter start (Dart `MediaChapter`'s title/start pair; the
/// consumer derives index/end: end is the next start, or the
/// duration for the last).
#[derive(Debug, Clone, PartialEq)]
pub struct Chapter {
    pub title: String,
    pub time: f64,
}

/// Whether a track is audio or subtitles (video tracks are not
/// listed, as in Dart's `parseTrackList`, media_marks.dart:125).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Sub,
}

impl TrackKind {
    pub fn wire(&self) -> &'static str {
        match self {
            TrackKind::Audio => "audio",
            TrackKind::Sub => "sub",
        }
    }

    pub fn parse(value: &str) -> Option<TrackKind> {
        match value {
            "audio" => Some(TrackKind::Audio),
            "sub" => Some(TrackKind::Sub),
            _ => None,
        }
    }
}

/// One audio/subtitle track of the playing source (Dart `MpvTrack`,
/// track_prefs.dart, as narrowed by `parseTrackList`).
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub id: i64,
    pub ty: TrackKind,
    pub title: String,
    pub lang: String,
    pub codec: String,
    pub channels: Option<i64>,
    pub selected: bool,
    pub external: bool,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
}

/// One chapter from its expanded properties (Dart
/// `parseChapterList`'s per-entry rule, media_marks.dart:92-94):
/// a finite time is required; the title trims.
pub fn chapter_from_props(title: Option<&str>, time: Option<f64>) -> Option<Chapter> {
    let time = time.filter(|t| t.is_finite())?;
    Some(Chapter {
        title: title.unwrap_or_default().trim().to_owned(),
        time,
    })
}

/// One track from its expanded properties (Dart `parseTrackList`'s
/// per-entry rule, media_marks.dart:124-141): an int id and an
/// audio/sub type are required; strings read empty; channels prefer
/// `demux-channel-count`, else `audio-channels`.
#[allow(clippy::too_many_arguments)]
pub fn track_from_props(
    id: Option<i64>,
    ty: Option<&str>,
    title: Option<&str>,
    lang: Option<&str>,
    codec: Option<&str>,
    channels_demux: Option<i64>,
    channels_plain: Option<i64>,
    selected: bool,
    external: bool,
    is_default: bool,
    is_forced: bool,
    is_hearing_impaired: bool,
) -> Option<Track> {
    Some(Track {
        id: id?,
        ty: TrackKind::parse(ty?)?,
        title: title.unwrap_or_default().to_owned(),
        lang: lang.unwrap_or_default().to_owned(),
        codec: codec.unwrap_or_default().to_owned(),
        channels: channels_demux.or(channels_plain),
        selected,
        external,
        is_default,
        is_forced,
        is_hearing_impaired,
    })
}

/// Hard bound on the entry walk (a wedged property must not loop).
const MAX_ENTRIES: i64 = 4096;

/// The playing source's chapters in start order (empty while
/// loading, or when the file has none).
pub fn read_chapters(engine: &Engine) -> Vec<Chapter> {
    let mut chapters = Vec::new();
    for i in 0..MAX_ENTRIES {
        let Ok(time) = engine.get_property::<f64>(&format!("chapter-list/{i}/time")) else {
            break;
        };
        let title = engine.get_property::<String>(&format!("chapter-list/{i}/title")).ok();
        if let Some(chapter) = chapter_from_props(title.as_deref(), Some(time)) {
            chapters.push(chapter);
        }
    }
    chapters.sort_by(|a, b| a.time.total_cmp(&b.time));
    chapters
}

/// The playing source's audio and subtitle tracks, in mpv's order.
pub fn read_tracks(engine: &Engine) -> Vec<Track> {
    let mut tracks = Vec::new();
    for i in 0..MAX_ENTRIES {
        let base = format!("track-list/{i}");
        if engine.get_property::<i64>(&format!("{base}/id")).is_err() {
            break;
        }
        let get_str = |suffix: &str| engine.get_property::<String>(&format!("{base}/{suffix}")).ok();
        let get_bool = |suffix: &str| {
            engine
                .get_property::<bool>(&format!("{base}/{suffix}"))
                .unwrap_or(false)
        };
        let track = track_from_props(
            engine.get_property::<i64>(&format!("{base}/id")).ok(),
            get_str("type").as_deref(),
            get_str("title").as_deref(),
            get_str("lang").as_deref(),
            get_str("codec").as_deref(),
            engine
                .get_property::<i64>(&format!("{base}/demux-channel-count"))
                .ok(),
            engine
                .get_property::<i64>(&format!("{base}/audio-channels"))
                .ok(),
            get_bool("selected"),
            get_bool("external"),
            get_bool("default"),
            get_bool("forced"),
            get_bool("hearing-impaired"),
        );
        if let Some(track) = track {
            tracks.push(track);
        }
    }
    tracks
}

/// Dart `PlaybackController.waitForTracks`' readiness rule
/// (playback_controller.dart:524-533): tracks are known, and the
/// audio selection has settled (some audio track exists => mpv
/// reported an `aid`).
pub fn tracks_ready(tracks: &[Track], aid: Option<i64>) -> bool {
    !tracks.is_empty()
        && (!tracks.iter().any(|t| t.ty == TrackKind::Audio) || aid.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chapter_props_mirror_parse_chapter_list() {
        // media_marks.dart:92-95: finite time required, title trimmed.
        assert_eq!(
            chapter_from_props(Some("  OP "), Some(30.0)),
            Some(Chapter { title: "OP".to_owned(), time: 30.0 })
        );
        assert_eq!(
            chapter_from_props(None, Some(0.0)),
            Some(Chapter { title: String::new(), time: 0.0 })
        );
        assert_eq!(chapter_from_props(Some("x"), None), None);
        assert_eq!(chapter_from_props(Some("x"), Some(f64::NAN)), None);
        assert_eq!(chapter_from_props(Some("x"), Some(f64::INFINITY)), None);
    }

    #[test]
    fn track_props_mirror_parse_track_list() {
        // media_marks.dart:125-140.
        let track = track_from_props(
            Some(2),
            Some("audio"),
            Some("Japanese"),
            Some("jpn"),
            Some("aac"),
            Some(2),
            Some(6),
            true,
            false,
            true,
            false,
            false,
        )
        .unwrap();
        assert_eq!(track.ty, TrackKind::Audio);
        assert_eq!(track.channels, Some(2), "demux-channel-count wins");

        // audio-channels fallback; empty strings stay empty.
        let track = track_from_props(
            Some(5),
            Some("sub"),
            None,
            Some("eng"),
            None,
            None,
            Some(6),
            false,
            true,
            false,
            true,
            true,
        )
        .unwrap();
        assert_eq!(track.ty, TrackKind::Sub);
        assert_eq!(track.channels, Some(6));
        assert!(track.external && track.is_forced && track.is_hearing_impaired);

        // Video and unknown types, a missing id: dropped.
        assert_eq!(
            track_from_props(Some(1), Some("video"), None, None, None, None, None, true, false, false, false, false),
            None
        );
        assert_eq!(
            track_from_props(None, Some("audio"), None, None, None, None, None, false, false, false, false, false),
            None
        );
        assert_eq!(TrackKind::parse("audio"), Some(TrackKind::Audio));
        assert_eq!(TrackKind::parse("sub"), Some(TrackKind::Sub));
        assert_eq!(TrackKind::Audio.wire(), "audio");
        assert_eq!(TrackKind::Sub.wire(), "sub");
    }

    #[test]
    fn tracks_ready_follows_wait_for_tracks() {
        let audio = Track {
            id: 1,
            ty: TrackKind::Audio,
            title: String::new(),
            lang: String::new(),
            codec: String::new(),
            channels: None,
            selected: false,
            external: false,
            is_default: false,
            is_forced: false,
            is_hearing_impaired: false,
        };
        assert!(!tracks_ready(&[], None));
        assert!(!tracks_ready(std::slice::from_ref(&audio), None));
        assert!(tracks_ready(std::slice::from_ref(&audio), Some(1)));
        let sub = Track { ty: TrackKind::Sub, ..audio.clone() };
        assert!(tracks_ready(&[sub], None), "no audio: the list alone is ready");
    }
}
