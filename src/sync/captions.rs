//! Per-room English captions. The latest snapshot can arrive before mpv
//! opens, including on a reconnect or when a viewer is sitting out.
use super::link::LinkEvent;
use crate::media::bili::Playback;
use mpv_session::{ExternalSubtitle, Session};
use starsync_core::{ClientMsg, ServerMsg, captions::Captions};
use std::{fmt::Write as _, io::Write as _};
use tempfile::TempPath;

const ROOM: i64 = i64::MIN + 1;

#[derive(Default)]
pub(crate) struct Room {
    enabled: bool,
    member: String,
    instance: String,
    media: i64,
    sharing: bool,
    sent: Option<u64>,
    incoming: Option<Captions>,
    dirty: bool,
    file: Option<TempPath>,
    requested: bool,
    error: Option<&'static str>,
}

impl Room {
    pub fn event(&mut self, event: &LinkEvent) {
        match event {
            LinkEvent::Closed { .. } => self.enabled = false,
            LinkEvent::Frame(ServerMsg::Welcome(w)) => {
                let media = w.state.as_ref().map_or(0, |s| s.media_id);
                self.enabled = w.extra.get("liveCaptions").is_some_and(|v| v == true);
                // A short reconnect must not interrupt the publisher. The
                // same numeric media ID can also occur after a server restart.
                let resume = self.enabled
                    && w.resumed
                    && self.member == w.member_id
                    && !w.instance.is_empty()
                    && w.instance == self.instance
                    && media == self.media;
                let sharing = resume && self.sharing;
                self.reset(media);
                self.sharing = sharing;
                self.instance.clone_from(&w.instance);
                self.member.clone_from(&w.member_id);
            }
            LinkEvent::Frame(ServerMsg::State(s)) if self.media != s.media_id => {
                self.reset(s.media_id)
            }
            LinkEvent::Frame(ServerMsg::Captions(c))
                if self.enabled && self.media == c.media_id && c.valid() =>
            {
                if c.from_id == self.member {
                    return;
                }
                self.incoming = (!c.cues.is_empty()).then(|| c.clone());
                self.sharing = false;
                self.sent = None;
                self.dirty = true;
                self.error = None;
                if self.incoming.is_none() {
                    self.requested = false;
                }
            }
            _ => {}
        }
    }
    fn reset(&mut self, media: i64) {
        self.media = media;
        self.incoming = None;
        self.sharing = false;
        self.sent = None;
        self.requested = false;
        self.error = None;
        self.dirty = true;
    }

    pub fn label(&self, p: Option<&Playback>) -> Option<&'static str> {
        if !self.enabled {
            return None;
        }
        if let Some(e) = self.error {
            return Some(e);
        }
        if self.incoming.is_some() {
            return (!self.requested).then_some("English · Room translation");
        }
        if self.sharing {
            return Some("Stop sharing translation");
        }
        p.filter(|p| p.busy() || p.translation().is_some())
            .map(|_| "Share translation with room")
    }

    pub fn offered(&self) -> bool {
        self.incoming.is_some()
    }

    pub fn toggle(&mut self) {
        self.error = None;
        if self.incoming.is_some() {
            self.requested = true;
            self.dirty = true;
        } else {
            self.sharing = !self.sharing;
        }
    }

    pub fn outgoing(&mut self, p: Option<&Playback>) -> Option<ClientMsg> {
        if !self.enabled {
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
        let (version, path) = p?.translation()?;
        if self.sent == Some(version) {
            return None;
        }
        let Some(snapshot) = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| snapshot(self.media, &s))
        else {
            self.sharing = false;
            self.error = Some("Cannot share · Retry");
            return None;
        };
        self.sent = Some(version);
        Some(ClientMsg::Captions(snapshot))
    }

    pub fn apply(&mut self, session: Option<&mut Session>, opened: bool) -> bool {
        if opened || session.is_none() {
            self.file = None;
            self.dirty = self.requested;
        }
        let Some(session) = session else { return false };
        if !self.dirty || session.subtitles_pending() {
            return false;
        }
        // mpv can select an inactive track on sub-reload. Hold the latest
        // snapshot until the viewer selects the room track again.
        if self.requested && self.file.is_some() {
            let selected = session.current_track_ids().1;
            if !session
                .external_subtitle_ids()
                .iter()
                .any(|&(id, index)| index == ROOM && Some(id) == selected)
            {
                return false;
            }
        }
        self.dirty = false;
        if !self.requested {
            if self.file.take().is_some() {
                session.remove_local_subtitle(ROOM);
            }
        } else if let Some(c) = &self.incoming {
            if update(session, &mut self.file, c).is_err() {
                self.error = Some("Cannot load · Retry");
            }
        }
        true
    }
}

fn update(player: &mut Session, path: &mut Option<TempPath>, c: &Captions) -> std::io::Result<()> {
    let mut f = tempfile::Builder::new().suffix(".srt").tempfile()?;
    f.write_all(render(c).as_bytes())?;
    if let Some(target) = path {
        f.persist(target)?;
        if !player.reload_local_subtitle(ROOM) {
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

fn snapshot(media_id: i64, srt: &str) -> Option<Captions> {
    fn ms(s: &str) -> Option<u64> {
        let mut parts = s.split([':', ',']);
        let mut number = || parts.next()?.parse::<u64>().ok();
        let (h, m, s, ms) = (number()?, number()?, number()?, number()?);
        (h < 100 && m < 60 && s < 60 && ms < 1000).then(|| ((h * 60 + m) * 60 + s) * 1000 + ms)
    }
    let mut c = Captions {
        media_id,
        from_id: String::new(),
        cues: vec![],
    };
    for block in srt.trim().split("\n\n") {
        let mut lines = block.lines();
        let (start, end) = lines.nth(1)?.split_once(" --> ")?;
        c.cues
            .push((ms(start)?, ms(end)?, lines.collect::<Vec<_>>().join(" ")));
    }
    (c.valid() && !c.cues.is_empty()).then_some(c)
}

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
    fn guest_selects_replay_before_open_and_off_survives_updates() {
        let mut room = Room::default();
        let event = |v| LinkEvent::Frame(serde_json::from_value(v).unwrap());
        room.event(&event(serde_json::json!({"t":"welcome","memberId":"m2","liveCaptions":true,"state":{"mediaId":3}})));
        let mut c = snapshot(3, "1\n00:00:00,000 --> 00:00:04,000\nFirst\n\n").unwrap();
        c.from_id = "m1".into();
        let receive = |room: &mut Room, c: &Captions| {
            room.event(&LinkEvent::Frame(ServerMsg::Captions(c.clone())))
        };
        receive(&mut room, &c);
        room.apply(None, false);
        assert!(room.label(None).is_some());
        room.toggle();
        let mut s = Session::open_sw(
            "av://lavfi:color=c=black:size=640x360:rate=24:duration=20".into(),
            vec![],
            (640, 360),
            Arc::new(|| {}),
            SessionOptions::silent(),
        )
        .unwrap();
        room.apply(Some(&mut s), true);
        let start = Instant::now();
        while s.subtitles_pending() {
            s.poll();
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            s.tracks()
                .iter()
                .any(|t| t.selected && t.title == "Room translation")
        );
        s.select_track(TrackKind::Sub, None);
        c.cues.push((4000, 9000, "Second".into()));
        receive(&mut room, &c);
        room.apply(Some(&mut s), false);
        assert_eq!(s.current_track_ids().1, None);
        assert_eq!(s.external_subtitle_ids().len(), 1);
        let id = s.external_subtitle_ids()[0].0;
        s.select_track(TrackKind::Sub, Some(id));
        room.apply(Some(&mut s), false);
        assert_eq!(s.current_track_ids().1, Some(id));
        assert!(
            std::fs::read_to_string(room.file.as_ref().unwrap())
                .unwrap()
                .contains("Second")
        );
        room.event(&event(serde_json::json!({"t":"state","mediaId":4})));
        receive(&mut room, &c);
        room.apply(Some(&mut s), false);
        assert!(room.file.is_none() && !room.offered());
        assert!(s.external_subtitle_ids().is_empty());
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
