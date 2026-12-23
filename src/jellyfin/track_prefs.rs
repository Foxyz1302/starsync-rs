//! Per-viewer audio/subtitle carry-over (port of Dart
//! `apps/desktop/lib/src/jellyfin/track_prefs.dart`): the last
//! choice is kept per series (and as a global fallback) matched
//! against the next Jellyfin item's tracks with core's
//! `match_track`, and applied at open (Dart `_applyTrackChoice`,
//! session_coordinator.dart:2000-2010). Local only; nothing goes
//! on the wire. Persisted as one JSON file beside the identity
//! settings, 0600 atomic like the accounts store (Dart's Hive box
//! `track_prefs` becomes `jellyfin-track-prefs.json` here).
//!
//! Dart's `TrackChoice.of` can also read traits from mpv's own
//! track list when the Jellyfin source is unknown; [`TrackChoice::of_mpv`]
//! is that branch (the q6 player picks tracks through it).
//! [`choose_tracks`] likewise needs the source to name mpv ids;
//! without one it can still turn subtitles off.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value};
use starsync_core::{MediaSource, MediaStream, StreamType, TrackPreference, match_track, normalize_language};

use super::accounts::write_atomic_0600;
use crate::sync::IdentityStore;

/// A viewer's audio/subtitle choice as traits (indices shift
/// between files). `subtitles_off` wins over `subtitle`
/// (track_prefs.dart:140-159).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TrackChoice {
    pub audio: Option<TrackPreference>,
    pub subtitle: Option<TrackPreference>,
    pub subtitles_off: bool,
}

fn pref_to_json(p: &TrackPreference) -> Value {
    let mut map = JsonMap::new();
    if let Some(v) = &p.language {
        map.insert("language".into(), Value::String(v.clone()));
    }
    if let Some(v) = &p.title {
        map.insert("title".into(), Value::String(v.clone()));
    }
    if let Some(v) = &p.codec {
        map.insert("codec".into(), Value::String(v.clone()));
    }
    if let Some(v) = p.channels {
        map.insert("channels".into(), Value::from(v));
    }
    if p.is_forced {
        map.insert("forced".into(), Value::Bool(true));
    }
    if p.is_hearing_impaired {
        map.insert("hi".into(), Value::Bool(true));
    }
    if let Some(ordinal) = p.ordinal {
        map.insert("ordinal".into(), Value::from(ordinal));
    }
    Value::Object(map)
}

fn pref_from_json(j: Option<&Value>, stream_type: StreamType) -> Option<TrackPreference> {
    let map = j?.as_object()?;
    let text = |key: &str| match map.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    Some(TrackPreference {
        stream_type,
        language: text("language"),
        title: text("title"),
        codec: text("codec"),
        channels: match map.get("channels") {
            Some(Value::Number(n)) => n.as_i64(),
            _ => None,
        },
        is_forced: matches!(map.get("forced"), Some(Value::Bool(true))),
        is_hearing_impaired: matches!(map.get("hi"), Some(Value::Bool(true))),
        ordinal: map.get("ordinal").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()),
    })
}

impl TrackChoice {
    pub fn to_json_value(&self) -> Value {
        let mut map = JsonMap::new();
        if let Some(pref) = &self.audio {
            map.insert("audio".into(), pref_to_json(pref));
        }
        if let Some(pref) = &self.subtitle {
            map.insert("subtitle".into(), pref_to_json(pref));
        }
        map.insert("subtitlesOff".into(), Value::Bool(self.subtitles_off));
        Value::Object(map)
    }

    pub fn from_json_value(j: &Value) -> Option<Self> {
        let map = j.as_object()?;
        Some(Self {
            audio: pref_from_json(map.get("audio"), StreamType::Audio),
            subtitle: pref_from_json(map.get("subtitle"), StreamType::Subtitle),
            subtitles_off: matches!(map.get("subtitlesOff"), Some(Value::Bool(true))),
        })
    }

    /// The choice behind mpv's current selection, traits taken from
    /// mpv's own track list (Dart `TrackChoice.of`'s mpv branch,
    /// track_prefs.dart:164-186): used when a track is picked in the
    /// player, where the Jellyfin source may be unknown.
    pub fn of_mpv(tracks: &[mpv_session::Track]) -> Self {
        let pref = |kind: mpv_session::TrackKind, id: Option<i64>| -> Option<TrackPreference> {
            let id = id?;
            let track = tracks.iter().find(|t| t.ty == kind && t.id == id)?;
            let text = |s: &str| (!s.is_empty()).then(|| s.to_owned());
            let lang = normalize_language(text(&track.lang).as_deref());
            let pool: Vec<&mpv_session::Track> = tracks
                .iter()
                .filter(|t| t.ty == kind && normalize_language(text(&t.lang).as_deref()) == lang)
                .collect();
            let ordinal = pool.iter().position(|t| t.id == track.id).filter(|pos| *pos > 0);
            Some(TrackPreference {
                stream_type: match kind {
                    mpv_session::TrackKind::Audio => StreamType::Audio,
                    mpv_session::TrackKind::Sub => StreamType::Subtitle,
                },
                language: text(&track.lang),
                title: text(&track.title),
                codec: text(&track.codec),
                channels: track.channels,
                is_forced: track.is_forced,
                is_hearing_impaired: track.is_hearing_impaired,
                ordinal: ordinal.map(|pos| pos as u32),
            })
        };
        let (aid, sid) = tracks
            .iter()
            .fold((None, None), |mut acc, t| {
                if t.selected {
                    match t.ty {
                        mpv_session::TrackKind::Audio => acc.0 = Some(t.id),
                        mpv_session::TrackKind::Sub => acc.1 = Some(t.id),
                    }
                }
                acc
            });
        Self {
            audio: pref(mpv_session::TrackKind::Audio, aid),
            subtitle: pref(mpv_session::TrackKind::Sub, sid),
            subtitles_off: sid.is_none(),
        }
    }

    /// The choice behind mpv's `aid`/`sid` (null = none/off), traits
    /// taken from the Jellyfin [source] (track_prefs.dart:164-186).
    pub fn of(aid: Option<i64>, sid: Option<i64>, source: Option<&MediaSource>) -> Self {
        let pref = |stream_type: StreamType, id: Option<i64>| -> Option<TrackPreference> {
            let id = id?;
            let source = source?;
            let index = source.jellyfin_index_for_mpv_track(stream_type, id)?;
            let stream = source.stream_at(index)?;
            let mut pref = TrackPreference::from_stream(stream);
            let lang = normalize_language(stream.language.as_deref());
            let ordinal = source
                .media_streams
                .iter()
                .filter(|s| {
                    s.stream_type == stream_type
                        && normalize_language(s.language.as_deref()) == lang
                })
                .position(|s| s.index == stream.index)
                .filter(|pos| *pos > 0);
            pref.ordinal = ordinal.map(|pos| pos as u32);
            Some(pref)
        };
        Self {
            audio: pref(StreamType::Audio, aid),
            subtitle: pref(StreamType::Subtitle, sid),
            subtitles_off: sid.is_none(),
        }
    }
}

/// mpv tracks to select for [choice] on a new item, against the
/// Jellyfin [source]'s streams mapped to mpv ids
/// (`(aid, sid, subtitles_off)`; `None` fields keep the player's
/// default) (track_prefs.dart:218-234).
pub fn choose_tracks(choice: &TrackChoice, source: Option<&MediaSource>) -> (Option<i64>, Option<i64>, bool) {
    let pick = |pref: &Option<TrackPreference>| -> Option<i64> {
        let pref = pref.as_ref()?;
        let source = source?;
        let stream: &MediaStream = match_track(pref, &source.media_streams)?;
        source.mpv_track_id(stream.index)
    };
    (
        pick(&choice.audio),
        if choice.subtitles_off { None } else { pick(&choice.subtitle) },
        choice.subtitles_off,
    )
}

/// The last choice per series and overall (track_prefs.dart:237-274).
#[derive(Debug, Clone)]
pub struct TrackPrefsStore {
    path: Option<PathBuf>,
    global: Option<TrackChoice>,
    per_series: BTreeMap<String, TrackChoice>,
}

impl Default for TrackPrefsStore {
    fn default() -> Self {
        Self::ephemeral()
    }
}

impl TrackPrefsStore {
    /// Empty store with no file behind it (tests, `State::default`).
    pub fn ephemeral() -> Self {
        Self {
            path: None,
            global: None,
            per_series: BTreeMap::new(),
        }
    }

    pub fn load(path: PathBuf) -> Self {
        let mut store = Self {
            path: Some(path),
            ..Self::ephemeral()
        };
        if let Ok(text) = std::fs::read_to_string(store.path.as_ref().unwrap()) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
                if let Some(global) = map.get("global") {
                    store.global = TrackChoice::from_json_value(global);
                }
                if let Some(Value::Object(series)) = map.get("series") {
                    for (id, choice) in series {
                        if let Some(choice) = TrackChoice::from_json_value(choice) {
                            store.per_series.insert(id.clone(), choice);
                        }
                    }
                }
            }
        }
        store
    }

    /// `jellyfin-track-prefs.json` beside the identity file.
    pub fn load_default() -> Self {
        let path = crate::platform::paths::data_dir_current().join("jellyfin-track-prefs.json");
        Self::load(path)
    }

    /// The series' choice, else the global one.
    pub fn choice_for(&self, series_id: Option<&str>) -> Option<TrackChoice> {
        series_id
            .and_then(|id| self.per_series.get(id))
            .or(self.global.as_ref())
            .cloned()
    }

    /// Saves [choice] as the global one and, with [series_id], the
    /// series'.
    pub fn save(&mut self, choice: TrackChoice, series_id: Option<&str>) {
        if let Some(id) = series_id {
            self.per_series.insert(id.to_owned(), choice.clone());
        }
        self.global = Some(choice);
        self.persist();
    }

    fn persist(&self) {
        let Some(path) = &self.path else { return };
        let mut map = JsonMap::new();
        match &self.global {
            Some(choice) => {
                map.insert("global".into(), choice.to_json_value());
            }
            None => {
                map.insert("global".into(), Value::Null);
            }
        }
        let mut series = JsonMap::new();
        for (id, choice) in &self.per_series {
            series.insert(id.clone(), choice.to_json_value());
        }
        map.insert("series".into(), Value::Object(series));
        let body = serde_json::to_string(&Value::Object(map)).unwrap_or_default();
        write_atomic_0600(path, &body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(index: i64, ty: StreamType, lang: &str, title: Option<&str>) -> MediaStream {
        MediaStream {
            index,
            stream_type: ty,
            language: Some(lang.to_owned()),
            title: title.map(str::to_owned),
            ..MediaStream::default()
        }
    }

    fn source() -> MediaSource {
        MediaSource {
            id: "s1".to_owned(),
            media_streams: vec![
                stream(0, StreamType::Video, "und", None),
                stream(1, StreamType::Audio, "jpn", Some("Japanese")),
                stream(2, StreamType::Audio, "eng", Some("English")),
                stream(3, StreamType::Subtitle, "eng", Some("Full Subtitles")),
                stream(4, StreamType::Subtitle, "eng", Some("Signs & Songs")),
            ],
            ..MediaSource::default()
        }
    }

    #[test]
    fn choice_json_round_trip_like_dart() {
        // track_prefs.dart:146-212 shapes.
        let choice = TrackChoice {
            audio: Some(TrackPreference {
                stream_type: StreamType::Audio,
                language: Some("jpn".into()),
                title: Some("Japanese".into()),
                codec: Some("eac3".into()),
                channels: Some(2),
                ..TrackPreference::default()
            }),
            subtitle: Some(TrackPreference {
                stream_type: StreamType::Subtitle,
                language: Some("eng".into()),
                title: Some("Signs & Songs".into()),
                is_forced: true,
                is_hearing_impaired: true,
                ..TrackPreference::default()
            }),
            subtitles_off: false,
        };
        let value = choice.to_json_value();
        assert_eq!(value["audio"]["codec"], serde_json::json!("eac3"));
        assert_eq!(value["subtitle"]["forced"], serde_json::json!(true));
        assert_eq!(value["subtitle"]["hi"], serde_json::json!(true));
        assert_eq!(TrackChoice::from_json_value(&value), Some(choice));
        assert_eq!(TrackChoice::from_json_value(&serde_json::json!("nope")), None);
    }

    #[test]
    fn choose_tracks_maps_to_mpv_ids() {
        // track_prefs.dart:218-234.
        let src = source();
        let choice = TrackChoice {
            audio: Some(TrackPreference::from_stream(src.stream_at(1).unwrap())),
            subtitle: Some(TrackPreference::from_stream(src.stream_at(4).unwrap())),
            subtitles_off: false,
        };
        assert_eq!(choose_tracks(&choice, Some(&src)), (Some(1), Some(2), false));
        // Subtitles off wins over a subtitle preference.
        let off = TrackChoice {
            subtitles_off: true,
            ..choice.clone()
        };
        assert_eq!(choose_tracks(&off, Some(&src)), (Some(1), None, true));
        // No source: nothing to map (subtitles-off still applies).
        assert_eq!(choose_tracks(&choice, None), (None, None, false));
        assert_eq!(choose_tracks(&off, None), (None, None, true));
        // TrackChoice::of reads the same mapping back.
        let back = TrackChoice::of(Some(2), Some(1), Some(&src));
        assert_eq!(back.audio.as_ref().unwrap().language.as_deref(), Some("eng"));
        assert_eq!(back.subtitle.as_ref().unwrap().title.as_deref(), Some("Full Subtitles"));
        assert!(!back.subtitles_off);
        let none = TrackChoice::of(None, None, Some(&src));
        assert!(none.subtitles_off && none.audio.is_none());
    }

    #[test]
    fn store_series_then_global_and_persists() {
        let dir = std::env::temp_dir().join(format!("starsync-trackprefs-{}", std::process::id()));
        let path = dir.join("jellyfin-track-prefs.json");
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = TrackPrefsStore::load(path.clone());
        let choice = TrackChoice {
            subtitles_off: true,
            ..TrackChoice::default()
        };
        store.save(choice.clone(), Some("series1"));
        assert_eq!(store.choice_for(Some("series1")), Some(choice.clone()));
        assert_eq!(store.choice_for(Some("other")), Some(choice.clone()), "global fallback");
        assert_eq!(store.choice_for(None), Some(choice.clone()));
        let reloaded = TrackPrefsStore::load(path);
        assert_eq!(reloaded.choice_for(Some("series1")), Some(choice));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&reloaded.path.clone().unwrap()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn duplicate_vobsub_choice_keeps_its_ordinal() {
        let mut src = source();
        src.media_streams = vec![
            stream(3, StreamType::Subtitle, "eng", None),
            stream(4, StreamType::Subtitle, "eng", None),
        ];
        for s in &mut src.media_streams {
            s.codec = Some("dvd_subtitle".to_owned());
        }
        let track = |id: i64, selected: bool| mpv_session::Track {
            id,
            ty: mpv_session::TrackKind::Sub,
            title: String::new(),
            lang: "eng".to_owned(),
            codec: "dvd_subtitle".to_owned(),
            channels: None,
            selected,
            external: false,
            is_default: false,
            is_forced: false,
            is_hearing_impaired: false,
        };
        let tracks = vec![track(1, false), track(2, true)];
        let choice = TrackChoice::of_mpv(&tracks);
        assert_eq!(choice.subtitle.as_ref().unwrap().ordinal, Some(1));
        let json = choice.to_json_value();
        assert_eq!(json["subtitle"]["ordinal"], serde_json::json!(1));
        let back = TrackChoice::from_json_value(&json).expect("round trip");
        assert_eq!(back, choice);
        assert_eq!(choose_tracks(&back, Some(&src)), (None, Some(2), false));
    }

}
