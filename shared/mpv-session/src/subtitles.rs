//! External tracks belong to one engine. Network-backed sub-add may
//! block, so attach serially off the UI thread after demux starts.
use super::{Session, TrackKind, meta};
use std::sync::mpsc;

/// A caller's stable stream index and the metadata to show in mpv.
/// The URL can contain private query parameters. Do not log it.
#[derive(Clone)]
pub struct ExternalSubtitle {
    pub index: i64,
    pub url: String,
    pub title: String,
    pub language: String,
}

#[derive(Default)]
pub(super) struct Subtitles {
    pub(super) tracks: Vec<ExternalSubtitle>,
    pub(super) preferred: Option<i64>,
    results: Option<mpsc::Receiver<(i64, i64)>>,
    ids: Vec<(i64, i64)>,
    started: usize,
    reloaded: Vec<i64>,
    deferred: Vec<i64>,
    lifetime: std::sync::Arc<()>,
}

impl Session {
    pub fn attach_subtitles(&mut self, tracks: Vec<ExternalSubtitle>, preferred: Option<i64>) {
        self.1 = Subtitles {
            tracks,
            preferred,
            ..Default::default()
        };
    }

    pub fn external_subtitle_ids(&self) -> &[(i64, i64)] {
        &self.1.ids
    }

    /// Queue another local track without reattaching the existing ones. A later
    /// manual pick clears the pending automatic selection.
    pub fn append_subtitle(&mut self, track: ExternalSubtitle) {
        self.1.preferred = Some(track.index);
        self.1.tracks.push(track);
    }

    /// Called only after the external track worker has drained.
    pub fn remove_local_subtitle(&mut self, index: i64) {
        if self.subtitles_pending() {
            return;
        }
        if let Some(&(id, _)) = self.1.ids.iter().find(|(_, i)| *i == index) {
            let engine = match &self.0 {
                super::Backend::Exported(s) => &s.engine,
                super::Backend::Sw(s) => &s.engine,
            };
            let _ = engine.command("sub-remove", &[&id.to_string()]);
        }
        self.1.ids.retain(|(_, i)| *i != index);
        self.1.tracks.retain(|t| t.index != index);
        self.1.started = self.1.tracks.len();
        self.1.deferred.retain(|i| *i != index);
        self.1.reloaded.retain(|i| *i != index);
        if self.1.preferred == Some(index) {
            self.1.preferred = None;
        }
    }

    /// Refresh an already attached local SRT after an atomic replacement.
    pub fn reload_local_subtitle(&mut self, index: i64) -> bool {
        let Some(&(id, _)) = self.1.ids.iter().find(|(_, i)| *i == index) else {
            return false;
        };
        // mpv selects the track on sub-reload, even with subtitles off.
        // Coalesce inactive updates until the viewer returns to this track.
        if self.current_track_ids().1 != Some(id) {
            if !self.1.deferred.contains(&index) {
                self.1.deferred.push(index);
            }
            return true;
        }
        self.reload_attached(id, index)
    }

    pub(super) fn refresh_deferred(&mut self, id: i64) {
        if let Some(&(_, index)) = self.1.ids.iter().find(|(sid, _)| *sid == id) {
            if self.1.deferred.contains(&index) {
                self.reload_attached(id, index);
            }
        }
    }

    fn reload_attached(&mut self, id: i64, index: i64) -> bool {
        let engine = match &self.0 {
            super::Backend::Exported(s) => &s.engine,
            super::Backend::Sw(s) => &s.engine,
        };
        if engine.command("sub-reload", &[&id.to_string()]).is_err() {
            return false;
        }
        if !self.1.reloaded.contains(&index) {
            self.1.reloaded.push(index);
        }
        self.1.deferred.retain(|i| *i != index);
        true
    }

    // mpv discards the sub-add title and language on sub-reload.
    pub(super) fn restore_reloaded_metadata(&self, tracks: &mut [meta::Track]) {
        for &index in &self.1.reloaded {
            let Some(&(id, _)) = self.1.ids.iter().find(|(_, i)| *i == index) else {
                continue;
            };
            let Some(source) = self.1.tracks.iter().find(|s| s.index == index) else {
                continue;
            };
            if let Some(track) = tracks
                .iter_mut()
                .find(|t| t.ty == TrackKind::Sub && t.id == id)
            {
                track.title.clone_from(&source.title);
                track.lang.clone_from(&source.language);
            }
        }
    }

    pub fn subtitles_pending(&self) -> bool {
        self.1.started < self.1.tracks.len() || self.1.results.is_some()
    }

    pub(super) fn poll_subtitles(&mut self) {
        if self.1.tracks.is_empty() {
            return;
        }
        if self.1.results.is_none()
            && self.1.started < self.1.tracks.len()
            && self.position().is_some()
        {
            let tracks = self.1.tracks[self.1.started..].to_vec();
            self.1.started = self.1.tracks.len();
            let engine = match &self.0 {
                super::Backend::Exported(s) => s.engine.clone(),
                super::Backend::Sw(s) => s.engine.clone(),
            };
            let (tx, rx) = mpsc::channel();
            self.1.results = Some(rx);
            let lifetime = std::sync::Arc::downgrade(&self.1.lifetime);
            let _ = std::thread::Builder::new()
                .name("mpv-subtitles".into())
                .spawn(move || {
                    let mut known = meta::read_tracks(&engine);
                    for track in tracks {
                        if lifetime.upgrade().is_none() {
                            break;
                        }
                        if engine
                            .command(
                                "sub-add",
                                &[&track.url, "auto", &track.title, &track.language],
                            )
                            .is_err()
                        {
                            continue;
                        }
                        let current = meta::read_tracks(&engine);
                        if let Some(added) = current.iter().find(|t| {
                            t.ty == TrackKind::Sub
                                && t.external
                                && !known.iter().any(|old| old.ty == t.ty && old.id == t.id)
                        }) {
                            if tx.send((added.id, track.index)).is_err() {
                                break;
                            }
                        }
                        known = current;
                    }
                });
        }
        while let Some(rx) = &self.1.results {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.1.results = None;
                    break;
                }
            };
            self.1.ids.push(result);
            if self.1.preferred == Some(result.1) {
                self.set_subtitle_track(Some(result.0));
            }
        }
    }
}
