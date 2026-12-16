//! The session screen: party strip (+ person panel), the video, the
//! standard transport row (seek bar with played/buffered extents,
//! play/pause group intent, volume slider + mute, chat toggle with
//! unread, change-video, fullscreen), the extended status line and
//! the toggleable chat panel.
//!
//! Transport auto-hide is the simple version: the row hides after
//! 3 s without a pointer move while playing (`poll` stamps it),
//! shows on any move, and never hides while paused or scrubbing.

use rune::tok::{self, type_};
use rune::{Cx, Drag, El, Key, KeyEvent, Phase, SurfaceFit, Tx, col, el, row, text};

use crate::state::{State, toggle_mute};
use crate::view::primary;

fn fmt_time(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0:00".to_owned();
    }
    let total = secs.round() as i64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Tab toggles chat anywhere in a server (GUIDE). Claimed in
/// preview, before Rune's focus navigation can cycle behind it
/// (runebooru `detail/input.rs` pattern); a focused text field keeps
/// Tab native, and the nothing-focused case falls to `AppSpec::on_key`
/// (same decision, no double fire: a claimed preview never reaches it).
pub(crate) fn chat_tab_preview(s: &mut State, key: &KeyEvent, tx: &mut Tx) -> bool {
    if matches!(key.key, Key::Tab) && !tx.text_focused() && s.in_session() {
        s.toggle_chat();
        return true;
    }
    false
}

/// `Space` key-up reaches the root handler (AppSpec has no key-up
/// hook): a tap lands here, holds already fired from `poll`.
pub(crate) fn space_key_up(s: &mut State, key: &KeyEvent, tx: &mut Tx) -> bool {
    if matches!(&key.key, Key::Text(text) if text == " ") && s.space.down() {
        s.space_up(tx.clock());
        return true;
    }
    false
}

fn seek_extents(position: f64, buffered: f64, duration: f64) -> (f32, f32, f32) {
    if duration <= 0.0 {
        return (0.0, 0.0, 1.0);
    }
    let played = (position / duration).clamp(0.0, 1.0) as f32;
    let buffered_end = ((position + buffered.max(0.0)) / duration).clamp(0.0, 1.0) as f32;
    let cached = (buffered_end - played).max(0.0);
    (played, cached, (1.0 - played - cached).max(0.0))
}

fn seek_bar(s: &State, t: &tok::Theme, dark: bool) -> El {
    let duration = s.effective_duration();
    let position = s.display_position();
    let (played, cached, rest) = seek_extents(position, s.buffered, duration);
    let width = s.seek_width.max(1.0);
    let track = row()
        .w_full()
        .h(5.0)
        .radius(3.0)
        .clip_rounded(3.0)
        .fill(t.control_track)
        .a11y_hidden()
        .child(
            el().grow(played.max(0.0001))
                .h_full()
                .fill(primary(dark)),
        )
        .child(
            el().grow(cached.max(0.0001))
                .h_full()
                .fill(t.text_secondary.alpha(0.35)),
        )
        .child(el().grow(rest.max(0.0001)).h_full());
    el().key("seek-bar")
        .role("slider")
        .label("Seek")
        .range_value(position, 0.0, duration.max(1e-6))
        .range_step(5.0)
        .a11y_value(format!(
            "{} of {}",
            fmt_time(position),
            fmt_time(duration)
        ))
        .focusable(true)
        .keyboard_focus_only()
        .w_full()
        .h(16.0)
        .items_center()
        .on_layout(|s: &mut State, r: [f32; 4]| {
            s.seek_width = r[2];
        })
        .on_step(|s: &mut State, steps: i32, tx: &mut Tx| {
            s.keyboard_seek(f64::from(steps) * 5.0, tx.scale());
        })
        .on_set_value(|s: &mut State, value: f64, tx: &mut Tx| {
            s.user_seek_to(value, tx.scale());
        })
        .on_drag(|s: &mut State, drag: &mut Drag, tx: &mut Tx| {
            let w = drag.w;
            if w <= 0.0 {
                return;
            }
            let duration = s.effective_duration().max(0.0);
            let to_time = |x: f32| f64::from((x / w).clamp(0.0, 1.0)) * duration;
            match drag.phase {
                Phase::Down | Phase::Move => {
                    // Local preview only; the group seek commits on release.
                    s.scrub_pos = Some(to_time(drag.x));
                    if matches!(drag.phase, Phase::Move) {
                        tx.instant();
                    }
                }
                Phase::Up => {
                    let target = if drag.cancelled() {
                        None
                    } else {
                        Some(to_time(drag.x))
                    };
                    s.scrub_pos = None;
                    if let Some(target) = target {
                        s.user_seek_to(target, tx.scale());
                    }
                }
            }
        })
        // No chapter markers: mpv-session exposes no chapter list.
        .child(track)
        .child(
            el().absolute((played * width - 6.0).clamp(0.0, (width - 12.0).max(0.0)), 2.0)
                .size(12.0, 12.0)
                .radius(6.0)
                .fill(primary(dark))
                .a11y_hidden(),
        )
}

fn volume_bar(s: &State, t: &tok::Theme, dark: bool) -> El {
    let fraction = ((s.volume / 150.0) as f32).clamp(0.0, 1.0);
    let track = row()
        .w_full()
        .h(5.0)
        .radius(3.0)
        .clip_rounded(3.0)
        .fill(t.control_track)
        .a11y_hidden()
        .child(
            el().grow(fraction.max(0.0001))
                .h_full()
                .fill(primary(dark)),
        )
        .child(el().grow((1.0 - fraction).max(0.0001)).h_full());
    el().key("volume-bar")
        .role("slider")
        .label("Volume")
        .range_value(s.volume, 0.0, 150.0)
        .range_step(5.0)
        .a11y_value(format!("{:.0}%", s.volume))
        .focusable(true)
        .keyboard_focus_only()
        .cursor(rune::Cursor::Pointer)
        .w(110.0)
        .h(16.0)
        .items_center()
        .on_step(|s: &mut State, steps: i32, _tx: &mut Tx| {
            let next = (s.volume + f64::from(steps) * 5.0).clamp(0.0, 150.0);
            s.set_volume_to(next);
        })
        .on_set_value(|s: &mut State, value: f64, _tx: &mut Tx| {
            s.set_volume_to(value.clamp(0.0, 150.0));
        })
        .on_drag(|s: &mut State, drag: &mut Drag, _tx: &mut Tx| {
            if drag.w <= 0.0 {
                return;
            }
            let value = f64::from((drag.x / drag.w).clamp(0.0, 1.0)) * 150.0;
            s.set_volume_to(value);
        })
        .child(track)
}

fn small_button(key: &'static str, label: String, t: &tok::Theme, press: fn(&mut State)) -> El {
    el().key(key)
        .role("button")
        .label(label.clone())
        .focusable(true)
        .px(12.0)
        .py(6.0)
        .radius(8.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .on_press(press)
        .child(text(label).font(type_::LABEL).color(t.text))
}

pub(crate) fn session_view(s: &State, _: &mut Cx<State>, dark: bool) -> El {
    let t = crate::view::theme(dark);
    let media: El = match &s.session {
        Some(session) if session.has_frame() => {
            if let Some(surface) = session.surface() {
                el()
                    .key("video")
                    .w_full()
                    .h_full()
                    .native_surface(surface, SurfaceFit::Fit)
            } else if let Some(pixels) = session.pixels() {
                el()
                    .key("video")
                    .w_full()
                    .h_full()
                    .pixels_fit(pixels, SurfaceFit::Fit)
            } else {
                text("loading…")
                    .font(type_::BODY)
                    .color(t.text_secondary)
            }
        }
        Some(_) => text("loading…")
            .font(type_::BODY)
            .color(t.text_secondary),
        None => text(if s.local_play.is_some() {
            "loading…"
        } else {
            "nothing is playing yet — open a video from the room"
        })
        .font(type_::BODY)
        .color(t.text_secondary),
    };
    let video_area = col()
        .key("video-area")
        .w_full()
        .grow(1.0)
        .center()
        .radius(10.0)
        .fill(t.card)
        .on_layout(|s: &mut State, r: [f32; 4]| {
            s.video_size = (r[2], r[3]);
        })
        .child(media);

    let wants_play = s
        .sync
        .as_ref()
        .and_then(|side| side.coord.last_state())
        .is_some_and(|state| state.wants_play());
    let play_label = if s.sync.is_some() {
        if wants_play { "Pause" } else { "Play" }
    } else if s.paused {
        "Play"
    } else {
        "Pause"
    };

    let mut transport = col().key("transport").w_full().gap(4.0);
    if s.transport_visible {
        let unread = s.unread_chat();
        let chat_label = if unread > 0 {
            format!("Chat ({unread})")
        } else {
            "Chat".to_owned()
        };
        transport = transport
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .child(seek_bar(s, &t, dark))
                    .child(
                        text(format!(
                            "{} / {}",
                            fmt_time(s.display_position()),
                            fmt_time(s.effective_duration())
                        ))
                        .key("time-label")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                    ),
            )
            .child({
                let mut buttons = row()
                    .key("transport-row")
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .child(small_button(
                        "play-toggle",
                        play_label.to_owned(),
                        &t,
                        State::toggle_play_group,
                    ))
                    .child(
                        text(format!("vol {:.0}", s.volume))
                            .key("volume-label")
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    )
                    .child(volume_bar(s, &t, dark))
                    .child(small_button(
                        "mute-toggle",
                        if s.muted { "Unmute".to_owned() } else { "Mute".to_owned() },
                        &t,
                        toggle_mute,
                    ));
                if let Some(local) = &s.local_play {
                    // Local-only: no room, no chat, no change-video —
                    // back to the library, and the next episode.
                    let has_next = s.resolve_next_path_cached(&local.path).is_some();
                    buttons = buttons.child(small_button(
                        "local-leave",
                        "Back to library".to_owned(),
                        &t,
                        State::leave_local_playback,
                    ));
                    if has_next {
                        buttons = buttons.child(small_button(
                            "local-next",
                            "Next episode".to_owned(),
                            &t,
                            State::play_next_episode,
                        ));
                    }
                } else {
                    buttons = buttons
                        .child(small_button(
                            "chat-toggle",
                            chat_label,
                            &t,
                            State::toggle_chat,
                        ))
                        .child(small_button(
                            "change-video",
                            "Change video".to_owned(),
                            &t,
                            State::toggle_swap,
                        ));
                }
                buttons.child(
                    el().key("fullscreen-toggle")
                        .role("button")
                        .label("Toggle fullscreen")
                        .focusable(true)
                        .px(12.0)
                        .py(6.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .cursor(rune::Cursor::Pointer)
                        .on_press(|s: &mut State| {
                            s.toggle_fullscreen();
                        })
                        .child(
                            text("Fullscreen")
                                .font(type_::LABEL)
                                .color(t.text),
                        ),
                )
            });
        if s.swap_open {
            transport = transport.child(
                row()
                    .key("swap-row")
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .child(
                        rune::text_input(&s.swap_url_text, type_::BODY)
                            .key("swap-url")
                            .label("Video URL")
                            .placeholder("https://… video link", t.text_secondary)
                            .color(t.text)
                            .h(34.0)
                            .px(10.0)
                            .grow(1.0)
                            .min_w(0.0)
                            .radius(7.0)
                            .fill(t.control_track)
                            .single_line()
                            .on_edit(|s: &mut State| &mut s.swap_url_text)
                            .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_swap()),
                    )
                    .child(small_button(
                        "swap-open",
                        "Open".to_owned(),
                        &t,
                        State::submit_swap,
                    ))
                    // Sanctioned addition (relay-source slice): put a
                    // local file up through the relay, inside the
                    // existing change-video row.
                    .child(
                        el().key("open-file")
                            .role("button")
                            .label("Open file…")
                            .focusable(true)
                            .px(12.0)
                            .py(6.0)
                            .radius(8.0)
                            .fill(t.control_track)
                            .cursor(rune::Cursor::Pointer)
                            .on_press(|_s: &mut State, tx: &mut Tx| {
                                let options = rune::FileDialogOptions {
                                    title: "Open file".to_owned(),
                                    ..Default::default()
                                };
                                tx.open_file(options, |s: &mut State, result, _tx| {
                                    if let Ok(Some(path)) = result {
                                        s.swap_file_path(&path);
                                    }
                                });
                            })
                            .child(
                                text("Open file…")
                                    .font(type_::LABEL)
                                    .color(t.text),
                            ),
                    ),
            );
        }
    }

    let status = text(s.status.clone())
        .key("player-status")
        .font(type_::LABEL)
        .color(t.text_secondary);

    // The player body only: the strip, person panel and chat panel
    // are shell-level now (view/mod.rs). Transport stays below the
    // video until the Minimal-player slice (q6).
    col()
        .key("session-screen")
        .w_full()
        .h_full()
        .fill(t.bg)
        .padding(12.0)
        .gap(8.0)
        .child(video_area)
        .child(transport)
        .child(status)
}
