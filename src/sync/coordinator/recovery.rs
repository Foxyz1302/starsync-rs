//! Viewer-side VOD recovery (media_pipeline.dart, recover/starved).
//! Keep consuming the local cache. One speculative seek can reach data
//! still on the server. Repeating it would keep timing out in mpv.
use super::PlayerAction;

#[derive(Default, Debug)]
pub(super) struct Recovery {
    tried: bool,
    held: bool,
}

impl Recovery {
    pub(super) fn user_sought(&mut self) {
        self.tried = true;
    }

    pub(super) fn starved(&self, at: f64, target: f64) -> bool {
        self.held || (at - target).abs() > 3.0
    }

    pub(super) fn filter(&mut self, actions: &mut Vec<PlayerAction>, at: f64, buffered: f64) {
        let reach = at + buffered.max(0.0);
        actions.retain(|action| {
            let PlayerAction::Seek(pos) = *action else {
                return true;
            };
            if pos >= at - 30.0 && pos <= reach + 0.5 {
                return true;
            }
            if self.tried {
                self.held = true;
                return false;
            }
            self.tried = true;
            true
        });
    }

    pub(super) fn restore(
        self,
        actions: &mut Vec<PlayerAction>,
        at: f64,
        buffered: f64,
        target: f64,
    ) {
        if self.held || (at - target).abs() > 1.0 || buffered < 1.0 {
            actions.retain(|a| !matches!(a, PlayerAction::Seek(_)));
            actions.push(PlayerAction::Seek(target));
        }
    }
}
