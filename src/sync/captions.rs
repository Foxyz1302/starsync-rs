//! Per-room English captions. The latest snapshot can arrive before mpv
//! opens, including on a reconnect or when a viewer is sitting out.
use super::link::LinkEvent;
use crate::media::bili::{Playback, SubtitleReloadCompat};
use mpv_session::{ExternalSubtitle, Session};
use starsync_core::{ClientMsg, ServerMsg, captions::Captions};
use std::{fmt::Write as _, io::Write as _};
use tempfile::{NamedTempFile, TempPath};
use std::sync::{Arc, mpsc};

struct Preparing {
    snapshot: Arc<Captions>,
    result: mpsc::Receiver<std::io::Result<NamedTempFile>>,
}

const ROOM: i64 = i64::MIN + 1;

#[derive(Default, PartialEq, Eq)]
enum Support {
    #[default]
    Offline,
    Unavailable,
    Enabled,
}

#[derive(Default)]
pub(crate) struct Room {
    support: Support,
    member: String,
    instance: String,
    media: i64,
    sharing: bool,
    sent: Option<u64>,
    incoming: Option<Arc<Captions>>,
    preparing: Option<Preparing>,
    dirty: bool,
    file: Option<TempPath>,
    // A viewer's explicit Off or other track wins even if the first
    // snapshot arrives late or is replayed after a reconnect.
    prefer_local: bool,
    error: Option<&'static str>,
}

impl Room {
    pub fn event(&mut self, event: &LinkEvent) {
        match event {
            LinkEvent::Closed { .. } => self.support = Support::Offline,
            LinkEvent::Frame(ServerMsg::Welcome(w)) => {
                let media = w.state.as_ref().map_or(0, |s| s.media_id);
                self.support = if w.extra.get("liveCaptions").is_some_and(|v| v == true) {
                    Support::Enabled
                } else {
                    Support::Unavailable
                };
                // A short reconnect must not interrupt the publisher. The
                // same numeric media ID can also occur after a server restart.
                let resume = self.enabled()
                    && w.resumed
                    && self.member == w.member_id
                    && !w.instance.is_empty()
                    && w.instance == self.instance
                    && media == self.media;
                let sharing = resume && self.sharing;
                let prefer_local = resume && self.prefer_local;
                self.reset(media);
                self.sharing = sharing;
                self.prefer_local = prefer_local;
                self.instance.clone_from(&w.instance);
                self.member.clone_from(&w.member_id);
            }
            LinkEvent::Frame(ServerMsg::State(s)) if self.media != s.media_id => {
                self.reset(s.media_id)
            }
            LinkEvent::Frame(ServerMsg::Captions(c))
                if self.enabled() && self.media == c.media_id && c.valid() =>
            {
                if c.from_id == self.member {
                    return;
                }
                self.incoming = (!c.cues.is_empty()).then(|| Arc::new(c.clone()));
                if self.incoming.is_none() { self.preparing = None; }
                self.sharing = false;
                self.sent = None;
                self.dirty = true;
                self.error = None;
            }
            _ => {}
        }
    }
    fn reset(&mut self, media: i64) {
        self.media = media;
        self.incoming = None;
        self.preparing = None;
        self.sharing = false;
        self.sent = None;
        self.prefer_local = false;
        self.error = None;
        self.dirty = true;
    }

    pub fn enabled(&self) -> bool {
        self.support == Support::Enabled
    }

    pub fn label(&self, p: Option<&Playback>) -> Option<&'static str> {
        let local = p.is_some_and(|p| p.busy() || p.translation().is_some());
        match self.support {
            Support::Offline => return None,
            Support::Unavailable => return local.then_some("Server lacks subtitle sharing"),
            Support::Enabled => {}
        }
        if let Some(e) = self.error {
            return Some(e);
        }
        if self.incoming.is_some() {
            return (self.prefer_local && self.file.is_none())
                .then_some("English · Room translation");
        }
        if self.sharing {
            return Some("Stop sharing translation");
        }
        local.then_some("Share translation with room")
    }

    pub fn offered(&self) -> bool {
        self.incoming.is_some()
    }

    fn is_room_track(session: &Session, id: Option<i64>) -> bool {
        session
            .external_subtitle_ids()
            .iter()
            .any(|&(sid, index)| index == ROOM && Some(sid) == id)
    }

    pub fn picked_subtitle(&mut self, session: &Session, id: Option<i64>) {
        self.prefer_local = !Self::is_room_track(session, id);
    }

    pub fn toggle(&mut self) {
        if !self.enabled() {
            return;
        }
        self.error = None;
        if self.incoming.is_some() {
            self.prefer_local = false;
            self.dirty = true;
        } else {
            self.sharing = !self.sharing;
        }
    }

    pub fn outgoing(&mut self, p: Option<&Playback>) -> Option<ClientMsg> {
        if !self.enabled() {
            return None;
        }
        if !self.sharing {
            self.sent.take()?;
            return Some(ClientMsg::Captions(Captions {
                media_id: self.media,
                from_id: String::new(),
                cues: vec![],
            }));
        }
        let (version, snapshot) = p?.translation()?;
        if self.sent == Some(version) {
            return None;
        }
        let Some(mut snapshot) = snapshot.cloned() else {
            self.sharing = false;
            self.error = Some("Cannot share · Retry");
            return None;
        };
        snapshot.media_id = self.media;
        self.sent = Some(version);
        Some(ClientMsg::Captions(snapshot))
    }

    pub fn apply(&mut self, session: Option<&mut Session>, opened: bool, wake: Option<&rune::Waker>) -> bool {
        if opened || session.is_none() {
            self.file = None;
            self.dirty = self.incoming.is_some();
        }
        let Some(session) = session else { return false };
        if session.take_subtitle_reload_error(ROOM) && !self.dirty {
            self.error = Some("Cannot load · Retry");
            return true;
        }
        if !self.dirty || session.subtitles_pending() {
            return false;
        }
        if let Some(c) = &self.incoming {
            // mpv can select an inactive track on sub-reload. Hold updates
            // until the viewer explicitly returns to the shared track.
            if self.prefer_local
                || (self.file.is_some()
                    && !Self::is_room_track(session, session.current_track_ids().1))
            {
                return false;
            }
            // Only one temporary file in flight. Superseded snapshots
            // never replace the visible track, including after a reconnect.
            if let Some(job) = &self.preparing {
                let result = match job.result.try_recv() {
                    Ok(result) => result,
                    Err(mpsc::TryRecvError::Empty) => return false,
                    Err(_) => Err(std::io::Error::other("caption worker stopped")),
                };
                let current = Arc::ptr_eq(&job.snapshot, c);
                self.preparing = None;
                if current {
                    if result.and_then(|f| update(session, &mut self.file, f)).is_err() {
                        self.error = Some("Cannot load · Retry");
                    }
                    self.dirty = false;
                    return true;
                }
            }
            let (tx, result) = mpsc::channel();
            let snapshot = Arc::clone(c);
            let wake = wake.cloned();
            if std::thread::Builder::new().name("room-captions".into()).spawn(move || {
                let file = prepare(&snapshot);
                if tx.send(file).is_ok() {
                    if let Some(wake) = wake { wake(); }
                }
            }).is_ok() {
                self.preparing = Some(Preparing { snapshot: Arc::clone(c), result });
                return false;
            } else {
                self.error = Some("Cannot load · Retry");
            }
        } else if self.file.take().is_some() {
            session.remove_local_subtitle(ROOM);
        }
        self.dirty = false;
        true
    }
}

fn prepare(c: &Captions) -> std::io::Result<NamedTempFile> {
    let mut f = tempfile::Builder::new().suffix(".srt").tempfile()?;
    f.write_all(render(c).as_bytes())?;
    Ok(f)
}

fn update(player: &mut Session, path: &mut Option<TempPath>, f: NamedTempFile) -> std::io::Result<()> {
    if let Some(target) = path {
        f.persist(target)?;
        if !player.queue_local_subtitle_reload(ROOM) {
            return Err(std::io::Error::other("subtitle reload"));
        }
    } else {
        player.append_subtitle(ExternalSubtitle {
            index: ROOM,
            url: f.path().to_string_lossy().into_owned(),
            title: "Room translation".into(),
            language: "eng".into(),
        });
        *path = Some(f.into_temp_path());
    }
    Ok(())
}

#[cfg(test)]
use crate::media::bili::snapshot;

// Only render plain dialogue. Never accept URLs, files or subtitle styles from peers.
fn render(c: &Captions) -> String {
    fn stamp(t: u64) -> String {
        format!(
            "{:02}:{:02}:{:02},{:03}",
            t / 3600000,
            t / 60000 % 60,
            t / 1000 % 60,
            t % 1000
        )
    }
    let mut s = String::new();
    for (i, (a, b, text)) in c.cues.iter().enumerate() {
        let line = text.replace(['{', '}', '<', '>', '\\'], " ");
        let _ = writeln!(s, "{}\n{} --> {}\n{}\n", i + 1, stamp(*a), stamp(*b), line);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpv_session::{SessionOptions, TrackKind};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    #[test]
    fn guest_auto_selects_replay_before_open_and_off_survives_updates() {
        let mut room = Room::default();
        let event = |v| LinkEvent::Frame(serde_json::from_value(v).unwrap());
        room.event(&event(serde_json::json!({"t":"welcome","memberId":"m2","liveCaptions":true,"state":{"mediaId":3}})));
        let mut c = snapshot(3, "1\n00:00:00,000 --> 00:00:04,000\nFirst\n\n").unwrap();
        c.from_id = "m1".into();
        let receive = |room: &mut Room, c: &Captions| {
            room.event(&LinkEvent::Frame(ServerMsg::Captions(c.clone())))
        };
        receive(&mut room, &c);
        room.apply(None, false, None);
        assert!(room.offered() && room.label(None).is_none());
        let mut s = Session::open_sw(
            "av://lavfi:color=c=black:size=640x360:rate=24:duration=20".into(),
            vec![],
            (640, 360),
            Arc::new(|| {}),
            SessionOptions::silent(),
        )
        .unwrap();
        room.apply(Some(&mut s), true, None);
        let start = Instant::now();
        while room.dirty || s.subtitles_pending() {
            s.poll();
            room.apply(Some(&mut s), false, None);
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            s.tracks()
                .iter()
                .any(|t| t.selected && t.title == "Room translation")
        );
        room.picked_subtitle(&s, None);
        s.select_track(TrackKind::Sub, None);
        c.cues.push((4000, 9000, "Second".into()));
        receive(&mut room, &c);
        room.apply(Some(&mut s), false, None);
        assert_eq!(s.current_track_ids().1, None);
        assert_eq!(s.external_subtitle_ids().len(), 1);
        let id = s.external_subtitle_ids()[0].0;
        room.picked_subtitle(&s, Some(id));
        s.select_track(TrackKind::Sub, Some(id));
        room.apply(Some(&mut s), false, None);
        assert!(room.preparing.is_some());
        c.cues.push((9000, 10000, "Newest".into()));
        receive(&mut room, &c);
        let start = Instant::now();
        while room.dirty || s.subtitles_pending() {
            s.poll();
            room.apply(Some(&mut s), false, None);
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(s.current_track_ids().1, Some(id));
        assert!(
            std::fs::read_to_string(room.file.as_ref().unwrap())
                .unwrap()
                .contains("Newest")
        );
        room.event(&event(serde_json::json!({"t":"state","mediaId":4})));
        receive(&mut room, &c);
        room.apply(Some(&mut s), false, None);
        assert!(room.file.is_none() && !room.offered());
        assert!(s.external_subtitle_ids().is_empty());
    }

    #[test]
    fn viewer_choice_before_sharing_survives_replay_but_not_new_media() {
        let mut room = Room::default();
        let welcome = |id| {
            LinkEvent::Frame(
                serde_json::from_value(serde_json::json!({
                    "t":"welcome", "memberId":"m2", "instance":"server", "resumed":true,
                    "liveCaptions":true, "state":{"mediaId":id}
                }))
                .unwrap(),
            )
        };
        let mut session = Session::open_sw(
            "av://lavfi:color=size=320x180:duration=10".into(),
            vec![],
            (320, 180),
            Arc::new(|| {}),
            SessionOptions::silent(),
        )
        .unwrap();
        for choice in [None, Some(2)] {
            room.event(&welcome(3));
            room.picked_subtitle(&session, choice);
            let mut c = snapshot(3, "1\n00:00:00,000 --> 00:00:04,000\nFirst").unwrap();
            c.from_id = "m1".into();
            let receive = |room: &mut Room, c: &Captions| {
                room.event(&LinkEvent::Frame(ServerMsg::Captions(c.clone())));
            };
            receive(&mut room, &c);
            assert_eq!(room.label(None), Some("English · Room translation"));
            assert!(!room.apply(Some(&mut session), false, None));
            assert!(!session.subtitles_pending());
            room.event(&welcome(3));
            receive(&mut room, &c);
            assert_eq!(room.label(None), Some("English · Room translation"));
            room.toggle();
            assert!(room.offered() && room.label(None).is_none());
            room.picked_subtitle(&session, choice);
            room.event(&welcome(4));
            c.media_id = 4;
            receive(&mut room, &c);
            assert!(room.offered() && room.label(None).is_none());
        }
    }

    #[test]
    fn sharing_is_opt_in_and_scoped_to_one_instance_and_media() {
        let mut room = Room::default();
        let welcome = |instance: &str| {
            LinkEvent::Frame(
                serde_json::from_value(serde_json::json!({
                    "t":"welcome","liveCaptions":true,"instance":instance,"resumed":true,
                    "memberId":"m1","state":{"mediaId":2}
                }))
                .unwrap(),
            )
        };
        room.event(&welcome("one"));
        assert!(!room.sharing);
        room.toggle();
        room.event(&welcome("one"));
        assert!(room.sharing);
        room.event(&welcome("two"));
        assert!(!room.sharing);
        room.toggle();
        room.event(&LinkEvent::Frame(ServerMsg::State(
            starsync_core::StateBroadcast {
                media_id: 3,
                ..Default::default()
            },
        )));
        assert!(!room.sharing);
    }

    #[test]
    fn validate_timing_and_keep_dialogue_plain() {
        assert!(snapshot(1, "1\n00:00:02,000 --> 00:00:01,000\nOops").is_none());
        let mut c = snapshot(1, "1\n00:00:00,010 --> 00:00:01,000\n<i>Yes</i>").unwrap();
        assert!(!render(&c).contains('<'));
        c.cues[0].2.push('\n');
        assert!(!c.valid());
    }
}
