//! Horizontal drag-to-scroll state for the schedule board. Rune owns
//! the scroll physics: releases hand the pointer velocity to
//! `Tx::fling`, the same momentum and decay touch scrolling uses.
//! This only tracks which handler owns the gesture and its start offset.

use rune::{Drag, Phase, Tx};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::schedule) enum DragOwner {
    Card,
    Column,
    Viewport,
}

pub(in crate::schedule) struct DragScroll {
    owner: Option<DragOwner>,
    start: f32,
}

impl Default for DragScroll {
    fn default() -> Self {
        Self::new()
    }
}

impl DragScroll {
    pub(in crate::schedule) fn new() -> Self {
        Self {
            owner: None,
            start: 0.0,
        }
    }

    /// Step one phase of a gesture. Returns the horizontal offset to
    /// mirror into the shared scroll cell when a move issued a scroll.
    pub(in crate::schedule) fn step(
        &mut self,
        owner: DragOwner,
        drag: &Drag,
        offset: f32,
        max_offset: f32,
        tx: &mut Tx,
    ) -> Option<f32> {
        match drag.phase {
            Phase::Down => {
                if self.owner.is_some() {
                    return None;
                }
                self.owner = Some(owner);
                self.start = offset;
                None
            }
            Phase::Move => {
                if self.owner != Some(owner) {
                    return None;
                }
                let target = (self.start - drag.dx).clamp(0.0, max_offset.max(0.0));
                tx.scroll_to_instant("schedule-board", target, 0.0);
                Some(target)
            }
            Phase::Up => {
                if self.owner != Some(owner) {
                    return None;
                }
                self.owner = None;
                if !drag.cancelled() {
                    tx.fling("schedule-board", [drag.velocity()[0], 0.0]);
                }
                None
            }
        }
    }
}
