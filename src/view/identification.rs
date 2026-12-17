use crate::{
    files::anilist::{Match, Target},
    state::State,
    view::settings::action_button,
};
use rune::{
    El, Tx, col, row, text, text_input,
    tok::{self, type_},
};
use starsync_core::library::LocalEpisode;

pub fn matched<'a>(s: &'a State, e: &LocalEpisode) -> Option<&'a Match> {
    s.identification.matches.get(&Target::for_file(e)?.key)
}
pub fn image<'a>(s: &'a State, e: &LocalEpisode, banner: bool) -> Option<&'a rune::Image> {
    let entry = &matched(s, e)?.entry;
    if banner {
        if let Some(pic) = entry.banner.as_deref().and_then(|url| s.poster(url)) {
            return Some(pic);
        }
    }
    entry.cover.as_deref().and_then(|url| s.poster(url))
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
    let selected = i.matches.get(&key);
    if let Some(m) = selected {
        out = out.child(note(format!("AniList · {}", m.entry.label())));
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
                let key = key.clone();
                controls = controls.child(action_button(
                    &format!("offset-{step}"),
                    label,
                    false,
                    t,
                    dark,
                    move |s, _| {
                        let i = &mut s.identification;
                        if let Some(mut m) = i.matches.get(&key).cloned() {
                            m.offset = m.offset.saturating_add(step).clamp(-10000, 10000);
                            i.change(&key, Some(m));
                        }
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
    if selected.is_some() {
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
