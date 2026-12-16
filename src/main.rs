//! Starsync (Rune port) — skeleton. Proves the shell loop only: one state
//! struct, one view tree, one input. Everything domain-shaped (room, sync
//! clock, player) lands per AGENTS.md's reading list, not here.

#![forbid(unsafe_code)]

use rune::tok::{self, motion, type_};
use rune::{AppSpec, Cx, El, col, el, text};

#[derive(Default)]
struct State {
    synced: bool,
}

fn view(s: &State, _: &mut Cx<State>) -> El {
    let t = tok::theme(true);
    let label = text(if s.synced {
        "In sync — everyone plays together"
    } else {
        "Not in a room yet"
    })
    .font(type_::TITLE)
    .color(t.text);
    let knob = el()
        .key("knob")
        .size(18.0, 18.0)
        .radius(9.0)
        .fill(t.knob)
        .absolute(if s.synced { 18.0 } else { 2.0 }, 2.0);
    let toggle = el()
        .key("sync-toggle")
        .role("switch")
        .label("Sync")
        .checked(s.synced)
        .focusable(true)
        .size(38.0, 22.0)
        .radius(11.0)
        .fill(if s.synced {
            tok::accent(0, true)
        } else {
            t.control_off
        })
        .motion(motion::SNAPPY)
        .on_press(|s: &mut State| s.synced = !s.synced)
        .child(knob);
    col()
        .w_full()
        .h_full()
        .center()
        .gap(16.0)
        .fill(t.bg)
        .child(label)
        .child(toggle)
}

fn main() {
    rune::run(AppSpec {
        scenes: &[("synced", |s: &mut State| s.synced = true)],
        ..AppSpec::new("Starsync", (640.0, 400.0), State::default, view)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn a_tap_flips_the_sync_toggle() {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(State::default(), view, (640.0, 400.0), env);
        rt.frame(0.0);
        let (x, y) = rt.find("sync-toggle").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.synced);
    }
}
