//! The Schedule tab: Dart `schedule/ui/schedule_page.dart`,
//! `schedule_card.dart` and `requests_sheet.dart` geometry and states.
//! Centred header toolbar over a horizontally scrolling board of 28
//! day columns (252 pt day width, 12 pt gap). Scroll mode gives each
//! day its own vertical card scroll exactly like Flutter. Wrap mode
//! keeps the same horizontal board but packs a day's cards column-major
//! into extra card columns inside that day so they fit the board height
//! without an inner vertical scroll; widened day blocks stay in sequence
//! on the horizontal strip.

use super::{
    day_column_key, day_head_key,
    store::{kept_schedule_is_old, kept_when},
    *,
};
use crate::state::State;
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::{
    PopTransition,
    argb,
    icons::{glyphs, icon_text},
    primary,
    theme,
};
use chrono::{Datelike, Local, NaiveDate};
use rune::{
    Color, El, LoopSpec, PointerKind, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, row, text, tok,
};
use std::borrow::Cow;
use std::f32::consts::FRAC_PI_4;

pub(crate) const NORMAL_POSTER_W: f32 = 84.0;
pub(crate) const NORMAL_POSTER_H: f32 = 120.0;
pub(crate) const COMPACT_POSTER_W: f32 = 34.0;
pub(crate) const COMPACT_POSTER_H: f32 = 48.0;
const WAITING_HINT: &str = "Aired in Japan; downloads automatically when a release appears";
const NO_FLOW_HINT: &str = "Link the Jellyfin server AnimeFlow runs on to use requests";

fn green_accent() -> Color {
    argb(0xFF69F0AE)
}
fn green_accent_400() -> Color {
    argb(0xFF00E676)
}
fn amber() -> Color {
    argb(0xFFFFC107)
}
fn amber_200() -> Color {
    argb(0xFFFFE082)
}
fn blue_accent() -> Color {
    argb(0xFF40C4FF)
}
fn red_accent() -> Color {
    argb(0xFFFF5252)
}
fn orange_accent() -> Color {
    argb(0xFFFFAB40)
}
fn grey() -> Color {
    argb(0xFF9E9E9E)
}
fn blue_grey() -> Color {
    argb(0xFF607D8B)
}

fn parse_hex(s: &str) -> Option<Color> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(argb(0xFF00_0000 | v))
}

fn clock_text(t: chrono::DateTime<Local>) -> String {
    t.format("%H:%M").to_string()
}

pub(super) fn countdown_text(at: chrono::DateTime<Local>, now: chrono::DateTime<Local>) -> String {
    let d = at - now;
    if d.num_seconds() < 0 {
        return "aired".into();
    }
    let days = d.num_days();
    let hours = d.num_hours();
    let minutes = d.num_minutes();
    if days > 0 {
        format!("in {}d {}h", days, d.num_hours() % 24)
    } else if hours > 0 {
        format!("in {}h {}m", hours, d.num_minutes() % 60)
    } else {
        format!("in {}m", minutes)
    }
}

fn ago_text(t: chrono::DateTime<Local>, now: chrono::DateTime<Local>) -> String {
    let m = (now - t).num_minutes();
    if m < 1 {
        "just now".into()
    } else if m < 60 {
        format!("{m} min ago")
    } else {
        format!("{} h ago", m / 60)
    }
}

struct Badge {
    label: String,
    color: Color,
    glyph: &'static str,
    hint: Option<String>,
}

fn effective_kind(e: &Entry, _now: chrono::DateTime<Local>) -> StatusKind {
    e.kind
}

fn waiting(e: &Entry, now: chrono::DateTime<Local>, kind: StatusKind) -> bool {
    kind == StatusKind::Missing
        || (kind == StatusKind::Upcoming
            && e.tracked
            && e.airing.time.with_timezone(&Local) <= now)
}

fn status_badge(e: &Entry, now: chrono::DateTime<Local>) -> Badge {
    let kind = effective_kind(e, now);
    if waiting(e, now, kind) {
        if let Some(reason) = e.reason.as_deref() {
            let searched = e
                .last_searched
                .map(|t| format!(" · searched {}", ago_text(t.with_timezone(&Local), now)))
                .unwrap_or_default();
            return Badge {
                label: "release rejected".into(),
                color: orange_accent(),
                glyph: glyphs::CANCEL,
                hint: Some(format!("{reason}{searched}")),
            };
        }
        let (label, hint) = match e.last_searched {
            Some(t) => (
                format!("waiting · searched {}", ago_text(t.with_timezone(&Local), now)),
                WAITING_HINT.to_owned(),
            ),
            None => ("waiting for release".into(), WAITING_HINT.to_owned()),
        };
        return Badge {
            label,
            color: amber_200(),
            glyph: glyphs::HOURGLASS,
            hint: Some(hint),
        };
    }
    match kind {
        StatusKind::Available => Badge {
            label: "on Jellyfin".into(),
            color: green_accent(),
            glyph: glyphs::CHECK,
            hint: None,
        },
        StatusKind::Downloading => Badge {
            label: match e.progress {
                Some(p) => format!("downloading {:.0}%", p * 100.0),
                None => "downloading".into(),
            },
            color: blue_accent(),
            glyph: glyphs::CLOUD_DOWNLOAD,
            hint: None,
        },
        StatusKind::Upcoming => Badge {
            label: countdown_text(e.airing.time.with_timezone(&Local), now),
            color: amber(),
            glyph: glyphs::CLOCK,
            hint: None,
        },
        StatusKind::Missing => Badge {
            label: "waiting for release".into(),
            color: amber_200(),
            glyph: glyphs::HOURGLASS,
            hint: None,
        },
        StatusKind::Failed => Badge {
            label: match e.reason.as_deref() {
                Some(reason) if !reason.is_empty() => format!("failed · {reason}"),
                _ => "failed".into(),
            },
            color: red_accent(),
            glyph: glyphs::ALERT,
            hint: None,
        },
        StatusKind::Unmonitored => Badge {
            label: "not monitored".into(),
            color: grey(),
            glyph: glyphs::EYE_OFF,
            hint: None,
        },
        StatusKind::NotTracked => Badge {
            label: "not in AnimeFlow".into(),
            color: grey(),
            glyph: glyphs::GLOBE,
            hint: None,
        },
        StatusKind::InLibrary => Badge {
            label: "on Jellyfin".into(),
            color: green_accent(),
            glyph: glyphs::LIBRARY,
            hint: None,
        },
        StatusKind::NotOnJellyfin => Badge {
            label: "aired · not on Jellyfin yet".into(),
            color: grey(),
            glyph: glyphs::HOURGLASS,
            hint: None,
        },
        StatusKind::Aired => Badge {
            label: "aired".into(),
            color: grey(),
            glyph: glyphs::CHECK,
            hint: None,
        },
    }
}

fn request_color(status: &str) -> Color {
    match status {
        "pending" | "searching" => amber(),
        "approved" => blue_accent(),
        "rejected" | "failed" => red_accent(),
        "done" => green_accent(),
        _ => grey(),
    }
}

fn pill(key: Option<&str>, label: &str, color: Color) -> El {
    let mut p = el()
        .px(6.0)
        .py(1.0)
        .radius(6.0)
        .fill(color.alpha(0.15));
    if let Some(key) = key {
        p = p.key(key.to_owned());
    }
    p.child(
        text(label.to_owned())
            .font(TextStyle::new(10.0, 600.0))
            .color(color),
    )
}

fn filter_segment(
    key: &str,
    label: &str,
    glyph: &'static str,
    selected: bool,
    filter: Filter,
    t: &tok::Theme,
    dark: bool,
) -> El {
    let prim = primary(dark);
    el().key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .a11y_selected(selected)
        .px(11.0)
        .py(8.0)
        .fill(if selected {
            prim.alpha(0.24)
        } else {
            Color::TRANSPARENT
        })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(move |s: &mut State| {
            s.schedule.filter = filter;
            s.schedule.filter_picked = true;
        })
        .child(
            row()
                .gap(6.0)
                .items_center()
                .child(icon_text(
                    glyph,
                    16.0,
                    if selected { prim } else { t.text_secondary },
                ))
                .child(
                    text(label.to_owned())
                        .font(TextStyle::new(13.0, if selected { 600.0 } else { 400.0 }))
                        .color(if selected { prim } else { t.text }),
                ),
        )
}

fn filter_chip(
    key: &str,
    label: &str,
    selected: bool,
    t: &tok::Theme,
    dark: bool,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let prim = primary(dark);
    let mut inner = row().gap(5.0).items_center();
    if selected {
        inner = inner.child(icon_text(glyphs::CHECK, 15.0, t.text));
    }
    inner = inner.child(
        text(label.to_owned())
            .font(TextStyle::new(13.0, 500.0))
            .color(t.text),
    );
    el().key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .a11y_selected(selected)
        .px(11.0)
        .py(8.0)
        .radius(9.0)
        .fill(if selected {
            prim.alpha(0.20)
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if selected {
                prim.alpha(0.45)
            } else {
                t.separator
            },
        )
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(press)
        .child(inner)
}

fn outlined_label(
    key: &str,
    label: &str,
    glyph: &'static str,
    t: &tok::Theme,
    dark: bool,
    enabled: bool,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let prim = primary(dark);
    let fg = if enabled { prim } else { t.text_secondary.alpha(0.6) };
    let mut b = el()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(enabled)
        .px(12.0)
        .py(7.0)
        .radius(18.0)
        .fill(Color::TRANSPARENT)
        .border(
            1.0,
            if enabled {
                t.text_secondary.alpha(0.35)
            } else {
                t.separator
            },
        );
    if enabled {
        b = b.cursor(rune::Cursor::Pointer).hover(ix::HOVER).pressable().on_press(press);
    } else {
        b = b.disabled(true);
    }
    b.child(
        row()
            .gap(6.0)
            .items_center()
            .child(icon_text(glyph, 18.0, fg))
            .child(text(label.to_owned()).font(TextStyle::new(13.0, 500.0)).color(fg)),
    )
}

fn header(s: &State, t: &tok::Theme, dark: bool) -> El {
    let now = Local::now();
    let b = &s.schedule;
    let snapshot = b.snapshot.as_ref();
    let me = snapshot.and_then(|s| s.me.as_ref());
    let configured = b.configured;
    let mut wrap = row()
        .key("schedule-header")
        .w_full()
        .min_w(0.0)
        .flex_wrap()
        .justify_center()
        .items_center()
        .gaps(8.0, 12.0);

    let seg = row()
        .key("schedule-filter")
        .radius(20.0)
        .border(1.0, t.separator)
        .clip_rounded(20.0)
        .child(filter_segment(
            "schedule-filter-jellyfin",
            "On Jellyfin",
            glyphs::LIBRARY,
            b.filter == Filter::Jellyfin,
            Filter::Jellyfin,
            t,
            dark,
        ))
        .child(filter_segment(
            "schedule-filter-all",
            "All airing",
            glyphs::GLOBE,
            b.filter == Filter::All,
            Filter::All,
            t,
            dark,
        ));
    wrap = wrap.child(seg);
    wrap = wrap.child(filter_chip(
        "schedule-compact",
        "Compact",
        b.compact,
        t,
        dark,
        |s: &mut State, _tx: &mut Tx| s.schedule.compact = !s.schedule.compact,
    ));
    wrap = wrap.child(
        filter_chip(
            "schedule-wrap",
            "Wrap",
            b.wrap,
            t,
            dark,
            |s: &mut State, tx: &mut Tx| s.schedule_toggle_wrap(tx),
        )
        .help("Wrap each day's cards into extra columns instead of scrolling"),
    );
    if b.filter == Filter::All {
        wrap = wrap.child(filter_chip(
            "schedule-niche",
            "Niche too",
            b.niche,
            t,
            dark,
            |s: &mut State, _tx: &mut Tx| s.schedule.niche = !s.schedule.niche,
        ));
    }
    let prim = primary(dark);
    wrap = wrap.child(
        el().key("schedule-today")
            .role("button")
            .label("Today".to_owned())
            .focusable(true)
            .px(10.0)
            .py(8.0)
            .radius(9.0)
            .fill(Color::TRANSPARENT)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(|s: &mut State, tx: &mut Tx| {
                let x = s.schedule_today_x();
                tx.scroll_to_x("schedule-board", x);
            })
            .child(
                row()
                    .gap(6.0)
                    .items_center()
                    .child(icon_text(glyphs::CLOCK, 18.0, prim))
                    .child(text("Today".to_owned()).font(TextStyle::new(13.0, 500.0)).color(prim)),
            ),
    );
    let refreshing = b.load.is_some();
    let refresh_enabled = !refreshing && snapshot.is_some();
    let mut refresh = el()
        .key("schedule-refresh")
        .role("button")
        .label("Refresh".to_owned())
        .focusable(refresh_enabled)
        .size(36.0, 36.0)
        .radius(18.0)
        .center()
        .help("Refresh");
    if refresh_enabled {
        refresh = refresh
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(|s: &mut State, _tx: &mut Tx| s.schedule.refresh());
    } else {
        refresh = refresh.disabled(true);
    }
    if refreshing {
        refresh = refresh.child(
            icon_text(glyphs::LOADER, 18.0, t.text_secondary)
                .looping(LoopSpec::rotation(1.0)),
        );
    } else {
        refresh = refresh.child(icon_text(
            glyphs::REFRESH,
            20.0,
            if refresh_enabled {
                t.text
            } else {
                t.text_secondary.alpha(0.5)
            },
        ));
    }
    wrap = wrap.child(refresh);

    if configured {
        let enabled = me.is_some();
        let owner = me.is_some_and(Me::can_manage);
        let label = if owner { "Requests" } else { "My requests" };
        let mut btn = outlined_label(
            "schedule-requests",
            label,
            glyphs::LIST,
            t,
            dark,
            enabled,
            |s: &mut State, _tx: &mut Tx| s.schedule_toggle_requests(),
        );
        if !enabled {
            let hint = snapshot
                .and_then(|s| s.anime_flow_error.clone())
                .unwrap_or_else(|| NO_FLOW_HINT.to_owned());
            btn = btn.help(hint);
        }
        wrap = wrap.child(btn);
    }

    if let Some(snap) = snapshot {
        if let Some(at) = b.kept_at {
            let kept_old = kept_schedule_is_old(at, now);
            let color = if b.kept_failed {
                orange_accent()
            } else if kept_old {
                amber()
            } else {
                t.text_secondary
            };
            let label = if b.kept_failed {
                format!("Couldn't update · schedule from {}", kept_when(at, now))
            } else if kept_old {
                format!("Schedule from {} · updating…", kept_when(at, now))
            } else {
                "Updating…".to_owned()
            };
            let mut inner = row().gap(6.0).items_center();
            if b.load.is_some() {
                inner = inner.child(
                    icon_text(glyphs::LOADER, 10.0, color)
                        .looping(LoopSpec::rotation(1.0)),
                );
            }
            inner = inner.child(
                text(label)
                    .font(TextStyle::new(11.0, 600.0))
                    .color(color),
            );
            wrap = wrap.child(
                el().key("schedule-kept")
                    .px(8.0)
                    .py(3.0)
                    .radius(8.0)
                    .fill(color.alpha(0.14))
                    .child(inner),
            );
        }
        if let Some(at) = snap.ani_list_stale_since {
            wrap = wrap.child(pill(
                Some("schedule-stale"),
                &format!(
                    "AniList busy · showing data from {}",
                    at.format("%H:%M")
                ),
                amber(),
            ));
        }
        if let Some(me) = me {
            let scopes: Vec<&str> = ["view", "request", "manage"]
                .into_iter()
                .filter(|sc| me.can(sc))
                .collect();
            let label = format!("AnimeFlow · {} · {}", me.name, scopes.join(", "));
            wrap = wrap.child(pill(Some("schedule-animeflow"), &label, green_accent_400()));
        } else if let Some(err) = &snap.anime_flow_error {
            wrap = wrap.child(pill(Some("schedule-animeflow"), err, orange_accent()));
        }
    }
    row()
        .key("schedule-header-band")
        .w_full()
        .min_w(0.0)
        .px(20.0)
        .pt(16.0)
        .pb(8.0)
        .child(wrap)
}

fn poster(s: &State, dark: bool, e: &Entry, compact: bool, now: chrono::DateTime<Local>) -> El {
    let (w, h, radius) = if compact {
        (34.0, 48.0, 6.0)
    } else {
        (84.0, 120.0, 8.0)
    };
    let (played, watch_progress) = e
        .watch
        .map(|w| (w.played, w.progress))
        .unwrap_or((false, 0.0));
    let tint = e
        .airing
        .color
        .as_deref()
        .and_then(parse_hex)
        .unwrap_or_else(blue_grey);
    let mut p = el()
        .size(w, h)
        .radius(radius)
        .clip_rounded(radius)
        .fill(tint.alpha(0.5));
    let mut tint_el = el()
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .linear_gradient(
            3.0 * FRAC_PI_4,
            [
                (0.0, tint.alpha(0.85)),
                (1.0, tint.alpha(0.35)),
            ],
        )
        .a11y_hidden();
    if played {
        tint_el = tint_el.opacity(0.6);
    }
    p = p.child(tint_el);
    if let Some(img) = e.airing.cover.as_deref().and_then(|u| s.poster(u)) {
        let mut im = el()
            .w_full()
            .h_full()
            .pixels_fit(img.pixels(), SurfaceFit::Fill)
            .a11y_hidden();
        if played {
            im = im.opacity(0.6);
        }
        p = p.child(leaf_ui::fade_in_layer(
            leaf_ui::image_fade_key(
                format!("schedule-cover-{}-{}", e.airing.anilist_id, e.airing.episode),
                img,
            ),
            im,
        ));
    }
    if !compact {
        p = p.child(
            el().absolute(4.0, 4.0)
                .px(5.0)
                .py(1.0)
                .radius(5.0)
                .fill(argb(0xB3000000))
                .child(
                    text(clock_text(e.airing.time.with_timezone(&Local)))
                        .font(TextStyle::new(12.0, 700.0))
                        .color(Color::WHITE),
                ),
        );
    }
    if played {
        let size = if compact { 16.0 } else { 22.0 };
        let at = if compact { 2.0 } else { 4.0 };
        p = p.child(
            el().key(format!("watched-{}-{}", e.airing.anilist_id, e.airing.episode))
                .absolute(w - size - at, at)
                .size(size, size)
                .radius(size / 2.0)
                .fill(argb(0xCC1B5E20))
                .center()
                .help("Watched")
                .child(icon_text(
                    glyphs::CHECK,
                    if compact { 11.0 } else { 14.0 },
                    Color::WHITE,
                )),
        );
    } else if watch_progress > 0.0 {
        let bar = if compact { 2.0 } else { 3.0 };
        let ratio = watch_progress.clamp(0.0, 1.0) as f32;
        p = p.child(
            el().key(format!("watch-progress-{}-{}", e.airing.anilist_id, e.airing.episode))
                .absolute(0.0, h - bar)
                .w_full()
                .h(bar)
                .fill(argb(0x8A000000))
                .help(format!("{}% watched", (watch_progress * 100.0).round()))
                .child(
                    el().w((w * ratio).max(0.0))
                        .h_full()
                        .fill(primary(dark)),
                ),
        );
    }
    if e.kind == StatusKind::Downloading {
        let bar = if compact { 2.0 } else { 3.0 };
        let ratio = e.progress.unwrap_or(0.4).clamp(0.0, 1.0) as f32;
        p = p.child(
            el().absolute(0.0, h - bar)
                .w_full()
                .h(bar)
                .fill(argb(0x66000000))
                .child(el().w((w * ratio).max(0.0)).h_full().fill(blue_accent())),
        );
    }
    let _ = now;
    p
}

#[allow(clippy::too_many_arguments)]
fn action_button_view(
    key: String,
    action: CardAction,
    enabled: bool,
    busy: bool,
    hint: Option<&'static str>,
    t: &tok::Theme,
    dark: bool,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let prim = primary(dark);
    let (label, glyph, tone) = match action {
        CardAction::Play => ("Play", Some(glyphs::PLAY), true),
        CardAction::PutUp => ("Put it up", Some(glyphs::PLAY), true),
        CardAction::Request => ("Request", Some(glyphs::ARROW_DOWN), false),
        CardAction::RequestSeries => ("Request series", Some(glyphs::ARROW_DOWN), false),
        CardAction::Requested => ("Requested", None, false),
        CardAction::None => ("", None, false),
    };
    let active = enabled && !busy && action != CardAction::Requested;
    let fg = if tone {
        if active { Color::WHITE } else { t.text_secondary.alpha(0.6) }
    } else if active {
        prim
    } else {
        t.text_secondary.alpha(0.6)
    };
    let mut b = el()
        .key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(active)
        .w_full()
        .h(36.0)
        .radius(18.0)
        .center();
    if tone {
        b = b.fill(if active {
            prim.alpha(0.78)
        } else {
            t.control_track
        });
    } else {
        b = b
            .fill(Color::TRANSPARENT)
            .border(
                1.0,
                if active {
                    t.text_secondary.alpha(0.35)
                } else {
                    t.separator
                },
            );
    }
    if active {
        b = b.cursor(rune::Cursor::Pointer).hover(ix::HOVER).pressable().on_press(press);
    } else {
        b = b.disabled(true);
    }
    if let Some(hint) = hint {
        b = b.help(hint.to_owned());
    }
    let mut content = row().gap(6.0).items_center();
    if busy {
        content = content.child(
            icon_text(glyphs::LOADER, 16.0, fg).looping(LoopSpec::rotation(1.0)),
        );
    } else if let Some(glyph) = glyph {
        content = content.child(icon_text(glyph, 18.0, fg));
    }
    content = content.child(
        text(label.to_owned())
            .font(TextStyle::new(13.5, 500.0))
            .color(fg),
    );
    b.child(content)
}

fn card(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    index: usize,
    e: &Entry,
    now: chrono::DateTime<Local>,
) -> El {
    let b = &s.schedule;
    let id = format!("{}-{}", e.airing.anilist_id, e.airing.episode);
    let card_key = format!("card-{id}");
    let action_key = format!("action-{id}");
    let (action, hint) = s.schedule_action_for(e);
    let request_key = e.request_key();
    let busy_key = match action {
        CardAction::Play | CardAction::PutUp => format!("play:{request_key}"),
        _ => request_key,
    };
    let busy = b.busy.contains(&busy_key);
    let tap = matches!(action, CardAction::Play | CardAction::PutUp)
        && hint.is_none()
        && !busy;
    let online = s.sync.as_ref().is_some_and(|side| side.conn.state().online());
    let menu_ok = online
        && matches!(action, CardAction::Play | CardAction::PutUp)
        && hint.is_none()
        && !busy;
    let badge = status_badge(e, now);

    if b.compact {
        let mut root = row()
            .key(card_key)
            .w_full()
            .radius(10.0)
            .fill(t.card)
            .clip_rounded(10.0)
            .padding(6.0)
            .gap(8.0)
            .items_center();
        if tap {
            root = root
                .cursor(rune::Cursor::Pointer)
                .press(ix::PRESS)
                .press_brightness(0.88)
                .press_motion(ix::press_down(), ix::press_up())
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.schedule_action(index, ActionMode::PlayOrPutUp, tx.clock());
                });
        }
        if menu_ok {
            root = root.on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
                s.schedule_open_menu(index, p.x, p.y);
            });
        }
        root = root
            .child(poster(s, dark, e, true, now))
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(
                        text(e.airing.title.clone())
                            .w_full()
                            .truncate()
                            .font(TextStyle::new(13.0, 600.0))
                            .color(t.text),
                    )
                    .child(
                        text(format!(
                            "{} · E{}",
                            clock_text(e.airing.time.with_timezone(&Local)),
                            e.airing.episode
                        ))
                            .font(TextStyle::new(11.0, 400.0))
                            .color(t.text_secondary),
                    ),
            );
        if matches!(action, CardAction::Request | CardAction::RequestSeries) {
            let requestable = hint.is_none() && !busy;
            let help = hint
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if action == CardAction::Request {
                        "Request".into()
                    } else {
                        "Request series".into()
                    }
                });
            let mut btn = el()
                .key(action_key)
                .role("button")
                .label("Request".to_owned())
                .focusable(requestable)
                .size(30.0, 30.0)
                .radius(15.0)
                .center()
                .help(help);
            if requestable {
                btn = btn
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .pressable()
                    .on_press(
                        move |s: &mut State, tx: &mut Tx| {
                            s.schedule_action(index, ActionMode::Request, tx.clock());
                        },
                    );
            } else {
                btn = btn.disabled(true);
            }
            btn = btn.child(if busy {
                icon_text(glyphs::LOADER, 16.0, badge.color)
                    .looping(LoopSpec::rotation(1.0))
            } else {
                icon_text(glyphs::ARROW_DOWN, 18.0, badge.color)
            });
            root = root.child(btn);
        } else {
            let help = match &badge.hint {
                Some(h) => format!("{}: {h}", badge.label),
                None => badge.label.clone(),
            };
            root = root.child(
                el()
                    .center()
                    .help(help)
                    .child(icon_text(badge.glyph, 16.0, badge.color)),
            );
        }
        return root;
    }

    let mut root = col()
        .key(card_key)
        .w_full()
        .radius(12.0)
        .fill(t.card)
        .clip_rounded(12.0)
        .padding(8.0)
        .gap(8.0);
    if tap {
        root = root
            .cursor(rune::Cursor::Pointer)
            .press(ix::PRESS)
            .press_brightness(0.88)
            .press_motion(ix::press_down(), ix::press_up())
            .on_press(move |s: &mut State, tx: &mut Tx| {
                s.schedule_action(index, ActionMode::PlayOrPutUp, tx.clock());
            });
    }
    if menu_ok {
        root = root.on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
            s.schedule_open_menu(index, p.x, p.y);
        });
    }
    let mut status_row = row().gap(4.0).items_center().child(icon_text(
        badge.glyph,
        14.0,
        badge.color,
    ));
    let status_text = el().grow(1.0).min_w(0.0).child(
        text(badge.label.clone())
            .w_full()
            .wrap()
            .max_lines(2)
            .font(TextStyle::new(12.0, 400.0))
            .color(badge.color),
    );
    status_row = status_row.child(status_text);
    if let Some(hint) = &badge.hint {
        status_row = status_row.help(hint.clone());
    }
    let mut content = row().w_full().gap(10.0).items_start();
    content = content.child(poster(s, dark, e, false, now)).child(
        col()
            .grow(1.0)
            .min_w(0.0)
            .h(120.0)
            .gap(2.0)
            .child(
                text(e.airing.title.clone())
                    .w_full()
                    .wrap()
                    .max_lines(3)
                    .font(TextStyle::new(14.0, 600.0).lh(17.5))
                    .color(t.text),
            )
            .child(
                text(format!("Episode {}", e.airing.episode))
                    .w_full()
                    .truncate()
                    .font(TextStyle::new(12.0, 400.0))
                    .color(t.text_secondary),
            )
            .child(el().grow(1.0))
            .child(status_row),
    );
    root = root.child(content);
    if action != CardAction::None {
        root = root.child(action_button_view(
            action_key,
            action,
            hint.is_none() && !busy,
            busy,
            hint,
            t,
            dark,
            move |s: &mut State, tx: &mut Tx| {
                let mode = match action {
                    CardAction::Request | CardAction::RequestSeries => ActionMode::Request,
                    _ => ActionMode::PlayOrPutUp,
                };
                s.schedule_action(index, mode, tx.clock());
            },
        ));
    }
    root
}

fn day_column(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    index: usize,
    today: NaiveDate,
) -> El {
    let b = &s.schedule;
    let day = b.start + chrono::Days::new(index as u64);
    let is_today = day == today;
    let past = day < today;
    let prim = primary(dark);
    let items: Vec<_> = b.day_entries(day).collect();
    let now = Local::now();
    let layout = b.wrap.then(|| s.wrapped_day(index));
    let day_width = layout.as_ref().map_or(COLUMN_WIDTH, |l| wrap_day_width(l.columns.len()));
    let mut column = col()
        .key(day_column_key(day))
        .w(day_width)
        .h_full()
        .min_h(0.0)
        .radius(14.0)
        .clip_rounded(14.0)
        .fill(if is_today {
            prim.alpha(0.06)
        } else {
            t.card.alpha(0.5)
        });
    if is_today {
        column = column.border(1.0, prim.alpha(0.5));
    }
    let wd = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
        [day.weekday().num_days_from_monday() as usize];
    let mut head = row()
        .key(day_head_key(day))
        .w_full()
        .items_center()
        .gap(6.0)
        .pl(12.0)
        .pr(12.0)
        .pt(10.0)
        .pb(8.0)
        .child(
            text(if is_today { "Today" } else { wd }.to_owned())
                .font(TextStyle::new(14.0, 700.0))
                .color(if is_today { prim } else { t.text }),
        )
        .child(
            text(format!("{}.{}.", day.day(), day.month()))
                .font(TextStyle::new(14.0, 400.0))
                .color(t.text_secondary),
        )
        .child(el().grow(1.0));
    if !items.is_empty() {
        head = head.child(
            text(items.len().to_string())
                .font(TextStyle::new(12.0, 400.0))
                .color(t.text_secondary),
        );
    }
    column = column.child(head);
    let mut body = el()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .opacity(if past { 0.85 } else { 1.0 });
    if items.is_empty() {
        body = body.center().child(
            text("—")
                .font(TextStyle::new(14.0, 400.0))
                .color(t.text_secondary),
        );
    } else if let Some(layout) = layout {
        let day_x = s.schedule_day_x(index);
        let count = layout.columns.len();
        let range = wrap_card_columns(day_x, count, s.scroll_values("schedule-board"));
        let observed = range.clone();
        let mut grid = row()
            .key(format!(
                "schedule-cards-{}-{}-{}",
                day.year(),
                day.month(),
                day.day()
            ))
            .w_full()
            .pl(CARD_PAD_X + range.start as f32 * (CARD_WIDTH + CARD_COL_GAP))
            .pr(CARD_PAD_X)
            .pb(DAY_BODY_PAD_BOTTOM)
            .on_layout_tx(move |s: &mut State, _, tx: &mut Tx| {
                if wrap_card_columns(day_x, count, s.scroll_values("schedule-board")) == observed {
                    tx.live_only();
                }
            })
            .gap(CARD_COL_GAP)
            .items_start();
        for c in range {
            let col_items = &layout.columns[c];
            let mut card_col = col()
                .key(format!(
                    "day-col-{}-{}-{}-{c}",
                    day.year(),
                    day.month(),
                    day.day()
                ))
                .w(CARD_WIDTH)
                .gap(card_gap(b.compact))
                .items_start();
            for &pos in col_items {
                let (idx, e) = items[pos];
                card_col = card_col.child(card(s, t, dark, idx, e, now));
            }
            grid = grid.child(card_col);
        }
        body = body.child(grid);
    } else {
        let list = col()
            .key(format!(
                "schedule-cards-{}-{}-{}",
                day.year(),
                day.month(),
                day.day()
            ))
            .w_full()
            .h_full()
            .min_h(0.0)
            .on_scroll_offset({
                let scroll = b.day_scroll.clone();
                move |pos: rune::ScrollPos| {
                    scroll.lock().unwrap_or_else(|e| e.into_inner())[index] =
                        Some((day, pos.offset[1], pos.viewport[1]));
                }
            })
            .pl(CARD_PAD_X)
            .pr(CARD_PAD_X)
            .pb(DAY_BODY_PAD_BOTTOM)
            .scroll(ScrollSpec { stick_bottom: false });
        // Keep the day viewport (and its scroll key) stable. Rune can mount
        // new rows on a scroll-only frame, so retain snapshot indices rather
        // than cloning entries or looking up the nth filtered card each time.
        let rows: Arc<[_]> = items.into_iter()
            .map(|(index, e)| (index, e.airing.anilist_id, e.airing.episode, b.entry_height(e)))
            .collect();
        let keys = rows.clone();
        let heights = rows.clone();
        let theme = *t;
        let cards = col()
            .key(format!("schedule-rows-{day}"))
            .w_full()
            .growth(rune::GrowthSpec::default())
            .gap(card_gap(b.compact))
            .virtual_rows(
                rows.len(),
                card_height(b.compact, false),
                move |_: &State, pos| {
                    let (_, id, episode, _) = keys[pos];
                    Cow::Owned(format!("card-{id}-{episode}"))
                },
                move |s: &State, pos| {
                    let (index, id, episode, _) = rows[pos];
                    let Some(e) = s.schedule.snapshot.as_ref().and_then(|snap| snap.entries.get(index))
                        .filter(|e| e.airing.anilist_id == id && e.airing.episode == episode)
                    else { return el() };
                    card(s, &theme, dark, index, e, now)
                },
            )
            .virtual_row_heights(move |_: &State, pos| heights[pos].3);
        body = body.child(list.child(cards));
    }
    column.child(body)
}

fn board_layout(s: &mut State, r: [f32; 4], tx: &mut Tx) {
    let h = r[3];
    if (s.schedule.board_h - h).abs() < 0.5 {
        tx.live_only();
    } else {
        s.schedule.board_h = h;
    }
}

fn scroll_writer(s: &State) -> impl Fn(rune::ScrollPos) + 'static {
    let cell = s.scroll_cell("schedule-board");
    move |pos: rune::ScrollPos| {
        *cell.lock().unwrap_or_else(|e| e.into_inner()) =
            [pos.offset[0], pos.offset[1], pos.viewport[0], pos.viewport[1]];
    }
}

fn error_panel(s: &State, _t: &tok::Theme, dark: bool) -> El {
    let err = s
        .schedule
        .snapshot
        .as_ref()
        .and_then(|snap| snap.ani_list_error.clone())
        .unwrap_or_else(|| "Could not load AniList. Try refreshing.".into());
    let prim = primary(dark);
    let error_color = argb(0xFFF2B8B5);
    el().key("schedule-error")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .center()
        .child(
            col()
                .padding(24.0)
                .gap(8.0)
                .items_center()
                .child(icon_text(glyphs::CLOUD_OFF, 26.0, error_color))
                .child(
                    text(format!("Could not load the schedule: {err}"))
                        .max_lines(4)
                        .wrap()
                        .font(TextStyle::new(14.0, 400.0))
                        .color(error_color),
                )
                .child(el().h(4.0))
                .child(
                    el().key("schedule-try-again")
                        .role("button")
                        .label("Try again".to_owned())
                        .focusable(true)
                        .px(18.0)
                        .py(9.0)
                        .radius(18.0)
                        .fill(prim.alpha(0.22))
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .pressable()
                        .on_press(|s: &mut State, _tx: &mut Tx| s.schedule.refresh())
                        .child(
                            text("Try again".to_owned())
                                .font(TextStyle::new(14.0, 500.0))
                                .color(Color::WHITE),
                        ),
                ),
        )
}

fn board_view(s: &State, t: &tok::Theme, dark: bool) -> El {
    let b = &s.schedule;
    if let Some(snap) = &b.snapshot
        && snap.ani_list_error.is_some()
        && snap.entries.is_empty()
    {
        return error_panel(s, t, dark);
    }
    if b.snapshot.is_none() {
        return el()
            .key("schedule-loading")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .center()
            .child(
                icon_text(glyphs::LOADER, 26.0, t.text_secondary)
                    .looping(LoopSpec::rotation(1.0)),
            );
    }
    let today = Local::now().date_naive();
    let theme_val = *t;
    let wrap = s.schedule.wrap;
    let mut board = row()
        .key("schedule-board")
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .pl(BOARD_PAD_X)
        .pr(BOARD_PAD_X)
        .pt(BOARD_PAD_TOP)
        .pb(BOARD_PAD_BOTTOM)
        .scroll_x()
        .scroll_drag_pointer_kinds([PointerKind::Touch, PointerKind::Mouse, PointerKind::Pen])
        .overscroll_behavior_x(rune::OverscrollBehavior::None)
        .on_scroll_offset(scroll_writer(s));
    if wrap {
        board = board.on_layout_tx(board_layout);
    }
    let mut cols = row()
        .key("schedule-columns")
        .h_full()
        .min_h(0.0)
        .gap(COLUMN_GAP)
        .virtual_cols(
            BOARD_COLUMNS,
            COLUMN_WIDTH,
            |s: &State, i: usize| -> Cow<'_, str> {
                let day = s.schedule.start + chrono::Days::new(i as u64);
                Cow::Owned(day_column_key(day))
            },
            move |s: &State, i: usize| day_column(s, &theme_val, dark, i, today),
        );
    if wrap {
        cols = cols.virtual_row_heights(|s: &State, i: usize| s.schedule_wrap_day_width(i));
    }
    board = board.child(cols);
    board
}

fn tile_row(
    key: String,
    label: String,
    t: &tok::Theme,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .role("button")
        .label(label.clone())
        .focusable(true)
        .w_full()
        .px(10.0)
        .py(8.0)
        .radius(7.0)
        .fill(Color::TRANSPARENT)
        .hover_fill(Color::srgba(0xFFFFFF14))
        .cursor(rune::Cursor::Pointer)
        .press_fill(ix::PRESS).press_motion(ix::press_down(), ix::press_up())
        .on_press(press)
        .child(
            text(label)
                .font(TextStyle::new(13.0, 500.0))
                .color(t.text),
        )
}

fn requests_sheet(s: &State, t: &tok::Theme, dark: bool) -> El {
    let b = &s.schedule;
    let Some(me) = b.snapshot.as_ref().and_then(|s| s.me.as_ref()) else {
        return el().a11y_hidden();
    };
    let owner = me.can_manage();
    let prim = primary(dark);
    let mut list = col()
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .gap(0.0)
        .scroll(ScrollSpec { stick_bottom: false });
    list = list.child(
        row()
            .w_full()
            .items_center()
            .child(
                text(if owner { "Requests" } else { "My requests" }.to_owned())
                    .font(TextStyle::new(16.0, 700.0))
                    .color(t.text)
                    .grow(1.0),
            )
            .child(
                el().key("requests-close")
                    .role("button")
                    .label("Close".to_owned())
                    .focusable(true)
                    .size(32.0, 32.0)
                    .radius(16.0)
                    .center()
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .pressable()
                    .help("Close")
                    .on_press(|s: &mut State, _tx: &mut Tx| s.schedule_toggle_requests())
                    .child(icon_text(glyphs::CLOSE, 18.0, t.text)),
            ),
    );
    list = list.child(
        text(if owner {
            "Everyone's requests. AnimeFlow approves them automatically; you can decline or retry."
        } else {
            "AnimeFlow downloads requests automatically; they appear on Jellyfin when done."
        })
        .w_full()
        .wrap()
        .font(TextStyle::new(12.0, 400.0))
        .color(t.text_secondary),
    );
    list = list.child(el().h(12.0));
    if let Some(err) = &b.requests_error {
        list = list.child(
            text(err.clone())
                .w_full()
                .wrap()
                .pb(8.0)
                .font(TextStyle::new(12.0, 400.0))
                .color(argb(0xFFF2B8B5)),
        );
    }
    if b.requests.is_none() && b.requests_error.is_none() {
        list = list.child(
            el().w_full()
                .pt(24.0)
                .center()
                .child(
                    icon_text(glyphs::LOADER, 20.0, t.text_secondary)
                        .looping(LoopSpec::rotation(1.0)),
                ),
        );
    } else if b.requests.is_some() && b.request_rows().is_empty() {
        list = list.child(
            el().w_full().pt(24.0).center().child(
                text("No requests yet")
                    .font(TextStyle::new(14.0, 400.0))
                    .color(t.text_secondary),
            ),
        );
    }
    for r in b.request_rows() {
        let who = r
            .user_name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if me.name.is_empty() {
                    "you".into()
                } else {
                    me.name.clone()
                }
            });
        let avatar_color = crate::view::party::name_color(&who);
        let initial = who
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect::<String>())
            .unwrap_or_default();
        let can_retry = owner && r.status == "failed";
        let can_decline = owner
            && matches!(r.status.as_str(), "pending" | "approved" | "searching");
        let busy = b.req_busy.contains(&r.id);
        let rid = r.id;
        let mut detail = col()
            .grow(1.0)
            .min_w(0.0)
            .gap(2.0)
            .child(
                text(r.what())
                    .w_full()
                    .wrap()
                    .font(TextStyle::new(14.0, 600.0))
                    .color(t.text),
            )
            .child(
                row()
                    .flex_wrap()
                    .gaps(4.0, 8.0)
                    .items_center()
                    .child(
                        text(who.clone())
                            .font(TextStyle::new(12.0, 400.0))
                            .color(t.text_secondary),
                    )
                    .child(pill(None, &r.status, request_color(&r.status))),
            );
        if let Some(reason) = &r.reason {
            if !reason.is_empty() {
                detail = detail.child(
                    text(reason.clone())
                        .w_full()
                        .wrap()
                        .font(TextStyle::new(11.0, 400.0))
                        .color(t.text_secondary),
                );
            }
        }
        if can_retry || can_decline || busy {
            let mut actions = row().pt(6.0).gap(4.0).items_center();
            if can_retry {
                let mut b_el = el()
                    .key(format!("retry-{rid}"))
                    .role("button")
                    .label("Retry".to_owned())
                    .focusable(!busy)
                    .px(12.0)
                    .py(6.0)
                    .radius(16.0)
                    .fill(prim.alpha(0.22))
                    .center();
                if !busy {
                    b_el = b_el.cursor(rune::Cursor::Pointer).hover(ix::HOVER).pressable().on_press(
                        move |s: &mut State, tx: &mut Tx| {
                            s.schedule_decide_request(rid, true, tx.clock());
                        },
                    );
                } else {
                    b_el = b_el.disabled(true);
                }
                actions = actions.child(b_el.child(
                    text("Retry".to_owned())
                        .font(TextStyle::new(13.0, 500.0))
                        .color(Color::WHITE),
                ));
            }
            if can_decline {
                let mut b_el = el()
                    .key(format!("decline-{rid}"))
                    .role("button")
                    .label("Decline".to_owned())
                    .focusable(!busy)
                    .px(10.0)
                    .py(6.0)
                    .radius(14.0)
                    .fill(Color::TRANSPARENT)
                    .center();
                if !busy {
                    b_el = b_el.cursor(rune::Cursor::Pointer).hover(ix::HOVER).pressable().on_press(
                        move |s: &mut State, tx: &mut Tx| {
                            s.schedule_decide_request(rid, false, tx.clock());
                        },
                    );
                } else {
                    b_el = b_el.disabled(true);
                }
                actions = actions.child(b_el.child(
                    text("Decline".to_owned())
                        .font(TextStyle::new(13.0, 500.0))
                        .color(prim),
                ));
            }
            if busy {
                actions = actions.child(
                    el().pl(4.0).child(
                        icon_text(glyphs::LOADER, 14.0, t.text_secondary)
                            .looping(LoopSpec::rotation(1.0)),
                    ),
                );
            }
            detail = detail.child(actions);
        }
        list = list.child(
            row()
                .key(format!("request-{rid}"))
                .w_full()
                .py(6.0)
                .gap(10.0)
                .items_start()
                .child(
                    el().size(32.0, 32.0)
                        .radius(16.0)
                        .fill(avatar_color)
                        .center()
                        .child(
                            text(initial)
                                .font(TextStyle::new(13.0, 700.0))
                                .color(Color::WHITE),
                        ),
                )
                .child(detail),
        );
    }
    col()
        .key("requests-sheet")
        .w(360.0)
        .h_full()
        .min_h(0.0)
        .pl(16.0)
        .pr(8.0)
        .pt(10.0)
        .pb(16.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(list)
}

fn chooser_overlay(s: &State, t: &tok::Theme, dark: bool) -> Option<El> {
    let chooser = s.schedule.chooser.as_ref()?;
    let prim = primary(dark);
    let mut dialog = col()
        .key("anidb-choose")
        .w(420.0)
        .padding(20.0)
        .gap(10.0)
        .radius(14.0)
        .fill(t.card)
        .border(1.0, t.separator);
    if chooser.hits.is_empty() {
        dialog = dialog
            .child(
                text("Not found on AniDB".to_owned())
                    .font(TextStyle::new(17.0, 600.0))
                    .color(t.text),
            )
            .child(
                text("AnimeFlow can only add series AniDB knows, and its search found nothing for this title.")
                    .w_full()
                    .wrap()
                    .font(TextStyle::new(13.0, 400.0))
                    .color(t.text_secondary),
            );
    } else {
        dialog = dialog.child(
            text(format!("Which one is \"{}\"?", chooser.title))
                .w_full()
                .wrap()
                .font(TextStyle::new(17.0, 600.0))
                .color(t.text),
        );
        let mut hits = col()
            .w_full()
            .gap(2.0)
            .max_h(260.0)
            .scroll(ScrollSpec { stick_bottom: false });
        for hit in &chooser.hits {
            let id = hit.anidb_id;
            let title = hit.title.clone();
            let subtitle = format!(
                "AniDB {}{}",
                hit.anidb_id,
                if hit.series_id.is_some() {
                    " · already on AnimeFlow"
                } else {
                    ""
                }
            );
            hits = hits.child(
                el().key(format!("anidb-{id}"))
                    .role("button")
                    .label(title.clone())
                    .focusable(true)
                    .w_full()
                    .px(8.0)
                    .py(7.0)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover_fill(Color::srgba(0xFFFFFF14))
                    .press_fill(ix::PRESS).press_motion(ix::press_down(), ix::press_up())
                    .on_press(move |s: &mut State, _tx: &mut Tx| {
                        s.schedule_choose_hit(id, title.clone());
                    })
                    .child(
                        col()
                            .gap(2.0)
                            .child(
                                text(hit.title.clone())
                                    .font(TextStyle::new(14.0, 500.0))
                                    .color(t.text),
                            )
                            .child(
                                text(subtitle)
                                    .font(TextStyle::new(12.0, 400.0))
                                    .color(t.text_secondary),
                            ),
                    ),
            );
        }
        dialog = dialog.child(hits);
    }
    let is_empty = chooser.hits.is_empty();
    let mut actions = row().w_full().justify_end().gap(8.0);
    if is_empty {
        actions = actions.child(
            el().key("anidb-ok")
                .role("button")
                .label("OK".to_owned())
                .focusable(true)
                .px(12.0)
                .py(7.0)
                .radius(16.0)
                .fill(prim.alpha(0.2))
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State, _tx: &mut Tx| s.schedule_dismiss_chooser())
                .child(text("OK".to_owned()).font(TextStyle::new(13.0, 500.0)).color(prim)),
        );
    } else {
        actions = actions.child(
            el().key("anidb-cancel")
                .role("button")
                .label("Cancel".to_owned())
                .focusable(true)
                .px(12.0)
                .py(7.0)
                .radius(16.0)
                .fill(Color::TRANSPARENT)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State, _tx: &mut Tx| s.schedule_dismiss_chooser())
                .child(
                    text("Cancel".to_owned())
                        .font(TextStyle::new(13.0, 500.0))
                        .color(prim),
                ),
        );
    }
    dialog = dialog.child(actions);
    Some(
        el().key("anidb-choose-scrim")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(argb(0x8C000000))
            .center()
            .scrim_fade()
            .child(dialog.pop_in()),
    )
}

fn menu_overlay(s: &State, t: &tok::Theme, width: f32, height: f32, body_top: f32) -> Option<El> {
    let menu = s.schedule.menu.as_ref()?;
    s.schedule.snapshot.as_ref()?.entries.get(menu.index)?;
    let alone = s.sync.as_ref().is_none_or(|side| side.coord.is_alone());
    let index = menu.index;
    let play_label = if alone { "Play" } else { "Put it up" };
    let items = col()
        .key("schedule-menu")
        .w(190.0_f32.min(width))
        .padding(4.0)
        .gap(2.0)
        .radius(10.0)
        .fill(Color::srgba(0x18181CD9))
        .border(1.0, Color::srgba(0xFFFFFF1F))
        .child(tile_row(
            "schedule-menu-play".into(),
            play_label.into(),
            t,
            move |s: &mut State, tx: &mut Tx| {
                s.schedule_close_menu();
                s.schedule_action(index, ActionMode::PlayOrPutUp, tx.clock());
            },
        ))
        .child(tile_row(
            "schedule-menu-queue".into(),
            "Add to queue".into(),
            t,
            move |s: &mut State, tx: &mut Tx| {
                s.schedule_close_menu();
                s.schedule_action(index, ActionMode::Queue, tx.clock());
            },
        ))
        .child(tile_row(
            "schedule-menu-next".into(),
            "Play next".into(),
            t,
            move |s: &mut State, tx: &mut Tx| {
                s.schedule_close_menu();
                s.schedule_action(index, ActionMode::PlayNext, tx.clock());
            },
        ));
    let left = menu.x.clamp(0.0, (width - 190.0).max(0.0));
    // Allow three rows plus padding and inter-row gaps.
    let top = (menu.y - body_top).clamp(0.0, (height - 128.0).max(0.0));
    Some(
        el().key("schedule-menu-layer")
            .scrim_fade()
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .child(
                el().key("schedule-menu-scrim")
                    .absolute(0.0, 0.0)
                    .w_full()
                    .h_full()
                    .on_press(|s: &mut State, _tx: &mut Tx| s.schedule_close_menu()),
            )
            .child(
                items.pop_in_anchored(rune::Vec2::new(0.0, 0.0))
                    .absolute(left, top),
            ),
    )
}

pub fn board(s: &State, dark: bool, width: f32, height: f32, body_top: f32) -> El {
    let t = theme(dark);
    let b = &s.schedule;
    let sheet_showing = b.sheet_built && b.sheet && b.snapshot.as_ref().is_some_and(|s| s.me.is_some());
    let main_col = col()
        .key("schedule-body")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .child(header(s, &t, dark))
        .child(board_view(s, &t, dark));
    let mut page = el()
        .key("schedule-main")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(main_col);
    if sheet_showing {
        page = page.child(requests_sheet(s, &t, dark));
    }
    let mut root = el()
        .key("schedule-screen")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(page);
    if let Some(overlay) = chooser_overlay(s, &t, dark) {
        root = root.child(overlay);
    }
    if let Some(overlay) = menu_overlay(s, &t, width, height, body_top) {
        root = root.child(overlay);
    }
    root
}

/// Settings → Library & accounts → AnimeFlow card (Dart `AnimeFlowCard`):
/// only shown once a server offered an address, with the current
/// connection status and "Check again". Callers add it to the Library
/// page with `.child(crate::schedule::view::animeflow_settings_card(s, t, dark))`;
/// when no address is configured it renders hidden and takes no space.
pub(crate) fn animeflow_settings_card(s: &State, t: &tok::Theme, dark: bool) -> El {
    let address = s.settings.anime_flow_address.trim().to_owned();
    if address.is_empty() {
        return crate::view::settings::panel("animeflow-card", "AnimeFlow", t, el()).hidden(true);
    }
    let fc = &s.schedule.flow_card;
    let checking = fc.loading || fc.result.is_none();
    let (status, color) = if checking {
        ("checking…".to_owned(), t.text_secondary)
    } else {
        match fc.result.as_ref() {
            Some(Err(e)) => (e.detail.clone(), argb(0xFFF2B8B5)),
            Some(Ok(me)) => {
                let mut scopes = Vec::new();
                if me.can("view") {
                    scopes.push("can view");
                }
                if me.can("request") {
                    scopes.push("request");
                }
                if me.can("manage") {
                    scopes.push("approve");
                }
                let who = if me.name.is_empty() {
                    me.user_id.as_str()
                } else {
                    me.name.as_str()
                };
                let mut label = format!("connected as {who}");
                if !scopes.is_empty() {
                    label.push_str(" · ");
                    label.push_str(&scopes.join(", "));
                }
                (label, green_accent_400())
            }
            None => ("checking…".to_owned(), t.text_secondary),
        }
    };
    let host = url::Url::parse(&address)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| address.clone());
    let prim = primary(dark);
    let mut check = el()
        .key("animeflow-check")
        .role("button")
        .label("Check again".to_owned())
        .focusable(!checking)
        .px(12.0)
        .py(7.0)
        .radius(8.0)
        .fill(Color::TRANSPARENT);
    if checking {
        check = check.disabled(true);
    } else {
        check = check
            .cursor(rune::Cursor::Pointer)
            .hover(crate::view::interaction::HOVER)
            .pressable()
            .on_press(|s: &mut State, _tx: &mut Tx| s.schedule_flow_card_recheck());
    }
    check = check.child(
        text("Check again".to_owned())
            .font(TextStyle::new(13.0, 500.0))
            .color(if checking {
                t.text_secondary.alpha(0.6)
            } else {
                prim
            }),
    );
    let line = row()
        .w_full()
        .gap(12.0)
        .items_center()
        .child(icon_text(glyphs::CLOUD_DOWNLOAD, 24.0, t.text_secondary))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(host)
                        .font(TextStyle::new(15.0, 500.0))
                        .color(t.text),
                )
                .child(
                    text(status)
                        .key("animeflow-status")
                        .font(TextStyle::new(13.0, 400.0))
                        .color(color)
                        .wrap(),
                ),
        )
        .child(check);
    let body = col()
        .w_full()
        .gap(6.0)
        .child(line)
        .child(
            text(
                "Powers the Schedule tab: what is downloaded, downloading or missing, and requests. Offered by the last server you joined that has it; signs in with your Jellyfin account on the same domain."
                    .to_owned(),
            )
            .font(TextStyle::new(12.0, 400.0))
            .color(t.text_secondary)
            .wrap(),
        );
    crate::view::settings::panel("animeflow-card", "AnimeFlow", t, body)
}
