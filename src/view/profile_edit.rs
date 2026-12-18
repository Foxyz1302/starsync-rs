//! Profile editing widgets (Dart `shell/profile_edit.dart`,
//! `shell/color_picker.dart`, `shell/picture_picker.dart`): the
//! editable picture, inline name, colour swatches with the in-place
//! custom picker, and the crop picker ("Your picture").

use rune::tok;
use rune::shape::Gradient;
use rune::{
    Color, Cursor, Drag, El, Phase, Shape, SurfaceFit, TextStyle, Tx, canvas_with, col, el, row,
    text, text_input,
};
use starsync_core::Presence;

use crate::state::settings::{self, PICTURE_EXTENSIONS};
use crate::state::State;
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::party::{avatar_el, color_from_wire};
use crate::view::{PopTransition, primary};
use leaf_ui::{fade_in_keyed, image_fade_key};

/// One person's picture inputs (Dart `AvatarInfo` subset the picture
/// and name widgets draw).
#[derive(Clone, Copy)]
pub(crate) struct AvatarSpec<'a> {
    pub name: &'a str,
    pub color: Color,
    pub image: Option<&'a rune::Image>,
    pub presence: Presence,
    pub gone: bool,
    pub error: bool,
    pub host: bool,
    pub relaying: bool,
    pub loading: bool,
}

pub(crate) fn error_color() -> Color {
    Color { r: 0.9, g: 0.45, b: 0.4, a: 1.0 }
}

pub(crate) fn grey() -> Color {
    crate::view::argb(0xFF9E9E9E)
}

/// Dart `StatusAvatar` via the app's shared avatar builder, with the
/// `badges`/`marks` gates of `ProfilePicture(ring: …)`.
fn picture_avatar(s: &State, av: &AvatarSpec, ring: bool, size: f32, key: String) -> El {
    let words = s.settings.badge_style == starsync_core::settings_schema::BadgeStyle::Words;
    avatar_el(
        key,
        av.name,
        av.color,
        av.image,
        if ring { av.presence } else { Presence::In },
        ring && av.gone,
        av.error,
        words,
        s.settings.avatar_circle,
        size,
        ring && av.host,
        ring && av.relaying,
        ring && av.loading,
    )
}

/// Your picture, editable (Dart `ProfilePicture`, profile_edit.dart:
/// 20-108): hover shows the camera + Add/Change veil, a click opens
/// the crop picker, and without a picture a camera badge sits on the
/// corner.
#[allow(clippy::too_many_arguments)]
pub(crate) fn profile_picture(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    av: &AvatarSpec,
    ring: bool,
    size: f32,
) -> El {
    let prim = primary(dark);
    let none = av.image.is_none();
    let radius = if s.settings.avatar_circle { size / 2.0 } else { size * 0.22 };
    let avatar = picture_avatar(s, av, ring, size, "profile-picture-avatar".to_owned())
        .focusable(false)
        .a11y_hidden();
    let tip = if none { "Add a picture" } else { "Change your picture" };
    let mut card = el().key("profile-picture")
        .role("button")
        .label(tip.to_owned())
        .help(tip.to_owned())
        .focusable(true)
        .size(size, size)
        .radius(radius)
        .cursor(Cursor::Pointer)
        .hover_group()
        .hover_motion(crate::view::ease_tween(0.32), crate::view::ease_tween(0.32))
        .press(ix::PRESS)
        .press_brightness(0.86)
        .press_motion(ix::press_down(), ix::press_up())
        .on_press(|s: &mut State, _tx: &mut Tx| s.open_picture_picker())
        .child(avatar)
        .child(
            el().absolute(0.0, 0.0)
                .size(size, size)
                .radius(radius)
                .fill(Color::BLACK.alpha(0.54))
                .group_opacity(0.0, 1.0)
                .center()
                .a11y_hidden()
                .child(
                    col().items_center().gap(1.0)
                        .child(icon_text(glyphs::IMAGE, size * 0.28, Color::WHITE))
                        .child(
                            text(if none { "Add" } else { "Change" }.to_owned())
                                .font(TextStyle::new(11.0, 400.0))
                                .color(Color::WHITE),
                        ),
                ),
        );
    if none {
        let badge = (size * 0.36).clamp(22.0, 28.0);
        card = card.child(
            el().key("profile-picture-add")
                .absolute(size - badge + 5.0, -5.0)
                .size(badge, badge)
                .radius(badge / 2.0)
                .fill(prim)
                .border(2.0, crate::view::argb(0xFF18181C))
                .center()
                .a11y_hidden()
                .child(icon_text(glyphs::PLUS, badge * 0.54, Color::WHITE)),
        );
    }
    let _ = t;
    card
}

/// What Enter/Esc in an inline name field does for the surface it is
/// on (Dart `ProfileName.onSubmitted`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameClose {
    Profile,
    Person,
    None,
}

/// Your name in place (Dart `ProfileName`, profile_edit.dart:110-190):
/// reads as the name, pencil, hover underline, live edits, emptied
/// shows the stored name when left; Enter/Esc act per surface.
pub(crate) fn profile_name(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    key: &str,
    close: NameClose,
) -> El {
    let prim = primary(dark);
    let focused = s.profile_name_focused(key);
    let key_focus = key.to_owned();
    let input = text_input(&s.party_name, TextStyle::new(16.0, 700.0).lh(19.2))
        .key(key.to_owned())
        .label("Your name".to_owned())
        .placeholder("Your name".to_owned(), t.text_secondary)
        .placeholder_font(TextStyle::new(16.0, 700.0).lh(19.2))
        .color(t.text)
        .h(22.0)
        .px(0.0)
        .py(0.0)
        .fill(Color::TRANSPARENT)
        .grow(1.0)
        .min_w(0.0)
        .single_line()
        .max_len(32)
        .on_edit(|s: &mut State| {
            s.on_party_name_edited();
            &mut s.party_name
        })
        .on_focus_change(move |s: &mut State, has_focus, _tx| {
            s.on_profile_name_focus(&key_focus, has_focus);
        })
        .on_submit(move |s: &mut State, _tx| match close {
            NameClose::Profile => s.close_profile_card(),
            NameClose::Person => s.close_person(),
            NameClose::None => {}
        })
        .on_key_preview(move |s: &mut State, key_ev: &rune::KeyEvent, tx: &mut Tx| {
            if matches!(key_ev.key, rune::Key::Escape) {
                match close {
                    NameClose::Profile => s.close_profile_card(),
                    NameClose::Person => s.close_person(),
                    NameClose::None => tx.blur(),
                }
                true
            } else {
                false
            }
        });
    let pencil = if focused {
        icon_text(glyphs::PENCIL, 15.0, t.text)
    } else {
        icon_text(glyphs::PENCIL, 15.0, t.text_secondary.alpha(0.7)).group_color(t.text)
    };
    let underline = if focused {
        el().w_full().h(1.5).fill(prim)
    } else {
        el().w_full().h(1.0).fill(Color::TRANSPARENT).group_fill(t.text_secondary.alpha(0.5))
    };
    col().key(format!("{key}-wrap"))
        .w_full()
        .hover_group()
        .child(row().w_full().gap(4.0).items_center().child(input).child(pencil))
        .child(underline)
}

/// HSV -> Rune colour.
pub(crate) fn hsv_color(hsv: settings::Hsv) -> Color {
    let (r, g, b) = settings::hsv_to_rgb(hsv.0, hsv.1, hsv.2);
    let to = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color::srgba_u8(to(r), to(g), to(b), 255)
}

fn circle_points(cx: f32, cy: f32, r: f32) -> Vec<[f32; 2]> {
    let steps = 32;
    (0..steps)
        .map(|i| {
            let a = std::f32::consts::TAU * i as f32 / steps as f32;
            [cx + r * a.cos(), cy + r * a.sin()]
        })
        .collect()
}

fn swatch_el(key: String, wire: &str, label: String, selected: bool, t: &tok::Theme) -> El {
    let color = color_from_wire(wire).unwrap_or_else(|| Color::srgba_u8(128, 128, 128, 255));
    let owned = wire.to_owned();
    el().key(key)
        .role("button")
        .label(label.clone())
        .help(label)
        .a11y_selected(selected)
        .focusable(true)
        .size(22.0, 22.0)
        .mr(7.0)
        .radius(11.0)
        .fill(color)
        .border(if selected { 2.0 } else { 1.0 }, if selected { t.text } else { Color::WHITE.alpha(0.16) })
        .cursor(Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(move |s: &mut State, _tx: &mut Tx| s.on_party_color_picked(&owned))
}

/// Your colour: the swatches, your own when it is none of them, and
/// "Custom…" opening the picker in place (Dart `ProfileColors`).
pub(crate) fn profile_colors(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    swatch_prefix: &str,
) -> El {
    let current = s.hello_color();
    let current = starsync_core::protocol::clean_member_color(&current);
    let mut swatches = row().grow(1.0).min_w(0.0).flex_wrap().gaps(6.0, 0.0);
    for (i, wire) in starsync_core::settings_schema::PROFILE_COLORS.iter().enumerate() {
        let selected = *wire == current;
        swatches = swatches.child(swatch_el(
            format!("{swatch_prefix}-color-{i}"),
            wire,
            (*wire).to_owned(),
            selected,
            t,
        ));
    }
    if !starsync_core::settings_schema::PROFILE_COLORS.contains(&current.as_str()) {
        swatches = swatches.child(swatch_el(
            "color-own".to_owned(),
            &current,
            format!("Your colour, {current}"),
            true,
            t,
        ));
    }
    let custom_icon = if s.party_color_custom_open {
        icon_text(glyphs::CHEVRON_DOWN, 16.0, t.text).rotate(std::f32::consts::PI)
    } else {
        icon_text(glyphs::SPARKLES, 16.0, t.text)
    };
    let custom = el().key("color-custom")
        .role("button")
        .label("Custom…".to_owned())
        .help("Custom…")
        .a11y_selected(s.party_color_custom_open)
        .focusable(true)
        .px(8.0)
        .py(8.0)
        .radius(8.0)
        .cursor(Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(|s: &mut State| s.toggle_party_color_custom())
        .child(
            row().items_center().gap(8.0)
                .child(custom_icon)
                .child(
                    text("Custom…".to_owned())
                        .font(TextStyle::new(12.5, 500.0))
                        .color(t.text),
                ),
        );
    let mut colors = col().w_full()
        .child(row().w_full().items_center().child(swatches).child(custom));
    if s.party_color_custom_open {
        colors = colors
            .child(el().h(10.0).a11y_hidden())
            .child(color_picker(s, t, dark));
    }
    colors
}

/// The in-place custom colour picker (Dart `ColorPicker`,
/// color_picker.dart): hue/saturation area, brightness bar, preview,
/// hex code. Every change is live.
fn color_picker(s: &State, t: &tok::Theme, _dark: bool) -> El {
    let hsv = s.profile_color_hsv();
    let mut stops: Vec<(f32, Color)> = Vec::new();
    for i in 0..=6 {
        let h = (i as f32) * 60.0;
        let stop = if i == 6 { 1.0 } else { h / 360.0 };
        stops.push((stop, hsv_color((h % 360.0, 1.0, 1.0))));
    }
    let value = hsv.2;
    let area = canvas_with(move |size, _| {
        let (w, h) = (size[0].max(1.0), size[1].max(1.0));
        let rect = [0.0, 0.0, w, h];
        let hue_grad = Gradient::linear([0.0, 0.0], [w, 0.0], stops.clone());
        let white_grad = Gradient::linear(
            [0.0, 0.0],
            [0.0, h],
            [(0.0, Color::WHITE.alpha(0.0)), (1.0, Color::WHITE)],
        );
        let mut shape = Shape::new()
            .rounded_rect_gradient(rect, 8.0, hue_grad)
            .rounded_rect_gradient(rect, 8.0, white_grad)
            .rounded_rect(rect, 8.0, Color::BLACK.alpha(1.0 - value));
        shape = shape.stroke(
            rune::shape::rounded_rect_points(rect, [8.0; 4]),
            1.0,
            Color::WHITE.alpha(0.14),
        );
        let at = [(hsv.0 / 360.0) * w, (1.0 - hsv.1) * h];
        let fill = hsv_color(hsv);
        shape
            .fill(circle_points(at[0], at[1], 8.5), Color::BLACK.alpha(0.45))
            .fill(circle_points(at[0], at[1], 7.5), Color::WHITE)
            .fill(circle_points(at[0], at[1], 5.5), fill)
    })
    .key("color-area")
    .w_full()
    .h(96.0)
    .role("slider")
    .label("Hue and saturation".to_owned())
    .cursor(Cursor::Crosshair)
    .on_drag(|s: &mut State, drag: &mut Drag, _tx: &mut Tx| {
        if matches!(drag.phase, Phase::Down | Phase::Move) {
            s.profile_color_drag_area(drag.x, drag.y, drag.w, drag.h);
        }
    });
    let bright = hsv_color((hsv.0, hsv.1, 1.0)).alpha(1.0);
    let value_now = hsv.2;
    let value_bar = canvas_with(move |size, _| {
        let (w, h) = (size[0].max(1.0), size[1].max(1.0));
        let rect = [0.0, 0.0, w, h];
        let grad = Gradient::linear([0.0, 0.0], [w, 0.0], [(0.0, Color::BLACK), (1.0, bright)]);
        let radius = h / 2.0;
        let shape = Shape::new()
            .rounded_rect_gradient(rect, radius, grad)
            .stroke(
                rune::shape::rounded_rect_points(rect, [radius; 4]),
                1.0,
                Color::WHITE.alpha(0.14),
            );
        let x = (value_now * w).clamp(radius, (w - radius).max(radius));
        let fill = hsv_color(hsv);
        shape
            .fill(circle_points(x, h / 2.0, 8.5), Color::BLACK.alpha(0.45))
            .fill(circle_points(x, h / 2.0, 7.5), Color::WHITE)
            .fill(circle_points(x, h / 2.0, 5.5), fill)
    })
    .key("color-value")
    .w_full()
    .h(14.0)
    .role("slider")
    .label("Brightness".to_owned())
    .cursor(Cursor::Crosshair)
    .on_drag(|s: &mut State, drag: &mut Drag, _tx: &mut Tx| {
        if matches!(drag.phase, Phase::Down | Phase::Move) {
            s.profile_color_drag_value(drag.x, drag.w);
        }
    });

    let preview = el().size(28.0, 28.0).radius(8.0)
        .fill(hsv_color(hsv))
        .border(1.0, Color::WHITE.alpha(0.18))
        .a11y_hidden();
    let hex_input = text_input(&s.party_hex, TextStyle::new(13.0, 400.0))
        .key("color-hex")
        .label("rrggbb".to_owned())
        .placeholder("rrggbb".to_owned(), t.text_secondary)
        .color(t.text)
        .h(32.0)
        .px(0.0)
        .py(0.0)
        .align_y(rune::Align::Center)
        .fill(Color::TRANSPARENT)
        .grow(1.0)
        .min_w(0.0)
        .single_line()
        .max_len(7)
        .on_edit(|s: &mut State| {
            s.on_profile_hex_edited();
            &mut s.party_hex
        })
        .on_focus_change(|s: &mut State, focused, _tx| s.on_profile_hex_focus(focused))
        .on_submit(|s: &mut State, _tx| s.on_profile_hex_submit())
        .on_key_preview(|_s: &mut State, key_ev: &rune::KeyEvent, tx: &mut Tx| {
            if matches!(key_ev.key, rune::Key::Escape) {
                tx.blur();
                true
            } else {
                false
            }
        });
    let hex_box = row().key("color-hex-box")
        .w(104.0).h(34.0)
        .radius(4.0)
        .border(1.0, t.text_secondary.alpha(0.45))
        .px(8.0)
        .child(
            row().w_full().h_full().items_center().gap(1.0)
                .child(
                    text("#".to_owned())
                        .key("color-hex-prefix")
                        .font(TextStyle::new(13.0, 400.0))
                        .color(t.text_secondary),
                )
                .child(hex_input),
        );
    let hint = text("Drag to pick, or type a code".to_owned())
        .w_full()
        .wrap()
        .max_lines(2)
        .font(TextStyle::new(11.5, 400.0))
        .color(t.text_secondary);
    col().key("color-picker")
        .w_full()
        .child(area)
        .child(el().h(10.0).a11y_hidden())
        .child(value_bar)
        .child(el().h(10.0).a11y_hidden())
        .child(
            row().w_full().items_center().gap(10.0)
                .child(preview)
                .child(hex_box)
                .child(hint.grow(1.0).min_w(0.0)),
        )
}

/// The crop picker card (Dart `CropPicker`, picture_picker.dart):
/// paste / drop / browse a picture, pan and zoom with live previews,
/// "Use this" renders the 256 px PNG.
pub(crate) fn crop_picker_card(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let shape_corner = if s.settings.avatar_circle { 0.5 } else { 0.22 };
    let has_img = s.picker_preview.is_some();
    let mut card = col().key("picture-picker")
        .w(560.0)
        .radius(18.0)
        .fill(t.card)
        .shadow(8.0, 24.0, Color::BLACK.alpha(0.45))
        .padding(20.0)
        .items_center()
        .role("dialog")
        .focusable(true)
        .autofocus()
        .modal(true, |s: &mut State| s.close_picture_picker())
        .on_key_preview(|s: &mut State, key_ev: &rune::KeyEvent, tx: &mut Tx| {
            let paste = matches!(key_ev.key, rune::Key::Text(ref text) if text.eq_ignore_ascii_case("v"))
                && (key_ev.mods.ctrl || key_ev.mods.cmd)
                || (matches!(key_ev.key, rune::Key::Insert) && key_ev.mods.shift);
            if paste {
                s.picker_paste(tx);
                true
            } else {
                false
            }
        })
        .on_drop_files(|s: &mut State, files, _tx| s.picker_drop_paths(files))
        .accepts_extensions(&PICTURE_EXTENSIONS)
        .on_drop_hover(|s: &mut State, over, _tx| s.picker_drop_hover(over))
        .on_drop_rejected(|s: &mut State, _files, _tx| s.picker_drop_rejected());
    card = card
        .child(text("Your picture".to_owned()).font(TextStyle::new(16.0, 500.0)).color(t.text))
        .child(el().h(4.0).a11y_hidden())
        .child(
            text(
                if has_img { "Drag to move · scroll to zoom" } else { "Paste, drop or browse for a picture" }
                    .to_owned(),
            )
            .font(TextStyle::new(12.0, 400.0))
            .color(grey()),
        );
    if let Some(animated) = s.picker_animated {
        card = card.child(
            el().pt(4.0).child(
                text(format!("{} · zoom and pan apply to every frame", animated.label()))
                    .key("picture-animated-note")
                    .align(rune::Align::Center)
                    .font(TextStyle::new(12.0, 500.0))
                    .color(prim),
            ),
        );
    }
    card = card.child(el().h(16.0).a11y_hidden());
    let mut stage: Option<El> = None;
    let preview = s
        .picker_anim_preview
        .as_ref()
        .filter(|image| image.is_ready() && image.error().is_none())
        .or(s.picker_preview.as_ref());
    if let Some(preview) = preview {
        let (iw, ih) = (s.picker_dims.0 as f32, s.picker_dims.1 as f32);
        let view = 300.0f32;
        let scale = (view / iw).max(view / ih) * s.picker_zoom;
        let (w, h) = (iw * scale, ih * scale);
        let x = (view - w) / 2.0 + s.picker_pan.0;
        let y = (view - h) / 2.0 + s.picker_pan.1;
        let pixels = preview.pixels();
        let image_at = |prefix: &str, dx: f32, dy: f32, sw: f32, sh: f32, opacity: f32| {
            fade_in_keyed(
                el().absolute(dx, dy)
                    .size(sw, sh)
                    .opacity(opacity)
                    .child(el().w_full().h_full().pixels_fit(pixels, SurfaceFit::Fill).a11y_hidden()),
                image_fade_key(prefix, preview),
            )
        };
        let corner_r = view * shape_corner;
        let border_color = if s.picker_dropping {
            crate::view::argb(0xFFFFB74D)
        } else {
            prim
        };
        let editor = el().key("picture-editor")
            .size(view, view)
            .cursor(Cursor::Move)
            .on_drag(|s: &mut State, drag: &mut Drag, _tx: &mut Tx| match drag.phase {
                Phase::Down => {
                    drag.data_xy = [s.picker_pan.0, s.picker_pan.1];
                }
                Phase::Move => {
                    let px = drag.data_xy[0] + drag.dx;
                    let py = drag.data_xy[1] + drag.dy;
                    s.picker_pan_to(px, py);
                }
                _ => {}
            })
            .on_wheel(|s: &mut State, ev: rune::WheelEvent, _tx: &mut Tx| {
                if ev.dy != 0.0 {
                    s.picker_scroll_zoom(ev.dy);
                    true
                } else {
                    false
                }
            })
            .child(
                el().absolute(0.0, 0.0).size(view, view).radius(18.0).clip_rounded(18.0)
                    .child(image_at("picture-editor-dim", x, y, w, h, 0.3)),
            )
            .child(
                el().absolute(0.0, 0.0)
                    .size(view, view)
                    .radius(corner_r)
                    .clip_rounded(corner_r)
                    .child(image_at("picture-editor", x, y, w, h, 1.0)),
            )
            .child(
                el().absolute(0.0, 0.0)
                    .size(view, view)
                    .radius(corner_r)
                    .border(2.0, border_color)
                    .a11y_hidden(),
            );
        let mut previews = col().items_center();
        let mut first = true;
        for (size, caption) in [(88.0, "profile"), (42.0, "party"), (24.0, "chat")] {
            if !first {
                previews = previews.child(el().h(14.0).a11y_hidden());
            }
            first = false;
            let k = size / view;
            let r = size * shape_corner;
            previews = previews
                .child(
                    el().size(size, size).radius(r).clip_rounded(r)
                        .child(image_at(&format!("picture-preview-{caption}"), x * k, y * k, w * k, h * k, 1.0)),
                )
                .child(el().h(4.0).a11y_hidden())
                .child(text(caption.to_owned()).font(TextStyle::new(11.0, 400.0)).color(grey()));
        }
        stage = Some(
            row().items_end().justify_center().gap(24.0)
                .child(editor)
                .child(previews),
        );
    }
    if let Some(stage) = stage {
        card = card.child(stage);
    } else {
        let hot = s.picker_dropping;
        let drop = col().key("picture-drop")
            .size(300.0, 300.0)
            .radius(300.0 * shape_corner)
            .fill(if hot { prim.alpha(0.16) } else { t.control_track })
            .border(2.0, if hot { prim } else { t.separator })
            .center()
            .padding(28.0)
            .gap(0.0)
            .child(
                col().items_center().gap(0.0)
                    .child(icon_text(
                        if hot { glyphs::CLOUD_DOWNLOAD } else { glyphs::IMAGE },
                        44.0,
                        if hot { prim } else { t.text_secondary },
                    ))
                    .child(el().h(10.0).a11y_hidden())
                    .child(
                        text(
                            if hot { "Drop it here" } else { "Paste a picture (Ctrl+V) or drop one here" }
                                .to_owned(),
                        )
                        .w_full()
                        .wrap()
                        .align(rune::Align::Center)
                        .font(TextStyle::new(14.0, 600.0))
                        .color(t.text),
                    )
                    .child(el().h(4.0).a11y_hidden())
                    .child(
                        text("PNG, JPG, WebP, GIF or BMP".to_owned())
                            .align(rune::Align::Center)
                            .font(TextStyle::new(12.0, 400.0))
                            .color(t.text_secondary),
                    ),
            );
        card = card.child(drop);
    }
    if let Some(error) = &s.picker_error {
        card = card.child(
            el().pt(10.0).child(
                text(error.clone())
                    .key("picture-error")
                    .wrap()
                    .align(rune::Align::Center)
                    .font(TextStyle::new(12.0, 400.0))
                    .color(error_color()),
            ),
        );
    }
    if has_img {
        let zoom = s.picker_zoom;
        let frac = ((zoom - 1.0) / 5.0).clamp(0.0, 1.0);
        let track_bg = t.text_secondary.alpha(0.3);
        let slider = canvas_with(move |size, _| {
            let (w, h) = (size[0].max(1.0), size[1].max(1.0));
            let cy = h / 2.0;
            let m = 10.0f32;
            let track_w = (w - 2.0 * m).max(1.0);
            let mut shape = Shape::new()
                .rounded_rect([m, cy - 2.0, track_w, 4.0], 2.0, track_bg)
                .rounded_rect([m, cy - 2.0, (track_w * frac).max(2.0), 4.0], 2.0, prim)
                .fill(circle_points(m + track_w * frac, cy, 10.0), prim);
            let _ = &mut shape;
            shape
        })
        .key("picture-zoom")
        .role("slider")
        .label("Zoom".to_owned())
        .range_value(f64::from(zoom), 1.0, 6.0)
        .range_step(0.1)
        .a11y_value(format!("{zoom:.1}"))
        .focusable(true)
        .keyboard_focus_only()
        .cursor(Cursor::Pointer)
        .grow(1.0)
        .min_w(0.0)
        .h(48.0)
        .on_step(|s: &mut State, steps: i32, _tx: &mut Tx| {
            s.picker_set_zoom(s.picker_zoom + steps as f32 * 0.1);
        })
        .on_drag(|s: &mut State, drag: &mut Drag, _tx: &mut Tx| {
            let w = drag.w - 20.0;
            if w > 0.0 && matches!(drag.phase, Phase::Down | Phase::Move) {
                let frac = ((drag.x - 10.0) / w).clamp(0.0, 1.0);
                s.picker_set_zoom(1.0 + frac * 5.0);
            }
        });
        card = card.child(
            row().w_full().items_center()
                .child(icon_text(glyphs::CIRCLE_MINUS, 18.0, t.text))
                .child(slider)
                .child(icon_text(glyphs::PLUS, 18.0, t.text)),
        );
    } else {
        card = card.child(el().h(16.0).a11y_hidden());
    }
    let paste_btn = picture_button(
        "picture-paste",
        Some(glyphs::CLIPBOARD_PASTE),
        "Paste",
        false,
        t,
        prim,
        |s: &mut State, tx: &mut Tx| s.picker_paste(tx),
    );
    let browse_label = if s.picker_browsing { "Choosing…" } else { "Browse…" };
    let browse_btn = picture_button(
        "picture-browse",
        Some(if s.picker_browsing { glyphs::LOADER } else { glyphs::FOLDER }),
        browse_label,
        false,
        t,
        prim,
        |s: &mut State, tx: &mut Tx| s.picker_browse(tx),
    );
    let cancel = el().key("picture-cancel")
        .role("button")
        .label("Cancel".to_owned())
        .help("Cancel")
        .focusable(true)
        .px(12.0)
        .py(8.0)
        .radius(8.0)
        .cursor(Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(|s: &mut State| s.close_picture_picker())
        .child(text("Cancel".to_owned()).font(TextStyle::new(14.0, 500.0)).color(prim));
    let use_enabled = has_img && !s.picker_use_busy;
    let use_label = if s.picker_use_busy { "Preparing…" } else { "Use this" };
    let use_this = el().key("picture-use")
        .role("button")
        .label(use_label.to_owned())
        .help(use_label.to_owned())
        .focusable(use_enabled)
        .px(16.0)
        .py(8.0)
        .radius(8.0)
        .fill(if use_enabled { prim } else { t.control_track })
        .cursor(if use_enabled { Cursor::Pointer } else { Cursor::Default })
        .hover(if use_enabled { ix::HOVER } else { Color::TRANSPARENT })
        .press(if use_enabled { ix::PRESS } else { Color::TRANSPARENT })
        .press_motion(ix::press_down(), ix::press_up())
        .on_press(move |s: &mut State, tx: &mut Tx| {
            if use_enabled {
                let scale = tx.scale();
                s.picker_use(scale);
            }
        })
        .child(
            text(use_label.to_owned())
                .font(TextStyle::new(14.0, 500.0))
                .color(if use_enabled { Color::WHITE } else { t.text_secondary }),
        );
    card = card.child(
        row().w_full().items_center()
            .child(
                row().grow(1.0).min_w(0.0).flex_wrap().gap(4.0)
                    .child(paste_btn)
                    .child(browse_btn),
            )
            .child(cancel)
            .child(el().w(8.0).a11y_hidden())
            .child(use_this),
    );
    card.pop_in()
}

#[allow(clippy::too_many_arguments)]
fn picture_button<F>(
    key: &'static str,
    glyph: Option<&'static str>,
    label: &str,
    filled: bool,
    t: &tok::Theme,
    prim: Color,
    press: F,
) -> El
where
    F: Fn(&mut State, &mut Tx) + 'static,
{
    let mut inner = row().items_center().gap(8.0);
    if let Some(glyph) = glyph {
        inner = inner.child(icon_text(glyph, 18.0, if filled { Color::WHITE } else { prim }));
    }
    inner = inner.child(
        text(label.to_owned())
            .font(TextStyle::new(14.0, 500.0))
            .color(if filled { Color::WHITE } else { prim }),
    );
    let _ = t;
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .help(label.to_owned())
        .focusable(true)
        .px(10.0)
        .py(8.0)
        .radius(8.0)
        .cursor(Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(press)
        .child(inner)
}
