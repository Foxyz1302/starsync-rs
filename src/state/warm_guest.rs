//! A second source channel only while the server requests a Jellyfin
//! relay for Up next. A queue swap can adopt that exact channel.
use super::{RelaySourceHandle, ServeSpec, State, SyncSide};
use crate::jellyfin::{AccountSnap, guest::Pending};
use starsync_core::{JellyfinRef, QueueHow, ServerEndpoint, StateBroadcast};

#[derive(PartialEq)]
struct Key {
    id: String,
    item: JellyfinRef,
    endpoint: ServerEndpoint,
    account: AccountSnap,
    subtitles: bool,
}

pub(super) struct WarmGuest {
    key: Key,
    pending: Option<Pending>,
    channel: Option<RelaySourceHandle>,
    incomplete: bool,
}

fn eligible(state: &StateBroadcast, me: &str) -> bool {
    let Some(head) = state.queue.first() else {
        return false;
    };
    let Some(relay) = &head.media.relay else {
        return false;
    };
    !me.is_empty()
        && !state.relay_next
        && head.how == QueueHow::Jellyfin
        && !head.media.live
        && !relay.fetch
        && (relay.source.is_empty() || relay.source == me)
        && starsync_core::whats_next::queue_performer(
            &head.performer_input(),
            &state.members,
            &state.queue_pass,
        )
        .id
        .as_deref()
            == Some(me)
}

fn endpoint(side: &SyncSide) -> Option<ServerEndpoint> {
    let params = side.conn.params()?;
    let token = side.coord.own_token();
    if !side.conn.state().online() || token.is_empty() {
        return None;
    }
    Some(ServerEndpoint {
        host: params.host.clone(),
        port: params.port,
        token: token.into(),
    })
}

impl WarmGuest {
    pub(super) fn promote(
        self,
        side: &SyncSide,
        item: &JellyfinRef,
        subtitles: bool,
    ) -> Option<(RelaySourceHandle, bool)> {
        let relay = side.coord.last_state()?.media.as_ref()?.relay.as_ref()?;
        if relay.queue_id != self.key.id
            || relay.source != side.coord.own_member_id()
            || item != &self.key.item
            || subtitles != self.key.subtitles
            || endpoint(side)? != self.key.endpoint
        {
            return None;
        }
        let mut channel = self.channel?;
        channel.poll_events();
        channel.is_serving().then_some((channel, self.incomplete))
    }
}

impl State {
    pub(crate) fn poll_warm_guest(&mut self) {
        self.warm_guest = self.next_warm_guest();
    }

    fn next_warm_guest(&mut self) -> Option<WarmGuest> {
        let side = self.sync.as_ref()?;
        let state = side.coord.last_state()?;
        if side.coord.own_presence().is_out()
            || side.coord.playback_unloaded()
            || !eligible(state, side.coord.own_member_id())
        {
            return None;
        }
        let head = state.queue.first()?;
        let item = head.media.jellyfin.as_ref()?;
        let (account, input) = self.preload.guest_input(&head.id, item)?;
        let key = Key {
            id: head.id.clone(),
            item: item.clone(),
            account: account.clone(),
            endpoint: endpoint(side)?,
            subtitles: self.settings.guest_subtitles,
        };
        let mut warm = self
            .warm_guest
            .take()
            .filter(|old| old.key == key)
            .unwrap_or_else(|| {
                let spec = ServeSpec {
                    host: key.endpoint.host.clone(),
                    port: key.endpoint.port,
                    token: key.endpoint.token.clone(),
                    queue_id: Some(key.id.clone()),
                    name: head.media.name.clone(),
                    duration: head.duration,
                    tracks: vec![],
                };
                WarmGuest {
                    pending: Some(Pending::warm(spec, key.item.clone(), input.clone())),
                    key,
                    channel: None,
                    incomplete: false,
                }
            });
        if let Some(channel) = &mut warm.channel {
            channel.poll_events();
        }
        let Some(pending) = &mut warm.pending else {
            return Some(warm);
        };
        match pending.poll(None, &side.waker, warm.key.subtitles) {
            Ok(None) => return Some(warm),
            Ok(Some((spec, incomplete))) => {
                let mut channel = RelaySourceHandle::new(side.waker.clone());
                channel.start(spec);
                warm.channel = Some(channel);
                warm.incomplete = incomplete;
            }
            Err(()) => {} // Ordinary swap will prepare the feed on demand.
        }
        warm.pending = None;
        Some(warm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::{MediaRelay, Member, QueueItem};

    #[test]
    fn only_the_selected_account_feeds_the_requested_relay() {
        let account = |id: &str| Member {
            id: id.into(),
            presence: "in".into(),
            jf: Some([("server".into(), true)].into()),
            ..Default::default()
        };
        let mut head = QueueItem {
            id: "q1".into(),
            how: QueueHow::Jellyfin,
            by: "b".into(),
            ..Default::default()
        };
        head.media.jellyfin = Some(JellyfinRef {
            server_id: "server".into(),
            item_id: "ep".into(),
            ..Default::default()
        });
        let mut state = StateBroadcast {
            queue: vec![head],
            members: vec![account("a"), account("b")],
            ..Default::default()
        };
        assert!(!eligible(&state, "b"));
        state.queue[0].media.relay = Some(MediaRelay::default());
        assert!(!eligible(&state, "a"));
        assert!(eligible(&state, "b"));
        state.queue_pass.push("b".into());
        assert!(eligible(&state, "a"));
        state.queue[0].media.relay.as_mut().unwrap().source = "b".into();
        assert!(!eligible(&state, "a"));
        state.queue_pass.clear();
        state.relay_next = true;
        assert!(!eligible(&state, "b"));
    }
}
