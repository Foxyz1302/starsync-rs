//! The Party settings page (Dart `shell/settings_tab.dart` Party:
//! You, How people look, Your server, Recent servers), plus the
//! Notifications / Library / Help pages filled by the following
//! chunks of the 8a slice.

use rune::tok::{self, type_};
use rune::{Color, El, TextStyle, Tx, col, el, row, text};
use starsync_core::Presence;
use starsync_core::settings_schema::{BadgeStyle, PROFILE_COLORS};

use crate::state::{State, host_port_valid, parse_address};
use crate::view::icons::{glyphs, icon_text};
use crate::view::party::{avatar_el, color_from_wire, standing_words};
use crate::view::settings::{action_button, cycle_select, muted_text, panel, setting_row, text_field};
use crate::view::primary;

fn pick_avatar(s: &mut State, tx: &mut Tx) {
    let options = rune::FileDialogOptions {
        title: "Pick a picture".to_owned(),
        ..Default::default()
    }
    .filter("Pictures", &["png", "jpg", "jpeg", "webp", "gif"]);
    tx.open_file(options, |s: &mut State, result, tx| {
        if let Ok(Some(path)) = result {
            s.on_avatar_file_picked(&path, tx.scale());
        }
    });
}

fn swatch(key: String, wire: &str, selected: bool, t: &tok::Theme) -> El {
    let color = color_from_wire(wire).unwrap_or(t.text_secondary);
    let owned = wire.to_owned();
    el().key(key)
        .role("button")
        .label(owned.clone())
        .a11y_selected(selected)
        .focusable(true)
        .size(22.0, 22.0)
        .radius(11.0)
        .fill(color)
        .border(if selected { 2.0 } else { 1.0 }, if selected { t.text } else { Color::WHITE.alpha(0.16) })
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut State, _tx: &mut Tx| s.on_party_color_picked(&owned))
}

fn you_panel(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let color = color_from_wire(&s.hello_color()).unwrap_or(prim);
    let has_picture = !s.settings.avatar_png_b64.is_empty();
    let own_member = s.sync.as_ref().and_then(|side| {
        let own_id = side.coord.own_member_id().to_owned();
        side.coord.members().into_iter().find(|m| m.id == own_id && !own_id.is_empty())
    });
    let online = own_member.is_some();
    let standing = match &own_member {
        Some(m) => standing_words(m).to_owned(),
        None => "Just you".to_owned(),
    };
    let name = if s.settings.name.trim().is_empty() { s.profile_name() } else { s.settings.name.clone() };

    let picture_label = if has_picture { "Change your picture" } else { "Add a picture" };
    let avatar = avatar_el(
        "profile-picture".to_owned(),
        &name,
        color,
        s.own_avatar(),
        own_member.as_ref().map(|m| m.presence_parsed()).unwrap_or(Presence::In),
        false,
        false,
        s.settings.badge_style == BadgeStyle::Words,
        s.settings.avatar_circle,
        64.0,
    )
    .label(picture_label.to_owned())
    .on_press(pick_avatar);

    let mut body = col().w_full().gap(10.0);
    let header = row().w(380.0).gap(14.0).items_center()
        .child(avatar)
        .child(
            col().grow(1.0).gap(4.0)
                .child(text_field(
                    "party-name",
                    "Your name",
                    &s.party_name,
                    false,
                    t,
                    |s: &mut State| {
                        s.on_party_name_edited();
                        &mut s.party_name
                    },
                    |_s: &mut State, _tx: &mut Tx| {},
                ))
                .child(
                    row().gap(6.0).items_center()
                        .child(el().size(8.0, 8.0).radius(4.0).fill(if online { Color { r: 0.3, g: 0.85, b: 0.45, a: 1.0 } } else { t.text_secondary }).a11y_hidden())
                        .child(text(standing).font(TextStyle::new(12.5, 400.0)).color(t.text_secondary)),
                ),
        );
    body = body.child(header);

    // Picture line + change/remove (Dart person card's edit rows).
    let mut picture_row = row().w_full().gap(8.0).items_center()
        .child(icon_text(glyphs::IMAGE, 15.0, t.text_secondary));
    if has_picture {
        let kb = (s.settings.avatar_png_b64.len() * 3 / 4) / 1024;
        picture_row = picture_row.child(
            text(format!("Picture · {kb} KB")).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary).grow(1.0),
        );
        picture_row = picture_row.child(action_button("profile-remove-picture", "Remove picture", false, t, dark, |s: &mut State, _tx: &mut Tx| {
            s.remove_profile_picture();
        }));
    }
    picture_row = picture_row.child(action_button("profile-change-picture", if has_picture { "Change picture" } else { "Add a picture" }, false, t, dark, pick_avatar));
    body = body.child(picture_row);

    if let Some(error) = &s.party_avatar_error {
        body = body.child(text(error.clone()).font(TextStyle::new(12.0, 400.0)).color(Color { r: 0.9, g: 0.45, b: 0.4, a: 1.0 }));
    }

    // Colours: swatches, your own when custom, Custom… (hex field).
    let current = s.hello_color();
    let mut swatches = row().gap(7.0).items_center();
    for (i, wire) in PROFILE_COLORS.iter().enumerate() {
        swatches = swatches.child(swatch(format!("party-color-{i}"), wire, *wire == current, t));
    }
    if !PROFILE_COLORS.contains(&current.as_str()) {
        swatches = swatches.child(swatch("color-own".to_owned(), &current.clone(), true, t));
    }
    let colors = row().w_full().items_center()
        .child(swatches)
        .child(el().grow(1.0).h_full().a11y_hidden())
        .child(action_button("color-custom", "Custom…", false, t, dark, |s: &mut State, _tx: &mut Tx| {
            s.party_color_custom_open = !s.party_color_custom_open;
        }));
    body = body.child(colors);
    if s.party_color_custom_open {
        body = body.child(
            row().w_full().gap(10.0).items_center()
                .child(el().size(28.0, 28.0).radius(8.0).fill(color).border(1.0, Color::WHITE.alpha(0.18)).a11y_hidden())
                .child(
                    el().w(104.0).child(text_field(
                        "color-hex",
                        "rrggbb",
                        &s.party_hex,
                        false,
                        t,
                        |s: &mut State| {
                            s.on_party_hex_edited();
                            &mut s.party_hex
                        },
                        |_s: &mut State, _tx: &mut Tx| {},
                    )),
                )
                .child(text("Type a colour code, like #673ab7").font(TextStyle::new(11.5, 400.0)).color(t.text_secondary).grow(1.0).wrap()),
        );
    }

    body = body.child(muted_text(
        if online {
            "Name, picture and colour update for everyone in the server right away."
        } else {
            "Others see your name, picture and colour when they join you or you join them."
        },
        t,
    ));
    panel("party-you", "You", t, body)
}

fn people_look(s: &State, t: &tok::Theme) -> El {
    let body = col().w_full()
        .child(cycle_select(
            "avatar-shape",
            "Avatar shape",
            "How everyone's picture is cut, in the strip, the player and the cards",
            &["Rounded square", "Circle"],
            if s.settings.avatar_circle { 1 } else { 0 },
            t,
            |s: &mut State, i: usize, _tx: &mut Tx| s.settings.set_avatar_circle(i == 1),
        ))
        .child(cycle_select(
            "badge-style",
            "Badges",
            "BRB, AFK and out on pictures: a cup, Zz and a crossed eye, or the words",
            &["Icons", "Words (BRB, AFK, Out)"],
            if s.settings.badge_style == BadgeStyle::Words { 1 } else { 0 },
            t,
            |s: &mut State, i: usize, _tx: &mut Tx| {
                s.settings.set_badge_style(if i == 1 { BadgeStyle::Words } else { BadgeStyle::Icons })
            },
        ))
        .child(cycle_select(
            "avatar-row",
            "Avatars in the top bar",
            "Also in fullscreen; they spread apart when you point at them",
            &["Overlap", "Side by side"],
            if s.settings.overlap_avatars() { 0 } else { 1 },
            t,
            |s: &mut State, i: usize, _tx: &mut Tx| s.settings.set_avatar_overlap(i == 0),
        ));
    panel("party-look", "How people look", t, body)
}

fn your_server(s: &State, t: &tok::Theme) -> El {
    let port_error = !host_port_valid(&s.host_port_text.text);
    let port_below = port_error.then(|| {
        text("A number from 1 to 65535").font(TextStyle::new(12.0, 400.0)).color(Color { r: 0.9, g: 0.45, b: 0.4, a: 1.0 })
    });
    let port_control = el().w(120.0).child(text_field(
        "host-port",
        "8080",
        &s.host_port_text,
        false,
        t,
        |s: &mut State| {
            s.on_host_port_edited();
            &mut s.host_port_text
        },
        |_s: &mut State, _tx: &mut Tx| {},
    ));
    let password_control = row().gap(6.0).items_center()
        .child(
            el().w(220.0).child(text_field(
                "host-secret",
                "none",
                &s.host_secret_text,
                !s.host_secret_shown,
                t,
                |s: &mut State| {
                    s.on_host_secret_edited();
                    &mut s.host_secret_text
                },
                |_s: &mut State, _tx: &mut Tx| {},
            )),
        )
        .child(action_button("host-secret-show", if s.host_secret_shown { "Hide" } else { "Show" }, false, t, false, |s: &mut State, _tx: &mut Tx| {
            s.host_secret_shown = !s.host_secret_shown;
        }));
    let body = col().w_full()
        .child(setting_row(
            "Port",
            Some("Where friends reach your server once you Invite (the next time you start sharing)"),
            port_control,
            port_below,
            t,
        ))
        .child(setting_row(
            "Password",
            Some("Asked of every friend joining your server; blank lets in anyone who reaches the port (the next time you start sharing)"),
            password_control,
            None,
            t,
        ));
    panel("party-your-server", "Your server", t, body)
}

fn recent_servers(s: &State, t: &tok::Theme, dark: bool) -> El {
    let mut body = col().w_full().gap(2.0)
        .child(muted_text("Join offers these in one click; forget the ones you no longer use", t));
    if s.settings.recents.is_empty() {
        body = body.child(text("None yet.").font(type_::BODY).color(t.text_secondary));
    }
    for (i, recent) in s.settings.recents.iter().enumerate() {
        let (host, port) = parse_address(&recent.address).unwrap_or_else(|| (recent.address.clone(), 0));
        let title = format!("{host}:{port}");
        let mut row_el = row()
            .key(format!("recent-{i}"))
            .w_full()
            .px(4.0)
            .py(8.0)
            .gap(12.0)
            .items_center()
            .child(icon_text(glyphs::SERVER, 20.0, t.text_secondary))
            .child(
                col().grow(1.0).gap(1.0)
                    .child(text(title).font(type_::BODY).color(t.text))
                    .child(text(if recent.password.is_empty() { String::new() } else { "password saved".to_owned() }).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
            );
        let _ = dark;
        row_el = row_el.child(
            el().key(format!("recent-forget-{i}"))
                .role("button")
                .label("Forget".to_owned())
                .focusable(true)
                .px(6.0)
                .py(4.0)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut State| s.forget_recent(i))
                .child(icon_text(glyphs::CLOSE, 18.0, t.text_secondary)),
        );
        body = body.child(row_el);
    }
    panel("party-recents", "Recent servers", t, body)
}

pub(crate) fn party_page(s: &State, t: &tok::Theme, dark: bool) -> El {
    col().key("settings-party-page").w_full().gap(16.0)
        .child(you_panel(s, t, dark))
        .child(people_look(s, t))
        .child(your_server(s, t))
        .child(recent_servers(s, t, dark))
}

pub(crate) fn notifications_page(_s: &State, _t: &tok::Theme, _dark: bool) -> El {
    col().key("settings-notifications-page").w_full()
}

pub(crate) fn library_page(_s: &State, _t: &tok::Theme, _dark: bool) -> El {
    col().key("settings-library-page").w_full()
}

pub(crate) fn help_page(_s: &State, _t: &tok::Theme, _dark: bool) -> El {
    col().key("settings-help-page").w_full()
}
