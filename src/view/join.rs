//! The "Join a friend" popover card and the floating join-offer
//! card (Dart `shell/connect_cards.dart`, `shell/join_offer_card.dart`).
//! The card frame (360 px, r14, pad 16) and footer copy are Dart's;
//! presence motion is the popover scale-from-anchor approximation
//! (0.96 + fade, 320 ms Flutter ease — see view::EASE).

use rune::tok::{self, type_};
use rune::{Color, Curve, Easing, El, TextStyle, col, el, row, text, text_input};

use crate::state::health::RecentHealth;
use crate::state::{State, parse_address};
use crate::sync::ConnState;
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::{ease_tween, primary};

fn srgb(r: u8, g: u8, b: u8, a: f32) -> Color {
    let ch = |v: u8| rune::color::srgb_decode(v as f32 / 255.0);
    Color { r: ch(r), g: ch(g), b: ch(b), a }
}

/// `Colors.greenAccent.shade400` (recent online status).
fn online_green() -> Color {
    srgb(0x69, 0xf0, 0xae, 1.0)
}

/// `Colors.amber.shade300` (offer problem detail).
fn amber() -> Color {
    srgb(0xff, 0xd5, 0x4f, 1.0)
}

fn join_field(
    key: &'static str,
    placeholder: &str,
    edit: &rune::TextEdit,
    secure: bool,
    t: &tok::Theme,
    edit_lens: fn(&mut State) -> &mut rune::TextEdit,
) -> El {
    let mut input = text_input(edit, type_::BODY)
        .key(key)
        .w_full()
        .label(placeholder.to_owned())
        .placeholder(placeholder.to_owned(), t.text_secondary)
        .color(t.text)
        .h(36.0)
        .py(9.0)
        .px(12.0)
        .radius(12.0)
        .fill(t.control_track)
        .single_line()
        .on_edit(edit_lens)
        .on_submit(|s: &mut State, _tx: &mut rune::Tx| s.connect_from_join());
    if secure {
        input = input.secure();
    }
    input
}

fn recent_row(s: &State, t: &tok::Theme, index: usize, enabled: bool) -> El {
    let recent = &s.settings.recents[index];
    let (host, port) = parse_address(&recent.address).unwrap_or_else(|| (recent.address.clone(), 0));
    let health = s.health_for(&host, port);
    let (title, status, status_color, needs_update, version_message) = match &health {
        RecentHealth::Online { name, needs_update, version_message, .. } => {
            let title = if name.is_empty() { host.clone() } else { name.clone() };
            (title, health.status_text(), online_green(), *needs_update, version_message.clone())
        }
        other => (host.clone(), other.status_text(), t.text_secondary, false, String::new()),
    };
    let icon = if recent.password.is_empty() { glyphs::HISTORY } else { glyphs::LOCK };
    let mut subtitle = row()
        .gap(6.0)
        .items_center()
        .child(text(format!("{host}:{port}")).font(type_::LABEL).color(t.text_secondary))
        .child(
            text(status)
                .key("recent-status")
                .font(type_::LABEL)
                .color(status_color),
        );
    if needs_update {
        subtitle = subtitle.child(
            el().key("recent-needs-update")
                .px(6.0)
                .py(1.0)
                .radius(6.0)
                .fill(srgb(0x90, 0x00, 0x0a, 1.0))
                .label(version_message.clone())
                .help(version_message)
                .child(text("needs update").font(TextStyle::new(11.0, 400.0)).color(Color::WHITE)),
        );
    }
    let mut row_el = row()
        .key(format!("recent-{index}"))
        .role("button")
        .label(title.clone())
        .focusable(enabled)
        .w_full()
        .px(6.0)
        .py(4.0)
        .radius(10.0)
        .gap(10.0)
        .items_center();
    if enabled {
        row_el = row_el
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(move |s: &mut State| s.join_recent(index));
    } else {
        row_el = row_el.opacity(0.55);
    }
    row_el
        .child(icon_text(icon, 18.0, t.text_secondary))
        .child(
            col()
                .grow(1.0)
                .gap(1.0)
                .child(text(title).font(type_::BODY).color(t.text))
                .child(subtitle),
        )
        .child(
            el().key(format!("recent-forget-{index}"))
                .role("button")
                .label("Forget".to_owned())
                .help("Forget")
                .focusable(true)
                .px(5.0)
                .py(3.0)
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(move |s: &mut State| s.forget_recent(index))
                .child(icon_text(glyphs::CLOSE, 16.0, t.text_secondary)),
        )
        .child(icon_text(glyphs::LOG_IN, 18.0, t.text_secondary))
}

/// The join popover card (without scrim/positioning — the shell
/// anchors it top-right over a dim barrier).
pub(crate) fn join_card(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let mut card = col()
        .key("join-popover")
        .w(360.0)
        .padding(16.0)
        .gap(12.0)
        .radius(14.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(0.0, 8.0, Color::BLACK.alpha(0.4))
        // Scale-from-anchor 0.96 from the card's top-right (Dart
        // popover alignment), 320 ms Flutter ease in / easeIn out.
        .transition(rune::Transition::scale_anchor(0.96, rune::Vec2::new(1.0, 0.0)))
        .transition_motion(ease_tween(0.32), Curve::tween(0.32, Easing::EASE_IN))
        .child(
            text("Join a friend")
                .key("join-title")
                .font(TextStyle::new(16.0, 500.0))
                .color(t.text),
        );

    let connecting = matches!(
        s.sync.as_ref().map(|side| side.conn.state()),
        Some(ConnState::Connecting)
    );
    if !s.settings.recents.is_empty() {
        let mut recents = col().key("join-recents").gap(2.0).w_full().child(
            text("Recent").font(type_::LABEL).color(t.text_secondary),
        );
        for index in 0..s.settings.recents.len() {
            recents = recents.child(recent_row(s, t, index, !connecting));
        }
        card = card
            .child(recents)
            .child(el().key("join-divider").w_full().h(1.0).fill(t.separator).a11y_hidden());
    }

    let refused = matches!(
        s.sync.as_ref().map(|side| side.conn.state()),
        Some(ConnState::Refused { .. } | ConnState::Replaced)
    );

    card = card.child(
        col()
            .key("join-fields")
            .gap(8.0)
            .child(
                row()
                    .w_full()
                    .gap(12.0)
                    .child(
                        el().grow(1.0).min_w(0.0).child(join_field(
                            "join-address",
                            "IP, hostname or invite",
                            &s.join_address,
                            false,
                            t,
                            |s: &mut State| &mut s.join_address,
                        ).on_input_change(|s: &mut State, _| s.on_join_address_edited())),
                    )
                    .child(
                        el().w(72.0).child(join_field(
                            "join-port",
                            "Port",
                            &s.join_port,
                            false,
                            t,
                            |s: &mut State| &mut s.join_port,
                        )),
                    ),
            )
            .child(join_field(
                "join-password",
                "Password (optional)",
                &s.join_password,
                true,
                t,
                |s: &mut State| &mut s.join_password,
            )),
    );

    if connecting {
        card = card.child(
            col().key("join-busy").gap(4.0).child(
                el().key("join-progress")
                    .w_full()
                    .h(4.0)
                    .radius(2.0)
                    .fill(t.control_track)
                    .child(el().w_full().h_full().radius(2.0).fill(prim).a11y_hidden()),
            ).child(
                row().w_full().items_center().gap(8.0)
                    .child(text("Connecting…").font(type_::LABEL).color(t.text_secondary))
                    .child(el().grow(1.0).h_full().a11y_hidden())
                    .child(
                        el().key("join-cancel")
                            .role("button")
                            .label("Cancel".to_owned())
                            .focusable(true)
                            .px(10.0)
                            .py(5.0)
                            .radius(8.0)
                            .fill(t.control_track)
                            .cursor(rune::Cursor::Pointer)
                            .hover(ix::HOVER)
                            .pressable()
                            .on_press(State::cancel_connect)
                            .child(text("Cancel").font(type_::LABEL).color(t.text)),
                    ),
            ),
        );
    } else {
        card = card.child(
            el().key("join-submit")
                .role("button")
                .label("Join".to_owned())
                .focusable(true)
                .w_full()
                .py(9.0)
                .center()
                .radius(8.0)
                .fill(prim)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| s.connect_from_join())
                .child(text("Join").font(type_::LABEL).color(Color::WHITE)),
        );
    }

    let error_text = s
        .join_error
        .clone()
        .or_else(|| refused.then(|| s.connect_status_text()));
    if let Some(error) = error_text {
        let mut box_el = col()
            .key("join-error")
            .w_full()
            .gap(6.0)
            .padding(10.0)
            .radius(8.0)
            .fill(t.control_track)
            .child(text(error).font(type_::LABEL).color(t.text));
        if refused {
            let mut actions = row().gap(6.0).items_center().child(
                el().key("join-retry")
                    .role("button")
                    .label("Retry".to_owned())
                    .focusable(true)
                    .px(10.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(t.card)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .pressable()
                    .on_press(State::retry_connect)
                    .child(text("Retry").font(type_::LABEL).color(t.text)),
            );
            if s.join_update_offer() {
                actions = actions.child(
                    el().key("join-update")
                        .role("button")
                        .label("Check for the update".to_owned())
                        .focusable(true)
                        .px(10.0)
                        .py(5.0)
                        .radius(8.0)
                        .fill(t.card)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .pressable()
                        .on_press(|s: &mut State, _tx: &mut rune::Tx| s.check_updates())
                        .child(
                            row().gap(4.0).items_center()
                                .child(icon_text(glyphs::CLOUD_DOWNLOAD, 14.0, t.text))
                                .child(text("Check for the update").font(type_::LABEL).color(t.text)),
                        ),
                );
            }
            box_el = box_el.child(actions);
        }
        card = card.child(box_el);
    }

    card.child(
        text("Paste your friend's invite link (it carries the password), or their address and password. No account or Jellyfin needed. Your own server stays as it is.")
            .key("join-footer")
            .w_full()
            .wrap()
            .font(TextStyle::new(12.0, 400.0))
            .color(t.text_secondary),
    )
}

/// The floating join-offer card (top centre over the body; Dart
/// `join_offer_card.dart`, maxW 560, r14). `None` without an offer.
pub(crate) fn offer_card(s: &State, t: &tok::Theme, dark: bool, win_w: f32) -> Option<El> {
    let offer = s.offer.as_ref()?;
    let health = s.recent_health.get(&crate::state::health_key(&offer.host, offer.port));
    let (name, detail, problem) = match health {
        None => (
            offer.name.clone().unwrap_or_default(),
            "Checking the server…".to_owned(),
            false,
        ),
        Some(RecentHealth::Online { name, version, viewers, needs_update, version_message }) => {
            let detail = if *needs_update {
                version_message.clone()
            } else {
                let mut parts: Vec<String> = Vec::new();
                if !version.is_empty() {
                    parts.push(format!("Starsync {version}"));
                }
                if *viewers > 0 {
                    parts.push(format!("{viewers} watching"));
                }
                parts.join(" · ")
            };
            (name.clone(), detail, *needs_update)
        }
        Some(RecentHealth::Offline) => (
            offer.name.clone().unwrap_or_default(),
            "Can't reach it right now".to_owned(),
            true,
        ),
        Some(RecentHealth::Checking) => (
            offer.name.clone().unwrap_or_default(),
            "Checking the server…".to_owned(),
            false,
        ),
    };
    let question = if name.is_empty() {
        format!("Join {}?", offer.address())
    } else {
        format!("Join {name} ({})?", offer.address())
    };
    let card_w = 560.0f32.min((win_w - 32.0).max(240.0));
    let mut texts = col()
        .key("join-offer-texts")
        .grow(1.0)
        .gap(2.0)
        .child(
            text(question)
                .key("join-offer-question")
                .font(TextStyle::new(14.0, 600.0))
                .color(t.text),
        );
    if !detail.is_empty() {
        texts = texts.child(
            text(detail)
                .key("join-offer-detail")
                .font(TextStyle::new(12.0, 400.0))
                .color(if problem { amber() } else { t.text_secondary }),
        );
    }
    Some(
        row()
            .key("join-offer")
            .w(card_w)
            .pl(16.0)
            .pr(10.0)
            .pt(12.0)
            .pb(12.0)
            .gap(12.0)
            .items_center()
            .radius(14.0)
            .fill(t.card)
            .border(1.0, t.card_border)
            .shadow(0.0, 8.0, Color::BLACK.alpha(0.4))
            .transition(
                rune::Transition::offset(0.0, -24.0).combined(rune::Transition::opacity()),
            )
            .transition_motion(ease_tween(0.32), Curve::tween(0.32, Easing::EASE_IN))
            .child(icon_text(glyphs::LINK, 20.0, primary(dark)))
            .child(texts)
            .child(
                el().key("join-offer-dismiss")
                    .role("button")
                    .label("Not now".to_owned())
                    .focusable(true)
                    .px(10.0)
                    .py(6.0)
                    .radius(8.0)
                    .fill(t.control_track)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .pressable()
                    .on_press(|s: &mut State| s.dismiss_offer())
                    .child(text("Not now").font(type_::LABEL).color(t.text)),
            )
            .child(
                el().key("join-offer-join")
                    .role("button")
                    .label("Join".to_owned())
                    .focusable(true)
                    .px(12.0)
                    .py(6.0)
                    .radius(8.0)
                    .fill(primary(dark))
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .pressable()
                    .on_press(|s: &mut State| s.join_offer())
                    .child(text("Join").font(type_::LABEL).color(Color::WHITE)),
            ),
    )
}
