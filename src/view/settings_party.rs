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
use crate::view::interaction as ix;
use crate::view::party::{avatar_el, color_from_wire, standing_words};
use crate::view::settings::{action_button, cycle_select, muted_text, panel, setting_row, text_field};
use crate::view::primary;

fn pick_avatar(s: &mut State, tx: &mut Tx) {
    s.diag("file dialog request: Pick a picture (file)");
    let options = rune::FileDialogOptions {
        title: "Pick a picture".to_owned(),
        ..Default::default()
    }
    .filter("Pictures", &["png", "jpg", "jpeg", "webp", "gif"]);
    tx.open_file(options, |s: &mut State, result, tx| match result {
        Ok(Some(path)) => {
            s.diag("file dialog result: Pick a picture picked");
            s.on_avatar_file_picked(&path, tx.scale());
        }
        Ok(None) => s.diag("file dialog result: Pick a picture cancelled"),
        Err(e) => {
            s.diag(&format!("file dialog result: Pick a picture error: {e}"));
            let now = tx.clock();
            s.show_toast_at(now, format!("Couldn't open the file picker: {e}"));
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
        .hover(ix::HOVER)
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
    let picture_radius = if s.settings.avatar_circle { 32.0 } else { 64.0 * 0.22 };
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
        false,
        false,
        false,
    )
    .label(picture_label.to_owned())
    .on_press(pick_avatar);
    let avatar = el().size(64.0, 64.0).hover_group()
        .hover_motion(
            crate::view::ease_tween(0.32),
            crate::view::ease_tween(0.32),
        )
        .child(avatar)
        .child(
            el().absolute(0.0, 0.0).size(64.0, 64.0).radius(picture_radius)
                .fill(Color::BLACK.alpha(0.54))
                .group_opacity(0.0, 1.0)
                .center()
                .a11y_hidden()
                .child(
                    col().items_center().gap(1.0)
                        .child(icon_text(glyphs::IMAGE, 18.0, Color::WHITE))
                        .child(text(if has_picture { "Change" } else { "Add" }.to_owned()).font(TextStyle::new(11.0, 400.0)).color(Color::WHITE)),
                ),
        );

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
                .hover(ix::HOVER)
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

// -- Notifications & sounds -------------------------------------------

fn info_line(title: &str, help: &str, t: &tok::Theme) -> El {
    col().w_full().py(6.0)
        .child(text(title.to_owned()).font(type_::BODY).color(t.text))
        .child(text(help.to_owned()).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary).wrap())
}

pub(crate) fn notifications_page(s: &State, t: &tok::Theme, dark: bool) -> El {
    use starsync_core::settings_schema::ChatPopups;
    use crate::view::settings::{fold, select_control, setting_row, slider_row, switch_row};

    let mut over = col().w_full();
    over = over.child(cycle_select(
        "notify-style",
        "Notifications",
        "Toasts pop up bottom left. With Danmaku, chat, joins, leaves and Up next fly across the top of the big player instead (problems stay toasts)",
        &["Toasts", "Danmaku"],
        if s.settings.notify_style == starsync_core::settings_schema::NotifyStyle::Danmaku { 1 } else { 0 },
        t,
        |s: &mut State, i: usize, _tx: &mut Tx| {
            s.settings.set_notify_style(starsync_core::settings_schema::NotifyStyle::ALL[i]);
        },
    ));
    over = over.child(cycle_select(
        "chat-popups",
        "Chat pop-ups",
        "Chat messages pop up (or fly) like the rest; they are always in Chat & activity (Tab)",
        &["All", "Only when paused", "Off"],
        ChatPopups::ALL.iter().position(|m| *m == s.settings.chat_popups).unwrap_or(0),
        t,
        |s: &mut State, i: usize, _tx: &mut Tx| s.settings.set_chat_popups(ChatPopups::ALL[i]),
    ));
    over = over.child(switch_row(
        "notify-people",
        "Joins and leaves too",
        "While you are out or the window is in the background, also who joins, leaves or loses connection (otherwise only chat, nudges, \"starting now\" and Up next)",
        s.settings.notify_people,
        t,
        dark,
        |s: &mut State, _tx: &mut Tx| {
            let on = !s.settings.notify_people;
            s.settings.set_notify_people(on);
        },
    ));
    let mut more = col().w_full();
    more = more.child(text("Danmaku look").font(TextStyle::new(14.0, 600.0)).color(t.text));
    more = more.child(crate::danmaku::controls(s, t, dark));
    more = more.child(el().h(8.0).a11y_hidden());
    more = more.child(text("What pops up when").font(TextStyle::new(14.0, 600.0)).color(t.text));
    for (title, help) in [
        ("Joins, leaves, lost connections and video changes", "Bottom left for 5 s with the person's picture, above the player's controls (or flying across the picture with Danmaku)"),
        ("Added to Up next", "With the title, its picture and who added it"),
        ("Chat messages", "As Chat pop-ups says; always in Chat & activity (Tab)"),
        ("Set out, waited for or nudged by someone", "Only on your end, with their picture"),
        ("BRBs, seeks and pauses", "Only in Chat & activity (Tab), never as a pop-up"),
        ("Watching alone", "No pop-ups or sounds about the party: there is nobody else"),
        ("App notices", "Shader changes, copies, errors, being set AFK"),
        ("Out or in the background", "Only chat, nudges, \"starting now\" and Up next (and joins and leaves when switched on); with the window in the background or minimised they go out as system notifications, and a click brings the window up (a chat one opens the chat)"),
    ] {
        more = more.child(info_line(title, help, t));
    }
    over = over.child(fold(s, "notifications-more", "More", t, more));

    // Sounds: master volume + set, then each sound under its fold.
    let mut sounds = col().w_full();
    sounds = sounds.child(slider_row(
        "sound-volume",
        "App sounds",
        "The app's own cues: ready, joins, chat. Not the video (Settings → Player → Volume)",
        format!("{:.0} %", (s.settings.sound_volume * 100.0).round()),
        None,
        s.settings.sound_volume,
        0.0,
        1.0,
        0.05,
        t,
        dark,
        |s: &mut State, v: f64, _tx: &mut Tx| s.settings.set_sound_volume(v),
    ));
    let overall = s.settings.sound_preset.clone();
    let preset_at = crate::state::sfx::SOUND_PRESETS.iter().position(|(w, _, _)| *w == overall.as_str()).unwrap_or(0);
    sounds = sounds.child(setting_row(
        "Sound set",
        crate::state::sfx::preset_help(&overall),
        select_control("sound-preset", crate::state::sfx::SOUND_PRESETS[preset_at].1, t, move |s: &mut State, _tx: &mut Tx| {
            let cur = crate::state::sfx::SOUND_PRESETS.iter().position(|(w, _, _)| *w == s.settings.sound_preset.as_str()).unwrap_or(0);
            let next = crate::state::sfx::SOUND_PRESETS[(cur + 1) % crate::state::sfx::SOUND_PRESETS.len()].0;
            s.settings.set_sound_preset(next);
            s.preview_sfx("ready");
        }),
        None,
        t,
    ));
    let mut each = col().w_full();
    for (kind, name, help) in crate::state::sfx::SFX_KINDS {
        let per = s.settings.sound_preset_for_kind(kind);
        let per_label = match per {
            Some(wire) => crate::state::sfx::preset_label(wire),
            None => "Same as set".to_owned(),
        };
        let kind_owned = kind.to_owned();
        let mut row_el = row()
            .key(format!("sound-row-{kind}"))
            .w_full()
            .py(2.0)
            .gap(8.0)
            .items_center()
            .child(
                el().key(format!("sound-play-{kind}"))
                    .role("button")
                    .label("Play".to_owned())
                    .focusable(true)
                    .px(6.0)
                    .py(4.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_press(move |s: &mut State, _tx: &mut Tx| s.preview_sfx(kind))
                    .child(icon_text(glyphs::PLAY, 20.0, t.text)),
            )
            .child(
                col().grow(1.0).gap(1.0)
                    .child(text(name.to_owned()).font(type_::BODY).color(t.text))
                    .child(text(help.to_owned()).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary).wrap()),
            )
            .child(select_control(&format!("sound-preset-{kind}"), &per_label, t, move |s: &mut State, _tx: &mut Tx| {
                // Cycle: Same as set -> each preset -> Same as set…
                let options: Vec<Option<&'static str>> = std::iter::once(None)
                    .chain(crate::state::sfx::SOUND_PRESETS.iter().map(|(w, _, _)| Some(*w)))
                    .collect();
                let cur = options.iter().position(|o| *o == s.settings.sound_preset_for_kind(&kind_owned)).unwrap_or(0);
                let next = options[(cur + 1) % options.len()];
                s.settings.set_sound_preset_for(&kind_owned, next);
                if s.settings.sound_volume > 0.0 {
                    s.preview_sfx(&kind_owned.clone());
                }
            }));
        if kind == "nudge" {
            // A nudge always plays: no switch, its place kept (Dart).
            row_el = row_el.child(el().w(44.0).a11y_hidden());
        } else {
            let on = s.settings.sound_on(kind);
            let kind_owned2 = kind.to_owned();
            row_el = row_el.child(crate::view::settings::switch_control(
                &format!("sound-on-{kind}"),
                on,
                name,
                t,
                dark,
                move |s: &mut State, _tx: &mut Tx| {
                    if s.settings.sound_volume > 0.0 {
                        let now_on = !s.settings.sound_on(&kind_owned2);
                        s.settings.set_sound_on(&kind_owned2, now_on);
                    }
                },
            ));
        }
        each = each.child(row_el);
    }
    sounds = sounds.child(fold(s, "sounds-each", "Each sound", t, each));

    col().key("settings-notifications-page").w_full().gap(16.0)
        .child(panel("over-the-video", "Over the video", t, over))
        .child(panel("sounds-panel", "Sounds", t, sounds))
}

// -- Library & accounts -------------------------------------------------

fn jf_account_rows(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let (rows, default_id) = match &s.jellyfin_accounts {
        Some(store) => {
            let store = store.lock().unwrap_or_else(|e| e.into_inner());
            let rows: Vec<_> = store.accounts().iter().map(|a| {
                (
                    a.server_id.clone(),
                    a.display_name(),
                    a.base_url().to_owned(),
                    a.user_name.clone(),
                    a.server_version.clone(),
                    a.expired,
                )
            }).collect();
            (rows, store.default_account().map(|a| a.server_id.clone()))
        }
        None => (Vec::new(), None),
    };
    let many = rows.len() > 1;
    let mut list = col().key("jf-account-list").w_full().gap(4.0);
    for (server_id, display, url, user, version, expired) in &rows {
        let is_default = default_id.as_deref() == Some(server_id.as_str());
        let status_text = if *expired { "Sign-in expired" } else { "Connected" };
        let mut meta = format!("{status_text}");
        if !version.is_empty() {
            meta.push_str(&format!(" · Jellyfin {version}"));
        }
        meta.push_str(&format!(" · {url}"));
        let mut tile = col().key(format!("jf-account-{server_id}")).w_full().py(6.0).gap(6.0);
        let mut main_row = row().w_full().gap(12.0).items_center()
            .child(
                el().size(36.0, 36.0).radius(18.0).fill(prim).center()
                    .child(text(user.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".to_owned())).font(TextStyle::new(15.0, 600.0)).color(Color::WHITE)),
            )
            .child(
                col().grow(1.0).gap(1.0)
                    .child(text(format!("{user} on {display}")).font(TextStyle::new(14.0, 600.0)).color(t.text))
                    .child(text(meta).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
            );
        if many {
            let sid = server_id.clone();
            main_row = main_row.child(action_button(
                &format!("jf-default-{server_id}"),
                if is_default { "Default" } else { "Make default" },
                false,
                t,
                dark,
                move |s: &mut State, _tx: &mut Tx| {
                    if let Some(store) = &s.jellyfin_accounts {
                        store.lock().unwrap_or_else(|e| e.into_inner()).set_default(&sid);
                    }
                },
            ));
        }
        if *expired {
            let sid = server_id.clone();
            main_row = main_row.child(action_button(&format!("jf-reconnect-{server_id}"), "Reconnect", true, t, dark, move |s: &mut State, _tx: &mut Tx| {
                s.open_jf_reconnect(&sid);
            }));
        }
        if s.signout_confirm.as_deref() == Some(server_id.as_str()) {
            let sid = server_id.clone();
            let sid2 = server_id.clone();
            tile = tile.child(
                col().w_full().gap(8.0).px(12.0).py(10.0).radius(8.0).fill(t.control_track)
                    .child(text(format!("Sign out of {display}?")).font(TextStyle::new(14.0, 600.0)).color(t.text))
                    .child(text("This app's sign-in is revoked on the server and the server is unlinked. You can add it again any time.").font(TextStyle::new(12.0, 400.0)).color(t.text_secondary).wrap())
                    .child(
                        row().gap(8.0)
                            .child(action_button("jf-sign-out-cancel", "Cancel", false, t, dark, |s: &mut State, _tx: &mut Tx| s.cancel_jf_signout()))
                            .child(action_button("jf-sign-out-confirm", "Sign out", true, t, dark, move |s: &mut State, tx: &mut Tx| {
                                let id = sid.clone();
                                s.confirm_jf_signout(&id, tx.clock());
                            })),
                    ),
            );
            let _ = sid2;
        } else {
            let sid = server_id.clone();
            main_row = main_row.child(
                el().key(format!("jf-sign-out-{server_id}"))
                    .role("button")
                    .label("Sign out".to_owned())
                    .focusable(true)
                    .px(10.0)
                    .py(6.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_press(move |s: &mut State, _tx: &mut Tx| s.request_jf_signout(&sid))
                    .child(text("Sign out").font(type_::LABEL).color(t.text)),
            );
        }
        tile = tile.child(main_row);
        list = list.child(tile);
    }
    list
}

pub(crate) fn jf_flow_view(s: &State, t: &tok::Theme, dark: bool) -> El {
    use crate::state::JfSignInStep;
    let Some(flow) = &s.jf_flow else { return el().a11y_hidden() };
    let prim = primary(dark);
    let mut out = col().key("jf-sign-in").w_full().gap(12.0);
    let heading = match &flow.reconnect {
        Some(sid) => {
            let display = s
                .jellyfin_accounts
                .as_ref()
                .and_then(|store| store.lock().unwrap_or_else(|e| e.into_inner()).account(sid).map(|a| a.display_name()))
                .unwrap_or_default();
            format!("Reconnect {display}")
        }
        None => "Add a Jellyfin server".to_owned(),
    };
    out = out.child(text(heading).font(TextStyle::new(16.0, 600.0)).color(t.text));

    if let Some(server) = &flow.server {
        if !matches!(flow.step, JfSignInStep::Address | JfSignInStep::Probing) {
            let mut line = row().w_full().gap(10.0).items_center()
                .child(icon_text(glyphs::SERVER, 20.0, prim))
                .child(
                    col().grow(1.0).gap(1.0)
                        .child(text(if server.name.is_empty() { "Jellyfin server".to_owned() } else { server.name.clone() }).key("jf-server-name").font(TextStyle::new(14.0, 600.0)).color(t.text))
                        .child(text(format!("Jellyfin {} · {}", server.version, flow.base_url)).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
                );
            if flow.reconnect.is_none() {
                line = line.child(action_button("jf-change-address", "Change", false, t, dark, |s: &mut State, _tx: &mut Tx| s.change_jf_address()));
            }
            out = out.child(line);
        }
    }

    let cancel = |key: &str, label: &str, t: &tok::Theme| {
        el().key(key.to_owned())
            .role("button")
            .label(label.to_owned())
            .focusable(true)
            .px(10.0)
            .py(6.0)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_press(|s: &mut State, _tx: &mut Tx| s.close_jf_add())
            .child(text(label.to_owned()).font(type_::LABEL).color(t.text))
    };

    match flow.step {
        JfSignInStep::Address | JfSignInStep::Probing => {
            let probing = flow.step == JfSignInStep::Probing;
            out = out.child(
                row().w_full().gap(12.0).items_center()
                    .child(
                        el().grow(1.0).min_w(0.0).child(text_field(
                            "jf-address",
                            "jellyfin.example.com",
                            &flow.address,
                            false,
                            t,
                            |s: &mut State| &mut s.jf_flow.as_mut().expect("flow").address,
                            |s: &mut State, _tx: &mut Tx| s.jf_probe(),
                        )),
                    )
                    .child(action_button("jf-connect", if probing { "Connecting…" } else { "Connect" }, true, t, dark, |s: &mut State, _tx: &mut Tx| s.jf_probe()))
                    .child(cancel("jf-cancel", "Cancel", t)),
            );
        }
        JfSignInStep::Method => {
            let mut row_el = row().gap(8.0).items_center();
            if flow.qc_available {
                row_el = row_el.child(action_button("jf-quick-connect", "Quick Connect", true, t, dark, |s: &mut State, _tx: &mut Tx| s.start_qc()));
                row_el = row_el.child(action_button("jf-use-password", "Username & password", false, t, dark, |s: &mut State, _tx: &mut Tx| s.use_jf_password()));
            } else {
                row_el = row_el.child(action_button("jf-use-password", "Username & password", true, t, dark, |s: &mut State, _tx: &mut Tx| s.use_jf_password()));
            }
            row_el = row_el.child(cancel("jf-cancel", "Cancel", t));
            out = out.child(row_el);
        }
        JfSignInStep::QcWaiting => {
            out = out.child(
                row().gap(10.0).items_center()
                    .child(text("Getting the code…").font(type_::BODY).color(t.text_secondary))
                    .child(cancel("jf-qc-cancel", "Cancel", t)),
            );
        }
        JfSignInStep::QcPolling => {
            let code = flow.qc_code.clone().unwrap_or_default();
            let mut col_el = col().w_full().gap(12.0);
            col_el = col_el.child(
                row().gap(8.0).items_center()
                    .child(
                        el().px(20.0).py(10.0).radius(10.0).fill(t.control_track)
                            .child(text(code.clone()).key("jf-qc-code").font(TextStyle::new(28.0, 600.0)).color(t.text)),
                    )
                    .child(
                        el().key("jf-qc-copy")
                            .role("button")
                            .label("Copy code".to_owned())
                            .focusable(true)
                            .px(8.0)
                            .py(6.0)
                            .cursor(rune::Cursor::Pointer)
                            .hover(ix::HOVER)
                            .on_press(move |s: &mut State, tx: &mut Tx| {
                                let code = code.clone();
                                s.pasteboard.copy_text(tx, code, Box::new(|s: &mut State, res, tx| {
                                    let text = if res.is_ok() { "Code copied" } else { "Couldn't copy the code" };
                                    s.show_toast_at(tx.clock(), text);
                                }));
                            })
                            .child(icon_text(glyphs::COPY, 18.0, t.text_secondary)),
                    ),
            );
            col_el = col_el.child(text("Approve it in Jellyfin: Profile → Quick Connect, then enter this code.").font(type_::BODY).color(t.text));
            col_el = col_el.child(
                row().gap(10.0).items_center()
                    .child(text("Waiting for approval…").font(type_::BODY).color(t.text_secondary))
                    .child(
                        el().key("jf-qc-cancel")
                            .role("button")
                            .label("Cancel".to_owned())
                            .focusable(true)
                            .px(10.0)
                            .py(6.0)
                            .cursor(rune::Cursor::Pointer)
                            .hover(ix::HOVER)
                            .on_press(|s: &mut State, _tx: &mut Tx| s.cancel_qc())
                            .child(text("Cancel").font(type_::LABEL).color(t.text)),
                    ),
            );
            out = out.child(col_el);
        }
        JfSignInStep::Password | JfSignInStep::SigningIn => {
            let busy = flow.step == JfSignInStep::SigningIn;
            let mut col_el = col().w_full().gap(10.0)
                .child(text_field(
                    "jf-username",
                    "Username",
                    &s.settings_jf_username,
                    false,
                    t,
                    |s: &mut State| &mut s.settings_jf_username,
                    |s: &mut State, _tx: &mut Tx| s.submit_jf_password(),
                ))
                .child(text_field(
                    "jf-password",
                    "Password",
                    &s.settings_jf_password,
                    true,
                    t,
                    |s: &mut State| &mut s.settings_jf_password,
                    |s: &mut State, _tx: &mut Tx| s.submit_jf_password(),
                ));
            let mut row_el = row().gap(8.0).items_center()
                .child(action_button("jf-sign-in-submit", if busy { "Signing in…" } else { "Sign in" }, true, t, dark, |s: &mut State, _tx: &mut Tx| {
                    if !s.jf_flow.as_ref().is_some_and(|f| f.step == crate::state::JfSignInStep::SigningIn) {
                        s.submit_jf_password();
                    }
                }));
            if flow.qc_available {
                row_el = row_el.child(
                    el().key("jf-password-back")
                        .role("button")
                        .label("Back".to_owned())
                        .focusable(true)
                        .px(10.0)
                        .py(6.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(|s: &mut State, _tx: &mut Tx| s.cancel_qc())
                        .child(text("Back").font(type_::LABEL).color(t.text)),
                );
            }
            row_el = row_el.child(cancel("jf-cancel", "Cancel", t));
            col_el = col_el.child(row_el);
            out = out.child(col_el);
        }
    }

    if let Some(error) = &flow.error {
        out = out.child(
            text(error.clone()).key("jf-sign-in-error").font(TextStyle::new(13.0, 400.0)).color(Color { r: 0.9, g: 0.45, b: 0.4, a: 1.0 }).wrap(),
        );
    }
    out
}

use starsync_core::cookies::COOKIE_BROWSERS;

fn web_links_panel(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let title = match &s.ytdlp_version {
        Some(version) => format!("Version {version}"),
        None => "Not downloaded yet".to_owned(),
    };
    let mut body = col().w_full().gap(8.0);
    body = body.child(
        row().w_full().gap(10.0).items_center()
            .child(icon_text(glyphs::GLOBE, 20.0, prim))
            .child(text(title).font(type_::BODY).color(t.text).grow(1.0))
            .child(action_button("ytdlp-update", "Update now", false, t, dark, |s: &mut State, _tx: &mut Tx| {
                // Force the managed download/update on its worker;
                // the outcome toasts when it lands
                // (`poll_ytdlp_download`).
                s.ytdlp_update_toast_pending = true;
                s.start_ytdlp_update(true);
            })),
    );
    body = body.child(muted_text(
        "Plays links to web pages (YouTube, X, …) in all three link modes. Downloaded and kept up to date by the app; checked once a day.",
        t,
    ));
    // Cookies box (Dart YtDlpCookieSettings).
    let has_source = s.cookies_has_source;
    let mut cookies = col().w_full().gap(8.0);
    cookies = cookies.child(
        row().w_full().gap(10.0).items_center()
            .child(icon_text(glyphs::FILE_VIDEO, 20.0, prim))
            .child(
                col().grow(1.0)
                    .child(text("Cookies").font(type_::BODY).color(t.text))
                    .child(text(s.cookies_summary.clone()).key("ytdlp-cookies-summary").font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
            ),
    );
    if let Some(error) = &s.cookies_error {
        cookies = cookies.child(
            text(error.clone())
                .key("ytdlp-cookies-error")
                .font(TextStyle::new(12.0, 400.0))
                .color(Color { r: 0.9, g: 0.45, b: 0.4, a: 1.0 })
                .wrap(),
        );
    }
    let mut buttons = row().gap(8.0).items_center()
        .child(action_button("ytdlp-cookies-browser", "From a browser…", false, t, dark, |s: &mut State, _tx: &mut Tx| {
            s.cookies_browser_open = !s.cookies_browser_open;
            if s.cookies_browser_open {
                s.cookies_profile_text = rune::TextEdit::new(s.settings.ytdlp_cookies_profile.clone());
                s.cookies_browser_pick = if s.settings.ytdlp_cookies_browser.is_empty() {
                    COOKIE_BROWSERS[0].to_owned()
                } else {
                    s.settings.ytdlp_cookies_browser.clone()
                };
            }
        }))
        .child(
            el().key("ytdlp-cookies-file")
                .role("button")
                .label("From a file…".to_owned())
                .focusable(true)
                .px(12.0)
                .py(7.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.diag("file dialog request: Pick a cookies.txt or a JSON cookie export (file)");
                    let options = rune::FileDialogOptions {
                        title: "Pick a cookies.txt or a JSON cookie export".to_owned(),
                        ..Default::default()
                    }
                    .filter("Cookies", &["txt", "json"]);
                    tx.open_file(options, |s: &mut State, result, tx| match result {
                        Ok(Some(path)) => {
                            s.diag("file dialog result: cookies file picked");
                            s.on_cookies_file_picked(&path);
                        }
                        Ok(None) => s.diag("file dialog result: cookies file cancelled"),
                        Err(e) => {
                            s.diag(&format!("file dialog result: cookies file error: {e}"));
                            let now = tx.clock();
                            s.show_toast_at(now, format!("Couldn't open the file picker: {e}"));
                        }
                    });
                })
                .child(text("From a file…").font(type_::LABEL).color(t.text)),
        );
    if has_source {
        buttons = buttons.child(action_button("ytdlp-cookies-remove", "Remove cookies", false, t, dark, |s: &mut State, _tx: &mut Tx| {
            s.remove_cookies();
        }));
    }
    cookies = cookies.child(buttons);
    if s.cookies_browser_open {
        let current = COOKIE_BROWSERS.iter().position(|b| *b == s.cookies_browser_pick).unwrap_or(0);
        cookies = cookies.child(
            col().w_full().gap(8.0)
                .child(
                    row().w_full().items_center()
                        .child(text("Browser").font(type_::BODY).color(t.text).grow(1.0))
                        .child(crate::view::settings::select_control("cookies-browser-pick", COOKIE_BROWSERS[current], t, move |s: &mut State, _tx: &mut Tx| {
                            let cur = COOKIE_BROWSERS.iter().position(|b| *b == s.cookies_browser_pick.as_str()).unwrap_or(0);
                            s.cookies_browser_pick = COOKIE_BROWSERS[(cur + 1) % COOKIE_BROWSERS.len()].to_owned();
                            s.cookies_profile_text = rune::TextEdit::new(if s.cookies_browser_pick == s.settings.ytdlp_cookies_browser {
                                s.settings.ytdlp_cookies_profile.clone()
                            } else { String::new() });
                        })),
                )
                .child(text_field(
                    "cookies-browser-profile",
                    if s.cookies_browser_pick == "zen" { "Zen profile name or folder (optional)" }
                    else { "Profile (optional) — the default profile" },
                    &s.cookies_profile_text,
                    false,
                    t,
                    |s: &mut State| &mut s.cookies_profile_text,
                    |_s: &mut State, _tx: &mut Tx| {},
                ))
                .child(muted_text("yt-dlp reads them each time it opens a link (the browser may need to be closed on Windows).", t))
                .child(
                    row().gap(8.0)
                        .child(action_button("cookies-browser-use", "Use", true, t, dark, |s: &mut State, _tx: &mut Tx| {
                            let browser = s.cookies_browser_pick.clone();
                            let profile = s.cookies_profile_text.text.clone();
                            s.save_cookies_browser(&browser, &profile);
                        }))
                        .child(action_button("cookies-browser-cancel", "Cancel", false, t, dark, |s: &mut State, _tx: &mut Tx| {
                            s.cookies_browser_open = false;
                        })),
                ),
        );
    }
    cookies = cookies.child(muted_text(
        "For sites that refuse guests (Bilibili, YouTube asking to sign in). Drop a cookies.txt or a cookie-extension JSON export here, or pick one; all of it is kept, on this computer only. Cookies log yt-dlp in as you on those sites. Keep the file private; for YouTube consider a throwaway account (Google may flag accounts used with yt-dlp).",
        t,
    ));
    body = body.child(
        el().key("ytdlp-cookies").w_full().padding(8.0).radius(12.0).border(1.0, t.separator).child(cookies),
    );
    panel("web-links", "Web links", t, body)
}

pub(crate) fn library_page(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let mut jf = col().key("jf-accounts").w_full().px(18.0).pt(14.0).pb(12.0).gap(16.0).radius(16.0).fill(t.card);
    let mut header = row().w_full().gap(16.0).items_start()
        .child(icon_text(glyphs::LIBRARY, 32.0, prim))
        .child(
            col().grow(1.0).gap(4.0)
                .child(text("Jellyfin").font(TextStyle::new(16.0, 600.0)).color(t.text))
                .child(text("Browse your libraries in the Library tab and put up movies and episodes. Sign in with Quick Connect or your password; several servers are fine.").font(type_::BODY).color(t.text_secondary).wrap()),
        );
    if !s.jf_adding {
        header = header.child(action_button("jf-add-server", "Add server", true, t, dark, |s: &mut State, _tx: &mut Tx| s.open_jf_add()));
    }
    jf = jf.child(header);
    jf = jf.child(jf_account_rows(s, t, dark));
    jf = jf.child(crate::view::settings::switch_row(
        "jf-guest-subtitles",
        "Include external subtitles for guests",
        "For your next Jellyfin relay, FFmpeg saves a temporary copy of the whole video before guests can watch. Leave off for immediate streaming.",
        s.settings.guest_subtitles,
        t,
        dark,
        |s: &mut State, _tx: &mut Tx| {
            s.settings.set_guest_subtitles(!s.settings.guest_subtitles);
        },
    ));
    if s.jf_adding {
        jf = jf.child(el().w_full().h(1.0).fill(t.separator).a11y_hidden());
        jf = jf.child(jf_flow_view(s, t, dark));
    }

    col().key("settings-library-page").w_full().gap(16.0)
        .child(jf)
        .child(web_links_panel(s, t, dark))
}

// -- Help & about --------------------------------------------------------

const PLAYER_SHORTCUTS: [(&str, &str); 19] = [
    ("Space", "Play / pause for everyone; hold: BRB (anywhere in a server)"),
    ("Hold Space", "While someone is BRB: continue without them (a tap: BRB too, or back)"),
    ("Right button", "On the video: the menu (BRB, skip ahead, Out); Esc closes it"),
    ("← / →", "Seek back / forward 10 s"),
    ("↑ / ↓, wheel", "Volume up / down (up to 150 %)"),
    ("M", "Mute / unmute"),
    ("Shift+→", "Skip 1:30 (for everyone)"),
    ("PgDn / PgUp", "Previous / next chapter"),
    ("F", "Toggle fullscreen"),
    ("Enter", "Quick chat box (Enter sends, Esc closes)"),
    ("Tab", "Open / close chat & activity (anywhere in a server)"),
    ("Ctrl+R", "Reload the video"),
    ("S", "Screenshot of an area: drag over the frozen frame, click for all of it (T: subtitles, Esc: cancel)"),
    ("Shift+S", "Screenshot of the whole frame at once (saved to Pictures/Starsync and copied)"),
    ("> or Shift+N", "Play what is next: Up next, else the next episode"),
    ("< or Shift+P", "Put up the previous episode"),
    ("Ctrl+1…6", "Shaders: Anime4K mode A, B, C, A+A, B+B, C+A"),
    ("Ctrl+0", "Shaders off"),
    ("Esc", "Close a menu, the player settings panel, the chat or fullscreen, shrink the player, then ask to leave"),
];

const ANYWHERE_SHORTCUTS: [(&str, &str); 3] = [
    ("Ctrl+,", "Settings"),
    ("Ctrl+V", "Open a pasted link, file or invite (outside a text field)"),
    ("Ctrl+Shift+B", "Mark a problem in the session log"),
];

const LIBRARY_SHORTCUTS: [(&str, &str); 3] = [
    ("/ or Ctrl+F", "Search"),
    ("Esc", "Clear the search, then go back"),
    ("Backspace, Alt+←", "Back"),
];

fn shortcut_row(key_text: &str, action: &str, t: &tok::Theme) -> El {
    row().w_full().py(4.0).items_start()
        .child(
            el().w(152.0).px(8.0).py(3.0).radius(6.0).fill(t.control_track)
                .child(text(key_text.to_owned()).font(TextStyle::new(13.0, 400.0)).color(t.text)),
        )
        .child(el().w(10.0).a11y_hidden())
        .child(text(action.to_owned()).font(type_::BODY).color(t.text).grow(1.0).wrap())
}

fn shortcut_heading(heading: &str, t: &tok::Theme) -> El {
    text(heading.to_owned()).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary).pt(6.0).pb(4.0)
}

fn diagnostics_panel(s: &State, t: &tok::Theme, dark: bool) -> El {
    let mut body = col().w_full().gap(8.0);
    body = body.child(text(
        "Copy diagnostics and send them to whoever helps you: versions and the last hours of the log, passwords, tokens and cookies left out. In a session it can add the server's session log, everyone's lines merged. Mark a problem (Ctrl+Shift+B) when it happens so the spot is easy to find.",
    )
    .font(TextStyle::new(12.0, 400.0))
    .color(t.text_secondary)
    .wrap());
    body = body.child(text_field(
        "problem-note",
        "What happened? (optional)",
        &s.diag_note,
        false,
        t,
        |s: &mut State| &mut s.diag_note,
        |s: &mut State, tx: &mut Tx| {
            let note = s.diag_note.text.clone();
            s.mark_problem(&note, tx.clock());
            s.diag_note = rune::TextEdit::new("");
        },
    ));
    body = body.child(
        row().gap(8.0).items_center()
            .child(action_button("copy-diagnostics", "Copy diagnostics", true, t, dark, |s: &mut State, tx: &mut Tx| {
                s.copy_diagnostics(tx);
            }))
            .child(action_button("mark-problem", "Mark a problem", false, t, dark, |s: &mut State, tx: &mut Tx| {
                let note = s.diag_note.text.clone();
                s.mark_problem(&note, tx.clock());
                s.diag_note = rune::TextEdit::new("");
            }))
            .child(action_button("open-logs-folder", "Open logs folder", false, t, dark, |s: &mut State, tx: &mut Tx| {
                s.open_logs_folder(tx);
            })),
    );
    body = body.child(crate::view::settings::switch_row(
        "share-diagnostics",
        "Share diagnostics with the server",
        "In a session, this app's log goes to the server's session log, merged with everyone's, so a problem can be read afterwards. Never chat; passwords and tokens left out. Off: no log lines go, only a note that sharing is off and the problems you mark.",
        s.settings.share_diagnostics,
        t,
        dark,
        |s: &mut State, _tx: &mut Tx| {
            let on = !s.settings.share_diagnostics;
            s.settings.set_share_diagnostics(on);
        },
    ));
    panel("diagnostics-panel", "Something wrong?", t, body)
}

fn shortcuts_panel(s: &State, t: &tok::Theme) -> El {
    let mut body = col().w_full();
    body = body.child(shortcut_heading("While the player fills the window", t));
    for (key, action) in PLAYER_SHORTCUTS {
        body = body.child(shortcut_row(key, action, t));
    }
    let mut fold_body = col().w_full();
    fold_body = fold_body.child(shortcut_heading("Anywhere", t));
    for (key, action) in ANYWHERE_SHORTCUTS {
        fold_body = fold_body.child(shortcut_row(key, action, t));
    }
    fold_body = fold_body.child(shortcut_heading("Jellyfin library", t));
    for (key, action) in LIBRARY_SHORTCUTS {
        fold_body = fold_body.child(shortcut_row(key, action, t));
    }
    body = body.child(crate::view::settings::fold(s, "shortcuts-more", "Anywhere, and in the library", t, fold_body));
    panel("shortcuts-panel", "Keyboard shortcuts", t, body)
}

const THIRD_PARTY_BRIEF: [&str; 6] = [
    "Starsync itself: MIT (this Rust port; the Flutter original is MIT too).",
    "Rune (the UI framework, pinned rev in Cargo.toml): MIT / Apache-2.0 — see its LICENSE at the pin.",
    "libmpv & FFmpeg: LGPL-2.1-or-later / GPL as built. On Linux this build uses your system's libmpv; neither is included in Starsync. Their licenses come with your system's packages.",
    "Anime4K v4.0.1 shaders (assets/shaders/anime4k): MIT, copyright bloc97 — vendored file-for-file, license retained beside them.",
    "Player timeline and controls inspired by uosc by tomasklaen, LGPL-2.1 (github.com/tomasklaen/uosc). No uosc code is included in Starsync.",
    "Lucide icons: ISC (see src/assets/LUCIDE-LICENSE.txt). Networking/media crates: ureq, rustls, webpki-roots, image, sha1 (MIT/Apache-2.0 families).",
];

fn about_panel(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let mut body = col().w_full().gap(4.0);
    body = body.child(text("Starsync").font(TextStyle::new(20.0, 700.0)).color(t.text));
    body = body.child(
        text(format!("Version {}", crate::sync::APP_VERSION)).font(TextStyle::new(14.0, 400.0)).color(t.text_secondary),
    );
    body = body.child(muted_text("Check signed releases in Settings → Updates.", t));
    body = body.child(
        row().w_full().child(action_button("about-whats-new", "What's new", false, t, dark, |s: &mut State, _tx: &mut Tx| {
            s.whatsnew_open = true;
        })),
    );
    body = body.child(el().h(12.0).a11y_hidden());
    body = body.child(
        row().w_full().gap(8.0).items_center()
            .child(text("https://github.com/Foxyz1302/starsync").font(TextStyle::new(12.0, 400.0)).color(t.text).grow(1.0))
            .child(
                el().key("about-copy-link")
                    .role("button")
                    .label("Copy link".to_owned())
                    .focusable(true)
                    .px(8.0)
                    .py(6.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_press(|s: &mut State, tx: &mut Tx| {
                        s.pasteboard.copy_text(tx, "https://github.com/Foxyz1302/starsync".to_owned(), Box::new(|s: &mut State, res, tx| {
                            let text = if res.is_ok() { "Link copied" } else { "Couldn't copy the link" };
                            s.show_toast_at(tx.clock(), text);
                        }));
                    })
                    .child(icon_text(glyphs::COPY, 18.0, t.text_secondary)),
            )
            .child(action_button("about-source", "Source", false, t, dark, |_s: &mut State, _tx: &mut Tx| {
                #[cfg(target_os = "linux")]
                {
                    let _ = std::process::Command::new("xdg-open")
                        .arg("https://github.com/Foxyz1302/starsync")
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn();
                }
                #[cfg(windows)]
                {
                    let _ = std::process::Command::new("explorer")
                        .arg("https://github.com/Foxyz1302/starsync")
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn();
                }
                let _ = prim;
            })),
    );
    body = body.child(setting_row(
        "Open-source licenses",
        Some("Starsync is open source (MIT); this lists what it is built on, with their licenses"),
        action_button("open-source-licenses", "Show", false, t, dark, move |s: &mut State, _tx: &mut Tx| {
            s.about_licenses_open = !s.about_licenses_open;
        }),
        None,
        t,
    ));
    if s.about_licenses_open {
        let mut licenses = col().key("licenses-block").w_full().gap(6.0).pt(4.0);
        for entry in THIRD_PARTY_BRIEF {
            licenses = licenses.child(muted_text(entry, t));
        }
        body = body.child(licenses);
    }
    body = body.child(muted_text(
        "Player timeline and controls inspired by uosc by tomasklaen, LGPL-2.1 (github.com/tomasklaen/uosc).",
        t,
    ));
    panel("about-panel", "About", t, body)
}

pub(crate) fn help_page(s: &State, t: &tok::Theme, dark: bool) -> El {
    col().key("settings-help-page").w_full().gap(16.0)
        .child(diagnostics_panel(s, t, dark))
        .child(shortcuts_panel(s, t))
        .child(about_panel(s, t, dark))
}
