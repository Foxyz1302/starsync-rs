//! The Library tab body: source segmented control (Jellyfin /
//! Link / Files), the Jellyfin browser header (server selector,
//! search, refresh), home rows (Continue + Latest), search
//! results, the Link tab, and the Files tab.
//!
//! Geometry from Dart: segmented header pad L20/T16 (`library_tab.dart`),
//! cards poster 150×2:3 / thumb 260×16:9, gap 12, text block 46
//! (`cards.dart:12-27`), details panel 400 (see details.rs).

use rune::tok::{self, type_};
use rune::{Color, Drag, El, Phase, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, row, text, text_input};
use starsync_core::JellyfinItem;

use crate::state::library as lib_vis;
use crate::state::{LibrarySource, State};
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::{primary, theme};

/// An `on_scroll_offset` writer into the State scroll cell for
/// [key] (the callback cannot mutate State directly).
fn scroll_writer(s: &State, key: &str) -> impl Fn(rune::ScrollPos) + 'static {
    let cell = s.scroll_cell(key);
    move |pos: rune::ScrollPos| {
        *cell.lock().unwrap_or_else(|e| e.into_inner()) =
            [pos.offset[0], pos.offset[1], pos.viewport[0], pos.viewport[1]];
    }
}

/// A horizontal row that also scrolls on left-mouse drag (Dart HScroll
/// dragDevices: all pointer kinds, motion.dart:132-135): Rune's scroll_x
/// pans on touch/trackpad and Shift+wheel but not a mouse drag, so the
/// content row drags the viewport by the pointer delta.
pub(crate) fn drag_scroll_row_public(row_el: El, key: &str) -> El {
    drag_scroll_row(row_el, key)
}

/// Attach the row's horizontal drag to [el] (a card/chip that also
/// has its own press): Rune's pointer goes to the pressed card, so
/// the drag handler must live on it; a click without travel still
/// runs the card's press.
pub(crate) fn with_row_drag_public(el: El, key: &str) -> El {
    with_row_drag(el, key)
}

fn with_row_drag(el: El, key: &str) -> El {
    let drag_key = key.to_owned();
    el.on_drag(move |s: &mut State, drag: &mut Drag, tx: &mut Tx| {
        // The handler changes no view-read state (the offset rides the
        // live scroll cell); scroll requests survive live_only, so a
        // drag no longer commits the view on every move frame.
        tx.live_only();
        match drag.phase {
            Phase::Down => {
                drag.data = s.scroll_values(&drag_key)[0];
            }
            Phase::Move => {
                let target = (drag.data - drag.dx).max(0.0);
                tx.scroll_to_x(&drag_key, target);
            }
            Phase::Up => {}
        }
    })
}

fn drag_scroll_row(row_el: El, _key: &str) -> El {
    row_el.scroll_x()
}

/// Wrap a horizontal row viewport with hover-tracked page arrows
/// (Dart MediaRow: Previous/Next appear only while hovered and when
/// the row overflows; click pages by viewport + gap, 280 ms ease).
#[allow(clippy::too_many_arguments)]
fn paged_horizontal_row(
    _s: &State,
    t: &tok::Theme,
    key: String,
    scroll: El,
    card_h: f32,
    entries_len: usize,
    min_card_w: f32,
    viewport_w: f32,
) -> El {
    let cols = (((viewport_w + crate::state::library::CARD_GAP)
        / (min_card_w + crate::state::library::CARD_GAP))
        .floor() as i64)
        .max(1) as usize;
    let overflow = entries_len > cols;
    // Hover is paint-only: the wrap is a hover group and the arrows
    // ride group_opacity, so scrolling rows under a still pointer no
    // longer commits the view on every hover change (perf warning).
    // Focus inside the group lights the arrows too (a11y parity with
    // the old state hover, which keyboard focus also satisfied via
    // the focusable arrows mounting only when hovered — now they are
    // always mounted and Tab reveals them through the group).
    let mut stack = el()
        .key(format!("{key}-wrap"))
        .w_full()
        .h(card_h)
        .hover_group()
        .child(scroll);
    if overflow {
        let make_arrow = |left: bool| -> El {
            let key_owned = key.clone();
            let page = viewport_w + crate::state::library::CARD_GAP;
            el().key(format!("{key}-{}", if left { "prev" } else { "next" }))
                .role("button")
                .label(if left { "Previous" } else { "Next" }.to_owned())
                .help(if left { "Previous" } else { "Next" }.to_owned())
                .focusable(true)
                .absolute(if left { 0.0 } else { (viewport_w - 40.0).max(0.0) }, ((card_h - crate::state::library::CARD_TEXT_H - 40.0) / 2.0).max(0.0))
                .size(40.0, 40.0)
                .radius(20.0)
                .fill(t.card.alpha(0.92))
                .border(1.0, t.card_border)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .group_opacity(0.0, 1.0)
                .center()
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    let current = s.scroll_values(&key_owned)[0];
                    let target = if left {
                        (current - page).max(0.0)
                    } else {
                        current + page
                    };
                    tx.scroll_to(&key_owned, target, 0.0);
                })
                .child(icon_text(if left { glyphs::CHEVRON_LEFT } else { glyphs::CHEVRON_RIGHT }, 20.0, t.text))
        };
        stack = stack.child(make_arrow(true)).child(make_arrow(false));
    }
    stack
}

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
        .on_press(move |s: &mut State| s.library_source = source)
        .child(inner)
}

/// Floating frosted-glass library bar: the approved runebooru-style
/// deviation from the solid Flutter header block. It is pinned over
/// the Library body with 20 pt side margins and 12 pt top margin;
/// content scroll areas carry the matching top inset so the first row
/// sits clear at rest and scrolls beneath the glass.
pub(crate) const LIBRARY_BAR_BLUR_SIGMA: f32 = 16.0;
pub(crate) const LIBRARY_BAR_FILL_ALPHA: f32 = 0.62;
const LIBRARY_BAR_RADIUS: f32 = 20.0;
const LIBRARY_BAR_PAD_X: f32 = 12.0;
const LIBRARY_BAR_PAD_Y: f32 = 10.0;
const LIBRARY_BAR_ROW_GAP: f32 = 8.0;
const LIBRARY_BAR_FROST_SATURATION: f32 = 0.75;
const LIBRARY_BAR_FROST_BRIGHTNESS: f32 = 0.9;

fn library_bar_frost() -> rune::BackdropBlur {
    rune::BackdropBlur::new(LIBRARY_BAR_BLUR_SIGMA)
        .saturate(LIBRARY_BAR_FROST_SATURATION)
        .brightness(LIBRARY_BAR_FROST_BRIGHTNESS)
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

/// Row one of the glass bar: source segment + (Jellyfin) library chips.
fn library_header_row(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    show_labels: bool,
) -> El {
    let mut header = row()
        .key("library-header")
        .w_full()
        .h(40.0)
        .gap(12.0)
        .items_center()
        .child(library_source_segment(s, t, dark, show_labels));
    if s.library_source == LibrarySource::Jellyfin {
        header = header.child(el().grow(1.0).min_w(0.0).child(library_header_chips(s, t, dark)));
    }
    header
}

/// Jellyfin server selector + search + refresh row, inside the glass bar.
fn library_browser_header_row(s: &State, t: &tok::Theme) -> El {
    let (server_label, expired, has_account, offline) = jellyfin_server_info(s);
    let dot = if expired {
        Color { r: 0.95, g: 0.4, b: 0.4, a: 1.0 }
    } else if offline {
        Color { r: 0.95, g: 0.6, b: 0.2, a: 1.0 }
    } else {
        Color { r: 0.3, g: 0.85, b: 0.5, a: 1.0 }
    };
    row()
        .key("library-browser-header")
        .w_full()
        .h(36.0)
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
                .hover(ix::HOVER)
                .on_any_press(|s: &mut State, _b, p, _tx: &mut Tx| crate::view::menu::note_anchor(s, p))
                .on_press(|s: &mut State, _tx: &mut Tx| {
                    let (x, y) = s.menu_anchor;
                    s.open_context_menu(x, y, crate::state::menu::MenuKind::Servers);
                })
                .child(
                    row().gap(7.0).items_center()
                        .child(el().key("library-server-dot").size(8.0, 8.0).radius(4.0).fill(if has_account { dot } else { t.text_secondary }).a11y_hidden())
                        .child(text(if server_label.is_empty() { "No server".to_owned() } else { server_label.clone() }).key("library-server-name").font(type_::LABEL).color(t.text))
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
                            .on_press(|s: &mut State| s.clear_library_search())
                            .child(icon_text(glyphs::CLOSE, 15.0, t.text_secondary))
                    }),
            ),
        )
        .child(
            el().key("library-refresh")
                .role("button")
                .label("Refresh".to_owned())
                .help("Refresh".to_owned())
                .focusable(true)
                .px(9.0)
                .py(7.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State| s.refresh_library())
                .child(icon_text(glyphs::REFRESH, 16.0, t.text)),
        )
}

fn floating_library_bar(s: &State, t: &tok::Theme, dark: bool, pane_w: f32) -> El {
    let jellyfin = s.library_source == LibrarySource::Jellyfin;
    let show_labels = pane_w >= 620.0;
    let height = if jellyfin {
        lib_vis::BAR_HEIGHT_JELLYFIN
    } else {
        lib_vis::BAR_HEIGHT_SIMPLE
    };
    let mut bar = col()
        .key("library-floating-bar")
        .pin(
            Some(lib_vis::LIBRARY_PAD_X),
            Some(lib_vis::BAR_TOP_MARGIN),
            Some(lib_vis::LIBRARY_PAD_X),
            None,
        )
        .h(height)
        .px(LIBRARY_BAR_PAD_X)
        .py(LIBRARY_BAR_PAD_Y)
        .gap(LIBRARY_BAR_ROW_GAP)
        .radius(LIBRARY_BAR_RADIUS)
        .backdrop_blur(library_bar_frost())
        .fill(t.card.alpha(LIBRARY_BAR_FILL_ALPHA))
        .border(1.0, t.card_border.alpha(0.65))
        .shadow(2.0, 14.0, Color::BLACK.alpha(0.35))
        .child(library_header_row(s, t, dark, show_labels));
    if jellyfin {
        bar = bar.child(library_browser_header_row(s, t));
    }
    bar
}

fn jellyfin_server_info(s: &State) -> (String, bool, bool, bool) {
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
    (server_label, expired, has_account, s.library_offline_error.is_some())
}

/// The Library tab body: source segmented control (Jellyfin / Link /
/// Files), the floating glass bar with the Jellyfin browser controls,
/// home rows (Continue + Latest), search results, the Link tab, and
/// the Files tab.
pub(crate) fn library_view(s: &State, dark: bool, body_w: f32) -> El {
    let t = theme(dark);
    // The details dock is inside the shell body row beside the tab
    // body: subtract it here once (same width rule as view/mod.rs) so
    // every card/grid geometry below uses the actual pane width
    // instead of the window width.
    let dock = if s.details.is_some()
        && s.library_source == LibrarySource::Jellyfin
        && body_w >= 1000.0
    {
        400.0
    } else {
        0.0
    };
    let pane_w = (body_w - dock).max(1.0);
    let body_el = match s.library_source {
        LibrarySource::Jellyfin => jellyfin_body(s, &t, dark, pane_w),
        LibrarySource::Link => link_body(s, &t, dark, pane_w),
        LibrarySource::Files => files_body(s, &t, dark, pane_w),
    };
    let mut root = col()
        .key("library-screen")
        .w_full()
        .h_full()
        .fill(t.bg)
        .child(body_el)
        .child(floating_library_bar(s, &t, dark, pane_w));
    if s.library_source == LibrarySource::Files {
        root = root.child(super::identification::dialogs(s, &t, dark));
    }
    root
}

/// One way in on the welcome band (Dart `WayCard`, welcome.dart):
/// a tinted icon tile, title and caption; the primary way is
/// filled. Hover scales to 1.015 (paint-only hover_scale).
fn way_card(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    key: &'static str,
    glyph: &'static str,
    title: &str,
    caption: &str,
    primary_card: bool,
    press: fn(&mut State, &mut Tx),
) -> El {
    let prim = primary(dark);
    let _ = s;
    el().key(key)
        .role("button")
        .label(title.to_owned())
        .help(title.to_owned())
        .focusable(true)
        .w_full()
        .padding(12.0)
        .pr(14.0)
        .radius(14.0)
        .fill(if primary_card { prim } else { t.control_track })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .hover_motion(crate::view::ease_tween(0.32), crate::view::ease_tween(0.32))
        .hover_scale(1.015)
        .on_press(press)
        .child(
            row().w_full().gap(12.0).items_start()
                .child(
                    el().size(36.0, 36.0)
                        .radius(10.0)
                        .fill(if primary_card { Color::WHITE.alpha(0.18) } else { prim.alpha(0.14) })
                        .center()
                        .child(icon_text(glyph, 20.0, if primary_card { Color::WHITE } else { prim })),
                )
                .child(
                    col().grow(1.0).min_w(0.0).gap(2.0)
                        .child(text(title.to_owned()).w_full().truncate().font(TextStyle::new(13.0, 700.0)).color(if primary_card { Color::WHITE } else { t.text }))
                        .child(
                            text(caption.to_owned())
                                .w_full()
                                .wrap()
                                .max_lines(2)
                                .font(TextStyle::new(12.0, 400.0).lh(15.6))
                                .color(if primary_card { Color::WHITE.alpha(0.72) } else { t.text_secondary }),
                        ),
                ),
        )
}

/// The first-run welcome band (Dart `WelcomeBand`, welcome.dart):
/// the app name + tagline + three ways in (Join a friend first).
/// Wide windows put the ways beside the name (>=980); narrower
/// stacks them under (row >=520, else a column).
fn welcome_band(s: &State, t: &tok::Theme, dark: bool, pane_w: f32, top_inset: f32) -> El {
    let prim = primary(dark);
    let hero = row().gap(14.0).items_center()
        .child(
            el().key("welcome-icon")
                .size(52.0, 52.0)
                .radius(14.0)
                .fill(prim.alpha(0.18))
                .center()
                .child(icon_text(glyphs::PLAY, 26.0, prim)),
        )
        .child(
            col().gap(2.0)
                .child(text("Starsync").key("welcome-name").font(TextStyle::new(20.0, 700.0).lh(22.0)).color(t.text))
                .child(text("Watch together, in sync").font(type_::BODY).color(t.text_secondary))
                .child(
                    el().key("welcome-dismiss")
                        .role("button")
                        .label("Don't show again".to_owned())
                        .help("Don't show again".to_owned())
                        .focusable(true)
                        .py(2.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(|s: &mut State| s.settings.dismiss_welcome())
                        .child(text("Don't show again").font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
                ),
        );
    let ways = [
        way_card(s, t, dark, "way-join", glyphs::LOG_IN, "Join a friend", "Got an invite from a friend? Join with it. Nothing to set up.", true, |s: &mut State, _tx: &mut Tx| {
            s.open_join_popover();
        }),
        way_card(s, t, dark, "way-invite", glyphs::USER_PLUS, "Invite friends", "You have the video. Copy an invite; friends join you and watch it with you.", false, |s: &mut State, tx: &mut Tx| {
            s.invite_pressed(tx);
        }),
        way_card(s, t, dark, "way-watch", glyphs::USER, "Watch on your own", "Just you: play anything below. Invite friends any time.", false, |s: &mut State, _tx: &mut Tx| {
            s.library_source = crate::state::LibrarySource::Files;
        }),
    ];
    let inner_w = (pane_w - 2.0 * lib_vis::LIBRARY_PAD_X).max(1.0);
    let content = if inner_w >= 940.0 {
        row().w_full().gap(20.0).items_start()
            .child(row().w(280.0).child(hero))
            .child(
                row().grow(1.0).gap(10.0).items_start()
                    .child(el().grow(1.0).child(ways[0].clone()))
                    .child(el().grow(1.0).child(ways[1].clone()))
                    .child(el().grow(1.0).child(ways[2].clone())),
            )
    } else if inner_w >= 520.0 {
        col().w_full().gap(12.0)
            .child(hero)
            .child(
                row().w_full().gap(10.0).items_start()
                    .child(el().grow(1.0).child(ways[0].clone()))
                    .child(el().grow(1.0).child(ways[1].clone()))
                    .child(el().grow(1.0).child(ways[2].clone())),
            )
    } else {
        col().w_full().gap(8.0)
            .child(hero)
            .child(ways[0].clone())
            .child(ways[1].clone())
            .child(ways[2].clone())
    };
    // `ways` elements moved above in the wide branches; silence the
    // unused tail in the narrow-column branch by construction.
    let _ = &ways;
    row().key("welcome-band").w_full().px(lib_vis::LIBRARY_PAD_X)
        .pt(if top_inset > 0.0 { top_inset } else { 16.0 }).child(
        el().w_full()
            .padding(14.0)
            .radius(18.0)
            .fill(prim.alpha(0.08))
            .border(1.0, t.separator.alpha(0.4))
            .child(content),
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
        return el().key("library-header-chips-empty").h(40.0);
    }
    let views: Vec<JellyfinItem> = s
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
        .h(40.0)
        .gap(8.0)
        .items_center()
        .scroll_x()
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
            with_row_drag(el().key(format!("library-{}", view.id))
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
                .on_press(move |s: &mut State| {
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
            "library-header-chips",
        ));
    }
    chips
}

/// No server linked: what plays with nothing set up (Files, Link),
/// then Jellyfin as an optional extra whose sign-in opens in place
/// (Dart `NoJellyfinPanel`, welcome.dart:215-350).
fn no_jellyfin_panel(s: &State, t: &tok::Theme, dark: bool, pane_w: f32, top_inset: f32) -> El {
    let prim = primary(dark);
    let files_card = way_card(
        s, t, dark, "no-jf-files", glyphs::FOLDER, "Files",
        "Videos on this computer. Drop a file or folder anywhere.",
        false,
        |s: &mut State, _tx: &mut Tx| s.library_source = LibrarySource::Files,
    );
    let link_card = way_card(
        s, t, dark, "no-jf-link", glyphs::LINK, "Link",
        "YouTube, X, or any video address. Ctrl+V anywhere.",
        false,
        |s: &mut State, _tx: &mut Tx| s.library_source = LibrarySource::Link,
    );
    let cards = if pane_w - 2.0 * lib_vis::LIBRARY_PAD_X < 460.0 {
        col().w_full().gap(8.0).child(files_card).child(link_card)
    } else {
        row().w_full().gap(10.0).items_start()
            .child(el().grow(1.0).child(files_card))
            .child(el().grow(1.0).child(link_card))
    };
    let mut optional = col()
        .key("jellyfin-optional")
        .w_full()
        .padding(16.0)
        .gap(10.0)
        .radius(14.0)
        .fill(t.control_track)
        .border(1.0, t.control_track.alpha(0.5))
        .child(
            row().w_full().gap(12.0).items_start()
                .child(icon_text(glyphs::SERVER, 22.0, t.text_secondary))
                .child(
                    col().grow(1.0).min_w(0.0).gap(3.0)
                        .child(
                            row().gap(8.0).items_center()
                                .child(text("Jellyfin").font(TextStyle::new(14.0, 600.0)).color(t.text))
                                .child(
                                    el().px(7.0).py(1.0).radius(6.0).fill(t.bg)
                                        .child(text("optional").font(TextStyle::new(11.0, 400.0)).color(t.text_secondary)),
                                ),
                        )
                        .child(
                            text("Only if you have a Jellyfin server: browse it here, with progress and next episodes. Joining a friend never needs it.")
                                .w_full().wrap().font(TextStyle::new(12.0, 400.0)).color(t.text_secondary),
                        ),
                ),
        );
    if !s.library_jf_signin_open {
        optional = optional.child(
            row().w_full().justify_end().child(
                el().key("jellyfin-link")
                    .role("button")
                    .label("Link a server".to_owned())
                    .help("Link a server".to_owned())
                    .focusable(true)
                    .px(10.0)
                    .py(6.0)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_press(|s: &mut State| {
                        s.library_jf_signin_open = true;
                        s.open_jf_add();
                    })
                    .child(text("Link a server").font(type_::LABEL).color(prim)),
            ),
        );
    } else {
        optional = optional.child(
            col().w_full().pt(4.0).child(crate::view::settings_party::jf_flow_view(s, t, dark)),
        );
    }
    col()
        .key("no-jellyfin-panel")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(lib_vis::LIBRARY_PAD_X)
        .pt(top_inset.max(4.0))
        .pb(lib_vis::LIBRARY_PAD_BOTTOM)
        .gap(10.0)
        .child(
            col().w_full().max_w(640.0).gap(10.0)
                .child(text("Pick something to watch").font(TextStyle::new(16.0, 500.0)).color(t.text))
                .child(text("No account needed: these work for everyone.").font(type_::BODY).color(t.text_secondary))
                .child(cards)
                .child(optional),
        )
}

fn jellyfin_body(s: &State, t: &tok::Theme, dark: bool, pane_w: f32) -> El {
    let account_id = s.library_account_id();
    let has_account = account_id.is_some() || s.library_fake.is_some();
    let (server_label, expired, _, _) = jellyfin_server_info(s);
    let offline_error = if expired { None } else { s.library_offline_error.clone() };
    let mut body = col().key("library-jellyfin").w_full().min_h(0.0).grow(1.0);
    // Content top inset matches the floating bar space so the first
    // row is clear at rest; when the status banner is visible it owns
    // the inset instead and the content starts right beneath it.
    let mut content_top = lib_vis::JELLYFIN_TOP_INSET;
    if has_account && (expired || offline_error.is_some()) {
        let (glyph, text_line, action_label) = if expired {
            (
                glyphs::LOCK,
                format!("Sign-in to {server_label} expired. Reconnect to keep browsing."),
                "Reconnect",
            )
        } else {
            (
                glyphs::CLOUD_OFF,
                format!("Can't reach {server_label}: {}", offline_error.unwrap_or_default()),
                "Retry",
            )
        };
        let fill = if expired {
            Color { r: 0.85, g: 0.35, b: 0.35, a: 0.35 }
        } else {
            Color { r: 0.9, g: 0.5, b: 0.1, a: 0.35 }
        };
        body = body.child(
            row().key("jf-status-banner").w_full().px(lib_vis::LIBRARY_PAD_X).pt(lib_vis::JELLYFIN_TOP_INSET).pb(8.0).child(
                row().w_full().px(12.0).py(6.0).radius(8.0).gap(8.0).items_center().fill(fill)
                    .child(icon_text(glyph, 18.0, t.text))
                    .child(text(text_line).key("jf-status-text").grow(1.0).min_w(0.0).wrap().font(type_::BODY).color(t.text))
                    .child(
                        el().key("jf-status-action")
                            .role("button")
                            .label(action_label.to_owned())
                            .help(action_label.to_owned())
                            .focusable(true)
                            .px(12.0)
                            .py(6.0)
                            .radius(8.0)
                            .fill(t.control_track)
                            .cursor(rune::Cursor::Pointer)
                            .hover(ix::HOVER)
                            .on_press(move |s: &mut State| {
                                if expired {
                                    s.reconnect_library_account();
                                } else {
                                    s.refresh_library();
                                }
                            })
                            .child(text(action_label).font(type_::LABEL).color(t.text)),
                    ),
            ),
        );
        content_top = 0.0;
    }

    if s.library_search_term.is_some() {
        body = body.child(search_results(s, t, dark, pane_w, content_top));
        return body;
    }

    if s.browse_page().is_some() {
        return body.child(browse_page_view(s, t, dark, pane_w, content_top));
    }
    if s.series_page().is_some() {
        return body.child(series_page_view(s, t, dark, pane_w, content_top));
    }

    // First-run welcome band (Dart `WelcomeBand`, welcome.dart):
    // no account, no recents, not dismissed — the three ways in.
    let welcome_shown = !s.settings.welcome_dismissed && !has_account && s.settings.recents.is_empty();
    if welcome_shown {
        body = body.child(welcome_band(s, t, dark, pane_w, content_top));
    }

    if !has_account {
        let panel_top = if welcome_shown { 4.0 } else { content_top };
        body = body.child(no_jellyfin_panel(s, t, dark, pane_w, panel_top));
        return body;
    }

    if let Some(error) = &s.home_error {
        if s.home.is_none() {
            body = body.child(
                col().key("library-error").w_full().grow(1.0).pt(content_top).center().gap(8.0)
                    .child(text(error.clone()).font(type_::BODY).color(t.text))
                    .child(
                        el().key("library-retry")
                            .role("button")
                            .label("Retry".to_owned())
                            .help("Retry".to_owned())
                            .focusable(true)
                            .px(12.0)
                            .py(7.0)
                            .radius(8.0)
                            .fill(t.control_track)
                            .cursor(rune::Cursor::Pointer)
                            .hover(ix::HOVER)
                            .on_press(|s: &mut State| s.refresh_library())
                            .child(text("Retry").font(type_::LABEL).color(t.text)),
                    ),
            );
            return body;
        }
    }

    let Some(home) = &s.home else {
        return body.child(
            col().key("library-loading").w_full().grow(1.0).pt(content_top).center()
                .child(text("Loading your libraries…").key("library-loading-text").font(type_::BODY).color(t.text_secondary)),
        );
    };

    let top_inset = content_top;
    let server_id = s.home_server.clone().unwrap_or_else(|| account_id.clone().unwrap_or_default());
    let mut rows = col().key("library-rows").w_full().gap(4.0).px(lib_vis::LIBRARY_PAD_X).pt(top_inset).pb(lib_vis::LIBRARY_PAD_BOTTOM);

    // Mount virtualization (same ranges as poster fetching in
    // `request_posters`): row blocks outside the tracked page
    // viewport (+overscan) collapse to a height spacer; cards
    // outside their row's tracked horizontal viewport are
    // replaced by width spacers so the scroll extent is exact.
    // Unknown viewport (first layout) mounts everything.
    let page = s.scroll_values("");
    let row_viewport_w = (pane_w - 2.0 * lib_vis::LIBRARY_PAD_X).max(180.0);
    let mut y = top_inset;

    // Dart passes libraryStrip:false on the Library tab (the header
    // chips replace the home strip, library_tab.dart:264); only the
    // no-video-libraries message stays on Home.
    if home.views.is_empty() {
        rows = rows.child(
            text("No video libraries on this server for your user.")
                .key("library-no-libraries")
                .font(type_::BODY)
                .color(t.text_secondary),
        );
        y += 40.0;
    }

    let continue_items = s.continue_items();
    if !continue_items.is_empty() {
        let total = lib_vis::row_block_total_h(true);
        if lib_vis::block_intersects(y, total, page[1], page[3]) {
            let (start, end) = lib_vis::visible_card_range(continue_items.len(), 260.0, s.scroll_values("row-continue-cards"));
            let mut cards = row().key("row-continue-cards").gap(12.0)
                .on_scroll_offset(scroll_writer(s, "row-continue-cards"));
            if start > 0 {
                cards = cards.child(el().w(start as f32 * 272.0 - lib_vis::CARD_GAP).h(1.0).a11y_hidden());
            }
            for item in &continue_items[start..end] {
                cards = cards.child(with_row_drag(
                    card_el(s, t, dark, item, item, None, true, &server_id),
                    "row-continue-cards",
                ));
            }
            if end < continue_items.len() {
                cards = cards.child(el().w((continue_items.len() - end) as f32 * 272.0 - lib_vis::CARD_GAP).h(1.0).a11y_hidden());
            }
            let scroll = drag_scroll_row(cards.w_full().min_w(0.0), "row-continue-cards");
            let row_el = paged_horizontal_row(
                s, t, "row-continue-cards".to_owned(), scroll,
                lib_vis::card_block_h(true), continue_items.len(), 260.0,
                row_viewport_w,
            );
            rows = rows
                .child(row().h(lib_vis::ROW_HEADLINE_H).items_center().child(headline(t, "Continue", "row-continue-title")))
                .child(row_el)
                .child(el().h(16.0).a11y_hidden());
        } else {
            rows = rows.child(el().h(total).a11y_hidden());
        }
        y += lib_vis::row_block_stride_h(true);
    }

    for (view_id, view_name, items) in home.latest.iter() {
        let cards_list = crate::state::library::latest_cards(items, s.settings.hide_re_releases);
        if cards_list.is_empty() {
            continue;
        }
        let thumb = home.views.iter().find(|v| &v.id == view_id).is_some_and(|v| v.collection_type.as_deref() == Some("homevideos"));
        let total = lib_vis::row_block_total_h(thumb);
        if lib_vis::block_intersects(y, total, page[1], page[3]) {
            let row_key = format!("row-latest-{view_id}-cards");
            let card_w = if thumb { 260.0 } else { 150.0 };
            let pitch = card_w + lib_vis::CARD_GAP;
            let (start, end) = lib_vis::visible_card_range(cards_list.len(), card_w, s.scroll_values(&row_key));
            let mut cards = row().key(row_key.clone()).gap(12.0)
                .on_scroll_offset(scroll_writer(s, &row_key));
            if start > 0 {
                cards = cards.child(el().w(start as f32 * pitch - lib_vis::CARD_GAP).h(1.0).a11y_hidden());
            }
            for card in &cards_list[start..end] {
                cards = cards.child(with_row_drag(
                    card_el(s, t, dark, &card.item, &card.display, Some(card.subtitle.clone()), thumb, &server_id),
                    &row_key,
                ));
            }
            if end < cards_list.len() {
                cards = cards.child(el().w((cards_list.len() - end) as f32 * pitch - lib_vis::CARD_GAP).h(1.0).a11y_hidden());
            }
            // Headline + trailing (home_page.dart:179-202): "Show all"
            // opens the library newest-first; the ⋮ menu's checked
            // "Hide re-releases in Latest" item is a toggle button
            // here (pin popup_menu is a no-op on Linux — the same
            // setting, its on-state shown by fill + check).
            let hide = s.settings.hide_re_releases;
            let view_item = home.views.iter().find(|v| &v.id == view_id).cloned();
            let mut head = row().key(format!("row-latest-{view_id}-head")).w_full()
                .h(lib_vis::ROW_HEADLINE_H).items_center()
                .child(headline(t, &format!("Latest in {view_name}"), &format!("row-latest-{view_id}-title")))
                .child(el().grow(1.0).a11y_hidden());
            if let Some(view_item) = view_item {
                head = head.child(
                    el().key(format!("show-all-{view_id}"))
                        .role("button")
                        .label("Show all".to_owned())
                        .focusable(true)
                        .px(8.0)
                        .py(4.0)
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(move |s: &mut State| s.push_library(view_item.clone(), Some("added")))
                        .child(text("Show all").font(type_::LABEL).color(primary(dark))),
                );
            }
            head = head.child(
                el().key(format!("hide-rereleases-{view_id}"))
                    .role("button")
                    .label("Hide re-releases in Latest".to_owned())
                    .help("Hide re-releases in Latest".to_owned())
                    .focusable(true)
                    .a11y_selected(hide)
                    .px(8.0)
                    .py(4.0)
                    .gap(5.0)
                    .radius(8.0)
                    .fill(if hide { primary(dark).alpha(0.22) } else { Color::TRANSPARENT })
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_press(|s: &mut State| {
                        let on = !s.settings.hide_re_releases;
                        s.settings.set_hide_re_releases(on);
                    })
                    .child(row().gap(5.0).items_center()
                        .child(icon_text(glyphs::CHECK, 13.0, if hide { primary(dark) } else { t.text_secondary }))
                        .child(text("Hide re-releases").font(TextStyle::new(11.0, 400.0)).color(if hide { primary(dark) } else { t.text_secondary }))),
            );
            let scroll = drag_scroll_row(cards.w_full().min_w(0.0), &row_key);
            let row_el = paged_horizontal_row(
                s, t, row_key.clone(), scroll,
                lib_vis::card_block_h(thumb), cards_list.len(), card_w,
                row_viewport_w,
            );
            rows = rows
                .child(head)
                .child(row_el)
                .child(el().h(16.0).a11y_hidden());
        } else {
            rows = rows.child(el().h(total).a11y_hidden());
        }
        y += lib_vis::row_block_stride_h(thumb);
    }

    if continue_items.is_empty() && home.latest.iter().all(|(_, _, i)| i.is_empty()) {
        rows = rows.child(
            text("Nothing here yet — press Play on something in a room, or browse a library above.").font(type_::BODY).color(t.text_secondary),
        );
    }

    // Bounded viewport (grow + min_h(0) chain — see settings.rs),
    // tracked for fetch/mount virtualization.
    body.child(rows.grow(1.0).min_h(0.0).scroll(ScrollSpec { stick_bottom: false }).on_scroll_offset(scroll_writer(s, "")))
}

/// Back button + breadcrumbs (browser.dart `_header`): the stack's
/// labels from Home to the open page; a crumb pops back to it.
fn browse_crumbs(s: &State, t: &tok::Theme) -> El {
    let prim_ok = t.text_secondary;
    let mut crumbs = row().key("library-crumbs").w_full().gap(2.0).items_center();
    for (i, route) in s.browse_stack.iter().enumerate() {
        let last = i + 1 == s.browse_stack.len();
        if i > 0 {
            crumbs = crumbs.child(icon_text(glyphs::CHEVRON_RIGHT, 14.0, prim_ok));
        }
        let label = route.label();
        if last {
            crumbs = crumbs.child(
                text(label).key(format!("crumb-{i}"))
                    .font(TextStyle::new(13.0, 600.0))
                    .color(t.text),
            );
        } else {
            crumbs = crumbs.child(
                el().key(format!("crumb-{i}"))
                    .role("button")
                    .label(label.clone())
                    .focusable(true)
                    .px(4.0)
                    .py(2.0)
                    .radius(6.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_press(move |s: &mut State| s.browse_pop_to(i))
                    .child(text(label).font(TextStyle::new(13.0, 400.0)).color(prim_ok)),
            );
        }
    }
    row().key("library-back-row").w_full().gap(4.0).items_center().pb(8.0)
        .child(
            el().key("library-back")
                .role("button")
                .label("Back (Esc)".to_owned())
                .help("Back (Esc)".to_owned())
                .focusable(true)
                .px(7.0)
                .py(5.0)
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State| {
                    s.browse_back();
                })
                .child(icon_text(glyphs::ARROW_LEFT, 18.0, t.text)),
        )
        .child(crumbs)
}

/// One library page (library_page.dart): title + count, the sort
/// button (press cycles — Dart's sort MenuAnchor has no pin popup on
/// Linux, the server-cycle precedent), the direction/shuffle icon
/// button, Unwatched/Favorites filter chips, then the card grid
/// (100-item pages; skeleton cells for the unloaded tail; rows
/// virtualized like the home rows).
fn browse_page_view(s: &State, t: &tok::Theme, dark: bool, pane_w: f32, top_inset: f32) -> El {
    use crate::state::library::{BrowseRoute, LibrarySort, card_block_h};
    let prim = primary(dark);
    let page = match s.browse_page() {
        Some(p) => p,
        None => return el().key("library-browse-empty").a11y_hidden(),
    };
    let _ = BrowseRoute::Home;
    let thumb = page.folder.collection_type.as_deref() == Some("homevideos");
    let server_id = s.home_server.clone().unwrap_or_else(|| s.library_account_id().unwrap_or_default());

    let mut toolbar = row().key("library-toolbar").w_full().gap(8.0).items_center().flex_wrap()
        .child(text(page.folder.name.clone()).key("library-title").font(TextStyle::new(20.0, 600.0)).color(t.text));
    if let Some(total) = page.total {
        toolbar = toolbar.child(
            text(format!("{total} {}", if total == 1 { "item" } else { "items" }))
                .key("library-count")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }
    let sort_tip = format!("Sort: {}", page.sort.label());
    toolbar = toolbar
        .child(
            el().key("library-sort")
                .role("button")
                .label(sort_tip.clone())
                .help(sort_tip)
                .focusable(true)
                .px(10.0)
                .py(6.0)
                .gap(6.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State| s.cycle_browse_sort())
                .child(row().gap(6.0).items_center()
                    .child(icon_text(glyphs::SORT, 15.0, t.text))
                    .child(text(page.sort.label().to_owned()).font(type_::LABEL).color(t.text))),
        );
    let (dir_glyph, dir_label) = if page.sort == LibrarySort::Random {
        (glyphs::SHUFFLE, "Shuffle again")
    } else if page.descending {
        (glyphs::ARROW_DOWN, "Descending")
    } else {
        (glyphs::ARROW_UP, "Ascending")
    };
    toolbar = toolbar
        .child(
            el().key("library-direction")
                .role("button")
                .label(dir_label.to_owned())
                .help(dir_label.to_owned())
                .focusable(true)
                .px(8.0)
                .py(6.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State| s.toggle_browse_direction())
                .child(icon_text(dir_glyph, 16.0, t.text)),
        )
        .child(filter_chip(t, dark, "filter-unplayed", "Unwatched", page.unplayed, |s: &mut State| {
            let on = !s.browse_page().map(|p| p.unplayed).unwrap_or(false);
            s.set_browse_unplayed(on);
        }))
        .child(filter_chip(t, dark, "filter-favorites", "Favorites", page.favorites, |s: &mut State| {
            let on = !s.browse_page().map(|p| p.favorites).unwrap_or(false);
            s.set_browse_favorites(on);
        }));

    let mut body = col().key("library-browse").w_full().min_h(0.0).grow(1.0)
        .px(lib_vis::LIBRARY_PAD_X).pt(top_inset)
        .child(browse_crumbs(s, t))
        .child(toolbar)
        .child(el().h(12.0).a11y_hidden());

    if page.error.is_some() && page.items.is_empty() {
        let error = page.error.clone().unwrap_or_default();
        body = body.child(
            row().key("browse-error").w_full().gap(8.0).items_center()
                .child(icon_text(glyphs::CLOUD_OFF, 16.0, Color { r: 0.9, g: 0.4, b: 0.4, a: 1.0 }))
                .child(text(error).key("browse-error-text").grow(1.0).min_w(0.0).truncate().font(type_::LABEL).color(t.text_secondary))
                .child(
                    el().key("browse-retry")
                        .role("button")
                        .label("Retry".to_owned())
                        .help("Retry".to_owned())
                        .focusable(true)
                        .px(10.0)
                        .py(5.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(|s: &mut State| s.retry_browse_page())
                        .child(text("Retry").font(type_::LABEL).color(prim)),
                ),
        );
        return body;
    }
    if page.total == Some(0) {
        return body.child(
            col().key("browse-empty").w_full().grow(1.0).center()
                .child(text("Nothing here").font(type_::BODY).color(t.text_secondary)),
        );
    }
    if page.items.is_empty() && page.loading {
        return body.child(
            col().key("browse-loading").w_full().grow(1.0).center()
                .child(text("Loading…").font(type_::BODY).color(t.text_secondary)),
        );
    }

    // Card grid: columns fit the width like Dart's CardGridDelegate
    // (fitColumns over the shape's min width); cards keep the fixed
    // poster/thumb sizes of the home rows (the search grid's interim
    // pattern). Rows virtualize on the tracked scroll cell; cells
    // past the loaded edge are skeletons spanning the total count.
    let content_w = (pane_w - 2.0 * lib_vis::LIBRARY_PAD_X).max(180.0);
    let (card_w, card_h) = if thumb { (260.0f32, 146.0f32) } else { (150.0, 225.0) };
    let cols = (((content_w + lib_vis::CARD_GAP) / (card_w + lib_vis::CARD_GAP)).floor() as i64).max(1) as usize;
    let pitch = card_block_h(thumb) + lib_vis::CARD_GAP;
    let total = page.total.unwrap_or(page.items.len() as i64).max(0) as usize;
    let shown_rows = total.div_ceil(cols.max(1));
    let loaded_rows = page.items.len().div_ceil(cols.max(1));
    let cell_key = format!("browse:{}", page.folder.id);
    let cell = s.scroll_values(&cell_key);
    let rows = shown_rows.max(loaded_rows);
    let range = lib_vis::grid_rows(rows, pitch, cell[1], cell[3]);
    let inner = windowed_rows(rows, pitch, range, |r| {
        let mut line = row().key(format!("browse-row-{r}")).w_full().gap(12.0);
        for c in 0..cols {
            let idx = r * cols + c;
            if idx < page.items.len() {
                let item = &page.items[idx];
                line = line.child(card_el(s, t, dark, item, item, None, thumb, &server_id));
            } else if idx < total {
                line = line.child(
                    col().key(format!("browse-skeleton-{}", idx)).w(card_w)
                        .child(
                            el().w(card_w).h(card_h).radius(8.0)
                                .fill(t.control_track.alpha(0.6))
                                .a11y_hidden(),
                        )
                        .child(el().h(crate::state::library::CARD_TEXT_H).a11y_hidden()),
                );
            }
        }
        line
    });
    // Scroll offsets update outside State. A moving content rect
    // schedules the view rebuild even when no poster finishes loading.
    let grid = col().key("browse-grid").w_full()
        .child(inner.key("browse-content").on_layout(|_: &mut State, _| {}));
    body = body.child(
        grid.grow(1.0).min_h(0.0).pb(lib_vis::LIBRARY_PAD_BOTTOM)
            .scroll(ScrollSpec { stick_bottom: false })
            .on_scroll_offset(scroll_writer(s, &cell_key)),
    );
    if let Some(error) = &page.error {
        body = body.child(
            row().key("browse-error-tail").w_full().gap(8.0).items_center().pt(8.0)
                .child(icon_text(glyphs::CLOUD_OFF, 16.0, Color { r: 0.9, g: 0.4, b: 0.4, a: 1.0 }))
                .child(text(error.clone()).grow(1.0).min_w(0.0).truncate().font(type_::LABEL).color(t.text_secondary))
                .child(
                    el().key("browse-retry-tail")
                        .role("button")
                        .label("Retry".to_owned())
                        .help("Retry".to_owned())
                        .focusable(true)
                        .px(10.0)
                        .py(5.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(|s: &mut State| s.retry_browse_page())
                        .child(text("Retry").font(type_::LABEL).color(prim)),
                ),
        );
    }
    body.child(el().h(24.0).a11y_hidden())
}

/// A toolbar FilterChip (Dart: label 12px, no checkmark; the files
/// chips' fill marks the selected state).
fn filter_chip(
    t: &tok::Theme,
    dark: bool,
    key: &str,
    label: &str,
    selected: bool,
    on_press: fn(&mut State),
) -> El {
    let prim = primary(dark);
    el().key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .a11y_selected(selected)
        .px(10.0)
        .py(5.0)
        .radius(16.0)
        .fill(if selected { prim.alpha(0.25) } else { t.control_track })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(on_press)
        .child(text(label.to_owned()).font(TextStyle::new(12.0, 400.0)).color(if selected { prim } else { t.text_secondary }))
}

/// The Jellyfin series page (Dart `JellyfinSeriesPage`,
/// series_page.dart): backdrop + logo header with meta, 3-line
/// expandable overview and the smart Next button + show actions;
/// season chips in a Wrap with the selected season's mark when
/// present; the season's episodes as dense 176x99 tiles in a grid
/// max-cross-axis 760 (113 high) with single-click target /
/// double-click put up.
fn series_page_view(s: &State, t: &tok::Theme, dark: bool, pane_w: f32, top_inset: f32) -> El {
    let Some(page) = s.series_page() else {
        return el().key("series-page-empty").a11y_hidden();
    };
    let prim = primary(dark);
    let content_w = (pane_w - 2.0 * lib_vis::LIBRARY_PAD_X).max(200.0);
    let scroll_key = format!("series:{}", page.series.id);
    let mut root = col()
        .key("series-page")
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .px(lib_vis::LIBRARY_PAD_X)
        .pt(top_inset)
        .scroll(ScrollSpec { stick_bottom: false })
        .on_scroll_offset(scroll_writer(s, &scroll_key));

    if page.loading && page.seasons.is_empty() && page.next.is_none() {
        return root.child(
            col().key("series-loading").w_full().pt(40.0).items_center()
                .child(icon_text(glyphs::LOADER, 20.0, t.text_secondary)),
        );
    }
    if let Some(error) = &page.error {
        return root.child(
            col().key("series-error").w_full().pt(16.0).gap(8.0)
                .child(text(error.clone()).font(type_::BODY).color(t.text_secondary))
                .child(
                    el().key("series-retry")
                        .role("button")
                        .label("Retry".to_owned())
                        .help("Retry".to_owned())
                        .focusable(true)
                        .px(10.0)
                        .py(5.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(|s: &mut State| s.retry_series_page())
                        .child(text("Retry").font(type_::LABEL).color(t.text)),
                ),
        );
    }

    let series = &page.series;
    let season_id = page.season_id.clone();
    let h = (content_w * 0.28).clamp(220.0, 380.0);

    // Header banner: backdrop, left-to-right gradient scrim, inner
    // scrollable content (logo/name, meta, 3-line overview, actions).
    let mut header = el()
        .key("series-header")
        .w_full()
        .h(h)
        .radius(12.0)
        .clip_rounded(12.0)
        .fill(t.control_track);
    let backdrop_url = s.series_backdrop_url(&page.server_id, series);
    if let Some(image) = backdrop_url.as_deref().and_then(|u| s.poster(u)) {
        header = header.child(
            el().absolute(0.0, 0.0).w_full().h_full()
                .pixels_fit(image.pixels(), SurfaceFit::Fill)
                .a11y_hidden(),
        );
    } else {
        header = header.child(
            el().absolute(0.0, 0.0).w_full().h_full().center().a11y_hidden()
                .child(icon_text(glyphs::TV, 28.0, t.text_secondary.alpha(0.35))),
        );
    }
    header = header.child(
        el().absolute(0.0, 0.0).w_full().h_full()
            .linear_gradient(
                std::f32::consts::FRAC_PI_2,
                [
                    (0.0, t.bg.alpha(0.96)),
                    (0.45, t.bg.alpha(0.75)),
                    (1.0, t.bg.alpha(0.10)),
                ],
            )
            .a11y_hidden(),
    );

    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(year) = series.production_year {
        meta_parts.push(year.to_string());
    }
    if let Some(rating) = &series.official_rating {
        meta_parts.push(rating.clone());
    }
    if let Some(rating) = series.community_rating {
        meta_parts.push(format!("★ {rating:.1}"));
    }
    if !page.seasons.is_empty() {
        meta_parts.push(format!(
            "{} {}",
            page.seasons.len(),
            if page.seasons.len() == 1 { "season" } else { "seasons" }
        ));
    }
    if let Some(eps) = series.recursive_item_count.filter(|n| *n > 0) {
        meta_parts.push(format!("{eps} episodes"));
    }
    if let Some(unwatched) = series.user_data.unplayed_item_count.filter(|n| *n > 0) {
        meta_parts.push(format!("{unwatched} unwatched"));
    }
    let meta = meta_parts.join(" · ");

    let next = page.next.as_ref();
    let next_label = match next {
        None => "All watched".to_owned(),
        Some(n) if n.user_data.is_resumable() => {
            format!("Resume {}", n.episode_label().unwrap_or_else(|| n.name.clone()))
        }
        Some(n) => {
            let label = format!("{} {}", n.episode_label().unwrap_or_default(), n.name);
            format!("Next up: {}", label.trim())
        }
    };
    let selected_next = next.is_some_and(|n| s.selected_item_id() == Some(n.id.as_str()));

    let mut inner = col().w_full().gap(8.0);
    let logo_url = s.series_logo_url(&page.server_id, series);
    if let Some(image) = logo_url.as_deref().and_then(|u| s.poster(u)) {
        inner = inner.child(
            el().key("series-logo").w(320.0).h(72.0)
                .child(el().w_full().h_full().pixels_fit(image.pixels(), SurfaceFit::Fit).a11y_hidden()),
        );
    } else if let Some(name) = (!series.name.is_empty()).then(|| series.name.clone()) {
        inner = inner.child(
            text(name).key("series-title").font(TextStyle::new(28.0, 400.0)).color(t.text),
        );
    }
    inner = inner.child(
        text(meta).key("series-meta").w_full().font(type_::BODY).color(t.text_secondary),
    );
    if let Some(overview) = &series.overview {
        let overview_el = el().key("series-overview-item")
            .on_press(|s: &mut State| s.toggle_series_overview())
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .child(
                text(overview.clone())
                    .key("series-overview")
                    .w_full()
                    .wrap()
                    .max_lines(if page.overview_more { 999 } else { 3 })
                    .font(type_::BODY)
                    .color(t.text),
            );
        inner = inner.child(overview_el);
    }
    let mut actions = row().w_full().gap(8.0).items_center().flex_wrap().pt(6.0);
    let mut next_btn = el().key("series-next")
        .role("button")
        .label(next_label.clone())
        .help(next_label.clone())
        .focusable(true)
        .px(14.0)
        .py(8.0)
        .radius(8.0);
    if next.is_some() {
        next_btn = next_btn
            .fill(prim)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_press(|s: &mut State| s.select_series_next())
            .child(
                row().gap(7.0).items_center()
                    .child(icon_text(if selected_next { glyphs::CHECK } else { glyphs::PLAY }, 16.0, Color::WHITE))
                    .child(text(next_label).key("series-next-label").font(type_::LABEL).color(Color::WHITE)),
            );
    } else {
        next_btn = next_btn
            .fill(t.control_track)
            .child(
                row().gap(7.0).items_center()
                    .child(icon_text(glyphs::PLAY, 16.0, t.text_secondary))
                    .child(text(next_label).key("series-next-label").font(type_::LABEL).color(t.text_secondary)),
            );
    }
    actions = actions.child(next_btn);
    let add_now = page.server_id.clone();
    actions = actions.child(
        el().key("series-add-queue")
            .role("button")
            .label("Add to queue".to_owned())
            .help("Add to queue")
            .focusable(true)
            .px(9.0)
            .py(8.0)
            .radius(8.0)
            .fill(t.control_track)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_press(move |s: &mut State, tx: &mut Tx| {
                let now = tx.clock();
                if let Err(e) = s.series_add_to_queue(now) {
                    s.show_toast_at(now, e);
                }
                let _ = &add_now;
            })
            .child(icon_text(glyphs::LIST_VIDEO, 16.0, t.text)),
    );
    let played = series.user_data.played;
    let series_mark_item = series.clone();
    let series_mark_server = page.server_id.clone();
    let mark_action = if played { crate::state::menu::JellyfinAction::MarkUnwatched } else { crate::state::menu::JellyfinAction::MarkWatched };
    actions = actions.child(
        el().key(if played { "series-mark-unwatched" } else { "series-mark-watched" })
            .role("button")
            .label(if played { "Mark show unwatched".to_owned() } else { "Mark show watched".to_owned() })
            .help(if played { "Mark show unwatched" } else { "Mark show watched" })
            .focusable(true)
            .px(9.0)
            .py(8.0)
            .radius(8.0)
            .fill(t.control_track)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_press(move |s: &mut State, tx: &mut Tx| {
                let now = tx.clock();
                s.run_jellyfin_action(&series_mark_server, &series_mark_item, mark_action, now, tx);
            })
            .child(icon_text(glyphs::CHECK, 16.0, t.text)),
    );
    let series_more_item = series.clone();
    let series_more_server = page.server_id.clone();
    actions = actions.child(
        el().key("series-more")
            .role("button")
            .label("More".to_owned())
            .help("More")
            .focusable(true)
            .px(9.0)
            .py(8.0)
            .radius(8.0)
            .fill(t.control_track)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_any_press(|s: &mut State, _b, p, _tx: &mut Tx| crate::view::menu::note_anchor(s, p))
            .on_press(move |s: &mut State, _tx: &mut Tx| {
                s.open_menu_at_last_anchor(crate::state::menu::MenuKind::Jellyfin {
                    server_id: series_more_server.clone(),
                    item: series_more_item.clone(),
                    details: false,
                });
            })
            .child(icon_text(glyphs::MORE_VERTICAL, 16.0, t.text)),
    );
    if s.series_in_continue() {
        actions = actions.child(
            el().key("series-remove-continue")
                .role("button")
                .label("Remove from Continue".to_owned())
                .help("Remove from Continue")
                .focusable(true)
                .px(9.0)
                .py(8.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State| s.series_remove_from_continue())
                .child(icon_text(glyphs::CIRCLE_MINUS, 16.0, t.text)),
        );
    }
    inner = inner.child(actions);
    header = header.child(
        el().absolute(0.0, 0.0).w_full().h_full().padding(24.0).child(
            col().w_full().h_full().max_w(720.0)
                .scroll(ScrollSpec { stick_bottom: false })
                .child(inner),
        ),
    );
    root = root.child(header);

    // Season chips (Wrap, spacing 8, run spacing 8) + selected
    // season's actions (series_page.dart:84-121).
    let mut seasons_row = row().key("series-seasons").w_full().gap(8.0).py(12.0).items_center().flex_wrap();
    for season in &page.seasons {
        let selected = season_id.as_deref() == Some(season.id.as_str());
        let sid = season.id.clone();
        let season_menu = season.clone();
        let season_server = page.server_id.clone();
        let mut chip = row().key(format!("season-{}", season.id))
            .role("button")
            .label(season.name.clone())
            .focusable(true)
            .a11y_selected(selected)
            .px(10.0)
            .py(5.0)
            .gap(5.0)
            .items_center()
            .radius(16.0)
            .fill(if selected { prim.alpha(0.25) } else { t.control_track })
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_press(move |s: &mut State| s.select_series_season(&sid))
            .on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
                s.open_jellyfin_menu_at(p.x, p.y, &season_server, season_menu.clone());
            });
        if let Some(n) = season.user_data.unplayed_item_count {
            chip = chip.help(format!("{n} unwatched"));
        }
        if season.user_data.played {
            chip = chip.child(icon_text(glyphs::CHECK, 14.0, if selected { prim } else { t.text_secondary }));
        }
        chip = chip.child(
            text(season.name.clone()).font(type_::LABEL).color(if selected { prim } else { t.text_secondary }),
        );
        seasons_row = seasons_row.child(chip);
    }
    if let Some(season) = season_id
        .as_deref()
        .and_then(|id| page.seasons.iter().find(|s| s.id == id))
        .cloned()
    {
        let season_played = season.user_data.played;
        let season_mark_item = season.clone();
        let season_mark_server = page.server_id.clone();
        let season_mark_action = if season_played {
            crate::state::menu::JellyfinAction::MarkUnwatched
        } else {
            crate::state::menu::JellyfinAction::MarkWatched
        };
        seasons_row = seasons_row.child(
            el().key(if season_played { "season-mark-unwatched" } else { "season-mark-watched" })
                .role("button")
                .label(if season_played { "Mark season unwatched".to_owned() } else { "Mark season watched".to_owned() })
                .help(if season_played { "Mark season unwatched" } else { "Mark season watched" })
                .focusable(true)
                .px(9.0)
                .py(6.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    let now = tx.clock();
                    s.run_jellyfin_action(&season_mark_server, &season_mark_item, season_mark_action, now, tx);
                })
                .child(icon_text(glyphs::CHECK, 15.0, t.text)),
        );
        let season_more_item = season.clone();
        let season_more_server = page.server_id.clone();
        seasons_row = seasons_row.child(
            el().key("season-more")
                .role("button")
                .label("More".to_owned())
                .help("More")
                .focusable(true)
                .px(9.0)
                .py(6.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_any_press(|s: &mut State, _b, p, _tx: &mut Tx| crate::view::menu::note_anchor(s, p))
                .on_press(move |s: &mut State, _tx: &mut Tx| {
                    s.open_menu_at_last_anchor(crate::state::menu::MenuKind::Jellyfin {
                        server_id: season_more_server.clone(),
                        item: season_more_item.clone(),
                        details: false,
                    });
                })
                .child(icon_text(glyphs::MORE_VERTICAL, 15.0, t.text)),
        );
    }
    root = root.child(seasons_row);

    // Episode list (Dart _EpisodeList): spinner / LoadError / No
    // episodes / SliverGrid maxCrossAxisExtent 760, mainAxisExtent 113.
    if page.episodes_loading && page.episodes.is_empty() {
        root = root.child(
            col().key("series-episodes-loading").w_full().py(32.0).items_center()
                .child(icon_text(glyphs::LOADER, 20.0, t.text_secondary)),
        );
    } else if let Some(error) = &page.episodes_error {
        root = root.child(
            row().key("series-episodes-error").w_full().gap(8.0).items_center().padding(16.0)
                .child(icon_text(glyphs::CLOUD_OFF, 18.0, Color { r: 0.9, g: 0.4, b: 0.4, a: 1.0 }))
                .child(text(error.clone()).grow(1.0).truncate().font(type_::LABEL).color(t.text_secondary))
                .child(
                    el().key("series-episodes-retry")
                        .role("button")
                        .label("Retry".to_owned())
                        .help("Retry".to_owned())
                        .focusable(true)
                        .px(10.0)
                        .py(5.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(|s: &mut State| s.retry_series_episodes())
                        .child(text("Retry").font(type_::LABEL).color(t.text)),
                ),
        );
    } else if page.episodes.is_empty() {
        root = root.child(
            text("No episodes").key("series-episodes-empty").padding(24.0).font(type_::BODY).color(t.text_secondary),
        );
    } else {
        let cols = (((content_w + 12.0) / (760.0 + 12.0)).ceil() as i64).max(1) as usize;
        let tile_w = ((content_w - 12.0 * (cols.max(1) - 1) as f32) / cols as f32).max(180.0);
        let mut grid = col().key("series-episodes").w_full().gap(8.0);
        let selected_id = s.selected_item_id().map(str::to_owned);
        for chunk in page.episodes.chunks(cols) {
            let mut line = row().w_full().gap(12.0).items_start();
            for episode in chunk {
                line = line.child(episode_tile(
                    s, t, dark, &page.server_id, episode, tile_w,
                    selected_id.as_deref() == Some(episode.id.as_str()),
                ));
            }
            grid = grid.child(line);
        }
        root = root.child(grid);
    }
    root.child(el().h(lib_vis::LIBRARY_PAD_BOTTOM).a11y_hidden())
}

/// One series-page episode tile (Dart `EpisodeTile`,
/// series_page.dart:398-489): 6px padding, 176x99 16:9 thumb with
/// 3px progress and played/selected check circle, title
/// `index. name`, meta (label · time left/runtime · date) and 2-line
/// overview; selected primaryContainer bg + 1.5 primary border.
fn episode_tile(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    server_id: &str,
    episode: &JellyfinItem,
    width: f32,
    selected: bool,
) -> El {
    use crate::state::library::{format_runtime_secs, progress_of, time_left};
    let prim = primary(dark);
    let played = episode.user_data.played;
    let progress = progress_of(episode);
    let title = match episode.index_number {
        Some(n) => format!("{n}. {}", episode.name),
        None => episode.name.clone(),
    };
    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(label) = episode.episode_label() {
        meta_parts.push(label);
    }
    let left = time_left(episode);
    if let Some(left) = &left {
        meta_parts.push(left.clone());
    } else if let Some(runtime) = episode.run_time_secs() {
        meta_parts.push(format_runtime_secs(runtime));
    }
    if let Some(ms) = episode.premiere_date_ms {
        meta_parts.push(crate::view::details_premiere_date(ms));
    }
    let meta = meta_parts.join(" · ");

    let mut thumb = el()
        .key(format!("episode-thumb-{}", episode.id))
        .w(176.0)
        .h(99.0)
        .radius(6.0)
        .clip_rounded(6.0)
        .fill(t.control_track);
    let url = s.episode_tile_url(server_id, episode);
    if let Some(image) = url.as_deref().and_then(|u| s.poster(u)) {
        thumb = thumb.child(el().w_full().h_full().pixels_fit(image.pixels(), SurfaceFit::Fill).a11y_hidden());
    } else {
        thumb = thumb.center().child(icon_text(glyphs::TV, 28.0, t.text_secondary));
    }
    if progress > 0.0 {
        thumb = thumb.child(
            el().absolute(0.0, 96.0).w_full().h(3.0).fill(Color::srgba(0x0000008A)).a11y_hidden()
                .child(el().w((176.0 * progress as f32).max(0.0)).h(3.0).fill(prim).a11y_hidden()),
        );
    }
    if played || selected {
        thumb = thumb.child(
            el().key(format!("episode-badge-{}", episode.id))
                .absolute(154.0, 4.0)
                .size(20.0, 20.0)
                .radius(10.0)
                .fill(if selected { prim } else { Color::srgba(0x1B5E20CC) })
                .center()
                .a11y_hidden()
                .child(icon_text(glyphs::CHECK, 13.0, if selected { t.bg } else { Color::WHITE })),
        );
    }

    let mut texts = col().grow(1.0).min_w(0.0).gap(2.0)
        .child(
            text(title)
                .key(format!("episode-title-{}", episode.id))
                .w_full()
                .truncate()
                .font(TextStyle::new(13.0, 500.0))
                .color(if selected { prim } else if played { t.text_secondary } else { t.text }),
        )
        .child(
            text(meta)
                .key(format!("episode-meta-{}", episode.id))
                .w_full()
                .truncate()
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    if let Some(overview) = &episode.overview {
        texts = texts.child(
            text(overview.clone())
                .key(format!("episode-overview-{}", episode.id))
                .w_full()
                .wrap()
                .max_lines(2)
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }

    let ep_id = episode.id.clone();
    let ep_menu = episode.clone();
    let ep_server = server_id.to_owned();
    let mut tile = row()
        .key(format!("episode-{}", episode.id))
        .role("button")
        .label(episode.name.clone())
        .focusable(true)
        .a11y_selected(selected)
        .w(width)
        .h(113.0)
        .padding(6.0)
        .gap(12.0)
        .items_start()
        .radius(10.0)
        .clip_rounded(10.0)
        .border(1.5, if selected { prim } else { Color::TRANSPARENT })
        .fill(if selected { prim.alpha(0.20) } else { Color::TRANSPARENT })
        .cursor(rune::Cursor::Pointer);
    if selected {
        tile = tile.hover(ix::HOVER);
    } else {
        tile = tile.hover_fill(t.control_track);
    }
    tile
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.series_episode_tap(&ep_id, tx.clock());
        })
        .on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
            s.open_jellyfin_menu_at(p.x, p.y, &ep_server, ep_menu.clone());
        })
        .child(thumb)
        .child(texts)
}

fn search_results(s: &State, t: &tok::Theme, dark: bool, pane_w: f32, top_inset: f32) -> El {
    let term = s.library_search_term.clone().unwrap_or_default();
    let server_id = s.home_server.clone().unwrap_or_else(|| s.library_account_id().unwrap_or_default());
    let content_w = (pane_w - 2.0 * lib_vis::LIBRARY_PAD_X).max(180.0);
    let mut body = col().key("search-results").w_full().min_h(0.0).grow(1.0)
        .px(lib_vis::LIBRARY_PAD_X).pt(top_inset).gap(10.0)
        .child(
            row().w_full().items_center().gap(10.0)
                .child(headline(t, &format!("Search “{term}”"), "search-title")),
        );
    if s.search_loading {
        body = body.child(
            row().key("search-loading").gap(8.0).items_center()
                .child(icon_text(glyphs::LOADER, 16.0, t.text_secondary))
                .child(text("Searching…").font(type_::BODY).color(t.text_secondary)),
        );
        return body;
    }
    if let Some(error) = &s.search_error {
        let shown: String = {
            let mut chars = error.chars();
            let head: String = chars.by_ref().take(160).collect();
            if chars.next().is_some() { format!("{head}…") } else { head }
        };
        body = body.child(
            row().key("search-error").w_full().gap(8.0).items_center()
                .child(icon_text(glyphs::CLOUD_OFF, 18.0, Color { r: 0.95, g: 0.45, b: 0.45, a: 1.0 }))
                .child(text(shown).key("search-error-text").grow(1.0).min_w(0.0).wrap().font(type_::BODY).color(t.text_secondary))
                .child(
                    el().key("search-retry")
                        .role("button")
                        .label("Retry".to_owned())
                        .help("Retry".to_owned())
                        .focusable(true)
                        .px(12.0)
                        .py(6.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(|s: &mut State| s.retry_library_search())
                        .child(text("Retry").font(type_::LABEL).color(t.text)),
                ),
        );
        return body;
    }
    if s.search_results.is_empty() {
        body = body.child(
            text(format!("Nothing found for \"{term}\""))
                .key("search-empty")
                .w_full()
                .align(rune::Align::Center)
                .pt(14.0)
                .font(type_::BODY)
                .color(t.text_secondary),
        );
        return body;
    }
    let groups: [(&str, &str, bool, Vec<&JellyfinItem>); 4] = [
        ("Shows", "shows", false, s.search_results.iter().filter(|i| i.kind() == starsync_core::ItemKind::Series).collect()),
        ("Movies", "movies", false, s.search_results.iter().filter(|i| i.kind() == starsync_core::ItemKind::Movie).collect()),
        ("Episodes", "episodes", true, s.search_results.iter().filter(|i| i.kind() == starsync_core::ItemKind::Episode).collect()),
        (
            "Other",
            "other",
            false,
            s.search_results
                .iter()
                .filter(|i| !matches!(i.kind(), starsync_core::ItemKind::Series | starsync_core::ItemKind::Movie | starsync_core::ItemKind::Episode))
                .collect(),
        ),
    ];
    let mut grid = col().key("search-grid").w_full().gap(16.0);
    for (title, slug, thumb, items) in groups {
        if items.is_empty() {
            continue;
        }
        let card_w = if thumb { 260.0 } else { 150.0 };
        let cols = (((content_w + lib_vis::CARD_GAP) / (card_w + lib_vis::CARD_GAP)).floor() as i64)
            .max(1) as usize;
        grid = grid.child(
            row().key(format!("search-section-{slug}")).w_full().gap(8.0).items_center()
                .child(text(title).key(format!("search-section-title-{slug}")).font(TextStyle::new(15.0, 600.0)).color(t.text))
                .child(text(items.len().to_string()).key(format!("search-count-{slug}")).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
        );
        for chunk in items.chunks(cols.max(1)) {
            let mut line = row().w_full().gap(lib_vis::CARD_GAP);
            for item in chunk {
                line = line.child(card_el(s, t, dark, item, item, None, thumb, &server_id));
            }
            grid = grid.child(line);
        }
    }
    body.child(
        grid.grow(1.0).min_h(0.0).pb(lib_vis::LIBRARY_PAD_BOTTOM)
            .scroll(ScrollSpec { stick_bottom: false }),
    )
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
    poster = poster.child(
        el().absolute(0.0, 0.0).w(w).h(h).radius(10.0)
            .fill(Color::TRANSPARENT)
            .group_fill(ix::CARD_HOVER)
            .a11y_hidden(),
    );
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
    let item_full = item.clone();
    let item_menu = item.clone();
    let server = server_id.to_owned();
    let server_menu = server_id.to_owned();
    col().key(format!("jf-card-{}", item.id))
        .role("button")
        .label(item.name.clone())
        .focusable(true)
        .a11y_selected(selected)
        .w(w)
        .h(lib_vis::card_block_h(thumb))
        .cursor(rune::Cursor::Pointer)
        .hover_group()
        // Dart MediaCard._tap: single click activates (select/open),
        // a second click within 350 ms puts it up.
        .on_press(move |s: &mut State, tx: &mut Tx| {
            let now = tx.clock();
            s.tap_card_item(&server, &item_full, now);
        })
        .on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
            s.open_jellyfin_menu_at(p.x, p.y, &server_menu, item_menu.clone());
        })
        .child(poster)
        .child(
            // Dart MediaCard: both lines maxLines 1 + ellipsis
            // (cards.dart) — pin `.truncate()` is the same elision.
            col().w_full().gap(1.0).pt(5.0)
                .child(text(title).key(format!("jf-card-title-{}", item.id)).truncate().font(TextStyle::new(13.0, 600.0)).color(t.text))
                .child(text(sub).key(format!("jf-card-sub-{}", item.id)).truncate().font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
        )
}

/// One link-mode card (Dart `_ModeCard`, library_link.dart:894-955):
/// icon + title + sub, selected with a primary border/fill.
fn link_mode_card(s: &State, t: &tok::Theme, dark: bool, mode: starsync_core::LinkRelay, compact: bool) -> El {
    use starsync_core::LinkRelay;
    let prim = primary(dark);
    let selected = s.link_relay == mode;
    let (key, glyph) = match mode {
        LinkRelay::Me => ("link-mode-me", glyphs::RADIO_TOWER),
        LinkRelay::Direct => ("link-mode-direct", glyphs::USERS),
        LinkRelay::Server => ("link-mode-server", glyphs::SERVER),
    };
    el().key(key)
        .role("button")
        .label(mode.label().to_owned())
        .help(mode.label().to_owned())
        .a11y_selected(selected)
        .focusable(true)
        .w_full()
        .padding(if compact { 10.0 } else { 14.0 })
        .radius(14.0)
        .border(2.0, if selected { prim } else { Color::TRANSPARENT })
        .fill(if selected { prim.alpha(0.10) } else { t.control_track })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| {
            s.link_relay = mode;
        })
        .child(
            row().w_full().gap(if compact { 10.0 } else { 14.0 })
                .items_center()
                .child(icon_text(glyph, if compact { 20.0 } else { 24.0 }, if selected { prim } else { t.text_secondary }))
                .child(
                    col().grow(1.0).gap(2.0)
                        .child(text(mode.label().to_owned()).font(TextStyle::new(13.0, 600.0)).color(if selected { prim } else { t.text }))
                        .child(text(mode.sub().to_owned()).w_full().wrap().max_lines(2).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
                ),
        )
}

fn url_matches_open(s: &State, url: &str) -> bool {
    !url.is_empty() && s.sync.is_some()
}

fn link_body(s: &State, t: &tok::Theme, dark: bool, pane_w: f32) -> El {
    let prim = primary(dark);
    let alone = s.sync.as_ref().is_none_or(|side| side.coord.is_alone());
    let in_server = s.sync.is_some();
    let url = s.link_text.text.trim().to_owned();
    let preview = if s.link_preview_url == url { s.link_preview.clone() } else { None };
    let busy = s.link_busy;
    let can_force = s.link_can_force || preview.as_ref().and_then(|p| p.problem.as_ref()).is_some();
    // The centred 780 column (Dart: SingleChildScrollView padding
    // 24/32, ConstrainedBox maxWidth 780).
    let mut inner = col().key("link-inner").w_full().max_w(780.0).px(24.0)
        .pt(lib_vis::SIMPLE_TOP_INSET).pb(lib_vis::LIBRARY_PAD_BOTTOM)
        .child(
            row().w_full().justify_center().child(
                el().key("link-hero-icon")
                    .size(64.0, 64.0)
                    .radius(18.0)
                    .fill(prim.alpha(0.12))
                    .center()
                    .child(icon_text(glyphs::LINK, 32.0, prim)),
            ),
        )
        .child(el().h(14.0))
        .child(text("Watch from a link").key("link-title").w_full().align(rune::Align::Center).font(TextStyle::new(24.0, 400.0)).color(t.text))
        .child(el().h(6.0))
        .child(
            text("A video file, a page (YouTube, X, …) or a Jellyfin link. Ctrl+V or drop it anywhere to bring it here.")
                .key("link-help")
                .w_full()
                .align(rune::Align::Center)
                .wrap()
                .font(type_::BODY)
                .color(t.text_secondary),
        )
        .child(el().h(24.0));
    // Field + buttons (Dart: the row stacks below 460pt).
    let field = el().grow(1.0).min_w(0.0).child(
        text_input(&s.link_text, TextStyle::new(16.0, 400.0))
            .key("link-url")
            .label("Link".to_owned())
            .placeholder("https://…".to_owned(), t.text_secondary)
            .color(t.text)
            .h(56.0)
            .px(16.0)
            .grow(1.0)
            .min_w(0.0)
            .radius(16.0)
            .fill(t.control_track)
            .single_line()
            .on_edit(|s: &mut State| &mut s.link_text)
            .on_submit(|s: &mut State, tx: &mut Tx| {
                let now = tx.clock();
                s.open_link_from_library_at(now);
            }),
    );
    let paste_btn = el().key("link-paste")
        .role("button")
        .label("Paste".to_owned())
        .help("Paste")
        .focusable(true)
        .size(56.0, 56.0)
        .radius(16.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .center()
        .on_press(|s: &mut State, tx: &mut Tx| {
            s.diag("clipboard read requested (Link field Paste)");
            tx.read_clipboard(|s: &mut State, content, _tx| {
                let text = content.text().trim().to_owned();
                s.diag(&format!(
                    "clipboard read result (Link field Paste): {} chars, {} files",
                    text.chars().count(),
                    content.files().len()
                ));
                if !text.is_empty() {
                    s.link_text = rune::TextEdit::new(&text);
                }
            });
        })
        .child(icon_text(glyphs::CLIPBOARD_PASTE, 20.0, t.text_secondary));
    let put_label = if alone { "Play" } else { "Put it up" };
    let put_enabled = !url.is_empty() && !busy;
    let mut put_btn = el().key("link-open")
        .role("button")
        .label(put_label.to_owned())
        .help(put_label.to_owned())
        .focusable(true)
        .disabled(!put_enabled)
        .h(56.0)
        .px(20.0)
        .radius(16.0)
        .fill(if put_enabled { prim } else { prim.alpha(0.45) });
    if put_enabled {
        put_btn = put_btn
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_press(|s: &mut State, tx: &mut Tx| {
                let now = tx.clock();
                s.open_link_from_library_at(now);
            });
    }
    let put_icon = if busy {
        icon_text(glyphs::LOADER, 18.0, Color::WHITE).key("link-open-busy")
    } else {
        icon_text(glyphs::PLAY, 18.0, Color::WHITE)
    };
    let put_btn = put_btn.child(
        row().gap(8.0).items_center()
            .child(put_icon)
            .child(text(put_label.to_owned()).font(type_::LABEL).color(Color::WHITE)),
    );
    let queue_btn = if in_server {
        let q_enabled = !url.is_empty() && !busy;
        let mut q = el().key("link-add-queue")
            .role("button")
            .label("Add to queue".to_owned())
            .help("Plays after what is on now (right-click a recent link for Play next)")
            .help_delay(0.6)
            .focusable(true)
            .disabled(!q_enabled)
            .h(56.0)
            .px(16.0)
            .radius(16.0)
            .border(1.0, t.separator);
        if q_enabled {
            q = q.cursor(rune::Cursor::Pointer).hover(ix::HOVER).on_press(|s: &mut State, tx: &mut Tx| {
                let now = tx.clock();
                s.queue_link_from_library(false, now);
            });
        } else {
            q = q.opacity(0.55);
        }
        Some(
            q.center().child(
                row().gap(7.0).items_center()
                    .child(icon_text(glyphs::LIST_PLUS, 18.0, if busy { t.text_secondary } else { t.text }))
                    .child(text("Add to queue").font(type_::LABEL).color(if busy { t.text_secondary } else { t.text })),
            ),
        )
    } else {
        None
    };
    // `pane_w` is already the actual tab-body width (window minus
    // chat and details dock, passed from `library_view`); the centred
    // column's content width is its max width minus its 24 pt gutters.
    let inner_w = (pane_w.min(780.0) - 48.0).max(1.0);
    if inner_w < 460.0 {
        let mut stack = col().key("link-field-row").w_full().gap(10.0)
            .child(field)
            .child(row().gap(10.0).items_center().child(paste_btn).child(put_btn));
        if let Some(q) = queue_btn {
            stack = stack.child(q);
        }
        inner = inner.child(stack);
    } else {
        let mut field_row = row().key("link-field-row").w_full().gap(12.0).items_center()
            .child(field)
            .child(paste_btn)
            .child(put_btn);
        if let Some(q) = queue_btn {
            field_row = field_row.child(q);
        }
        inner = inner.child(field_row);
    }
    // Hint / error line (Dart: alone hint or the put-up error,
    // centred, error colour when present) + Put it up anyway + Retry.
    let hint: Option<(String, bool)> = if let Some(note) = &s.link_note {
        Some((note.clone(), true))
    } else if alone {
        Some(("Plays just for you. Invite friends any time; it keeps playing.".to_owned(), false))
    } else if can_force {
        Some((preview.as_ref().and_then(|p| p.problem.clone()).unwrap_or_default(), true))
    } else {
        None
    };
    if let Some((hint_text, is_error)) = hint {
        let mut hint_col = col().key("link-hint-wrap").w_full().items_center().gap(4.0)
            .child(
                text(hint_text)
                    .key("link-hint")
                    .w_full()
                    .align(rune::Align::Center)
                    .wrap()
                    .font(type_::LABEL)
                    .color(if is_error { Color::srgba(0xFFF2B8B5) } else { t.text_secondary }),
            );
        let mut actions = row().justify_center().gap(4.0);
        let retry_enabled = !busy && url_matches_open(s, &url);
        if is_error && retry_enabled {
            actions = actions.child(
                el().key("link-retry")
                    .role("button")
                    .label("Retry".to_owned())
                    .help("Retry")
                    .focusable(true)
                    .px(10.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(t.control_track)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_press(|s: &mut State, tx: &mut Tx| {
                        let now = tx.clock();
                        s.open_link_from_library_at(now);
                    })
                    .child(text("Retry").font(type_::LABEL).color(t.text)),
            );
        }
        if can_force {
            let anyway_label = if alone { "Play it anyway" } else { "Put it up anyway" };
            let mut anyway = el().key("link-put-up-anyway")
                .role("button")
                .label(anyway_label.to_owned())
                .focusable(true)
                .disabled(busy)
                .px(12.0)
                .py(6.0)
                .radius(8.0);
            if !busy {
                anyway = anyway.cursor(rune::Cursor::Pointer).hover(ix::HOVER)
                    .on_press(|s: &mut State| s.open_link_from_library_anyway());
            }
            actions = actions.child(anyway.child(text(anyway_label).font(type_::LABEL).color(prim)));
        }
        hint_col = hint_col.child(actions);
        inner = inner.child(el().h(8.0)).child(hint_col);
    }
    // The preview card (Dart `_PreviewCard`): thumb 160×90, title +
    // subtitle; a spinner while probing (the loader glyph stands in
    // for Dart's progress indicator).
    if !url.is_empty() {
        let loading = s.link_preview_loading && s.link_preview_url == url && preview.is_none();
        let (title, subtitle, thumb_url, problem) = match &preview {
            Some(p) => (p.title.clone(), p.subtitle.clone(), p.thumb.clone(), p.problem.clone()),
            None => (
                "Not a link".to_owned(),
                "Paste an http(s) address".to_owned(),
                None,
                None,
            ),
        };
        let thumb_img = thumb_url.as_deref().and_then(|u| s.poster(u));
        let mut thumb = el().key("link-preview-thumb")
            .size(160.0, 90.0)
            .radius(10.0)
            .clip_rounded(10.0)
            .fill(t.control_track);
        if let Some(image) = thumb_img {
            thumb = thumb.child(el().w_full().h_full().pixels_fit(image.pixels(), rune::SurfaceFit::Fill).a11y_hidden());
        } else {
            thumb = thumb.center().child(icon_text(glyphs::FILM, 24.0, t.text_secondary));
        }
        let menu_url = url.clone();
        let mut texts = col().grow(1.0).min_w(0.0);
        if loading {
            texts = texts.child(icon_text(glyphs::LOADER, 18.0, t.text_secondary));
        } else {
            texts = texts
                .child(text(title).key("link-preview-title").w_full().wrap().max_lines(2).font(TextStyle::new(16.0, 600.0)).color(t.text))
                .child(el().h(4.0))
                .child(
                    text(subtitle)
                        .key("link-preview-subtitle")
                        .w_full()
                        .wrap()
                        .max_lines(2)
                        .font(type_::BODY)
                        .color(if problem.is_some() { Color::srgba(0xFFF2B8B5) } else { t.text_secondary }),
                );
            if problem.is_some() && !busy {
                let retry_url = url.clone();
                texts = texts.child(
                    row().pt(6.0).child(
                        el().key("link-preview-retry")
                            .role("button")
                            .label("Retry".to_owned())
                            .help("Retry")
                            .focusable(true)
                            .px(10.0)
                            .py(5.0)
                            .radius(8.0)
                            .fill(t.control_track)
                            .cursor(rune::Cursor::Pointer)
                            .hover(ix::HOVER)
                            .on_press(move |s: &mut State, tx: &mut Tx| {
                                let now = tx.clock();
                                let _ = &retry_url;
                                s.retry_link_preview(now);
                            })
                            .child(text("Retry").font(type_::LABEL).color(t.text)),
                    ),
                );
            }
        }
        inner = inner
            .child(el().h(14.0))
            .child(
                row().key("link-preview")
                    .w_full()
                    .padding(12.0)
                    .radius(16.0)
                    .fill(t.control_track)
                    .gap(16.0)
                    .items_center()
                    .on_secondary_press(move |s: &mut State, _p, _tx: &mut Tx| {
                        s.link_menu_url = Some(menu_url.clone());
                    })
                    .child(thumb)
                    .child(texts),
            );
    }
    // How the others get it (Dart library_link.dart:742-807): hidden
    // when alone (the link plays direct). Through me is the main
    // card; the other two sit behind "Other ways" (open while one is
    // picked; closing with one picked returns to Through me).
    if !alone {
        let mut modes = col().key("link-modes").w_full().gap(6.0)
            .child(el().h(22.0))
            .child(text("How the others get it").key("link-modes-title").font(type_::LABEL).color(t.text))
            .child(el().h(4.0))
            .child(link_mode_card(s, t, dark, starsync_core::LinkRelay::Me, false));
        let open = s.link_other_ways || s.link_relay != starsync_core::LinkRelay::Me;
        modes = modes.child(
            el().key("link-other-ways")
                .role("button")
                .label("Other ways".to_owned())
                .help("Other ways")
                .focusable(true)
                .px(8.0)
                .py(4.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State| {
                    let was_open = s.link_other_ways || s.link_relay != starsync_core::LinkRelay::Me;
                    s.link_other_ways = !was_open;
                    if was_open {
                        s.link_relay = starsync_core::LinkRelay::Me;
                    }
                })
                .child(
                    row().gap(4.0).items_center()
                        .child(text("Other ways").font(type_::LABEL).color(t.text_secondary))
                        .child(icon_text(
                            if open { glyphs::CHEVRON_DOWN } else { glyphs::CHEVRON_RIGHT },
                            14.0,
                            t.text_secondary,
                        )),
                ),
        );
        if open {
            if inner_w < 560.0 {
                modes = modes
                    .child(link_mode_card(s, t, dark, starsync_core::LinkRelay::Direct, true))
                    .child(link_mode_card(s, t, dark, starsync_core::LinkRelay::Server, true));
            } else {
                let card_w = (inner_w - 10.0) / 2.0;
                modes = modes.child(
                    row().w_full().gap(10.0).items_start()
                        .child(el().w(card_w).child(link_mode_card(s, t, dark, starsync_core::LinkRelay::Direct, true)))
                        .child(el().w(card_w).child(link_mode_card(s, t, dark, starsync_core::LinkRelay::Server, true))),
                );
            }
        }
        modes = modes.child(
            text(s.link_relay.help().to_owned())
                .key("link-mode-help")
                .w_full()
                .wrap()
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
        inner = inner.child(modes);
    }
    // Recent links (Dart `_RecentGrid`): 3 columns over 600pt else
    // 2, gap 12; 16:9 thumb, title, host · ago. Tap fills the
    // field; right-click opens the link menu. A small × removes
    // (this port's addition; Dart removes only by the cap).
    if !s.settings.recent_links.is_empty() {
        let now_ms = crate::sync::now_ms();
        let cols: usize = if inner_w > 600.0 { 3 } else { 2 };
        let gap = 12.0f32;
        let card_w = (inner_w - gap * (cols as f32 - 1.0)) / cols as f32;
        let mut grid = col().key("link-recents").w_full().gap(12.0)
            .child(el().h(20.0))
            .child(text("Recent").key("link-recents-title").font(type_::LABEL).color(t.text))
            .child(el().h(4.0));
        for chunk in s.settings.recent_links.chunks(cols) {
            let mut grid_row = row().key("link-recents-row").w_full().gap(gap).items_start();
            for link in chunk {
                let index = s.settings.recent_links.iter().position(|l| l.url == link.url).unwrap_or(0);
                grid_row = grid_row.child(recent_link_card(s, t, link, index, card_w, now_ms));
            }
            grid = grid.child(grid_row);
        }
        inner = inner.child(grid);
    }
    // Bounded scroll viewport (settings.rs pattern: `min_h(0)` +
    // grow keeps the viewport bounded while the centred column
    // sizes to its content and overflows into scroll).
    col().key("library-link").w_full().min_h(0.0).grow(1.0).items_center()
        .scroll(ScrollSpec { stick_bottom: false })
        .child(inner)
}

/// One Recent card (`_RecentGrid`): thumb, title, host · ago, with
/// the port's remove × at its corner; tap fills the field,
/// right-click opens the link menu.
fn recent_link_card(
    s: &State,
    t: &tok::Theme,
    link: &crate::state::settings::RecentLink,
    index: usize,
    card_w: f32,
    now_ms: i64,
) -> El {
    let thumb_h = (card_w * 9.0 / 16.0).max(1.0);
    let img = link.thumb.as_deref().and_then(|u| s.poster(u));
    let mut thumb = el().key(format!("link-recent-thumb-{index}"))
        .w(card_w)
        .h(thumb_h)
        .radius(12.0)
        .clip_rounded(12.0)
        .fill(t.control_track);
    if let Some(image) = img {
        thumb = thumb.child(el().w_full().h_full().pixels_fit(image.pixels(), rune::SurfaceFit::Fill).a11y_hidden());
    } else {
        thumb = thumb.center().child(icon_text(glyphs::FILM, 24.0, t.text_secondary));
    }
    let sub = [State::link_host(&link.url), starsync_core::ago_text(link.at_ms, now_ms)]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let menu_url = link.url.clone();
    el().key(format!("link-recent-{index}"))
        .role("button")
        .label(link.title.clone())
        .help(link.url.clone())
        .help_delay(0.6)
        .focusable(true)
        .w(card_w)
        .radius(12.0)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| s.reopen_recent_link(index))
        .on_secondary_press(move |s: &mut State, _p, _tx: &mut Tx| {
            s.link_menu_url = Some(menu_url.clone());
        })
        .child(
            col().w_full().gap(6.0)
                .child(
                    el().w_full().child(thumb).child(
                        el().key(format!("link-recent-remove-{index}"))
                            .role("button")
                            .label("Remove".to_owned())
                            .help("Remove")
                            .focusable(true)
                            .absolute(card_w - 30.0, 6.0)
                            .size(24.0, 24.0)
                            .radius(8.0)
                            .fill(Color::BLACK.alpha(0.45))
                            .center()
                            .cursor(rune::Cursor::Pointer)
                            .hover(ix::HOVER)
                            .on_press(move |s: &mut State| s.settings.remove_recent_link(index))
                            .child(icon_text(glyphs::CLOSE, 13.0, Color::WHITE)),
                    ),
                )
                .child(text(link.title.clone()).key(format!("link-recent-title-{index}")).w_full().truncate().font(TextStyle::new(13.0, 600.0)).color(t.text))
                .child(text(sub).w_full().truncate().font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
        )
}

/// The recent-link / preview context menu (Dart `_linkMenu`,
/// library_link.dart:571-599): Put it up (Play when alone), Add to
/// queue, Play next, Copy link, Copy title, Open in browser — plus
/// this port's Remove for a recent. Rendered as a centred layer by
/// `view/mod.rs` (placement deviates from Dart's anchored menu).

/// One row of the link menu (see `link_menu_card`).
fn link_menu_row<F>(t: &tok::Theme, key: &'static str, label: String, press: F) -> El
where
    F: Fn(&mut State, &mut Tx) + 'static,
{
    el().key(key)
        .role("button")
        .label(label.clone())
        .focusable(true)
        .w_full()
        .px(12.0)
        .py(8.0)
        .radius(8.0)
        .cursor(rune::Cursor::Pointer)
        .hover_fill(ix::MENU_HOVER)
        .press_fill(ix::MENU_FOCUS)
        .on_press(press)
        .child(text(label).font(type_::BODY).color(t.text))
}

pub(crate) fn link_menu_card(s: &State, t: &tok::Theme, dark: bool, url: &str) -> El {
    let prim = primary(dark);
    let alone = s.sync.as_ref().is_none_or(|side| side.coord.is_alone());
    let in_server = s.sync.is_some();
    let recent_index = s.settings.recent_links.iter().position(|l| l.url == url);
    let title = recent_index
        .map(|i| s.settings.recent_links[i].title.clone())
        .filter(|t| !t.is_empty())
        .or_else(|| s.link_preview.as_ref().filter(|p| s.link_preview_url == url).map(|p| p.title.clone()));
    let owned = url.to_owned();
    let mut card = col().key("link-menu").w(280.0).padding(8.0).gap(2.0).radius(14.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(text(url.to_owned()).key("link-menu-url").w_full().truncate().font(type_::LABEL).color(t.text_secondary));
    card = card.child(link_menu_row(t, 
        "link-menu-put-up",
        if alone { "Play".to_owned() } else { "Put it up".to_owned() },
        |s: &mut State, _tx: &mut Tx| {
            if let Some(u) = s.link_menu_url.take() {
                s.link_text = rune::TextEdit::new(&u);
                s.link_preview_seen_url = String::new();
                let _ = &u;
                s.open_link_from_library();
            }
        },
    ));
    if in_server {
        let u = owned.clone();
        card = card.child(link_menu_row(t, "link-menu-queue", "Add to queue".to_owned(), move |s: &mut State, tx: &mut Tx| {
            let now = tx.clock();
            if let Some(i) = s.settings.recent_links.iter().position(|l| l.url == *u) {
                s.queue_recent_link(i, false, now);
            } else {
                s.link_text = rune::TextEdit::new(&*u);
                s.queue_link_from_library(false, now);
            }
            s.link_menu_url = None;
        }));
        let u2 = owned.clone();
        card = card.child(link_menu_row(t, "link-menu-next", "Play next".to_owned(), move |s: &mut State, tx: &mut Tx| {
            let now = tx.clock();
            if let Some(i) = s.settings.recent_links.iter().position(|l| l.url == *u2) {
                s.queue_recent_link(i, true, now);
            } else {
                s.link_text = rune::TextEdit::new(&*u2);
                s.queue_link_from_library(true, now);
            }
            s.link_menu_url = None;
        }));
    }
    let copy_owned = owned.clone();
    card = card.child(link_menu_row(t, "link-menu-copy", "Copy link".to_owned(), move |s: &mut State, tx: &mut Tx| {
        let copy = copy_owned.clone();
        s.link_menu_url = None;
        s.pasteboard.copy_text(tx, copy, Box::new(|s: &mut State, res, tx| {
            if res.is_ok() {
                s.show_toast_at(tx.clock(), "Link copied");
            }
        }));
    }));
    if let Some(title_text) = title {
        card = card.child(link_menu_row(t, "link-menu-copy-title", "Copy title".to_owned(), move |s: &mut State, tx: &mut Tx| {
            let copy = title_text.clone();
            s.link_menu_url = None;
            s.pasteboard.copy_text(tx, copy, Box::new(|s: &mut State, res, tx| {
                if res.is_ok() {
                    s.show_toast_at(tx.clock(), "Title copied");
                }
            }));
        }));
    }
    let open_owned = owned.clone();
    card = card.child(link_menu_row(t, "link-menu-open", "Open in browser".to_owned(), move |s: &mut State, _tx: &mut Tx| {
        s.open_url_external(&open_owned);
        s.link_menu_url = None;
    }));
    if let Some(index) = recent_index {
        card = card.child(link_menu_row(t, "link-menu-remove", "Remove".to_owned(), move |s: &mut State, _tx: &mut Tx| {
            s.settings.remove_recent_link(index);
            s.link_menu_url = None;
        }));
    }
    let _ = prim;
    card
}

// ---------------------------------------------------------------------
// Files tab (Dart files_page.dart + library_view.dart + file_tiles.dart
// + thumb.dart). Layout mirrored from those sources; see the slice
// report for the flagged deviations (tile tap opens the file details
// panel instead of Dart's tap-to-play + right-click menu, AniList
// matching/corrections deferred with Schedule/AniList, the banner
// gradient is a solid overlay, progress bars on rows are the brief's
// addition — Dart's FileRow has none).

use starsync_core::library::{
    EpisodeGap, LocalEpisode, LocalKind, LocalLibrary, LocalShow, ParsedName,
};

use crate::state::FilesPlace;

/// Below this width the sidebar turns into chips above the list
/// (Dart `filesNarrowWidth`).
const FILES_NARROW_WIDTH: f32 = 700.0;
const SIDEBAR_WIDTH: f32 = 260.0;

/// `1:02:03` / `24:05` (thumb.dart formatDuration).
fn format_duration_secs(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0:00".to_owned();
    }
    let total = secs as i64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let sec = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

/// `1.4 GB` / `350 MB` / `12 KB` (thumb.dart formatSize).
pub(crate) fn format_size(bytes: u64) -> String {
    if bytes >= (1 << 30) {
        format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64)
    } else if bytes >= (1 << 20) {
        format!("{:.0} MB", bytes as f64 / (1u64 << 20) as f64)
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

/// Last path segment, ignoring trailing separators (file_tiles.dart
/// `baseName`).
fn base_name(path: &str) -> String {
    path.split(['/', '\\'])
        .filter(|p| !p.is_empty())
        .last()
        .map(|p| p.to_owned())
        .unwrap_or_else(|| path.to_owned())
}

/// Cleaned title of a loose video: `Title (2019)` (file_tiles.dart
/// `cleanTitle`).
fn clean_title(p: &ParsedName) -> String {
    match p.year {
        Some(y) => format!("{} ({y})", p.series),
        None => p.series.clone(),
    }
}

/// A show's label for an episode: `56`, `S3 E1` (library_view.dart
/// `episodeNumber`).
fn episode_number(e: &LocalEpisode) -> String {
    match e.season {
        Some(s) => format!("S{s} E{}", e.episode.unwrap_or_default()),
        None => format!("{}", e.episode.unwrap_or_default()),
    }
}

/// "66–107 aren't in your folders" (library_view.dart `missingText`).
fn missing_text(gap: &EpisodeGap) -> String {
    if gap.first == gap.last {
        format!("{} isn't in your folders", gap.label())
    } else {
        format!("{} aren't in your folders", gap.label())
    }
}

fn files_body(s: &State, t: &tok::Theme, dark: bool, pane_w: f32) -> El {
    let narrow = pane_w < FILES_NARROW_WIDTH;
    let hpad = 2.0 * lib_vis::LIBRARY_PAD_X;
    let main_w = (pane_w - if narrow { 0.0 } else { SIDEBAR_WIDTH } - hpad).max(180.0);
    let main = files_main(s, t, dark, narrow, main_w);
    if narrow {
        main
    } else {
        row()
            .key("files-screen")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(files_sidebar(s, t, dark))
            .child(main)
    }
}

fn files_dialog_add_folder(s: &mut State, tx: &mut Tx) {
    s.diag("file dialog request: Add folder (folder)");
    let options = rune::FileDialogOptions {
        title: "Add folder".to_owned(),
        ..Default::default()
    };
    tx.open_folder(options, |s: &mut State, result, tx| match result {
        Ok(Some(path)) => {
            s.diag("file dialog result: Add folder picked");
            s.add_files_folder(&path.to_string_lossy());
        }
        Ok(None) => s.diag("file dialog result: Add folder cancelled"),
        Err(e) => {
            s.diag(&format!("file dialog result: Add folder error: {e}"));
            s.show_toast_at(tx.clock(), format!("Couldn't open the file picker: {e}"));
        }
    });
}

fn files_browse_press(s: &mut State, tx: &mut Tx) {
    s.diag("file dialog request: Pick a video (file)");
    let options = rune::FileDialogOptions {
        title: "Pick a video".to_owned(),
        ..Default::default()
    };
    tx.open_file(options, |s: &mut State, result, tx| match result {
        Ok(Some(path)) => {
            s.diag("file dialog result: Pick a video picked");
            s.play_file_path(&path.to_string_lossy());
        }
        Ok(None) => s.diag("file dialog result: Pick a video cancelled"),
        Err(e) => {
            s.diag(&format!("file dialog result: Pick a video error: {e}"));
            s.show_toast_at(tx.clock(), format!("Couldn't open the file picker: {e}"));
        }
    });
}

fn place_row(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    key: &str,
    glyph: &str,
    title: &str,
    subtitle: Option<String>,
    selected: bool,
    place: FilesPlace,
) -> El {
    let prim = primary(dark);
    let mut texts = col().grow(1.0).min_w(0.0).gap(1.0).child(
        text(title.to_owned())
            .font(TextStyle::new(13.0, 500.0))
            .color(t.text),
    );
    if let Some(sub) = subtitle {
        texts = texts.child(
            text(sub)
                .font(TextStyle::new(11.0, 400.0))
                .color(t.text_secondary),
        );
    }
    let _ = s;
    let inner = row()
        .grow(1.0)
        .min_w(0.0)
        .gap(10.0)
        .items_center()
        .child(icon_text(glyph, 18.0, t.text_secondary))
        .child(texts);
    el()
        .key(key.to_owned())
        .role("button")
        .label(title.to_owned())
        .focusable(true)
        .a11y_selected(selected)
        .w_full()
        .px(10.0)
        .py(7.0)
        .radius(10.0)
        .fill(if selected { prim.alpha(0.16) } else { Color::TRANSPARENT })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| {
            let p = place.clone();
            s.select_files_place(p)
        })
        .child(inner)
}

fn files_sidebar(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let open = &s.files_place;
    let mut col_el = col()
        .key("files-sidebar")
        .w(SIDEBAR_WIDTH)
        .h_full()
        .px(lib_vis::LIBRARY_PAD_X)
        .pt(lib_vis::SIMPLE_TOP_INSET)
        .pb(lib_vis::LIBRARY_PAD_BOTTOM)
        .gap(2.0)
        .child(place_row(
            s, t, dark, "place-library", glyphs::LIBRARY, "Library",
            s.files_library_status(),
            *open == FilesPlace::Library,
            FilesPlace::Library,
        ))
        .child(place_row(
            s, t, dark, "place-recent", glyphs::HISTORY, "Recent",
            None,
            *open == FilesPlace::Recent,
            FilesPlace::Recent,
        ))
        .child(el().h(12.0).a11y_hidden())
        .child(
            text("Folders".to_owned())
                .key("files-folders-heading")
                .font(TextStyle::new(14.0, 600.0))
                .color(t.text),
        )
        .child(el().h(8.0).a11y_hidden());
    for (index, folder) in s.settings.folders.iter().enumerate() {
        let selected = *open == FilesPlace::Folder(folder.clone());
        let folder_owned = folder.clone();
        let remove_btn = el().key(format!("folder-remove-{index}"))
            .role("button")
            .label("Remove folder".to_owned())
            .help("Remove folder")
            .focusable(true)
            .px(6.0)
            .py(4.0)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_press(move |s: &mut State| s.remove_files_folder(&folder_owned))
            .child(icon_text(glyphs::CLOSE, 16.0, t.text_secondary));
        col_el = col_el.child(
            row().key(format!("folder-row-{index}")).w_full().gap(4.0).items_center()
                .child(place_row(
                    s, t, dark,
                    &format!("folder-{index}"),
                    glyphs::FOLDER,
                    &base_name(folder),
                    s.files_folder_status(folder),
                    selected,
                    FilesPlace::Folder(folder.clone()),
                ))
                .child(remove_btn),
        );
    }
    col_el = col_el
        .child(
            el().key("files-add-folder")
                .role("button")
                .label("Add folder".to_owned())
                .help("Add folder")
                .focusable(true)
                .px(10.0)
                .py(7.0)
                .gap(8.0)
                .items_center()
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State, tx: &mut Tx| files_dialog_add_folder(s, tx))
                .child(row().gap(8.0).items_center()
                    .child(icon_text(glyphs::PLUS, 18.0, prim))
                    .child(text("Add folder").font(type_::LABEL).color(prim))),
        )
        .child(el().h(8.0).a11y_hidden())
        .child(el().key("files-divider").w_full().h(1.0).fill(t.card_border).a11y_hidden())
        .child(el().h(8.0).a11y_hidden())
        .child(
            el().key("files-browse")
                .role("button")
                .label("Browse…".to_owned())
                .help("Browse…")
                .focusable(true)
                .w_full()
                .px(12.0)
                .py(8.0)
                .radius(8.0)
                .border(1.0, t.card_border)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State, tx: &mut Tx| files_browse_press(s, tx))
                .child(row().gap(8.0).items_center()
                    .child(icon_text(glyphs::FOLDER, 18.0, t.text))
                    .child(text("Browse…").font(type_::LABEL).color(t.text))),
        )
        .child(el().h(6.0).a11y_hidden())
        .child(
            text("The system file picker, for anything outside your folders.".to_owned())
                .key("files-browse-caption")
                .w_full()
                .wrap()
                .font(TextStyle::new(11.0, 400.0))
                .color(t.text_secondary),
        );
    el().key("files-sidebar-wrap").h_full().min_h(0.0).child(col_el.min_h(0.0).scroll(ScrollSpec { stick_bottom: false }))
}

fn chip_el(
    t: &tok::Theme,
    dark: bool,
    key: String,
    label: String,
    selected: bool,
    place: FilesPlace,
) -> El {
    let prim = primary(dark);
    el()
        .key(key)
        .role("button")
        .label(label.clone())
        .focusable(true)
        .a11y_selected(selected)
        .px(10.0)
        .py(5.0)
        .radius(16.0)
        .fill(if selected { prim.alpha(0.25) } else { t.control_track })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| {
            let p = place.clone();
            s.select_files_place(p)
        })
        .child(text(label).font(type_::LABEL).color(if selected { prim } else { t.text }))
}

fn files_chips(s: &State, t: &tok::Theme, dark: bool) -> El {
    let open = &s.files_place;
    let mut chips = row().key("files-chips").w_full().gap(8.0).pb(14.0);
    chips = chips
        .child(chip_el(t, dark, "chip-library".to_owned(), "Library".to_owned(), *open == FilesPlace::Library, FilesPlace::Library))
        .child(chip_el(t, dark, "chip-recent".to_owned(), "Recent".to_owned(), *open == FilesPlace::Recent, FilesPlace::Recent));
    for (index, folder) in s.settings.folders.iter().enumerate() {
        let selected = *open == FilesPlace::Folder(folder.clone());
        let folder_owned = folder.clone();
        let remove_owned = folder.clone();
        chips = chips.child(
            row().key(format!("chip-folder-{index}")).gap(4.0).items_center()
                .child(chip_el(t, dark, format!("chip-{index}"), base_name(folder), selected, FilesPlace::Folder(folder.clone())))
                .child(
                    el().key(format!("folder-chip-remove-{index}"))
                        .role("button")
                        .label("Remove folder".to_owned())
                        .help("Remove folder")
                        .focusable(true)
                        .px(4.0)
                        .py(4.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(move |s: &mut State| s.remove_files_folder(&remove_owned))
                        .child(icon_text(glyphs::CLOSE, 14.0, t.text_secondary)),
                ),
        );
        let _ = folder_owned;
    }
    chips = chips
        .child(
            el().key("files-add-folder-chip")
                .role("button")
                .label("Folder".to_owned())
                .help("Folder")
                .focusable(true)
                .px(10.0)
                .py(5.0)
                .radius(16.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State, tx: &mut Tx| files_dialog_add_folder(s, tx))
                .child(row().gap(4.0).items_center()
                    .child(icon_text(glyphs::PLUS, 16.0, t.text))
                    .child(text("Folder").font(type_::LABEL).color(t.text))),
        )
        .child(
            el().key("files-browse-chip")
                .role("button")
                .label("Browse…".to_owned())
                .help("Browse…")
                .focusable(true)
                .px(10.0)
                .py(5.0)
                .radius(16.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State, tx: &mut Tx| files_browse_press(s, tx))
                .child(text("Browse…").font(type_::LABEL).color(t.text)),
        );
    drag_scroll_row(chips.min_w(0.0), "files-chips")
}

fn files_empty(t: &tok::Theme, glyph: &str, title: &str, detail: &str, action: Option<El>) -> El {
    let mut c = col()
        .key("files-empty")
        .w_full()
        .pt(60.0)
        .pb(20.0)
        .gap(6.0)
        .items_center()
        .child(icon_text(glyph, 44.0, t.text_secondary))
        .child(
            text(title.to_owned())
                .key("files-empty-title")
                .font(TextStyle::new(16.0, 600.0))
                .color(t.text),
        )
        .child(
            text(detail.to_owned())
                .key("files-empty-detail")
                .w_full()
                .wrap()
                .font(type_::BODY)
                .color(t.text_secondary),
        );
    if let Some(action) = action {
        c = c.child(el().h(8.0).a11y_hidden()).child(action);
    }
    c
}

fn add_folder_button(_t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    el().key("files-empty-add")
        .role("button")
        .label("Add folder".to_owned())
        .help("Add folder")
        .focusable(true)
        .px(14.0)
        .py(8.0)
        .radius(8.0)
        .fill(prim)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(|s: &mut State, tx: &mut Tx| files_dialog_add_folder(s, tx))
        .child(row().gap(8.0).items_center()
            .child(icon_text(glyphs::PLUS, 16.0, Color::WHITE))
            .child(text("Add folder").font(type_::LABEL).color(Color::WHITE)))
}

fn files_notices(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let mut c = col().key("files-notices").w_full().gap(8.0);
    let alone = s
        .sync
        .as_ref()
        .map(|side| side.coord.member_count() <= 1)
        .unwrap_or(true);
    let connected = s.sync.as_ref().is_some_and(|side| !side.coord.own_token().is_empty());
    if connected && !alone {
        c = c.child(
            el().key("files-relay-notice")
                .w_full()
                .padding(10.0)
                .radius(10.0)
                .fill(prim.alpha(0.10))
                .child(row().w_full().gap(10.0).items_center()
                    .child(icon_text(glyphs::SERVER, 18.0, prim))
                    .child(text("Files stream from this computer through the server. Keep the app open while it plays.".to_owned())
                        .key("files-relay-text")
                        .grow(1.0)
                        .wrap()
                        .font(type_::BODY)
                        .color(t.text))),
        );
    }
    if let Some(error) = &s.files_error {
        c = c.child(
            el().key("files-error")
                .w_full()
                .padding(10.0)
                .radius(10.0)
                .fill(Color { r: 0.85, g: 0.35, b: 0.35, a: 0.18 })
                .child(row().w_full().gap(10.0).items_center()
                    .child(icon_text(glyphs::ALERT, 18.0, t.text))
                    .child(text(error.clone()).key("files-error-text").grow(1.0).wrap().font(type_::BODY).color(t.text))
                    .child(el().key("files-error-close")
                        .role("button")
                        .label("Dismiss".to_owned())
                        .help("Dismiss")
                        .focusable(true)
                        .px(6.0)
                        .py(4.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(|s: &mut State| s.files_error = None)
                        .child(icon_text(glyphs::CLOSE, 16.0, t.text)))),
        );
    }
    c
}

fn files_header(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let (glyph, title, sub) = match &s.files_place {
        FilesPlace::Recent => (glyphs::HISTORY, "Recent".to_owned(), None),
        FilesPlace::Library => (glyphs::LIBRARY, "Library".to_owned(), None),
        FilesPlace::Folder(dir) => (glyphs::FOLDER, base_name(dir), Some(dir.clone())),
    };
    let mut texts = col().grow(1.0).min_w(0.0).child(
        text(title)
            .key("files-title")
            .font(TextStyle::new(20.0, 600.0))
            .color(t.text),
    );
    if let Some(sub) = sub {
        texts = texts.child(
            text(sub)
                .key("files-subtitle")
                .font(TextStyle::new(12.0, 400.0))
                .color(t.text_secondary),
        );
    }
    row()
        .key("files-header")
        .w_full()
        .gap(10.0)
        .items_center()
        .pb(14.0)
        .child(icon_text(glyph, 20.0, prim))
        .child(texts)
}

fn files_main(s: &State, t: &tok::Theme, dark: bool, narrow: bool, inner_w: f32) -> El {
    let mut body = col()
        .key("files-main")
        .min_h(0.0)
        .min_w(0.0)
        .grow(1.0)
        .px(lib_vis::LIBRARY_PAD_X)
        .pt(lib_vis::SIMPLE_TOP_INSET)
        .pb(lib_vis::LIBRARY_PAD_BOTTOM);
    if narrow {
        body = body.w_full();
    }
    let mut body = body.child(files_header(s, t, dark));
    if narrow {
        body = body.child(files_chips(s, t, dark));
    }
    body = body.child(files_notices(s, t, dark));
    body = body.child(el().h(8.0).a11y_hidden());

    let place = s.files_place.clone();
    match &place {
        FilesPlace::Recent => {
            body = body.child(files_recent(s, t, dark));
        }
        // Empty = no folders (Dart); scans ride along so headless
        // demo seeds (inserted scans, settings reloaded by setup)
        // still render populated. In production scans only ever
        // come from `settings.folders`, so this is the same state.
        FilesPlace::Library if s.settings.folders.is_empty() && s.files_scans.is_empty() => {
            body = body.child(files_empty(
                t,
                glyphs::LIBRARY,
                "Your library is empty",
                "Add a folder with your videos: shows, seasons and movies are found by their names.",
                Some(add_folder_button(t, dark)),
            ));
        }
        _ => {
            let lib = s.files_library();
            match lib {
                None => {
                    body = body.child(
                        col().key("files-loading").w_full().pt(60.0).items_center().child(
                            text("Loading your library…".to_owned())
                                .key("files-loading-text")
                                .font(type_::BODY)
                                .color(t.text_secondary),
                        ),
                    );
                }
                Some(lib) => {
                    let open_show = s
                        .files_open_show_key()
                        .and_then(|key| lib.show(key));
                    match open_show {
                        Some(show) => {
                            body = body.child(files_show_page(s, t, dark, lib, show, narrow, inner_w));
                        }
                        None => {
                            body = body.child(files_library_content(s, t, dark, lib, inner_w));
                        }
                    }
                }
            }
        }
    }
    body.scroll(ScrollSpec { stick_bottom: false })
        .on_layout(|s: &mut State, rect| {
            *s.scroll_cell("files-main").lock().unwrap_or_else(|e| e.into_inner()) = rect;
        })
}

fn section_header(t: &tok::Theme, title: &str, count: Option<usize>, key: &str) -> El {
    let mut r = row().key(key.to_owned()).w_full().gap(8.0).items_center().pt(22.0).pb(10.0)
        .child(text(title.to_owned()).font(TextStyle::new(15.0, 600.0)).color(t.text));
    if let Some(n) = count {
        r = r.child(text(n.to_string()).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary));
    }
    r
}

fn files_library_content(s: &State, t: &tok::Theme, dark: bool, lib: &LocalLibrary, inner_w: f32) -> El {
    let place = s.files_place.clone();
    let (scan_videos, hidden, subs, truncated) = s.files_totals(&place);
    // The grouped count rules (Dart's `_Library.videos` is the scans'
    // total; the two agree whenever scans are the library's source —
    // the grouped count also covers demo-seeded libraries).
    let videos = if scan_videos > 0 {
        scan_videos
    } else {
        lib.movies.len() + lib.other.len() + lib.shows.iter().map(|show| {
            show.extras.len() + show.movies.len()
                + show.seasons.iter().map(|season| season.episodes.len()).sum::<usize>()
        }).sum::<usize>()
    };
    let mut parts: Vec<String> = Vec::new();
    let mut first = format!("{} {}", videos, if videos == 1 { "video" } else { "videos" });
    if !lib.shows.is_empty() {
        first.push_str(&format!(
            " in {} {}",
            lib.shows.len(),
            if lib.shows.len() == 1 { "show" } else { "shows" }
        ));
    }
    parts.push(first);
    if hidden > 0 {
        parts.push(format!(
            "{} {} hidden",
            hidden,
            if hidden == 1 { "other file" } else { "other files" }
        ));
    }
    if subs > 0 {
        parts.push(format!(
            "{} subtitle {}",
            subs,
            if subs == 1 { "file" } else { "files" }
        ));
    }
    if truncated {
        parts.push(format!("stopped after {} files", crate::files::scanner::MAX_SCANNED_FILES));
    }
    let summary = parts.join(" · ");
    let scanning = s.files_scanning();

    let mut summary_row = row()
        .key("files-summary")
        .w_full()
        .gap(6.0)
        .items_center()
        .child(icon_text(glyphs::LIST, 16.0, t.text_secondary))
        .child(
            text(summary)
                .key("files-summary-text")
                .grow(1.0)
                .wrap()
                .font(TextStyle::new(12.0, 400.0))
                .color(t.text_secondary),
        );
    if matches!(place, FilesPlace::Folder(_)) && hidden > 0 {
        summary_row = summary_row.child(
            el().key("files-toggle-hidden")
                .role("button")
                .label(if s.files_show_hidden { "Hide them".to_owned() } else { "Show some".to_owned() })
                .help(if s.files_show_hidden { "Hide them" } else { "Show some" })
                .focusable(true)
                .px(8.0)
                .py(4.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(|s: &mut State| s.files_show_hidden = !s.files_show_hidden)
                .child(text(if s.files_show_hidden { "Hide them" } else { "Show some" }).font(type_::LABEL).color(primary(dark))),
        );
    }
    let mut rescan = el().key("files-rescan")
        .role("button")
        .label(if scanning { "Scanning…".to_owned() } else { "Rescan".to_owned() })
        .help(if scanning { "Scanning…" } else { "Rescan" })
        .focusable(true)
        .px(10.0)
        .py(6.0)
        .gap(6.0)
        .items_center()
        .radius(8.0);
    if scanning {
        rescan = rescan.fill(t.control_track).child(
            row().gap(6.0).items_center()
                .child(icon_text(glyphs::LOADER, 14.0, t.text_secondary))
                .child(text("Scanning…").font(type_::LABEL).color(t.text_secondary)),
        );
    } else {
        rescan = rescan
            .fill(t.control_track)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_press(|s: &mut State| s.rescan_files_place())
            .child(row().gap(6.0).items_center()
                .child(icon_text(glyphs::REFRESH, 14.0, t.text))
                .child(text("Rescan").font(type_::LABEL).color(t.text)));
    }
    summary_row = summary_row.child(rescan);
    let mut body = col().key("files-library-content").w_full()
        .child(summary_row);

    // Hidden-files expander (folder places only, Dart files_page).
    if matches!(place, FilesPlace::Folder(_)) && s.files_show_hidden {
        if let FilesPlace::Folder(dir) = &place {
            if let Some(scan) = s.files_scans.get(dir) {
                let mut list = col().key("files-hidden-list").w_full().gap(2.0);
                for name in &scan.hidden_examples {
                    let trailing = if starsync_core::library::kind_of(name)
                        == starsync_core::library::FileKind::Video
                    {
                        "sample"
                    } else {
                        "not a video"
                    };
                    list = list.child(
                        row().w_full().gap(10.0).items_center().px(4.0).py(4.0)
                            .child(icon_text(glyphs::FILE_VIDEO, 18.0, t.text_secondary))
                            .child(text(name.clone()).grow(1.0).min_w(0.0).font(type_::BODY).color(t.text_secondary))
                            .child(text(trailing.to_owned()).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
                    );
                }
                if scan.hidden_count > scan.hidden_examples.len() {
                    list = list.child(
                        text(format!("and {} more", scan.hidden_count - scan.hidden_examples.len()))
                            .font(type_::BODY)
                            .color(t.text_secondary),
                    );
                }
                body = body.child(list);
            }
        }
    }

    if videos == 0 {
        let folder_missing = matches!(&place, FilesPlace::Folder(dir) if s.files_folder_missing(dir));
        body = body.child(if folder_missing {
            files_empty(
                t,
                glyphs::FOLDER,
                "Folder not found",
                "It may have been moved, renamed or be on a drive that is not connected.",
                None,
            )
        } else {
            files_empty(
                t,
                glyphs::SEARCH,
                "No videos here",
                "Only video files are listed (mkv, mp4, webm…).",
                None,
            )
        });
        return body;
    }

    if !lib.shows.is_empty() || !lib.movies.is_empty() {
        body = body.child(super::identification::batch(s, t, dark));
    }
    // Shows (poster grid ~170 px cards).
    if !lib.shows.is_empty() {
        body = body.child(section_header(t, "Shows", Some(lib.shows.len()), "files-section-shows"));
        body = body.child(poster_grid(s, t, dark, lib, inner_w, PosterKind::Shows));
    }
    if !lib.movies.is_empty() {
        body = body.child(section_header(t, "Movies", Some(lib.movies.len()), "files-section-movies"));
        body = body.child(poster_grid(s, t, dark, lib, inner_w, PosterKind::Movies));
    }
    if !lib.other.is_empty() {
        let title = if lib.shows.is_empty() && lib.movies.is_empty() {
            "Videos"
        } else {
            "Other videos"
        };
        body = body.child(section_header(t, title, None, "files-section-other"));
        body = body.child(other_grid(s, t, dark, lib, inner_w));
    }
    body
}

#[derive(Clone, Copy, PartialEq)]
enum PosterKind {
    Shows,
    Movies,
}

fn poster_cols(inner_w: f32) -> usize {
    ((inner_w / 170.0).floor() as i64).clamp(2, 12) as usize
}

/// Each omitted run occupies exactly the same space as its rows,
/// including internal gaps. The column supplies the boundary gaps.
fn windowed_rows(
    rows: usize,
    pitch: f32,
    range: std::ops::Range<usize>,
    mut build: impl FnMut(usize) -> El,
) -> El {
    let gap = lib_vis::CARD_GAP;
    let mut grid = col().w_full().gap(gap);
    let spacer = |count: usize| el().h(count as f32 * pitch - gap).a11y_hidden();
    if range.start > 0 {
        grid = grid.child(spacer(range.start));
    }
    for r in range.clone() {
        grid = grid.child(build(r).h(pitch - gap));
    }
    if range.end < rows {
        grid = grid.child(spacer(rows - range.end));
    }
    grid
}

fn files_grid(
    s: &State,
    key: &'static str,
    prefix: &str,
    count: usize,
    cols: usize,
    image_h: f32,
    mut card: impl FnMut(usize) -> El,
) -> El {
    // Measure each section independently. Wrapped notices and expanded
    // hidden-file lists above it change the origin of its first row.
    let viewport = s.scroll_values("files-main");
    let section = s.scroll_values(key);
    let pitch = image_h + lib_vis::CARD_TEXT_H + lib_vis::CARD_GAP;
    let rows = count.div_ceil(cols);
    let range = lib_vis::grid_rows(rows, pitch, viewport[1] - section[1], viewport[3]);
    windowed_rows(rows, pitch, range, |r| {
        let mut line = row().key(format!("{prefix}-{r}")).w_full().gap(lib_vis::CARD_GAP);
        for i in r * cols..((r + 1) * cols).min(count) {
            line = line.child(card(i));
        }
        line
    }).key(key).on_layout(move |s: &mut State, rect| {
        *s.scroll_cell(key).lock().unwrap_or_else(|e| e.into_inner()) = rect;
    })
}

fn poster_grid(s: &State, t: &tok::Theme, dark: bool, lib: &LocalLibrary, inner_w: f32, kind: PosterKind) -> El {
    let cols = poster_cols(inner_w);
    let w = (inner_w - lib_vis::CARD_GAP * (cols - 1) as f32) / cols as f32;
    match kind {
        PosterKind::Shows => files_grid(s, "files-shows-grid", "show-grid-row", lib.shows.len(), cols, w * 1.5,
            |i| show_card(s, t, dark, lib, &lib.shows[i], w)),
        PosterKind::Movies => files_grid(s, "files-movies-grid", "movie-grid-row", lib.movies.len(), cols, w * 1.5,
            |i| movie_card(s, t, dark, &lib.movies[i], w)),
    }
}

fn poster_image_el(s: &State, t: &tok::Theme, file: Option<&LocalEpisode>, w: f32, h: f32) -> El {
    let mut poster = el()
        .w(w)
        .h(h)
        .radius(12.0)
        .clip_rounded(12.0)
        .fill(t.control_track);
    if let Some(e) = file {
        if let Some(image) = super::identification::image(s, e, false).or_else(|| s.thumb_image(e.path())) {
            poster = poster.child(
                el().w_full().h_full().pixels_fit(image.pixels(), SurfaceFit::Fill).a11y_hidden(),
            );
        } else {
            poster = poster.center().child(icon_text(glyphs::FILM, 30.0, t.text_secondary));
        }
    } else {
        poster = poster.center().child(icon_text(glyphs::FILM, 30.0, t.text_secondary));
    }
    poster
}

/// Attach the viewport observer that feeds the 120 ms on-screen
/// thumb delay and cancel (Dart ThumbBuilder's visibility), plus the
/// card's on-screen tag for lazy auto matching when given.
fn observe_thumb_tag(el: El, path: &str, card_tag: Option<String>) -> El {
    let observed = path.to_owned();
    let tag = card_tag.clone();
    let unmounted = path.to_owned();
    el.on_intersection(
        rune::IntersectionSpec::default(),
        move |s: &mut State, entry: rune::IntersectionEntry, _tx: &mut Tx| {
            if entry.is_intersecting && entry.intersection_ratio > 0.0 {
                let pos = entry.target_rect[1] * 10000.0 + entry.target_rect[0];
                s.thumb_shown(&observed, s.ui_clock, pos);
                if let Some(tag) = &tag {
                    s.files_visible_cards.insert(tag.clone());
                }
            } else {
                s.thumb_hidden(&observed);
                if let Some(tag) = &tag {
                    s.files_visible_cards.remove(tag);
                }
            }
        },
    ).on_unmount(move |s: &mut State, _: &mut Tx| {
        // A large scroll jump can remove a row before the intersection
        // observer reports its exit. Release cache pins in that case.
        if s.thumb_visible.contains(&unmounted) {
            s.thumb_hidden(&unmounted);
        }
        if let Some(tag) = &card_tag {
            s.files_visible_cards.remove(tag);
        }
    })
}

fn observe_thumb(el: El, path: &str) -> El {
    observe_thumb_tag(el, path, None)
}

fn show_card(s: &State, t: &tok::Theme, dark: bool, lib: &LocalLibrary, show: &LocalShow, card_w: f32) -> El {
    let prim = primary(dark);
    let last = s.files_last_played(lib, show);
    let next = show.next_after(last.as_deref());
    let subtitle = if last.is_none() {
        let n = show.episode_count();
        format!("{n} {}", if n == 1 { "episode" } else { "episodes" })
    } else if let Some(next) = &next {
        format!("Next: {}", episode_number(&next.episode))
    } else {
        "Watched to the end".to_owned()
    };
    let playing = s
        .now_playing_file
        .as_ref()
        .is_some_and(|p| show.files().iter().any(|e| e.path() == p));
    let first = show.seasons.first().and_then(|season| season.episodes.first());
    let poster_h = card_w * 1.5;
    let mut poster = poster_image_el(s, t, first, card_w, poster_h);
    if playing {
        poster = poster.border(2.0, prim);
    } else {
        poster = poster
            .border(2.0, Color::TRANSPARENT)
            .hover_border(t.text_secondary)
            .hover_motion(
                rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
                rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
            );
    }
    let show_key = show.key.clone();
    let show_title_tip = s
        .identification
        .show_match(show)
        .map_or_else(|| show.title.clone(), |m| m.entry.title.clone());
    let show_key_menu = show.key.clone();
    let next_menu = next.as_ref().map(|n| {
        let path = n.episode.path().to_owned();
        let what = if n.episode.season.is_none() {
            format!("Episode {}", n.episode.episode.unwrap_or_default())
        } else {
            episode_number(&n.episode)
        };
        (path, what)
    });
    let mut card = col()
        .key(format!("showcard:{}", show.key))
        .role("button")
        .label(show.title.clone())
        .help(show_title_tip)
        .focusable(true)
        .a11y_selected(playing)
        .w(card_w)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| s.open_files_show(&show_key))
        .on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
            match &next_menu {
                Some((path, what)) => s.open_files_menu_at(
                    p.x,
                    p.y,
                    Some(path.clone()),
                    Some(what.clone()),
                    Some(show_key_menu.clone()),
                ),
                None => s.open_files_menu_at(p.x, p.y, None, None, Some(show_key_menu.clone())),
            }
        })
        .child(poster)
        .child(
            col().w_full().gap(1.0).pt(6.0)
                .child(text(s.identification.show_match(show).map_or_else(|| show.title.clone(), |m| m.entry.title.clone())).key(format!("showcard-title-{}", show.key))
                    .font(TextStyle::new(13.0, 600.0))
                    .color(if playing { prim } else { t.text }))
                .child(text(subtitle).key(format!("showcard-sub-{}", show.key))
                    .font(TextStyle::new(12.0, 400.0))
                    .color(t.text_secondary)),
        );
    if let Some(first) = first {
        card = observe_thumb_tag(card, first.path(), Some(format!("show:{}", show.key)));
    }
    card
}

fn movie_card(s: &State, t: &tok::Theme, dark: bool, movie: &LocalEpisode, card_w: f32) -> El {
    let prim = primary(dark);
    let playing = s.now_playing_file.as_deref() == Some(movie.path());
    let movie_match = super::identification::matched(s, movie);
    let title = movie_match
        .map(|m| m.entry.title.clone())
        .unwrap_or_else(|| clean_title(&movie.parsed));
    let mut sub_parts: Vec<String> = Vec::new();
    if movie.movie_number.is_some() {
        sub_parts.push(movie.label());
    }
    if let Some(y) = movie_match.and_then(|m| m.entry.year) {
        sub_parts.push(y.to_string());
    } else if let Some(y) = movie.parsed.year {
        sub_parts.push(y.to_string());
    }
    sub_parts.push(format_size(movie.file.size));
    let subtitle = sub_parts.join(" · ");
    let poster_h = card_w * 1.5;
    let mut poster = poster_image_el(s, t, Some(movie), card_w, poster_h);
    if playing {
        poster = poster.border(2.0, prim);
    } else {
        poster = poster
            .border(2.0, Color::TRANSPARENT)
            .hover_border(t.text_secondary)
            .hover_motion(
                rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
                rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
            );
    }
    let path = movie.path().to_owned();
    let path_menu = path.clone();
    let card = col()
        .key(format!("moviecard:{}", movie.path()))
        .role("button")
        .label(title.clone())
        .help(title.clone())
        .focusable(true)
        .a11y_selected(playing)
        .w(card_w)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| s.play_file_path(&path))
        .on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
            s.open_files_menu_at(p.x, p.y, Some(path_menu.clone()), None, None);
        })
        .child(poster)
        .child(
            col().w_full().gap(1.0).pt(6.0)
                .child(text(title).font(TextStyle::new(13.0, 600.0)).color(if playing { prim } else { t.text }))
                .child(text(subtitle).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
        );
    observe_thumb_tag(card, movie.path(), Some(format!("movie:{}", movie.path())))
}

fn other_grid(s: &State, t: &tok::Theme, dark: bool, lib: &LocalLibrary, inner_w: f32) -> El {
    let cols = ((inner_w / 240.0).floor() as i64).clamp(2, 8) as usize;
    let card_w = (inner_w - 12.0 * (cols - 1) as f32) / cols as f32;
    files_grid(s, "files-other-grid", "other-row", lib.other.len(), cols, card_w * 9.0 / 16.0,
        |i| video_card(s, t, dark, &lib.other[i], card_w, i))
}

fn video_card(s: &State, t: &tok::Theme, dark: bool, video: &LocalEpisode, card_w: f32, index: usize) -> El {
    let prim = primary(dark);
    let starting = s.files_starting.as_deref() == Some(video.path());
    let playing = !starting && s.now_playing_file.as_deref() == Some(video.path());
    let frame_h = card_w * 9.0 / 16.0;
    let mut frame = el()
        .w(card_w)
        .h(frame_h)
        .radius(12.0)
        .clip_rounded(12.0)
        .fill(t.control_track);
    if let Some(image) = s.thumb_image(video.path()) {
        frame = frame.child(
            el().w_full().h_full().pixels_fit(image.pixels(), SurfaceFit::Fill).a11y_hidden(),
        );
    } else {
        frame = frame.center().child(icon_text(glyphs::VIDEO, 24.0, t.text_secondary));
    }
    if let Some(ms) = s.thumb_duration_ms(video.path()) {
        if ms > 0 {
            frame = frame.child(
                el().key(format!("video-duration-{index}"))
                    .absolute(card_w - 52.0, frame_h - 24.0)
                    .px(5.0)
                    .py(1.0)
                    .radius(4.0)
                    .fill(Color { r: 0.05, g: 0.05, b: 0.05, a: 0.85 })
                    .child(text(format_duration_secs(ms as f64 / 1000.0))
                        .font(TextStyle::new(11.0, 400.0))
                        .color(Color::WHITE)),
            );
        }
    }
    if playing {
        frame = frame.border(2.0, prim);
    }
    if starting || playing {
        let overlay = el()
            .key(format!(
                "video-{}-{index}",
                if starting { "starting" } else { "playing" }
            ))
            .absolute(0.0, 0.0)
            .size(card_w, frame_h)
            .radius(12.0)
            .fill(Color { r: 0.0, g: 0.0, b: 0.0, a: 0.38 })
            .center()
            .child(if starting {
                icon_text(glyphs::LOADER, 28.0, Color::WHITE)
            } else {
                icon_text(glyphs::AUDIO, 32.0, Color::WHITE)
            });
        frame = frame.child(overlay);
    }
    let path = video.path().to_owned();
    let path_menu = path.clone();
    let card = col()
        .key(format!("videocard:{}", video.path()))
        .role("button")
        .label(clean_title(&video.parsed))
        .help(clean_title(&video.parsed))
        .focusable(true)
        .a11y_selected(playing)
        .w(card_w)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| s.play_file_path(&path))
        .on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
            s.open_files_menu_at(p.x, p.y, Some(path_menu.clone()), None, None);
        })
        .child(frame)
        .child(
            col().w_full().gap(1.0).pt(6.0)
                .child(text(clean_title(&video.parsed))
                    .key(format!("videocard-title-{index}"))
                    .font(TextStyle::new(13.0, 600.0))
                    .color(if playing { prim } else { t.text }))
                .child(text(format_size(video.file.size))
                    .font(TextStyle::new(12.0, 400.0))
                    .color(t.text_secondary)),
        );
    observe_thumb(card, video.path())
}

// -- show page ----------------------------------------------------------

fn files_show_page(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    lib: &LocalLibrary,
    show: &LocalShow,
    narrow: bool,
    inner_w: f32,
) -> El {
    let prim = primary(dark);
    let back_label = match &s.files_place {
        FilesPlace::Library => "Library".to_owned(),
        FilesPlace::Folder(dir) => base_name(dir),
        FilesPlace::Recent => "Library".to_owned(),
    };
    let last = s.files_last_played(lib, show);
    let next = show.next_after(last.as_deref());
    let started = last.is_some();

    let mut body = col().key(format!("showpage:{}", show.key)).w_full().gap(10.0);

    body = body.child(
        el().key("show-back")
            .role("button")
            .label(back_label.clone())
            .help(back_label.clone())
            .focusable(true)
            .px(10.0)
            .py(6.0)
            .radius(8.0)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_press(|s: &mut State| s.close_files_show())
            .child(text(back_label).font(type_::LABEL).color(prim)),
    );
    if narrow {
        body = body.child(files_chips(s, t, dark));
    }

    // Season chips.
    let chosen: Option<i32> = match s.files_season_pick {
        Some(pick) => pick,
        None => next
            .as_ref()
            .map(|n| n.episode.season)
            .unwrap_or_else(|| show.seasons.first().and_then(|x| x.number)),
    };
    let first = show.season(chosen).or_else(|| show.seasons.first()).and_then(|season| season.episodes.first());
    let show_m = s.identification.show_match(show);
    let lookup_busy = s.identification.is_show_busy(&show.key);
    // Header banner: use a frame until artwork is decoded.
    let banner_h = (inner_w * 0.28).clamp(220.0, 340.0);
    let mut meta_parts: Vec<String> = Vec::new();
    if show.seasons.len() > 1 {
        meta_parts.push(format!("{} seasons", show.seasons.len()));
    }
    let count = show.episode_count();
    meta_parts.push(format!("{count} {}", if count == 1 { "episode" } else { "episodes" }));
    if !show.extras.is_empty() {
        meta_parts.push(format!("{} extras", show.extras.len()));
    }
    if !show.movies.is_empty() {
        meta_parts.push(format!("{} movies", show.movies.len()));
    }
    if let Some(group) = &show.group {
        meta_parts.push(group.clone());
    }
    if show.folders.len() > 1 {
        meta_parts.push(format!("in {} folders", show.folders.len()));
    }
    let meta_line = meta_parts.join(" · ");

    let (next_label, next_path) = match &next {
        None => ("Watched to the end".to_owned(), None),
        Some(n) => {
            let label = if let Some(gap) = &n.skipped {
                let _ = gap;
                if started {
                    format!("Skip to {}", n.episode.episode.unwrap_or_default())
                } else {
                    format!("Start at {}", n.episode.episode.unwrap_or_default())
                }
            } else if started {
                format!("Next: {}", episode_number(&n.episode))
            } else {
                format!("Play: {}", episode_number(&n.episode))
            };
            (label, Some(n.episode.path().to_owned()))
        }
    };

    let title = show_m
        .map(|m| m.entry.title.clone())
        .unwrap_or_else(|| show.title.clone());
    let match_line = if let Some(m) = show_m {
        let e = m.entry;
        let mut what: Vec<String> = Vec::new();
        if !e.format.is_empty() {
            what.push(e.format.replace('_', " "));
        }
        if let Some(y) = e.year {
            what.push(y.to_string());
        }
        if let Some(n) = e.episodes {
            what.push(format!("{n} eps"));
        }
        let shown_name = if !e.romaji.is_empty() && e.romaji != e.title {
            e.romaji.clone()
        } else {
            e.title.clone()
        };
        let mut line = format!(
            "AniList: {shown_name}{}",
            if what.is_empty() { String::new() } else { format!(" ({})", what.join(", ")) }
        );
        if e.title != show.title {
            line.push_str(&format!(" · files say \"{}\"", show.title));
        }
        line
    } else if lookup_busy {
        "Looking it up on AniList…".to_owned()
    } else {
        "Not matched on AniList".to_owned()
    };
    let mut title_row = row().w_full().gap(8.0).items_center()
        .child(text(title).key("show-title").font(TextStyle::new(24.0, 600.0)).color(t.text).grow(1.0).min_w(0.0).wrap());
    if let Some(scope) = show_m.and_then(|m| m.pinned) {
        let pill_label = match scope {
            crate::state::identification::PinScope::Folder => "pinned for this folder",
            crate::state::identification::PinScope::Show => "pinned",
        };
        title_row = title_row.child(
            el().key("show-pin-pill")
                .px(8.0)
                .py(2.0)
                .radius(999.0)
                .fill(prim.alpha(0.22))
                .child(text(pill_label).key("show-pin-pill-text").font(TextStyle::new(11.0, 600.0)).color(prim)),
        );
    }
    let mut header_texts = col().grow(1.0).min_w(0.0).gap(2.0)
        .child(title_row)
        .child(text(meta_line).key("show-meta").font(type_::BODY).color(t.text_secondary))
        .child(text(match_line).key("show-match-line").w_full().wrap().max_lines(2).font(type_::LABEL).color(t.text_secondary));
    if let Some(n) = &next {
        if let Some(gap) = &n.skipped {
            let prompt = if started {
                format!("{} — skip to {}?", missing_text(gap), n.episode.episode.unwrap_or_default())
            } else {
                format!("{} — start at {}?", missing_text(gap), n.episode.episode.unwrap_or_default())
            };
            header_texts = header_texts.child(
                row().key("show-skip-prompt").gap(6.0).items_center().pt(8.0)
                    .child(icon_text(glyphs::INFO, 16.0, prim))
                    .child(text(prompt).font(type_::BODY).color(prim)),
            );
        }
    }
    let mut play_btn = el().key("show-next")
        .role("button")
        .label(next_label.clone())
        .help(next_label.clone())
        .focusable(true)
        .px(14.0)
        .py(8.0)
        .radius(8.0);
    if let Some(path) = next_path {
        play_btn = play_btn
            .fill(prim)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .on_press(move |s: &mut State| s.play_file_path(&path))
            .child(row().gap(7.0).items_center()
                .child(icon_text(glyphs::PLAY, 16.0, Color::WHITE))
                .child(text(next_label).font(type_::LABEL).color(Color::WHITE)));
    } else {
        play_btn = play_btn
            .fill(t.control_track)
            .child(text(next_label).font(type_::LABEL).color(t.text_secondary));
    }
    let show_wrong = show.clone();
    let show_numbers = show.clone();
    let wrong_btn = el().key("show-wrong-show")
        .role("button")
        .label("Wrong show?".to_owned())
        .help("Wrong show?")
        .focusable(true)
        .px(14.0)
        .py(8.0)
        .radius(8.0)
        .border(1.0, t.separator)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| s.open_wrong_show_dialog(&show_wrong))
        .child(row().gap(7.0).items_center()
            .child(icon_text(glyphs::SEARCH, 16.0, t.text))
            .child(text("Wrong show?").font(type_::LABEL).color(t.text)));
    let numbers_btn = el().key("show-episode-numbers")
        .role("button")
        .label("Episode numbers…".to_owned())
        .help("Episode numbers…")
        .focusable(true)
        .px(14.0)
        .py(8.0)
        .radius(8.0)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| s.open_episode_numbers_dialog(&show_numbers))
        .child(text("Episode numbers…").font(type_::LABEL).color(t.text));
    header_texts = header_texts
        .child(el().h(10.0).a11y_hidden())
        .child(row().gap(8.0).flex_wrap().child(play_btn).child(wrong_btn).child(numbers_btn));

    let mut banner = el()
        .key("show-banner")
        .w_full()
        .h(banner_h)
        .radius(12.0)
        .clip_rounded(12.0)
        .fill(t.control_track);
    let banner_img = show_m
        .and_then(|m| m.entry.banner.as_deref().or(m.entry.cover.as_deref()))
        .and_then(|url| s.poster(url))
        .or_else(|| first.and_then(|e| s.thumb_image(e.path())));
    if let Some(image) = banner_img {
        banner = banner.child(
            el().absolute(0.0, 0.0).w_full().h_full()
                .pixels_fit(image.pixels(), SurfaceFit::Fill)
                .a11y_hidden(),
        );
    }
    let mut header = row().w_full().items_start().gap(18.0);
    if inner_w > 560.0 {
        if let Some(cover) = show_m.and_then(|m| m.entry.cover.as_deref()).and_then(|url| s.poster(url)) {
            let h = banner_h - 40.0;
            header = header.child(
                el().key("show-cover").size(h * 2.0 / 3.0, h).clip_rounded(8.0)
                    .pixels_fit(cover.pixels(), SurfaceFit::Fill).a11y_hidden(),
            );
        }
    }
    banner = banner
        .child(el().absolute(0.0, 0.0).w_full().h_full().fill(t.bg.alpha(0.78)).a11y_hidden())
        .child(
            el().absolute(0.0, 0.0).w_full().h_full().padding(20.0)
                .child(header.child(header_texts)),
        );
    body = body.child(banner);
    if let Some(e) = first {
        body = body.child(super::identification::panel(s, t, dark, e));
    }

    if show.seasons.len() > 1 {
        let mut chips = row().key("show-seasons").w_full().gap(8.0).pt(14.0);
        for season in &show.seasons {
            let selected = season.number == chosen;
            let number = season.number;
            let chip_key = match number {
                Some(n) => format!("season-chip-{n}"),
                None => "season-chip-abs".to_owned(),
            };
            chips = chips.child(
                el().key(chip_key)
                    .role("button")
                    .label(season.title())
                    .focusable(true)
                    .a11y_selected(selected)
                    .px(10.0)
                    .py(5.0)
                    .radius(16.0)
                    .fill(if selected { prim.alpha(0.25) } else { t.control_track })
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_press(move |s: &mut State| s.files_season_pick = Some(number))
                    .child(text(season.title()).font(type_::LABEL).color(if selected { prim } else { t.text_secondary })),
            );
        }
        body = body.child(chips.min_w(0.0).scroll_x());
    }

    let season = show
        .season(chosen)
        .or_else(|| show.seasons.first());
    if let Some(season) = season {
        body = body.child(section_header(t, &season.title(), Some(season.distinct().len()), "show-section-season"));
        let mut rows = col().key("show-episodes").w_full().gap(2.0);
        let mut expect = 1i32;
        for e in &season.episodes {
            let n = e.episode.unwrap_or_default();
            if let Some(gap) = season.gaps.iter().find(|g| g.first >= expect && g.last < n) {
                rows = rows.child(gap_row(t, &missing_text(gap)));
            }
            if n >= expect {
                expect = n + 1;
            }
            // Dart: offset per season, "12. Name" when AniList knows
            // the episode title, else "Episode 12".
            let number = n.saturating_add(s.identification.offset_of(e));
            let title = match super::identification::matched(s, e)
                .and_then(|m| m.entry.titles.get(&number).cloned())
            {
                Some(name) => format!("{number}. {name}"),
                None => format!("Episode {number}"),
            };
            rows = rows.child(file_row(s, t, dark, e, &title, e.name(), true, None));
        }
        if let Some(gap) = season.gaps.iter().find(|g| g.first >= expect) {
            rows = rows.child(gap_row(t, &missing_text(gap)));
        }
        body = body.child(rows);
    }

    if !show.extras.is_empty() {
        body = body.child(section_header(t, "Extras", Some(show.extras.len()), "show-section-extras"));
        let mut rows = col().key("show-extras").w_full().gap(2.0);
        for e in &show.extras {
            rows = rows.child(file_row(s, t, dark, e, &e.label(), e.name(), true, None));
        }
        body = body.child(rows);
    }
    if !show.movies.is_empty() {
        let title = if show.movies.len() == 1 { "Movie" } else { "Movies" };
        body = body.child(section_header(t, title, Some(show.movies.len()), "show-section-movies"));
        let mut rows = col().key("show-movies").w_full().gap(2.0);
        for e in &show.movies {
            rows = rows.child(file_row(s, t, dark, e, &e.label(), e.name(), true, None));
        }
        body = body.child(rows);
    }
    body
}

fn gap_row(t: &tok::Theme, text_str: &str) -> El {
    row()
        .key(format!("gap:{text_str}"))
        .w_full()
        .gap(10.0)
        .items_center()
        .px(20.0)
        .py(6.0)
        .child(icon_text(glyphs::VIDEO, 18.0, t.text_secondary))
        .child(
            text(text_str.to_owned())
                .grow(1.0)
                .font(TextStyle::new(13.0, 400.0))
                .color(t.text_secondary),
        )
}

/// One file as a row (file_tiles.dart `FileRow`): 80x45 thumb, play
/// state, title/subtitle, duration+size meta — plus the brief's
/// progress bar + watched check (flagged deviation).
#[allow(clippy::too_many_arguments)]
fn file_row(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    e: &LocalEpisode,
    title: &str,
    subtitle: &str,
    indent: bool,
    remove_key: Option<String>,
) -> El {
    let prim = primary(dark);
    let path = e.path().to_owned();
    let starting = s.files_starting.as_deref() == Some(e.path());
    let playing = !starting && s.now_playing_file.as_deref() == Some(e.path());
    let duration_ms = s.thumb_duration_ms(e.path());
    let runtime = duration_ms.map(|ms| ms as f64 / 1000.0).unwrap_or(0.0);
    let progress = s.watch_store.progress_of(e.path(), runtime);
    let played = s.watch_store.is_played(e.path());

    let mut thumb = el()
        .key(format!("row-thumb:{path}"))
        .w(80.0)
        .h(45.0)
        .radius(6.0)
        .clip_rounded(6.0)
        .fill(t.control_track);
    if let Some(image) = s.thumb_image(e.path()) {
        thumb = thumb.child(
            el().w_full().h_full().pixels_fit(image.pixels(), SurfaceFit::Fill).a11y_hidden(),
        );
    } else {
        thumb = thumb.center().child(icon_text(glyphs::VIDEO, 16.0, t.text_secondary));
    }

    let mut title_row = row().key(format!("row-title:{path}")).gap(8.0).items_center().child(
        text(title.to_owned())
            .grow(1.0)
            .min_w(0.0)
            .truncate()
            .font(TextStyle::new(13.0, 600.0))
            .color(if playing { prim } else { t.text }),
    );
    if playing {
        title_row = title_row.child(
            el().key(format!("now-playing:{path}"))
                .px(6.0)
                .py(1.0)
                .radius(999.0)
                .fill(prim.alpha(0.22))
                .child(text("now playing").font(TextStyle::new(10.0, 600.0)).color(prim)),
        );
    }
    let mut texts = col().grow(1.0).min_w(0.0).gap(1.0)
        .child(title_row)
        .child(text(subtitle.to_owned()).truncate().font(TextStyle::new(12.0, 400.0)).color(t.text_secondary));
    if progress > 0.01 {
        let p = progress.clamp(0.0, 1.0) as f32;
        texts = texts.child(
            el().key(format!("row-progress:{path}"))
                .w_full()
                .h(3.0)
                .radius(2.0)
                .clip_rounded(2.0)
                .fill(t.control_track)
                .a11y_hidden()
                .child(
                    row().w_full().h_full()
                        .child(el().grow(p.max(0.001)).h_full().fill(prim).a11y_hidden())
                        .child(el().grow((1.0 - p).max(0.001)).h_full().a11y_hidden()),
                ),
        );
    }

    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(ms) = duration_ms {
        if ms > 0 {
            meta_parts.push(format_duration_secs(ms as f64 / 1000.0));
        }
    }
    if e.file.size > 0 {
        meta_parts.push(format_size(e.file.size));
    }
    let meta = meta_parts.join(" · ");

    let path_press = path.clone();
    let path_menu = path.clone();
    let mut row_el = row()
        .key(format!("filerow:{path}"))
        .role("button")
        .label(title.to_owned())
        .help(title.to_owned())
        .focusable(true)
        .a11y_selected(playing)
        .w_full()
        .px(if indent { 20.0 } else { 4.0 })
        .pr(8.0)
        .py(5.0)
        .gap(10.0)
        .items_center()
        .radius(10.0)
        .fill(if playing { prim.alpha(0.08) } else { Color::TRANSPARENT })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| s.play_file_path(&path_press))
        .on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
            s.open_files_menu_at(p.x, p.y, Some(path_menu.clone()), None, None);
        })
        .child(thumb)
        .child(
            el().w(20.0).h(20.0).center().child(if starting {
                icon_text(glyphs::LOADER, 16.0, t.text_secondary)
                    .key(format!("row-starting:{path}"))
            } else {
                icon_text(
                    if playing { glyphs::AUDIO } else { glyphs::PLAY },
                    18.0,
                    if playing { prim } else { t.text_secondary },
                )
                .key(format!("row-play:{path}"))
            }),
        )
        .child(texts);
    if !meta.is_empty() {
        row_el = row_el.child(
            text(meta)
                .key(format!("row-meta:{path}"))
                .font(TextStyle::new(12.0, 400.0))
                .color(t.text_secondary),
        );
    }
    if played {
        row_el = row_el.child(
            el().key(format!("row-watched:{path}")).a11y_hidden()
                .child(icon_text(glyphs::CHECK, 16.0, Color { r: 0.4, g: 1.0, b: 0.65, a: 1.0 })),
        );
    }
    if let Some(rk) = remove_key {
        let path_owned = path.clone();
        row_el = row_el.child(
            el().key(rk)
                .role("button")
                .label("Remove from recent".to_owned())
                .help("Remove from recent")
                .focusable(true)
                .px(6.0)
                .py(4.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(move |s: &mut State| s.settings.remove_recent_file(&path_owned))
                .child(icon_text(glyphs::CLOSE, 15.0, t.text_secondary)),
        );
    }
    observe_thumb(row_el, e.path())
}

// -- recent -------------------------------------------------------------

fn files_recent(s: &State, t: &tok::Theme, dark: bool) -> El {
    if s.settings.recent_files.is_empty() {
        return files_empty(
            t,
            glyphs::LIBRARY,
            "Nothing played yet",
            "Add a folder with your videos, or Browse for a single file.",
            Some(add_folder_button(t, dark)),
        );
    }
    let mut list = col().key("files-recent").w_full().gap(2.0);
    for (index, path) in s.settings.recent_files.iter().enumerate() {
        let e = s.file_details_episode(path);
        let meta = s.files_recent_meta(path);
        let exists = meta.exists;
        let episode_like = e.kind == LocalKind::Episode || e.kind == LocalKind::Extra;
        let title = if episode_like {
            format!("{} · {}", e.title, e.label())
        } else if e.kind == LocalKind::Other {
            clean_title(&e.parsed)
        } else {
            e.title.clone()
        };
        let subtitle = if !exists {
            "File not found".to_owned()
        } else if episode_like {
            e.name().to_owned()
        } else {
            base_name(e.folder())
        };
        let mut row_ep = e.clone();
        if exists && meta.size > 0 {
            row_ep.file.size = meta.size;
        }
        list = list.child(file_row(
            s, t, dark, &row_ep, &title, &subtitle, false,
            Some(format!("recent-remove-{index}")),
        ));
    }
    list
}
