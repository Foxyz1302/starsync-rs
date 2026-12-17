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
    started: bool,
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

    pub(super) fn poll_subtitles(&mut self) {
        if self.1.tracks.is_empty() {
            return;
        }
        if !self.1.started && self.position().is_some() {
            self.1.started = true;
            let engine = match &self.0 {
                super::Backend::Exported(s) => s.engine.clone(),
                super::Backend::Sw(s) => s.engine.clone(),
            };
            let (tx, rx) = mpsc::channel();
            self.1.results = Some(rx);
            let lifetime = std::sync::Arc::downgrade(&self.1.lifetime);
            let tracks = self.1.tracks.clone();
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
        while let Some(result) = self.1.results.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.1.ids.push(result);
            if self.1.preferred == Some(result.1) {
                self.set_subtitle_track(Some(result.0));
            }
        }
    }
}
