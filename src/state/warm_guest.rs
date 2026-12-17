//! A second source channel only while the server requests a member
//! relay for Up next. A queue swap can adopt that exact channel.
use super::{RelaySourceHandle, ServeSpec, State, SyncSide, serve_spec};
use crate::jellyfin::{AccountSnap, guest::Pending};
use starsync_core::{
    JellyfinRef, MediaOrigin, QueueHow, QueueItem, ServerEndpoint, StateBroadcast,
};

#[derive(PartialEq)]
struct Key {
    id: String,
    endpoint: ServerEndpoint,
    source: Source,
}

#[derive(PartialEq)]
enum Source {
    Local(MediaOrigin),
    Jellyfin {
        item: JellyfinRef,
        account: AccountSnap,
        subtitles: bool,
    },
}

fn local_source(head: &QueueItem, me: &str, origin: &MediaOrigin) -> bool {
    if me.is_empty()
        || head.by != me
        || head.key.is_empty()
        || head.media.live
        || !head
            .media
            .relay
            .as_ref()
            .is_some_and(|r| !r.fetch && r.source == me)
    {
        return false;
    }
    match (head.how, origin) {
        (QueueHow::File, MediaOrigin::File { .. }) => true,
        (QueueHow::Through, MediaOrigin::Link { tracks, .. }) => !tracks.is_empty(),
        _ => false,
    }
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
        &mut self,
        side: &SyncSide,
        origin: &MediaOrigin,
        subtitles: bool,
    ) -> Option<(RelaySourceHandle, bool)> {
        let relay = side.coord.last_state()?.media.as_ref()?.relay.as_ref()?;
        if relay.queue_id != self.key.id
            || relay.source != side.coord.own_member_id()
            || endpoint(side)? != self.key.endpoint
        {
            return None;
        }
        match (&self.key.source, origin) {
            (Source::Local(saved), current) if saved == current => {}
            (
                Source::Jellyfin {
                    item,
                    subtitles: saved,
                    ..
                },
                MediaOrigin::Jellyfin { ref_, .. },
            ) if item == ref_ && *saved == subtitles => {}
            _ => return None,
        }
        let channel = self.channel.as_mut()?;
        channel.poll_events();
        if !channel.is_serving() {
            return None;
        }
        Some((self.channel.take()?, self.incomplete))
    }
}

impl State {
    pub(crate) fn poll_warm_guest(&mut self) {
        self.warm_guest = self.next_warm_guest();
    }

    fn next_warm_guest(&mut self) -> Option<WarmGuest> {
        let side = self.sync.as_ref()?;
        let state = side.coord.last_state()?;
        let head = state.queue.first()?;
        if head.id.is_empty() {
            return None;
        }
        let me = side.coord.own_member_id();
        let endpoint = endpoint(side)?;
        // The sender may be sitting out while other members watch.
        // Only the server-designated adder can use a private local origin.
        let (source, input) = if head.how == QueueHow::Jellyfin {
            if side.coord.own_presence().is_out()
                || side.coord.playback_unloaded()
                || !eligible(state, me)
            {
                return None;
            }
            let item = head.media.jellyfin.as_ref()?;
            let (account, input) = self.preload.guest_input(&head.id, item)?;
            (
                Source::Jellyfin {
                    item: item.clone(),
                    account: account.clone(),
                    subtitles: self.settings.guest_subtitles,
                },
                Some(input),
            )
        } else {
            let origin = side.coord.queue_local_origin(&head.key)?;
            if !local_source(head, me, origin) {
                return None;
            }
            (Source::Local(origin.clone()), None)
        };
        let key = Key {
            id: head.id.clone(),
            endpoint,
            source,
        };
        let mut warm = if let Some(old) = self.warm_guest.take().filter(|old| old.key == key) {
            old
        } else {
            let address = &key.endpoint;
            let name = if head.media.name.is_empty() {
                &head.title
            } else {
                &head.media.name
            };
            let (pending, channel) = match &key.source {
                Source::Local(origin) => {
                    let mut spec = serve_spec(
                        self.preload.links.next.as_ref(),
                        origin,
                        name,
                        head.duration,
                        &address.host,
                        address.port,
                        &address.token,
                    );
                    spec.queue_id = Some(key.id.clone());
                    let mut channel = RelaySourceHandle::new(side.waker.clone());
                    channel.start(spec);
                    (None, Some(channel))
                }
                Source::Jellyfin { item, .. } => {
                    let spec = ServeSpec {
                        host: address.host.clone(),
                        port: address.port,
                        token: address.token.clone(),
                        queue_id: Some(key.id.clone()),
                        name: name.clone(),
                        duration: head.duration,
                        tracks: vec![],
                    };
                    (
                        Some(Pending::warm(spec, item.clone(), input?.clone())),
                        None,
                    )
                }
            };
            WarmGuest {
                pending,
                key,
                channel,
                incomplete: false,
            }
        };
        if let Some(channel) = &mut warm.channel {
            channel.poll_events();
        }
        let Some(pending) = &mut warm.pending else {
            return Some(warm);
        };
        match pending.poll(None, &side.waker, self.settings.guest_subtitles) {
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
    fn private_sources_require_a_matching_adder_claim_and_kind() {
        let mut head = QueueItem {
            id: "q".into(),
            by: "me".into(),
            key: "local".into(),
            how: QueueHow::File,
            ..Default::default()
        };
        let file = MediaOrigin::File {
            path: "movie.mkv".into(),
        };
        assert!(!local_source(&head, "me", &file));
        head.media.relay = Some(MediaRelay {
            source: "me".into(),
            ..Default::default()
        });
        assert!(local_source(&head, "me", &file));
        head.by = "peer".into();
        assert!(!local_source(&head, "me", &file));
        head.by = "me".into();
        head.media.relay.as_mut().unwrap().fetch = true;
        assert!(!local_source(&head, "me", &file));
        head.media.relay.as_mut().unwrap().fetch = false;
        head.how = QueueHow::Through;
        assert!(!local_source(&head, "me", &file));
        assert!(!local_source(
            &head,
            "me",
            &MediaOrigin::Link {
                url: "https://site".into(),
                tracks: vec![]
            }
        ));
    }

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
