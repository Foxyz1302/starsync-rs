//! Horizontal drag-to-scroll glue for library rows plus the mounted
//! card-range bookkeeping that keeps virtualized rows in sync while
//! scrolling. Rune owns scroll physics: releases hand the pointer
//! velocity to `Tx::fling` (native momentum, decay, bounds, and
//! wheel/touch takeover); this only tracks the active gesture owner,
//! its start offset, and what card range each row currently mounts.

use std::collections::HashMap;

use rune::{Drag, Phase, Tx};

use crate::state::library::visible_card_range;
use crate::state::State;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowDragOwner {
    Content,
    Viewport,
}

struct ActiveDrag {
    owner: RowDragOwner,
    start: f32,
}

#[derive(Clone, Copy)]
struct RenderedRow {
    count: usize,
    card_w: f32,
    range: (usize, usize),
}

#[derive(Default)]
pub(crate) struct RowDragState {
    active: HashMap<String, ActiveDrag>,
    rendered: HashMap<String, RenderedRow>,
}

impl RowDragState {
    fn note_rendered(&mut self, key: &str, count: usize, card_w: f32, start: usize, end: usize) {
        self.rendered.insert(
            key.to_owned(),
            RenderedRow {
                count,
                card_w,
                range: (start, end),
            },
        );
    }
}

impl State {
    pub(crate) fn row_drag_note_rendered(
        &self,
        key: &str,
        count: usize,
        card_w: f32,
        start: usize,
        end: usize,
    ) {
        let mut st = self.row_drag.lock().unwrap_or_else(|e| e.into_inner());
        st.note_rendered(key, count, card_w, start, end);
    }

    /// Whether the mounted card range for [key] no longer matches the
    /// offset in its scroll cell (a view commit must mount the new range).
    pub(crate) fn row_drag_range_changed(&self, key: &str) -> bool {
        let cell = self.scroll_values(key);
        let st = self.row_drag.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rendered) = st.rendered.get(key) else {
            return true;
        };
        visible_card_range(rendered.count, rendered.card_w, cell) != rendered.range
    }

    /// Stop any coasting row/scroll viewport before switching tabs or
    /// sources unmount them (Rune owns the momentum itself).
    pub(crate) fn row_drag_stop_all(&self, tx: &mut Tx) {
        let keys: Vec<String> = {
            let map = self.library_scroll.lock().unwrap_or_else(|e| e.into_inner());
            map.keys().cloned().collect()
        };
        for key in keys {
            tx.stop_scroll(key);
        }
        self.row_drag
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .clear();
    }

    /// Glue one drag phase for row [key]: record the start offset on
    /// Down, scroll 1:1 on Move, hand pointer velocity to Rune on Up.
    pub(crate) fn row_drag_step(
        &mut self,
        key: &str,
        owner: RowDragOwner,
        drag: &mut Drag,
        tx: &mut Tx,
    ) {
        match drag.phase {
            Phase::Down => {
                let start = self.scroll_values(key)[0];
                let mut st = self.row_drag.lock().unwrap_or_else(|e| e.into_inner());
                if !st.active.contains_key(key) {
                    st.active
                        .insert(key.to_owned(), ActiveDrag { owner, start });
                }
            }
            Phase::Move => {
                let active = {
                    let st = self.row_drag.lock().unwrap_or_else(|e| e.into_inner());
                    st.active
                        .get(key)
                        .filter(|a| a.owner == owner)
                        .map(|a| a.start)
                };
                let Some(start) = active else { return };
                let target = (start - drag.dx).max(0.0);
                tx.scroll_to_x(key, target);
            }
            Phase::Up => {
                let owned = {
                    let mut st = self.row_drag.lock().unwrap_or_else(|e| e.into_inner());
                    let owned = st
                        .active
                        .get(key)
                        .is_some_and(|a| a.owner == owner);
                    if owned {
                        st.active.remove(key);
                    }
                    owned
                };
                if owned && !drag.cancelled() {
                    tx.fling(key, [drag.velocity()[0], 0.0]);
                }
            }
        }
    }
}
