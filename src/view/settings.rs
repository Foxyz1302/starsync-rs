//! The Settings tab: six pages under a left rail (Dart
//! `shell/settings_tab.dart` + `screens/home/settings_page.dart`
//! + `widgets/setting_rows.dart`). Layout mirrors Dart: a titled
//! rounded panel per section, rows of label+help with the control
//! at the right, common rows first and the rest folded under
//! "More", page content capped at 760 px. Below 760 px the rail
//! becomes top chips, as in Dart.
//!
//! Rune has no dropdown menu on Linux at this pin (`Tx::popup_menu`
//! is a no-op there), so Dart's `AppSelect` dropdowns are buttons
//! showing the current choice that cycle to the next on press —
//! same rows, same labels, flagged in the slice report.

use rune::tok::{self, type_};
use rune::{Color, Drag, El, ScrollSpec, TextStyle, Tx, col, el, row, text, text_input};
use starsync_core::settings_schema::{
    ControlsSize, HwdecMode, OptionalControl, ShaderPreset, ShaderQuality, WaitDisplay,
};

use crate::state::{SettingsSection, State, file_name_of};
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::{primary, theme};

const BOOST_COLOR: u32 = 0xFFB74DFF; // Dart vol.boostColor 0xFFFFB74D

pub(crate) fn panel(key: &str, title: &str, t: &tok::Theme, child: El) -> El {
    col()
        .key(key.to_owned())
        .w_full()
        .px(18.0)
        .pt(14.0)
        .pb(12.0)
        .gap(6.0)
        .radius(16.0)
        // Clip to the card: an expanding fold's rows must never
        // spill past the rounded bounds (owner screenshot).
        .clip_rounded(16.0)
        .fill(t.card)
        .child(text(title.to_owned()).font(TextStyle::new(15.0, 700.0)).color(t.text))
        .child(child)
}

/// A setting row: label + help at the left, control at the right,
/// optional [below] line under the row (setting_rows.dart).
pub(crate) fn setting_row(label: &str, help: Option<&str>, control: El, below: Option<El>, t: &tok::Theme) -> El {
    let mut left = col().grow(1.0).gap(1.0)
        .child(text(label.to_owned()).font(type_::BODY).color(t.text));
    if let Some(help) = help {
        left = left.child(
            text(help.to_owned()).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary).wrap(),
        );
    }
    let mut outer = col().w_full().py(6.0)
        .child(row().w_full().items_center().child(left).child(el().w(12.0).h_full().a11y_hidden()).child(control));
    if let Some(below) = below {
        outer = outer.child(below);
    }
    outer
}

pub(crate) fn switch_control(
    key: &str,
    on: bool,
    label: &str,
    t: &tok::Theme,
    dark: bool,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    el().key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .a11y_selected(on)
        .focusable(true)
        .w(44.0)
        .h(24.0)
        .radius(12.0)
        .fill(if on { primary(dark) } else { t.control_track })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(press)
        .child(
            el().absolute(if on { 23.0 } else { 3.0 }, 3.0)
                .size(18.0, 18.0)
                .radius(9.0)
                .fill(Color::WHITE)
                .a11y_hidden(),
        )
}

pub(crate) fn switch_row(
    key: &str,
    label: &str,
    help: &str,
    on: bool,
    t: &tok::Theme,
    dark: bool,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let control = switch_control(key, on, label, t, dark, press);
    setting_row(label, Some(help), control, None, t)
}

/// Dart's AppSelect as a cycling button (see module docs).
pub(crate) fn select_control(key: &str, current: &str, t: &tok::Theme, press: impl Fn(&mut State, &mut Tx) + 'static) -> El {
    el().key(key.to_owned())
        .role("button")
        .label(current.to_owned())
        .focusable(true)
        .px(10.0)
        .py(7.0)
        .radius(8.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(press)
        .child(
            row().gap(4.0).items_center()
                .child(text(current.to_owned()).font(type_::LABEL).color(t.text))
                .child(icon_text(glyphs::CHEVRON_DOWN, 14.0, t.text_secondary)),
        )
}

type IndexSetter = fn(&mut State, usize, &mut Tx);

pub(crate) fn cycle_select(
    key: &str,
    label: &str,
    help: &str,
    labels: &'static [&'static str],
    current: usize,
    t: &tok::Theme,
    set: IndexSetter,
) -> El {
    let current_label = labels[current.min(labels.len() - 1)].to_owned();
    let count = labels.len();
    let at = current.min(count - 1);
    let control = select_control(key, &current_label, t, move |s: &mut State, tx: &mut Tx| {
        set(s, (at + 1) % count, tx);
    });
    setting_row(label, Some(help), control, None, t)
}

type ValueSetter = fn(&mut State, f64, &mut Tx);

fn snap_value(value: f64, min: f64, max: f64, step: f64) -> f64 {
    if step > 0.0 {
        (value / step).round() * step
    } else {
        value
    }
    .clamp(min, max)
}

/// A slider row (SettingTrack): label+help left, a 260 px track with
/// the readout at its right. Drag sets the value (snapped), arrow
/// keys step it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn slider_row(
    key: &'static str,
    label: &str,
    help: &str,
    readout: String,
    readout_color: Option<Color>,
    value: f64,
    min: f64,
    max: f64,
    step: f64,
    t: &tok::Theme,
    dark: bool,
    setter: ValueSetter,
) -> El {
    let fraction = ((value - min) / (max - min)).clamp(0.0, 1.0) as f32;
    let track = row()
        .w_full()
        .h(5.0)
        .radius(3.0)
        .clip_rounded(3.0)
        .fill(t.control_track)
        .a11y_hidden()
        .child(el().grow(fraction.max(0.0001)).h_full().fill(primary(dark)))
        .child(el().grow((1.0 - fraction).max(0.0001)).h_full());
    let slider = el().key(key)
        .role("slider")
        .label(label.to_owned())
        .range_value(value, min, max)
        .range_step(step)
        .a11y_value(readout.clone())
        .focusable(true)
        .keyboard_focus_only()
        .cursor(rune::Cursor::Pointer)
        .w(208.0)
        .h(16.0)
        .items_center()
        .on_step(move |s: &mut State, steps: i32, tx: &mut Tx| {
            let now = snap_value(value, min, max, step);
            setter(s, snap_value(now + f64::from(steps) * step, min, max, step), tx);
        })
        .on_set_value(move |s: &mut State, v: f64, tx: &mut Tx| {
            setter(s, snap_value(v, min, max, step), tx);
        })
        .on_drag(move |s: &mut State, drag: &mut Drag, tx: &mut Tx| {
            if drag.w <= 0.0 {
                return;
            }
            let frac = f64::from((drag.x / drag.w).clamp(0.0, 1.0));
            setter(s, snap_value(min + frac * (max - min), min, max, step), tx);
        })
        .child(track);
    let control = row().w(260.0).items_center().gap(8.0)
        .child(slider)
        .child(
            text(readout)
                .font(TextStyle::new(13.0, 400.0))
                .color(readout_color.unwrap_or(t.text))
                .w(52.0),
        );
    setting_row(label, Some(help), control, None, t)
}

pub(crate) fn fold(s: &State, id: &'static str, title: &str, t: &tok::Theme, content: El) -> El {
    let open = s.settings_fold_open(id);
    let mut out = col().w_full();
    out = out.child(
        row().key(format!("settings-fold-{id}"))
            .role("button")
            .label(title.to_owned())
            .focusable(true)
            .w_full()
            .py(8.0)
            .gap(6.0)
            .items_center()
            .radius(8.0)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(move |s: &mut State, tx: &mut Tx| s.toggle_settings_fold(id, tx.clock()))
            .child(icon_text(
                if open { glyphs::CHEVRON_DOWN } else { glyphs::CHEVRON_RIGHT },
                18.0,
                t.text_secondary,
            ))
            .child(text(title.to_owned()).font(TextStyle::new(13.0, 400.0)).color(t.text_secondary)),
    );
    // Dart `AnimatedSize` (320 ms, easeTime/ease, top-aligned):
    // the body mounts while opening/closing and its wrapper clips
    // to the eased fraction of the measured height; settled-open
    // is natural height, settled-closed unmounts (as Dart does).
    let progress = s.fold_progress(id, open);
    if open || progress > 0.001 {
        let measured = s.fold_measured_h(id);
        let inner = content.on_layout(move |s: &mut State, r: [f32; 4]| {
            s.set_fold_measured(id, r[3]);
        });
        let mut wrap = el().key(format!("settings-fold-body-{id}")).w_full().clip_rounded(0.0);
        if progress < 0.999 {
            // Mid-glide: explicit clipped height; the body sits
            // absolute so its layout height stays natural and
            // `on_layout` above learns it even while clipped.
            wrap = wrap.h(measured * progress).child(inner.absolute(0.0, 0.0));
        } else {
            wrap = wrap.child(inner);
        }
        out = out.child(wrap);
    }
    out
}

pub(crate) fn action_button(
    key: &str,
    label: &str,
    filled: bool,
    t: &tok::Theme,
    dark: bool,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let (fill, fg) = if filled { (primary(dark), Color::WHITE) } else { (t.control_track, t.text) };
    leaf_ui::text_button(
        key,
        label,
        text(label.to_owned()).font(type_::LABEL).color(fg),
        14.0,
        7.0,
        leaf_ui::ButtonStyle::new(8.0).fill(fill),
        press,
    )
}

pub(crate) fn text_field(
    key: &'static str,
    placeholder: &str,
    edit: &rune::TextEdit,
    secure: bool,
    t: &tok::Theme,
    edit_lens: fn(&mut State) -> &mut rune::TextEdit,
    on_submit: fn(&mut State, &mut Tx),
) -> El {
    text_field_opt(key, placeholder, edit, secure, t, move |s| Some(edit_lens(s)), on_submit)
}

pub(crate) fn text_field_opt(
    key: &'static str,
    placeholder: &str,
    edit: &rune::TextEdit,
    secure: bool,
    t: &tok::Theme,
    edit_lens: impl Fn(&mut State) -> Option<&mut rune::TextEdit> + 'static,
    on_submit: fn(&mut State, &mut Tx),
) -> El {
    let mut input = text_input(edit, type_::BODY)
        .key(key)
        .w_full()
        .label(placeholder.to_owned())
        .placeholder(placeholder.to_owned(), t.text_secondary)
        .color(t.text)
        .h(36.0)
        .py(9.0)
        .px(12.0)
        .radius(12.0)
        .fill(t.control_track)
        .single_line()
        .on_edit_opt(edit_lens)
        .on_submit(on_submit);
    if secure {
        input = input.secure();
    }
    input
}

pub(crate) fn muted_text(body: &str, t: &tok::Theme) -> El {
    text(body.to_owned()).font(TextStyle::new(12.0, 400.0)).color(t.text_secondary).wrap()
}

// -- Player page -------------------------------------------------------

fn set_volume_value(s: &mut State, value: f64, _tx: &mut Tx) {
    s.set_volume_to(value);
}

fn set_sub_scale_value(s: &mut State, value: f64, _tx: &mut Tx) {
    s.set_sub_scale_live(value);
}

fn set_brb_hold_value(s: &mut State, value: f64, _tx: &mut Tx) {
    s.set_brb_hold_live(value.round() as i64);
}

fn set_continue_hold_value(s: &mut State, value: f64, _tx: &mut Tx) {
    s.set_continue_hold_live(value.round() as i64);
}

fn seconds_text(ms: i64) -> String {
    format!("{:.1} s", ms as f64 / 1000.0)
}

fn theme_row(s: &State, t: &tok::Theme) -> El {
    let current = s.settings.theme_mode.label();
    let control = el().key("theme-select")
        .role("button")
        .label(current.to_owned())
        .focusable(true)
        .px(10.0)
        .py(7.0)
        .radius(8.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_any_press(|s: &mut State, b, p, _tx: &mut Tx| crate::view::menu::note_anchor(s, b, p))
        .pressable()
        .on_press(|s: &mut State, tx: &mut Tx| {
            crate::view::menu::open_at_press(s, tx, crate::state::menu::MenuKind::Theme);
        })
        .child(
            row().gap(4.0).items_center()
                .child(text(current.to_owned()).font(type_::LABEL).color(t.text))
                .child(icon_text(glyphs::CHEVRON_DOWN, 14.0, t.text_secondary)),
        );
    setting_row(
        "Theme",
        Some("Follow your system's light or dark look, or keep one always"),
        control,
        None,
        t,
    )
}

pub(crate) fn player_design(s: &State, t: &tok::Theme) -> El {
    use starsync_core::settings_schema::ControlsSkin;
    cycle_select(
        "player-design", "Player design",
        "Standard puts the seek bar above the buttons. Minimal shows time and chapters on a wider timeline.",
        &["Minimal", "Standard"], usize::from(s.standard_controls()), t,
        |s, index, _| {
            s.settings.set_controls_skin(if index == 0 { ControlsSkin::Minimal } else { ControlsSkin::Standard });
            s.timeline_hover = None;
        },
    )
}

fn player_page(s: &State, t: &tok::Theme, dark: bool) -> El {
    let mut page = col().w_full().gap(16.0);
    page = page.child(
        text("Also in the player: ⚙ in the control bar opens these while you watch.")
            .font(TextStyle::new(12.0, 400.0))
            .color(t.text_secondary)
            .wrap(),
    );

    page = page.child(panel("player-look", "Look & Feel", t, theme_row(s, t)));

    // Sound (VideoVolumeSetting: the video's own volume, kept for
    // every start; amber above 100 %).
    let boost = s.volume > 100.0;
    page = page.child(panel(
        "player-sound",
        "Sound",
        t,
        slider_row(
            "video-volume",
            "Volume",
            "The video's, yours only; each start begins here. In the player M mutes, the wheel or ↑ / ↓ steps it",
            format!("{:.0} %", s.volume),
            boost.then(|| Color::srgba(BOOST_COLOR)),
            s.volume,
            0.0,
            150.0,
            1.0,
            t,
            dark,
            set_volume_value,
        ),
    ));

    // Subtitles.
    let subtitles = col().w_full()
        .child(slider_row(
            "sub-scale",
            "Subtitle size",
            "Of what the file sets",
            format!("{:.0} %", (s.settings.sub_scale * 100.0).round()),
            None,
            s.settings.sub_scale,
            0.5,
            2.0,
            0.05,
            t,
            dark,
            set_sub_scale_value,
        ))
        .child(switch_row(
            "lift-subtitles",
            "Subtitles above the controls",
            "Bottom lines move up while the control bar shows; signs at the top stay. The chat box always moves them",
            s.settings.lift_subtitles,
            t,
            dark,
            |s: &mut State, _tx: &mut Tx| {
                let on = !s.settings.lift_subtitles;
                s.set_lift_subtitles_live(on);
            },
        ));
    page = page.child(panel("player-subtitles", "Subtitles", t, subtitles));

    // Picture: shader preset (+ quality under it), then More:
    // custom files, sharp video, hardware decoding.
    let mut picture = col().w_full();
    picture = picture.child(shader_preset_row(s, t, dark));
    let mut more = col().w_full();
    more = more.child(custom_shader_files(s, t, dark));
    more = more.child(switch_row(
        "screen-res-video",
        "Sharp video and subtitles",
        "Scale the picture and draw subtitles at your screen's resolution, not the video's. Off: lighter on a weak GPU",
        s.settings.screen_res_video,
        t,
        dark,
        |s: &mut State, _tx: &mut Tx| {
            let on = !s.settings.screen_res_video;
            s.set_screen_res_video_live(on);
        },
    ));
    more = more.child(hwdec_row(s, t, dark));
    picture = picture.child(fold(s, "picture-more", "More", t, more));
    page = page.child(panel("player-picture", "Picture", t, picture));

    // Controls: design, waiting display, size, progress line; More:
    // which bar buttons show.
    let mut controls = col().w_full();
    controls = controls.child(player_design(s, t));
    controls = controls.child(cycle_select(
        "wait-display",
        "Waiting display",
        "How waiting for someone who is BRB shows over the paused video",
        &["Pill", "Centre card", "Card that fades with the controls"],
        WaitDisplay::ALL.iter().position(|d| *d == s.settings.wait_display).unwrap_or(0),
        t,
        |s: &mut State, i: usize, _tx: &mut Tx| s.settings.set_wait_display(WaitDisplay::ALL[i]),
    ));
    controls = controls.child(cycle_select(
        "controls-size",
        "Controls size",
        "Large makes the bar and its buttons a quarter bigger",
        &["Normal", "Large"],
        ControlsSize::ALL.iter().position(|c| *c == s.settings.controls_size).unwrap_or(0),
        t,
        |s: &mut State, i: usize, _tx: &mut Tx| s.settings.set_controls_size(ControlsSize::ALL[i]),
    ));
    controls = controls.child(switch_row(
        "progress-line",
        "Progress line when hidden",
        "A thin bar at the bottom of the video while the controls are hidden",
        s.settings.progress_line,
        t,
        dark,
        |s: &mut State, _tx: &mut Tx| {
            let on = !s.settings.progress_line;
            s.settings.set_progress_line(on);
        },
    ));
    controls = controls.child(switch_row(
        "drag-video-window",
        "Drag picture to move window",
        "Drag the video itself to move the window (windowed player only)",
        s.settings.drag_video_moves_window,
        t,
        dark,
        |s: &mut State, _tx: &mut Tx| {
            let on = !s.settings.drag_video_moves_window;
            s.settings.set_drag_video_moves_window(on);
        },
    ));
    let mut buttons = col().w_full().gap(2.0)
        .child(muted_text("Buttons in the bar (hidden ones are in the top bar's ⋯)", t));
    for control in OptionalControl::ALL {
        let shown = !s.settings.hidden_controls.contains(&control);
        let name = control.wire();
        buttons = buttons.child(switch_row(
            &format!("bar-{name}"),
            control.label(),
            control.help(),
            shown,
            t,
            dark,
            move |s: &mut State, _tx: &mut Tx| {
                let shown = !s.settings.hidden_controls.contains(&control);
                s.settings.set_control_shown(control, !shown);
            },
        ));
    }
    controls = controls.child(fold(s, "controls-more", "More", t, buttons));
    page = page.child(panel("player-controls", "Controls", t, controls));

    // Playback: auto-next, then More: the Space holds.
    let mut playback = col().w_full();
    playback = playback.child(switch_row(
        "auto-advance",
        "Play the next episode automatically",
        "When you put up an episode (Jellyfin, or a file of a show in Files), the next one continues it after a 10 s countdown everyone sees; anyone can cancel it",
        s.settings.auto_advance,
        t,
        dark,
        |s: &mut State, _tx: &mut Tx| {
            let on = !s.settings.auto_advance;
            s.settings.set_auto_advance(on);
        },
    ));
    playback = playback.child(switch_row(
        "queue-simultaneous",
        "Queue simultaneous picks",
        "On your server, when two people press Play within 3 seconds, the first video plays and the second goes to Up next.",
        s.settings.queue_simultaneous,
        t,
        dark,
        |s: &mut State, _tx: &mut Tx| s.set_queue_simultaneous(!s.settings.queue_simultaneous),
    ));
    let holds = col().w_full()
        .child(slider_row(
            "brb-hold",
            "BRB hold",
            "How long to hold Space to go BRB; a shorter press plays or pauses",
            seconds_text(s.settings.brb_hold_ms),
            None,
            s.settings.brb_hold_ms as f64,
            400.0,
            800.0,
            100.0,
            t,
            dark,
            set_brb_hold_value,
        ))
        .child(slider_row(
            "continue-hold",
            "Continue-without hold",
            "While someone is BRB: how long to hold Space to go on without them; a tap makes you BRB too",
            seconds_text(s.settings.continue_hold_ms),
            None,
            s.settings.continue_hold_ms as f64,
            1500.0,
            3000.0,
            500.0,
            t,
            dark,
            set_continue_hold_value,
        ));
    playback = playback.child(fold(s, "playback-more", "More", t, holds));
    page = page.child(panel("player-playback", "Playback", t, playback));
    page
}

fn shader_preset_row(s: &State, t: &tok::Theme, dark: bool) -> El {
    let preset = s.settings.shader_preset;
    let has_custom = !s.settings.custom_shaders.is_empty();
    // Dart hides "Custom shaders" until files are picked (or it is
    // the current choice).
    let options: Vec<ShaderPreset> = ShaderPreset::ALL
        .iter()
        .copied()
        .filter(|p| *p != ShaderPreset::Custom || has_custom || preset == ShaderPreset::Custom)
        .collect();
    let labels: Vec<String> = options.iter().map(|p| p.label().to_owned()).collect();
    let current = options.iter().position(|p| *p == preset).unwrap_or(0);
    let current_label = labels[current].clone();
    let mut below: Option<El> = None;
    if preset.is_anime4k() {
        let quality = s.settings.shader_quality;
        let seg = |key: &str, label: &str, q: ShaderQuality| {
            let selected = q == quality;
            el().key(key.to_owned())
                .role("button")
                .label(label.to_owned())
                .a11y_selected(selected)
                .focusable(true)
                .px(12.0)
                .py(5.0)
                .radius(8.0)
                .fill(if selected { primary(dark) } else { t.control_track })
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(move |s: &mut State, tx: &mut Tx| s.set_shader_quality_live(q, tx.clock()))
                .child(text(label.to_owned()).font(type_::LABEL).color(if selected { Color::WHITE } else { t.text }))
        };
        below = Some(
            row().key("shader-quality").w_full().pt(6.0).justify_end().gap(6.0)
                .child(seg("shader-quality-hq", "HQ", ShaderQuality::Hq))
                .child(seg("shader-quality-fast", "Fast", ShaderQuality::Fast)),
        );
    }
    let control = select_control("shader-preset", &current_label, t, move |s: &mut State, tx: &mut Tx| {
        let cur = options.iter().position(|p| *p == s.settings.shader_preset).unwrap_or(0);
        let next = options[(cur + 1) % options.len()];
        s.set_shader_preset_live(next, tx.clock());
    });
    setting_row(
        "Upscaling shader",
        Some("Anime4K sharpens anime on your GPU, only you see it. A for 1080p, B for 720p, C for 480p; HQ for strong GPUs · Ctrl+1…6, Ctrl+0 off"),
        control,
        below,
        t,
    )
}

fn custom_shader_files(s: &State, t: &tok::Theme, _dark: bool) -> El {
    let mut below_col = col().w_full().gap(2.0);
    if s.settings.custom_shaders.is_empty() {
        below_col = below_col.child(muted_text("None picked.", t));
    } else {
        for (i, path) in s.settings.custom_shaders.iter().enumerate() {
            below_col = below_col.child(
                row().key(format!("custom-shader-{i}")).w_full().items_center()
                    .child(text(file_name_of(path)).font(type_::BODY).color(t.text).min_w(0.0))
                    .child(el().grow(1.0).h_full().a11y_hidden())
                    .child(action_button(&format!("custom-shader-remove-{i}"), "Remove", false, t, _dark, move |s: &mut State, tx: &mut Tx| {
                        s.remove_custom_shader_live(i, tx.clock());
                    })),
            );
        }
    }
    let add = el().key("add-shaders")
        .role("button")
        .label("Add .glsl files".to_owned())
        .focusable(true)
        .px(10.0)
        .py(6.0)
        .radius(8.0)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(|s: &mut State, tx: &mut Tx| {
            s.diag("file dialog request: Pick mpv GLSL shaders (files)");
            let options = rune::FileDialogOptions {
                title: "Pick mpv GLSL shaders".to_owned(),
                ..Default::default()
            }
            .filter("GLSL shaders", &["glsl", "hook"]);
            tx.open_files(options, |s: &mut State, result, tx| match result {
                Ok(Some(paths)) => {
                    s.diag("file dialog result: GLSL shaders picked");
                    let picked: Vec<String> =
                        paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                    s.add_custom_shader_files(picked, tx.clock());
                }
                Ok(None) => s.diag("file dialog result: GLSL shaders cancelled"),
                Err(e) => {
                    s.diag(&format!("file dialog result: GLSL shaders error: {e}"));
                    s.show_toast_at(tx.clock(), format!("Couldn't open the file picker: {e}"));
                }
            });
        })
        .child(
            row().gap(4.0).items_center()
                .child(icon_text(glyphs::PLUS, 18.0, primary(_dark)))
                .child(text("Add .glsl files").font(type_::LABEL).color(primary(_dark))),
        );
    setting_row(
        "Custom shader files",
        Some("Your own mpv shaders for the \"Custom shaders\" choice; they run in this order"),
        add,
        Some(below_col),
        t,
    )
}

fn hwdec_row(s: &State, t: &tok::Theme, _dark: bool) -> El {
    let current = HwdecMode::ALL.iter().position(|m| *m == s.settings.hwdec_mode).unwrap_or(0);
    let below = if s.settings.hwdec_mode == HwdecMode::Custom {
        Some(
            col().w_full().pt(8.0).child(text_field(
                "hwdec-custom",
                "e.g. vaapi, nvdec, d3d11va, auto-safe",
                &s.hwdec_custom_text,
                false,
                t,
                |s: &mut State| &mut s.hwdec_custom_text,
                |s: &mut State, _tx: &mut Tx| s.apply_hwdec_custom_live(),
            ).on_input_change(|s: &mut State, _| s.on_hwdec_custom_edited())),
        )
    } else {
        None
    };
    let control = select_control(
        "hwdec",
        HwdecMode::ALL[current].label(),
        t,
        move |s: &mut State, _tx: &mut Tx| {
            let cur = HwdecMode::ALL.iter().position(|m| m == &s.settings.hwdec_mode).unwrap_or(0);
            s.set_hwdec_mode_live(HwdecMode::ALL[(cur + 1) % HwdecMode::ALL.len()]);
        },
    );
    setting_row(
        "Hardware decoding",
        Some("Decodes video on the GPU. Turn it off if the picture glitches or stays black"),
        control,
        below,
        t,
    )
}

// -- Updates page ------------------------------------------------------

fn segment_button(key: &str, label: &str, selected: bool, t: &tok::Theme, dark: bool, press: impl Fn(&mut State, &mut Tx) + 'static) -> El {
    el().key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .a11y_selected(selected)
        .focusable(true)
        .px(12.0)
        .py(6.0)
        .radius(8.0)
        .fill(if selected { primary(dark).alpha(0.28) } else { Color::TRANSPARENT })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(press)
        .child(
            text(label.to_owned())
                .font(type_::LABEL)
                .color(if selected { t.text } else { t.text_secondary }),
        )
}

fn updates_page(s: &State, t: &tok::Theme, dark: bool) -> El {
    let channel = s.settings.update_channel.as_str();
    let channel_label = match channel { "actions" => "GitHub Actions", "dev" => "Dev", _ => "Stable" };
    let channel_help = format!(
        "On {channel_label}, running {}. {}",
        s.updater.current_version(),
        if channel == "actions" {
            "Unsigned builds from main. Sign in with GitHub CLI (gh) to install."
        } else if channel == "dev" {
            "Test builds and releases, whichever is newer; stays on Dev after a release"
        } else {
            "Releases only"
        }
    );
    let segmented = row().key("update-channel").gap(2.0).items_center().px(2.0).py(2.0)
        .radius(10.0).fill(t.control_track)
        .child(segment_button(
            "update-channel-stable",
            "Stable",
            channel == "stable",
            t,
            dark,
            |s: &mut State, _tx: &mut Tx| s.choose_update_channel("stable"),
        ))
        .child(segment_button(
            "update-channel-dev",
            "Dev",
            channel == "dev",
            t,
            dark,
            |s: &mut State, _tx: &mut Tx| s.choose_update_channel("dev"),
        ))
        .child(segment_button(
            "update-channel-actions",
            "Actions",
            channel == "actions",
            t,
            dark,
            |s: &mut State, _tx: &mut Tx| s.choose_update_channel("actions"),
        ));
    let mut more = col().w_full();
    more = more.child(setting_row(
        "Update channel",
        Some(&channel_help),
        segmented,
        None,
        t,
    ).key("updates-channel-row"));
    if channel != "actions" {
        let config_invalid = !crate::state::config_address_valid(&s.config_address_text.text);
        let mut config_col = col().w_full().pt(8.0).gap(4.0).child(text_field(
            "config-address",
            "https://…/starsync-config.json (Enter checks)",
            &s.config_address_text,
            false,
            t,
            |s: &mut State| &mut s.config_address_text,
            |s: &mut State, _tx: &mut Tx| s.check_updates(),
        ).on_input_change(|s: &mut State, _| s.on_config_address_edited()));
        if config_invalid {
            config_col = config_col.child(
                text("Use HTTPS without credentials, query or fragment").font(TextStyle::new(12.0, 400.0)).color(Color { r: 0.9, g: 0.45, b: 0.4, a: 1.0 }),
            );
        }
        more = more.child(setting_row(
            "Config address",
            Some("A mirror of where Starsync finds its updates, tried first. What it serves must still be signed by Starsync's developer. Leave empty if unsure"),
            el().a11y_hidden(),
            Some(config_col),
            t,
        ).key("updates-mirror-row"));
    }

    let updater = &s.updater;
    let checking = updater.checking();
    let status = updater.status_line();
    let mut actions = row().w_full().gap(8.0).items_center();
    actions = actions.child(
        text(status)
            .key("update-status")
            .font(type_::BODY)
            .color(t.text_secondary)
            .grow(1.0)
            .min_w(0.0)
            .wrap(),
    );
    if updater.status.phase != crate::update::UpdatePhase::Idle
        && updater.status.manifest.is_some()
    {
        actions = actions.child(
            el().key("updates-show")
                .role("button")
                .label("Show update".to_owned())
                .focusable(true)
                .px(12.0)
                .py(7.0)
                .radius(8.0)
                .fill(primary(dark).alpha(0.18))
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State, _tx: &mut Tx| s.open_update_dialog())
                .child(text("Show update").font(type_::LABEL).color(t.text)),
        );
    }
    actions = actions.child(
        el().key("updates-check-now")
            .role("button")
            .label("Check now".to_owned())
            .focusable(true)
            .px(12.0)
            .py(7.0)
            .radius(8.0)
            .fill(t.control_track)
            .cursor(if checking { rune::Cursor::Default } else { rune::Cursor::Pointer })
            .hover(ix::HOVER)
            .press(if checking { Color::TRANSPARENT } else { ix::PRESS })
            .press_motion(ix::press_down(), ix::press_up())
            .on_press(|s: &mut State, _tx: &mut Tx| {
                if !s.updater.checking() {
                    s.check_now_update();
                }
            })
            .child(
                text("Check now")
                    .font(type_::LABEL)
                    .color(if checking { t.text_secondary } else { t.text }),
            ),
    );
    let body = col().w_full().gap(4.0)
        .child(actions)
        .child(text("Checked when the app opens and every few hours; nothing installs without asking.")
            .key("updates-help")
            .font(TextStyle::new(12.0, 400.0))
            .color(t.text_secondary)
            .wrap())
        .child(fold(s, "updates-more", "More", t, more));
    panel("updates-panel", "Updates", t, body)
}

pub(crate) fn settings_view(s: &State, dark: bool, win_w: f32) -> El {
    let t = theme(dark);
    let narrow = win_w < 760.0;
    let nav: El = if narrow {
        // Dart: HScroll horizontal chips (mouse drag; plain wheel
        // scrolls the page, Shift+wheel the row — declarative mouse
        // drag opt-in plus `scroll_x` wheel defaults match).
        let mut chips = row()
            .key("settings-nav-chips")
            .w_full()
            .min_w(0.0)
            .px(20.0)
            .py(8.0)
            .gap(8.0)
            .items_center()
            .scroll_x()
            .scroll_drag_pointer_kinds([rune::PointerKind::Touch, rune::PointerKind::Mouse, rune::PointerKind::Pen])
            .overscroll_behavior_x(rune::OverscrollBehavior::None);
        for section in SettingsSection::ALL {
            let selected = s.settings_section == section;
            let prim = primary(dark);
            chips = chips.child(
                el().key(format!("settings-{}", section.id()))
                    .role("button")
                    .label(section.label().to_owned())
                    .a11y_selected(selected)
                    .focusable(true)
                    .px(12.0)
                    .py(7.0)
                    .radius(10.0)
                    .fill(if selected { prim.alpha(0.28) } else { t.control_track })
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .pressable()
                    .on_press(move |s: &mut State| s.select_settings_section(section))
                    .child(text(section.label().to_owned()).font(type_::LABEL).color(t.text)),
            );
        }
        chips
    } else {
        // Dart: the rail is its own vertical ListView
        // (settings_tab.dart) — it scrolls independently.
        let mut rail = col().key("settings-nav").w(280.0).h_full().min_h(0.0).px(16.0).py(20.0).gap(4.0)
            .scroll(ScrollSpec { stick_bottom: false });
        for section in SettingsSection::ALL {
            let selected = s.settings_section == section;
            let prim = primary(dark);
            rail = rail.child(
                row().key(format!("settings-{}", section.id()))
                    .role("button")
                    .label(section.label().to_owned())
                    .a11y_selected(selected)
                    .focusable(true)
                    .w_full()
                    .px(12.0)
                    .py(11.0)
                    .gap(12.0)
                    .items_center()
                    .radius(12.0)
                    .fill(if selected { t.control_track } else { t.bg })
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .pressable()
                    .on_press(move |s: &mut State| s.select_settings_section(section))
                    .child(icon_text(section_icon(section), 20.0, if selected { prim } else { t.text_secondary }))
                    .child(text(section.label().to_owned()).font(type_::BODY).color(if selected { prim } else { t.text })),
            );
        }
        rail
    };

    let mut content = col().w_full().gap(16.0)
        .child(text(s.settings_section.label().to_owned()).key("settings-title").font(type_::TITLE).color(t.text));
    content = match s.settings_section {
        SettingsSection::Player => content.child(player_page(s, &t, dark)),
        SettingsSection::Updates => content.child(updates_page(s, &t, dark)),
        // Filled by the following chunks of this slice (Party in the
        // profile commit, Notifications + Library, Help & about).
        SettingsSection::Party => content.child(crate::view::settings_party::party_page(s, &t, dark)),
        SettingsSection::Notifications => content.child(crate::view::settings_party::notifications_page(s, &t, dark)),
        SettingsSection::Library => content.child(crate::view::settings_party::library_page(s, &t, dark)),
        SettingsSection::Help => content.child(crate::view::settings_party::help_page(s, &t, dark)),
    };
    content = content.child(
        text(format!("Starsync {}", crate::sync::APP_VERSION))
            .key("settings-version")
            .font(TextStyle::new(11.0, 400.0))
            .color(t.text_secondary),
    );

    // The viewport needs a bounded height: `min_h(0)` on every
    // flex column between the bounded root and here, or it grows
    // to fit the content and never overflows (pin `El::scroll`
    // docs) — that was the unreachable Settings bottom.
    let scroll = col().key("settings-scroll")
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(
            col().w_full().px(20.0).pt(20.0).pr(24.0).pb(24.0).max_w(760.0).child(content),
        );

    let mut root = col().key("settings-screen").w_full().h_full().fill(t.bg);
    if narrow {
        root = root.child(nav).child(scroll);
    } else {
        root = root.child(row().key("settings-layout").w_full().min_h(0.0).grow(1.0).child(nav).child(scroll));
    }
    root
}

fn section_icon(section: SettingsSection) -> &'static str {
    // Dart's rail icons (play_circle/hub/bell/video-library/
    // system-update/help) — the bundled lucide subset only carries
    // these near equivalents (flagged in the slice report).
    match section {
        SettingsSection::Player => glyphs::PLAY,
        SettingsSection::Party => glyphs::USERS,
        SettingsSection::Notifications => glyphs::MESSAGE,
        SettingsSection::Library => glyphs::LIBRARY,
        SettingsSection::Updates => glyphs::REFRESH,
        SettingsSection::Help => glyphs::INFO,
    }
}
