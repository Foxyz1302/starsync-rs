// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/sync_engine/live.rs
//! Protocol 17 uses stream timestamps, independent of each player's local zero.
use super::*;
use crate::protocol::ReportMessage;
use crate::transport_v17::Standing;

impl SyncEngine {
    pub fn live(&self) -> bool {
        self.media.as_ref().is_some_and(|m| m.live)
    }
    fn live_top(&self, t: DateTime<Utc>) -> Option<f64> {
        self.group
            .as_ref()?
            .live_anchor
            .map(|(at, p)| p + (t - at).num_milliseconds() as f64 / 1000.)
    }
    pub(super) fn behind(&self) -> f64 {
        if self.transport == Transport::Finished {
            return 0.;
        }
        self.live_top(self.server_time)
            .map(|top| top - self.position)
            .filter(|b| *b > 0.05)
            .unwrap_or_default()
    }
    pub fn live_from(&self) -> f64 {
        if self.transport == Transport::Finished {
            return 0.;
        }
        let Some(top) = self.live_top(self.now()) else {
            return 0.;
        };
        let mut oldest: f64 = 0.;
        for v in self
            .group
            .as_ref()
            .unwrap()
            .viewers
            .values()
            .filter(|v| v.counts_for_preload() && v.edge > 0.)
        {
            if v.from <= 0. {
                return 0.;
            }
            oldest = oldest.max(v.from);
        }
        if top - oldest < 60. { 0. } else { oldest }
    }
    pub fn receive_report(&mut self, token: &str, r: &ReportMessage) {
        let current = r.media_id == self.media_id;
        let Some(id) = self.members.get(token).map(|m| m.id.clone()) else {
            return;
        };
        let now = self.now();
        if current
            && r.edge > 0.
            && !self.live()
            && let Some(m) = &mut self.media
        {
            m.live = true;
            m.duration = 0.;
            self.transport = Transport::Held;
            self.position = 0.;
            self.server_time = now;
            self.event_id += 1;
        }
        if !self.live() || self.group.is_none() {
            self.apply_report_with(
                token,
                r.position,
                r.buffered,
                r.event_id,
                r.duration,
                r.media_id,
                r.jf.as_ref(),
                &r.error,
            );
            return;
        }
        self.seen(token);
        let m = self.members.get_mut(token).unwrap();
        if let Some(jf) = &r.jf {
            m.jf.clone_from(jf);
        }
        m.buffered = if current && r.event_id >= self.event_id {
            r.buffered.max(0.)
        } else {
            0.
        };
        m.error = if current {
            r.error.clone()
        } else {
            String::new()
        };
        let g = self.group.as_mut().unwrap();
        let Some(v) = g.viewers.get_mut(&id) else {
            return;
        };
        v.error = !m.error.is_empty();
        v.buffered = m.buffered;
        if v.error || (current && r.edge > 0. && !v.standing.is_out()) {
            v.loading = false;
            v.skipped = false;
        }
        if current && (r.edge > 0. || r.duration > 0.) {
            v.from = r.from.max(0.);
            v.ended = (r.duration > 0.).then_some(r.duration);
            if v.ended.is_none() {
                v.edge = r.edge;
            }
            if r.event_id >= self.event_id {
                v.spot = Some(r.position);
            }
            let top = g
                .viewers
                .values()
                .filter(|o| !o.gone)
                .map(|o| o.edge)
                .fold(0., f64::max);
            let reset = match self.live_top(now) {
                None => self.transport == Transport::Held,
                Some(live) => {
                    self.transport == Transport::Playing
                        && self
                            .group
                            .as_ref()
                            .unwrap()
                            .live_seek
                            .is_none_or(|at| (now - at).num_seconds() >= 15)
                        && (self.position_at() > top + 3. || live < top - 120.)
                }
            };
            if reset && r.edge > 0. {
                let lag = r.edge - r.position;
                let back = if (0.0..=60.0).contains(&lag) {
                    lag / 2.
                } else {
                    10.
                };
                self.position = (r.edge - back - 3.).max(0.);
                self.server_time = now;
                let g = self.group.as_mut().unwrap();
                g.live_anchor = Some((now, self.position));
                g.wants_play = true;
                self.transport = Transport::Playing;
                self.event_id += 1;
            }
        }
        self.evaluate();
    }
    pub(super) fn seek_live(&mut self, name: &str, id: &str, target: f64, seq: i64) {
        let now = self.now();
        let Some(top) = self.live_top(now) else {
            return;
        };
        if self.transport == Transport::Finished {
            return;
        }
        let held = self.transport == Transport::Held;
        let reason = if target >= top - 1. {
            if !held && self.behind() == 0. {
                return;
            }
            self.position = top;
            self.group.as_mut().unwrap().wants_play = true;
            "live"
        } else {
            let from = self.live_from();
            if from <= 0. {
                return;
            }
            self.position = target.max(from);
            ""
        };
        self.server_time = now;
        self.event_id += 1;
        self.group.as_mut().unwrap().live_seek = Some(now);
        self.seek_by = Some(id.into());
        self.seek_seq = seq;
        self.seek_event_id = self.event_id;
        self.feed
            .add(feed_line("seek", Some((name, id)), None, reason, now));
        if held {
            self.clear_live_buffer();
            self.evaluate();
        }
    }
    fn clear_live_buffer(&mut self) {
        for m in self.members.values_mut() {
            m.buffered = 0.;
        }
        for v in self.group.as_mut().unwrap().viewers.values_mut() {
            v.buffered = 0.;
        }
    }
    pub(super) fn evaluate_live(&mut self, quiet: bool) {
        let now = self.now();
        let Some(top) = self.live_top(now) else {
            return;
        };
        let from = self.live_from();
        let position = self.position_at_time(now);
        let g = self.group.as_mut().unwrap();
        let edge = g
            .viewers
            .values()
            .filter(|v| !v.gone && v.ended.is_none())
            .map(|v| v.edge)
            .fold(0., f64::max);
        let playing = self.transport == Transport::Playing;
        if playing
            && let Some(end) = g
                .viewers
                .values()
                .filter(|v| !v.gone)
                .filter_map(|v| v.ended)
                .reduce(f64::max)
            && edge <= end + 3.
        {
            self.transport = Transport::Finished;
            g.playing = false;
            self.position = end;
            self.server_time = now;
            self.event_id += 1;
            if let Some(first) = self.queue.items().first()
                && self.queue.play.is_none()
                && self.advance_off_for != self.media_id
            {
                let secs = RelayConstants::ADVANCE_SECS as i64;
                self.advance = Some(QueueAdvance {
                    id: first.id.clone(),
                    at: now - TimeDelta::seconds(secs),
                    secs,
                });
            }
            self.feed.add(feed_line("finished", None, None, "", now));
            self.whats_next();
            return;
        }
        g.has_media = true;
        let mut next = g.wants_play;
        if from > 0. && next {
            let brb = g.viewers.values().any(|v| v.standing == Standing::Brb);
            if !playing && !brb && position < from {
                self.position = (from + 10.).min(top);
                self.server_time = now;
                self.event_id += 1;
                self.clear_live_buffer();
                return;
            }
            let mut watched = g.viewers.values().filter(|v| v.counts(playing)).peekable();
            next = !brb
                && (playing || watched.peek().is_some())
                && watched.all(|v| {
                    !v.loading
                        && (v.buffered >= 1.
                            || v.ended.is_some()
                            || (edge > 0. && edge - position < 1.))
                });
        }
        g.playing = next;
        if next == playing {
            return;
        }
        self.position = if next && from <= 0. { top } else { position };
        self.server_time = now;
        self.event_id += 1;
        self.transport = if next {
            Transport::Playing
        } else {
            Transport::Held
        };
        if !quiet {
            self.feed.add(feed_line(
                if next { "resume" } else { "pause" },
                None,
                None,
                "",
                now,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport_v17::Intent;
    #[test]
    fn live_window_seek_pause_and_end() {
        let mut e = SyncEngine::new();
        e.group = Some(Default::default());
        e.apply_join("a", "Alice", "");
        e.apply_swap("a", HelloMedia::new("live", 0, 0.));
        let mut r = ReportMessage::new(190., 10., e.event_id);
        r.media_id = e.media_id;
        r.edge = 200.;
        r.from = 50.;
        e.receive_report("a", &r);
        assert!(e.live());
        assert_eq!(e.position, 192.);
        assert_eq!(e.live_from(), 50.);
        e.apply_seek_with("a", 25., 4);
        assert_eq!(e.position, 50.);
        assert!(e.behind() >= 142.);
        e.apply_transport("a", Intent::Pause).unwrap();
        assert_eq!(e.transport, Transport::Held);
        e.apply_seek_with("a", 210., 5);
        assert_eq!(e.behind(), 0.);
        r.event_id = e.event_id;
        r.position = 192.;
        e.receive_report("a", &r);
        assert_eq!(e.transport, Transport::Playing);
        r.edge = 0.;
        r.duration = 203.;
        e.receive_report("a", &r);
        assert_eq!(e.transport, Transport::Finished);
    }
}
