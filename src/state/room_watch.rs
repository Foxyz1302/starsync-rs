//! Device history for connected playback. The room owns the playhead:
//! previous progress contributes credit but must never trigger a group seek.
use super::State;
use sha2::{Digest, Sha256};
use starsync_core::{
    MediaOrigin, Presence, state_diff::local_play_allowed, watch_session::WatchSession,
};

#[derive(Default)]
pub(super) struct RoomWatch {
    current: Option<Opening>,
    // The home server acknowledges a hosted file before broadcasting the swap.
    hosted: Option<(i64, String, String, i64)>,
}

struct Opening {
    id: i64,
    key: String,
    ending_start: Option<f64>,
    title: String,
    watch: WatchSession,
    runtime: f64,
    next_scan: Option<std::sync::mpsc::Receiver<Option<starsync_core::LocalNext>>>,
    counting: bool,
    sampled: i64,
}

fn link_key(url: &str) -> String {
    // Signed URLs and query parameters must not enter the history file.
    format!("link:{:x}", Sha256::digest(url.as_bytes()))
}

impl State {
    pub(super) fn expect_hosted_watch(&mut self, path: String, name: String, size: i64) {
        let previous = self
            .sync
            .as_ref()
            .and_then(|s| s.coord.last_state())
            .map_or(-1, |s| s.media_id);
        self.room_watch.hosted = Some((previous, path, name, size));
    }

    /// The accepted opening owns the path for both hosted and relayed
    /// files. Dropping it on swap also discards any late scan result.
    pub(super) fn poll_file_next(
        &mut self,
        id: i64,
    ) -> std::task::Poll<Option<starsync_core::LocalNext>> {
        use std::sync::mpsc::{self, TryRecvError};
        use std::task::Poll;
        let Some(opening) = self.room_watch.current.as_mut().filter(|w| w.id == id) else {
            return Poll::Pending;
        };
        let Some(path) = opening.key.strip_prefix("file:") else {
            return Poll::Ready(None);
        };
        if let Some(rx) = &opening.next_scan {
            return match rx.try_recv() {
                Ok(next) => Poll::Ready(next),
                Err(TryRecvError::Empty) => Poll::Pending,
                Err(TryRecvError::Disconnected) => Poll::Ready(None),
            };
        }
        for lib in self.files_libs.values() {
            if let Some(next) = starsync_core::next_after_path(lib, path) {
                return Poll::Ready(Some(next));
            }
        }
        // A dropped file may be outside the indexed library. Keep the
        // recursive directory walk off the player thread.
        let path = path.to_owned();
        let wake = self.waker.clone();
        let (tx, rx) = mpsc::channel();
        opening.next_scan = Some(rx);
        std::thread::spawn(move || {
            if tx.send(State::scan_next_episode(&path)).is_ok()
                && let Some(wake) = wake
            {
                wake();
            }
        });
        Poll::Pending
    }

    fn save_room_watch(&mut self, now: i64) {
        let Some(w) = &self.room_watch.current else {
            return;
        };
        if w.watch.time_in <= 0.0 {
            return;
        }
        let verdict = w.watch.verdict(w.runtime, w.ending_start);
        self.watch_store
            .record_key(w.key.clone(), &verdict, &w.title, now);
    }

    /// Use the same Outro / ED precedence as Skip ED. Keep the result
    /// with this opening so a replacement cannot lend it different marks.
    pub(crate) fn sample_watch_timeline(&mut self) {
        let Some(room) = self.sync.as_ref().and_then(|side| side.coord.last_state()) else {
            return;
        };
        let Some(media) = room.media.as_ref().filter(|m| !m.live) else {
            return;
        };
        let id = room.media_id;
        let jellyfin = media.jellyfin.is_some();
        let segments = if jellyfin && self.jf_adjacent_for == Some(id) {
            self.segments.as_slice()
        } else {
            &[]
        };
        let ending = starsync_core::ending_range(segments, &self.marked_chapters()).map(|r| r.start);
        if jellyfin {
            if let Some(playback) = self.sync.as_mut().and_then(|side| side.jellyfin.as_mut()) {
                playback.watch_timeline(self.duration, ending);
            }
        } else if let Some(w) = self.room_watch.current.as_mut().filter(|w| w.id == id) {
            w.ending_start = ending;
        }
    }

    pub(crate) fn close_room_watch(&mut self) {
        self.save_room_watch(crate::sync::now_ms());
        self.room_watch = RoomWatch::default();
    }

    pub(crate) fn poll_room_watch(&mut self, now: i64) {
        let Some(side) = &self.sync else { return };
        let Some(room) = side.coord.last_state() else {
            return;
        };
        let id = room.media_id;
        let media = room
            .media
            .as_ref()
            .filter(|m| m.jellyfin.is_none() && !m.live);
        let present = side.conn.state().online() && side.coord.own_presence() == Presence::In;
        let playing = present
            && room.transport == "playing"
            && local_play_allowed(room, side.coord.own_member_id())
            && self.session.as_ref().is_some_and(|p| !p.is_paused());
        let new = self.room_watch.current.as_ref().is_none_or(|w| w.id != id);
        if new || media.is_none() {
            let mut opening = None;
            let hosted = if self
                .room_watch
                .hosted
                .as_ref()
                .is_some_and(|(prev, ..)| *prev != id)
            {
                self.room_watch.hosted.take()
            } else {
                None
            };
            if let Some(m) = media {
                let key = match side.coord.own_origin_for_current() {
                    Some(MediaOrigin::File { path }) => format!("file:{path}"),
                    Some(MediaOrigin::Link { url, .. }) => link_key(&url),
                    _ if m.url.is_some() => link_key(m.url.as_deref().unwrap()),
                    _ => match hosted {
                        Some((_, path, name, size))
                            if m.relay.is_none()
                                && m.name == name
                                && m.size == size
                                && m.swap_by
                                    .as_deref()
                                    .is_none_or(|who| who == side.coord.own_member_id()) =>
                        {
                            format!("file:{path}")
                        }
                        _ => format!("media:{}|{}", m.name, m.size),
                    },
                };
                let title = if key.starts_with("link:") || m.name.contains("://") {
                    "Web link".to_string()
                } else {
                    m.name.clone()
                };
                opening = Some((key, title, m.duration));
            }
            self.save_room_watch(now);
            self.room_watch.current = opening.map(|(key, title, runtime)| {
                let before = self.watch_store.entry_for_key(&key);
                let watch = WatchSession::with_options(
                    before.is_some_and(|e| e.played),
                    before.map_or(0., |e| e.resume_at),
                    10.,
                );
                Opening {
                    id,
                    key,
                    title,
                    runtime,
                    watch,
                    next_scan: None,
                    counting: false,
                    ending_start: None,
                    sampled: 0,
                }
            });
        }
        let Some(w) = &mut self.room_watch.current else {
            return;
        };
        if playing == w.counting && now - w.sampled < 500 {
            return;
        }
        let pos = self.session.as_ref().and_then(|p| p.position());
        let counting = playing && pos.is_some();
        let stopped = w.counting && !counting;
        if let Some(d) = self
            .session
            .as_ref()
            .and_then(|p| p.duration())
            .filter(|d| *d > 0.)
        {
            w.runtime = d;
        }
        w.watch.sample(
            pos.unwrap_or_default(),
            counting,
            present && pos.is_some(),
            now,
        );
        w.sampled = now;
        w.counting = counting;
        if stopped {
            self.save_room_watch(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_link_history_uses_a_stable_opaque_key() {
        let url = "https://example.invalid/movie?signature=private";
        let key = link_key(url);
        assert_eq!(key, link_key(url));
        assert_ne!(key, link_key("https://example.invalid/movie"));
        assert!(key.starts_with("link:") && !key.contains("private"));
    }
}
