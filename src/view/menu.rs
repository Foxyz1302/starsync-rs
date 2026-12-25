//! Anchored glass context menu + show-mark confirmation dialog
//! (Dart `showAppMenu` / `confirmShowMark`, widgets/app_menu.dart,
//! jellyfin/item_actions.dart:234-260).

use rune::tok::{self, type_};
use rune::{Color, El, TextStyle, Tx, col, el, row, text};

use crate::state::menu::{ContextMenu, MenuKind};
use crate::state::State;
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::{PopTransition, primary};

const MENU_WIDTH: f32 = 280.0;
const ROW_HEIGHT: f32 = 36.0;

/// Capture the pointer's window position into `menu_anchor` on a
/// primary press over a button (paired with `open_at_press` for menus).
pub(crate) fn note_anchor(
    s: &mut State,
    button: rune::PointerButton,
    p: rune::PointerEvent,
    tx: &mut Tx,
) {
    if button == rune::PointerButton::Primary {
        s.menu_anchor = (p.window_x, p.window_y);
    }
    tx.live_only();
}

/// Open a context menu at the press that activated its trigger.
///
/// `on_any_press` observers ignore a chorded press while another mouse
/// button is held (for example a side-button push-to-talk chord), so
/// the real press point comes from `Tx::press_point()` in the press
/// handler; `menu_anchor` is only the keyboard-activation fallback.
pub(crate) fn open_at_press(s: &mut State, tx: &rune::Tx, kind: crate::state::menu::MenuKind) {
    let at = match tx.press_point() {
        Some(p) => (p.window_x, p.window_y),
        None => s.menu_anchor,
    };
    s.menu_anchor = at;
    s.open_context_menu(at.0, at.1, kind);
}

fn glass() -> Color {
    Color::srgba(0x18181CD9)
}

fn border() -> Color {
    Color::srgba(0xFFFFFF1F)
}

fn menu_row<F>(key: String, label: String, glyph: Option<&'static str>, t: &tok::Theme, press: F) -> El
where
    F: Fn(&mut State, &mut Tx) + 'static,
{
    let mut inner = row().w_full().gap(8.0).items_center();
    if let Some(g) = glyph {
        inner = inner.child(icon_text(g, 15.0, t.text_secondary));
    }
    inner = inner.child(text(label.clone()).grow(1.0).min_w(0.0).truncate().font(TextStyle::new(13.0, 400.0)).color(t.text));
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .w_full()
        .h(ROW_HEIGHT)
        .px(10.0)
        .radius(8.0)
        .cursor(rune::Cursor::Pointer)
        .hover_fill(t.hover)
        .press_fill(t.press)
        .press_motion(ix::press_down(), ix::press_up())
        .on_press(press)
        .child(inner)
}

fn menu_card(key: &str, rows: Vec<El>, x: f32, y: f32, t: &tok::Theme, dark: bool) -> El {
    // Dropdowns are glass over the page: the same dark glass in the dark
    // theme, the theme's card surface in light so themed text stays readable.
    let (fill, border) = if dark {
        (glass(), border())
    } else {
        (t.card, t.card_border)
    };
    let mut card = col()
        .key(key)
        .absolute(x, y)
        .w(MENU_WIDTH)
        .padding(4.0)
        .radius(12.0)
        .backdrop_blur(rune::BackdropBlur::new(16.0))
        .fill(fill)
        .border(0.5, border)
        .shadow(0.0, 8.0, Color::BLACK.alpha(0.4))
        .role("menu")
        .modal(true, |s: &mut State| s.close_context_menu());
    for row_el in rows {
        card = card.child(row_el);
    }
    card.pop_in()
}

/// The anchored context menu layer, if a menu is open.
pub(crate) fn context_menu_layer(s: &State, t: &tok::Theme, dark: bool, win_w: f32, win_h: f32) -> Option<El> {
    let menu: ContextMenu = s.context_menu.clone()?;
    let _ = primary(dark);
    let rows: Vec<El> = match &menu.kind {
        MenuKind::Jellyfin { server_id, item, details } => {
            let server = server_id.clone();
            let actions = s.jellyfin_actions_for(server_id, item);
            let item = item.clone();
            let from_details = *details;
            actions
                .into_iter()
                .map(|entry| {
                    let action = entry.action;
                    let server = server.clone();
                    let item = item.clone();
                    menu_row(
                        format!("jf-action-{}", action.key()),
                        entry.label,
                        Some(entry.glyph),
                        t,
                        move |s: &mut State, tx: &mut Tx| {
                            let now = tx.clock();
                            if from_details {
                                let target = match action {
                                    crate::state::menu::JellyfinAction::PutUp
                                    | crate::state::menu::JellyfinAction::AddToQueue
                                    | crate::state::menu::JellyfinAction::PlayNext => {
                                        s.details_action_target().unwrap_or_else(|| item.clone())
                                    }
                                    _ => item.clone(),
                                };
                                s.run_details_action(&server, &target, action, now, tx);
                            } else {
                                s.run_jellyfin_action(&server, &item, action, now, tx);
                            }
                        },
                    )
                })
                .collect()
        }
        MenuKind::WrongShowFolders => {
            let Some(dialog) = s.identification.wrong_show.as_ref() else {
                return None;
            };
            let folders = dialog.folders.clone();
            let current = dialog.folder.clone();
            let mut rows = Vec::new();
            rows.push(menu_row(
                "wrong-show-folder-show".to_owned(),
                "For this show everywhere".to_owned(),
                if current.is_none() { Some(glyphs::CHECK) } else { None },
                t,
                |s: &mut State, _tx: &mut Tx| {
                    s.identification.set_wrong_show_folder(None);
                    s.close_context_menu();
                },
            ));
            for (idx, folder) in folders.into_iter().enumerate() {
                let selected = current.as_deref() == Some(folder.as_str());
                let name = folder
                    .split(['/', '\\'])
                    .filter(|p| !p.is_empty())
                    .last()
                    .unwrap_or(folder.as_str())
                    .to_owned();
                let f = folder.clone();
                rows.push(menu_row(
                    format!("wrong-show-folder-{idx}"),
                    format!("Only the folder \"{name}\""),
                    if selected { Some(glyphs::CHECK) } else { None },
                    t,
                    move |s: &mut State, _tx: &mut Tx| {
                        s.identification.set_wrong_show_folder(Some(f.clone()));
                        s.close_context_menu();
                    },
                ));
            }
            rows
        }
        MenuKind::Files { path, what, show_page_key } => {
            let alone = s.sync.as_ref().map(|side| side.coord.member_count() <= 1).unwrap_or(true);
            let mut rows = Vec::new();
            if let Some(path) = path {
                let path_owned = path.clone();
                let verb = if alone { "Play" } else { "Put it up" };
                let label = match what {
                    Some(what) => format!("{verb} · {what}"),
                    None => verb.to_owned(),
                };
                let open_show = show_page_key.clone();
                rows.push(menu_row(
                    "files-action-play".to_owned(),
                    label,
                    Some(glyphs::PLAY),
                    t,
                    move |s: &mut State, tx: &mut Tx| {
                        let now = tx.clock();
                        let key = open_show.clone();
                        s.run_files_menu_action(&path_owned, "play", key.as_deref(), now);
                    },
                ));
                if s.sync.is_some() {
                    for (action, key, label, glyph) in [
                        ("add-queue", "files-action-add-queue", "Add to queue", glyphs::LIST_PLUS),
                        ("play-next", "files-action-play-next", "Play next", glyphs::SKIP_FORWARD),
                    ] {
                        let path_owned = path.clone();
                        let open_show = show_page_key.clone();
                        rows.push(menu_row(
                            key.to_owned(),
                            label.to_owned(),
                            Some(glyph),
                            t,
                            move |s: &mut State, tx: &mut Tx| {
                                let now = tx.clock();
                                let key = open_show.clone();
                                s.run_files_menu_action(&path_owned, action, key.as_deref(), now);
                            },
                        ));
                    }
                }
            }
            if let Some(show_key) = show_page_key {
                let show_key = show_key.clone();
                rows.push(menu_row(
                    "files-action-open-show".to_owned(),
                    "Open the show page".to_owned(),
                    Some(glyphs::TV),
                    t,
                    move |s: &mut State, tx: &mut Tx| {
                        let now = tx.clock();
                        s.run_files_menu_action("", "open-show", Some(&show_key), now);
                    },
                ));
            }
            rows
        }
        MenuKind::Queue { item, link, page } => {
            let item_clone = item.clone();
            let link_owned = link.clone();
            let page_owned = page.clone();
            let mut rows = Vec::new();
            for (action, key, label) in [
                ("play", "queue-menu-play", "Play now"),
                ("remove", "queue-menu-remove", "Remove"),
                ("copy-title", "queue-menu-copy-title", "Copy title"),
            ] {
                let item = item_clone.clone();
                let link = link_owned.clone();
                let page = page_owned.clone();
                rows.push(menu_row(
                    key.to_owned(),
                    label.to_owned(),
                    None,
                    t,
                    move |s: &mut State, tx: &mut Tx| {
                        let now = tx.clock();
                        s.run_queue_menu_action(&item, link.as_deref(), page.as_deref(), action, now, tx);
                    },
                ));
            }
            if link_owned.is_some() {
                for (action, key, label) in [
                    ("copy-link", "queue-menu-copy-link", "Copy link"),
                    ("open", "queue-menu-open", "Open in browser"),
                ] {
                    let item = item_clone.clone();
                    let link = link_owned.clone();
                    let page = page_owned.clone();
                    rows.push(menu_row(
                        key.to_owned(),
                        label.to_owned(),
                        None,
                        t,
                        move |s: &mut State, tx: &mut Tx| {
                            let now = tx.clock();
                            s.run_queue_menu_action(&item, link.as_deref(), page.as_deref(), action, now, tx);
                        },
                    ));
                }
            }
            if page_owned.is_some() {
                let item = item_clone.clone();
                let link = link_owned.clone();
                let page = page_owned.clone();
                rows.push(menu_row(
                    "queue-menu-jellyfin".to_owned(),
                    "Open in Jellyfin".to_owned(),
                    None,
                    t,
                    move |s: &mut State, tx: &mut Tx| {
                        let now = tx.clock();
                        s.run_queue_menu_action(&item, link.as_deref(), page.as_deref(), "jellyfin", now, tx);
                    },
                ));
            }
            rows
        }
        MenuKind::Servers => {
            let accounts: Vec<(String, String, String, bool)> = match &s.jellyfin_accounts {
                Some(store) => {
                    let store = store.lock().unwrap_or_else(|e| e.into_inner());
                    store
                        .accounts()
                        .iter()
                        .map(|a| {
                            (
                                a.server_id.clone(),
                                a.display_name(),
                                a.user_name.clone(),
                                a.expired,
                            )
                        })
                        .collect()
                }
                None => Vec::new(),
            };
            let current = s.library_account_id();
            let offline = s.library_offline_error.is_some();
            let mut rows = Vec::new();
            for (server_id, display, user, expired) in accounts {
                let is_current = current.as_deref() == Some(server_id.as_str());
                let dot = if expired {
                    Color { r: 0.95, g: 0.4, b: 0.4, a: 1.0 }
                } else if is_current && offline {
                    Color { r: 0.95, g: 0.55, b: 0.15, a: 1.0 }
                } else {
                    Color { r: 0.3, g: 0.85, b: 0.5, a: 1.0 }
                };
                let label = format!("{display}  ·  {user}");
                let key = format!("server-{server_id}");
                let sid = server_id.clone();
                let prim = primary(dark);
                rows.push(
                    el().key(key)
                        .role("button")
                        .label(label.clone())
                        .focusable(true)
                        .a11y_selected(is_current)
                        .w_full()
                        .h(ROW_HEIGHT)
                        .px(10.0)
                        .gap(8.0)
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover_fill(t.hover)
                        .press_fill(t.press)
                        .press_motion(ix::press_down(), ix::press_up())
                        .on_press(move |s: &mut State, _tx: &mut Tx| {
                            s.close_context_menu();
                            s.switch_library_account(&sid);
                        })
                        .child(
                            row().w_full().gap(8.0).items_center()
                                .child(el().size(8.0, 8.0).radius(4.0).fill(dot).a11y_hidden())
                                .child(text(label).grow(1.0).min_w(0.0).truncate().font(TextStyle::new(13.0, 400.0)).color(t.text))
                                .child(if is_current {
                                    icon_text(glyphs::CHECK, 16.0, prim)
                                } else {
                                    el().a11y_hidden()
                                }),
                        ),
                );
            }
            rows.push(menu_row(
                "server-manage".to_owned(),
                "Manage servers…".to_owned(),
                Some(glyphs::PLUS),
                t,
                |s: &mut State, _tx: &mut Tx| {
                    s.close_context_menu();
                    s.open_manage_servers();
                },
            ));
            rows
        }
        MenuKind::Chat { text, link } => {
            let mut rows = Vec::new();
            for (action, key, label) in [("copy-message", "chat-menu-copy-message", "Copy message")] {
                let text = text.clone();
                let link = link.clone();
                rows.push(menu_row(
                    key.to_owned(),
                    label.to_owned(),
                    None,
                    t,
                    move |s: &mut State, tx: &mut Tx| {
                        s.run_chat_menu_action(&text, link.as_deref(), action, tx);
                    },
                ));
            }
            if link.is_some() {
                for (action, key, label) in [
                    ("copy-link", "chat-menu-copy-link", "Copy link"),
                    ("open", "chat-menu-open", "Open in browser"),
                ] {
                    let text = text.clone();
                    let link = link.clone();
                    rows.push(menu_row(
                        key.to_owned(),
                        label.to_owned(),
                        None,
                        t,
                        move |s: &mut State, tx: &mut Tx| {
                            s.run_chat_menu_action(&text, link.as_deref(), action, tx);
                        },
                    ));
                }
            }
            rows
        }
        MenuKind::Theme => {
            let current = s.settings.theme_mode;
            starsync_core::settings_schema::ThemeMode::ALL
                .into_iter()
                .map(|mode| {
                    menu_row(
                        format!("theme-{}", mode.wire()),
                        mode.label().to_owned(),
                        (mode == current).then_some(glyphs::CHECK),
                        t,
                        move |s: &mut State, _tx: &mut Tx| {
                            s.settings.set_theme_mode(mode);
                            s.close_context_menu();
                        },
                    )
                })
                .collect()
        }
        MenuKind::NowPlaying { title, link, page } => {
            let title_owned = title.clone();
            let link_owned = link.clone();
            let page_owned = page.clone();
            let mut rows = Vec::new();
            rows.push(menu_row(
                "now-menu-copy-title".to_owned(),
                "Copy title".to_owned(),
                None,
                t,
                {
                    let title = title_owned.clone();
                    let link = link_owned.clone();
                    let page = page_owned.clone();
                    move |s: &mut State, tx: &mut Tx| {
                        s.run_now_playing_menu_action(&title, link.as_deref(), page.as_deref(), "copy-title", tx);
                    }
                },
            ));
            if link_owned.is_some() {
                for (action, key, label) in [
                    ("copy-link", "now-menu-copy-link", "Copy link"),
                    ("open", "now-menu-open", "Open in browser"),
                ] {
                    let title = title_owned.clone();
                    let link = link_owned.clone();
                    let page = page_owned.clone();
                    rows.push(menu_row(
                        key.to_owned(),
                        label.to_owned(),
                        None,
                        t,
                        move |s: &mut State, tx: &mut Tx| {
                            s.run_now_playing_menu_action(&title, link.as_deref(), page.as_deref(), action, tx);
                        },
                    ));
                }
            }
            if page_owned.is_some() {
                let title = title_owned.clone();
                let link = link_owned.clone();
                let page = page_owned.clone();
                rows.push(menu_row(
                    "now-menu-jellyfin".to_owned(),
                    "Open in Jellyfin".to_owned(),
                    None,
                    t,
                    move |s: &mut State, tx: &mut Tx| {
                        s.run_now_playing_menu_action(&title, link.as_deref(), page.as_deref(), "jellyfin", tx);
                    },
                ));
            }
            rows
        }
    };
    let height = rows.len() as f32 * ROW_HEIGHT + 8.0;
    let x = menu.x.min(win_w - MENU_WIDTH - 8.0).max(8.0);
    let below_room = win_h - menu.y - 4.0 - 8.0;
    let above_room = menu.y - 4.0 - 8.0;
    let below = below_room >= height || below_room >= above_room;
    let raw_y = if below { menu.y + 4.0 } else { menu.y - height - 4.0 };
    let y = raw_y.min(win_h - height - 8.0).max(8.0);
    let menu_key = match &menu.kind {
        MenuKind::Jellyfin { .. } => "jellyfin-menu",
        MenuKind::Files { .. } => "files-menu",
        MenuKind::Queue { .. } => "queue-menu",
        MenuKind::Chat { .. } => "chat-menu",
        MenuKind::Servers => "servers-menu",
        MenuKind::WrongShowFolders => "wrong-show-folders-menu",
        MenuKind::NowPlaying { .. } => "now-playing-menu",
        MenuKind::Theme => "theme-menu",
    };
    Some(
        el().key("context-menu-layer")
            .scrim_fade()
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .child(
                el().key("context-menu-scrim")
                    .absolute(0.0, 0.0)
                    .w_full()
                    .h_full()
                    .fill(Color::TRANSPARENT)
                    .cursor(rune::Cursor::Default)
                    .on_press(|s: &mut State| s.close_context_menu()),
            )
            .child(menu_card(menu_key, rows, x, y, t, dark)),
    )
}

/// Show-mark confirmation dialog (`confirmShowMark`,
/// item_actions.dart:234-260).
pub(crate) fn confirm_show_mark_layer(s: &State, t: &tok::Theme, dark: bool, win_w: f32, win_h: f32) -> Option<El> {
    let confirm = s.confirm_show_mark.clone()?;
    let prim = primary(dark);
    let played = confirm.played;
    let count = confirm.item.recursive_item_count.filter(|n| *n > 0);
    let every = match count {
        Some(n) => format!("all {n} episodes"),
        None => "every episode".to_owned(),
    };
    let title = if played {
        format!("Mark {} watched?", confirm.item.name)
    } else {
        format!("Mark {} unwatched?", confirm.item.name)
    };
    let body = if played {
        format!("This marks {every} watched on Jellyfin.")
    } else {
        format!("This marks {every} unwatched on Jellyfin and clears where you stopped in them.")
    };
    let ok_label = if played { "Mark watched" } else { "Mark unwatched" };
    let card = col()
        .key("jf-confirm-mark")
        .w(360.0)
        .max_w((win_w - 32.0).max(220.0))
        .padding(20.0)
        .gap(12.0)
        .radius(16.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(0.0, 8.0, Color::BLACK.alpha(0.4))
        .role("dialog")
        .modal(true, |s: &mut State| s.confirm_show_mark_cancel())
        .child(text(title).key("jf-confirm-mark-title").w_full().wrap().font(TextStyle::new(18.0, 600.0)).color(t.text))
        .child(text(body).key("jf-confirm-mark-body").w_full().wrap().font(type_::BODY).color(t.text_secondary))
        .child(
            row().w_full().justify_end().gap(8.0)
                .child(
                    el().key("jf-confirm-mark-cancel")
                        .role("button")
                        .label("Cancel".to_owned())
                        .focusable(true)
                        .px(12.0)
                        .py(8.0)
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(crate::view::interaction::HOVER)
                        .pressable()
                        .on_press(|s: &mut State| s.confirm_show_mark_cancel())
                        .child(text("Cancel").font(type_::LABEL).color(prim)),
                )
                .child(
                    el().key("jf-confirm-mark-ok")
                        .role("button")
                        .label(ok_label.to_owned())
                        .focusable(true)
                        .px(12.0)
                        .py(8.0)
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(crate::view::interaction::HOVER)
                        .pressable()
                        .on_press(|s: &mut State, tx: &mut Tx| s.confirm_show_mark_ok(tx.clock()))
                        .child(text(ok_label).font(type_::LABEL).color(prim)),
                ),
        )
        .pop_in();
    Some(
        el().key("jf-confirm-mark-layer")
            .scrim_fade()
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .child(
                el().key("jf-confirm-mark-scrim")
                    .absolute(0.0, 0.0)
                    .w_full()
                    .h_full()
                    .fill(Color::BLACK.alpha(0.26))
                    .cursor(rune::Cursor::Default)
                    .on_press(|s: &mut State| s.confirm_show_mark_cancel()),
            )
            .child(
                row().w_full().h_full().justify_center().items_center().padding(16.0)
                    .child(card),
            ),
    )
}
