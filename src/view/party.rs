//! The party strip and the person panel.
//!
//! Fidelity (Dart `shell/party_strip.dart`, `shell/person_card.dart`):
//! one chip per member — coloured initial, name, a standing badge
//! (BRB/AFK/out/reconnecting/can't play/loading), the host crown —
//! and a click pins the person's card with the same actions the Dart
//! members card offers (`memberActions`): Don't wait for / Wait for,
//! Back, Set out, Nudge. `in` is only ever sent for oneself (the
//! protocol forbids it on others).

use rune::tok::{self, type_};
use rune::{Color, El, col, el, row, text};
use starsync_core::{Member, Presence};
use starsync_core::protocol::clean_member_color;

use crate::state::State;

fn chip_button(key: String, label: &str, t: &tok::Theme, press: fn(&mut State)) -> El {
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .px(10.0)
        .py(6.0)
        .radius(7.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .on_press(press)
        .child(text(label.to_owned()).font(type_::LABEL).color(t.text))
}

/// The member's colour: their wire `#rrggbb` when valid, else a
/// stable hash-of-name pick from the palette.
pub(crate) fn member_color(member: &Member) -> Color {
    if let Some(raw) = &member.color {
        let cleaned = clean_member_color(raw);
        if cleaned.len() == 7 {
            let hex = u32::from_str_radix(&cleaned[1..], 16).unwrap_or(0);
            let channel = |shift: u32| rune::color::srgb_decode(((hex >> shift) & 0xff) as f32 / 255.0);
            return Color {
                r: channel(16),
                g: channel(8),
                b: channel(0),
                a: 1.0,
            };
        }
    }
    const PALETTE: [(f32, f32, f32); 8] = [
        (0.55, 0.35, 0.85),
        (0.25, 0.65, 0.85),
        (0.30, 0.80, 0.55),
        (0.90, 0.65, 0.30),
        (0.90, 0.45, 0.45),
        (0.40, 0.75, 0.75),
        (0.85, 0.50, 0.70),
        (0.55, 0.70, 0.35),
    ];
    let mut hash: u32 = 0;
    for byte in member.name.bytes() {
        hash = hash.wrapping_mul(31).wrapping_add(u32::from(byte));
    }
    let (r, g, b) = PALETTE[(hash as usize) % PALETTE.len()];
    let channel = rune::color::srgb_decode;
    Color {
        r: channel(r),
        g: channel(g),
        b: channel(b),
        a: 1.0,
    }
}

/// Badge one word on the chip (Dart `presenceText`, short form).
fn badge(member: &Member) -> Option<&'static str> {
    if member.gone() {
        Some("reconnecting")
    } else if member.error.is_some() {
        Some("can't play")
    } else if member.loading {
        Some("loading")
    } else {
        match member.presence_parsed() {
            Presence::In => None,
            Presence::Brb => Some("BRB"),
            Presence::Afk => Some("AFK"),
            Presence::Out => Some("out"),
        }
    }
}

/// The standing in words for the person panel.
pub(crate) fn standing_words(member: &Member) -> &'static str {
    if member.gone() {
        "Reconnecting"
    } else if member.error.is_some() {
        "Can't play"
    } else if member.loading {
        "Loading…"
    } else {
        match member.presence_parsed() {
            Presence::In => "Watching",
            Presence::Brb => "BRB",
            Presence::Afk => "AFK",
            Presence::Out => "Out",
        }
    }
}

fn first_word(name: &str) -> &str {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        "them"
    } else {
        trimmed.split_whitespace().next().unwrap_or("them")
    }
}

fn initial(name: &str) -> String {
    name.trim()
        .chars()
        .next()
        .map(|ch| ch.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "?".to_owned())
}

/// Top strip: media/server name at the left, one chip per member,
/// Leave at the right (Dart: Invite yours / Leave a friend's server;
/// invite-copying is out of this slice).
pub(crate) fn party_strip(s: &State, t: &tok::Theme) -> El {
    let title = s
        .sync
        .as_ref()
        .and_then(|side| side.coord.media_name().map(str::to_owned))
        .unwrap_or_else(|| "Watching together".to_owned());
    let mut strip = row()
        .key("party-strip")
        .w_full()
        .h(52.0)
        .px(10.0)
        .gap(8.0)
        .items_center()
        .fill(t.card)
        .child(
            text(title)
                .key("party-title")
                .font(type_::LABEL)
                .color(t.text),
        );
    if let Some(side) = &s.sync {
        for member in side.coord.members() {
            let id = member.id.clone();
            let mut chip = row()
                .key(format!("member-{}", member.id))
                .role("button")
                .label(member.name.clone())
                .focusable(true)
                .px(8.0)
                .py(4.0)
                .gap(6.0)
                .radius(16.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .items_center()
                .on_press(move |s: &mut State| s.select_member(&id))
                .child(
                    el().size(28.0, 28.0)
                        .radius(14.0)
                        .fill(member_color(&member))
                        .center()
                        .child(
                            text(initial(&member.name))
                                .font(type_::LABEL)
                                .color(Color::WHITE),
                        ),
                )
                .child(
                    text(member.name.clone())
                        .font(type_::LABEL)
                        .color(t.text),
                );
            if member.host {
                chip = chip.child(
                    text("host")
                        .font(type_::LABEL)
                        .color(tok::accent(0, true)),
                );
            }
            if let Some(badge) = badge(&member) {
                chip = chip.child(
                    text(badge.to_owned())
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                );
            }
            strip = strip.child(chip);
        }
    }
    strip = strip
        .child(el().grow(1.0).h_full())
        .child(chip_button(
            "leave".to_owned(),
            "Leave",
            t,
            State::leave_session,
        ));
    strip
}

/// The pinned person card under the strip, when a chip was clicked.
pub(crate) fn person_panel(s: &State, t: &tok::Theme) -> Option<El> {
    let side = s.sync.as_ref()?;
    let selected = s.selected_member.as_ref()?;
    let member = side.coord.members().into_iter().find(|m| &m.id == selected)?;
    let own_id = side.coord.own_member_id().to_owned();
    let is_self = member.id == own_id && !own_id.is_empty();
    let name = first_word(&member.name).to_owned();
    let waited = member.presence_parsed() == Presence::Brb
        || member.loading
        || side.coord.is_waited_for(&member.id);
    let is_out = member.presence_parsed().is_out();

    let mut actions = row().key("person-actions").gap(8.0);
    let id = member.id.clone();
    if !is_self && waited {
        let label = format!("Don't wait for {name}");
        actions = actions.child(
            el().key("person-dont-wait")
                .role("button")
                .label(label.clone())
                .focusable(true)
                .px(10.0)
                .py(6.0)
                .radius(7.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut State| {
                    let id = id.clone();
                    s.person_dont_wait(&id);
                })
                .child(text(label).font(type_::LABEL).color(t.text)),
        );
    } else if !is_self && !is_out && !member.gone() {
        let label = format!("Wait for {name}");
        actions = actions.child(
            el().key("person-wait")
                .role("button")
                .label(label.clone())
                .focusable(true)
                .px(10.0)
                .py(6.0)
                .radius(7.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut State| {
                    let id = id.clone();
                    s.person_wait_for(&id);
                })
                .child(text(label).font(type_::LABEL).color(t.text)),
        );
    }
    if is_self && member.presence_parsed() == Presence::Brb {
        actions = actions.child(chip_button(
            "person-back".to_owned(),
            "Back",
            t,
            State::person_back_self,
        ));
    }
    if is_self && is_out {
        actions = actions.child(chip_button(
            "person-back".to_owned(),
            "Bring back",
            t,
            State::person_back_self,
        ));
    }
    if !is_out {
        let id_out = member.id.clone();
        actions = actions.child(
            el().key("person-out")
                .role("button")
                .label("Set out".to_owned())
                .focusable(true)
                .px(10.0)
                .py(6.0)
                .radius(7.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut State| {
                    let id = id_out.clone();
                    s.person_set_out(&id);
                })
                .child(
                    text("Set out".to_owned())
                        .font(type_::LABEL)
                        .color(t.text),
                ),
        );
    }
    if !is_self {
        let id_nudge = member.id.clone();
        actions = actions.child(
            el().key("person-nudge")
                .role("button")
                .label("Nudge".to_owned())
                .focusable(true)
                .px(10.0)
                .py(6.0)
                .radius(7.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut State| {
                    let id = id_nudge.clone();
                    s.person_nudge(&id);
                })
                .child(text("Nudge".to_owned()).font(type_::LABEL).color(t.text)),
        );
    }

    Some(
        col()
            .key("person-panel")
            .w_full()
            .padding(10.0)
            .gap(8.0)
            .radius(10.0)
            .fill(t.card)
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .child(
                        text(member.name.clone())
                            .key("person-name")
                            .font(type_::BODY)
                            .color(t.text),
                    )
                    .child(
                        text(standing_words(&member).to_owned())
                            .key("person-standing")
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    )
                    .child(el().grow(1.0).h_full())
                    .child(chip_button(
                        "person-close".to_owned(),
                        "Close",
                        t,
                        State::close_person,
                    )),
            )
            .child(actions),
    )
}
