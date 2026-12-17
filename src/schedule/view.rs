use super::*;
use crate::view::{
    icons::{glyphs, icon_text},
    primary,
    settings::action_button,
    theme,
};
use rune::{
    El, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, row, text,
    tok::{self, type_},
};

fn status(e: &Entry) -> String {
    if let Some(status) = &e.status {
        return status.clone();
    }
    let mins = (e.time - Local::now()).num_seconds().div_euclid(60);
    match mins {
        ..0 => "Aired".into(),
        0..60 => format!("In {mins}m"),
        60..1440 => format!("In {}h {}m", mins / 60, mins % 60),
        _ => format!("In {}d {}h", mins / 1440, mins / 60 % 24),
    }
}

fn card(s: &State, t: &tok::Theme, dark: bool, index: usize, e: &Entry) -> El {
    let b = &s.schedule;
    let key = format!("airing-{}-{}-{}", e.id, e.episode, e.time.timestamp());
    let clock = e.time.format("%H:%M").to_string();
    let mut content = row().w_full().gap(10.).items_center();
    if !b.compact {
        let poster = el()
            .size(62., 90.)
            .radius(7.)
            .clip_rounded(7.)
            .fill(t.control_track);
        let poster = if let Some(img) = e.cover.as_ref().and_then(|url| s.poster(url)) {
            poster.child(
                el().w_full()
                    .h_full()
                    .pixels_fit(img.pixels(), SurfaceFit::Fill),
            )
        } else {
            poster
                .center()
                .child(icon_text(glyphs::FILM, 22., t.text_secondary))
        };
        content = content.child(poster);
    }
    let accent = if e.play.is_some() {
        rune::Color::srgba(if dark { 0x72E4ACFF } else { 0x126640FF })
    } else {
        t.text_secondary
    };
    content = content.child(
        col()
            .min_w(0.)
            .grow(1.)
            .gap(5.)
            .child(
                text(format!("{clock}  ·  Ep {}", e.episode))
                    .font(type_::LABEL)
                    .color(primary(dark)),
            )
            .child(
                text(e.title.clone())
                    .w_full()
                    .wrap()
                    .font(TextStyle::new(14., 600.))
                    .color(t.text),
            )
            .child(
                text(status(e))
                    .w_full()
                    .truncate()
                    .font(TextStyle::new(12., 500.))
                    .color(accent),
            ),
    );
    let mut body = col()
        .key(key.clone())
        .w_full()
        .padding(10.)
        .gap(9.)
        .radius(12.)
        .fill(t.card)
        .child(content);
    if e.play.is_some() {
        let alone = s.sync.as_ref().is_none_or(|side| side.coord.is_alone());
        let play = action_button(
            &format!("{key}-play"),
            if alone { "Play" } else { "Put it up" },
            true,
            t,
            dark,
            move |s, tx| s.schedule_action(index, false, tx.clock()),
        );
        let mut buttons = row().w_full().gap(6.).child(play.grow(1.).center());
        if s.sync.is_some() {
            buttons = buttons.child(action_button(
                &format!("{key}-queue"),
                "Up next",
                false,
                t,
                dark,
                move |s, tx| s.schedule_action(index, true, tx.clock()),
            ));
        }
        body = body.child(buttons);
    } else if let Some(req) = e.request {
        let label = if b.requested.contains(&req) {
            "Requested"
        } else if b.request.as_ref().is_some_and(|(k, _)| *k == req) {
            "Requesting…"
        } else {
            "Request episode"
        };
        body = body.child(
            action_button(
                &format!("{key}-request"),
                label,
                false,
                t,
                dark,
                move |s, tx| s.schedule_action(index, false, tx.clock()),
            )
            .w_full()
            .center(),
        );
    }
    body
}

pub fn board(s: &State, dark: bool) -> El {
    let t = &theme(dark);
    let b = &s.schedule;
    let mut bar = row()
        .key("schedule-toolbar")
        .w_full()
        .min_w(0.)
        .gap(8.)
        .items_center()
        .child(action_button(
            "schedule-prev",
            "‹",
            false,
            t,
            dark,
            |s, _| s.schedule.shift(-1),
        ))
        .child(action_button(
            "schedule-today",
            "Today",
            false,
            t,
            dark,
            |s, _| s.schedule.day = Local::now().date_naive(),
        ))
        .child(action_button(
            "schedule-next",
            "›",
            false,
            t,
            dark,
            |s, _| s.schedule.shift(1),
        ));
    if b.snapshot.as_ref().is_some_and(|s| s.flow) {
        bar = bar.child(action_button(
            "schedule-tracked",
            "On Jellyfin",
            b.tracked,
            t,
            dark,
            |s, _| s.schedule.tracked = true,
        ));
    }
    bar = bar.child(action_button(
        "schedule-all",
        "All airing",
        !b.tracked,
        t,
        dark,
        |s, _| s.schedule.tracked = false,
    ));
    if !b.tracked {
        bar = bar.child(action_button(
            "schedule-niche",
            "Niche too",
            b.niche,
            t,
            dark,
            |s, _| s.schedule.niche = !s.schedule.niche,
        ));
    }
    bar = bar
        .child(action_button(
            "schedule-compact",
            "Compact",
            b.compact,
            t,
            dark,
            |s, _| s.schedule.compact = !s.schedule.compact,
        ))
        .child(action_button(
            "schedule-refresh",
            if b.load.is_some() {
                "Refreshing…"
            } else {
                "Refresh"
            },
            false,
            t,
            dark,
            |s: &mut State, _: &mut Tx| s.schedule.refresh(),
        ));
    let mut body = col()
        .key("schedule-screen")
        .w_full()
        .h_full()
        .min_w(0.)
        .min_h(0.)
        .padding(18.)
        .gap(14.)
        .child(bar.scroll_x());
    if let Some(error) = b.error {
        body = body.child(
            text(error)
                .key("schedule-notice")
                .font(type_::BODY)
                .color(t.text_secondary),
        );
    }
    let Some(snap) = &b.snapshot else {
        if b.error.is_none() {
            body = body.child(
                text("Loading schedule…")
                    .font(type_::BODY)
                    .color(t.text_secondary),
            );
        }
        return body;
    };
    let mut days = row()
        .key(format!("schedule-days-{}", b.day))
        .w_full()
        .min_w(0.)
        .grow(1.)
        .min_h(0.)
        .gap(12.);
    for n in 0..7 {
        let day = b.day + Days::new(n);
        if day >= b.start + Days::new(28) {
            break;
        }
        let today = day == Local::now().date_naive();
        let mut cards = col()
            .key(format!("schedule-cards-{day}"))
            .grow(1.)
            .min_h(0.)
            .w_full()
            .gap(8.);
        let mut count = 0;
        for (i, entry) in snap
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.time.date_naive() == day && b.visible(e))
        {
            cards = cards.child(card(s, t, dark, i, entry));
            count += 1;
        }
        if count == 0 {
            cards = cards.child(text("No airings").color(t.text_secondary).font(type_::BODY));
        }
        days = days.child(
            col()
                .key(format!("schedule-day-{day}"))
                .w(252.)
                .h_full()
                .min_h(0.)
                .gap(10.)
                .child(
                    text(
                        day.format(if today {
                            "Today  ·  %e %b"
                        } else {
                            "%a  ·  %e %b"
                        })
                        .to_string(),
                    )
                    .font(TextStyle::new(15., 700.))
                    .color(if today { primary(dark) } else { t.text }),
                )
                .child(cards.scroll(ScrollSpec {
                    stick_bottom: false,
                })),
        );
    }
    body.child(days.scroll_x())
}
