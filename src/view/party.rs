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
use rune::{Color, El, TextStyle, Tx, col, el, row, text};
use starsync_core::{Member, Presence};
use starsync_core::protocol::clean_member_color;

use crate::state::{ShellTab, State};
use crate::view::primary;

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

/// Contrast-aware initial colour: dark letter on pale member
/// colours, white otherwise (Dart `avatar.dart` initial fg flips).
fn initial_color(color: Color) -> Color {
    let lum = 0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b;
    if lum > 0.30 {
        Color { r: 0.08, g: 0.08, b: 0.09, a: 1.0 }
    } else {
        Color::WHITE
    }
}

fn avatar_circle(key: String, name: &str, color: Color) -> El {
    el().key(key)
        .role("button")
        .label(name.to_owned())
        .focusable(true)
        .size(48.0, 48.0)
        .radius(24.0)
        .fill(color)
        .cursor(rune::Cursor::Pointer)
        .center()
        .child(
            text(initial(name))
                .font(TextStyle::new(20.0, 600.0))
                .color(initial_color(color)),
        )
}

/// One strip tab (party_strip.dart:386-452): label w700 primary when
/// selected (w500 onSurfaceVariant otherwise) over a 22×3 underline.
/// The underline width change rides Rune's layout tracks if they
/// animate same-element width at this pin (unverified in-app — the
/// 320 ms grow may land as a cut; flagged in the slice report).
fn strip_tab(s: &State, t: &tok::Theme, dark: bool, tab: ShellTab, compact: bool) -> El {
    let selected = s.tab == tab;
    let prim = primary(dark);
    let key = match tab {
        ShellTab::Library => "tab-library",
        ShellTab::Settings => "tab-settings",
    };
    el().key(key)
        .role("button")
        .label(tab.label().to_owned())
        .focusable(true)
        .a11y_selected(selected)
        .px(if compact { 8.0 } else { 12.0 })
        .h_full()
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut State| s.select_tab(tab))
        .child(
            col()
                .gap(4.0)
                .items_center()
                .child(
                    text(tab.label().to_owned())
                        .font(TextStyle::new(14.0, if selected { 700.0 } else { 500.0 }))
                        .color(if selected { prim } else { t.text_secondary }),
                )
                .child(
                    el().key(format!("{key}-underline"))
                        .w(if selected { 22.0 } else { 0.0 })
                        .h(3.0)
                        .radius(2.0)
                        .fill(prim)
                        .a11y_hidden(),
                ),
        )
}

/// The strip Invite button: copies the current server's invite
/// (connected) or opens the join popover (alone) — see
/// `State::invite_pressed`. Dart shows Invite on your own server;
/// ours has none, so online it copies the joined server's link and
/// sits beside Leave (flagged deviation).
fn invite_button(_t: &tok::Theme, dark: bool) -> El {
    el().key("strip-invite")
        .role("button")
        .label("Invite".to_owned())
        .focusable(true)
        .px(14.0)
        .py(7.0)
        .radius(8.0)
        .fill(primary(dark))
        .cursor(rune::Cursor::Pointer)
        .on_press(|s: &mut State, tx: &mut Tx| s.invite_pressed(tx))
        .child(text("Invite".to_owned()).font(type_::LABEL).color(Color::WHITE))
}

fn strip_button(key: &'static str, label: &str, t: &tok::Theme, filled: bool, dark: bool, press: fn(&mut State)) -> El {
    let (fill, fg) = if filled {
        (primary(dark), Color::WHITE)
    } else {
        (t.control_track, t.text)
    };
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .px(14.0)
        .py(7.0)
        .radius(8.0)
        .fill(fill)
        .cursor(rune::Cursor::Pointer)
        .on_press(press)
        .child(text(label.to_owned()).font(type_::LABEL).color(fg))
}

/// The persistent party strip (party_strip.dart:50-254): own avatar
/// 48, tabs, then the social branch (online: avatar stack of the
/// others ≤5/≤3 compact, server label + ready count, chat button
/// with unread badge, Leave — ours is always a friend's server, no
/// embedded "your server") or the alone branch (Join a friend,
/// Invite). Rune's own-frame caption buttons draw over the trailing
/// reserve (`chrome.trailing`); empty strip space drags the window.
pub(crate) fn party_strip(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    compact: bool,
    leading: f32,
    trailing: f32,
) -> El {
    let prim = primary(dark);
    // Social = a live session (online, or in the reconnect loop
    // after having been online — the same set `in_session` uses).
    let online = s
        .sync
        .as_ref()
        .is_some_and(|side| side.conn.state().online() || side.conn.state().retrying());
    let members: Vec<Member> = s
        .sync
        .as_ref()
        .map(|side| side.coord.members())
        .unwrap_or_default();
    let own_id = s
        .sync
        .as_ref()
        .map(|side| side.coord.own_member_id().to_owned())
        .unwrap_or_default();
    let own_member = members.iter().find(|m| m.id == own_id && !own_id.is_empty());

    // Own avatar: the profile picture slot — a picture is not wired
    // (profile card is a deferred extra); member colour + initial,
    // else the typed profile name's initial on the accent.
    let (own_name, own_color) = match own_member {
        Some(m) => (m.name.clone(), member_color(m)),
        None => {
            let name = s.home_name.text.trim().to_owned();
            let shown = if name.is_empty() { "Rune".to_owned() } else { name };
            (shown, prim)
        }
    };
    let own_key = own_member.map(|m| m.id.clone());
    let mut strip = row()
        .key("party-strip")
        .w_full()
        .h(60.0)
        .pl(16.0)
        .pr(8.0)
        .items_center()
        .fill(t.bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.separator.alpha(0.4))
        .window_drag();
    if leading > 0.0 {
        strip = strip.child(el().w(leading).h_full().a11y_hidden());
    }
    let own_avatar = avatar_circle("strip-profile".to_owned(), &own_name, own_color)
        .on_press(move |s: &mut State| {
            if let Some(id) = &own_key {
                s.select_member(id);
            }
        });
    strip = strip
        .child(own_avatar)
        .child(el().w(12.0).h_full().a11y_hidden())
        .child(strip_tab(s, t, dark, ShellTab::Library, compact))
        .child(strip_tab(s, t, dark, ShellTab::Settings, compact))
        .child(el().grow(1.0).h_full().a11y_hidden());

    if online {
        let others: Vec<&Member> = members
            .iter()
            .filter(|m| m.id != own_id || own_id.is_empty())
            .collect();
        let shown_cap = if compact { 3 } else { 5 };
        let mut stack = row().key("party-avatars").items_center();
        for (i, member) in others.iter().take(shown_cap).enumerate() {
            let id = member.id.clone();
            let mut av = avatar_circle(format!("member-{}", member.id), &member.name, member_color(member))
                .on_press(move |s: &mut State| s.select_member(&id));
            if i > 0 {
                av = av.ml(-14.0);
            }
            stack = stack.child(av);
        }
        if others.len() > shown_cap {
            stack = stack.child(
                el().key("party-more")
                    .size(48.0, 48.0)
                    .ml(-14.0)
                    .radius(24.0)
                    .fill(t.control_track)
                    .center()
                    .child(
                        text(format!("+{}", others.len() - shown_cap))
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    ),
            );
        }
        strip = strip.child(stack).child(el().w(10.0).h_full().a11y_hidden());
        if !compact {
            let ready = members
                .iter()
                .filter(|m| !m.gone() && m.error.is_none() && !m.loading && m.presence_parsed() != Presence::Out)
                .count();
            let server = s
                .sync
                .as_ref()
                .and_then(|side| side.conn.params())
                .map(|p| p.host.clone())
                .unwrap_or_default();
            strip = strip.child(
                col()
                    .key("server-label")
                    .gap(1.0)
                    .px(6.0)
                    .child(
                        text(server)
                            .font(TextStyle::new(13.0, 600.0))
                            .color(t.text),
                    )
                    .child(
                        text(format!("ready {ready}/{}", members.len()))
                            .key("server-ready")
                            .font(TextStyle::new(12.0, 400.0))
                            .color(t.text_secondary),
                    ),
            ).child(el().w(6.0).h_full().a11y_hidden());
        }
        let unread = s.unread_chat();
        let mut chat = el().key("strip-chat")
            .role("button")
            .label("Chat".to_owned())
            .focusable(true)
            .px(10.0)
            .py(6.0)
            .radius(8.0)
            .fill(if s.chat_open { prim.alpha(0.25) } else { t.control_track })
            .cursor(rune::Cursor::Pointer)
            .on_press(|s: &mut State, _tx: &mut Tx| s.toggle_chat())
            .child(text("Chat".to_owned()).font(type_::LABEL).color(t.text));
        if unread > 0 {
            chat = chat.child(
                el().key("strip-chat-badge")
                    .px(5.0)
                    .py(1.0)
                    .radius(7.0)
                    .fill(prim)
                    .child(text(format!("{unread}")).font(TextStyle::new(10.0, 700.0)).color(Color::WHITE)),
            );
        }
        strip = strip
            .child(chat)
            .child(el().w(4.0).h_full().a11y_hidden())
            .child(invite_button(t, dark))
            .child(el().w(4.0).h_full().a11y_hidden())
            .child(strip_button("leave", "Leave", t, false, dark, State::leave_session));
    } else {
        let join_label = if compact { "Join" } else { "Join a friend" };
        strip = strip
            .child(strip_button("strip-join", join_label, t, false, dark, |s: &mut State| {
                s.open_join_popover();
            }))
            .child(el().w(8.0).h_full().a11y_hidden())
            .child(invite_button(t, dark));
    }
    if trailing > 0.0 {
        strip = strip.child(el().w(trailing).h_full().a11y_hidden());
    }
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
