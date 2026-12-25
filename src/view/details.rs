//! The Jellyfin details panel (Dart `jellyfin/details_panel.dart`):
//! 400 px, docked at window width ≥1000, floating card below that
//! (`shell/library_tab.dart:63-64,327-361`). Banner art, title/meta,
//! Play (resume/next-unwatched episode for a series), watched-mark
//! actions, synopsis, season picker + episode rows (click picks,
//! double-click puts up — Dart `_tapEpisode`).

use leaf_ui::fade_in_image;
use rune::tok::{self, type_};
use rune::{Color, El, PointerKind, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, row, text};
use starsync_core::jellyfin::ItemKind;
use starsync_core::library::LocalKind;

use crate::state::library::{DetailsState, format_runtime_secs, progress_of, time_left};
use crate::state::State;
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::primary;

fn srgb_green() -> Color {
    let ch = |v: u8| rune::color::srgb_decode(v as f32 / 255.0);
    Color { r: ch(0x69), g: ch(0xf0), b: ch(0xae), a: 1.0 }
}

pub(crate) fn details_panel(s: &State, t: &tok::Theme, dark: bool, floating: bool) -> El {
    let Some(d) = &s.details else {
        return el().key("jf-details-empty").a11y_hidden();
    };
    let prim = primary(dark);
    let is_series = d.series.is_some();
    let shown = s.details_shown().unwrap_or(&d.item).clone();
    let target = s.details_target();
    let subject = s.details_subject().unwrap_or_else(|| d.item.clone());
    let action_target = if is_series { target.clone() } else { s.details_action_target() }
        .unwrap_or_else(|| subject.clone());
    let playable = if is_series {
        target.clone()
    } else if crate::state::library::is_playable(&d.item) {
        Some(d.item.clone())
    } else {
        None
    };
    let subject_played = subject.user_data.played;
    use crate::state::menu::JellyfinAction;
    let action_busy = s.details_action_busy;
    let busy = action_busy.is_some();

    // Banner (h180) with the close button over its top-right
    // (details_panel.dart:289-319; shown = series ?? item).
    let banner_url = s.details_banner_url();
    let banner_img = banner_url.as_deref().and_then(|u| s.poster(u));
    let mut banner = el()
        .key("details-banner")
        .w_full()
        .h(180.0)
        .fill(t.control_track)
        .clip_rounded(0.0);
    if let Some(image) = banner_img {
        banner = banner.child(fade_in_image(image, "details-banner-img", SurfaceFit::Fill));
    }
    let subject_menu = subject.clone();
    let server_menu = d.server_id.clone();
    banner = banner.child(
        row().w_full().justify_end().gap(4.0).items_center().padding(4.0)
            .child(
                el().key("details-more")
                    .role("button")
                    .label("More".to_owned())
                    .help("More")
                    .focusable(true)
                    .px(8.0)
                    .py(6.0)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_any_press(|s: &mut State, b, p, _tx: &mut Tx| crate::view::menu::note_anchor(s, b, p))
                    .pressable()
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        crate::view::menu::open_at_press(s, tx, crate::state::menu::MenuKind::Jellyfin {
                            server_id: server_menu.clone(),
                            item: subject_menu.clone(),
                            details: true,
                        });
                    })
                    .child(icon_text(glyphs::MORE_VERTICAL, 18.0, Color::WHITE)),
            )
            .child(
            el().key("details-close")
                .role("button")
                .label("Close".to_owned())
                .help("Close")
                .focusable(true)
                .px(8.0)
                .py(6.0)
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| s.close_details())
                .child(icon_text(glyphs::CLOSE, 18.0, Color::WHITE)),
        ),
    );

    let meta = details_meta(&shown, d, is_series);
    let alone = s.sync.as_ref().map(|side| side.coord.member_count() <= 1).unwrap_or(true);
    let verb = if alone { "Play" } else { "Put it up" };
    let play_label = match (&target, is_series) {
        (Some(t), true) => format!("{verb} · {}", t.episode_label().unwrap_or_else(|| t.name.clone())),
        _ => verb.to_owned(),
    };
    let mark_label = |mark_as_played: bool| -> String {
        let what = match subject.kind() {
            ItemKind::Series => "show ",
            ItemKind::Season => "season ",
            _ => "",
        };
        format!("Mark {what}{}", if mark_as_played { "watched" } else { "unwatched" })
    };

    let mut head = col().w_full().padding(16.0).gap(12.0)
        .child(
            text(shown.name.clone())
                .key("details-title")
                .selectable(true)
                .font(TextStyle::new(20.0, 600.0))
                .color(t.text),
        );
    if !meta.is_empty() {
        head = head.child(text(meta).key("details-meta").font(type_::LABEL).color(t.text_secondary));
    } else {
        head = head.child(text(meta).key("details-meta").font(type_::LABEL).color(t.text_secondary));
    }
    let mut buttons = row().w_full().gap(4.0).items_center().flex_wrap();
    // Primary: Put it up / Play (disabled while an action runs or
    // without a playable target); busy spinner replaces the icon.
    let play_busy = action_busy == Some(JellyfinAction::PutUp);
    let play_enabled = playable.is_some() && !busy;
    let mut play = el().key("details-play")
        .role("button")
        .label(play_label.clone())
        .help(play_label.clone())
        .focusable(true)
        .disabled(!play_enabled)
        .px(14.0)
        .py(8.0)
        .radius(8.0)
        .fill(if play_enabled || playable.is_some() { prim } else { t.control_track });
    if play_busy {
        play = play.fill(prim).opacity(0.8);
    }
    if play_enabled {
        let item_play = action_target.clone();
        let server_play = d.server_id.clone();
        play = play.cursor(rune::Cursor::Pointer).hover(ix::HOVER).pressable().on_press(move |s: &mut State, tx: &mut Tx| {
            let now = tx.clock();
            s.run_details_action(&server_play, &item_play, JellyfinAction::PutUp, now, tx);
        });
    }
    let play_icon = if play_busy {
        icon_text(glyphs::LOADER, 15.0, Color::WHITE).key("details-play-busy")
    } else {
        icon_text(glyphs::PLAY, 15.0, if playable.is_some() { Color::WHITE } else { t.text_secondary })
    };
    buttons = buttons.child(
        play.child(
            row().gap(7.0).items_center()
                .child(play_icon)
                .child(text(play_label).font(type_::LABEL).color(if playable.is_some() { Color::WHITE } else { t.text_secondary })),
        ),
    );
    // Icon buttons (Dart `JellyfinActionButtons.panelIcons`; compact
    // icon-only with accessible labels; no Rune tooltip widget).
    let add_item = action_target.clone();
    let add_next_item = action_target.clone();
    let add_server = d.server_id.clone();
    let add_next_server = d.server_id.clone();
    let queue_busy = matches!(action_busy, Some(JellyfinAction::AddToQueue | JellyfinAction::PlayNext));
    let add_tip = "Add to queue (right-click: play next)";
    let mut add_btn = el().key("details-add-queue")
        .role("button")
        .label(add_tip.to_owned())
        .help(add_tip)
        .focusable(true)
        .disabled(busy)
        .px(9.0)
        .py(8.0)
        .radius(8.0)
        .fill(t.control_track);
    if !busy {
        add_btn = add_btn.cursor(rune::Cursor::Pointer).hover(ix::HOVER)
            .pressable()
            .on_press(move |s: &mut State, tx: &mut Tx| {
                let now = tx.clock();
                s.run_details_action(&add_server, &add_item, JellyfinAction::AddToQueue, now, tx);
            })
            .on_secondary_press(move |s: &mut State, _p, tx: &mut Tx| {
                let now = tx.clock();
                s.run_details_action(&add_next_server, &add_next_item, JellyfinAction::PlayNext, now, tx);
            });
    }
    let add_icon = if queue_busy {
        icon_text(glyphs::LOADER, 16.0, t.text).key("details-add-queue-busy")
    } else {
        icon_text(glyphs::LIST_VIDEO, 16.0, if busy { t.text_secondary } else { t.text })
    };
    add_btn = add_btn.child(add_icon);
    buttons = buttons.child(add_btn);
    let mark_item_subject = subject.clone();
    let mark_server = d.server_id.clone();
    let mark_action = if subject_played {
        JellyfinAction::MarkUnwatched
    } else {
        JellyfinAction::MarkWatched
    };
    let mark_busy = matches!(action_busy, Some(JellyfinAction::MarkWatched | JellyfinAction::MarkUnwatched));
    let mark_tip = mark_label(!subject_played);
    let mut mark_btn = el().key(if subject_played { "details-mark-unplayed" } else { "details-mark-played" })
        .role("button")
        .label(mark_tip.clone())
        .help(mark_tip)
        .focusable(true)
        .disabled(busy)
        .px(9.0)
        .py(8.0)
        .radius(8.0)
        .fill(t.control_track);
    if !busy {
        mark_btn = mark_btn.cursor(rune::Cursor::Pointer).hover(ix::HOVER)
            .pressable()
            .on_press(move |s: &mut State, tx: &mut Tx| {
                let now = tx.clock();
                s.run_details_action(&mark_server, &mark_item_subject, mark_action, now, tx);
            });
    }
    let mark_icon = if mark_busy {
        icon_text(glyphs::LOADER, 16.0, t.text).key("details-mark-busy")
    } else {
        icon_text(glyphs::CHECK, 16.0, if busy { t.text_secondary } else { t.text })
    };
    mark_btn = mark_btn.child(mark_icon);
    buttons = buttons.child(mark_btn);
    if s.details_on_show_page() == false && s.details_show_id().is_some() {
        let mut open_show = el().key("details-open-show")
            .role("button")
            .label("Open the show page".to_owned())
            .help("Open the show page")
            .focusable(true)
            .disabled(busy)
            .px(9.0)
            .py(8.0)
            .radius(8.0)
            .fill(t.control_track);
        if !busy {
            open_show = open_show.cursor(rune::Cursor::Pointer).hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| s.open_show_from_details());
        }
        buttons = buttons.child(open_show.child(icon_text(glyphs::TV, 16.0, if busy { t.text_secondary } else { t.text })));
    }
    if s.details_in_continue() {
        let mut remove = el().key("details-remove-continue")
            .role("button")
            .label("Remove from Continue".to_owned())
            .help("Remove from Continue")
            .focusable(true)
            .disabled(busy)
            .px(9.0)
            .py(8.0)
            .radius(8.0)
            .fill(t.control_track);
        if !busy {
            remove = remove.cursor(rune::Cursor::Pointer).hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| s.remove_from_continue_details());
        }
        buttons = buttons.child(remove.child(icon_text(glyphs::CIRCLE_MINUS, 16.0, if busy { t.text_secondary } else { t.text })));
    }
    head = head.child(buttons);
    let shown_error = s.details_action_error.as_ref().or(d.error.as_ref());
    if let Some(error) = shown_error {
        let mut error_col = col().key("details-action-error").w_full().gap(4.0)
            .child(
                text(error.clone()).key("details-hint").w_full().wrap().font(type_::LABEL)
                    .color(Color { r: 0.95, g: 0.45, b: 0.45, a: 1.0 }),
            );
        let action_retry = s.details_action_retry.is_some() && s.details_action_error.is_some();
        let load_retry = d.error.is_some() && s.details_action_error.is_none();
        if action_retry || load_retry {
            let retry_enabled = !busy;
            let mut retry = el().key("details-retry")
                .role("button")
                .label("Retry".to_owned())
                .help("Retry")
                .focusable(true)
                .disabled(!retry_enabled)
                .px(10.0)
                .py(5.0)
                .radius(8.0)
                .fill(t.control_track);
            if retry_enabled {
                retry = retry.cursor(rune::Cursor::Pointer).hover(ix::HOVER)
                    .pressable()
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        if action_retry {
                            s.retry_details_action(tx);
                        } else {
                            s.retry_details_load();
                        }
                    });
            }
            error_col = error_col.child(
                row().w_full().child(retry.child(text("Retry").font(type_::LABEL).color(t.text))),
            );
        }
        head = head.child(error_col);
    }
    // The series' playable episode ("S1E3 · Title", details_panel.dart:346-354).
    if is_series {
        if let Some(target_item) = &target {
            let label = [target_item.episode_label().unwrap_or_default(), target_item.name.clone()]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            if !label.is_empty() {
                head = head.child(
                    text(label).key("details-playable-title")
                        .w_full().wrap().max_lines(2)
                        .font(TextStyle::new(14.0, 600.0))
                        .color(t.text),
                );
            }
        }
    }
    // Resume progress ("160 wide, 3 high + time left", details_panel.dart:355-362).
    if let Some(playable_item) = &playable {
        let watching = s.watching(&d.server_id, &playable_item.id);
        let status = watching.map(|played| if played { "Watching ✓" } else { "Watching" }.to_owned());
        if let Some(left) = status.or_else(|| time_left(playable_item)) {
            let progress = watching.map_or_else(|| progress_of(playable_item), |_| s.watching_progress(playable_item));
            head = head.child(
                row().key("details-resume").gap(8.0).items_center()
                    .child(
                        el().w(160.0).h(3.0).radius(1.5).fill(t.control_track).a11y_hidden()
                            .child(
                                el().w((160.0 * progress as f32).max(0.0)).h(3.0).radius(1.5)
                                    .fill(prim)
                                    .a11y_hidden(),
                            ),
                    )
                    .child(text(left).key("details-time-left").font(type_::LABEL).color(t.text_secondary)),
            );
        }
    }
    let mut content = col()
        .key("details-scroll")
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(head);

    if d.loading {
        content = content.child(
            col().px(16.0).child(text("Loading…").key("details-loading").font(type_::BODY).color(t.text_secondary)),
        );
    }
    if let Some(overview) = &shown.overview {
        if !overview.is_empty() {
            content = content.child(
                col().px(16.0).child(
                    text(overview.clone()).key("details-overview").w_full().wrap().font(type_::BODY).color(t.text),
                ),
            );
        }
    }
    if !is_series {
        if let Some(tracks) = tracks_block(&d.item, t) {
            content = content.child(col().px(16.0).pt(12.0).child(tracks));
        }
    }

    if is_series {
        let mut section = col().w_full().px(16.0).gap(8.0);
        let mut header = row().w_full().items_center().gap(8.0)
            .child(text("Episodes").key("details-episodes-title").font(TextStyle::new(14.0, 600.0)).color(t.text))
            .child(el().grow(1.0).a11y_hidden());
        if let Some(season) = d.season_id.as_deref().and_then(|id| d.seasons.iter().find(|s| s.id == id)).cloned() {
            let season_played = season.user_data.played;
            let season_item = season.clone();
            let season_server = d.server_id.clone();
            let season_item_more = season.clone();
            let season_server_more = d.server_id.clone();
            let season_action = if season_played {
                crate::state::menu::JellyfinAction::MarkUnwatched
            } else {
                crate::state::menu::JellyfinAction::MarkWatched
            };
            let season_mark_busy = matches!(action_busy, Some(JellyfinAction::MarkWatched | JellyfinAction::MarkUnwatched));
            let season_mark_tip = if season_played {
                "Mark season unwatched"
            } else {
                "Mark season watched"
            };
            let mut season_mark = el().key(if season_played { "details-season-mark-unwatched" } else { "details-season-mark-watched" })
                .role("button")
                .label(season_mark_tip.to_owned())
                .help(season_mark_tip)
                .focusable(true)
                .disabled(busy)
                .px(7.0)
                .py(5.0)
                .radius(8.0)
                .fill(t.control_track);
            if !busy {
                season_mark = season_mark.cursor(rune::Cursor::Pointer).hover(ix::HOVER)
                    .pressable()
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        let now = tx.clock();
                        s.run_details_action(&season_server, &season_item, season_action, now, tx);
                    });
            }
            let season_icon = if season_mark_busy {
                icon_text(glyphs::LOADER, 15.0, t.text).key("details-season-mark-busy")
            } else {
                icon_text(glyphs::CHECK, 15.0, t.text)
            };
            header = header.child(season_mark.child(season_icon));
            let mut season_more = el().key("details-season-more")
                    .role("button")
                    .label("More".to_owned())
                    .help("More")
                    .focusable(true)
                    .disabled(busy)
                    .px(7.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(t.control_track);
            if !busy {
                season_more = season_more
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_any_press(|s: &mut State, b, p, _tx: &mut Tx| crate::view::menu::note_anchor(s, b, p))
                    .pressable()
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        crate::view::menu::open_at_press(s, tx, crate::state::menu::MenuKind::Jellyfin {
                            server_id: season_server_more.clone(),
                            item: season_item_more.clone(),
                            details: true,
                        });
                    });
            }
            header = header.child(season_more.child(icon_text(glyphs::MORE_VERTICAL, 15.0, t.text)));
        }
        section = section.child(header);
        if d.seasons.len() > 1 {
            let mut chips = row().key("details-seasons").gap(6.0)
                .on_scroll_offset(crate::view::library::scroll_writer(s, "details-seasons"));
            for season in &d.seasons {
                let selected = d.season_id.as_deref() == Some(season.id.as_str());
                let sid = season.id.clone();
                chips = chips.child(
                    el().key(format!("details-season-{}", season.id))
                        .role("button")
                        .label(season.name.clone())
                        .focusable(true)
                        .a11y_selected(selected)
                        .px(10.0)
                        .py(5.0)
                        .radius(8.0)
                        .fill(if selected { prim.alpha(0.25) } else { t.control_track })
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .pressable()
                        .on_press(move |s: &mut State| s.select_season(&sid))
                        .child(text(season.name.clone()).font(type_::LABEL).color(if selected { prim } else { t.text_secondary })),
                );
            }
            let chips = chips
                .scroll_x()
                .scroll_drag_pointer_kinds([PointerKind::Touch, PointerKind::Mouse, PointerKind::Pen])
                .overscroll_behavior_x(rune::OverscrollBehavior::None);
            section = section.child(chips);
        }
        if d.episodes.is_empty() && !d.loading {
            section = section.child(text("No episodes").font(type_::BODY).color(t.text_secondary));
        }
        // Resolve the fallback once, even if it requires scanning the full season.
        let selected = d.target_id.clone().or_else(|| target.map(|item| item.id));
        let theme = *t;
        let build = move |s: &State, index: usize| {
            let Some(d) = &s.details else { return el() };
            let Some(episode) = d.episodes.get(index) else { return el() };
            let is_target = selected.as_deref() == Some(episode.id.as_str());
            let tile = episode_row(s, &theme, dark, d, episode, is_target);
            super::library::observe_episode(tile, &episode.id, index, true)
        };
        if d.episodes.len() <= 16 {
            for index in 0..d.episodes.len() {
                section = section.child(build(s, index));
            }
        } else {
            section = section.child(
                col().key("details-episodes").w_full().gap(8.0)
                    .growth(rune::GrowthSpec::default())
                    .virtual_rows(d.episodes.len(), 46.0, |s: &State, index| {
                        let id = s.details.as_ref().and_then(|d| d.episodes.get(index))
                            .map(|episode| episode.id.as_str()).unwrap_or_default();
                        std::borrow::Cow::Owned(format!("details-episode-{id}"))
                    }, build),
            );
        }
        content = content.child(section);
    }

    let mut panel = col()
        .key("jf-details")
        .w(400.0)
        .h_full()
        .fill(t.card)
        .child(banner)
        .child(content);
    if floating {
        panel = panel
            .radius(14.0)
            .clip_rounded(14.0)
            .border(1.0, t.card_border)
            .shadow(0.0, 8.0, Color::BLACK.alpha(0.4));
    }
    panel
}

/// `YYYY-MM-DD` (UTC) for a premiere timestamp (series_page.dart
/// EpisodeTile meta), via the civil-from-days algorithm.
pub(crate) fn premiere_date(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

fn details_meta(shown: &starsync_core::JellyfinItem, d: &DetailsState, is_series: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(year) = shown.production_year {
        parts.push(year.to_string());
    }
    if is_series && d.seasons.len() > 1 {
        parts.push(format!("{} seasons", d.seasons.len()));
    }
    if is_series {
        if let Some(eps) = shown.recursive_item_count.filter(|n| *n > 0) {
            parts.push(format!("{eps} episodes"));
        }
    }
    if !is_series {
        if let Some(runtime) = shown.run_time_secs() {
            parts.push(format_runtime_secs(runtime));
        }
    }
    if let Some(rating) = &shown.official_rating {
        parts.push(rating.clone());
    }
    if let Some(rating) = shown.community_rating {
        parts.push(format!("★ {rating:.1}"));
    }
    if !is_series && shown.user_data.played {
        parts.push("Watched".to_owned());
    }
    parts.join(" · ")
}

/// Dart `_Tracks` (details_panel.dart:487-528): Video/Audio/Subtitles
/// and File rows for non-series items (movies/videos).
fn tracks_block(item: &starsync_core::JellyfinItem, t: &tok::Theme) -> Option<El> {
    use starsync_core::jellyfin::StreamType;
    let source = item.media_sources.first();
    let streams = match source {
        Some(src) if !src.media_streams.is_empty() => src.media_streams.as_slice(),
        _ => item.media_streams.as_slice(),
    };
    if streams.is_empty() {
        return None;
    }
    let names = |kind: StreamType| -> String {
        streams
            .iter()
            .filter(|st| st.stream_type == kind)
            .map(|st| {
                st.display_title.clone().unwrap_or_else(|| {
                    [st.language.clone(), st.codec.clone()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
            })
            .collect::<Vec<_>>()
            .join("  ·  ")
    };
    let mut rows_spec: Vec<(&'static str, String)> = vec![
        ("Video", names(StreamType::Video)),
        ("Audio", names(StreamType::Audio)),
        ("Subtitles", names(StreamType::Subtitle)),
    ];
    if let Some(src) = source {
        if src.container.is_some() || src.size.is_some() {
            let mut file = src.container.clone().unwrap_or_default();
            if let Some(size) = src.size {
                if !file.is_empty() {
                    file.push_str(" · ");
                }
                file.push_str(&format!("{:.2} GB", size as f64 / (1u64 << 30) as f64));
            }
            rows_spec.push(("File", file));
        }
    }
    let mut tracks = col().key("details-tracks").w_full().gap(6.0);
    for (label, value) in rows_spec {
        if value.is_empty() {
            continue;
        }
        tracks = tracks.child(
            row().key(format!("details-track-{label}")).w_full().items_start().gap(8.0)
                .child(text(label.to_owned()).w(76.0).font(type_::LABEL).color(t.text_secondary))
                .child(text(value).key(format!("details-track-value-{label}")).grow(1.0).wrap().font(type_::LABEL).color(t.text)),
        );
    }
    Some(tracks)
}

fn episode_row(
    s: &State, t: &tok::Theme, _dark: bool, d: &DetailsState,
    episode: &starsync_core::JellyfinItem, is_target: bool,
) -> El {
    let prim = primary(_dark);
    let watching = s.watching(&d.server_id, &episode.id);
    let played = episode.user_data.played || watching == Some(true);
    let title = match episode.index_number {
        Some(n) => format!("E{n} · {}", episode.name),
        None => episode.name.clone(),
    };
    let sub = if watching.is_some() {
        "Watching".to_owned()
    } else if played {
        "watched".to_owned()
    } else {
        time_left(episode).unwrap_or_else(|| {
            episode.run_time_secs().map(format_runtime_secs).unwrap_or_default()
        })
    };
    let url = s.details_episode_image_url(&d.server_id, episode);
    let img = url.as_deref().and_then(|u| s.poster(u));
    let mut thumb = el()
        .key(format!("details-thumb-{}", episode.id))
        .w(64.0)
        .h(36.0)
        .radius(4.0)
        .clip_rounded(4.0)
        .fill(t.control_track);
    thumb = thumb.center().child(icon_text(glyphs::VIDEO, 16.0, t.text_secondary));
    if let Some(image) = img {
        thumb = thumb.child(fade_in_image(
            image,
            format!("details-thumb-img-{}", episode.id),
            SurfaceFit::Fill,
        ));
    }
    if watching.is_some() {
        thumb = thumb.child(el().absolute(0., 33.).size(64. * s.watching_progress(episode) as f32, 3.).fill(prim));
    }
    let episode_id = episode.id.clone();
    let episode_target = episode.id.clone();
    let episode_menu = episode.clone();
    let episode_server = d.server_id.clone();
    let mut texts = col().grow(1.0).gap(1.0)
        .child(
            text(title)
                .font(TextStyle::new(13.0, if is_target { 600.0 } else { 400.0 }))
                .color(if is_target { prim } else if played { t.text_secondary } else { t.text }),
        );
    if !sub.is_empty() {
        texts = texts.child(text(sub).key(format!("details-episode-sub-{}", episode.id)).font(type_::LABEL).color(t.text_secondary));
    }
    let mut row_el = row()
        .key(format!("details-episode-{}", episode.id))
        .role("button")
        .label(episode.name.clone())
        .focusable(true)
        .a11y_selected(is_target)
        .w_full()
        .px(4.0)
        .py(5.0)
        .gap(10.0)
        .items_center()
        .radius(8.0)
        .fill(if is_target { prim.alpha(0.10) } else { Color::TRANSPARENT })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(move |s: &mut State, tx: &mut Tx| {
            let id = episode_id.clone();
            s.tap_episode(&id, tx.clock());
        })
        .on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
            s.target_episode(&episode_target);
            s.open_jellyfin_menu_at(p.x, p.y, &episode_server, episode_menu.clone());
        })
        .child(thumb)
        .child(texts);
    if is_target {
        row_el = row_el.child(icon_text(glyphs::PLAY, 18.0, prim));
    }
    row_el
}

fn fmt_hms(secs: f64) -> String {
    let total = secs.max(0.0) as i64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let sec = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

pub(crate) fn file_details_panel(s: &State, t: &tok::Theme, dark: bool, floating: bool) -> El {
    let Some(path) = s.file_details_path.clone() else {
        return el().key("file-details-empty").a11y_hidden();
    };
    let prim = primary(dark);
    let e = s.file_details_episode(&path);
    let episode_like = e.kind == LocalKind::Episode || e.kind == LocalKind::Extra;
    let title = if episode_like {
        format!("{} · {}", e.title, e.label())
    } else if e.kind == LocalKind::Other {
        match e.parsed.year {
            Some(y) => format!("{} ({y})", e.parsed.series),
            None => e.parsed.series.clone(),
        }
    } else {
        e.title.clone()
    };

    // Banner: the file's poster frame, 180 tall like the Jellyfin panel.
    let mut banner = el()
        .key("file-details-banner")
        .w_full()
        .h(180.0)
        .fill(t.control_track)
        .clip_rounded(0.0);
    banner = banner.child(
        el().absolute(0.0, 0.0).w_full().h_full().center().a11y_hidden()
            .child(icon_text(glyphs::FILM, 36.0, t.text_secondary)),
    );
    if let Some(image) = super::identification::image(s, &e, true).or_else(|| s.thumb_image(&path)) {
        banner = banner.child(fade_in_image(image, "file-details-banner-img", SurfaceFit::Fill));
    }
    banner = banner.child(
        row().w_full().justify_end().padding(4.0).child(
            el().key("file-details-close")
                .role("button")
                .label("Close".to_owned())
                .help("Close")
                .focusable(true)
                .px(8.0)
                .py(6.0)
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| s.close_file_details())
                .child(icon_text(glyphs::CLOSE, 18.0, Color::WHITE)),
        ),
    );

    let duration_ms = s.thumb_duration_ms(&path).filter(|ms| *ms > 0);
    let mut meta_parts: Vec<String> = Vec::new();
    if episode_like {
        meta_parts.push(e.label());
    }
    if let Some(y) = e.parsed.year {
        meta_parts.push(y.to_string());
    }
    if e.file.size > 0 {
        meta_parts.push(crate::view::library::format_size(e.file.size));
    }
    if let Some(ms) = duration_ms {
        meta_parts.push(fmt_hms(ms as f64 / 1000.0));
    }
    let meta = meta_parts.join(" · ");

    let entry = s.watch_store.entry_for_path(&path);
    let played = entry.is_some_and(|en| en.played);
    let resume_at = entry.map(|en| en.resume_at).unwrap_or(0.0);
    let state_line = if played {
        "Watched".to_owned()
    } else if resume_at > 0.0 {
        format!("Resume at {}", fmt_hms(resume_at))
    } else {
        String::new()
    };

    let alone = s.sync.as_ref().map(|side| side.coord.member_count() <= 1).unwrap_or(true);
    let verb = if alone { "Play" } else { "Put it up" };
    let next_path = s.resolve_next_path_cached(&path);

    let mut content = col()
        .key("file-details-scroll")
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(
            col().w_full().padding(16.0).gap(12.0)
                .child(text(title.clone()).key("file-details-title").font(TextStyle::new(20.0, 600.0)).color(t.text))
                .child(text(meta).key("file-details-meta").font(type_::LABEL).color(t.text_secondary))
                .child(text(path.clone()).key("file-details-path").w_full().wrap().font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
        );
    if e.kind == LocalKind::Movie {
        content = content.child(col().w_full().px(16.0).child(super::identification::panel(s, t, dark, &e)));
    }
    if !state_line.is_empty() {
        content = content.child(
            col().px(16.0).child(
                text(state_line).key("file-details-state").font(type_::BODY).color(t.text),
            ),
        );
    }
    let path_play = path.clone();
    let mut buttons = col().key("file-details-actions").w_full().gap(8.0)
        .child(
            el().key("file-details-play")
                .role("button")
                .label(verb.to_owned())
                .help(verb.to_owned())
                .focusable(true)
                .px(16.0)
                .py(9.0)
                .radius(8.0)
                .fill(prim)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(move |s: &mut State| s.play_file_path(&path_play))
                .child(row().gap(7.0).items_center()
                    .child(icon_text(glyphs::PLAY, 16.0, Color::WHITE))
                    .child(text(verb.to_owned()).font(type_::LABEL).color(Color::WHITE))),
        );
    let path_queue = path.clone();
    buttons = buttons.child(
        el().key("file-details-add-queue")
            .role("button")
            .label("Add to queue".to_owned())
            .help("Add to queue")
            .focusable(true)
            .px(12.0)
            .py(9.0)
            .radius(8.0)
            .fill(t.control_track)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(move |s: &mut State, tx: &mut Tx| {
                let now = tx.clock();
                if let Err(e) = s.add_file_to_queue(&path_queue, false, now) {
                    s.show_toast_at(now, e);
                }
            })
            .child(row().gap(7.0).items_center()
                .child(icon_text(glyphs::LIST_VIDEO, 15.0, t.text))
                .child(text("Add to queue").font(type_::LABEL).color(t.text))),
    );
    let path_mark = path.clone();
    buttons = buttons.child(
        el().key(if played { "file-details-mark-unplayed" } else { "file-details-mark-played" })
            .role("button")
            .label(if played { "Mark unwatched".to_owned() } else { "Mark watched".to_owned() })
            .help(if played { "Mark unwatched" } else { "Mark watched" })
            .focusable(true)
            .px(12.0)
            .py(9.0)
            .radius(8.0)
            .fill(t.control_track)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(move |s: &mut State| s.mark_file_watched(&path_mark, !played))
            .child(row().gap(7.0).items_center()
                .child(icon_text(glyphs::CHECK, 15.0, t.text))
                .child(text(if played { "Mark unwatched" } else { "Mark watched" }).font(type_::LABEL).color(t.text))),
    );
    if let Some(next) = next_path {
        buttons = buttons.child(
            el().key("file-details-next")
                .role("button")
                .label("Next episode".to_owned())
                .help("Next episode")
                .focusable(true)
                .px(12.0)
                .py(9.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(move |s: &mut State| s.play_file_path(&next))
                .child(row().gap(7.0).items_center()
                    .child(icon_text(glyphs::SKIP_FORWARD, 15.0, t.text))
                    .child(text("Next episode").font(type_::LABEL).color(t.text))),
        );
    }
    content = content.child(col().px(16.0).child(buttons));
    if let Some(error) = &s.files_error {
        content = content.child(
            col().px(16.0).pt(12.0).child(
                el().key("file-details-error")
                    .w_full()
                    .padding(10.0)
                    .radius(8.0)
                    .fill(t.control_track)
                    .child(text(error.clone()).font(type_::LABEL).color(t.text)),
            ),
        );
    }

    let mut panel = col()
        .key("file-details")
        .w(400.0)
        .h_full()
        .fill(t.card)
        .child(banner)
        .child(content);
    if floating {
        panel = panel
            .radius(14.0)
            .clip_rounded(14.0)
            .border(1.0, t.card_border)
            .shadow(0.0, 8.0, Color::BLACK.alpha(0.4));
    }
    panel
}
