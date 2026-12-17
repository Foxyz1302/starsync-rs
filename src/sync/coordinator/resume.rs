//! A library pick can resume only after the server accepts the swap.
//! Protocol 17 seeks apply to the current room, never a particular file.
use super::{Coordinator, Presence, SeekIntent, StateBroadcast};
use starsync_core::{ClientMsg, JellyfinItem, JellyfinRef};

#[derive(Debug)]
pub(super) struct PendingResume {
    before: i64,
    picked_at: i64,
    server: String,
    item: String,
    seconds: f64,
}

fn solo(state: &StateBroadcast, me: &str) -> bool {
    matches!(state.members.as_slice(), [m] if !me.is_empty() && m.id == me && m.presence_parsed() == Presence::In)
}

impl Coordinator {
    /// Only direct library picks carry personal progress. Queue performers,
    /// pasted links and next/previous keep using swap_jellyfin.
    pub(crate) fn play_library_item(
        &mut self,
        server: &str,
        item: &JellyfinItem,
        now_ms: i64,
    ) -> Vec<ClientMsg> {
        let target = JellyfinRef::from_item(item, server);
        let messages = self.swap_jellyfin(&target, None);
        let ticks = item.user_data.playback_position_ticks;
        if let Some(state) = &self.last_state
            && solo(state, &self.own_member_id)
            && !item.user_data.played
            && ticks > 0
            && !item
                .run_time_ticks
                .is_some_and(|len| len > 0 && ticks >= len)
        {
            self.pending_resume = Some(PendingResume {
                before: state.media_id,
                picked_at: now_ms,
                server: target.server_id,
                item: target.item_id,
                seconds: ticks as f64 / 10_000_000.0,
            });
        }
        messages
    }

    pub(super) fn resume_on_swap(
        &mut self,
        state: &StateBroadcast,
        now_ms: i64,
    ) -> Option<ClientMsg> {
        let pending = self.pending_resume.take()?;
        if !solo(state, &self.own_member_id)
            || !(0..=10_000).contains(&now_ms.saturating_sub(pending.picked_at))
        {
            return None;
        }
        if state.media_id == pending.before {
            self.pending_resume = Some(pending);
            return None;
        }
        let media = state.media.as_ref()?;
        let target = media.jellyfin.as_ref()?;
        if media.swap_by.as_deref() != Some(&self.own_member_id)
            || target.item_id != pending.item
            || target.server_id != pending.server
            || media.live
            || state.transport == "finished"
            || state.seek_by.is_some()
            || state.position > 0.0
            || (media.duration > 0.0 && pending.seconds >= media.duration)
        {
            return None;
        }
        // No local scrub preview. Let the authoritative seek echo move
        // the player, including when PlaybackInfo is still resolving.
        Some(ClientMsg::Seek(SeekIntent {
            position: pending.seconds,
            seq: 0,
            extra: Default::default(),
        }))
    }
}
