//! The Settings tab interim page (Dart `shell/settings_tab.dart`;
//! the full six pages are queue item 8): Jellyfin accounts
//! (add/list/default/remove) and the Connection section (current
//! server + recents management, reusing the join popover's data).

use rune::tok::{self, type_};
use rune::{Color, El, ScrollSpec, TextStyle, Tx, col, el, row, text, text_input};

use crate::state::State;
use crate::view::icons::{glyphs, icon_text};
use crate::view::{primary, theme};

fn section_title(t: &tok::Theme, label: &str, key: &str) -> El {
    text(label.to_owned())
        .key(key.to_owned())
        .font(TextStyle::new(15.0, 600.0))
        .color(t.text)
}

fn field(
    key: &'static str,
    placeholder: &str,
    edit: &rune::TextEdit,
    secure: bool,
    t: &tok::Theme,
    edit_lens: fn(&mut State) -> &mut rune::TextEdit,
) -> El {
    let mut input = text_input(edit, type_::BODY)
        .key(key)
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
        .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_jellyfin_signin_form());
    if secure {
        input = input.secure();
    }
    input
}

fn small_action(key: String, label: &str, t: &tok::Theme, press: fn(&mut State)) -> El {
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .px(10.0)
        .py(5.0)
        .radius(8.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .on_press(press)
        .child(text(label.to_owned()).font(type_::LABEL).color(t.text))
}

pub(crate) fn settings_view(s: &State, dark: bool) -> El {
    let t = theme(dark);
    let prim = primary(dark);
    // -- Jellyfin accounts -------------------------------------------
    let mut accounts = col().key("settings-jellyfin").w_full().gap(10.0)
        .child(section_title(&t, "Jellyfin accounts", "settings-jf-title"))
        .child(field("settings-jf-url", "Server address (https://jelly.example.com)", &s.settings_jf_url, false, &t, |s: &mut State| &mut s.settings_jf_url))
        .child(field("settings-jf-username", "Username", &s.settings_jf_username, false, &t, |s: &mut State| &mut s.settings_jf_username))
        .child(field("settings-jf-password", "Password", &s.settings_jf_password, true, &t, |s: &mut State| &mut s.settings_jf_password))
        .child(
            row().gap(10.0).items_center()
                .child(
                    el().key("settings-jf-signin")
                        .role("button")
                        .label("Sign in".to_owned())
                        .focusable(true)
                        .px(16.0)
                        .py(8.0)
                        .radius(8.0)
                        .fill(prim)
                        .cursor(rune::Cursor::Pointer)
                        .on_press(|s: &mut State| s.submit_jellyfin_signin_form())
                        .child(text("Sign in").font(type_::LABEL).color(Color::WHITE)),
                )
                .child(text("Quick Connect sign-in arrives with the full settings page.").key("settings-qc-note").font(type_::LABEL).color(t.text_secondary)),
        );

    if let Some(note) = &s.settings_jf_note {
        accounts = accounts.child(
            el().key("settings-jf-note")
                .w_full()
                .padding(10.0)
                .radius(8.0)
                .fill(t.control_track)
                .child(text(note.clone()).font(type_::LABEL).color(t.text)),
        );
    }

    let (account_rows, default_id) = match &s.jellyfin_accounts {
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

    if account_rows.is_empty() {
        accounts = accounts.child(
            text("No Jellyfin accounts linked yet.")
                .key("settings-jf-empty")
                .font(type_::BODY)
                .color(t.text_secondary),
        );
    } else {
        let mut list = col().key("settings-jf-list").w_full().gap(6.0);
        for (server_id, name, url, user, version, expired) in &account_rows {
            let is_default = default_id.as_deref() == Some(server_id.as_str());
            let mut meta = row().gap(6.0).items_center()
                .child(text(url.clone()).font(type_::LABEL).color(t.text_secondary));
            if !user.is_empty() {
                meta = meta.child(text(format!("· {user}")).font(type_::LABEL).color(t.text_secondary));
            }
            if !version.is_empty() {
                meta = meta.child(text(format!("· Jellyfin {version}")).font(type_::LABEL).color(t.text_secondary));
            }
            if is_default {
                meta = meta.child(
                    el().key(format!("settings-account-default-marker-{server_id}"))
                        .px(6.0)
                        .py(1.0)
                        .radius(6.0)
                        .fill(prim.alpha(0.25))
                        .child(text("Default").font(TextStyle::new(11.0, 600.0)).color(prim)),
                );
            }
            let mut row_el = row()
                .key(format!("settings-account-{server_id}"))
                .w_full()
                .px(12.0)
                .py(10.0)
                .gap(10.0)
                .items_center()
                .radius(10.0)
                .fill(t.control_track)
                .child(icon_text(glyphs::SERVER, 18.0, t.text_secondary))
                .child(
                    col().grow(1.0).gap(1.0)
                        .child(text(name.clone()).font(TextStyle::new(13.0, 600.0)).color(t.text))
                        .child(meta),
                );
            if *expired {
                row_el = row_el.child(
                    text("Session expired — sign in again")
                        .key(format!("settings-account-expired-{server_id}"))
                        .font(type_::LABEL)
                        .color(Color { r: 0.9, g: 0.62, b: 0.25, a: 1.0 }),
                );
            }
            if !is_default {
                let sid = server_id.clone();
                row_el = row_el.child(
                    el().key(format!("settings-account-default-{server_id}"))
                        .role("button")
                        .label("Use as default".to_owned())
                        .focusable(true)
                        .px(10.0)
                        .py(5.0)
                        .radius(8.0)
                        .fill(t.card)
                        .cursor(rune::Cursor::Pointer)
                        .on_press(move |s: &mut State| {
                            if let Some(store) = &s.jellyfin_accounts {
                                store.lock().unwrap_or_else(|e| e.into_inner()).set_default(&sid);
                            }
                        })
                        .child(text("Use as default").font(type_::LABEL).color(t.text)),
                );
            }
            let sid_remove = server_id.clone();
            row_el = row_el.child(
                el().key(format!("settings-account-remove-{server_id}"))
                    .role("button")
                    .label("Remove".to_owned())
                    .focusable(true)
                    .px(10.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(t.card)
                    .cursor(rune::Cursor::Pointer)
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        let id = sid_remove.clone();
                        s.remove_jellyfin_account_at(&id, tx.clock());
                    })
                    .child(text("Remove").font(type_::LABEL).color(t.text)),
            );
            list = list.child(row_el);
        }
        accounts = accounts.child(list);
    }

    // -- Connection ----------------------------------------------------
    let mut connection = col().key("settings-connection").w_full().gap(10.0)
        .child(section_title(&t, "Connection", "settings-conn-title"));
    match s.sync.as_ref().and_then(|side| side.conn.params().cloned()) {
        Some(params) => {
            let state_label = s.sync.as_ref().map(|side| side.conn.state().label()).unwrap_or_default();
            connection = connection.child(
                col().key("settings-conn-current").gap(2.0)
                    .child(text(format!("{}:{}", params.host, params.port)).key("settings-conn-address").font(TextStyle::new(13.0, 600.0)).color(t.text))
                    .child(text(format!("{state_label} · you join as {}", params.name)).font(type_::LABEL).color(t.text_secondary)),
            );
        }
        None => {
            connection = connection.child(
                text("Not connected to a Starsync server.")
                    .key("settings-conn-none")
                    .font(type_::BODY)
                    .color(t.text_secondary),
            );
        }
    }
    connection = connection.child(
        row().gap(8.0)
            .child(small_action("settings-open-join".to_owned(), "Join a server…", &t, |s: &mut State| s.open_join_popover())),
    );
    if !s.settings.recents.is_empty() {
        let mut list = col().key("settings-recents").w_full().gap(4.0)
            .child(text("Recent servers").font(type_::LABEL).color(t.text_secondary));
        for (index, recent) in s.settings.recents.iter().enumerate() {
            let title = if recent.name.is_empty() { recent.address.clone() } else { format!("{} · {}", recent.name, recent.address) };
            let icon = if recent.password.is_empty() { glyphs::HISTORY } else { glyphs::LOCK };
            list = list.child(
                row().key(format!("settings-recent-{index}"))
                    .role("button")
                    .label(title.clone())
                    .focusable(true)
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .gap(10.0)
                    .items_center()
                    .radius(8.0)
                    .fill(t.control_track)
                    .cursor(rune::Cursor::Pointer)
                    .on_press(move |s: &mut State| s.open_join_with_recent(index))
                    .child(icon_text(icon, 16.0, t.text_secondary))
                    .child(text(title).font(type_::BODY).color(t.text))
                    .child(el().grow(1.0).h_full().a11y_hidden())
                    .child(
                        el().key(format!("settings-recent-remove-{index}"))
                            .role("button")
                            .label("Forget".to_owned())
                            .focusable(true)
                            .px(6.0)
                            .py(4.0)
                            .cursor(rune::Cursor::Pointer)
                            .on_press(move |s: &mut State| s.forget_recent(index))
                            .child(icon_text(glyphs::CLOSE, 15.0, t.text_secondary)),
                    ),
            );
        }
        connection = connection.child(list);
    }

    // Rebuild the scroll content with both sections appended.
    let scroll = col().key("settings-scroll")
        .w_full()
        .grow(1.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(
            col().w_full().padding(20.0).gap(20.0).max_w(720.0)
                .child(text("Settings").key("settings-title").font(type_::TITLE).color(t.text))
                .child(accounts)
                .child(connection),
        );
    col()
        .key("settings-screen")
        .w_full()
        .h_full()
        .fill(t.bg)
        .child(scroll)
}
