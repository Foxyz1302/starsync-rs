//! The Jellyfin details panel (Dart `jellyfin/details_panel.dart`):
//! 400 px, docked at window width ≥1000, floating card below that
//! (`shell/library_tab.dart:63-64,327-361`). Banner art, title/meta,
//! Play (resume/next-unwatched episode for a series), watched-mark
//! actions, synopsis, season picker + episode rows (click picks,
//! double-click puts up — Dart `_tapEpisode`).

use rune::tok::{self, type_};
use rune::{Color, El, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, row, text};
use starsync_core::jellyfin::ItemKind;
use starsync_core::library::LocalKind;

use crate::state::library::{DetailsState, format_runtime_secs, progress_of, time_left};
use crate::state::State;
use crate::view::icons::{glyphs, icon_text};
use crate::view::primary;

fn srgb_green() -> Color {
    let ch = |v: u8| rune::color::srgb_decode(v as f32 / 255.0);
    Color { r: ch(0x69), g: ch(0xf0), b: ch(0xae), a: 1.0 }
}

pub(crate) fn details_panel(s: &State, t: &tok::Theme, dark: bool, floating: bool) -> El {
    let Some(d) = &s.details else {
        return el().key("jf-details-empty").a11y_hidden();
    };
    // Parity slice 1: an episode's own page (click on an episode
    // row, or opening an episode item) replaces the series list;
    // Back (and Esc) return to it.
    if let Some(episode) = s.viewing_episode_item() {
        return episode_page(s, t, dark, floating, &episode);
    }
    let prim = primary(dark);
    let is_series = d.item.kind() == ItemKind::Series;
    let target = s.details_target();
    let subject_played = if is_series {
        d.item.user_data.played
    } else if d.item.kind() == ItemKind::Episode {
        target.as_ref().map(|x| x.user_data.played).unwrap_or(d.item.user_data.played)
    } else {
        d.item.user_data.played
    };

    // Banner (h180) with the close button over its top-right.
    let banner_url = s.details_banner_url();
    let banner_img = banner_url.as_deref().and_then(|u| s.poster(u));
    let mut banner = el()
        .key("details-banner")
        .w_full()
        .h(180.0)
        .fill(t.control_track)
        .clip_rounded(0.0);
    if let Some(image) = banner_img {
        banner = banner.child(
            el().absolute(0.0, 0.0).w_full().h_full()
                .pixels_fit(image.pixels(), SurfaceFit::Fill)
                .a11y_hidden(),
        );
    }
    banner = banner.child(
        row().w_full().justify_end().padding(4.0).child(
            el().key("details-close")
                .role("button")
                .label("Close".to_owned())
                .focusable(true)
                .px(8.0)
                .py(6.0)
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .on_press(|s: &mut State| s.close_details())
                .child(icon_text(glyphs::CLOSE, 18.0, Color::WHITE)),
        ),
    );

    let meta = details_meta(d, is_series);
    let alone = s.sync.as_ref().map(|side| side.coord.member_count() <= 1).unwrap_or(true);
    let verb = if alone { "Play" } else { "Put it up" };
    let play_label = match (&target, is_series) {
        (Some(t), true) => format!("{verb} · {}", t.episode_label().unwrap_or_else(|| t.name.clone())),
        _ => verb.to_owned(),
    };

    let mut head = col().w_full().padding(16.0).gap(12.0)
                .child(text(d.item.name.clone()).key("details-title").font(TextStyle::new(20.0, 600.0)).color(t.text))
                .child(text(meta).key("details-meta").font(type_::LABEL).color(t.text_secondary))
                .child(
                    row().w_full().gap(8.0).items_center()
                        .child(
                            el().key("details-play")
                                .role("button")
                                .label(play_label.clone())
                                .focusable(true)
                                .px(16.0)
                                .py(9.0)
                                .radius(8.0)
                                .fill(prim)
                                .cursor(rune::Cursor::Pointer)
                                .on_press(|s: &mut State| s.play_details())
                                .child(
                                    row().gap(7.0).items_center()
                                        .child(icon_text(glyphs::PLAY, 16.0, Color::WHITE))
                                        .child(text(play_label).font(type_::LABEL).color(Color::WHITE)),
                                ),
                        )
                        .child({
                            let item = target.clone().unwrap_or_else(|| d.item.clone());
                            let server_id = d.server_id.clone();
                            el().key("details-add-queue")
                                .role("button")
                                .label("Add to queue".to_owned())
                                .focusable(true)
                                .px(12.0)
                                .py(9.0)
                                .radius(8.0)
                                .fill(t.control_track)
                                .cursor(rune::Cursor::Pointer)
                                .on_press(move |s: &mut State, tx: &mut Tx| {
                                    let ref_ = starsync_core::JellyfinRef::from_item(&item, &server_id);
                                    let now = tx.clock();
                                    if let Err(e) = s.add_jellyfin_to_queue(&ref_, now) {
                                        s.show_toast_at(now, e);
                                    }
                                })
                                .child(
                                    row().gap(7.0).items_center()
                                        .child(icon_text(glyphs::LIST_VIDEO, 15.0, t.text))
                                        .child(text("Add to queue").font(type_::LABEL).color(t.text)),
                                )
                        })
                        .child(
                            el().key(if subject_played { "details-mark-unplayed" } else { "details-mark-played" })
                                .role("button")
                                .label(if subject_played { "Mark unwatched".to_owned() } else { "Mark watched".to_owned() })
                                .focusable(true)
                                .px(12.0)
                                .py(9.0)
                                .radius(8.0)
                                .fill(t.control_track)
                                .cursor(rune::Cursor::Pointer)
                                .on_press(move |s: &mut State| s.mark_details(!subject_played))
                                .child(
                                    row().gap(7.0).items_center()
                                        .child(icon_text(glyphs::CHECK, 15.0, t.text))
                                        .child(text(if subject_played { "Mark unwatched" } else { "Mark watched" }).font(type_::LABEL).color(t.text)),
                                ),
                        ),
                );
    // Remove from Continue (item_actions.dart:100-105 — in Dart an
    // icon button beside these, and in the ⋮ menu; here a labelled
    // button under the row, the panel's established menu stand-in).
    if s.details_in_continue() {
        head = head.child(
            el().key("details-remove-continue")
                .role("button")
                .label("Remove from Continue".to_owned())
                .focusable(true)
                .px(12.0)
                .py(9.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .on_press(|s: &mut State| s.remove_from_continue_details())
                .child(
                    row().gap(7.0).items_center()
                        .child(icon_text(glyphs::CIRCLE_MINUS, 15.0, t.text))
                        .child(text("Remove from Continue").font(type_::LABEL).color(t.text)),
                ),
        );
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
    if let Some(target_item) = &target {
        if let Some(left) = time_left(target_item) {
            let progress = progress_of(target_item);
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
    if let Some(error) = &d.error {
        content = content.child(
            col().px(16.0).child(
                el().key("details-error")
                    .w_full()
                    .padding(10.0)
                    .radius(8.0)
                    .fill(t.control_track)
                    .child(text(error.clone()).font(type_::LABEL).color(t.text)),
            ),
        );
    }
    if let Some(overview) = &d.item.overview {
        if !overview.is_empty() {
            content = content.child(
                col().px(16.0).child(
                    text(overview.clone()).key("details-overview").w_full().wrap().font(type_::BODY).color(t.text),
                ),
            );
        }
    }

    if is_series || d.item.kind() == ItemKind::Episode {
        let mut section = col().w_full().px(16.0).gap(8.0);
        let header = row().w_full().items_center().gap(8.0)
            .child(text("Episodes").key("details-episodes-title").font(TextStyle::new(14.0, 600.0)).color(t.text));
        section = section.child(header);
        if d.seasons.len() > 1 {
            let mut chips = row().key("details-seasons").gap(6.0);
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
                        .on_press(move |s: &mut State| s.select_season(&sid))
                        .child(text(season.name.clone()).font(type_::LABEL).color(if selected { prim } else { t.text_secondary })),
                );
            }
            section = section.child(chips.scroll_x());
        }
        if d.episodes.is_empty() && !d.loading {
            section = section.child(text("No episodes").font(type_::BODY).color(t.text_secondary));
        }
        for episode in &d.episodes {
            section = section.child(episode_row(s, t, dark, d, episode));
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
fn premiere_date(ms: i64) -> String {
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

fn ep_button(
    key: &str,
    label: &str,
    filled: bool,
    glyph: &'static str,
    t: &tok::Theme,
    dark: bool,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let prim = primary(dark);
    el().key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .px(12.0)
        .py(9.0)
        .radius(8.0)
        .fill(if filled { prim } else { t.control_track })
        .cursor(rune::Cursor::Pointer)
        .on_press(press)
        .child(
            row().gap(7.0).items_center()
                .child(icon_text(glyph, 15.0, if filled { Color::WHITE } else { t.text }))
                .child(text(label.to_owned()).font(type_::LABEL).color(if filled { Color::WHITE } else { t.text })),
        )
}

/// The episode details page (parity slice 1): banner, Back to the
/// series list, title/meta (label, runtime, premiere date, ratings,
/// genres), resume progress, Play/Put it up + Add to queue + Play
/// next + Mark watched/unwatched, overview, and the file's streams
/// (Dart `_Tracks`, details_panel.dart:487-528). A second press on
/// the page within the double-click window puts the episode up
/// (see `State::tap_episode`).
fn episode_page(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    floating: bool,
    ep: &starsync_core::JellyfinItem,
) -> El {
    use starsync_core::jellyfin::StreamType;

    let prim = primary(dark);
    let d = s.details.as_ref().expect("episode page inside details");
    let server_id = d.server_id.clone();
    let ep_id = ep.id.clone();

    // Banner: the episode's own art (thumb → backdrop → primary,
    // the row's chain), Back top-left, Close top-right.
    let banner_url = s.card_image_url(&server_id, ep, true);
    let banner_img = banner_url.as_deref().and_then(|u| s.poster(u));
    let mut banner = el()
        .key("episode-banner")
        .w_full()
        .h(180.0)
        .fill(t.control_track)
        .clip_rounded(0.0);
    if let Some(image) = banner_img {
        banner = banner.child(
            el().absolute(0.0, 0.0).w_full().h_full()
                .pixels_fit(image.pixels(), SurfaceFit::Fill)
                .a11y_hidden(),
        );
    }
    banner = banner.child(
        row().w_full().h(38.0).items_start().justify_between().padding(4.0)
            .child(
                el().key("episode-back")
                    .role("button")
                    .label("Back to episodes".to_owned())
                    .focusable(true)
                    .px(8.0)
                    .py(6.0)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .on_press(|s: &mut State| {
                        s.back_to_series_list();
                    })
                    .child(
                        row().gap(4.0).items_center()
                            .child(icon_text(glyphs::ARROW_LEFT, 16.0, Color::WHITE))
                            .child(text("Episodes").font(type_::LABEL).color(Color::WHITE)),
                    ),
            )
            .child(
                el().key("details-close")
                    .role("button")
                    .label("Close".to_owned())
                    .focusable(true)
                    .px(8.0)
                    .py(6.0)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .on_press(|s: &mut State| s.close_details())
                    .child(icon_text(glyphs::CLOSE, 18.0, Color::WHITE)),
            ),
    );

    let series_line = ep.series_name.clone().unwrap_or_else(|| {
        if d.item.kind() == ItemKind::Series { d.item.name.clone() } else { String::new() }
    });
    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(label) = ep.episode_label() {
        meta_parts.push(label);
    }
    if let Some(runtime) = ep.run_time_secs() {
        meta_parts.push(format_runtime_secs(runtime));
    }
    if let Some(ms) = ep.premiere_date_ms {
        meta_parts.push(premiere_date(ms));
    }
    if let Some(rating) = &ep.official_rating {
        meta_parts.push(rating.clone());
    }
    if let Some(rating) = ep.community_rating {
        meta_parts.push(format!("★ {rating:.1}"));
    }
    if ep.user_data.played {
        meta_parts.push("Watched".to_owned());
    }
    let meta = meta_parts.join(" · ");

    let alone = s.sync.as_ref().map(|side| side.coord.member_count() <= 1).unwrap_or(true);
    let resumable = ep.user_data.is_resumable();
    let verb = if resumable && alone { "Resume" } else if alone { "Play" } else { "Put it up" };
    let short = ep.episode_label().unwrap_or_else(|| ep.name.clone());
    let play_label = format!("{verb} · {short}");

    let played = ep.user_data.played;
    let ep_queue = ep.clone();
    let ep_next = ep.clone();
    let server_id_queue = server_id.clone();
    let mut head = col().w_full().padding(16.0).gap(12.0)
        .child(text(ep.name.clone()).key("episode-title").font(TextStyle::new(20.0, 600.0)).color(t.text));
    if !series_line.is_empty() {
        head = head.child(
            text(series_line).key("episode-series").font(type_::LABEL).color(t.text_secondary),
        );
    }
    head = head
        .child(text(meta).key("episode-meta").font(type_::LABEL).color(t.text_secondary))
        .child(
            row().w_full().gap(8.0).items_center()
                .child(ep_button("episode-play", &play_label, true, glyphs::PLAY, t, dark, |s: &mut State, _tx: &mut Tx| {
                    s.play_details();
                }))
                .child(ep_button("episode-add-queue", "Add to queue", false, glyphs::LIST_VIDEO, t, dark, move |s: &mut State, tx: &mut Tx| {
                    let ref_ = starsync_core::JellyfinRef::from_item(&ep_queue, &server_id);
                    let now = tx.clock();
                    if let Err(e) = s.add_jellyfin_to_queue(&ref_, now) {
                        s.show_toast_at(now, e);
                    }
                }))
                .child(ep_button("episode-play-next", "Play next", false, glyphs::SKIP_FORWARD, t, dark, move |s: &mut State, tx: &mut Tx| {
                    let ref_ = starsync_core::JellyfinRef::from_item(&ep_next, &server_id_queue);
                    let now = tx.clock();
                    if let Err(e) = s.add_jellyfin_to_queue_at(&ref_, true, now) {
                        s.show_toast_at(now, e);
                    }
                })),
        )
        .child(ep_button(
            if played { "episode-mark-unplayed" } else { "episode-mark-played" },
            if played { "Mark unwatched" } else { "Mark watched" },
            false,
            glyphs::CHECK,
            t,
            dark,
            move |s: &mut State, _tx: &mut Tx| s.mark_details(!played),
        ));
    if !ep.genres.is_empty() {
        head = head.child(
            text(ep.genres.join(" · ")).key("episode-genres").font(type_::LABEL).color(t.text_secondary),
        );
    }
    if let Some(left) = time_left(ep) {
        let progress = progress_of(ep);
        head = head.child(
            row().key("episode-resume").gap(8.0).items_center()
                .child(
                    el().w(160.0).h(3.0).radius(1.5).fill(t.control_track).a11y_hidden()
                        .child(el().w((160.0 * progress as f32).max(0.0)).h(3.0).radius(1.5).fill(prim).a11y_hidden()),
                )
                .child(text(left).key("episode-time-left").font(type_::LABEL).color(t.text_secondary)),
        );
    }

    let mut content = col()
        .key("episode-scroll")
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(head);
    if let Some(error) = &d.error {
        content = content.child(
            col().px(16.0).child(
                el().key("episode-error")
                    .w_full()
                    .padding(10.0)
                    .radius(8.0)
                    .fill(t.control_track)
                    .child(text(error.clone()).font(type_::LABEL).color(t.text)),
            ),
        );
    }
    if let Some(overview) = &ep.overview {
        if !overview.is_empty() {
            content = content.child(
                col().px(16.0).child(
                    text(overview.clone()).key("episode-overview").w_full().wrap().font(type_::BODY).color(t.text),
                ),
            );
        }
    }
    // Streams (Dart `_Tracks`): one line per track kind + the file.
    let source = ep.media_sources.first();
    let streams = match source {
        Some(src) if !src.media_streams.is_empty() => src.media_streams.as_slice(),
        _ => ep.media_streams.as_slice(),
    };
    if !streams.is_empty() || source.is_some_and(|src| src.container.is_some() || src.size.is_some()) {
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
        let mut tracks = col().key("episode-tracks").w_full().px(16.0).gap(6.0);
        for (label, value) in rows_spec {
            if value.is_empty() {
                continue;
            }
            tracks = tracks.child(
                row().w_full().items_start().gap(8.0)
                    .child(text(label.to_owned()).key(format!("episode-track-label-{label}")).font(type_::LABEL).color(t.text_secondary))
                    .child(text(value).key(format!("episode-track-value-{label}")).w_full().wrap().font(type_::LABEL).color(t.text)),
            );
        }
        content = content.child(col().w_full().pt(12.0).child(tracks));
    }

    let mut panel = col()
        .key("episode-details-page")
        .w(400.0)
        .h_full()
        .fill(t.card)
        // Fresh-down observer (P0): the second tap of a double-click
        // must start with its own button-down on this page; the
        // release of the click that opened the page (native path:
        // down on the row, up here) is ignored by `tap_episode_page`.
        .on_any_press(|s: &mut State, _b, _e, _tx: &mut Tx| {
            s.note_episode_page_down();
        })
        .on_press(move |s: &mut State, tx: &mut Tx| {
            let id = ep_id.clone();
            s.tap_episode_page(&id, tx.clock());
        })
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

fn details_meta(d: &DetailsState, is_series: bool) -> String {
    let shown = &d.item;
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

fn episode_row(s: &State, t: &tok::Theme, _dark: bool, d: &DetailsState, episode: &starsync_core::JellyfinItem) -> El {
    let prim = primary(_dark);
    let is_target = d.target_id.as_deref() == Some(episode.id.as_str())
        || (d.target_id.is_none() && s.details_target().is_some_and(|x| x.id == episode.id));
    let played = episode.user_data.played;
    let title = match episode.index_number {
        Some(n) => format!("E{n} · {}", episode.name),
        None => episode.name.clone(),
    };
    let sub = if played {
        "watched".to_owned()
    } else {
        time_left(episode).unwrap_or_else(|| {
            episode.run_time_secs().map(format_runtime_secs).unwrap_or_default()
        })
    };
    let url = s.card_image_url(&d.server_id, episode, true);
    let img = url.as_deref().and_then(|u| s.poster(u));
    let mut thumb = el()
        .key(format!("details-thumb-{}", episode.id))
        .w(64.0)
        .h(36.0)
        .radius(4.0)
        .clip_rounded(4.0)
        .fill(t.control_track);
    if let Some(image) = img {
        thumb = thumb.child(el().w_full().h_full().pixels_fit(image.pixels(), SurfaceFit::Fill).a11y_hidden());
    } else {
        thumb = thumb.center().child(icon_text(glyphs::VIDEO, 16.0, t.text_secondary));
    }
    let episode_id = episode.id.clone();
    let mut texts = col().grow(1.0).gap(1.0)
        .child(
            text(title)
                .font(TextStyle::new(13.0, if is_target { 600.0 } else { 400.0 }))
                .color(if is_target { prim } else if played { t.text_secondary } else { t.text }),
        );
    if !sub.is_empty() {
        texts = texts.child(text(sub).font(type_::LABEL).color(t.text_secondary));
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
        .on_press(move |s: &mut State, tx: &mut Tx| {
            let id = episode_id.clone();
            s.tap_episode(&id, tx.clock());
        })
        .child(thumb)
        .child(texts);
    if played {
        row_el = row_el.child(
            el().key(format!("details-watched-{}", episode.id)).a11y_hidden()
                .child(icon_text(glyphs::CHECK, 16.0, srgb_green())),
        );
    }
    if is_target {
        row_el = row_el.child(icon_text(glyphs::PLAY, 18.0, prim));
    }
    row_el
}

// ---------------------------------------------------------------------
// File details panel (the Files tab's tile press; see
// view/library.rs). Dart's file rows/cards play on tap and carry
// their actions in a right-click menu (Play / Add to queue / Play
// next) — this panel is the brief's shell-pattern equivalent:
// Play (Put it up when not alone), Mark watched, Next episode.
// Queue actions arrive with the q6 queue slice.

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
    if let Some(image) = super::identification::image(s, &e, true).or_else(|| s.thumb_image(&path)) {
        banner = banner.child(
            el().absolute(0.0, 0.0).w_full().h_full()
                .pixels_fit(image.pixels(), SurfaceFit::Fill)
                .a11y_hidden(),
        );
    } else {
        banner = banner.center().child(icon_text(glyphs::FILM, 36.0, t.text_secondary));
    }
    banner = banner.child(
        row().w_full().justify_end().padding(4.0).child(
            el().key("file-details-close")
                .role("button")
                .label("Close".to_owned())
                .focusable(true)
                .px(8.0)
                .py(6.0)
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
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
                .focusable(true)
                .px(16.0)
                .py(9.0)
                .radius(8.0)
                .fill(prim)
                .cursor(rune::Cursor::Pointer)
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
            .focusable(true)
            .px(12.0)
            .py(9.0)
            .radius(8.0)
            .fill(t.control_track)
            .cursor(rune::Cursor::Pointer)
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
            .focusable(true)
            .px(12.0)
            .py(9.0)
            .radius(8.0)
            .fill(t.control_track)
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut State| s.mark_file_watched(&path_mark, !played))
            .child(row().gap(7.0).items_center()
                .child(icon_text(glyphs::CHECK, 15.0, t.text))
                .child(text(if played { "Mark unwatched" } else { "Mark watched" }).font(type_::LABEL).color(t.text))),
    );
    if next_path.is_some() {
        buttons = buttons.child(
            el().key("file-details-next")
                .role("button")
                .label("Next episode".to_owned())
                .focusable(true)
                .px(12.0)
                .py(9.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .on_press(|s: &mut State| s.play_next_episode())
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
