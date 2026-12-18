use crate::{
    files::anilist::{Entry, Match, Target},
    state::identification::{MatchRef, PinScope},
    state::State,
    view::icons::{glyphs, icon_text},
    view::settings::action_button,
};
use crate::view::interaction::PressFeedback;
use crate::view::PopTransition;
use leaf_ui::fade_in_image;
use rune::{
    El, TextStyle, Tx, col, el, row, text, text_input,
    tok::{self, type_},
};
use starsync_core::library::LocalEpisode;

pub fn matched<'a>(s: &'a State, e: &LocalEpisode) -> Option<MatchRef<'a>> {
    s.identification.effective_match(e)
}

pub fn image<'a>(s: &'a State, e: &LocalEpisode, banner: bool) -> Option<&'a rune::Image> {
    let m = matched(s, e)?;
    if banner {
        if let Some(pic) = m.entry.banner.as_deref().and_then(|url| s.poster(url)) {
            return Some(pic);
        }
    }
    m.entry.cover.as_deref().and_then(|url| s.poster(url))
}

pub fn batch(s: &State, t: &tok::Theme, dark: bool) -> El {
    let i = &s.identification;
    let mut line = col().w_full().gap(5.);
    let note = if i.busy() {
        "Looking up titles on AniList…"
    } else if i.message.is_empty() || !i.editing.is_empty() {
        "Sends up to 25 unmatched titles from this view to AniList."
    } else {
        &i.message
    };
    if !i.busy() {
        line = line.child(action_button(
            "anilist-batch",
            "Match with AniList",
            false,
            t,
            dark,
            |s, _| s.match_library(),
        ));
    } else if !i.pending.is_empty() {
        line = line.child(action_button(
            "anilist-stop",
            "Stop after current title",
            false,
            t,
            dark,
            |s, _| s.identification.pending.clear(),
        ));
    }
    line.child(
        text(note.to_owned())
            .w_full()
            .wrap()
            .font(type_::LABEL)
            .color(t.text_secondary),
    )
}

pub fn panel(s: &State, t: &tok::Theme, dark: bool, e: &LocalEpisode) -> El {
    let i = &s.identification;
    let Some(target) = Target::for_file(e) else {
        return col();
    };
    let key = target.key.clone();
    let mut out = col().key("anilist-panel").w_full().gap(7.);
    let note = |s: String| {
        text(s)
            .w_full()
            .wrap()
            .font(type_::BODY)
            .color(t.text_secondary)
    };
    let selected = i.effective_match(e);
    if let Some(m) = selected {
        let mut label = format!("AniList · {}", m.entry.label());
        if let Some(scope) = m.pinned {
            label.push_str(match scope {
                PinScope::Folder => " · pinned for this folder",
                PinScope::Show => " · pinned",
            });
        }
        out = out.child(note(label));
    }
    if i.busy() {
        return out.child(note("Looking up titles…".into()));
    }
    if i.editing != key {
        let label = if selected.is_some() {
            "Change match"
        } else {
            "Identify with AniList"
        };
        let movie = target.movie;
        out = out.child(action_button(
            "anilist-edit",
            label,
            false,
            t,
            dark,
            move |s, _| s.identification.edit(&target),
        ));
        if let Some(m) = selected.filter(|_| !movie) {
            let mut controls = row().gap(8.).items_center();
            for (step, label) in [(-1, "−"), (1, "+")] {
                let file = e.clone();
                controls = controls.child(action_button(
                    &format!("offset-{step}"),
                    label,
                    false,
                    t,
                    dark,
                    move |s, _| {
                        s.identification.adjust_offset(&file, step);
                    },
                ));
            }
            out = out.child(
                controls.child(
                    text(format!("Episode offset {:+}", m.offset))
                        .font(type_::LABEL)
                        .color(t.text),
                ),
            );
        }
        return out;
    }
    let search = target.clone();
    out = out.child(
        text_input(&i.query, type_::BODY)
            .key("anilist-title")
            .label("AniList title")
            .w_full()
            .h(36.)
            .py(8.)
            .px(10.)
            .radius(8.)
            .fill(t.control_track)
            .color(t.text)
            .single_line()
            .on_edit(|s: &mut State| &mut s.identification.query)
            .on_submit(move |s: &mut State, _: &mut Tx| s.identification.lookup(search.clone())),
    );
    out = out.child(
        row()
            .gap(6.)
            .child(action_button(
                "anilist-search",
                "Search",
                true,
                t,
                dark,
                move |s, _| s.identification.lookup(target.clone()),
            ))
            .child(action_button(
                "anilist-close",
                "Cancel",
                false,
                t,
                dark,
                |s, _| {
                    s.identification.editing.clear();
                    s.identification.results.clear();
                },
            )),
    );
    if i.matches.contains_key(&key) {
        let key = key.clone();
        out = out.child(action_button(
            "anilist-clear",
            "Use local artwork",
            false,
            t,
            dark,
            move |s, _| s.identification.change(&key, None),
        ));
    }
    if !i.message.is_empty() {
        out = out.child(note(i.message.clone()))
    }
    for entry in &i.results {
        let key = key.clone();
        let id = entry.id;
        let label = entry.label();
        out = out.child(
            col()
                .w_full()
                .padding(9.)
                .radius(8.)
                .fill(t.control_track)
                .key(format!("anilist-pick-{id}"))
                .role("button")
                .focusable(true)
                .label(label.clone())
                .cursor(rune::Cursor::Pointer)
                .hover(crate::view::interaction::HOVER)
                .pressable()
                .on_press(move |s: &mut State| {
                    let i = &mut s.identification;
                    if let Some(entry) = i.results.iter().find(|e| e.id == id).cloned() {
                        i.change(&key, Some(Match { entry, offset: 0 }))
                    }
                })
                .child(text(label).font(type_::BODY).color(t.text).w_full().wrap()),
        );
    }
    out
}

// ---------------------------------------------------------------------
// Files corrections dialogs (Dart files/ui/library_view.dart
// WrongShowDialog / _EpisodeNumbersDialog), rendered over the Files
// body by library_view.

fn base_name(path: &str) -> String {
    path.split(['/', '\\'])
        .filter(|p| !p.is_empty())
        .last()
        .unwrap_or(path)
        .to_owned()
}

fn dialog_layer(key: &str, t: &tok::Theme, card: El) -> El {
    el().key(key)
        .scrim_fade()
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .child(
            el().key(format!("{key}-scrim"))
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(rune::Color::BLACK.alpha(0.26))
                .cursor(rune::Cursor::Default)
                .on_press(|s: &mut State| s.identification.close_dialogs()),
        )
        .child(
            row()
                .w_full()
                .h_full()
                .justify_center()
                .items_center()
                .padding(16.0)
                .child(card.pop_in()),
        )
}

pub(crate) fn dialogs(s: &State, t: &tok::Theme, dark: bool) -> El {
    if s.identification.wrong_show.is_some() {
        return wrong_show_dialog(s, t, dark);
    }
    if s.identification.episode_numbers.is_some() {
        return episode_numbers_dialog(s, t, dark);
    }
    el().key("files-dialogs-none").a11y_hidden()
}

fn wrong_show_dialog(s: &State, t: &tok::Theme, dark: bool) -> El {
    let Some(d) = s.identification.wrong_show.as_ref() else {
        return el().a11y_hidden();
    };
    let scheme_err = rune::Color { r: 0.95, g: 0.45, b: 0.45, a: 1.0 };
    let i = &s.identification;
    let show_pin = i.show_pins.get(&d.show_key);
    let folder_pins = i.show_folder_pins(&d.folders);
    let mut content = col().w(520.0).gap(10.0)
        .child(text("Wrong show?").key("wrong-show-title").font(type_::TITLE).color(t.text))
        .child(
            text(format!(
                "Search AniList and pick what \"{}\" really is. A pin wins over the automatic match and survives rescans.",
                d.show_title
            ))
            .w_full()
            .wrap()
            .font(type_::BODY)
            .color(t.text_secondary),
        )
        .child(
            row().w_full().gap(8.0).items_center()
                .child(
                    text_input(&d.query, type_::BODY)
                        .key("wrong-show-query")
                        .label("Title on AniList".to_owned())
                        .placeholder("Title on AniList".to_owned(), t.text_secondary)
                        .w_full()
                        .h(36.0)
                        .py(8.0)
                        .px(10.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .color(t.text)
                        .single_line()
                        .on_edit(|s: &mut State| {
                            &mut s.identification.wrong_show.as_mut().expect("wrong show dialog").query
                        })
                        .on_submit(|s: &mut State, _tx: &mut Tx| s.search_wrong_show()),
                )
                .child(
                    action_button(
                        "wrong-show-search",
                        "Search",
                        false,
                        t,
                        dark,
                        |s: &mut State, _tx: &mut Tx| s.search_wrong_show(),
                    )
                    .help("Search"),
                ),
        );
    if d.folders.len() > 1 || !folder_pins.is_empty() {
        let current = match &d.folder {
            None => "For this show everywhere".to_owned(),
            Some(f) => format!("Only the folder \"{}\"", base_name(f)),
        };
        let folder_control = el().key("wrong-show-folder")
            .role("button")
            .label(current.clone())
            .focusable(true)
            .px(10.0)
            .py(7.0)
            .radius(8.0)
            .fill(t.control_track)
            .cursor(rune::Cursor::Pointer)
            .hover(crate::view::interaction::HOVER)
            .pressable()
            .on_any_press(|s: &mut State, _b, p, _tx: &mut Tx| {
                crate::view::menu::note_anchor(s, p)
            })
            .on_press(|s: &mut State, _tx: &mut Tx| {
                let (x, y) = s.menu_anchor;
                s.open_context_menu(x, y, crate::state::menu::MenuKind::WrongShowFolders);
            })
            .child(
                row().gap(4.0).items_center()
                    .child(text(current).font(type_::LABEL).color(t.text))
                    .child(icon_text(glyphs::CHEVRON_DOWN, 14.0, t.text_secondary)),
            );
        content = content.child(row().w_full().items_center().child(el().grow(1.0).child(folder_control)));
    }
    let hits_h = (d.results.len() as f32 * 58.0).clamp(64.0, 320.0);
    let mut results = col().key("wrong-show-results").w_full().gap(2.0);
    if d.searching && d.results.is_empty() {
        results = results.child(
            row().key("wrong-show-searching").gap(8.0).items_center()
                .child(crate::view::icons::icon_text(crate::view::icons::glyphs::LOADER, 18.0, t.text_secondary))
                .child(text("Searching AniList…").font(type_::BODY).color(t.text_secondary)),
        );
    } else if let Some(error) = &d.error {
        results = results.child(
            text(error.clone()).key("wrong-show-error").w_full().wrap().font(type_::BODY).color(scheme_err),
        );
    } else if d.results.is_empty() {
        results = results.child(
            text("Nothing found").key("wrong-show-empty").font(type_::BODY).color(t.text_secondary),
        );
    } else {
        for e in &d.results {
            let id = e.id;
            let title = e.title.clone();
            let sub = e.hit_subtitle();
            let cover = e.cover.as_deref().and_then(|u| s.poster(u));
            let mut row_el = row()
                .key(format!("hit:{id}"))
                .role("button")
                .label(format!("{title} — {sub}"))
                .focusable(true)
                .w_full()
                .px(6.0)
                .py(5.0)
                .gap(10.0)
                .items_center()
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .hover(crate::view::interaction::HOVER)
                .pressable()
                .on_press(move |s: &mut State| {
                    let entry = s
                        .identification
                        .wrong_show
                        .as_ref()
                        .and_then(|d| d.results.iter().find(|e| e.id == id).cloned());
                    if let Some(entry) = entry {
                        s.identification.choose_wrong_show_entry(entry);
                    }
                });
            let mut thumb = el().size(32.0, 48.0).radius(4.0).clip_rounded(4.0).fill(t.control_track);
            if let Some(img) = cover {
                thumb = thumb.child(fade_in_image(
                    img,
                    format!("identification-hit-{id}"),
                    rune::SurfaceFit::Fill,
                ));
            }
            row_el = row_el
                .child(thumb)
                .child(
                    col().grow(1.0).min_w(0.0).gap(1.0)
                        .child(text(title).w_full().truncate().font(TextStyle::new(13.0, 500.0)).color(t.text))
                        .child(text(sub).w_full().truncate().font(TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
                );
            results = results.child(row_el);
        }
    }
    content = content.child(
        col().w_full().h(hits_h).min_h(0.0).scroll(rune::ScrollSpec { stick_bottom: false }).child(results),
    );
    let mut actions = row().w_full().gap(6.0).justify_end().flex_wrap();
    if show_pin.is_some() {
        let show_key = d.show_key.clone();
        actions = actions.child(action_button(
            "wrong-show-remove-pin",
            "Remove the pin",
            false,
            t,
            dark,
            move |s: &mut State, _tx: &mut Tx| {
                s.identification.unpin_show(&show_key);
                s.identification.close_wrong_show();
            },
        ));
    }
    for (idx, folder) in folder_pins.iter().enumerate() {
        let folder = folder.clone();
        actions = actions.child(action_button(
            &format!("wrong-show-unpin-{idx}"),
            &format!("Unpin \"{}\"", base_name(&folder)),
            false,
            t,
            dark,
            move |s: &mut State, _tx: &mut Tx| {
                s.identification.unpin_folder(&folder);
                s.identification.close_wrong_show();
            },
        ));
    }
    actions = actions.child(action_button(
        "wrong-show-cancel",
        "Cancel",
        false,
        t,
        dark,
        |s: &mut State, _tx: &mut Tx| s.identification.close_wrong_show(),
    ));
    content = content.child(actions);
    let card = content
        .padding(20.0)
        .radius(16.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(0.0, 8.0, rune::Color::BLACK.alpha(0.4))
        .role("dialog")
        .key("wrong-show-dialog")
        .modal(true, |s: &mut State| s.identification.close_wrong_show());
    dialog_layer("wrong-show-layer", t, card)
}

fn episode_numbers_dialog(s: &State, t: &tok::Theme, dark: bool) -> El {
    let Some(d) = s.identification.episode_numbers.as_ref() else {
        return el().a11y_hidden();
    };
    let mut rows = col().w_full().gap(8.0);
    for (idx, r) in d.rows.iter().enumerate() {
        let n = r.season.map(|n| n.to_string()).unwrap_or_else(|| "null".to_owned());
        let label = format!(
            "{}: the file numbered {} is episode",
            r.title, r.first_file_episode
        );
        rows = rows.child(
            row().w_full().gap(8.0).items_center()
                .child(text(label).key(format!("episode-numbers-label-{n}")).grow(1.0).min_w(0.0).wrap().font(type_::BODY).color(t.text))
                .child(
                    text_input(&r.field, type_::BODY)
                        .key(format!("offset:{n}"))
                        .label("Starting episode".to_owned())
                        .w(72.0)
                        .h(34.0)
                        .py(7.0)
                        .px(8.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .color(t.text)
                        .single_line()
                        .on_edit(move |s: &mut State| {
                            &mut s
                                .identification
                                .episode_numbers
                                .as_mut()
                                .expect("episode numbers dialog")
                                .rows[idx]
                                .field
                        }),
                ),
        );
    }
    let card = col().key("episode-numbers-dialog").w(420.0).gap(10.0).padding(20.0)
        .radius(16.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(0.0, 8.0, rune::Color::BLACK.alpha(0.4))
        .role("dialog")
        .modal(true, |s: &mut State| s.identification.close_episode_numbers())
        .child(text("Episode numbers").key("episode-numbers-title").font(type_::TITLE).color(t.text))
        .child(
            text("When the files count differently from AniList, say which episode the first file is; the others follow.")
                .w_full()
                .wrap()
                .font(type_::BODY)
                .color(t.text_secondary),
        )
        .child(rows)
        .child(
            row().w_full().justify_end().gap(6.0)
                .child(action_button(
                    "episode-numbers-cancel",
                    "Cancel",
                    false,
                    t,
                    dark,
                    |s: &mut State, _tx: &mut Tx| s.identification.close_episode_numbers(),
                ))
                .child(action_button(
                    "episode-numbers-save",
                    "Save",
                    true,
                    t,
                    dark,
                    |s: &mut State, _tx: &mut Tx| s.identification.save_episode_numbers(),
                )),
        );
    dialog_layer("episode-numbers-layer", t, card)
}
