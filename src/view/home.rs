//! The home/connect screen: server address + password + your name,
//! the join-offer card for a cold-start invite link, plain-words
//! status with Retry (refused) / Cancel (connecting), and recents.

use rune::tok::{self, type_};
use rune::{Cx, El, col, el, row, text, text_input};

use crate::state::State;
use crate::sync::ConnState;

fn button(key: &'static str, label: &str, t: &tok::Theme, press: fn(&mut State)) -> El {
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .px(14.0)
        .py(8.0)
        .radius(8.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .on_press(press)
        .child(text(label.to_owned()).font(type_::LABEL).color(t.text))
}

fn field(
    key: &'static str,
    label: &str,
    edit: &rune::TextEdit,
    placeholder: &str,
    secure: bool,
    t: &tok::Theme,
    edit_lens: fn(&mut State) -> &mut rune::TextEdit,
) -> El {
    let mut input = text_input(edit, type_::BODY)
        .key(key)
        .label(label.to_owned())
        .placeholder(placeholder.to_owned(), t.text_secondary)
        .color(t.text)
        .h(34.0)
        .py(7.0)
        .px(10.0)
        .radius(7.0)
        .fill(t.control_track)
        .single_line()
        .on_edit(edit_lens);
    if secure {
        input = input.secure();
    }
    col()
        .gap(4.0)
        .child(
            text(label.to_owned())
                .font(type_::LABEL)
                .color(t.text_secondary),
        )
        .child(input)
}

pub(crate) fn home_view(s: &State, _: &mut Cx<State>, dark: bool) -> El {
    let t = crate::view::theme(dark);
    let mut screen = col()
        .key("home-screen")
        .w_full()
        .h_full()
        .fill(t.bg)
        .padding(20.0)
        .gap(12.0)
        .child(
            text("Starsync")
                .font(type_::TITLE)
                .color(t.text),
        );

    // Cold-start invite offer (Dart `join_offer_card.dart`): the link's
    // server name when it carries one, else its address.
    if let Some(offer) = &s.offer {
        let title = offer
            .name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| offer.address());
        screen = screen.child(
            col()
                .key("join-offer")
                .w_full()
                .padding(12.0)
                .gap(8.0)
                .radius(10.0)
                .fill(t.card)
                .child(
                    text(format!("Join {title}?"))
                        .font(type_::BODY)
                        .color(t.text),
                )
                .child(
                    text(offer.address())
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(button("join-offer-join", "Join", &t, State::join_offer))
                        .child(button(
                            "join-offer-dismiss",
                            "Not now",
                            &t,
                            State::dismiss_offer,
                        )),
                ),
        );
    }

    screen = screen
        .child(field(
            "server-field",
            "Server address",
            &s.home_address,
            "host:port",
            false,
            &t,
            |s: &mut State| &mut s.home_address,
        ))
        .child(field(
            "password-field",
            "Server password",
            &s.home_password,
            "password (if the server has one)",
            true,
            &t,
            |s: &mut State| &mut s.home_password,
        ))
        .child(field(
            "name-field",
            "Your name",
            &s.home_name,
            "Rune",
            false,
            &t,
            |s: &mut State| &mut s.home_name,
        ));

    let refused = matches!(
        s.sync.as_ref().map(|side| side.conn.state()),
        Some(ConnState::Refused { .. } | ConnState::Replaced)
    );
    let connecting = matches!(
        s.sync.as_ref().map(|side| side.conn.state()),
        Some(ConnState::Connecting)
    );
    let mut actions = row()
        .key("connect-actions")
        .gap(8.0)
        .child(button("connect", "Connect", &t, State::connect_from_home));
    if refused {
        actions = actions.child(button("retry", "Retry", &t, State::retry_connect));
    }
    if connecting {
        actions = actions.child(button("cancel", "Cancel", &t, State::cancel_connect));
    }
    screen = screen
        .child(actions)
        .child(
            text(s.connect_status_text())
                .key("connect-status")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );

    if !s.settings.recents.is_empty() {
        let mut recents = col().key("recents").gap(4.0).child(
            text("Recent servers")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
        for (index, recent) in s.settings.recents.iter().enumerate() {
            let label = if recent.name.is_empty() {
                recent.address.clone()
            } else {
                format!("{} · {}", recent.name, recent.address)
            };
            let key = format!("recent-{index}");
            recents = recents.child(
                el().key(key)
                    .role("button")
                    .label(label.clone())
                    .focusable(true)
                    .px(10.0)
                    .py(6.0)
                    .radius(7.0)
                    .fill(t.control_track)
                    .cursor(rune::Cursor::Pointer)
                    .on_press(move |s: &mut State| s.apply_recent(index))
                    .child(text(label).font(type_::LABEL).color(t.text)),
            );
        }
        screen = screen.child(recents);
    }
    screen
}
