//! Floating frosted-glass Library top bar (runebooru capsule idiom):
//! source segmented control, Jellyfin library chips, server selector,
//! search and refresh. A centred capsule capped at
//! [`lib_vis::LIBRARY_BAR_MAX_W`]; wide Jellyfin panes use one compact
//! row, narrower panes stack into two compact rows, Link/Files keep
//! the source segment alone in a shrink-wrapped pill. The glass runs
//! sigma-16 blur with a darkening vibrancy chain and a stronger fill,
//! border and shadow so text stays crisp over bright posters.

use rune::tok::{self, type_};
use rune::{Color, El, PointerKind, TextStyle, Tx, col, el, row, text, text_input};

use crate::state::library as lib_vis;
use crate::state::{LibrarySource, State};
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::library::{jellyfin_server_info, scroll_writer};
use crate::view::primary;

pub(crate) const LIBRARY_BAR_BLUR_SIGMA: f32 = 16.0;
pub(crate) const LIBRARY_BAR_FILL_ALPHA: f32 = 0.80;
pub(crate) const LIBRARY_BAR_FROST_SATURATION: f32 = 0.75;
pub(crate) const LIBRARY_BAR_FROST_BRIGHTNESS: f32 = 0.55;
const LIBRARY_BAR_LABEL_MIN_PANE: f32 = 620.0;
const SEARCH_FIELD_W: f32 = 280.0;
const SEARCH_FIELD_MAX_W: f32 = 420.0;

fn library_bar_frost() -> rune::BackdropBlur {
    rune::BackdropBlur::new(LIBRARY_BAR_BLUR_SIGMA)
        .saturate(LIBRARY_BAR_FROST_SATURATION)
        .brightness(LIBRARY_BAR_FROST_BRIGHTNESS)
}

fn glass_border(dark: bool) -> Color {
    if dark { Color::WHITE.alpha(0.16) } else { Color::BLACK.alpha(0.14) }
}

fn control_border(dark: bool) -> Color {
    if dark { Color::WHITE.alpha(0.11) } else { Color::BLACK.alpha(0.12) }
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
    let mut seg_el = el().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .a11y_selected(selected)
        .px(12.0)
        .py(7.0)
        .radius(9.0)
        .fill(if selected { prim.alpha(0.22) } else { Color::TRANSPARENT });
    if !show_label {
        // Dart library_tab.dart:224 (tooltip only while the segment is icon-only).
        seg_el = seg_el.help(label.to_owned());
    }
    seg_el
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.stop_library_scrolls(tx);
            s.library_source = source;
        })
        .child(inner)
}

fn library_source_segment(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    show_labels: bool,
) -> El {
    el().key("library-source")
        .radius(12.0)
        .fill(t.control_track)
        .padding(3.0)
        .child(
            row().gap(2.0)
                .child(segment(s, t, dark, LibrarySource::Jellyfin, "Jellyfin", glyphs::SERVER, show_labels))
                .child(segment(s, t, dark, LibrarySource::Link, "Link", glyphs::LINK, show_labels))
                .child(segment(s, t, dark, LibrarySource::Files, "Files", glyphs::FOLDER, show_labels)),
        )
}

/// The Library header's library chips (Dart `_LibraryChips`,
/// library_tab.dart:389-440): the current server's video libraries as
/// ChoiceChips in a horizontal scroll row; the open library is
/// selected and a second click pops back to Home.
fn library_header_chips(s: &State, t: &tok::Theme, dark: bool) -> El {
    use crate::state::library::BrowseRoute;
    let prim = primary(dark);
    let account = s.library_account_id();
    if account.is_none() && s.library_fake.is_none() {
        return el().key("library-header-chips-empty").h(lib_vis::LIBRARY_BAR_ROW_H);
    }
    let views: Vec<starsync_core::JellyfinItem> = s
        .home
        .as_ref()
        .map(|home| home.views.clone())
        .unwrap_or_default();
    let open_id: Option<String> = if s.browse_stack.len() > 1 {
        match &s.browse_stack[1] {
            BrowseRoute::Library(page) => Some(page.folder.id.clone()),
            _ => None,
        }
    } else {
        None
    };
    let mut chips = row()
        .key("library-header-chips")
        .w_full()
        .min_w(0.0)
        .h(lib_vis::LIBRARY_BAR_ROW_H)
        .gap(8.0)
        .items_center()
        .on_scroll_offset(scroll_writer(s, "header-chips"));
    for view in views {
        let glyph = match view.collection_type.as_deref() {
            Some("movies") => glyphs::FILM,
            Some("tvshows") => glyphs::TV,
            Some("boxsets") => glyphs::LIBRARY,
            Some("homevideos") => glyphs::VIDEO,
            _ => glyphs::FOLDER,
        };
        let selected = open_id.as_deref() == Some(view.id.as_str());
        let folder = view.clone();
        chips = chips.child(
            el().key(format!("library-{}", view.id))
                .role("button")
                .label(view.name.clone())
                .focusable(true)
                .a11y_selected(selected)
                .px(10.0)
                .py(6.0)
                .gap(6.0)
                .items_center()
                .radius(16.0)
                .fill(if selected { prim.alpha(0.25) } else { t.control_track })
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.stop_library_scrolls(tx);
                    if selected {
                        s.browse_pop_to(0);
                    } else {
                        s.open_top_library(folder.clone(), None);
                    }
                })
                .child(
                    row().gap(6.0).items_center()
                        .child(icon_text(glyph, 16.0, if selected { prim } else { t.text_secondary }))
                        .child(text(view.name.clone()).font(type_::LABEL).color(if selected { prim } else { t.text })),
                ),
        );
    }
    chips
        .scroll_x()
        .scroll_drag_pointer_kinds([PointerKind::Touch, PointerKind::Mouse, PointerKind::Pen])
        .overscroll_behavior_x(rune::OverscrollBehavior::None)
}

/// Source segment + (Jellyfin) library chips. In the single-row wide
/// layout this is the flexible left block; stacked layouts give it the
/// full bar width.
fn library_header_row(s: &State, t: &tok::Theme, dark: bool, show_labels: bool, inline: bool) -> El {
    let mut header = row()
        .key("library-header")
        .h(lib_vis::LIBRARY_BAR_ROW_H)
        .gap(10.0)
        .items_center()
        .child(library_source_segment(s, t, dark, show_labels));
    if inline {
        header = header.grow(1.0).min_w(0.0);
    } else {
        header = header.w_full();
    }
    if s.library_source == LibrarySource::Jellyfin {
        header = header.child(el().grow(1.0).min_w(0.0).child(library_header_chips(s, t, dark)));
    }
    header
}

fn library_server_button(s: &State, t: &tok::Theme) -> El {
    let (server_label, expired, has_account, offline) = jellyfin_server_info(s);
    let dot = if expired {
        Color { r: 0.95, g: 0.4, b: 0.4, a: 1.0 }
    } else if offline {
        Color { r: 0.95, g: 0.6, b: 0.2, a: 1.0 }
    } else {
        Color { r: 0.3, g: 0.85, b: 0.5, a: 1.0 }
    };
    el().key("library-server")
        .role("button")
        .label(if server_label.is_empty() { "Jellyfin server".to_owned() } else { server_label.clone() })
        .focusable(true)
        .px(10.0)
        .py(7.0)
        .radius(8.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_any_press(|s: &mut State, _b, p, _tx: &mut Tx| crate::view::menu::note_anchor(s, p))
        .pressable()
        .on_press(|s: &mut State, _tx: &mut Tx| {
            let (x, y) = s.menu_anchor;
            s.open_context_menu(x, y, crate::state::menu::MenuKind::Servers);
        })
        .child(
            row().gap(7.0).items_center()
                .child(el().key("library-server-dot").size(8.0, 8.0).radius(4.0).fill(if has_account { dot } else { t.text_secondary }).a11y_hidden())
                .child(text(if server_label.is_empty() { "No server".to_owned() } else { server_label.clone() }).key("library-server-name").max_w(180.0).truncate().font(type_::LABEL).color(t.text))
                .child(icon_text(glyphs::CHEVRON_DOWN, 14.0, t.text_secondary)),
        )
}

fn library_search_pill(s: &State, t: &tok::Theme, dark: bool) -> El {
    row()
        .w_full()
        .h(lib_vis::LIBRARY_BAR_SEARCH_H)
        .gap(6.0)
        .pl(10.0)
        .pr(3.0)
        .items_center()
        .radius(10.0)
        .fill(if dark { Color::WHITE.alpha(0.065) } else { t.control_track })
        .border(1.0, control_border(dark))
        .child(icon_text(glyphs::SEARCH, 16.0, t.text_secondary))
        .child(
            text_input(&s.library_search, type_::BODY)
                .key("library-search")
                .label("Search".to_owned())
                .placeholder("Search  ( / )".to_owned(), t.text_secondary)
                .color(t.text)
                .h(34.0)
                .py(8.0)
                .px(4.0)
                .grow(1.0)
                .min_w(0.0)
                .radius(8.0)
                .fill(Color::TRANSPARENT)
                .single_line()
                .on_edit(|s: &mut State| &mut s.library_search)
                .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_library_search()),
        )
        .child(if s.library_search.text.is_empty() {
            el().a11y_hidden()
        } else {
            el().key("search-clear")
                .role("button")
                .label("Clear (Esc)".to_owned())
                .help("Clear (Esc)".to_owned())
                .focusable(true)
                .size(28.0, 28.0)
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .center()
                .pressable()
                .on_press(|s: &mut State| s.clear_library_search())
                .child(icon_text(glyphs::CLOSE, 15.0, t.text_secondary))
        })
}

fn library_refresh_button(t: &tok::Theme) -> El {
    el().key("library-refresh")
        .role("button")
        .label("Refresh".to_owned())
        .help("Refresh".to_owned())
        .focusable(true)
        .size(34.0, 34.0)
        .radius(8.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .center()
        .pressable()
        .on_press(|s: &mut State| s.refresh_library())
        .child(icon_text(glyphs::REFRESH, 16.0, t.text))
}

/// Jellyfin server selector + search + refresh. Wide single-row
/// layout uses a fixed 280 pt search field (all controls fit the
/// 1100 pt capsule); stacked layouts let the search flex up to 420 pt
/// with the three controls spread across the row, so it never becomes
/// a giant empty bar.
fn library_browser_header_row(s: &State, t: &tok::Theme, dark: bool, inline: bool) -> El {
    let search_box = if inline {
        el().w(SEARCH_FIELD_W).min_w(0.0).child(library_search_pill(s, t, dark))
    } else {
        el().grow(1.0).min_w(0.0).max_w(SEARCH_FIELD_MAX_W).child(library_search_pill(s, t, dark))
    };
    let header = row()
        .key("library-browser-header")
        .h(lib_vis::LIBRARY_BAR_SEARCH_H)
        .gap(if inline { 8.0 } else { 10.0 })
        .items_center()
        .child(library_server_button(s, t))
        .child(search_box)
        .child(library_refresh_button(t));
    if inline {
        header
    } else {
        header.w_full().justify_between()
    }
}

fn glass_style(bar: El, t: &tok::Theme, dark: bool) -> El {
    bar.radius(lib_vis::LIBRARY_BAR_RADIUS)
        .backdrop_blur(library_bar_frost())
        .fill(t.card.alpha(LIBRARY_BAR_FILL_ALPHA))
        .border(1.0, glass_border(dark))
        .shadow(4.0, 20.0, Color::BLACK.alpha(if dark { 0.42 } else { 0.22 }))
}

pub(crate) fn floating_library_bar(s: &State, t: &tok::Theme, dark: bool, pane_w: f32) -> El {
    let jellyfin = s.library_source == LibrarySource::Jellyfin;
    let show_labels = pane_w >= LIBRARY_BAR_LABEL_MIN_PANE;
    let height = if jellyfin {
        lib_vis::library_bar_height(pane_w)
    } else {
        lib_vis::LIBRARY_BAR_SIMPLE_H
    };
    let bar = if jellyfin {
        let inline = lib_vis::library_bar_single_row(pane_w);
        let bar = if inline {
            row().key("library-floating-bar")
                .w(lib_vis::library_bar_width(pane_w))
                .h(height)
                .px(lib_vis::LIBRARY_BAR_PAD_X)
                .py(lib_vis::LIBRARY_BAR_PAD_Y)
                .gap(8.0)
                .items_center()
                .child(library_header_row(s, t, dark, show_labels, true))
                .child(library_browser_header_row(s, t, dark, true))
        } else {
            col().key("library-floating-bar")
                .w(lib_vis::library_bar_width(pane_w))
                .h(height)
                .px(lib_vis::LIBRARY_BAR_PAD_X)
                .py(lib_vis::LIBRARY_BAR_PAD_Y)
                .gap(lib_vis::LIBRARY_BAR_ROW_GAP)
                .child(library_header_row(s, t, dark, show_labels, false))
                .child(library_browser_header_row(s, t, dark, false))
        };
        glass_style(bar, t, dark)
    } else {
        glass_style(
            row().key("library-floating-bar")
                .h(height)
                .px(lib_vis::LIBRARY_BAR_PAD_X)
                .py(lib_vis::LIBRARY_BAR_PAD_Y)
                .items_center()
                .child(library_source_segment(s, t, dark, show_labels)),
            t,
            dark,
        )
    };
    row()
        .key("library-bar-layer")
        .pin(
            Some(lib_vis::LIBRARY_PAD_X),
            Some(lib_vis::BAR_TOP_MARGIN),
            Some(lib_vis::LIBRARY_PAD_X),
            None,
        )
        .h(height)
        .items_center()
        .justify_center()
        .child(bar)
}
