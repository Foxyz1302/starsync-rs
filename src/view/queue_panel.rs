//! The Up next panel (Dart `QueuePanel`, queue_ui.dart:520-1048):
//! a 424 px glass card hanging under the NEXT chip — header with
//! count, draggable manual rows, a separate automatic continuation,
//! and the "+ Add link" footer. Scrim-tap and Esc dismiss.

use rune::tok::type_;
use rune::{Color, El, TextStyle, Tx, col, el, row, text};

use starsync_core::QueueItem;

use crate::state::State;
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::PopTransition;
use crate::view::session::{blank_thumb, meta_line};

fn glass_card() -> El {
    el().radius(12.0)
        .backdrop_blur(rune::BackdropBlur::new(16.0))
        .fill(Color::srgba(0x18181CD9))
        .border(0.5, Color::srgba(0xFFFFFF1F))
}

fn round_icon<F>(
    key: String,
    glyph: Option<&'static str>,
    label_text: Option<String>,
    tip: &str,
    press: F,
) -> El
where
    F: Fn(&mut State) + 'static,
{
    let icon_el = match (glyph, label_text) {
        (Some(g), _) => icon_text(g, 16.0, Color::srgba(0xFFFFFFE6)),
        (_, Some(t)) => text(t).font(TextStyle::new(13.0, 600.0)).color(Color::srgba(0xFFFFFFE6)).a11y_hidden(),
        _ => el().size(0.0, 0.0),
    };
    el().key(key)
        .role("button")
        .label(tip.to_owned())
        .help(tip.to_owned())
        .focusable(true)
        .size(34.0, 34.0)
        .radius(17.0)
        .fill(Color::TRANSPARENT)
        .hover_fill(ix::ROUND_ICON_HOVER)
        .hover_motion(
            rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
            rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
        )
        .press(ix::PRESS)
        .press_motion(ix::press_down(), ix::press_up())
        .cursor(rune::Cursor::Pointer)
        .center()
        .on_press(press)
        .child(icon_el)
}

// The payload contains only the stable queue id. Resolve both ids again on
// release, since another member may have changed the order during the drag.
struct QueueDrag(String);

fn destination(s: &State, item: &QueueDrag, target: &str, p: rune::PointerEvent) -> Option<(i64, bool)> {
    if !s.queue_panel_open || item.0 == target {
        return None;
    }
    let room = s.sync.as_ref()?.coord.last_state()?;
    let index = |id: &str| room.queue.iter().filter(|q| !q.auto).position(|q| q.id == id);
    let from = index(&item.0)?;
    let row = index(target)?;
    // At the center, replace the target's position in either direction.
    let after = if (p.y - p.h * 0.5).abs() <= 1. { from < row } else { p.y > p.h * 0.5 };
    let to = row + usize::from(after) - usize::from(from < row);
    (from != to).then_some((to as i64, after))
}

fn grip(item: &QueueItem, index: usize, count: usize) -> El {
    let id = item.id.clone();
    el().key(format!("queue-grip-{id}"))
        .role("button")
        .label(format!("Reorder {}", item.title))
        .help("Drag to reorder or use the up and down arrows")
        .focusable(true)
        .w(28.).h(48.).radius(6.).center()
        .hover(ix::HOVER)
        .cursor(rune::Cursor::Grab)
        .drag_payload(QueueDrag(id.clone()))
        .drag_preview_label(item.title.clone())
        .on_payload_drag_end(|s: &mut State, _, _| s.queue_drop = None)
        .on_key(move |s: &mut State, key: &rune::KeyEvent, _| {
            let to = match key.key {
                rune::Key::Up if index > 0 => index - 1,
                rune::Key::Down if index + 1 < count => index + 1,
                _ => return false,
            };
            s.move_queue_item(&id, to as i64);
            true
        })
        .child(icon_text(glyphs::LIST, 16., Color::WHITE.alpha(0.65)))
}

fn queue_row(s: &State, item: &QueueItem, index: usize, count: usize, self_id: &str) -> El {
    let id = item.id.clone();
    let hover_id = id.clone();
    let id_play = id.clone();
    let id_remove = id.clone();
    let mut texts = col().grow(1.0).min_w(0.0).justify_center()
        .child(
            text(item.title.clone())
                .font(TextStyle::new(14.0, 500.0))
                .color(Color::WHITE)
                .min_w(0.0),
        );
    if !item.sub.is_empty() {
        texts = texts.child(
            text(item.sub.clone())
                .font(TextStyle::new(12.0, 400.0))
                .color(Color::srgba(0xFFFFFF99))
                .min_w(0.0),
        );
    }
    texts = texts.child(el().h(2.0)).child(meta_line(item, self_id, 12.0));
    // Panel inner width is 424; the row is full-width inside it.
    let actions = row().absolute(340.0, 15.0)
        .gap(2.0)
        .items_center()
        .px(4.0)
        .py(2.0)
        .radius(8.0)
        .fill(Color::srgba(0x222226F2))
        .group_opacity(0.0, 1.0)
        .child(round_icon(
            format!("queue-play-{id_play}"),
            Some(glyphs::PLAY),
            None,
            "Play now",
            move |s: &mut State| {
                s.play_queue_item(&id_play);
            },
        ))
        .child(round_icon(
            format!("queue-remove-{id_remove}"),
            Some(glyphs::CLOSE),
            None,
            "Remove",
            move |s: &mut State| {
                s.remove_queue_item(&id_remove);
            },
        ));
    let menu_item = item.clone();
    let mut line = row().key(format!("queue-row-{id}"))
        .on_payload_hover(move |s: &mut State, ev, _| {
            s.queue_drop = ev.point().and_then(|p| {
                let item = ev.downcast_ref::<QueueDrag>()?;
                let (_, after) = destination(s, item, &hover_id, p)?;
                Some((hover_id.clone(), after))
            });
        })
        .on_payload_drop_as::<State, QueueDrag>({
            let target = id.clone();
            move |s, item, p, _| {
                if let Some((to, _)) = destination(s, item, &target, p) {
                    s.move_queue_item(&item.0, to);
                }
            }
        })
        .w_full()
        .h(64.0)
        .pr(8.0)
        .radius(8.0)
        .items_center()
        .hover_group()
        .hover_fill(ix::MENU_HOVER)
        .hover_motion(ix::motion_120(), ix::motion_120())
        .on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
            s.open_queue_menu_at(p.x, p.y, menu_item.clone());
        })
        .child(grip(item, index, count))
        .child(blank_thumb(s, item, 80.0, 6.0))
        .child(el().w(12.0))
        .child(texts)
        .child(actions);
    if let Some((target, after)) = &s.queue_drop && target == &id {
        line = line.child(el().key("queue-insertion")
            .absolute(0., if *after { 61. } else { 0. })
            .w_full().h(3.).radius(1.5).fill(crate::view::primary(true)));
    }
    line
}

fn continues_row(s: &State, item: &QueueItem) -> El {
    let id_play = item.id.clone();
    let mut texts = col().grow(1.0).min_w(0.0).justify_center()
        .child(
            text(item.title.clone())
                .font(TextStyle::new(14.0, 500.0))
                .color(Color::WHITE)
                .min_w(0.0),
        );
    let sub2 = [item.sub.clone(), crate::view::session::queue_clock(item.duration)]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("  ·  ");
    if !sub2.is_empty() {
        texts = texts.child(
            text(sub2)
                .font(TextStyle::new(12.0, 400.0))
                .color(Color::srgba(0xFFFFFF99))
                .min_w(0.0),
        );
    }
    row().key(format!("queue-continues-{}", item.id))
        .w_full()
        .h(64.0)
        .pl(22.0)
        .pr(8.0)
        .radius(8.0)
        .items_center()
        .hover_group()
        .hover_fill(ix::MENU_HOVER)
        .hover_motion(ix::motion_120(), ix::motion_120())
        .child(
            row().grow(1.0).items_center().group_opacity(0.7, 0.95)
                .child(blank_thumb(s, item, 80.0, 6.0))
                .child(el().w(12.0))
                .child(texts)
                .child(round_icon(
                    format!("queue-play-{id_play}"),
                    Some(glyphs::PLAY),
                    None,
                    "Play now",
                    move |s: &mut State| {
                        s.play_queue_item(&id_play);
                    },
                )),
        )
}

fn suggestion(server: &str, episode: &starsync_core::JellyfinItem) -> El {
    let server = server.to_owned();
    let id = episode.id.clone();
    let label = episode.episode_label().unwrap_or_else(|| "Episode".into());
    let runtime = crate::view::session::queue_clock(episode.run_time_secs().unwrap_or_default());
    row().key(format!("queue-suggest-{id}"))
        .role("button")
        .label(format!("Add {label} {} to Up next", episode.name))
        .help("Add to queue")
        .focusable(true)
        .w_full().h(48.0).pl(22.0).pr(16.0).gap(12.0).items_center()
        .radius(8.0).cursor(rune::Cursor::Pointer).hover_fill(ix::MENU_HOVER)
        .child(el().w(80.0).h(30.0).radius(6.0).center().fill(Color::srgba(0xFFFFFF10))
            .child(text(label).font(TextStyle::new(12.0, 600.0)).color(Color::srgba(0xFFFFFFCC))))
        .child(el().grow(1.0).min_w(0.0).child(text(episode.name.clone())
            .font(TextStyle::new(14.0, 500.0)).min_w(0.0).color(Color::WHITE)))
        .child(text(runtime).font(TextStyle::new(12.0, 400.0)).color(Color::srgba(0xFFFFFF99)))
        .child(icon_text(glyphs::PLUS, 16.0, Color::srgba(0xFFFFFFCC)))
        .press_fill(ix::PRESS).press_motion(ix::press_down(), ix::press_up())
        .on_press(move |s: &mut State, tx: &mut Tx| {
            let Some(item) = s.continuation_choices().into_iter()
                .find(|(sid, ep)| *sid == server && ep.id == id)
                .map(|(_, ep)| ep.clone()) else { return };
            s.run_jellyfin_action(&server, &item, crate::state::menu::JellyfinAction::AddToQueue, tx.clock(), tx);
        })
}

pub(crate) fn queue_panel(s: &State, vw: f32, vh: f32) -> El {
    let Some(state) = s.sync.as_ref().and_then(|side| side.coord.last_state()) else {
        return el().size(0.0, 0.0);
    };
    let self_id = s
        .sync
        .as_ref()
        .map(|side| side.coord.own_member_id().to_owned())
        .unwrap_or_default();
    let items: Vec<&QueueItem> = state.queue.iter().filter(|q| !q.auto).collect();
    let auto = state.queue.iter().find(|q| q.auto);
    let adding = s.queue_adding();

    let choices = s.continuation_choices();
    let continuing = auto.is_some() || !choices.is_empty();
    // Height: content, capped like Dart's (260..600 of the window).
    let mut rows_h = 0.0f32;
    if items.is_empty() && !continuing && !adding {
        rows_h = 120.0;
    } else {
        if items.is_empty() && !adding && auto.is_some() {
            rows_h += 28.0;
        }
        rows_h += items.len() as f32 * 64.0;
        if adding {
            rows_h += 64.0;
        }
        if continuing {
            rows_h += 28.0 + choices.len() as f32 * 48.0;
            if auto.is_some() { rows_h += 64.0; }
        }
    }
    let content_h = 40.0 + rows_h + 44.0;
    let max_h = (vh - 140.0).clamp(260.0, 600.0);
    let card_h = content_h.min(max_h);

    let mut header = row().w_full().px(16.0).pt(8.0).pb(4.0).items_center()
        .child(text("Up next").font(TextStyle::new(14.0, 600.0)).color(Color::WHITE));
    if !items.is_empty() {
        header = header
            .child(el().w(8.0))
            .child(
                el().px(7.0).py(1.0).radius(999.0)
                    .fill(Color::srgba(0xFFFFFF24))
                    .child(text(items.len().to_string()).font(TextStyle::new(11.0, 400.0)).color(Color::srgba(0xFFFFFFB3))),
            );
    }
    header = header
        .child(el().grow(1.0))
        .child(
            el().key("queue-close")
                .role("button")
                .label("Close (Esc)")
                .help("Close (Esc)")
                .focusable(true)
                .size(34.0, 34.0)
                .radius(17.0)
                .cursor(rune::Cursor::Pointer)
                .hover_fill(ix::ROUND_ICON_HOVER)
                .hover_motion(
                    rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
                    rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
                )
                .press(ix::PRESS)
                .press_motion(ix::press_down(), ix::press_up())
                .center()
                .on_press(|s: &mut State| {
                    s.queue_panel_open = false;
                })
                .child(icon_text(glyphs::CLOSE, 18.0, Color::srgba(0xFFFFFF99))),
        );

    let mut list = col().w_full();
    if items.is_empty() && !continuing && !adding {
        list = list.child(
            col().w_full().px(20.0).pt(12.0).pb(18.0).items_center()
                .child(icon_text(glyphs::LIST_VIDEO, 34.0, Color::srgba(0xFFFFFF4D)))
                .child(el().h(10.0))
                .child(text("Nothing up next").font(TextStyle::new(14.0, 400.0)).color(Color::WHITE))
                .child(el().h(4.0))
                .child(
                    text("Press Ctrl+V to add a copied link, drop a video or a link here, or pick \"Add to queue\" in the library. It plays when this one ends.")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(Color::srgba(0xFFFFFF8C))
                        .wrap(),
                ),
        );
    } else {
        if items.is_empty() && !adding && auto.is_some() {
            list = list.child(
                el().key("queue-empty-note").px(12.0).pt(2.0).pb(8.0)
                    .child(
                        text("Nothing added yet. What plays next is below.")
                            .font(TextStyle::new(12.0, 400.0))
                            .color(Color::srgba(0xFFFFFF8C)),
                    ),
            );
        }
        let count = items.len();
        for (i, item) in items.iter().enumerate() {
            list = list.child(queue_row(s, item, i, count, &self_id));
        }
        if adding {
            let url = s.queue_add_pending.as_ref().map(|p| p.1.clone()).unwrap_or_else(|| "Jellyfin".into());
            list = list.child(
                row().key("queue-adding")
                    .w_full()
                    .h(64.0)
                    .pl(22.0)
                    .pr(8.0)
                    .items_center()
                    .child(
                        el().size(80.0, 45.0).radius(6.0).clip_rounded(6.0)
                            .fill(Color::srgba(0xFFFFFF1F))
                            .center()
                            .child(icon_text(glyphs::LINK, 20.0, Color::srgba(0xFFFFFF61))),
                    )
                    .child(el().w(12.0))
                    .child(
                        col().grow(1.0).min_w(0.0).justify_center()
                            .child(text(url.clone()).font(TextStyle::new(14.0, 500.0)).color(Color::WHITE).min_w(0.0))
                            .child(text("Adding…").font(TextStyle::new(12.0, 400.0)).color(Color::srgba(0xFFFFFF99))),
                    ),
            );
        }
        if continuing {
            list = list
                .child(
                    row().key("queue-continuation-heading").w_full().px(12.0)
                        .child(
                            text("CONTINUES WITH")
                                .font(TextStyle::new(11.0, 600.0))
                                .color(Color::srgba(0xFFFFFF61)),
                        )
                        .child(el().grow(1.0))
                        .child(
                            el().key("queue-clear-continuation")
                                .role("button")
                                .label("Clear")
                                .focusable(true)
                                .px(10.0)
                                .py(4.0)
                                .radius(8.0)
                                .cursor(rune::Cursor::Pointer)
                                .hover(ix::HOVER)
                                .pressable()
                                .on_press(|s: &mut State| {
                                    s.clear_queue_continuation();
                                })
                                .child(text("Clear").font(TextStyle::new(12.0, 400.0)).color(Color::srgba(0xFFFFFF8C))),
                        ),
                );
            if let Some(auto) = auto {
                list = list.child(continues_row(s, auto));
            }
            for (server, episode) in choices {
                list = list.child(suggestion(server, episode));
            }
        }
    }

    let footer = if s.queue_add_typing {
        row().key("queue-add-field-row")
            .w_full()
            .px(12.0)
            .py(8.0)
            .gap(8.0)
            .items_center()
            .child(
                rune::text_input(&s.queue_add_text, type_::BODY)
                    .key("queue-add-field")
                    .label("Add link")
                    .placeholder("https://…  (Enter adds)", Color::srgba(0xFFFFFF61))
                    .color(Color::WHITE)
                    .h(36.0)
                    .px(10.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .radius(8.0)
                    .fill(Color::srgba(0xFFFFFF0D))
                    .single_line()
                    .on_edit(|s: &mut State| &mut s.queue_add_text)
                    .on_submit(|s: &mut State, tx: &mut Tx| {
                        let now = tx.clock();
                        s.submit_queue_add_field(now);
                    }),
            )
            .child(
                el().key("queue-add-close")
                    .role("button")
                    .label("Close (Esc)")
                    .help("Close (Esc)")
                    .focusable(true)
                    .size(30.0, 30.0)
                    .radius(15.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover_fill(ix::ROUND_ICON_HOVER)
                    .hover_motion(
                        rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
                        rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
                    )
                    .press(ix::PRESS)
                    .press_motion(ix::press_down(), ix::press_up())
                    .center()
                    .on_press(|s: &mut State| {
                        s.queue_add_typing = false;
                        s.queue_add_text = rune::TextEdit::new("");
                    })
                    .child(icon_text(glyphs::CLOSE, 16.0, Color::srgba(0xFFFFFF99))),
            )
    } else {
        row().w_full().px(12.0).py(8.0).items_center()
            .child(
                el().key("queue-add-link")
                    .role("button")
                    .label("Add link")
                    .focusable(true)
                    .px(10.0)
                    .py(6.0)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .pressable()
                    .on_press(|s: &mut State| {
                        s.queue_add_typing = true;
                        s.queue_add_note = None;
                    })
                    .child(
                        row().gap(6.0).items_center()
                            .child(icon_text(glyphs::PLUS, 16.0, Color::srgba(0xFFFFFFB3)))
                            .child(text("Add link").font(TextStyle::new(13.0, 400.0)).color(Color::srgba(0xFFFFFFB3))),
                    ),
            )
    };

    let mut card_inner = col().w(424.0).h(card_h)
        .child(header)
        .child(
            col().key("queue-scroll").w_full().grow(1.0).min_h(0.0)
                .scroll(rune::ScrollSpec { stick_bottom: false })
                .scroll_drag_auto_scroll(rune::DragAutoScroll::new(40., 420.))
                .child(list),
        )
        .child(footer);
    if let Some(note) = &s.queue_add_note {
        card_inner = card_inner.child(
            el().key("queue-add-error")
                .w_full()
                .px(16.0)
                .pb(10.0)
                .child(text(note.clone()).font(TextStyle::new(12.0, 400.0)).color(Color::srgba(0xFFFFFF8C)).wrap()),
        );
    }
    let _ = vw;
    glass_card()
        .key("queue-panel")
        .role("dialog")
        .child(card_inner)
        .pop_in_anchored(rune::Vec2::new(1.0, 0.0))
}
