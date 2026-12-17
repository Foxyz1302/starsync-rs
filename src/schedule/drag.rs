//! Horizontal drag-to-scroll state for the schedule board, adapted from
//! runebooru's `grid/drag.rs` (windowed velocity, momentum on release,
//! poll-clock decay). The board drags sideways only; in scroll mode day
//! columns scroll vertically by wheel (Dart removes the mouse from their
//! drag devices), and in wrap mode days widen into card columns instead.

use std::collections::VecDeque;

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
    last_t: f64,
    now: f64,
    velocity: f32,
    momentum: f32,
    /// Recent (event time, cumulative dx) samples for windowed velocity:
    /// segment deltas are garbage when moves batch under one timestamp.
    samples: VecDeque<(f64, f32)>,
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
            last_t: 0.0,
            now: 0.0,
            velocity: 0.0,
            momentum: 0.0,
            samples: VecDeque::new(),
        }
    }

    pub(in crate::schedule) fn set_now(&mut self, now: f64) {
        self.now = now;
    }

    /// Step one phase of a gesture. Returns the horizontal offset to
    /// mirror into the shared scroll cell when a scroll was issued.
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
                // Event timestamps, not the poll clock: several moves can
                // land between polls sharing one poll `now`.
                self.last_t = drag.time();
                self.velocity = 0.0;
                self.momentum = 0.0;
                self.samples.clear();
                self.samples.push_back((drag.time(), drag.dx));
                None
            }
            Phase::Move => {
                if self.owner != Some(owner) {
                    return None;
                }
                let dx = drag.dx;
                let t = drag.time();
                // Windowed velocity over the last ~120 ms of samples:
                // segment deltas explode when moves batch under one
                // timestamp (dt ~ 0), a window average does not.
                self.samples.push_back((t, dx));
                while self.samples.len() > 2
                    && t - self.samples.front().map_or(t, |(ft, _)| *ft) > 0.12
                {
                    self.samples.pop_front();
                }
                if let Some(&(t0, dx0)) = self.samples.front() {
                    let span = t - t0;
                    if span >= 0.02 {
                        self.velocity =
                            (-(dx - dx0) / span as f32).clamp(-8000.0, 8000.0);
                    }
                }
                self.last_t = t;
                self.momentum = 0.0;
                let target = (self.start - dx).clamp(0.0, max_offset.max(0.0));
                tx.scroll_to_instant("schedule-board", target, 0.0);
                Some(target)
            }
            Phase::Up => {
                if self.owner != Some(owner) {
                    return None;
                }
                self.owner = None;
                let v = self.velocity;
                self.momentum = if v.abs() > 60.0 { v } else { 0.0 };
                // Momentum ticks run on the poll clock: rebase last_t to it
                // (the in-gesture timestamps above are event-clock based).
                self.last_t = self.now;
                None
            }
        }
    }

    pub(in crate::schedule) fn cancel_momentum(&mut self) {
        self.momentum = 0.0;
        self.velocity = 0.0;
    }

    pub(in crate::schedule) fn momentum_active(&self) -> bool {
        self.momentum.abs() >= 30.0
    }

    /// Advance momentum; returns a new scroll offset while coasting.
    pub(in crate::schedule) fn tick(&mut self, now: f64, current: f32, max_offset: f32) -> Option<f32> {
        let mut momentum = self.momentum;
        if momentum.abs() < 30.0 {
            self.momentum = 0.0;
            self.last_t = now;
            return None;
        }
        let dt = (now - self.last_t).clamp(0.0, 0.05);
        self.last_t = now;
        if dt <= 0.0 {
            // Same-instant tick (release poll): keep momentum for the next
            // poll instead of zeroing it on a zero-length step.
            return Some(current);
        }
        let max_offset = max_offset.max(0.0);
        let next = (current + momentum * dt as f32).clamp(0.0, max_offset);
        if (next - current).abs() < 0.01 || next <= 0.0 || next >= max_offset {
            momentum = 0.0;
        } else {
            momentum *= (-2.5 * dt as f32).exp();
        }
        self.momentum = momentum;
        Some(next)
    }
}
