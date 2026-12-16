//! The Library tab body: source segmented control (Jellyfin /
//! Link / Files), the Jellyfin browser header (server selector,
//! search, refresh), home rows (Continue + Latest), search
//! results, the Link tab, and the Files tab.
//!
//! Geometry from Dart: segmented header pad L20/T16 (`library_tab.dart`),
//! cards poster 150×2:3 / thumb 260×16:9, gap 12, text block 46
//! (`cards.dart:12-27`), details panel 400 (see details.rs).

use rune::tok::{self, type_};
use rune::{Color, El, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, row, text, text_input};
use starsync_core::JellyfinItem;

use crate::state::{LibrarySource, State};
use crate::view::icons::{glyphs, icon_text};
use crate::view::{primary, theme};

fn headline(t: &tok::Theme, label: &str, key: &str) -> El {
    text(label.to_owned())
        .key(key.to_owned())
        .font(TextStyle::new(15.0, 600.0))
        .color(t.text)
}

fn segment(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    source: LibrarySource,
    label: &str,
    glyph: &str,
    show_label: bool,
) -> El {
    let selected = s.library_source == source;
    let key = match source {
        LibrarySource::Jellyfin => "source-jellyfin",
        LibrarySource::Link => "source-link",
        LibrarySource::Files => "source-files",
    };
    let prim = primary(dark);
    let mut inner = row()
        .gap(if show_label { 6.0 } else { 0.0 })
        .items_center()
        .child(icon_text(glyph, 16.0, if selected { prim } else { t.text_secondary }));
    if show_label {
        inner = inner.child(
            text(label.to_owned())
                .font(TextStyle::new(13.0, if selected { 600.0 } else { 500.0 }))
                .color(if selected { prim } else { t.text_secondary }),
        );
    }
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .a11y_selected(selected)
        .px(12.0)
        .py(7.0)
        .radius(9.0)
        .fill(if selected { prim.alpha(0.22) } else { Color::TRANSPARENT })
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut State| s.library_source = source)
        .child(inner)
}

pub(crate) fn library_view(s: &State, dark: bool, win_w: f32) -> El {
    let t = theme(dark);
    let show_labels = win_w >= 620.0;
    let mut root = col()
        .key("library-screen")
        .w_full()
        .h_full()
        .fill(t.bg)
        .child(
            row()
                .key("library-header")
                .w_full()
                .px(20.0)
                .pt(16.0)
                .pb(12.0)
                .gap(16.0)
                .items_center()
                .child(
                    el().key("library-source")
                        .radius(12.0)
                        .fill(t.control_track)
                        .padding(3.0)
                        .child(
                            row().gap(2.0)
                                .child(segment(s, &t, dark, LibrarySource::Jellyfin, "Jellyfin", glyphs::SERVER, show_labels))
                                .child(segment(s, &t, dark, LibrarySource::Link, "Link", glyphs::LINK, show_labels))
                                .child(segment(s, &t, dark, LibrarySource::Files, "Files", glyphs::FOLDER, show_labels)),
                        ),
                ),
        );

    root = match s.library_source {
        LibrarySource::Jellyfin => root.child(jellyfin_body(s, &t, dark)),
        LibrarySource::Link => root.child(link_body(s, &t, dark)),
        LibrarySource::Files => root.child(files_body(s, &t, dark)),
    };
    root
}

fn jellyfin_body(s: &State, t: &tok::Theme, dark: bool) -> El {
    let account_id = s.library_account_id();
    let has_account = account_id.is_some() || s.library_fake.is_some();
    let (server_label, expired) = match (&s.jellyfin_accounts, &account_id) {
        (Some(store), Some(id)) => {
            let store = store.lock().unwrap_or_else(|e| e.into_inner());
            match store.account(id) {
                Some(a) => (a.display_name(), a.expired),
                None => (id.clone(), false),
            }
        }
        _ => (String::new(), false),
    };
    let prim = primary(dark);
    let dot = if expired {
        Color { r: 0.9, g: 0.6, b: 0.2, a: 1.0 }
    } else {
        Color { r: 0.3, g: 0.85, b: 0.5, a: 1.0 }
    };
    let header = row()
        .key("library-browser-header")
        .w_full()
        .px(20.0)
        .pb(8.0)
        .gap(10.0)
        .items_center()
        .child(
            el().key("library-server")
                .role("button")
                .label(if server_label.is_empty() { "Jellyfin server".to_owned() } else { server_label.clone() })
                .focusable(true)
                .px(10.0)
                .py(7.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .on_press(|s: &mut State| s.cycle_library_account())
                .child(
                    row().gap(7.0).items_center()
                        .child(el().key("library-server-dot").size(8.0, 8.0).radius(4.0).fill(if has_account { dot } else { t.text_secondary }).a11y_hidden())
                        .child(text(if server_label.is_empty() { "No server".to_owned() } else { server_label }).key("library-server-name").font(type_::LABEL).color(t.text))
                        .child(icon_text(glyphs::CHEVRON_DOWN, 14.0, t.text_secondary)),
                ),
        )
        .child(
            el().grow(1.0).min_w(0.0).child(
                row().w_full().gap(8.0).items_center()
                    .child(icon_text(glyphs::SEARCH, 16.0, t.text_secondary))
                    .child(
                        text_input(&s.library_search, type_::BODY)
                            .key("library-search")
                            .w_full()
                            .label("Search".to_owned())
                            .placeholder("Search  ( / )".to_owned(), t.text_secondary)
                            .color(t.text)
                            .h(36.0)
                            .py(9.0)
                            .px(4.0)
                            .grow(1.0)
                            .min_w(0.0)
                            .radius(8.0)
                            .fill(t.control_track)
                            .single_line()
                            .on_edit(|s: &mut State| &mut s.library_search)
                            .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_library_search()),
                    ),
            ),
        )
        .child(
            el().key("library-refresh")
                .role("button")
                .label("Refresh".to_owned())
                .focusable(true)
                .px(9.0)
                .py(7.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .on_press(|s: &mut State| s.refresh_library())
                .child(icon_text(glyphs::REFRESH, 16.0, t.text)),
        );

    let mut body = col().key("library-jellyfin").w_full().grow(1.0).child(header);

    if s.library_search_term.is_some() {
        body = body.child(search_results(s, t, dark));
        return body;
    }

    if !has_account {
        body = body.child(
            col().key("library-empty")
                .w_full().grow(1.0)
                .center()
                .gap(10.0)
                .child(icon_text(glyphs::SERVER, 40.0, t.text_secondary))
                .child(text("No Jellyfin account yet").key("library-empty-title").font(TextStyle::new(16.0, 600.0)).color(t.text))
                .child(text("Add a Jellyfin account in Settings to browse your libraries here.").font(type_::BODY).color(t.text_secondary))
                .child(
                    el().key("library-empty-signin")
                        .role("button")
                        .label("Add account in Settings".to_owned())
                        .focusable(true)
                        .px(14.0)
                        .py(8.0)
                        .radius(8.0)
                        .fill(prim)
                        .cursor(rune::Cursor::Pointer)
                        .on_press(|s: &mut State| s.select_tab(crate::state::ShellTab::Settings))
                        .child(text("Add account in Settings").font(type_::LABEL).color(Color::WHITE)),
                ),
        );
        return body;
    }

    if let Some(error) = &s.home_error {
        if s.home.is_none() {
            body = body.child(
                col().key("library-error").w_full().grow(1.0).center().gap(8.0)
                    .child(text(error.clone()).font(type_::BODY).color(t.text))
                    .child(
                        el().key("library-retry")
                            .role("button")
                            .label("Retry".to_owned())
                            .focusable(true)
                            .px(12.0)
                            .py(7.0)
                            .radius(8.0)
                            .fill(t.control_track)
                            .cursor(rune::Cursor::Pointer)
                            .on_press(|s: &mut State| s.refresh_library())
                            .child(text("Retry").font(type_::LABEL).color(t.text)),
                    ),
            );
            return body;
        }
    }

    let Some(home) = &s.home else {
        return body.child(
            col().key("library-loading").w_full().grow(1.0).center()
                .child(text("Loading your libraries…").key("library-loading-text").font(type_::BODY).color(t.text_secondary)),
        );
    };

    let server_id = s.home_server.clone().unwrap_or_else(|| account_id.clone().unwrap_or_default());
    let mut rows = col().key("library-rows").w_full().gap(4.0).px(20.0).pb(24.0);

    let continue_items = s.continue_items();
    if !continue_items.is_empty() {
        let mut cards = row().key("row-continue-cards").gap(12.0);
        for item in &continue_items {
            cards = cards.child(card_el(s, t, dark, item, item, None, true, &server_id));
        }
        rows = rows
            .child(headline(t, "Continue", "row-continue-title"))
            .child(cards.scroll_x())
            .child(el().h(16.0).a11y_hidden());
    }

    for (view_id, view_name, items) in home.latest.iter().take(3) {
        let cards_list = crate::state::library::latest_cards(items);
        if cards_list.is_empty() {
            continue;
        }
        let thumb = home.views.iter().find(|v| &v.id == view_id).is_some_and(|v| v.collection_type.as_deref() == Some("homevideos"));
        let mut cards = row().key(format!("row-latest-{view_id}-cards")).gap(12.0);
        for card in &cards_list {
            cards = cards.child(card_el(s, t, dark, &card.item, &card.display, Some(card.subtitle.clone()), thumb, &server_id));
        }
        rows = rows
            .child(headline(t, &format!("Latest in {view_name}"), &format!("row-latest-{view_id}-title")))
            .child(cards.scroll_x())
            .child(el().h(16.0).a11y_hidden());
    }

    if continue_items.is_empty() && home.latest.iter().all(|(_, _, i)| i.is_empty()) {
        rows = rows.child(
            text("Nothing here yet — press Play on something in a room, or browse a library above.").font(type_::BODY).color(t.text_secondary),
        );
    }

    body.child(rows.scroll(ScrollSpec { stick_bottom: false }))
}

fn search_results(s: &State, t: &tok::Theme, dark: bool) -> El {
    let term = s.library_search_term.clone().unwrap_or_default();
    let server_id = s.home_server.clone().unwrap_or_else(|| s.library_account_id().unwrap_or_default());
    let mut body = col().key("search-results").w_full().grow(1.0).px(20.0).gap(10.0)
        .child(
            row().w_full().items_center().gap(10.0)
                .child(headline(t, &format!("Results for “{term}”"), "search-title"))
                .child(
                    el().key("search-clear")
                        .role("button")
                        .label("Clear search".to_owned())
                        .focusable(true)
                        .px(10.0)
                        .py(5.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .cursor(rune::Cursor::Pointer)
                        .on_press(|s: &mut State| s.clear_library_search())
                        .child(text("Clear").font(type_::LABEL).color(t.text)),
                ),
        );
    if s.search_loading {
        body = body.child(text("Searching…").key("search-loading").font(type_::BODY).color(t.text_secondary));
        return body;
    }
    if s.search_results.is_empty() {
        body = body.child(text(format!("No results for “{term}”.")).key("search-empty").font(type_::BODY).color(t.text_secondary));
        return body;
    }
    let mut grid = col().key("search-grid").w_full().gap(16.0);
    for chunk in s.search_results.chunks(4) {
        let mut line = row().w_full().gap(12.0);
        for item in chunk {
            line = line.child(card_el(s, t, dark, item, item, None, false, &server_id));
        }
        grid = grid.child(line);
    }
    body.child(grid.scroll(ScrollSpec { stick_bottom: false }))
}

/// One media card (poster 2:3 or thumb 16:9, r10, gap 12; title +
/// meta line under, progress bar when resumable).
fn card_el(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    item: &JellyfinItem,
    display: &JellyfinItem,
    subtitle: Option<String>,
    thumb: bool,
    server_id: &str,
) -> El {
    let (w, h) = if thumb { (260.0f32, 146.0f32) } else { (150.0, 225.0) };
    let prim = primary(dark);
    let selected = s.details.as_ref().is_some_and(|d| d.item.id == item.id);
    let url = s.card_image_url(server_id, display, thumb);
    let poster_img = url.as_deref().and_then(|u| s.poster(u));
    let progress = crate::state::library::progress_of(item);
    let mut poster = el()
        .w(w)
        .h(h)
        .radius(10.0)
        .clip_rounded(10.0)
        .fill(t.control_track);
    if selected {
        poster = poster.border(3.0, prim);
    }
    if let Some(image) = poster_img {
        poster = poster.child(el().w_full().h_full().pixels_fit(image.pixels(), SurfaceFit::Fill).a11y_hidden());
    } else {
        poster = poster.center().child(icon_text(if thumb { glyphs::MONITOR_PLAY } else { glyphs::FILM }, 30.0, t.text_secondary));
    }
    if progress > 0.01 {
        poster = poster.child(
            el().absolute(0.0, h - 4.0).w(w).h(4.0).a11y_hidden().child(
                row().w_full().h_full()
                    .child(el().grow(progress as f32).h_full().fill(prim).a11y_hidden())
                    .child(el().grow((1.0 - progress) as f32).h_full().a11y_hidden()),
            ),
        );
    }
    let title = crate::state::library::card_title(display, thumb);
    let sub = subtitle.unwrap_or_else(|| crate::state::library::card_subtitle(item, false));
    let item_id = item.id.clone();
    let server = server_id.to_owned();
    col().key(format!("jf-card-{}", item.id))
        .role("button")
        .label(item.name.clone())
        .focusable(true)
        .a11y_selected(selected)
        .w(w)
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut State| s.open_details(&server, &item_id))
        .child(poster)
        .child(
            col().w_full().gap(1.0).pt(5.0)
                .child(text(title).key(format!("jf-card-title-{}", item.id)).font(TextStyle::new(13.0, 600.0)).color(t.text))
                .child(text(sub).key(format!("jf-card-sub-{}", item.id)).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
        )
}

fn link_body(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let mut body = col().key("library-link").w_full().grow(1.0).px(20.0).gap(12.0)
        .child(
            row().w_full().gap(10.0).items_center()
                .child(
                    el().grow(1.0).min_w(0.0).child(
                        text_input(&s.link_text, type_::BODY)
                            .key("link-url")
                            .label("Link".to_owned())
                            .placeholder("https://…".to_owned(), t.text_secondary)
                            .color(t.text)
                            .h(36.0)
                            .py(9.0)
                            .px(12.0)
                            .grow(1.0)
                            .min_w(0.0)
                            .radius(12.0)
                            .fill(t.control_track)
                            .single_line()
                            .on_edit(|s: &mut State| &mut s.link_text)
                            .on_submit(|s: &mut State, _tx: &mut Tx| s.open_link_from_library()),
                    ),
                )
                .child(
                    el().key("link-open")
                        .role("button")
                        .label("Open".to_owned())
                        .focusable(true)
                        .px(16.0)
                        .py(9.0)
                        .radius(8.0)
                        .fill(prim)
                        .cursor(rune::Cursor::Pointer)
                        .on_press(|s: &mut State| s.open_link_from_library())
                        .child(text("Open").font(type_::LABEL).color(Color::WHITE)),
                ),
        )
        .child(
            text("Paste a video page or direct link. In a room, Open puts it up for everyone — through you when others are watching, direct when you're alone.")
                .key("link-help")
                .w_full()
                .wrap()
                .font(type_::BODY)
                .color(t.text_secondary),
        );
    if let Some(note) = &s.link_note {
        body = body.child(
            el().key("link-note")
                .w_full()
                .padding(10.0)
                .radius(8.0)
                .fill(t.control_track)
                .child(text(note.clone()).font(type_::LABEL).color(t.text)),
        );
    }
    if s.settings.recent_links.is_empty() {
        body = body.child(text("Links you open will show up here.").key("link-recents-empty").font(type_::BODY).color(t.text_secondary));
    } else {
        let mut list = col().key("link-recents").w_full().gap(4.0)
            .child(headline(t, "Recent", "link-recents-title"));
        for (index, link) in s.settings.recent_links.iter().enumerate() {
            let title = if link.title.is_empty() { link.url.clone() } else { link.title.clone() };
            list = list.child(
                row().key(format!("link-recent-{index}"))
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
                    .on_press(move |s: &mut State| s.reopen_recent_link(index))
                    .child(icon_text(glyphs::LINK, 16.0, t.text_secondary))
                    .child(
                        col().grow(1.0).gap(1.0)
                            .child(text(title).font(type_::BODY).color(t.text))
                            .child(text(link.url.clone()).font(type_::LABEL).color(t.text_secondary)),
                    )
                    .child(
                        el().key(format!("link-recent-remove-{index}"))
                            .role("button")
                            .label("Remove".to_owned())
                            .focusable(true)
                            .px(6.0)
                            .py(4.0)
                            .cursor(rune::Cursor::Pointer)
                            .on_press(move |s: &mut State| s.settings.remove_recent_link(index))
                            .child(icon_text(glyphs::CLOSE, 15.0, t.text_secondary)),
                    ),
            );
        }
        body = body.child(list);
    }
    body
}

fn files_body(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let mut body = col().key("library-files").w_full().grow(1.0).px(20.0).gap(12.0)
        .child(
            row().w_full().items_center().gap(10.0)
                .child(headline(t, "Folders", "files-title"))
                .child(el().grow(1.0).h_full().a11y_hidden())
                .child(
                    el().key("files-add-folder")
                        .role("button")
                        .label("Add folder".to_owned())
                        .focusable(true)
                        .px(12.0)
                        .py(7.0)
                        .radius(8.0)
                        .fill(prim)
                        .cursor(rune::Cursor::Pointer)
                        .on_press(|_s: &mut State, tx: &mut Tx| {
                            let options = rune::FileDialogOptions {
                                title: "Add folder".to_owned(),
                                ..Default::default()
                            };
                            tx.open_folder(options, |s: &mut State, result, _tx| {
                                if let Ok(Some(path)) = result {
                                    s.add_folder_path(&path.to_string_lossy());
                                }
                            });
                        })
                        .child(text("Add folder").font(type_::LABEL).color(Color::WHITE)),
                ),
        );
    if s.settings.folders.is_empty() {
        body = body.child(
            col().key("files-empty").w_full().grow(1.0).center().gap(8.0)
                .child(icon_text(glyphs::FOLDER, 36.0, t.text_secondary))
                .child(text("No folders yet.").font(TextStyle::new(15.0, 600.0)).color(t.text))
                .child(
                    text("Add a folder to browse your files here. Scanning and thumbnails arrive with the local library slice.")
                        .key("files-empty-note")
                        .w_full()
                        .wrap()
                        .font(type_::BODY)
                        .color(t.text_secondary),
                ),
        );
    } else {
        let mut list = col().key("files-list").w_full().gap(4.0);
        for (index, folder) in s.settings.folders.iter().enumerate() {
            list = list.child(
                row().key(format!("folder-{index}"))
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .gap(10.0)
                    .items_center()
                    .radius(8.0)
                    .fill(t.control_track)
                    .child(icon_text(glyphs::FOLDER, 16.0, t.text_secondary))
                    .child(text(folder.clone()).key(format!("folder-name-{index}")).font(type_::BODY).color(t.text))
                    .child(el().grow(1.0).h_full().a11y_hidden())
                    .child(
                        el().key(format!("folder-remove-{index}"))
                            .role("button")
                            .label("Remove folder".to_owned())
                            .focusable(true)
                            .px(6.0)
                            .py(4.0)
                            .cursor(rune::Cursor::Pointer)
                            .on_press(move |s: &mut State| s.settings.remove_folder(index))
                            .child(icon_text(glyphs::CLOSE, 15.0, t.text_secondary)),
                    ),
            );
        }
        body = body.child(list)
            .child(text("Scanning and thumbnails arrive with the local library slice.").key("files-scan-note").font(type_::BODY).color(t.text_secondary));
    }
    body
}
