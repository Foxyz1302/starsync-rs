//! Mounted card-range bookkeeping for virtualized home rows: a
//! scroll offset changes in its shared scroll cell without marking
//! State changed, so the view needs to know when a row's mounted card
//! range no longer matches the visible range and must remount.

use std::collections::HashMap;

use crate::state::library::visible_card_range;
use crate::state::State;

#[derive(Clone, Copy)]
struct RenderedRow {
    count: usize,
    card_w: f32,
    range: (usize, usize),
}

#[derive(Default)]
pub(crate) struct RowMountState {
    rendered: HashMap<String, RenderedRow>,
}

impl RowMountState {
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
    pub(crate) fn row_mount_note_rendered(
        &self,
        key: &str,
        count: usize,
        card_w: f32,
        start: usize,
        end: usize,
    ) {
        let mut st = self.row_mount.lock().unwrap_or_else(|e| e.into_inner());
        st.note_rendered(key, count, card_w, start, end);
    }

    /// Whether the mounted card range for [key] no longer matches the
    /// offset in its scroll cell (a view commit must mount the new range).
    pub(crate) fn row_mount_range_changed(&self, key: &str) -> bool {
        let cell = self.scroll_values(key);
        let st = self.row_mount.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rendered) = st.rendered.get(key) else {
            return true;
        };
        visible_card_range(rendered.count, rendered.card_w, cell) != rendered.range
    }
}
