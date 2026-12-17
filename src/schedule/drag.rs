//! Horizontal drag-to-scroll state for the schedule board, adapted from
//! runebooru's `grid/drag.rs` (windowed velocity, momentum on release,
//! poll-clock decay). The board drags sideways only; in scroll mode day
//! columns scroll vertically by wheel (Dart removes the mouse from their
//! drag devices), and in wrap mode days widen into card columns instead.

use std::collections::VecDeque;

use rune::{Drag, Phase, Tx};

const VELOCITY_WINDOW: f64 = 0.12;
const MIN_SPAN: f64 = 0.02;
const MAX_SPEED: f32 = 8000.0;

fn window_velocity(samples: &VecDeque<(f64, f32)>, release_t: f64, release_dx: f32) -> f32 {
    let start = release_t - VELOCITY_WINDOW;
    let mut anchor: Option<f32> = None;
    let mut earliest: Option<(f64, f32)> = None;
    for &(t, dx) in samples {
        if t > release_t {
            continue;
        }
        if t <= start {
            anchor = Some(dx);
        } else if earliest.is_none() {
            earliest = Some((t, dx));
        }
    }
    let (t0, dx0) = match (anchor, earliest) {
        (Some(dx), _) => (start, dx),
        (None, Some((t, dx))) => (t, dx),
        (None, None) => return 0.0,
    };
    let span = release_t - t0;
    if span < MIN_SPAN {
        return 0.0;
    }
    let v = -(release_dx - dx0) / span as f32;
    if v.is_finite() { v.clamp(-MAX_SPEED, MAX_SPEED) } else { 0.0 }
}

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
                self.samples.push_back((t, dx));
                while self.samples.len() > 2
                    && t - self.samples.front().map_or(t, |(ft, _)| *ft) > VELOCITY_WINDOW
                {
                    self.samples.pop_front();
                }
                self.velocity = window_velocity(&self.samples, t, dx);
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
                let v = if drag.cancelled() {
                    0.0
                } else {
                    window_velocity(&self.samples, drag.time(), drag.dx)
                };
                self.velocity = v;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(seq: &[(f64, f32)]) -> VecDeque<(f64, f32)> {
        seq.iter().copied().collect()
    }

    #[test]
    fn release_velocity_uses_the_window_ending_at_release_time() {
        let fling = samples(&[
            (0.0, 0.0),
            (0.016, -20.0),
            (0.032, -40.0),
            (0.048, -60.0),
            (0.064, -80.0),
            (0.080, -100.0),
            (0.096, -120.0),
        ]);
        let fast = window_velocity(&fling, 0.096, -120.0);
        assert!(fast > 1000.0, "fling velocity {fast}");
        let paused = window_velocity(&fling, 0.18, -120.0);
        assert!(
            paused > 0.0 && paused < fast,
            "pause decays momentum: {paused} vs {fast}"
        );
        assert_eq!(window_velocity(&fling, 0.25, -120.0), 0.0);
        assert_eq!(window_velocity(&fling, 0.35, -120.0), 0.0);

        let slowing = samples(&[
            (0.0, 0.0),
            (0.016, -20.0),
            (0.032, -34.0),
            (0.048, -42.0),
            (0.064, -46.0),
            (0.080, -48.0),
        ]);
        let slow = window_velocity(&slowing, 0.08, -48.0);
        assert!(slow > 0.0 && slow < fast, "slowing reduces momentum: {slow} vs {fast}");

        let too_short = samples(&[(0.0, 0.0), (0.01, -20.0)]);
        assert_eq!(window_velocity(&too_short, 0.01, -20.0), 0.0);
    }
}
