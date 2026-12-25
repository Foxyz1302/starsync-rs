//! Full-player secondary hold. Capture stays on the video while the wheel is visible.
use super::*;
use crate::state::PlayerMode;
use starsync_core::{Presence, ending_range};

#[derive(Clone, Copy)]
enum Slot {
    Brb,
    Back,
    Out,
    Join,
    Opening,
    Next,
    Skip,
}

impl Slot {
    fn info(self, s: &State) -> (&'static str, &'static str, bool) {
        match self {
            Self::Brb => ("BRB", glyphs::COFFEE, s.sync.is_some() && !s.self_is_out()),
            Self::Back => ("I'm back", glyphs::HAND, true),
            Self::Out => ("Out", glyphs::EYE_OFF, s.sync.is_some()),
            Self::Join => ("Join", glyphs::LOG_IN, true),
            Self::Opening => ("Skip OP", glyphs::FAST_FORWARD, true),
            Self::Next => ("Next", glyphs::SKIP_FORWARD, s.next_label().is_some()),
            Self::Skip => (
                "Skip 1:30",
                glyphs::FAST_FORWARD,
                s.duration > 0. && !s.is_live(),
            ),
        }
    }

    fn pick(self, s: &mut State, scale: f32) {
        if !self.info(s).2 {
            return;
        }
        match self {
            Self::Back | Self::Join => s.person_back_self(),
            Self::Brb | Self::Out => {
                if let Some(side) = &mut s.sync {
                    let msgs = if matches!(self, Self::Brb) {
                        let playing = side
                            .coord
                            .last_state()
                            .is_some_and(|r| r.transport == "playing");
                        side.coord.set_brb(true, playing)
                    } else {
                        side.coord.set_out_self(None)
                    };
                    s.send_msgs(msgs);
                }
            }
            Self::Opening => {
                if let Some(offer) = s.skip_offer() {
                    s.apply_skip_offer(offer, scale);
                }
            }
            Self::Next => {
                s.play_next();
            }
            Self::Skip => s.skip_forward_90(scale),
        }
    }
}

fn slots(s: &State) -> [Slot; 3] {
    let me = s
        .sync
        .as_ref()
        .map_or(Presence::In, |side| side.coord.own_presence());
    let pos = s.display_position();
    let right = if s.skip_offer().is_some_and(|o| o.kind == SkipKind::Opening) {
        Slot::Opening
    } else if !s.is_live()
        && s.duration > 0.
        && (s.duration - pos <= 90.
            || ending_range(&s.segments, &s.marked_chapters()).is_some_and(|ed| pos >= ed.start))
    {
        Slot::Next
    } else {
        Slot::Skip
    };
    [
        if matches!(me, Presence::Brb | Presence::Afk) {
            Slot::Back
        } else {
            Slot::Brb
        },
        right,
        if me.is_out() { Slot::Join } else { Slot::Out },
    ]
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Hold {
    x: f32,
    y: f32,
    scale: f32,
    reveal: f64,
    hot: Option<usize>,
    pub(crate) shown: bool,
    media: Option<i64>,
}

fn media(s: &State) -> Option<i64> {
    s.sync.as_ref()?.coord.last_state().map(|r| r.media_id)
}

pub(crate) fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let Some(hold) = s.radial else { return false };
    if s.player_mode() != PlayerMode::Full || s.shot.is_some() || media(s) != hold.media {
        s.radial = None;
        return true;
    }
    if !hold.shown {
        if now >= hold.reveal {
            s.radial = Some(Hold {
                shown: true,
                ..hold
            });
            return true;
        }
        tx.wake_after(std::time::Duration::from_secs_f64(hold.reveal - now));
    }
    false
}

pub(super) fn drag(s: &mut State, d: &mut Drag, tx: &mut Tx) {
    if tx.button() == PointerButton::Primary {
        // Windowed player: LMB-drag anywhere on the picture moves the
        // whole window (opt-out in the player settings). Wait for the
        // same 8 pt slop the titlebar uses so a stationary click still
        // reaches video_primary_press for the double-click fullscreen
        // toggle, and leave fullscreen/screenshot gestures, touches
        // and drags starting on the control bars alone.
        const WINDOW_DRAG_SLOP: f32 = 8.0;
        if s.settings.drag_video_moves_window
            && !d.touch()
            && !s.on_player_bars(d.start_y)
            && !s.fullscreen
            && s.player_mode() == PlayerMode::Full
            && s.shot.is_none()
            && d.phase == Phase::Move
            && d.dx.abs().max(d.dy.abs()) >= WINDOW_DRAG_SLOP
        {
            s.video_click = None;
            tx.drag_window();
        }
        tx.live_only();
        return;
    }
    if tx.button() != PointerButton::Secondary {
        return;
    }
    match d.phase {
        Phase::Down => {
            if s.player_mode() != PlayerMode::Full || s.shot.is_some() {
                return;
            }
            let short = d.w.min(d.h);
            let scale = (short / 720.).clamp(1., 1.6).min(short / 264.);
            let r = 132. * scale;
            s.radial = Some(Hold {
                x: d.x.clamp(r, (d.w - r).max(r)),
                y: d.y.clamp(r, (d.h - r).max(r)),
                scale,
                reveal: tx.clock() + 0.15,
                hot: None,
                shown: false,
                media: media(s),
            });
            tx.wake_after(std::time::Duration::from_millis(150));
        }
        Phase::Move => {
            let Some(h) = &mut s.radial else { return };
            let (x, y) = (d.x - h.x, d.y - h.y);
            h.hot = if x.hypot(y) < 34. * h.scale {
                None
            } else if y.abs() > x.abs() {
                Some(if y < 0. { 0 } else { 2 })
            } else {
                (x > 0.).then_some(1)
            };
            h.shown |= h.hot.is_some();
        }
        Phase::Up => {
            if let Some(h) = s.radial.take()
                && !d.cancelled()
                && h.media == media(s)
                && s.player_mode() == PlayerMode::Full
                && let Some(i) = h.hot
            {
                slots(s)[i].pick(s, tx.scale());
            }
        }
    }
}

pub(super) fn wheel(s: &State) -> Option<El> {
    use std::f32::consts::FRAC_PI_2;
    let h = s.radial.filter(|h| h.shown)?;
    let k = h.scale;
    let r = 124. * k;
    let items = slots(s).map(|slot| slot.info(s));
    let mut layer = el()
        .key("player-radial")
        .absolute(h.x - r, h.y - r)
        .size(2. * r, 2. * r)
        .radius(r)
        .fill(Color::srgba(0x17161BE6))
        .backdrop_blur(rune::BackdropBlur::new(16.))
        .border(1., Color::WHITE.alpha(0.2));
    let sectors = canvas_with(move |_, _| {
        let mut shape = Shape::new();
        for i in 0..4 {
            let angle = (i as f32 - 1.) * FRAC_PI_2;
            let arc = |j: usize, radius: f32| {
                let a = angle + (j as f32 / 32. - 0.5) * (FRAC_PI_2 - 0.03);
                [r + radius * k * a.cos(), r + radius * k * a.sin()]
            };
            let points: Vec<_> = (0..=32)
                .map(|j| arc(j, 122.))
                .chain((0..=32).rev().map(|j| arc(j, 34.)))
                .collect();
            let fill = if i == 3 {
                Color::BLACK.alpha(0.28)
            } else if h.hot == Some(i) && items[i].2 {
                primary(true).alpha(0.45)
            } else {
                Color::WHITE.alpha(0.07)
            };
            shape = shape.fill(points, fill);
        }
        shape
    });
    layer = layer.child(sectors.absolute(0., 0.).w_full().h_full());
    for (i, (label, icon, enabled)) in items.into_iter().enumerate() {
        let (x, y) = [(0., -78.), (78., 0.), (0., 78.)][i];
        let color = Color::WHITE.alpha(if enabled { 1. } else { 0.4 });
        layer = layer.child(
            col()
                .key(format!("radial-{i}"))
                .absolute(r + (x - 43.) * k, r + (y - 24.) * k)
                .size(86. * k, 48. * k)
                .center()
                .gap(3. * k)
                .child(icon_text(icon, 22. * k, color))
                .child(text(label).font(TextStyle::new(13. * k, 600.)).color(color)),
        );
    }
    Some(layer)
}
