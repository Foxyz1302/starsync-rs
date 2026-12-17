//! Protocol 17 restart election (session_coordinator.dart _beginRestore,
//! queue_controller.dart restoreAfterRestart). All deadlines use the
//! coordinator clock and are driven by the existing heartbeat.
use super::{Coordinator, MediaOrigin, PlayerSink, StateBroadcast, server_position_at};
use starsync_core::whats_next::{compare_member_ids, is_present_member};
use starsync_core::{ClientMsg, Media, QueueHow, QueueItem, SwapRestore, WelcomeMessage};

#[derive(Debug)]
pub(super) struct Hold {
    before: StateBroadcast,
    me: String,
    origin: Option<MediaOrigin>,
    offer_at: Option<i64>,
    expires: i64,
    cancelled: bool,
}

impl Hold {
    pub(super) fn cancel(&mut self) {
        self.cancelled = true;
        self.offer_at = None;
    }
}

fn same_media(a: &Media, b: &Media) -> bool {
    match (&a.jellyfin, &b.jellyfin) {
        (Some(x), Some(y)) => x.server_id == y.server_id && x.item_id == y.item_id,
        (None, None) => {
            a.name == b.name
                && a.size == b.size
                && a.url == b.url
                && a.relay.is_some() == b.relay.is_some()
        }
        _ => false,
    }
}

fn delay(before: &StateBroadcast, me: &str, media: &Media) -> i64 {
    let first = |id: &str| {
        !id.is_empty()
            && (media.swap_by.as_deref() == Some(id)
                || media.relay.as_ref().is_some_and(|r| r.source == id))
    };
    if first(me) {
        return 500;
    }
    let mut others: Vec<_> = before
        .members
        .iter()
        .filter(|m| !first(&m.id) && is_present_member(m))
        .map(|m| m.id.as_str())
        .collect();
    others.sort_by(|a, b| compare_member_ids(a, b));
    let rank = others
        .iter()
        .position(|id| *id == me)
        .unwrap_or(others.len());
    3000 + rank as i64 * 1500
}

impl Coordinator {
    // Called before replacing our member id. A normal reconnect cannot
    // trigger a restore, even when the current room happens to be empty.
    pub(super) fn restart_welcome(&mut self, welcome: &WelcomeMessage, now: i64) {
        if self.server_instance.is_empty()
            || welcome.instance.is_empty()
            || self.server_instance == welcome.instance
            || welcome.resumed
        {
            return;
        }
        self.feed_after = 0;
        self.seek_gate.reset();
        self.seek_retry.clear();
        self.diff.reset();
        self.queue_performing.clear();
        self.continued_for = -1;
        self.jf_blocked_sig = None;
        self.live_start = None;
        self.lengths.clear();
        self.growing = false;
        let origin = self.own_origin_for_current();
        self.active_origin = None;
        let previous = self.restart.take();
        self.supersede_serving();
        if let Some(mut hold) = previous {
            // A second boot during the hold must not replace the snapshot
            // with an empty room or extend the original deadline.
            if !hold.cancelled {
                if let Some(media) = hold.before.media.as_ref() {
                    hold.offer_at = Some(now + delay(&hold.before, &hold.me, media));
                }
            }
            self.restart = Some(hold);
            return;
        }
        let Some(before) = self.last_state.as_ref() else {
            return;
        };
        let Some(media) = before.media.as_ref() else {
            return;
        };
        let me = self.own_member_id.clone();
        self.restart = Some(Hold {
            before: before.clone(),
            cancelled: false,
            offer_at: Some(now + delay(before, &me, media)),
            expires: now + 30_000,
            me,
            origin,
        });
    }

    pub(super) fn restart_tick(&mut self, now: i64, sink: &mut dyn PlayerSink) -> Vec<ClientMsg> {
        let Some(mut hold) = self.restart.take() else {
            return Vec::new();
        };
        if now >= hold.expires {
            if !hold.cancelled {
                self.pending_origin = None;
            }
            self.hidden_for = -1;
            if let Some(empty) = self.last_state.clone().filter(|s| s.media.is_none()) {
                return self.on_state(&empty, now, sink);
            }
            if self.opened_media_id.take().is_some() {
                sink.stop();
            }
            self.last_state = None;
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.restart_online
            && hold.offer_at.is_some_and(|at| now >= at)
            && self.last_state.as_ref().is_some_and(|s| s.media.is_none())
        {
            hold.offer_at = None;
            let old = &hold.before;
            let media = old.media.as_ref().expect("restart requires previous media");
            let position =
                if self.opened_media_id == Some(old.media_id) && sink.position().is_finite() {
                    sink.position().max(0.0)
                } else {
                    server_position_at(old, self.clock.server_now(now)).max(0.0)
                };
            out = if let Some(jf) = &media.jellyfin {
                if self.jf_servers.contains(&jf.server_id) {
                    self.swap_jellyfin(jf, None)
                } else {
                    Vec::new()
                }
            } else if let Some(MediaOrigin::File { path }) = &hold.origin {
                self.swap_file(path, &media.name, media.size)
            } else if let Some(MediaOrigin::Link { url, tracks }) = &hold.origin {
                self.swap_link_relayed(url, &media.name, media.size, tracks)
            } else if let Some(url) = media
                .url
                .as_deref()
                .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
            {
                match &media.relay {
                    None => self.swap_url(url),
                    Some(r) if r.fetch => {
                        self.swap_link_server_fetch(url, &media.name, media.size, None)
                    }
                    _ => Vec::new(),
                }
            } else {
                Vec::new()
            };
            for frame in &mut out {
                if let ClientMsg::Swap(swap) = frame {
                    swap.media.name = media.name.clone();
                    // A finished restore needs the original duration for
                    // the server to distinguish the end from a pause.
                    swap.media.duration = media.duration;
                    swap.media.live = media.live;
                    swap.media.ref_ = media.ref_.clone();
                    swap.restore = Some(SwapRestore {
                        position,
                        transport: old.transport.clone(),
                    });
                }
            }
        }
        self.restart = Some(hold);
        out
    }

    pub(super) fn land_restart(
        &mut self,
        state: &StateBroadcast,
        now: i64,
        sink: &mut dyn PlayerSink,
    ) -> Vec<ClientMsg> {
        let Some(hold) = self.restart.take() else {
            return Vec::new();
        };
        let old = hold.before;
        let media = state.media.as_ref().expect("nonempty landing");
        let matched = !hold.cancelled
            && now < hold.expires
            && old.media.as_ref().is_some_and(|m| same_media(m, media));
        let winner = matched && media.swap_by.as_deref() == Some(&self.own_member_id);
        if !winner && !hold.cancelled {
            self.pending_origin = None;
        }
        // Only direct and locally opened media can survive a new boot.
        // Rebuild all server-backed URLs with the new endpoint.
        let local = media.url.is_some() && media.relay.is_none()
            || media.jellyfin.is_some() && sink.jellyfin_access() == Some(true)
            || winner
                && matches!(
                    hold.origin,
                    Some(MediaOrigin::File { .. } | MediaOrigin::Link { .. })
                );
        if matched && local && self.opened_media_id == Some(old.media_id) {
            self.opened_media_id = Some(state.media_id);
        } else if self.opened_media_id.take().is_some() {
            sink.stop();
        }
        self.jf_current = None;
        self.hidden_for = if matched && self.hidden_for == old.media_id {
            state.media_id
        } else {
            -1
        };
        if !matched {
            return Vec::new();
        }
        let mut out = Vec::new();
        for q in old.queue {
            if q.auto || (!q.key.is_empty() && state.queue.iter().any(|x| x.key == q.key)) {
                continue;
            }
            match q.how {
                QueueHow::Direct | QueueHow::Jellyfin if winner => {}
                QueueHow::File | QueueHow::Through if !hold.me.is_empty() && q.by == hold.me => {
                    let Some((_, at)) = self.queue_local.get_mut(&q.key) else {
                        continue;
                    };
                    *at = now;
                }
                _ => continue,
            }
            let item = QueueItem {
                media: q.media,
                how: q.how,
                title: q.title,
                sub: q.sub,
                duration: q.duration,
                key: q.key,
                ..Default::default()
            };
            let thumb = sink.queue_thumb(&q.thumb);
            out.extend(self.queue_add(item, false, &thumb, None, now));
        }
        out
    }
}
