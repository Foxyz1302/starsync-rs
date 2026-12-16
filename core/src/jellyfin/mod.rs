//! The Jellyfin domain types: item models, link recognition, track
//! matching and client identity — pure data and rules over
//! `serde_json::Value`, no HTTP, sockets or Rune. The ureq client
//! that speaks these shapes lives in the app (`src/jellyfin/`).
//!
//! A port of Dart `packages/core/lib/src/jellyfin/` (`models.dart`,
//! `links.dart`, `track_match.dart`, `client_info.dart`, plus the
//! query/report/episode-neighbour types from `client.dart`); the
//! HTTP transport (`http.dart`) and the REST calls themselves are
//! the app slice's.

pub mod client_info;
pub mod links;
pub mod models;
pub mod track_match;

pub use client_info::JellyfinClientInfo;
pub use links::{JellyfinLink, jellyfin_web_url, normalize_item_id, normalize_server_url, parse_jellyfin_link};
pub use models::{
    AuthResult, ImageRef, ImageType, ItemKind, ItemPage, ItemQuery, JellyfinItem, JellyfinUser,
    MediaSegment, MediaSource, MediaStream, PlaybackInfo, PlaybackReport, QuickConnectSession,
    SegmentType, ServerInfo, StreamType, UserData, episode_after, episode_before, filter, item_type,
    secs_to_ticks, sort_by, ticks_to_secs, TICKS_PER_SECOND,
};
pub use track_match::{TrackPreference, TrackSelection, match_track, match_tracks, normalize_language};

use std::collections::BTreeMap;

/// `report.jf` sanitisation, send side (Dart `jfAccessFromJson`,
/// protocol.dart:991-1003, caps the parse side the same way): drop
/// keys over 64 characters, keep at most 8 entries in the order
/// given (linked accounts first, the current item's access
/// overriding its linked entry in place, as Dart's
/// `{...linked, ref.serverId: access}` in session_coordinator.dart
/// `_jfAccessFor`). `None` when nothing survives — Dart omits the
/// field then. Key length is counted in characters; Dart counts
/// UTF-16 units, which agrees on the ASCII server ids this map
/// carries.
pub fn sanitize_jf_access(entries: &[(String, bool)]) -> Option<BTreeMap<String, bool>> {
    let mut out: BTreeMap<String, bool> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for (key, value) in entries {
        if key.chars().count() > 64 {
            continue;
        }
        if !out.contains_key(key) {
            order.push(key.clone());
        }
        out.insert(key.clone(), *value);
    }
    if out.is_empty() {
        return None;
    }
    let kept: BTreeMap<String, bool> = order
        .into_iter()
        .take(8)
        .map(|k| (k.clone(), out[&k]))
        .collect();
    Some(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jf_access_caps_at_eight_and_drops_long_keys() {
        // jellyfin_ref_test.dart:97-118 (parse side; the send-side
        // helper applies the same caps).
        let mut entries: Vec<(String, bool)> = vec![("ok".to_owned(), true), ("x".repeat(65), true)];
        for i in 0..20 {
            entries.push((format!("s{i}"), false));
        }
        let map = sanitize_jf_access(&entries).unwrap();
        assert_eq!(map.get("ok"), Some(&true));
        assert!(!map.contains_key(&"x".repeat(65)));
        assert_eq!(map.len(), 8);
        assert_eq!(sanitize_jf_access(&[]), None);
        assert_eq!(sanitize_jf_access(&[("x".repeat(65), true)]), None);
    }

    #[test]
    fn jf_override_keeps_linked_position() {
        // Dart {...linked, ref: access}: overriding a linked server
        // changes its value, not its place in the capped order.
        let mut entries: Vec<(String, bool)> = (0..8).map(|i| (format!("s{i}"), true)).collect();
        entries.push(("s0".to_owned(), false));
        let map = sanitize_jf_access(&entries).unwrap();
        assert_eq!(map.len(), 8);
        assert_eq!(map.get("s0"), Some(&false));
        assert_eq!(map.get("s7"), Some(&true));
    }
}
