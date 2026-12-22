//! Local, silent seek feedback. Never post to the activity or system channels.
use super::State;
use starsync_core::{StateBroadcast, format_clock, parse_iso8601_utc_ms};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Relative,
    Absolute,
    Opening,
    Ending,
    Live,
    Remote,
}

pub(crate) struct Sample {
    media: i64,
    event: i64,
    position: f64,
    stamp: Option<i64>,
    playing: bool,
    behind: f64,
}

impl State {
    pub(crate) fn live_seek_notice(&mut self, from: Option<f64>, to: f64) {
        let Some(side) = &self.sync else { return };
        let (Some(st), Some(from)) = (side.coord.last_state(), from) else {
            return;
        };
        let now = side.coord.server_now_ms(crate::sync::now_ms());
        if let Some(target) = starsync_core::clamp_live_seek(st, to, now) {
            let live = starsync_core::seek_goes_live(st, to, now);
            self.local_seek_notice(from, target, if live { Kind::Live } else { Kind::Relative });
        }
    }

    pub(crate) fn local_seek_notice(&mut self, from: f64, to: f64, kind: Kind) {
        if !self.settings.seek_popups {
            return;
        }
        let (id, media) = self
            .sync
            .as_ref()
            .map(|s| {
                (
                    s.coord.own_member_id().to_owned(),
                    s.coord.last_state().map(|st| st.media_id),
                )
            })
            .unwrap_or_default();
        let name = self
            .sync
            .as_ref()
            .and_then(|s| {
                s.coord
                    .members()
                    .iter()
                    .find(|m| m.id == id)
                    .map(|m| m.name.clone())
            })
            .unwrap_or_else(|| self.profile_name());
        self.seek_notice(id, name, media, from, to, kind, self.ui_clock);
    }

    pub(super) fn detect_seek(&mut self, st: &StateBroadcast, own: &str, now: f64) -> bool {
        let Some(media) = &st.media else {
            self.seek_sample = None;
            return false;
        };
        if self
            .seek_sample
            .as_ref()
            .is_some_and(|s| s.media == st.media_id && s.event == st.event_id)
        {
            return false;
        }
        let stamp = parse_iso8601_utc_ms(&st.server_time);
        let previous = self.seek_sample.replace(Sample {
            media: st.media_id,
            event: st.event_id,
            position: st.position,
            stamp,
            playing: st.transport == "playing",
            behind: st.behind,
        });
        let Some(prev) = previous.filter(|p| p.media == st.media_id) else {
            self.toasts.clear_seeks();
            return false;
        };
        let Some(id) = st
            .seek_by
            .as_deref()
            .filter(|id| !id.is_empty() && *id != own)
        else {
            return false;
        };
        if !self.settings.seek_popups {
            return false;
        }
        let Some(member) = st.members.iter().find(|m| m.id == id) else {
            return false;
        };
        let elapsed = stamp.zip(prev.stamp).map_or(0., |(end, start)| {
            end.saturating_sub(start).max(0) as f64 / 1000.
        });
        let (from, to, kind) = if media.live {
            let behind = prev.behind + if prev.playing { 0. } else { elapsed };
            if (behind - st.behind).abs() < 2. {
                return false;
            }
            (
                -behind,
                -st.behind,
                if st.behind <= 0.5 {
                    Kind::Live
                } else {
                    Kind::Relative
                },
            )
        } else {
            let from = prev.position + if prev.playing { elapsed } else { 0. };
            (from, st.position, Kind::Remote)
        };
        self.seek_notice(
            id.into(),
            member.name.clone(),
            Some(st.media_id),
            from,
            to,
            kind,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn seek_notice(
        &mut self,
        id: String,
        name: String,
        media: Option<i64>,
        from: f64,
        to: f64,
        kind: Kind,
        now: f64,
    ) -> bool {
        if !from.is_finite() || !to.is_finite() {
            return false;
        }
        let chapter = if matches!(kind, Kind::Absolute | Kind::Remote) {
            let tolerance = if kind == Kind::Remote { 2. } else { 0.01 };
            self.marked_chapters()
                .into_iter()
                .find(|c| (c.start - to).abs() <= tolerance)
                .map(|c| {
                    if c.title.is_empty() {
                        format!("chapter {}", c.index + 1)
                    } else {
                        format!("“{}”", c.title)
                    }
                })
        } else {
            None
        };
        self.toasts.show_seek(
            id,
            name,
            media,
            now,
            to - from,
            kind == Kind::Live,
            |delta| {
                let secs = delta.abs().round();
                match kind {
                    Kind::Opening => "skipped the opening".into(),
                    Kind::Ending => "skipped the ending".into(),
                    Kind::Live => "went back to live".into(),
                    _ if chapter.is_some() => format!("skipped to {}", chapter.unwrap()),
                    Kind::Absolute => format!(
                        "jumped to {} ({}{})",
                        format_clock(to),
                        if delta < 0. { "-" } else { "+" },
                        format_clock(secs)
                    ),
                    _ if delta < 0. => format!("went back {secs:.0} s"),
                    _ => format!("skipped ahead {secs:.0} s"),
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_burst_keeps_identity_and_switches_to_destination() {
        let mut s = State::default();
        s.duration = 600.;
        s.keyboard_seek(10., 1.);
        let seq = s.toasts.seq();
        s.keyboard_seek(10., 1.);
        s.keyboard_seek(10., 1.);
        assert_eq!(s.toasts.seq(), seq);
        assert!(
            s.toasts
                .current()
                .unwrap()
                .text
                .ends_with("skipped ahead 30 s")
        );
        s.chapters.push(mpv_session::Chapter {
            time: 90.,
            title: "Ending".into(),
        });
        s.user_seek_to(90., 1.);
        assert!(s.toasts.current().unwrap().text.ends_with("“Ending”"));
        s.local_seek_notice(90., 120., Kind::Opening);
        assert!(
            s.toasts
                .current()
                .unwrap()
                .text
                .ends_with("skipped the opening")
        );
        s.local_seek_notice(0., 30., Kind::Live);
        assert!(
            s.toasts
                .current()
                .unwrap()
                .text
                .ends_with("went back to live")
        );
        assert_eq!(s.toasts.items().len(), 1);
        s.toasts.poll(3.6);
        s.settings.seek_popups = false;
        s.keyboard_seek(10., 1.);
        assert!(s.toasts.is_empty());
    }

    #[test]
    fn remote_seek_ignores_playback_drift_echoes_and_swaps() {
        let mut s = State::default();
        let mut st = StateBroadcast::default();
        st.media = Some(Default::default());
        st.transport = "playing".into();
        st.server_time = starsync_core::format_iso8601_utc_ms(1000);
        let mut bob = starsync_core::Member::default();
        bob.id = "b".into();
        bob.name = "Bob".into();
        st.members.push(bob);
        assert!(!s.detect_seek(&st, "me", 0.));
        st.event_id += 1;
        st.position = 15.;
        st.server_time = starsync_core::format_iso8601_utc_ms(6000);
        st.seek_by = Some("b".into());
        assert!(s.detect_seek(&st, "me", 5.));
        assert_eq!(s.toasts.current().unwrap().text, "Bob skipped ahead 10 s");
        assert!(!s.detect_seek(&st, "me", 5.1));
        st.event_id += 1;
        st.position += 20.;
        assert!(!s.detect_seek(&st, "b", 5.2));
        st.media_id += 1;
        st.event_id += 1;
        assert!(!s.detect_seek(&st, "me", 5.3));
        assert!(s.toasts.is_empty());
        s.settings.seek_popups = false;
        st.event_id += 1;
        st.position += 10.;
        assert!(!s.detect_seek(&st, "me", 5.4));
    }
}
