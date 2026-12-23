//! Standard and Minimal share actions, menus and scrub state.
//! The Minimal player (Dart `controls/minimal/` +
//! `shell/session_player.dart`): full-bleed video; a top gradient
//! bar with NowPlaying, the NEXT chip and the ⋯ menu; two glass
//! capsules (left transport, right tracks/settings/chat/fullscreen)
//! over a 36 px canvas timeline band (stripes, chapter dots, times)
//! that collapses to a 3 px line when the controls hide; the status
//! pill, skip pill, end-of-media card and start card floating over
//! the picture. Menus and the player panel are in-window layers
//! anchored to their buttons (the pin's Linux popover pattern —
//! `Tx::popup_menu` is a no-op here); the Up next panel hangs here
//! too (`queue_panel.rs`).
//!
//! Glass: `backdrop_blur(16)` over an exported `NativeSurface` is
//! proven at this pin (2026-12-16 pin audit, surfaces_tests); over
//! the software backend's `Pixels` it is unverified, and the CPU
//! painter degrades blur to the translucent fill alone — so the
//! capsules read as tinted glass either way, exact per backend.
//!
//! Motion: controls fade 150 ms in (extracted from the Flutter
//! `ControlsFrame.fade`); the band collapses 120 ms (height change
//! is immediate here — flagged); menu/panel entrances ride the
//! 320 ms ease (`view::ease_tween`).

pub(crate) mod radial;
mod standard;

use rune::tok::{self, type_};
use rune::{
    Color, Cx, Drag, El, Key, KeyEvent, Phase, PointerButton, PointerEvent, Shape, SurfaceFit,
    TextStyle, Transition, Tx, canvas_with, col, el, row, text,
};
use starsync_core::{QueueHow, QueueItem, SkipKind};

use crate::state::{State, toggle_mute};
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::{PopTransition, ease_tween, primary};
use leaf_ui::{fade_in_image, fade_in_layer, image_fade_key};

/// MinimalStyle colours (style.dart + app_menu.dart).
fn pill_glass() -> Color {
    Color::srgba(0x0000008C)
}
fn menu_glass() -> Color {
    Color::srgba(0x18181CD9)
}
fn border_color() -> Color {
    Color::srgba(0xFFFFFF1F)
}
fn band_color() -> Color {
    Color::srgba(0x0E0E12CC)
}
fn tip_color() -> Color {
    Color::srgba(0x18181CEB)
}
const WHITE: Color = Color::WHITE;
fn dim() -> Color {
    Color::srgba(0xFFFFFFB3)
}

fn fmt_time(secs: f64) -> String {
    starsync_core::format_clock(secs)
}

/// Playback keys win over focused controls (Dart `AppKeys` +
/// `session_player._globalKey`): claimed here in preview — outermost
/// first, before default buttons, slider steps, `on_input_key`, focus
/// navigation and text editing (pin `El::on_key_preview`) — by running
/// the same `crate::on_key` decision the nothing-focused case reaches
/// via `AppSpec::on_key`. A focused text field keeps every key
/// (`tx.text_focused()`; the chat field handles Tab/Esc itself).
/// Outside a server Space is still consumed (Dart's `DoNothingIntent`
/// shortcut, `app_keys.dart:18`): it never presses the focused button.
/// The full player also keeps arrows/PgUp/PgDn/Enter from the focus
/// system even when unhandled (Dart `_playerOwns`, session_player
/// .dart:340-349). Esc closes the quick-chat box even with its field
/// focused (the preview runs before the field sees the key).
pub(crate) fn playback_preview(s: &mut State, key: &KeyEvent, tx: &mut Tx) -> bool {
    if crate::modal_dismiss(s).is_some() {
        // Leave editing, paste and focus traversal to the dialog.
        return matches!(key.key, Key::Escape) && crate::on_key(s, key, tx);
    }
    if matches!(key.key, Key::Escape) && s.quick_chat_open {
        s.close_quick_chat();
        return true;
    }
    // Tab/Esc inside the chat field close the panel (Dart
    // chat_panel.dart `_fieldKey`); focus returns to the strip
    // chat button (Dart restores the pre-panel focus).
    if s.chat_open
        && tx.focused() == Some("chat-input")
        && matches!(key.key, Key::Escape | Key::Tab)
    {
        s.close_chat();
        tx.focus("strip-chat", false);
        return true;
    }
    // Ctrl+, (Dart CallbackShortcuts) and Ctrl+Shift+B (Dart AppKeys
    // before its text check) stay live while a field has focus.
    if crate::global_shortcut(key) {
        return crate::on_key(s, key, tx);
    }
    if tx.text_focused() {
        return false;
    }
    let is_space = matches!(&key.key, Key::Text(text) if text == " ");
    if is_space && !s.in_session() {
        return true;
    }
    if crate::on_key(s, key, tx) {
        return true;
    }
    s.player_mode() == crate::state::PlayerMode::Full
        && !s.player_menus_open()
        && matches!(
            key.key,
            Key::Up | Key::Down | Key::Left | Key::Right | Key::PageUp | Key::PageDown | Key::Enter
        )
}

/// `Space` key-up reaches the root handler (AppSpec has no key-up
/// hook): a tap lands here, holds already fired from `poll`.
pub(crate) fn space_key_up(s: &mut State, key: &KeyEvent, tx: &mut Tx) -> bool {
    if matches!(&key.key, Key::Text(text) if text == " ") && s.space.down() {
        if crate::modal_dismiss(s).is_some() {
            s.space_cancel();
        } else {
            s.space_up(tx.clock());
        }
        return true;
    }
    false
}

fn glass(radius: f32) -> El {
    el().radius(radius)
        .backdrop_blur(rune::BackdropBlur::new(16.0))
        .fill(pill_glass())
        .border(0.5, border_color())
}

/// A Minimal button: 38 px, white icon (the play button accent-filled
/// and round), optional count badge top-right. `press` closures get
/// `&mut State` (+ `&mut Tx` on the louder variant below). Pointer
/// presses never focus it (Dart's player is a non-traversable
/// `FocusTraversalGroup`, session_player.dart:485, and playback keys
/// are claimed in preview); keyboard/AT focus still reaches it.
#[allow(clippy::too_many_arguments)]
fn min_button<F>(
    key: &'static str,
    glyph: Option<&'static str>,
    text_label: Option<String>,
    a11y: &str,
    tooltip: String,
    badge: Option<i64>,
    accent: bool,
    enabled: bool,
    dark: bool,
    press: F,
) -> El
where
    F: Fn(&mut State, &mut Tx) + 'static,
{
    control_button(false, key, glyph, text_label, a11y, tooltip, badge, accent, enabled, dark, 1.0, press)
}

/// Shared actions with per-design sizing and emphasis.
#[allow(clippy::too_many_arguments)]
fn control_button<F>(
    standard: bool,
    key: &'static str,
    glyph: Option<&'static str>,
    text_label: Option<String>,
    a11y: &str,
    tooltip: String,
    badge: Option<i64>,
    accent: bool,
    enabled: bool,
    dark: bool,
    ui_scale: f32,
    press: F,
) -> El
where
    F: Fn(&mut State, &mut Tx) + 'static,
{
    let box_size = if standard { 48.0 } else { 38.0 } * ui_scale;
    // Dart: onPrimary over the accent fill; white elsewhere.
    let fg = if enabled { WHITE } else { dim().alpha(0.35) };
    let fill = if accent && !standard {
        primary(dark)
    } else {
        Color::TRANSPARENT
    };
    // Dart MinimalButton: an icon, or icon + label (Go live) with
    // 10 px horizontal padding and a 6 px gap (style.dart:99-162).
    let has_label = glyph.is_some() && text_label.is_some();
    let icon_el = match (glyph, text_label) {
        (Some(g), Some(t)) => row()
            .key(format!("{key}-icon"))
            .items_center()
            .child(icon_text(g, 22.0 * ui_scale, fg))
            .child(el().w(6.0 * ui_scale))
            .child(
                text(t)
                    .font(TextStyle::new(13.0 * ui_scale, 400.0))
                    .color(fg)
                    .a11y_hidden(),
            ),
        (Some(g), _) => icon_text(g, if standard { 24.0 } else if accent { 26.0 } else { 22.0 } * ui_scale, fg).key(format!("{key}-icon")),
        (_, Some(t)) => text(t)
            .font(TextStyle::new(20.0 * ui_scale, 700.0))
            .color(fg)
            .a11y_hidden(),
        _ => el(),
    };
    let mut button = el().key(key)
        .role("button")
        .label(a11y.to_owned())
        .help(tooltip)
        .focusable(true)
        .keyboard_focus_only()
        .size(box_size, box_size)
        .radius(if standard || accent { box_size / 2.0 } else { 10.0 * ui_scale })
        .fill(fill)
        .cursor(if enabled {
            rune::Cursor::Pointer
        } else {
            rune::Cursor::Default
        });
    if enabled {
        if standard {
            button = button.hover(ix::HOVER);
        } else {
            let hover_fill = if accent {
                ix::lerp_color(primary(dark), WHITE, 0.18)
            } else {
                ix::MIN_HOVER
            };
            button = button
                .hover_fill(hover_fill)
                .hover_motion(ix::motion_120(), ix::motion_120());
        }
    }
    if standard {
        button = button.help_delay(0.5);
    } else {
        // Dart `MinimalTooltip`: 300 ms above the button.
        button = button.help_above().help_delay(0.3);
    }
    if enabled {
        button = button.press(ix::PRESS).press_motion(ix::press_down(), ix::press_up());
    }
    button = button.center().on_press(press).child(icon_el);
    if has_label {
        button = button.h(box_size).min_w(box_size).px(10.0 * ui_scale);
        if standard { button = button.w(110.0 * ui_scale); }
    }
    if enabled {
        if let Some(count) = badge.filter(|n| *n > 0) {
            button = button.child(
                el().absolute((box_size - 13.0).max(0.0), 1.0)
                    .key(format!("{key}-badge"))
                    .px(4.0)
                    .py(1.0)
                    .items_center()
                    .justify_center()
                    .radius(999.0)
                    .fill(primary(dark))
                    .a11y_hidden()
                    .child(
                        text(count.to_string())
                            .key(format!("{key}-badge-text"))
                            .font(TextStyle::new(9.0, 700.0))
                            .color(WHITE),
                    ),
            );
        }
    }
    button
}

fn capsule(children: Vec<El>, ui_scale: f32) -> El {
    // items_center: shorter children (the 24pt volume bar) centre
    // in the capsule instead of top-pinning (measured 11pt defect).
    // Padding scales with the controls size (capsulePad * scale).
    let mut capsule = glass(14.0).padding(4.0 * ui_scale).gap(2.0).items_center();
    for child in children {
        capsule = capsule.child(child);
    }
    capsule
}

fn noop_press(_s: &mut State, _tx: &mut Tx) {}

/// Dart `boostColor` (controls/volume.dart).
const VOLUME_BOOST: Color = Color { r: 1.0, g: 0.718, b: 0.302, a: 1.0 };

/// Dart `_VolumePainter` (controls/volume.dart:183-238): a 24pt box,
/// 3px track at height/2, fill to min(v,100), boost segment above 100,
/// a tick at 100, and an r5 thumb circle at (x(volume), height/2).
fn volume_bar_art(volume: f64, t: &tok::Theme, dark: bool, width: f32, key: &'static str) -> (El, El, El) {
    let v = volume.clamp(0.0, 150.0);
    let frac = (v / 150.0) as f32;
    let fill_frac = ((v.min(100.0)) / 150.0) as f32;
    let boost_frac = (((v - 100.0).max(0.0)) / 150.0) as f32;
    let track = row()
        .w_full()
        .h(3.0)
        .radius(2.0)
        .clip_rounded(2.0)
        .fill(t.control_track)
        .a11y_hidden()
        .child(
            el().grow(fill_frac.max(0.0001))
                .h_full()
                .fill(primary(dark)),
        );
    let track = if boost_frac > 0.0 {
        track.child(el().grow(boost_frac).h_full().fill(VOLUME_BOOST))
    } else {
        track
    };
    let track = track.child(el().grow((1.0 - frac).max(0.0001)).h_full());
    let thumb_x = (width * frac - 5.0).clamp(0.0, (width - 10.0).max(0.0));
    let thumb = el().key(format!("{key}-thumb"))
        .absolute(thumb_x, 7.0)
        .size(10.0, 10.0)
        .radius(5.0)
        .fill(if v > 100.0 { VOLUME_BOOST } else { Color::WHITE })
        .a11y_hidden();
    let tick_x = width * (100.0 / 150.0) - 0.75;
    let tick = el()
        .absolute(tick_x, 7.0)
        .size(1.5, 10.0)
        .fill(Color::WHITE.alpha(0.3))
        .a11y_hidden();
    (track, tick, thumb)
}

fn volume_bar(s: &State, t: &tok::Theme, dark: bool, width: f32, key: &'static str) -> El {
    let (track, tick, thumb) = volume_bar_art(s.volume, t, dark, width, key);
    el().key(key)
        .role("slider")
        .label("Volume")
        .range_value(s.volume, 0.0, 150.0)
        .range_step(5.0)
        .a11y_value(format!("{:.0}%", s.volume))
        .focusable(true)
        .keyboard_focus_only()
        .cursor(rune::Cursor::Pointer)
        .w(width)
        .h(24.0)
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
        .child(tick)
        .child(thumb)
}

/// Dart `MpvTrack.label` (track_prefs.dart:56-62) over the sampled
/// track's fields.
pub(crate) fn track_label(track: &mpv_session::Track) -> String {
    let language = language_name(&track.lang).unwrap_or_else(|| format!("Track {}", track.id));
    let codec: Vec<String> = [codec_name(&track.codec), channel_layout_name(track.channels)]
        .into_iter()
        .flatten()
        .collect();
    let mut parts = vec![language.clone()];
    let joined = codec.join(" ");
    if !joined.is_empty() {
        parts.push(joined);
    }
    if !track.title.is_empty() && Some(track.title.as_str()) != Some(language.as_str()) {
        parts.push(track.title.clone());
    }
    if track.is_forced {
        parts.push("Forced".to_owned());
    }
    if track.is_hearing_impaired {
        parts.push("SDH".to_owned());
    }
    parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ")
}

fn language_name(code: &str) -> Option<String> {
    if code.is_empty() {
        return None;
    }
    let name = match code.to_ascii_lowercase().as_str() {
        "jpn" | "ja" => "Japanese",
        "eng" | "en" => "English",
        "ger" | "deu" | "de" => "German",
        "fre" | "fra" | "fr" => "French",
        "spa" | "es" => "Spanish",
        "ita" | "it" => "Italian",
        "por" | "pt" => "Portuguese",
        "rus" | "ru" => "Russian",
        "chi" | "zho" | "zh" => "Chinese",
        "kor" | "ko" => "Korean",
        "ara" | "ar" => "Arabic",
        "pol" | "pl" => "Polish",
        "dut" | "nld" | "nl" => "Dutch",
        "swe" | "sv" => "Swedish",
        "fin" | "fi" => "Finnish",
        "nor" | "no" => "Norwegian",
        "dan" | "da" => "Danish",
        "tur" | "tr" => "Turkish",
        "hin" | "hi" => "Hindi",
        "tha" | "th" => "Thai",
        "vie" | "vi" => "Vietnamese",
        "ind" | "id" => "Indonesian",
        "may" | "msa" | "ms" => "Malay",
        "heb" | "he" => "Hebrew",
        "gre" | "ell" | "el" => "Greek",
        "cze" | "ces" | "cs" => "Czech",
        "hun" | "hu" => "Hungarian",
        "ukr" | "uk" => "Ukrainian",
        "rum" | "ron" | "ro" => "Romanian",
        "und" => "Undetermined",
        _ => return Some(code.to_uppercase()),
    };
    Some(name.to_owned())
}

fn codec_name(codec: &str) -> Option<String> {
    if codec.is_empty() {
        return None;
    }
    let lower = codec.to_ascii_lowercase();
    if lower.starts_with("pcm") {
        return Some("PCM".to_owned());
    }
    let name = match lower.as_str() {
        "eac3" => "E-AC3",
        "ac3" => "AC3",
        "aac" => "AAC",
        "flac" => "FLAC",
        "opus" => "Opus",
        "vorbis" => "Vorbis",
        "mp3" => "MP3",
        "truehd" => "TrueHD",
        "dts" => "DTS",
        "mlp" => "MLP",
        "alac" => "ALAC",
        "ass" => "ASS",
        "ssa" => "SSA",
        "subrip" | "srt" => "SRT",
        "webvtt" => "VTT",
        "mov_text" => "TX3G",
        "hdmv_pgs_subtitle" | "pgssub" => "PGS",
        "dvd_subtitle" | "dvdsub" => "VobSub",
        "dvb_subtitle" => "DVB",
        _ => return Some(codec.to_uppercase()),
    };
    Some(name.to_owned())
}

fn channel_layout_name(channels: Option<i64>) -> Option<String> {
    match channels {
        None => None,
        Some(n) if n <= 0 => None,
        Some(1) => Some("1.0".to_owned()),
        Some(2) => Some("2.0".to_owned()),
        Some(3) => Some("2.1".to_owned()),
        Some(6) => Some("5.1".to_owned()),
        Some(7) => Some("6.1".to_owned()),
        Some(8) => Some("7.1".to_owned()),
        Some(n) => Some(format!("{n}ch")),
    }
}

/// Dart `queueHowLabel` (queue_logic.dart:12-26) and `queueClock`
/// (:30-39), for the queue rows and the end card's meta line.
pub(crate) fn queue_how_label(item: &QueueItem, self_id: &str) -> String {
    let mine = item.by == self_id && !self_id.is_empty();
    let who = if mine {
        "you"
    } else if item.by_name.is_empty() {
        "who added it"
    } else {
        item.by_name.as_str()
    };
    match item.how {
        QueueHow::Through => format!("through {who}"),
        QueueHow::File => {
            if mine {
                "your file".to_owned()
            } else {
                format!("{who}'s file")
            }
        }
        QueueHow::Server => "server fetches".to_owned(),
        QueueHow::Direct => "everyone fetches".to_owned(),
        QueueHow::Jellyfin => "Jellyfin".to_owned(),
    }
}

pub(crate) fn queue_clock(secs: f64) -> String {
    if secs <= 0.0 {
        String::new()
    } else {
        fmt_time(secs)
    }
}

/// The queue item thumb: its `/i/` art by hash when landed
/// (wide 16:9, cover-fit), else the blank thumb + how icon
/// (Dart `_blank`/`howIcon`, queue_ui.dart).
pub(crate) fn blank_thumb(s: &State, item: &QueueItem, width: f32, radius: f32) -> El {
    queue_thumb(s, item, width, radius, "queue")
}

fn queue_thumb(s: &State, item: &QueueItem, width: f32, radius: f32, key: &str) -> El {
    let glyph = match item.how {
        QueueHow::Through => glyphs::LINK,
        QueueHow::Server => glyphs::SERVER,
        QueueHow::Direct => glyphs::USERS,
        QueueHow::Jellyfin => glyphs::LIBRARY,
        QueueHow::File => glyphs::FILE_VIDEO,
    };
    let mut thumb = el().key(format!("{key}-thumb-{}", item.id))
        .size(width, width * 9.0 / 16.0)
        .radius(radius)
        .clip_rounded(radius)
        .fill(Color::srgba(0xFFFFFF1F))
        .center()
        .a11y_hidden()
        .child(icon_text(
            glyph,
            (width / 4.0).clamp(12.0, 32.0),
            Color::srgba(0xFFFFFF61),
        ));
    if !item.thumb.is_empty() {
        if let Some(image) = s.art_image(&item.thumb) {
            thumb = thumb.child(fade_in_image(
                image,
                format!("{key}-thumb-img-{}", item.id),
                SurfaceFit::Fill,
            ));
        }
    }
    thumb
}

/// The meta line under a queue item's title (Dart `_MetaLine`
/// wrap form, minus the adder's avatar).
pub(crate) fn meta_line(item: &QueueItem, self_id: &str, font_size: f32) -> El {
    let style = TextStyle::new(font_size, 400.0);
    let dim = Color::srgba(0xFFFFFF8C);
    let mine = item.by == self_id && !self_id.is_empty();
    let name = if mine {
        "you"
    } else if item.by_name.is_empty() {
        "?"
    } else {
        item.by_name.as_str()
    };
    let mut parts: Vec<String> = Vec::new();
    let dur = queue_clock(item.duration);
    if !dur.is_empty() {
        parts.push(dur);
    }
    parts.push(format!("added by {name}"));
    parts.push(queue_how_label(item, self_id));
    let _ = style;
    text(parts.join("  ·  "))
        .font(TextStyle::new(font_size, 400.0))
        .color(dim)
        .wrap()
        .a11y_hidden()
}

/// The cover image by priority (Dart `ArtCover`): the media's art
/// hash from `/i/` (poster), then a local file's cached thumbnail
/// (local-only playback). None → the film-icon placeholder; never
/// an episode still or other fallback picture.
fn cover_image(s: &State) -> Option<rune::Image> {
    if let Some(now) = s.now_playing() {
        if !now.poster_hash.is_empty() {
            if let Some(image) = s.art_image(&now.poster_hash) {
                return Some(image.clone());
            }
        }
    }
    if let Some(local) = &s.local_play {
        if let Some(image) = s.thumb_image(&local.path) {
            return Some(image.clone());
        }
    }
    None
}

/// The now-playing cover (Dart `ArtCover`): art when it has
/// arrived, else the quiet placeholder tile with a film icon.
fn cover_el(s: &State, w: f32, h: f32, radius: f32, key_base: &str) -> El {
    let image = cover_image(s);
    let mut cover = el().key(key_base.to_owned())
        .size(w, h)
        .radius(radius)
        .clip_rounded(radius)
        .fill(Color::srgba(0x2A2D35FF))
        .center()
        .child(
            icon_text(glyphs::FILM, w * 0.45, Color::srgba(0xFFFFFF61))
                .key(format!("{key_base}-placeholder")),
        );
    if let Some(image) = image {
        let img = el().key(format!("{key_base}-img"))
            .w_full()
            .h_full()
            .pixels_fit(image.pixels(), SurfaceFit::Fill)
            .a11y_hidden();
        cover = cover.child(fade_in_layer(
            image_fade_key(format!("{key_base}-img"), &image),
            img,
        ));
    }
    cover.border(0.5, Color::srgba(0xFFFFFF1F))
}

fn wants_play(s: &State) -> bool {
    if s.sync.is_some() {
        s.sync
            .as_ref()
            .and_then(|side| side.coord.last_state())
            .is_some_and(|state| state.wants_play())
    } else {
        !s.paused
    }
}

/// Dart `controlTooltip(BarControl.playPause, s)` (controls_layout.dart:228-232):
/// the play/pause button's tooltip follows the play state, not the icon alone.
pub(crate) fn play_tooltip(s: &State) -> &'static str {
    let alone = s.sync.as_ref().map(|side| side.coord.is_alone()).unwrap_or(true);
    match s.sync.as_ref().and_then(|side| side.coord.last_state()) {
        Some(state) => match state.transport.as_str() {
            "playing" => "Pause for everyone (Space)",
            "finished" => "Play (Space)",
            _ if state.wants_play() => "Waiting for the others; pause for everyone (Space)",
            _ if alone => "Play (Space)",
            _ => "Play for everyone (Space)",
        },
        None => {
            if s.local_play.is_some() && !s.paused {
                "Pause for everyone (Space)"
            } else if alone {
                "Play (Space)"
            } else {
                "Play for everyone (Space)"
            }
        }
    }
}

// Like Flutter WindowButtons, these leave keyboard focus on the player.
// Rune runs the usual on_close cleanup for close_window.
fn fullscreen_buttons() -> El {
    let button = |key: &'static str, label: &'static str, icon: El, action: fn(&mut State, &mut Tx)| {
        el().key(key).role("button").label(label).help(label)
            .size(40., 32.).radius(8.).center()
            .cursor(rune::Cursor::Pointer)
            .hover_fill(if key == "window-close" { Color::srgba(0xF4433670) } else { ix::MIN_HOVER })
            .on_press(action)
            .child(icon)
    };
    row().key("fullscreen-window-buttons").ml(8.).items_center()
        .child(button("window-minimize", "Minimize", el().size(12., 1.5).fill(WHITE),
            |_, tx| tx.minimize()))
        .child(button("window-restore", "Restore", icon_text(glyphs::COPY, 15., WHITE),
            |s, _| s.exit_fullscreen()))
        .child(button("window-close", "Close", icon_text(glyphs::CLOSE, 15., WHITE),
            |_, tx| tx.close_window()))
}

fn top_bar(s: &State, dark: bool, vw: f32) -> El {
    let standard = s.standard_controls();
    let now = s.now_playing();
    let mut left = row().grow(1.0).min_w(0.0).items_center();
    if let Some(now) = &now {
        // Dart `ArtCover(..., wide: thumbnail)`: a web thumbnail
        // shows wide (16:9) at the same height.
        let cover_h = if standard { 60.0 } else { 48.0 };
        let cover_w = cover_h * if now.thumbnail { 16.0 / 9.0 } else { 2.0 / 3.0 };
        let mut content = row().items_center()
            .child(cover_el(s, cover_w, cover_h, 4.0, "now-playing-cover"))
            .child(el().w(12.0));
        let mut texts = col().min_w(0.0).gap(1.0);
        texts = texts.child(
            text(now.title.clone())
                .key("now-playing-title")
                .truncate()
                .font(TextStyle::new(16.0, 700.0))
                .color(WHITE)
                .min_w(0.0),
        );
        if let Some(ep) = &now.episode {
            texts = texts.child(
                text(ep.clone())
                    .key("now-playing-episode")
                    .truncate()
                    .font(TextStyle::new(13.0, 400.0))
                    .color(dim())
                    .min_w(0.0),
            );
        }
        content = content.child(texts)
            .on_secondary_press(|s: &mut State, p, _tx: &mut Tx| {
                s.open_now_playing_menu_at(p.x, p.y);
            });
        left = left.child(el().key("now-playing-area").min_w(0.0).child(content));
    }
    let mut bar = row()
        .key(if standard { "standard-top" } else { "minimal-top" })
        .w_full()
        .h(72.0)
        .px(16.0)
        .pr(10.0)
        .items_center()
        .child(left);

    if s.sync.is_some() && (!s.fullscreen || vw >= 580.) {
        bar = bar.child(up_next_chip(s, dark));
    }
    // ⋯ (controls-more): a three-dot label (the icon font subset has
    // no ellipsis glyph; flagged).
    bar = bar.child(min_button(
        "controls-more",
        None,
        Some("•••".to_owned()),
        "Video and session",
        "Video and session".to_owned(),
        None,
        false,
        true,
        dark,
        |s: &mut State, _tx: &mut Tx| {
            s.more_menu_open = !s.more_menu_open;
            s.track_menu = None;
            s.chapters_menu_open = false;
        },
    ));
    let fullscreen = s.fullscreen;
    let collapse_tip = if fullscreen {
        "Exit fullscreen (Esc)"
    } else {
        "Back to the library (keeps playing)"
    };
    bar = bar.child(min_button(
        if standard { "standard-collapse" } else { "minimal-collapse" },
        Some(if fullscreen { glyphs::MINIMIZE } else { glyphs::MAXIMIZE }),
        None,
        collapse_tip,
        collapse_tip.to_owned(),
        None,
        false,
        true,
        dark,
        |s: &mut State, _tx: &mut Tx| {
            if s.fullscreen {
                s.exit_fullscreen();
            } else {
                s.collapse_player();
            }
        },
    ));
    if fullscreen {
        bar = bar.child(fullscreen_buttons());
    }
    el().key(if standard { "standard-top-grad" } else { "minimal-top-grad" })
        .w_full()
        .h(96.0)
        .linear_gradient(
            std::f32::consts::PI,
            [(0.0, Color::BLACK.alpha(0.6)), (1.0, Color::TRANSPARENT)],
        )
        .child(bar)
}

/// The NEXT chip (Dart `UpNextButton`, minimal look): the head
/// item's thumb + kicker/title, a +n count, ⏭ to play it now; the
/// label opens the queue panel. Gone with nothing queued/continuing.
fn up_next_chip(s: &State, dark: bool) -> El {
    let Some(state) = s.sync.as_ref().and_then(|side| side.coord.last_state()) else {
        return el().key("up-next-chip-empty").size(0.0, 0.0);
    };
    let items: Vec<&QueueItem> = state.queue.iter().filter(|q| !q.auto).collect();
    let auto = state.queue.iter().find(|q| q.auto);
    let open = s.queue_panel_open;
    let Some(head) = items.first().copied().or(auto) else {
        return el().key("up-next-chip-empty").size(0.0, 0.0);
    };
    let queued = !items.is_empty();
    let more = items.len().saturating_sub(1);
    let kicker = if queued {
        "UP NEXT".to_owned()
    } else if head.sub.is_empty() {
        "NEXT".to_owned()
    } else {
        format!("NEXT  ·  {}", head.sub)
    };
    let up_next_tip = format!("Up next: {}", head.title);
    let label = el().key("up-next-button")
        .role("button")
        .label(up_next_tip)
        .on_hover_change(|s: &mut State, inside, tx| s.hover_up_next(inside, tx))
        .focusable(true)
        .h(46.0)
        .pl(7.0)
        .pr(6.0)
        .radius(14.0)
        .fill(if open {
            ix::MIN_HOVER
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(ix::MIN_HOVER)
        .hover_motion(
            rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
            rune::Curve::tween(0.15, rune::Easing::EASE_OUT),
        )
        .press(ix::PRESS)
        .press_motion(ix::press_down(), ix::press_up())
        .cursor(rune::Cursor::Pointer)
        .items_center()
        .on_press(toggle_up_next)
        .child(row()
            .items_center()
            .child(blank_thumb(s, head, 56.9, 6.0))
            .child(el().w(10.0))
            .child(col()
                .min_w(0.0)
                .child(
                    text(kicker)
                        .font(TextStyle::new(10.0, 600.0))
                        .color(dim())
                        .min_w(0.0),
                )
                .child(
                    text(head.title.clone())
                        .font(TextStyle::new(13.0, 500.0))
                        .color(if queued { WHITE } else { WHITE.alpha(0.85) })
                        .min_w(0.0),
                ))
            .child(if more > 0 {
                el().ml(8.0)
                    .px(6.0)
                    .py(1.0)
                    .radius(999.0)
                    .fill(Color::srgba(0xFFFFFF1F))
                    .a11y_hidden()
                    .child(text(format!("+{more}")).font(TextStyle::new(11.0, 400.0)).color(dim()))
            } else {
                el().size(0.0, 0.0)
            })
            .child(el().w(2.0)));
    let play_tip = format!("Play {} now  (> or Shift+N)", head.title);
    let play = min_button(
        "up-next-play",
        Some(glyphs::SKIP_FORWARD),
        None,
        &play_tip,
        play_tip.clone(),
        None,
        false,
        true,
        dark,
        |s: &mut State, _tx: &mut Tx| {
            let now = crate::sync::now_ms();
            if let Some(side) = &mut s.sync {
                let msgs = side.coord.queue_skip(now);
                s.send_msgs(msgs);
            }
        },
    );
    row().key("up-next-chip")
        .mr(8.0)
        .items_center()
        .child(label)
        .child(play)
}

fn toggle_up_next(s: &mut State) {
    s.queue_preview = Default::default();
    if s.queue_panel_open {
        s.close_queue_panel();
    } else {
        s.queue_panel_open = true;
    }
    s.more_menu_open = false;
    s.track_menu = None;
    s.chapters_menu_open = false;
}

fn up_next_preview(s: &State, vw: f32, vh: f32) -> Option<El> {
    use crate::state::preload::Readiness;
    if !s.queue_preview.visible || s.any_overlay_open() { return None; }
    let side = s.sync.as_ref()?;
    let room = side.coord.last_state()?;
    let head = room.queue.first()?;
    let self_id = side.coord.own_member_id();
    let count = room.queue.iter().filter(|q| !q.auto).count();
    let kicker = match count {
        0 => "CONTINUES WITH".to_owned(),
        1 => "UP NEXT".to_owned(),
        n => format!("UP NEXT  ·  {} MORE AFTER IT", n - 1),
    };
    let (status, tint) = match s.queue_preview.readiness {
        Some(Readiness::Opening) => ("Getting ready…".to_owned(), dim()),
        Some(Readiness::Ready) => ("Ready to play".to_owned(), Color::srgba(0x69F0AEFF)),
        Some(Readiness::Failed) => ("Couldn't get it ready".to_owned(), Color::srgba(0xFF8A80FF)),
        None => {
            let performer = starsync_core::whats_next::queue_performer(
                &head.performer_input(), &room.members, &[],
            );
            let note = room.members.iter()
                .find(|m| m.id != self_id && Some(&m.id) == performer.id.as_ref())
                .map(|m| format!("{} puts it up", m.name))
                .unwrap_or_default();
            (note, dim())
        }
    };
    let width = 320_f32.min((vw - 16.).max(96.));
    let small = TextStyle::new(12., 400.);
    let mut card = col().key("up-next-preview")
        .anchored("up-next-chip", rune::Side::Bottom, rune::Align::End, 8.)
        .w(width).padding(12.).radius(12.)
        .backdrop_blur(rune::BackdropBlur::new(16.))
        .fill(Color::srgba(0x18181CED)).border(0.5, border_color())
        .cursor(rune::Cursor::Pointer)
        .on_hover_change(|s: &mut State, inside, tx| s.hover_up_next(inside, tx))
        .on_press(toggle_up_next);
    if vh >= 440. {
        card = card.child(queue_thumb(s, head, width - 24., 8., "preview")).child(el().h(10.));
    }
    card = card
        .child(text(kicker).font(TextStyle::new(11., 600.)).color(dim()))
        .child(el().h(3.))
        .child(text(head.title.clone()).w_full().wrap().max_lines(2)
            .font(TextStyle::new(15., 600.)).color(WHITE));
    if !head.sub.is_empty() {
        card = card.child(text(head.sub.clone()).font(small).color(dim()).w_full().max_lines(1));
    }
    Some(card.child(el().h(6.))
        .child(meta_line(head, self_id, 12.).w_full().max_lines(2))
        .child(el().h(10.))
        .child(row().items_center().gap(6.).w_full()
            .child(text(status).grow(1.).min_w(0.).max_lines(1).font(small).color(tint))
            .child(text("Play now").font(small).color(dim()))
            .child(el().px(5.).py(1.).radius(4.).border(0.5, border_color())
                .fill(WHITE.alpha(0.08)).child(text(">").font(small).color(WHITE)))))
}

fn track_count(s: &State, kind: mpv_session::TrackKind) -> i64 {
    s.tracks.iter().filter(|t| t.ty == kind).count() as i64
}

fn bottom_buttons(s: &State, dark: bool, width: f32) -> El {
    let playing = wants_play(s);
    let play_tip = play_tooltip(s).to_owned();
    // Controls size (live): bar buttons, capsule padding and the
    // band heights scale (Dart ControlsSize.scale).
    let standard = s.standard_controls();
    let (ui_scale, slider) = if standard {
        standard::metrics(s, width)
    } else {
        (s.settings.controls_size.scale(), true)
    };
    let hidden = |c: starsync_core::settings_schema::OptionalControl| {
        s.settings.hidden_controls.contains(&c)
    };
    let mut left_children: Vec<El> = Vec::new();
    // Play/pause, accent-filled with 4 px breathing room (Dart).
    left_children.push(
        el().pr(4.0).child(control_button(standard,
            "play-toggle",
            Some(if playing { glyphs::PAUSE } else { glyphs::PLAY }),
            None,
            if playing { "Pause for everyone (Space)" } else { "Play for everyone (Space)" },
            play_tip,
            None,
            true,
            true,
            dark,
            ui_scale,
            |s: &mut State, _tx: &mut Tx| s.toggle_play_group(),
        )),
    );
    if let Some(prev_label) = s.previous_label() {
        let prev_tip = format!("Previous: {prev_label}  (< or Shift+P)");
        left_children.push(control_button(standard,
            "control-previous",
            Some(glyphs::SKIP_BACK),
            None,
            &format!("Previous: {prev_label}"),
            prev_tip,
            None,
            false,
            true,
            dark,
            ui_scale,
            |s: &mut State, _tx: &mut Tx| {
                s.play_previous();
            },
        ));
    }
    if let Some((label, up_next)) = s.next_label() {
        let next_tip = format!(
            "{}: {label}  (> or Shift+N)",
            if up_next { "Up next" } else { "Next" }
        );
        left_children.push(control_button(standard,
            "control-next",
            Some(glyphs::SKIP_FORWARD),
            None,
            &format!("Next: {label}"),
            next_tip,
            None,
            false,
            true,
            dark,
            ui_scale,
            |s: &mut State, _tx: &mut Tx| {
                s.play_next();
            },
        ));
    }
    let chapters = s.marked_chapters();
    // Live: no chapter buttons (Dart barControls gates them `!live`).
    // Hidden by the user's bar-button choices: they live in the ⋯.
    if !chapters.is_empty()
        && !s.is_live()
        && !hidden(starsync_core::settings_schema::OptionalControl::Chapters)
    {
        left_children.push(control_button(standard,
            "control-chapter-previous",
            Some(glyphs::CHEVRON_LEFT),
            None,
            "Previous chapter (PgDn)",
            "Previous chapter (PgDn)".to_owned(),
            None,
            false,
            true,
            dark,
            ui_scale,
            |s: &mut State, tx: &mut Tx| {
                let scale = tx.scale();
                s.step_chapter(-1, scale);
            },
        ));
        left_children.push(control_button(standard,
            "control-chapter-next",
            Some(glyphs::CHEVRON_RIGHT),
            None,
            "Next chapter (PgUp)",
            "Next chapter (PgUp)".to_owned(),
            None,
            false,
            true,
            dark,
            ui_scale,
            |s: &mut State, tx: &mut Tx| {
                let scale = tx.scale();
                s.step_chapter(1, scale);
            },
        ));
    }
    // Volume: icon (mute toggle) + slider.
    left_children.push(control_button(standard,
        "volume-icon",
        Some(if s.muted || s.volume <= 0.0 {
            glyphs::VOLUME_OFF
        } else {
            glyphs::VOLUME_ON
        }),
        None,
        "Volume (M mutes, scroll, ↑ / ↓)",
        format!("Volume {} %  (M mutes, scroll, ↑ / ↓)", s.volume.round() as i64),
        None,
        false,
        true,
        dark,
        ui_scale,
        |s: &mut State, _tx: &mut Tx| toggle_mute(s),
    ));
    if slider {
        left_children.push(
            el().px(2.0).items_center().child(volume_bar(s, &crate::view::theme(dark), dark, 72.0, "volume-bar")),
        );
    }
    if standard {
        left_children.push(standard::clock(s, ui_scale));
    }
    if s.behind_live() {
        left_children.push(el().pl(2.0).child(control_button(standard,
            "control-go-live",
            Some(glyphs::SKIP_FORWARD),
            Some("Go live".to_owned()),
            "Everyone back to live",
            "Everyone back to live".to_owned(),
            None,
            false,
            true,
            dark,
            ui_scale,
            |s: &mut State, tx: &mut Tx| {
                let scale = tx.scale();
                s.go_live_now(scale);
            },
        )));
    }

    let mut right_children: Vec<El> = Vec::new();
    if !hidden(starsync_core::settings_schema::OptionalControl::Subtitles) {
    right_children.push(control_button(standard,
        "control-subtitles",
        Some(glyphs::CAPTIONS),
        None,
        "Subtitles",
        "Subtitles".to_owned(),
        Some(track_count(s, mpv_session::TrackKind::Sub)),
        false,
        true,
        dark,
        ui_scale,
        |s: &mut State, _tx: &mut Tx| {
            s.track_menu = Some(mpv_session::TrackKind::Sub);
            s.more_menu_open = false;
            s.chapters_menu_open = false;
        },
    ));
    }
    if !hidden(starsync_core::settings_schema::OptionalControl::Audio) {
    right_children.push(control_button(standard,
        "control-audio",
        Some(glyphs::AUDIO),
        None,
        "Audio",
        "Audio".to_owned(),
        Some(track_count(s, mpv_session::TrackKind::Audio)),
        false,
        true,
        dark,
        ui_scale,
        |s: &mut State, _tx: &mut Tx| {
            s.track_menu = Some(mpv_session::TrackKind::Audio);
            s.more_menu_open = false;
            s.chapters_menu_open = false;
        },
    ));
    }
    right_children.push(control_button(standard,
        "control-settings",
        Some(glyphs::SETTINGS),
        None,
        "Player settings",
        "Player settings".to_owned(),
        None,
        false,
        true,
        dark,
        ui_scale,
        |s: &mut State, _tx: &mut Tx| {
            s.player_panel_open = !s.player_panel_open;
        },
    ));
    if s.sync.is_some() && !hidden(starsync_core::settings_schema::OptionalControl::Chat) {
        let unread = s.unread_chat() as i64;
        right_children.push(control_button(standard,
            "chat-toggle",
            Some(glyphs::MESSAGE),
            None,
            "Chat & activity (Tab)",
            "Chat & activity (Tab)".to_owned(),
            (unread > 0).then_some(unread),
            false,
            true,
            dark,
            ui_scale,
            |s: &mut State, _tx: &mut Tx| s.toggle_chat(),
        ));
    }
    right_children.push(control_button(standard,
        "fullscreen-toggle",
        Some(if s.fullscreen {
            glyphs::MINIMIZE
        } else {
            glyphs::MAXIMIZE
        }),
        None,
        if s.fullscreen {
            "Exit fullscreen (F, Esc)"
        } else {
            "Fullscreen (F)"
        },
        if s.fullscreen {
            "Exit fullscreen (F, Esc)"
        } else {
            "Fullscreen (F)"
        }
        .to_owned(),
        None,
        false,
        true,
        dark,
        ui_scale,
        |s: &mut State, _tx: &mut Tx| {
            s.toggle_fullscreen();
        },
    ));

    if standard {
        return standard::buttons(left_children, right_children, s.settings.controls_size.scale());
    }

    row().key("minimal-buttons")
        .w_full()
        .px(12.0)
        .gap(8.0)
        .items_center()
        .child(capsule(left_children, ui_scale))
        .child(el().grow(1.0))
        .child(capsule(right_children, ui_scale))
}

/// One stripe segment of the timeline canvas, clipped to
/// `[ax, bx] x [0, h]` (the 45° uncached stripes).
fn stripe_segment(x0: f32, h: f32, ax: f32, bx: f32) -> Option<([f32; 2], [f32; 2])> {
    if h <= 0.0 {
        return None;
    }
    // Line from (x0, h) to (x0 + h, 0): param t in [0, 1].
    let lo = ((ax - x0) / h).max(0.0);
    let hi = ((bx - x0) / h).min(1.0);
    if hi <= lo {
        return None;
    }
    Some((
        [x0 + h * lo, h - h * lo],
        [x0 + h * hi, h - h * hi],
    ))
}

// One complete diagonal in a 7×5 tile. The extra row above and below
// the 3pt line retains antialiasing at the butt caps. Match Rune's WGSL
// segment() coverage at device pixel centres, then tint in the renderer.
fn stripe_pixels(scale: u32, device_scale: f32) -> rune::Pixels {
    let mut rgba = Vec::with_capacity((140 * scale * scale) as usize);
    let k = scale as f32;
    for y in 0..5 * scale {
        for x in 0..7 * scale {
            // Segment from (2,4) to (5,1), centred at (3.5,2.5).
            let x = x as f32 + 0.5 - 3.5 * k;
            let y = y as f32 + 0.5 - 2.5 * k;
            let diag = std::f32::consts::FRAC_1_SQRT_2;
            let along = ((x - y).abs() - 3.0 * k) * diag;
            let across = (x + y).abs() * diag - 0.75 * k;
            let distance = along.max(across).min(0.0) + along.max(0.0).hypot(across.max(0.0));
            let alpha = ((0.5 - distance * device_scale / k).clamp(0.0, 1.0) * 255.0).round() as u8;
            rgba.extend_from_slice(&[255, 255, 255, alpha]);
        }
    }
    rune::Pixels::from_rgba(7 * scale, 5 * scale, rgba)
}

/// Align full tiles with the global 7pt grid, leaving clipped diagonals
/// to the vector renderer. Short runs don't justify another image layer.
fn stripe_tiles(w: f32, (from, to): (f32, f32)) -> Option<(f32, f32)> {
    let left = (((from * w).floor() + 5.0) / 7.0).ceil() * 7.0 - 5.0;
    let right = (((to * w).ceil() + 5.0) / 7.0).floor() * 7.0 - 5.0;
    (right - left >= 8.0 * 7.0).then_some((left, right))
}

// On a fractional grid each repetition may have a different device
// pixel phase. Sample a fine mask without mip filtering so antialiasing
// stays one device pixel wide. Keep only the current fractional scale.
const MASK_DENSITY: u32 = 32;

fn stripe_mask(scale: f32, aligned: bool) -> rune::Pixels {
    use std::sync::{Mutex, OnceLock};
    static ONE: OnceLock<rune::Pixels> = OnceLock::new();
    static TWO: OnceLock<rune::Pixels> = OnceLock::new();
    static FINE: Mutex<Option<(f32, rune::Pixels)>> = Mutex::new(None);
    if aligned && scale == 1.0 {
        return ONE.get_or_init(|| stripe_pixels(1, 1.0)).clone();
    }
    if aligned && scale == 2.0 {
        return TWO.get_or_init(|| stripe_pixels(2, 2.0)).clone();
    }
    let mut mask = FINE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((previous, pixels)) = &*mask {
        if *previous == scale {
            return pixels.clone();
        }
    }
    let pixels = stripe_pixels(MASK_DENSITY, scale);
    *mask = Some((scale, pixels.clone()));
    pixels
}

#[test]
fn collapsed_stripe_fractional_origins_preserve_device_coverage() {
    for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0, 2.625, 3.0] {
        let (width, height, bytes) = stripe_mask(scale, false).to_rgba().unwrap();
        for phase in [0.0, 0.17, 0.5, 0.93] {
            for i in 0..(5.0 * scale).ceil() as u32 {
                for j in 0..(42.0 * scale).ceil() as u32 {
                    let x = ((j as f32 + phase) / scale) % 7.0;
                    let y = (i as f32 + phase) / scale;
                    if y >= 5.0 { continue; }
                    let u = (x * width as f32 / 7.0).floor() as u32;
                    let v = (y * height as f32 / 5.0).floor() as u32;
                    let alpha = bytes[((v * width + u) * 4 + 3) as usize] as f32 / 255.0;
                    let along = ((x - y - 1.0).abs() - 3.0) * std::f32::consts::FRAC_1_SQRT_2;
                    let across = (x + y - 6.0).abs() * std::f32::consts::FRAC_1_SQRT_2 - 0.75;
                    let d = along.max(across).min(0.0) + along.max(0.0).hypot(across.max(0.0));
                    let expected = (0.5 - d * scale).clamp(0.0, 1.0);
                    // At most half a texel per axis plus 8-bit rounding.
                    assert!((alpha - expected).abs() <= scale * 0.708 / MASK_DENSITY as f32 + 0.002);
                }
            }
        }
    }
}

#[test]
fn collapsed_stripe_coverage_matches_device_space_butt_caps() {
    for scale in [1, 2] {
        let (width, height, bytes) = stripe_pixels(scale, scale as f32).to_rgba().unwrap();
        let k = scale as f32;
        let len = (3.0 * k).hypot(3.0 * k);
        for y in 0..height {
            for x in 0..width {
                let dx = x as f32 + 0.5 - 2.0 * k;
                let dy = y as f32 + 0.5 - 4.0 * k;
                let along = (dx - dy) * (3.0 * k / len);
                let across = (dx + dy).abs() * (3.0 * k / len);
                let qx = (-along).max(along - len);
                let qy = across - 0.75 * k;
                let d = qx.max(qy).min(0.0) + qx.max(0.0).hypot(qy.max(0.0));
                let expected = (0.5 - d).clamp(0.0, 1.0);
                let alpha = bytes[((y * width + x) * 4 + 3) as usize] as f32 / 255.0;
                assert!((alpha - expected).abs() <= 0.5 / 255.0 + 1e-6);
            }
        }
    }
}

#[test]
fn collapsed_stripe_tiles_preserve_grid_and_clipped_edges() {
    for width in [1920, 3840] {
        for start in 0..width {
            let w = width as f32;
            let fraction = start as f32 / w;
            let Some((left, right)) = stripe_tiles(w, (fraction, 1.0)) else { continue };
            let ax = (fraction * w).floor();
            assert!(left >= ax && right <= w);
            assert_eq!((left + 5.0) % 7.0, 0.0);
            assert_eq!((right - left) % 7.0, 0.0);
            assert!(left - ax < 7.0 && w - right < 7.0);
            let c = left + 2.0;
            assert_eq!(stripe_segment(c, 3.0, ax, w), Some(([c, 3.0], [c + 3.0, 0.0])));
        }
    }
    assert_eq!(stripe_tiles(3840.0, (0.0, 1.0)), Some((2.0, 3838.0)));
    assert!(stripe_tiles(48.0, (0.0, 1.0)).is_none());
    let runs = [(0.0, 0.4), (0.6, 1.0)].map(|span| stripe_tiles(1920.5, span).unwrap());
    assert!(runs[0].1 <= 769.0 && runs[1].0 >= 1152.0);
    assert!(runs.iter().all(|&(l, r)| r - l > 750.0));
}

fn circle_points(cx: f32, cy: f32, r: f32) -> Vec<[f32; 2]> {
    (0..16)
        .map(|i| {
            let a = i as f32 * std::f32::consts::TAU / 16.0;
            [cx + r * a.cos(), cy + r * a.sin()]
        })
        .collect()
}

/// What the timeline band draws (Dart `MinimalTimeline`'s inputs):
/// the position/duration in band coordinates (player time for VOD,
/// seconds from the window's start for live), the cache ahead's end,
/// mpv's cached ranges, chapter marks as fractions, and whether the
/// band is blank (live with the controls hidden: Dart fades it out
/// entirely, reserving its height).
struct BarModel {
    position: f64,
    duration: f64,
    buffered_end: f64,
    cached: starsync_core::CachedRanges,
    chapter_fracs: Vec<f32>,
    blank: bool,
}

/// The timeline band/collapsed line (Dart `MinimalTimelinePainter`):
/// band fill, played tint, stripes over the uncached part, chapter
/// cuts + dots, the white position line. Times are Els over it.
fn timeline_canvas(s: &State, expanded: bool, accent: Color, model: BarModel) -> El {
    if model.blank {
        return el().w_full().h_full().a11y_hidden();
    }
    let duration = model.duration;
    let position = model.position;
    let frac = if duration > 0.0 {
        (position / duration).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let spans = starsync_core::cached_spans(&model.cached, position, model.buffered_end, duration);
    let uncached: Vec<(f32, f32)> = if duration > 0.0 {
        starsync_core::uncached_spans(&spans, duration)
            .iter()
            .map(|&(a, b)| ((a / duration) as f32, (b / duration) as f32))
            .collect()
    } else {
        Vec::new()
    };
    let chapter_fracs = model.chapter_fracs;
    // Dart MinimalTimeline keeps the hover cursor/tip while dragging;
    // only the chapter-dot enlargement waits for not-dragging
    // (`_hoveredChapter` returns null while `_dragging`).
    let hover_fraction = if expanded { s.timeline_hover } else { None };
    let dragging = s.scrub_pos.is_some() || s.live_scrub.is_some();
    // The band's height animates between the 3 pt line and the 36 pt
    // band; read visibility from the current height so stripes, dots
    // and the position line fade/move with the resize instead of
    // switching sharply when `expanded` flips.
    let full_band_h = 36.0 * s.settings.controls_size.scale();
    // Tile each gap independently. Coordinates are local to the seek
    // bar, including when a side panel reduces the available width.
    let layout = rune::memo::layout("seek-bar");
    let mut runs = Vec::new();
    if !expanded && layout.is_some_and(|[_, _, w, h]| w == s.seek_width && h == 3.0) {
        for (index, &span) in uncached.iter().enumerate() {
            if let Some((left, right)) = stripe_tiles(s.seek_width, span) {
                runs.push((index, left, right));
            }
        }
    }
    let mut band = None;
    let lw = 2.0;
    let line_at = move |w: f32| (w * frac).clamp(lw / 2.0, (w - lw / 2.0).max(lw / 2.0));
    let base = move |shape: Shape, w: f32, h: f32| {
        shape.rect([0.0, 0.0, w, h], band_color())
            .rect([0.0, 0.0, line_at(w), h], accent.alpha(0.4))
    };
    if !runs.is_empty() {
        let aligned = layout.is_some_and(|[x, y, _, _]| x.fract() == 0.0 && y.fract() == 0.0);
        let pixels = stripe_mask(s.render_scale, aligned);
        // The parent handles the band collapse. Cache coverage must
        // move in lockstep with the clipped vector endpoints.
        let mut layer = canvas_with(move |[w, h], _| base(Shape::with_capacity(2), w, h))
            .w_full().h_full().a11y_hidden().instant_changes();
        for (i, &(_, left, right)) in runs.iter().enumerate() {
            let key = if i == 0 { "minimal-stripe-run".to_owned() } else { format!("minimal-stripe-run-{i}") };
            layer = layer.child(el().key(key).absolute(left, -1.0).size(right - left, 5.0)
                .pixels_tile(&pixels, [7.0, 5.0]).image_filter(rune::ImageFilter::Nearest)
                .pixels_tint(WHITE.alpha(0.34)).a11y_hidden());
        }
        band = Some(layer);
    }
    let marks = canvas_with(move |size, _scale| {
        let (w, h) = (size[0], size[1]);
        let visibility = if full_band_h > 3.0 {
            ((h - 3.0) / (full_band_h - 3.0)).clamp(0.0, 1.0)
        } else if expanded {
            1.0
        } else {
            0.0
        };
        let period = 7.0;
        let stripes = if !runs.is_empty() { 10 * uncached.len() } else {
            uncached.iter().map(|(a, b)| {
                (((b - a) * w + h) / period).ceil() as usize + 2
            }).sum::<usize>()
        };
        let mut shape = Shape::with_capacity(4 + stripes + 3 * chapter_fracs.len());
        if runs.is_empty() {
            shape = base(shape, w, h);
        }
        let line_x = line_at(w);
        // Stripes on one 7 px grid over the uncached parts.
        let stripe_alpha = 0.12 + 0.22 * (1.0 - visibility);
        let stripe_color = WHITE.alpha(stripe_alpha);
        let mut next = runs.iter().copied().peekable();
        for (index, &(from, to)) in uncached.iter().enumerate() {
            let tile = next.next_if(|&(i, _, _)| i == index);
            let ax = (w * from as f32).floor();
            let bx = (w * to as f32).ceil();
            if ax >= w || bx <= ax {
                continue;
            }
            let mut c = (ax / period).floor() * period - h;
            while c <= bx {
                if let Some((_, left, right)) = tile {
                    if c == left + 2.0 {
                        c = right + 2.0;
                        continue;
                    }
                }
                if let Some((a, b)) = stripe_segment(c, h, ax, bx) {
                    shape = shape.segment(a, b, 1.5, rune::LineCap::Butt, stripe_color);
                }
                c += period;
            }
        }
        // Chapter cuts, then dots on the top edge.
        for &f in &chapter_fracs {
            if f <= 0.0 {
                continue;
            }
            let cx = w * f;
            shape = shape.segment(
                [cx, 0.0],
                [cx, h],
                1.0,
                rune::LineCap::Butt,
                Color::BLACK.alpha(0.3),
            );
        }
        // The dot within reach (radius*2.5) of the hover point.
        let hovered_chapter: Option<usize> = if dragging {
            None
        } else {
            hover_fraction.and_then(|hf| {
                let mut best: Option<(usize, f32)> = None;
                for (i, &f) in chapter_fracs.iter().enumerate() {
                    let d = ((hf - f) * w).abs();
                    if d > 8.75 {
                        continue;
                    }
                    if best.is_none_or(|(_, bd)| d < bd) {
                        best = Some((i, d));
                    }
                }
                best.map(|(i, _)| i)
            })
        };
        if visibility > 0.0 {
            let r = 3.5 * visibility;
            for (i, &f) in chapter_fracs.iter().enumerate() {
                if f <= 0.0 || Some(i) == hovered_chapter {
                    continue;
                }
                let cx = w * f;
                shape = shape
                    .fill(circle_points(cx, 0.0, r + 1.0), Color::BLACK.alpha(0.7))
                    .fill(circle_points(cx, 0.0, r), WHITE.alpha(0.9));
            }
            if let Some(i) = hovered_chapter {
                if let Some(&f) = chapter_fracs.get(i) {
                    let cx = w * f;
                    shape = shape
                        .fill(circle_points(cx, 0.0, r * 1.7 + 1.0), Color::BLACK.alpha(0.7))
                        .fill(circle_points(cx, 0.0, r * 1.7), accent);
                }
            }
        }
        if visibility > 0.0 && duration > 0.0 {
            shape = shape.fill(
                vec![
                    [line_x - lw / 2.0, 0.0],
                    [line_x + lw / 2.0, 0.0],
                    [line_x + lw / 2.0, h],
                    [line_x - lw / 2.0, h],
                ],
                WHITE.alpha(visibility),
            );
        }
        if let Some(hf) = hover_fraction {
            if hovered_chapter.is_none() {
                let hx = w * hf;
                shape = shape.segment(
                    [hx, 0.0],
                    [hx, h],
                    1.0,
                    rune::LineCap::Butt,
                    WHITE.alpha(0.45),
                );
            }
        }
        shape
    })
    .w_full()
    .h_full()
    .a11y_hidden();
    match band {
        Some(layer) => layer.child(marks.absolute(0.0, 0.0)),
        None => marks,
    }
}

fn timeline(s: &State, dark: bool, expanded: bool) -> El {
    // Live: the same band over what everyone can rewind to, the live
    // edge at its right end, LIVE or how far behind it where the time
    // is (Dart minimal_controls.dart:150-172); without a window the
    // band only carries LIVE. On live the band keeps its full height
    // even hidden (faded out blank), as in Dart.
    let live = s.is_live();
    let bar = if live { s.live_bar() } else { None };
    let (position, duration, model) = if live {
        match &bar {
            Some(b) => {
                let position = s.live_scrub.unwrap_or(b.position);
                (
                    position,
                    b.length,
                    BarModel {
                        position,
                        duration: b.length,
                        buffered_end: b.position,
                        cached: b.cached.clone(),
                        chapter_fracs: Vec::new(),
                        blank: !expanded,
                    },
                )
            }
            None => (
                0.0,
                0.0,
                BarModel {
                    position: 0.0,
                    duration: 0.0,
                    buffered_end: 0.0,
                    cached: starsync_core::CachedRanges::default(),
                    chapter_fracs: Vec::new(),
                    blank: !expanded,
                },
            ),
        }
    } else {
        let duration = s.effective_duration();
        let position = s.display_position();
        let chapters = s.marked_chapters();
        let chapter_fracs: Vec<f32> = if duration > 0.0 {
            chapters.iter().map(|c| (c.start / duration) as f32).collect()
        } else {
            Vec::new()
        };
        (
            position,
            duration,
            BarModel {
                position,
                duration,
                buffered_end: position + s.buffered.max(0.0),
                cached: s.cached_ranges.clone(),
                chapter_fracs,
                blank: false,
            },
        )
    };
    let ui_scale = s.settings.controls_size.scale();
    let standard = s.standard_controls();
    let height = if standard { 28.0 * ui_scale } else if expanded || live { 36.0 * ui_scale } else { 3.0 };
    // Band-label box centring at this height (the 15px line box is
    // ~17.9pt): (36-17.9)/2 ≈ 9 at scale 1, as before.
    let label_y = ((height - 17.9) / 2.0).max(0.0);
    let band_key = if live {
        if bar.is_some() { "live-seek-bar" } else { "live-band" }
    } else {
        "seek-bar"
    };
    // The 36→3 collapse rides the layout track (Dart's 120 ms band
    // collapse, minimal_controls): same key, height/y change.
    let mut band = el().key(band_key)
        .transition_motion(ease_tween(0.12), ease_tween(0.12))
        // Dart timeline.dart:352: click cursor when there is a
        // duration to seek in; the frame's `none` when collapsed.
        .cursor(if !expanded {
            rune::Cursor::Hidden
        } else if duration > 0.0 {
            rune::Cursor::Pointer
        } else {
            rune::Cursor::Default
        })
        .role("slider")
        .label("Seek")
        .range_value(position, 0.0, duration.max(1e-6))
        .range_step(5.0)
        .a11y_value(format!("{} of {}", fmt_time(position), fmt_time(duration)))
        .focusable(true)
        .keyboard_focus_only()
        .w_full()
        .h(height)
        .on_layout(|s: &mut State, r: [f32; 4]| {
            s.seek_width = r[2];
        })
        .on_step(|s: &mut State, steps: i32, tx: &mut Tx| {
            s.keyboard_seek(f64::from(steps) * 5.0, tx.scale());
        })
        .on_set_value(|s: &mut State, value: f64, tx: &mut Tx| {
            if s.is_live() {
                if let Some(bar) = s.live_bar() {
                    s.seek_live_to(bar.stream_time(value), tx.scale());
                }
            } else {
                s.user_seek_to(value, tx.scale());
            }
        })
        .on_pointer_move_local(|s: &mut State, p: PointerEvent, tx: &mut Tx| {
            s.note_pointer(tx.clock(), p.window_x, p.window_y);
            if s.seek_width > 0.0 {
                s.timeline_hover = Some((p.x / s.seek_width).clamp(0.0, 1.0));
                tx.instant();
            }
        })
        // Dart timeline.dart:355-357 / seek_bar.dart:99-101: onExit
        // clears the hover (Minimal unless dragging; Standard always).
        .on_hover_change(|s: &mut State, inside: bool, _tx: &mut Tx| {
            if !inside
                && (s.standard_controls() || (s.scrub_pos.is_none() && s.live_scrub.is_none()))
            {
                s.timeline_hover = None;
            }
        })
        .on_drag(|s: &mut State, drag: &mut Drag, tx: &mut Tx| {
            let w = drag.w;
            if w <= 0.0 {
                return;
            }
            let standard = s.standard_controls();
            let scale = tx.scale();
            if s.is_live() {
                // The live band: a seek moves the local player at
                // once and the group debounced (Dart `seekLive` via
                // MinimalTimeline / ChapterSeekBar): Minimal sends on
                // down, both send on every move and on release; the
                // drag preview stays on the bar while dragging.
                // Without a window the band seeks nowhere.
                let Some(bar) = s.live_bar() else {
                    return;
                };
                let to_offset = |x: f32| f64::from((x / w).clamp(0.0, 1.0)) * bar.length;
                let send = |s: &mut State, offset: f64| {
                    if s.scrub_last_seek.is_some_and(|last| (last - offset).abs() < 1e-9) {
                        return;
                    }
                    s.scrub_last_seek = Some(offset);
                    s.scrub_live_to(bar.stream_time(offset), scale);
                    // `seek_live_to` clears the scrub preview
                    // (release path); keep it while dragging.
                    s.live_scrub = Some(offset);
                };
                match drag.phase {
                    Phase::Down => {
                        let offset = to_offset(drag.x);
                        s.seek_origin = s.live_seek_now_cached.unwrap_or_default();
                        s.scrub_last_seek = None;
                        s.live_scrub = Some(offset);
                        if !standard {
                            send(s, offset);
                        }
                    }
                    Phase::Move => {
                        let offset = to_offset(drag.x);
                        s.live_scrub = Some(offset);
                        s.timeline_hover = Some((drag.x / w).clamp(0.0, 1.0));
                        send(s, offset);
                        tx.instant();
                    }
                    Phase::Up => {
                        if drag.cancelled() {
                            s.live_scrub = None;
                        } else {
                            let offset = to_offset(drag.x);
                            let same = s
                                .scrub_last_seek
                                .is_some_and(|last| (last - offset).abs() < 1e-9);
                            if !same {
                                s.scrub_live_to(bar.stream_time(offset), scale);
                            }
                            s.live_seek_notice(Some(s.seek_origin), bar.stream_time(offset));
                            s.live_scrub = None;
                        }
                        s.scrub_last_seek = None;
                    }
                }
                return;
            }
            let duration = s.effective_duration().max(0.0);
            let to_time = |x: f32| f64::from((x / w).clamp(0.0, 1.0)) * duration;
            // Only a press that started a scrub owns the move and release.
            if matches!(drag.phase, Phase::Down) {
                s.scrub_pos = None;
                s.scrub_last_seek = None;
            } else if s.scrub_pos.is_none() {
                return;
            }
            // A press on a hovered chapter dot jumps to that chapter;
            // on the right-hand time it switches elapsed/remaining
            // (Dart's two press targets, timeline.dart:360-380).
            if !standard && matches!(drag.phase, Phase::Down) && duration > 0.0 {
                let chapters = s.marked_chapters();
                let mut jumped = false;
                for c in &chapters {
                    let cx = w * (c.start / duration) as f32;
                    let d = (cx - drag.x).hypot(drag.y);
                    if d <= 8.75 {
                        s.user_seek_to(c.start, scale);
                        jumped = true;
                        break;
                    }
                }
                if jumped {
                    return;
                }
                let right_text = if s.settings.time_remaining {
                    format!("-{}", fmt_time((duration - s.display_position()).max(0.0)))
                } else {
                    fmt_time(duration)
                };
                let zone = w - (right_text.chars().count() as f32 * 8.5 + 20.0);
                if drag.x >= zone.max(0.0) {
                    s.toggle_time_remaining();
                    return;
                }
            }
            let send = |s: &mut State, target: f64| {
                if s.scrub_last_seek.is_some_and(|last| (last - target).abs() < 1e-9) {
                    return;
                }
                s.scrub_last_seek = Some(target);
                s.scrub_to(target, scale);
            };
            match drag.phase {
                Phase::Down => {
                    s.seek_origin = s.position;
                    let target = to_time(drag.x);
                    s.scrub_pos = Some(target);
                    // Dart Standard ChapterSeekBar seeks on move/up;
                    // MinimalTimeline sends on down too.
                    if !standard {
                        send(s, target);
                    }
                }
                Phase::Move => {
                    let target = to_time(drag.x);
                    s.scrub_pos = Some(target);
                    s.timeline_hover = Some((drag.x / w).clamp(0.0, 1.0));
                    send(s, target);
                    tx.instant();
                }
                Phase::Up => {
                    let target = if drag.cancelled() {
                        None
                    } else {
                        Some(to_time(drag.x))
                    };
                    // Dart timeline.dart:394-395: releasing outside
                    // the band clears the hover tip.
                    if drag.x < 0.0 || drag.x > w {
                        s.timeline_hover = None;
                    }
                    s.scrub_pos = None;
                    if let Some(target) = target {
                        send(s, target);
                        s.local_seek_notice(s.seek_origin, target, crate::state::seek_notice::Kind::Absolute);
                    }
                    s.scrub_last_seek = None;
                }
            }
        })
        .child(if standard {
            standard::seek(s, primary(dark), model)
        } else {
            timeline_canvas(s, expanded, primary(dark), model)
        });

    if expanded && (duration > 0.0 || live) {
        let shown = if live {
            s.live_scrub.unwrap_or(position)
        } else {
            s.scrub_pos.unwrap_or(position)
        };
        let frac = if duration > 0.0 {
            (shown / duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        if live && !standard {
            // Right end: the red dot at live, then LIVE or how far
            // behind live (Dart liveTimeText + liveDotColor
            // 0xFFE53935). No elapsed left, no cache label.
            let behind = s.live_behind_cached;
            let mut right_row = row()
                .absolute(0.0, label_y)
                .w_full()
                .pr(12.0)
                .justify_end()
                .items_center();
            if behind < starsync_core::AT_LIVE_SECS {
                right_row = right_row.child(
                    el().key("live-dot")
                        .size(7.0, 7.0)
                        .radius(3.5)
                        .fill(Color::srgba(0xE53935FF))
                        .mr(7.0),
                );
            }
            right_row = right_row.child(
                text(starsync_core::live_time_text(behind))
                    .key("live-time")
                    .font(TextStyle::new(15.0, 500.0))
                    .color(WHITE),
            );
            band = band.child(right_row);
        } else if !standard {
            // Elapsed left, total/remaining right (15 px, white,
            // shadowed in Dart — Rune text has no shadow here,
            // flagged).
            // Band labels box-centred in the 36 pt band (Dart draws
            // them centred, height/2 − fs/2 at line-height 1; Rune's
            // 15 px line box is ~17.9 pt, so y=9 centres it).
            band = band.child(
                el().absolute(12.0, label_y)
                    .a11y_hidden()
                    .child(text(fmt_time(shown)).key("seek-elapsed").font(TextStyle::new(15.0, 500.0)).color(WHITE)),
            );
            let right = if s.settings.time_remaining {
                format!("-{}", fmt_time((duration - shown).max(0.0)))
            } else {
                fmt_time(duration)
            };
            band = band.child(
                row().absolute(0.0, label_y).w_full().pr(12.0).justify_end().a11y_hidden()
                    .child(text(right).key("seek-total").font(TextStyle::new(15.0, 500.0)).color(WHITE)),
            );
        }
        // The cache label by the position while under a minute ahead
        // (never on live: a live stream is never buffered to its end).
        let ahead = s.buffered.max(0.0);
        let cache_at_end = duration - (position + ahead) <= 0.5;
        if !standard && !live && ahead > 0.0 && ahead < 60.0 && !cache_at_end {
            let label = format!("{}s", ahead.round() as i64);
            // Clamped between the two time labels (approx. insets).
            let w = s.seek_width.max(1.0);
            let text_w = label.chars().count() as f32 * 7.0;
            let min_x = 12.0 + 6.0 + fmt_time(shown).chars().count() as f32 * 8.5;
            let max_x = w - 12.0 - 6.0 - text_w;
            let x = (w * frac + 6.0).clamp(min_x, max_x.max(min_x));
            band = band.child(
                el().absolute(x, ((height - 14.4) / 2.0).max(0.0))
                    .a11y_hidden()
                    .child(
                        text(label)
                            .font(TextStyle::new(12.0, 400.0))
                            .color(dim()),
                    ),
            );
        }
        // Hover tip (Dart MinimalTimeline `_HoverTip` / Standard
        // ChapterSeekBar `_HoverTip`): the chapter title row when
        // non-empty + the time row. Standard always shows the time
        // (behind-live text on live), clamped 60 px from the edges,
        // max 320; Minimal keeps its own glass style / 360 cap and
        // shows the title in place of the time when empty.
        if let Some(hf) = s.timeline_hover {
            let w = s.seek_width.max(1.0);
            let at = f64::from(hf) * duration;
            let chapter_title = if live {
                String::new()
            } else {
                s.marked_chapters()
                    .into_iter()
                    .rev()
                    .find(|c| c.start <= at)
                    .map(|c| c.title)
                    .unwrap_or_default()
            };
            let time_text = if live {
                starsync_core::live_time_text((duration - at).max(0.0))
            } else {
                fmt_time(at)
            };
            if standard {
                let has_title = !chapter_title.is_empty();
                let title_est = chapter_title.chars().count() as f32 * 6.8;
                let time_est = time_text.chars().count() as f32 * 5.8;
                let tip_w = (title_est.max(time_est) + 16.0).clamp(64.0, 320.0);
                let cx = w * hf;
                let center = cx.clamp(60.0_f32.min(w / 2.0), (w - 60.0).max(w / 2.0));
                let left = (center - tip_w / 2.0).max(0.0);
                let mut tip = col().key("seek-hover-tip")
                    .w(tip_w)
                    .px(8.0)
                    .py(4.0)
                    .radius(6.0)
                    .fill(Color::BLACK.alpha(0.8))
                    .a11y_hidden();
                if has_title {
                    tip = tip.child(
                        text(chapter_title)
                            .key("seek-hover-chapter")
                            .truncate()
                            .font(TextStyle::new(12.0, 600.0))
                            .color(WHITE),
                    );
                }
                tip = tip.child(
                    text(time_text)
                        .key("seek-hover-time")
                        .truncate()
                        .font(TextStyle::new(11.0, 400.0))
                        .color(Color::WHITE.alpha(0.7)),
                );
                let tip_h = if has_title { 35.0 } else { 21.0 };
                band = band.child(el().absolute(left, 2.0 - tip_h).child(tip));
            } else {
                let tip_text = if chapter_title.is_empty() {
                    time_text.clone()
                } else {
                    chapter_title.clone()
                };
                let tip_w = (tip_text.chars().count() as f32 * 7.5 + 20.0).min(360.0);
                let cx = w * hf;
                let left = (cx - tip_w / 2.0).clamp(4.0, (w - tip_w - 4.0).max(4.0));
                let mut tip = col().key("minimal-hover-tip")
                    .w(tip_w)
                    .px(10.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(tip_color())
                    .border(0.5, border_color())
                    .a11y_hidden();
                if !chapter_title.is_empty() {
                    tip = tip.child(
                        text(chapter_title)
                            .key("minimal-hover-chapter")
                            .truncate()
                            .font(TextStyle::new(13.0, 600.0))
                            .color(WHITE),
                    );
                    tip = tip.child(
                        text(time_text)
                            .key("minimal-hover-time")
                            .truncate()
                            .font(TextStyle::new(13.0, 400.0))
                            .color(dim()),
                    );
                } else {
                    tip = tip.child(
                        text(tip_text)
                            .key("minimal-hover-time")
                            .truncate()
                            .font(TextStyle::new(13.0, 400.0))
                            .color(WHITE),
                    );
                }
                band = band.child(el().absolute(left, -44.0).child(tip));
            }
        }
    }
    band
}

/// The out card (Dart `OutCard`, shell/out_card.dart): "You're
/// out", what the others watch and where, and Join (Space too).
/// [compact] is the mini player's smaller form (no title line).
pub(crate) fn out_card(s: &State, dark: bool, compact: bool) -> Option<El> {
    if !s.self_is_out() {
        return None;
    }
    let prim = primary(dark);
    let dim = Color::WHITE.alpha(0.6);
    let mut inner = col().w_full().gap(if compact { 6.0 } else { 10.0 })
        .child(
            row().gap(if compact { 6.0 } else { 8.0 }).items_center()
                .child(icon_text(glyphs::EYE_OFF, if compact { 15.0 } else { 18.0 }, dim))
                .child(
                    text("You're out")
                        .key("out-title")
                        .font(TextStyle::new(if compact { 14.0 } else { 17.0 }, 700.0))
                        .color(Color::WHITE),
                ),
        );
    let media_up = match s.sync.as_ref().and_then(|side| side.coord.last_state()) {
        Some(state) if state.media.is_some() => {
            let media = state.media.as_ref().unwrap();
            let duration = media.duration;
            let server_now = crate::sync::now_ms();
            let at = if media.live {
                starsync_core::live_time_text(starsync_core::sync_rules::live_behind_at(state, server_now))
            } else {
                let pos = starsync_core::state_diff::server_position_at(state, server_now);
                if duration > 0.0 {
                    format!(
                        "{} / {}",
                        fmt_time(pos.clamp(0.0, duration)),
                        fmt_time(duration)
                    )
                } else {
                    fmt_time(pos)
                }
            };
            let (glyph, word) = match state.transport.as_str() {
                "playing" => (glyphs::PLAY, "playing"),
                "finished" => (glyphs::STOP_CIRCLE, "finished"),
                _ => (glyphs::PAUSE, "paused"),
            };
            Some((glyph, word, at))
        }
        _ => None,
    };
    match media_up {
        None => {
            inner = inner.child(
                text("Nothing is on right now")
                    .key("out-nothing")
                    .font(TextStyle::new(12.5, 400.0).lh(15.6))
                    .color(dim),
            );
        }
        Some((glyph, word, at)) => {
            if !compact {
                if let Some(np) = s.now_playing() {
                    let title = [Some(np.title.as_str()), np.episode.as_deref()]
                        .into_iter()
                        .flatten()
                        .filter(|p| !p.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    if !title.is_empty() {
                        inner = inner.child(
                            text(format!("The others are watching {title}"))
                                .key("out-title-line")
                                .w_full()
                                .wrap()
                                .max_lines(2)
                                .font(TextStyle::new(12.5, 400.0).lh(15.6))
                                .color(Color::WHITE.alpha(0.7)),
                        );
                    }
                }
            }
            inner = inner.child(
                row().gap(4.0).items_center()
                    .child(icon_text(glyph, 16.0, Color::WHITE.alpha(0.7)))
                    .child(
                        text(format!("{at} · {word}"))
                            .key("out-where")
                            .font(TextStyle::new(12.5, 400.0).lh(15.6))
                            .color(dim),
                    ),
            );
        }
    }
    inner = inner.child(el().h(if compact { 4.0 } else { 6.0 }));
    inner = inner.child(row().child(
        el().key("out-join")
            .role("button")
            .label("Join".to_owned())
            .focusable(true)
            .px(if compact { 12.0 } else { 16.0 })
            .py(if compact { 5.0 } else { 9.0 })
            .pr(if compact { 8.0 } else { 10.0 })
            .radius(999.0)
            .fill(prim)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(|s: &mut State| s.join_self())
            .child(
                row().gap(10.0).items_center()
                    .child(text("Join").font(type_::LABEL).color(Color::WHITE))
                    .child(
                        el().key("out-join-keycap")
                            .px(6.0)
                            .py(1.0)
                            .radius(4.0)
                            .border(1.0, Color::WHITE.alpha(0.65))
                            .child(text("Space").font(TextStyle::new(11.0, 600.0)).color(Color::WHITE)),
                    ),
            ),
    ));
    let mut card = el().key("out-card")
        .w_full()
        .max_w(if compact { 260.0 } else { 360.0 })
        .radius(if compact { 10.0 } else { 14.0 })
        .backdrop_blur(rune::BackdropBlur::new(16.0))
        .fill(menu_glass())
        .border(0.5, border_color());
    card = if compact {
        card.pl(14.0).pr(14.0).pt(10.0).pb(12.0)
    } else {
        card.pl(20.0).pr(20.0).pt(16.0).pb(18.0)
    };
    Some(card.child(inner))
}

/// The waiting lines' people (Dart `isWaitLine` + `StatusLine.who`):
/// someone is BRB (you among them or not). Returns the line text,
/// the who members (you first), and whether you are among them.
fn wait_line_facts(s: &State) -> Option<(String, Vec<starsync_core::Member>, bool)> {
    let side = s.sync.as_ref()?;
    let state = side.coord.last_state()?;
    let hold = state.hold.as_ref()?;
    if hold.brb.is_empty() {
        return None;
    }
    let self_id = side.coord.own_member_id();
    let mut who: Vec<starsync_core::Member> = Vec::new();
    let mut self_brb = false;
    for id in &hold.brb {
        if let Some(m) = state.members.iter().find(|m| &m.id == id) {
            if m.id == self_id && !self_id.is_empty() {
                self_brb = true;
            }
            who.push(m.clone());
        }
    }
    if who.is_empty() {
        return None;
    }
    if self_brb {
        who.sort_by_key(|m| usize::from(m.id != self_id));
    }
    // Dart's BRB line text (status.dart:339-349), computed here
    // rather than via the pill's status chain (a reconnecting
    // connection would mask the wait).
    let mut names: Vec<String> = Vec::new();
    if self_brb {
        names.push("you".to_owned());
    }
    for m in &who {
        if !(self_brb && m.id == self_id) {
            names.push(m.name.clone());
        }
    }
    let joined = crate::state::player::name_list(&names);
    let text = if state.wants_play() {
        format!("Waiting for {joined}")
    } else {
        format!("Paused · waiting for {joined}")
    };
    Some((text, who, self_brb))
}

/// The centre waiting card (Dart `WaitCard`, shell/wait_card.dart):
/// the line as a title, who the group waits for large (64px) with
/// name + "BRB · ago", the keys; a Space hold sweeps a fill across
/// it and swaps the keys. Shown per the waiting-display setting:
/// Centre card always with a wait line; the fading card only with
/// the controls up or a hold in progress.
fn wait_card(s: &State, dark: bool, controls_visible: bool) -> Option<El> {
    use starsync_core::{HoldKind, settings_schema::WaitDisplay};
    let (line_text, who, self_brb) = wait_line_facts(s)?;
    let hold = s.space.hold();
    let shown = match s.settings.wait_display {
        WaitDisplay::Pill => false,
        WaitDisplay::Card => true,
        WaitDisplay::FadingCard => controls_visible || hold.is_some(),
    };
    if !shown {
        return None;
    }
    let now_ms = crate::sync::now_ms();
    let ago = |m: &starsync_core::Member| -> String {
        match m.since.as_deref().and_then(starsync_core::parse_iso8601_utc_ms) {
            None => "now".to_owned(),
            Some(at) => {
                let d = now_ms - at;
                if d < 60_000 {
                    "now".to_owned()
                } else if d < 3_600_000 {
                    format!("{} min", d / 60_000)
                } else {
                    format!("{} h", d / 3_600_000)
                }
            }
        }
    };
    // Keys: the hold's swap once held >= 150ms (Dart `holdKeysFor`),
    // else the line's own.
    let others_brb: Vec<starsync_core::Member> = who
        .iter()
        .filter(|m| Some(m.id.as_str()) != s.sync.as_ref().map(|side| side.coord.own_member_id()).as_deref())
        .cloned()
        .collect();
    let keys: Vec<(String, String)> = match hold {
        Some(h) if h.held_ms >= 150 => match h.kind {
            HoldKind::Brb => vec![
                ("Keep holding".to_owned(), "BRB".to_owned()),
                (
                    "Let go".to_owned(),
                    if h.was_playing { "just pause" } else { "play" }.to_owned(),
                ),
            ],
            HoldKind::ContinueWithout => {
                let names = crate::state::player::name_list(
                    &others_brb.iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
                );
                if h.tap_still {
                    vec![
                        ("Let go".to_owned(), if h.self_brb { "I'm back" } else { "BRB too" }.to_owned()),
                        ("Keep holding".to_owned(), format!("continue without {names}")),
                    ]
                } else {
                    vec![
                        ("Keep holding".to_owned(), format!("continue without {names}")),
                        ("Let go".to_owned(), "keep waiting".to_owned()),
                    ]
                }
            }
        },
        _ => {
            if self_brb {
                let mut k = vec![("Space".to_owned(), "I'm back".to_owned())];
                if !others_brb.is_empty() {
                    k.push(("Hold Space".to_owned(), "continue without".to_owned()));
                }
                k
            } else {
                vec![
                    ("Space".to_owned(), "BRB too".to_owned()),
                    ("Hold Space".to_owned(), "continue without".to_owned()),
                ]
            }
        }
    };
    let _ = &others_brb;
    let mut people = row().gap(8.0).items_start().justify_center();
    for member in who.iter().take(4) {
        let is_self = s
            .sync
            .as_ref()
            .is_some_and(|side| member.id == side.coord.own_member_id() && !member.id.is_empty());
        let image = member.avatar_hash.as_deref().and_then(|h| s.member_avatar(h));
        let relay_source = String::new();
        people = people.child(
            col().w(88.0).items_center().gap(7.0)
                .child(crate::view::party::avatar_el(
                    format!("wait-avatar-{}", member.id),
                    &member.name,
                    crate::view::party::member_color(member),
                    image,
                    member.presence_parsed(),
                    member.gone(),
                    member.error.is_some(),
                    false,
                    s.settings.avatar_circle,
                    64.0,
                    member.host,
                    false,
                    false,
                ))
                .child(
                    text(if is_self { "You".to_owned() } else { member.name.clone() })
                        .w_full()
                        .truncate()
                        .font(TextStyle::new(13.5, 400.0))
                        .color(Color::WHITE),
                )
                .child(
                    text(format!("BRB · {}", ago(member)))
                        .font(TextStyle::new(11.5, 400.0))
                        .color(Color::WHITE.alpha(0.54)),
                ),
        );
        let _ = relay_source;
    }
    let more = who.len().saturating_sub(4);
    if more > 0 {
        people = people.child(
            el().key("wait-more")
                .size(64.0, 64.0)
                .mx(12.0)
                .radius(if s.settings.avatar_circle { 32.0 } else { 14.0 })
                .fill(Color::WHITE.alpha(0.12))
                .center()
                .child(text(format!("+{more}")).font(TextStyle::new(18.0, 700.0)).color(Color::WHITE.alpha(0.7))),
        );
    }
    let mut inner = col().w_full().items_center().gap(12.0)
        .child(
            text(line_text)
                .key("wait-card-title")
                .w_full()
                .wrap()
                .font(TextStyle::new(17.0, 700.0).lh(20.4))
                .color(Color::WHITE),
        )
        .child(people);
    if !keys.is_empty() {
        let mut hints = row().gap(14.0).items_center().justify_center();
        for (key, label) in &keys {
            hints = hints.child(
                row().gap(6.0).items_center()
                    .child(
                        el().key(format!("wait-key-{key}"))
                            .px(6.0)
                            .py(1.0)
                            .radius(4.0)
                            .border(1.0, Color::WHITE.alpha(0.65))
                            .child(text(key.clone()).font(TextStyle::new(11.0, 600.0)).color(Color::WHITE)),
                    )
                    .child(text(label.clone()).font(TextStyle::new(12.0, 400.0)).color(Color::WHITE.alpha(0.85))),
            );
        }
        inner = inner.child(hints);
    }
    let mut card = el().key("wait-card")
        .w_full()
        .max_w(560.0)
        .radius(20.0)
        .clip_rounded(20.0)
        .backdrop_blur(rune::BackdropBlur::new(16.0))
        .fill(menu_glass())
        .border(0.5, border_color())
        .pl(19.0)
        .pr(19.0)
        .pt(15.0)
        .pb(14.0)
        .child(inner);
    // The hold fill sweeps across the card (Dart `HoldFill`).
    if let Some(h) = &hold {
        let p = (h.progress as f32).clamp(0.0, 1.0);
        if p > 0.0 {
            card = card.child(
                row().absolute(0.0, 0.0).w_full().h_full().a11y_hidden()
                    .child(el().grow(p).h_full().fill(Color::WHITE.alpha(0.10)))
                    .child(el().grow((1.0 - p).max(0.0001)).h_full()),
            );
        }
    }
    Some(
        el().key("wait-display-layer")
            .scrim_fade()
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(crate::view::argb(0x47000000))
            .a11y_hidden()
            .child(
                row().w_full().h_full().justify_center().items_center().padding(16.0)
                    .child(card),
            ),
    )
}

fn status_pill(s: &State, width: f32) -> Option<El> {
    use crate::state::player::StatusAction;
    let status = s.player_status()?;
    if status.waiting && s.settings.wait_display != starsync_core::settings_schema::WaitDisplay::Pill {
        return None;
    }
    let (line, detail) = (status.text, status.detail);
    // Flutter labels both retrying the connection and reloading the video "Retry".
    let button = match status.action {
        Some(StatusAction::Cancel) => Some(("cancel", "Cancel", "Stop reconnecting")),
        Some(StatusAction::Retry) => Some(("retry", "Retry", "Retry connection")),
        Some(StatusAction::Reload) => Some(("reload", "Retry", "Reload video")),
        _ => None,
    };
    let room = width.min(600.) - 40. - if button.is_some() { 80. } else { 0. };
    // Main text, then the muted detail under it when there is one
    // (Dart player_status.dart:303-310: 11.5 px white60).
    // Dart caps the status pill (player_status.dart: maxWidth
    // 560, both lines maxLines 1 + ellipsis): an error carrying a
    // full relay URL must elide, never overflow the window.
    let mut texts = col().key("player-status-texts").max_w(room.max(1.)).child(
        text(line)
            .key("player-status")
            .truncate()
            .font(TextStyle::new(13.0, 400.0))
            .color(WHITE),
    );
    if let Some(detail) = detail {
        texts = texts.child(
            text(detail)
                .key("player-status-detail")
                .truncate()
                .font(TextStyle::new(11.5, 500.0))
                .color(WHITE.alpha(0.6)),
        );
    }
    let mut pill = row().key("player-status-pill")
        .items_center().gap(8.).px(14.).py(7.)
        .radius(999.)
        .backdrop_blur(rune::BackdropBlur::new(16.))
        .fill(pill_glass())
        .border(0.5, border_color())
        .child(texts);
    if let Some(action) = status.action {
        let hit = |element: El, label: &'static str| {
            element.role("button").label(label).help(label)
                .focusable(true).cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER).pressable()
                .on_press(move |s: &mut State| s.run_status_action(action))
        };
        if let Some((id, label, help)) = button {
            pill = pill.child(hit(
                el().key(format!("player-status-{id}"))
                    .px(12.).h(26.).radius(13.).center().fill(WHITE.alpha(0.12))
                    .child(text(label).font(TextStyle::new(12., 600.)).color(WHITE)),
                help,
            ));
        } else {
            pill = hit(pill, if action == StatusAction::Join { "Join" } else { "I'm back" });
        }
    }
    Some(pill)
}

fn skip_pill(s: &State) -> Option<El> {
    let offer = s.skip_offer()?;
    let (label, tip) = match offer.kind {
        SkipKind::Opening => ("Skip OP", format!("Skip to {} for everyone", fmt_time(offer.target))),
        SkipKind::Ending => ("Skip ED", format!("Skip to {} for everyone", fmt_time(offer.target))),
        SkipKind::Fixed => ("Skip 1:30", "Skip 1:30 for everyone (Shift+Right)".to_owned()),
    };
    Some(action_pill("skip-pill", label, tip, move |s, tx| {
        s.apply_skip_offer(offer, tx.scale());
    }))
}

fn next_episode_pill(s: &State) -> Option<El> {
    if !s.transport_visible && s.ui_clock >= s.next_prompt_until {
        return None;
    }
    let (media_id, episode) = s.next_episode_prompt()?;
    let id = episode.id.clone();
    let tip = format!("Next: {}", crate::state::player::episode_label(episode));
    Some(action_pill("next-episode-pill", "Next episode", tip, move |s, _| {
        if s.next_episode_prompt().is_some_and(|(mid, next)| mid == media_id && next.id == id) {
            s.play_next();
        }
    }))
}

fn action_pill(
    key: &'static str, label: &'static str, tip: String,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    // Dart FloatingPill: 0.45 at rest, 1.0 while hovered, white12 fill
    // fading in over 150 ms.
    let fade = || rune::Curve::tween(0.15, rune::Easing::EASE_OUT);
    el().key(key)
            .role("button")
            .label(tip.clone())
            .help(tip)
            .focusable(true)
            .radius(999.0)
            .cursor(rune::Cursor::Pointer)
            .hover_group()
            .hover_motion(fade(), fade())
            .press_brightness(0.82)
            .press_motion(ix::press_down(), ix::press_up())
            .on_press(press)
            .child(
                el().px(14.0)
                    .py(7.0)
                    .radius(999.0)
                    .backdrop_blur(rune::BackdropBlur::new(16.0))
                    .fill(pill_glass())
                    .border(0.5, border_color())
                    .hover(ix::MIN_HOVER)
                    .hover_motion(fade(), fade())
                    .group_opacity(0.45, 1.0)
                    .group_motion(fade(), fade())
                    .child(
                        row().items_center().gap(6.0)
                            .child(text(label.to_owned()).font(TextStyle::new(14.0, 600.0)).color(WHITE))
                            .child(icon_text(glyphs::SKIP_FORWARD, 18.0, WHITE)),
                    ),
            )
}

/// The end-of-media card (Dart `UpNextCard`): the head item, the
/// countdown, waiting note, Cancel + Play now. Right side, over the
/// pills' place.
fn end_card(s: &State, dark: bool) -> Option<El> {
    let item = s.countdown_head()?;
    let duration = s.effective_duration();
    let short = duration > 0.0 && duration < 60.0;
    let secs = s.countdown_secs.filter(|v| *v >= 0 && !short);
    let what = if item.auto { "Next" } else { "Up next" };
    let kicker = match secs {
        Some(0) | None => what.to_owned(),
        Some(left) => format!("{what} in {left} s"),
    };
    let self_id = s
        .sync
        .as_ref()
        .map(|side| side.coord.own_member_id().to_owned())
        .unwrap_or_default();
    // Waiting line: nobody can put it up yet (Dart `waitingFor` /
    // `performerNote` at zero).
    let waiting: Option<String> = if secs == Some(0) {
        let state_text = s.sync.as_ref().and_then(|side| {
            let state = side.coord.last_state()?;
            let performer = starsync_core::whats_next::queue_performer(
                &item.performer_input(),
                &state.members,
                &[],
            );
            match performer.id.as_deref() {
                Some(id) if id == self_id => None,
                Some(id) => state
                    .members
                    .iter()
                    .find(|m| m.id == id)
                    .map(|m| format!("{} puts it up", m.name)),
                None => {
                    let name = state
                        .members
                        .iter()
                        .find(|m| m.id == item.by)
                        .map(|m| m.name.clone())
                        .unwrap_or_else(|| item.by_name.clone());
                    Some(format!("Waiting for {name}"))
                }
            }
        });
        state_text
    } else {
        None
    };
    let mut card = col().key("up-next-card")
        .w(400.0)
        .padding(12.0)
        .radius(12.0)
        .backdrop_blur(rune::BackdropBlur::new(16.0))
        .fill(menu_glass())
        .border(0.5, border_color());
    let mut texts = col().grow(1.0).min_w(0.0)
        .child(text(kicker).font(TextStyle::new(12.0, 400.0)).color(dim()))
        .child(el().h(2.0))
        .child(
            text(item.title.clone())
                .font(TextStyle::new(15.0, 600.0))
                .color(WHITE)
                .wrap()
                .min_w(0.0),
        );
    if !item.sub.is_empty() {
        texts = texts.child(
            text(item.sub.clone())
                .font(TextStyle::new(12.0, 400.0))
                .color(dim())
                .wrap()
                .min_w(0.0),
        );
    }
    texts = texts.child(el().h(4.0)).child(meta_line(&item, &self_id, 11.0));
    let head_row = row().items_start().gap(12.0)
        .child(blank_thumb(s, &item, 132.0, 6.0))
        .child(texts);
    card = card.child(head_row);
    if let Some(left) = secs {
        let frac = (left as f32 / 10.0).clamp(0.0, 1.0);
        card = card.child(
            el().mt(10.0).w_full().h(3.0).radius(2.0).clip_rounded(2.0)
                .fill(Color::srgba(0xFFFFFF1F))
                .child(
                    row().w_full().h_full()
                        .child(el().grow(frac.max(0.0001)).h_full().fill(primary(dark)))
                        .child(el().grow((1.0 - frac).max(0.0001)).h_full()),
                ),
        );
    }
    if let Some(waiting) = waiting {
        card = card.child(
            text(waiting)
                .mt(8.0)
                .font(TextStyle::new(12.0, 400.0))
                .color(Color::srgba(0xFFFFFF8C)),
        );
    }
    let mut buttons = row().mt(10.0).w_full().justify_end().items_center();
    if secs.is_some() {
        buttons = buttons.child(
            el().key("up-next-cancel")
                .role("button")
                .label("Cancel")
                .focusable(true)
                .px(10.0)
                .py(6.0)
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| {
                    if let Some(side) = &mut s.sync {
                        let msgs = side.coord.queue_cancel();
                        s.send_msgs(msgs);
                    }
                })
                .child(text("Cancel").font(TextStyle::new(13.0, 400.0)).color(WHITE)),
        );
    }
    buttons = buttons.child(
        el().key("up-next-play-now")
            .role("button")
            .label("Play now")
            .focusable(true)
            .px(12.0)
            .py(6.0)
            .radius(8.0)
            .fill(primary(dark))
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .items_center()
            .pressable()
            .on_press(|s: &mut State| {
                let now = crate::sync::now_ms();
                if let Some(side) = &mut s.sync {
                    let msgs = side.coord.queue_skip(now);
                    s.send_msgs(msgs);
                }
            })
            .child(
                row().items_center().gap(6.0)
                    .child(icon_text(glyphs::PLAY, 18.0, WHITE))
                    .child(text("Play now").font(TextStyle::new(13.0, 500.0)).color(WHITE)),
            ),
    );
    card = card.child(buttons);
    Some(card.transition(Transition::opacity()).transition_motion(ease_tween(0.32), ease_tween(0.32)))
}

/// Dart `StartCard` backdrop stack: dark base; the banner cover-fit at
/// full opacity, else the poster at half opacity (pin has no image
/// blur, so the cover shows flat — flagged), else the soft radial
/// fallback; then the vertical bottom scrim and left title scrim.
pub(crate) fn start_backdrop(
    s: &State,
    banner_hash: &str,
    poster_hash: &str,
    key: &str,
    radial_radius: f32,
) -> El {
    let banner = (!banner_hash.is_empty())
        .then(|| s.art_image(banner_hash))
        .flatten();
    let poster = (!poster_hash.is_empty())
        .then(|| s.art_image(poster_hash))
        .flatten();
    let preferred = banner.map(|image| (image, 1.0)).or_else(|| poster.map(|image| (image, 0.5)));
    let mut layer = el().key(key)
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(Color::srgba(0x0C0D11FF))
        .child(
            // Flutter RadialGradient center Alignment(-0.7, 0.5) radius
            // 1.2: normalized centre [0.15, 0.75], radius shortest-side*1.2.
            // Kept under the art so its fade-in never pops the backdrop.
            el().key(format!("{key}-radial"))
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .opacity(if preferred.is_some() { 0.0 } else { 1.0 })
                .opacity_motion(ease_tween(0.12))
                .radial_gradient(
                    [0.15, 0.75],
                    radial_radius.max(1.0),
                    [
                        (0.0, Color::srgba(0x23262EFF)),
                        (1.0, Color::srgba(0x0C0D11FF)),
                    ],
                )
                .a11y_hidden(),
        );
    if let Some((image, opacity)) = preferred {
        let inner = el().key(format!("{key}-img"))
            .w_full()
            .h_full()
            .opacity(opacity)
            .child(
                el().w_full().h_full()
                    .pixels_fit(image.pixels(), SurfaceFit::Fill)
                    .a11y_hidden(),
            )
            .a11y_hidden();
        layer = layer.child(fade_in_layer(
            image_fade_key(format!("{key}-img"), &image),
            inner,
        ));
    }
    layer
        .child(
            el().key(format!("{key}-vgrad"))
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .linear_gradient(
                    std::f32::consts::PI,
                    [
                        (0.0, Color::BLACK.alpha(0.33)),
                        (0.35, Color::BLACK.alpha(0.13)),
                        (1.0, Color::BLACK.alpha(0.9)),
                    ],
                )
                .a11y_hidden(),
        )
        .child(
            el().key(format!("{key}-hgrad"))
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .linear_gradient(
                    std::f32::consts::FRAC_PI_2,
                    [(0.0, Color::BLACK.alpha(0.6)), (0.65, Color::TRANSPARENT)],
                )
                .a11y_hidden(),
        )
}

fn start_card(s: &State) -> Option<El> {
    if !s.start_card_showing() {
        return None;
    }
    let now = s.now_playing()?;
    let vh = s.video_size.1.max(320.0);
    let vw = s.video_size.0.max(320.0);
    let small = vh < 320.0;
    let side = if small { 12.0 } else { (vw * 0.05).clamp(20.0, 72.0) };
    let title_size = if small {
        (vh * 0.08).clamp(13.0, 18.0)
    } else {
        (vh * 0.05).clamp(22.0, 44.0)
    };
    let cover_w = (vh * 0.26).clamp(84.0, 240.0) / 1.5;
    let mut bottom_row = row().w_full().items_end();
    // Dart: a thumbnail already fills the card as the banner —
    // no separate cover then (start_banner.dart:87).
    if !small && !now.thumbnail {
        bottom_row = bottom_row
            .child(cover_el(s, cover_w, cover_w * 1.5, 8.0, "start-card-cover"))
            .child(el().w(24.0));
    }
    let mut texts = col().grow(1.0).min_w(0.0);
    texts = texts.child(
        text(now.title.clone())
            .key("start-card-title")
            .font(TextStyle::new(title_size, 800.0))
            .color(WHITE)
            .wrap()
            .max_lines(2)
            .min_w(0.0),
    );
    if let Some(ep) = now.episode.as_ref().filter(|ep| !ep.is_empty()) {
        texts = texts
            .child(el().h(6.0))
            .child(
                text(ep.clone())
                    .key("start-card-episode")
                    .truncate()
                    .font(TextStyle::new(title_size * 0.42, 400.0))
                    .color(dim())
                    .min_w(0.0),
            );
    }
    bottom_row = bottom_row.child(texts);
    let card = el().key("start-banner")
        .w_full()
        .h_full()
        .fill(Color::srgba(0x0C0D11FF))
        .child(start_backdrop(
            s,
            &now.banner_hash,
            &now.poster_hash,
            "start-card-backdrop",
            vw.min(vh) * 1.2,
        ));
    Some(
        card.child(
                col().w_full().h_full()
                    .child(el().grow(1.0))
                    .child(
                        el().w_full().pb(if small { 12.0 } else { 176.0 }).px(side)
                            .child(bottom_row),
                    ),
            )
            .a11y_hidden(),
    )
}

/// One glass menu row (Dart `AppMenuItem`): check slot, label,
/// right-aligned hint. [autofocus] picks the row the modal opens on
/// (Dart `_AppMenuPanel._start`: the checked row, else the first
/// enabled one); [press_on_return] makes Enter activate it (pin opt-in).
fn menu_row<F>(
    key: impl Into<String>,
    label: String,
    hint: Option<String>,
    checked: bool,
    enabled: bool,
    autofocus: bool,
    press: F,
) -> El
where
    F: Fn(&mut State, &mut Tx) + 'static,
{
    let fg = if enabled { WHITE } else { dim().alpha(0.5) };
    let mut row_el = row().key(key.into())
        .role("button")
        .label(label.clone())
        .focusable(enabled)
        .press_on_return()
        .w_full()
        .h(36.0)
        .px(8.0)
        .radius(8.0)
        .items_center()
        .cursor(if enabled {
            rune::Cursor::Pointer
        } else {
            rune::Cursor::Default
        });
    if autofocus && enabled {
        row_el = row_el.autofocus();
    }
    if enabled {
        row_el = row_el
            .hover_fill(ix::MENU_HOVER)
            .press_fill(ix::MENU_FOCUS)
            .press_motion(ix::press_down(), ix::press_up());
    }
    row_el
        // Dart `appShortcuts` maps Tab and Space to DoNothing: a focused
        // menu row is picked with Enter, never Space, and Tab never
        // traverses. Consume both on the row so the pin's focused-button
        // Space activation / Tab traversal stay off inside the menu.
        .on_key(|_s: &mut State, ev: &KeyEvent, _tx: &mut Tx| {
            matches!(ev.key, Key::Tab)
                || matches!(&ev.key, Key::Text(text) if text == " ")
        })
        .on_press(press)
        .child(
            el().w(18.0)
                .center()
                .child(if checked && enabled {
                    icon_text(glyphs::CHECK, 16.0, WHITE)
                } else {
                    el().size(0.0, 0.0)
                }),
        )
        .child(text(label).font(TextStyle::new(13.0, 400.0)).color(fg).min_w(0.0))
        .child(el().grow(1.0))
        .child(
            hint.map(|h| text(h).font(TextStyle::new(12.0, 400.0)).color(dim()))
                .unwrap_or_else(|| el().size(0.0, 0.0)),
        )
}

fn menu_card(key: &'static str, rows: Vec<El>) -> El {
    // Dart popover entrance (motion.dart showPopover): fade +
    // scale 0.96 from the anchor corner, 320 ms ease in / 120 out.
    let mut card = col().key(key)
        .w(248.0)
        .padding(4.0)
        .gap(2.0)
        .radius(12.0)
        .backdrop_blur(rune::BackdropBlur::new(16.0))
        .fill(menu_glass())
        .border(0.5, border_color())
        .transition(
            rune::Transition::opacity()
                .combined(rune::Transition::scale_anchor(0.96, rune::Vec2::new(1.0, 0.0))),
        )
        .transition_motion(ease_tween(0.32), rune::Curve::tween(0.12, rune::Easing::EASE_IN))
        .role("dialog")
        .directional_focus()
        .modal(true, |s: &mut State| s.close_player_menus());
    if rows.len() > 12 {
        // Long track/chapter lists scroll inside the menu instead of
        // running off the window (Dart _AppMenuPanel SingleChildScrollView).
        let mut list = col().w_full().gap(2.0);
        for row_el in rows {
            list = list.child(row_el);
        }
        card = card.child(list.h(464.0).scroll(rune::ScrollSpec { stick_bottom: false }));
    } else {
        for row_el in rows {
            card = card.child(row_el);
        }
    }
    card
}

fn more_menu(s: &State) -> Option<El> {
    if !s.more_menu_open {
        return None;
    }
    let live = s
        .sync
        .as_ref()
        .and_then(|side| side.coord.last_state())
        .and_then(|st| st.media.as_ref())
        .is_some_and(|m| m.live);
    let has_duration = s.effective_duration() > 0.0;
    let has_chapters = !s.chapters.is_empty();
    // Dart `hasLink`: server state exists and currentLink() != null.
    let has_link = s.sync.as_ref().and_then(|side| side.coord.last_state()).is_some()
        && s.current_link().is_some();
    let mut rows: Vec<El> = Vec::new();
    // Dart `menuActions` order (controls_layout.dart:56-72,181-193):
    // Change video first, always (opens the Library tab; the full
    // player shrinks to the mini, _changeVideo app_shell.dart:570).
    rows.push(menu_row(
        "more-change-video",
        "Change video".to_owned(),
        None,
        false,
        true,
        true,
        |s: &mut State, _tx: &mut Tx| {
            s.more_menu_open = false;
            s.library_source = crate::state::LibrarySource::Jellyfin;
            s.select_tab(crate::state::ShellTab::Library);
        },
    ));
    if has_link {
        rows.push(menu_row(
            "more-copy-link",
            "Copy link".to_owned(),
            None,
            false,
            true,
            false,
            |s: &mut State, tx: &mut Tx| {
                s.more_menu_open = false;
                s.copy_link_now(tx);
            },
        ));
    }
    rows.push(menu_row(
        "more-screenshot",
        "Screenshot".to_owned(),
        Some("S".to_owned()),
        false,
        true,
        false,
        |s: &mut State, tx: &mut Tx| {
            s.more_menu_open = false;
            let now = tx.clock();
            s.open_shot_area(now);
        },
    ));
    rows.push(menu_row(
        "more-reload",
        "Reload video".to_owned(),
        Some("Ctrl+R".to_owned()),
        false,
        true,
        false,
        |s: &mut State, _tx: &mut Tx| {
            s.more_menu_open = false;
            s.reload_current();
        },
    ));
    if has_duration && !live {
        rows.push(menu_row(
            "more-skip-forward",
            "Skip 1:30".to_owned(),
            Some("Shift+Right".to_owned()),
            false,
            true,
            false,
            |s: &mut State, tx: &mut Tx| {
                s.more_menu_open = false;
                let scale = tx.scale();
                s.skip_forward_90(scale);
            },
        ));
    }
    if has_chapters && !live {
        rows.push(menu_row(
            "more-chapters",
            "Chapters…".to_owned(),
            Some("PgDn / PgUp".to_owned()),
            false,
            true,
            false,
            |s: &mut State, _tx: &mut Tx| {
                s.more_menu_open = false;
                s.chapters_menu_open = true;
            },
        ));
    }
    // Hidden bar buttons live here (Dart `BarButtonSetting`: off →
    // in the top bar's ⋯).
    {
        use starsync_core::settings_schema::OptionalControl;
        let hidden = |c: OptionalControl| s.settings.hidden_controls.contains(&c);
        if hidden(OptionalControl::Subtitles) {
            rows.push(menu_row(
                "more-subtitles",
                "Subtitles…".to_owned(),
                None,
                false,
                true,
                false,
                |s: &mut State, _tx: &mut Tx| {
                    s.more_menu_open = false;
                    s.track_menu = Some(mpv_session::TrackKind::Sub);
                },
            ));
        }
        if hidden(OptionalControl::Audio) {
            rows.push(menu_row(
                "more-audio",
                "Audio…".to_owned(),
                None,
                false,
                true,
                false,
                |s: &mut State, _tx: &mut Tx| {
                    s.more_menu_open = false;
                    s.track_menu = Some(mpv_session::TrackKind::Audio);
                },
            ));
        }
        if hidden(OptionalControl::Chat) && s.sync.is_some() {
            rows.push(menu_row(
                "more-chat",
                "Chat & activity".to_owned(),
                Some("Tab".to_owned()),
                false,
                true,
                false,
                |s: &mut State, _tx: &mut Tx| {
                    s.more_menu_open = false;
                    s.toggle_chat();
                },
            ));
        }
    }
    // Dart `ControlAction.markProblem` sits between the hidden-button
    // rows and Leave server.
    rows.push(menu_row(
        "more-mark-problem",
        "Mark a problem".to_owned(),
        Some("Ctrl+Shift+B".to_owned()),
        false,
        true,
        false,
        |s: &mut State, _tx: &mut Tx| {
            s.more_menu_open = false;
            s.problem_open = true;
        },
    ));
    rows.push(menu_row(
        "more-leave",
        "Leave server".to_owned(),
        None,
        false,
        true,
        false,
        |s: &mut State, _tx: &mut Tx| {
            s.more_menu_open = false;
            if s.local_play.is_some() {
                s.leave_local_playback();
            } else {
                s.leave_session();
            }
        },
    ));
    Some(menu_card("controls-more-menu", rows))
}

fn room_translation_row(s: &State, key: &'static str) -> Option<El> {
    let label = s.room_captions.label(s.page_request.bili.as_deref())?;
    if !s.room_captions.enabled() {
        return Some(menu_row(key, label.to_owned(), None, false, false, false, noop_press));
    }
    Some(menu_row(key, label.to_owned(), None, false, true, false,
        |s: &mut State, tx: &mut Tx| {
            if s.room_captions.offered() {
                if let Some(bili) = &mut s.page_request.bili {
                    bili.cancel();
                }
            }
            s.room_captions.toggle();
            tx.wake_after(std::time::Duration::from_millis(10));
        },
    ))
}

fn translate_row(s: &State, key: &'static str) -> Option<El> {
    let bili = s.page_request.bili.as_ref()?;
    if s.session.as_ref()?.subtitles_pending() && !bili.busy() {
        return None;
    }
    Some(menu_row(key, bili.item()?, None, false, !bili.busy(), false,
        |s: &mut State, tx: &mut Tx| {
            if let Some(bili) = &mut s.page_request.bili {
                bili.start();
                tx.wake_after(std::time::Duration::from_millis(100));
            }
        },
    ))
}

fn track_menu(s: &State, kind: mpv_session::TrackKind) -> Option<El> {
    let tracks: Vec<&mpv_session::Track> =
        s.tracks.iter().filter(|t| t.ty == kind).collect();
    let selected = tracks.iter().find(|t| t.selected).map(|t| t.id);
    let mut rows: Vec<El> = Vec::new();
    match kind {
        mpv_session::TrackKind::Sub => {
            rows.push({
                let off_selected = selected.is_none();
                menu_row(
                    "track-off",
                    "Off".to_owned(),
                    None,
                    off_selected,
                    true,
                    off_selected,
                    |s: &mut State, _tx: &mut Tx| {
                        s.track_menu = None;
                        s.pick_track(mpv_session::TrackKind::Sub, None);
                    },
                )
            });
        }
        mpv_session::TrackKind::Audio => {
            if tracks.is_empty() {
                rows.push(menu_row(
                    "track-none",
                    "None".to_owned(),
                    None,
                    false,
                    false,
                    false,
                    noop_press,
                ));
            }
        }
    }
    for (pos, track) in tracks.iter().enumerate() {
        let id = track.id;
        let label = track_label(track);
        let autofocus =
            selected == Some(id) || (selected.is_none() && pos == 0 && kind == mpv_session::TrackKind::Audio);
        rows.push(menu_row(
            format!("track-{}-{id}", kind.wire()),
            label,
            None,
            selected == Some(id),
            true,
            autofocus,
            move |s: &mut State, _tx: &mut Tx| {
                s.track_menu = None;
                s.pick_track(kind, Some(id));
            },
        ));
    }
    if kind == mpv_session::TrackKind::Sub {
        rows.extend(translate_row(s, "track-translate"));
        rows.extend(room_translation_row(s, "track-room-translation"));
    }
    Some(menu_card(
        if kind == mpv_session::TrackKind::Sub {
            "subtitles-menu"
        } else {
            "audio-menu"
        },
        rows,
    ))
}

fn chapters_menu(s: &State) -> Option<El> {
    if !s.chapters_menu_open || s.chapters.is_empty() {
        return None;
    }
    let marked = s.marked_chapters();
    let current = starsync_core::chapter_index_at(&marked, s.display_position());
    let mut rows: Vec<El> = Vec::new();
    for (pos, chapter) in marked.iter().enumerate() {
        let label = if chapter.title.is_empty() {
            format!("Chapter {}", chapter.index + 1)
        } else {
            chapter.title.clone()
        };
        let start = chapter.start;
        let autofocus = current == Some(chapter.index) || (current.is_none() && pos == 0);
        rows.push(menu_row(
            format!("chapter-{}", chapter.index),
            label,
            Some(fmt_time(start)),
            current == Some(chapter.index),
            true,
            autofocus,
            move |s: &mut State, tx: &mut Tx| {
                s.chapters_menu_open = false;
                let scale = tx.scale();
                s.user_seek_to(start, scale);
            },
        ));
    }
    Some(menu_card("chapters-menu", rows))
}

fn fold_header(s: &State, section: &'static str, title: &str) -> El {
    let folded = s.panel_folded.contains(&section);
    row().key(format!("panel-fold-{section}"))
        .role("button")
        .label(title.to_owned())
        .focusable(true)
        .w_full()
        .h(28.0)
        .radius(6.0)
        .items_center()
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(move |s: &mut State, tx: &mut Tx| s.toggle_panel_fold(section, tx.clock()))
        .child(
            text(title.to_uppercase())
                .font(TextStyle::new(11.0, 600.0))
                .color(dim()),
        )
        .child(el().grow(1.0))
        .child(icon_text(
            if folded {
                glyphs::CHEVRON_RIGHT
            } else {
                glyphs::CHEVRON_DOWN
            },
            14.0,
            dim(),
        ))
}

fn toggle_switch(key: &'static str, on: bool, label: &str, press: fn(&mut State)) -> El {
    row().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .w_full()
        .h(36.0)
        .radius(8.0)
        .items_center()
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(press)
        .child(text(label.to_owned()).font(TextStyle::new(13.0, 400.0)).color(WHITE).min_w(0.0))
        .child(el().grow(1.0))
        .child(
            el().w(40.0).h(22.0).radius(11.0)
                .fill(if on { primary(true) } else { Color::srgba(0xFFFFFF33) })
                .child(
                    el().absolute(if on { 21.0 } else { 3.0 }, 3.0)
                        .size(16.0, 16.0)
                        .radius(8.0)
                        .fill(WHITE),
                ),
        )
}

fn track_pick_rows(s: &State, kind: mpv_session::TrackKind, key_prefix: &'static str) -> El {
    let tracks: Vec<&mpv_session::Track> =
        s.tracks.iter().filter(|t| t.ty == kind).collect();
    let mut col_el = col().gap(2.0);
    if kind == mpv_session::TrackKind::Sub {
        col_el = col_el.child(menu_row(
            "panel-sub-off",
            "Off".to_owned(),
            None,
            !tracks.iter().any(|t| t.selected),
            true,
            false,
            |s: &mut State, _tx: &mut Tx| {
                s.pick_track(mpv_session::TrackKind::Sub, None);
            },
        ));
    }
    if tracks.is_empty() && kind == mpv_session::TrackKind::Audio {
        col_el = col_el.child(menu_row(
            "panel-audio-none",
            "None".to_owned(),
            None,
            false,
            false,
            false,
            noop_press,
        ));
    }
    for track in tracks {
        let id = track.id;
        col_el = col_el.child(menu_row(
            format!("{key_prefix}-{id}"),
            track_label(track),
            None,
            track.selected,
            true,
            false,
            move |s: &mut State, _tx: &mut Tx| {
                s.pick_track(kind, Some(id));
            },
        ));
    }
    if kind == mpv_session::TrackKind::Sub {
        if let Some(row) = room_translation_row(s, "panel-room-translation") {
            col_el = col_el.child(row);
        }
        if let Some(row) = translate_row(s, "panel-sub-translate") {
            col_el = col_el.child(row);
        }
    }
    col_el
}

/// Like `toggle_switch` but with a capturing press (the bar-button
/// rows differ per control).
fn panel_toggle<F>(key: &'static str, on: bool, label: &str, press: F) -> El
where
    F: Fn(&mut State) + 'static,
{
    row().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .w_full()
        .h(36.0)
        .radius(8.0)
        .items_center()
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(move |s: &mut State, _tx: &mut Tx| press(s))
        .child(text(label.to_owned()).font(TextStyle::new(13.0, 400.0)).color(WHITE).min_w(0.0))
        .child(el().grow(1.0))
        .child(
            el().w(40.0).h(22.0).radius(11.0)
                .fill(if on { primary(true) } else { Color::srgba(0xFFFFFF33) })
                .child(
                    el().absolute(if on { 21.0 } else { 3.0 }, 3.0)
                        .size(16.0, 16.0)
                        .radius(8.0)
                        .fill(WHITE),
                ),
        )
}

fn panel_set_sub_scale(s: &mut State, v: f64, _tx: &mut Tx) {
    s.set_sub_scale_live(v);
}

fn panel_set_sound_volume(s: &mut State, v: f64, _tx: &mut Tx) {
    s.settings.set_sound_volume(v);
}

/// A compact panel slider (label + readout over a full-width track;
/// Dart `SettingTrack` dense): drag sets, arrows step.
fn panel_slider(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    key: &'static str,
    label: &str,
    readout: String,
    value: f64,
    min: f64,
    max: f64,
    step: f64,
    setter: fn(&mut State, f64, &mut Tx),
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
    fn snap_value(v: f64, min: f64, max: f64, step: f64) -> f64 {
        let snapped = if step > 0.0 { (v / step).round() * step } else { v };
        snapped.clamp(min, max)
    }
    let slider = el().key(key)
        .role("slider")
        .label(label.to_owned())
        .range_value(value, min, max)
        .range_step(step)
        .a11y_value(readout.clone())
        .focusable(true)
        .keyboard_focus_only()
        .cursor(rune::Cursor::Pointer)
        .w_full()
        .h(16.0)
        .items_center()
        .on_step(move |s: &mut State, steps: i32, tx: &mut Tx| {
            setter(s, snap_value(value + f64::from(steps) * step, min, max, step), tx);
        })
        .on_set_value(move |s: &mut State, v: f64, tx: &mut Tx| {
            setter(s, snap_value(v, min, max, step), tx);
        })
        .on_drag(move |s: &mut State, drag: &mut Drag, tx: &mut Tx| {
            if drag.w > 0.0 {
                let frac = f64::from((drag.x / drag.w).clamp(0.0, 1.0));
                setter(s, snap_value(min + frac * (max - min), min, max, step), tx);
            }
        })
        .child(track);
    col().w_full().gap(2.0)
        .child(
            row().w_full().h(28.0).items_center()
                .child(text(label.to_owned()).font(TextStyle::new(13.0, 400.0)).color(WHITE))
                .child(el().grow(1.0))
                .child(text(readout).font(TextStyle::new(12.0, 400.0)).color(dim())),
        )
        .child(slider)
}

/// One panel section: fold header + gliding body; any press inside
/// makes it the section "All settings" opens (Dart `_lastUsed`).
fn panel_section(s: &State, id: &'static str, title: &str, body: El) -> El {
    let mut wrap = col().key(format!("panel-section-{id}"))
        .w_full()
        .on_any_press(move |s: &mut State, _b, _e, _tx: &mut Tx| {
            s.panel_last_section = id;
        })
        .child(fold_header(s, id, title));
    if let Some(body_wrap) = fold_body(s, id, body) {
        wrap = wrap.child(body_wrap);
    }
    wrap
}

fn panel_readout_row(label: &str, value: &str) -> El {
    row().w_full().h(36.0).items_center()
        .child(text(label.to_owned()).font(TextStyle::new(13.0, 400.0)).color(WHITE))
        .child(el().grow(1.0))
        .child(text(value.to_owned()).font(TextStyle::new(13.0, 400.0)).color(dim()))
}

/// The player settings panel (⚙, Dart `controls/player_panel.dart`
/// + `player_settings.dart`): Sound (video volume, app sounds),
/// Subtitles & audio (track lists, subtitle size, lift), Picture
/// (shader preset + quality, sharp video, hwdec; Troubleshooting
/// fold with the decoder/render readouts + Reload), Over the video
/// (notification style and chat pop-ups), Controls (player design, waiting
/// display, controls size, progress line, hidden bar buttons).
/// Footer: All settings (the last-used section's page) + Mark a
/// problem. Every row applies live through the same setters the
/// Settings page uses.
fn player_panel(s: &State, dark: bool) -> El {
    use starsync_core::settings_schema::{
        ChatPopups, ControlsSize, HwdecMode, NotifyStyle, OptionalControl, ShaderPreset,
        ShaderQuality, WaitDisplay,
    };

    let t = crate::view::theme(dark);
    let mut sections = col().key("panel-sections").w_full().gap(2.0);

    // Sound
    {
        let body = col().w_full()
            .child(
                row().w_full().h(36.0).items_center().gap(10.0)
                    .child(text("Volume").font(TextStyle::new(13.0, 400.0)).color(WHITE))
                    .child(el().grow(1.0))
                    .child(volume_bar(s, &t, dark, 140.0, "panel-volume"))
                    .child(text(format!("{:.0} %", s.volume)).font(TextStyle::new(12.0, 400.0)).color(dim())),
            )
            .child(panel_slider(
                s,
                &t,
                dark,
                "sound-volume",
                "App sounds",
                format!("{:.0} %", (s.settings.sound_volume * 100.0).round()),
                s.settings.sound_volume,
                0.0,
                1.0,
                0.01,
                panel_set_sound_volume,
            ));
        sections = sections.child(panel_section(s, "sound", "Sound", body));
    }

    // Subtitles & audio
    {
        let body = col().w_full()
            .child(text("Subtitles").font(TextStyle::new(12.0, 600.0)).color(dim()))
            .child(track_pick_rows(s, mpv_session::TrackKind::Sub, "panel-sub"))
            .child(text("Audio").font(TextStyle::new(12.0, 600.0)).color(dim()))
            .child(track_pick_rows(s, mpv_session::TrackKind::Audio, "panel-audio"))
            .child(panel_slider(
                s,
                &t,
                dark,
                "sub-scale",
                "Subtitle size",
                format!("{:.0} %", (s.settings.sub_scale * 100.0).round()),
                s.settings.sub_scale,
                0.5,
                2.0,
                0.05,
                panel_set_sub_scale,
            ))
            .child(toggle_switch(
                "panel-lift-subtitles",
                s.settings.lift_subtitles,
                "Subtitles above the controls",
                |s: &mut State| {
                    let on = !s.settings.lift_subtitles;
                    s.set_lift_subtitles_live(on);
                },
            ));
        sections = sections.child(panel_section(s, "subtitles", "Subtitles & audio", body));
    }

    // Picture
    {
        // Shader preset (Anime4K modes + Custom when files picked),
        // quality segmented under an Anime4K mode, software warning.
        let preset = s.settings.shader_preset;
        let has_custom = !s.settings.custom_shaders.is_empty();
        let options: Vec<ShaderPreset> = ShaderPreset::ALL
            .iter()
            .copied()
            .filter(|p| *p != ShaderPreset::Custom || has_custom || preset == ShaderPreset::Custom)
            .collect();
        let current = options.iter().position(|p| *p == preset).unwrap_or(0);
        let software = s
            .session
            .as_ref()
            .is_some_and(|ses| ses.surface().is_none() && ses.pixels().is_some());
        let mut shader_col = col().w_full().child(crate::view::settings::setting_row(
            "Upscaling shader",
            Some("Anime4K sharpens anime on your GPU, only you see it"),
            crate::view::settings::select_control(
                "shader-preset",
                options[current].label(),
                &t,
                move |s: &mut State, tx: &mut Tx| {
                    let cur = options.iter().position(|p| *p == s.settings.shader_preset).unwrap_or(0);
                    let next = options[(cur + 1) % options.len()];
                    s.set_shader_preset_live(next, tx.clock());
                },
            ),
            None,
            &t,
        ));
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
                    .child(text(label.to_owned()).font(type_::LABEL).color(if selected { WHITE } else { t.text }))
            };
            shader_col = shader_col.child(
                row().key("shader-quality").w_full().pt(4.0).justify_end().gap(6.0)
                    .child(seg("shader-quality-hq", "HQ", ShaderQuality::Hq))
                    .child(seg("shader-quality-fast", "Fast", ShaderQuality::Fast)),
            );
        }
        if software && preset != ShaderPreset::Off {
            shader_col = shader_col.child(
                text("Software rendering: shaders have no effect")
                    .key("panel-shader-warning")
                    .font(TextStyle::new(11.5, 400.0))
                    .color(WHITE),
            );
        }

        // Hwdec mode cycle + custom field under Custom.
        let hwdec_cur = HwdecMode::ALL.iter().position(|m| *m == s.settings.hwdec_mode).unwrap_or(0);
        let mut hwdec_col = col().w_full().child(crate::view::settings::setting_row(
            "Hardware decoding",
            Some("Decodes video on the GPU. Turn it off if the picture glitches or stays black"),
            crate::view::settings::select_control(
                "hwdec",
                HwdecMode::ALL[hwdec_cur].label(),
                &t,
                move |s: &mut State, _tx: &mut Tx| {
                    let cur = HwdecMode::ALL.iter().position(|m| m == &s.settings.hwdec_mode).unwrap_or(0);
                    s.set_hwdec_mode_live(HwdecMode::ALL[(cur + 1) % HwdecMode::ALL.len()]);
                },
            ),
            None,
            &t,
        ));
        if s.settings.hwdec_mode == HwdecMode::Custom {
            hwdec_col = hwdec_col.child(
                col().w_full().pt(4.0).child(crate::view::settings::text_field(
                    "hwdec-custom",
                    "mpv hwdec value (Enter applies)",
                    &s.hwdec_custom_text,
                    false,
                    &t,
                    |s: &mut State| {
                        s.on_hwdec_custom_edited();
                        &mut s.hwdec_custom_text
                    },
                    |s: &mut State, _tx: &mut Tx| s.apply_hwdec_custom_live(),
                )),
            );
        }

        let mut body = col().w_full().child(shader_col);
        #[cfg(target_os = "linux")]
        if !software {
            body = body.child(toggle_switch(
                "panel-inverse-tone-mapping",
                s.settings.inverse_tone_mapping,
                "Inverse tone mapping",
                |s: &mut State| {
                    let on = !s.settings.inverse_tone_mapping;
                    s.settings.set_inverse_tone_mapping(on);
                    if let Some(session) = &mut s.session {
                        session.set_inverse_tone_mapping(on);
                    }
                },
            )).child(
                text("Boost SDR highlights on HDR displays".to_owned())
                    .font(TextStyle::new(11.5, 400.0))
                    .color(t.text_secondary)
                    .wrap(),
            );
        }
        // Troubleshooting fold (Dart player_panel.dart:107-110: the
        // fold holds Sharp video + Hwdec; the decoder/render
        // readouts and Reload ride along here too).
        let hwdec_now = if s.hwdec.is_empty() { "—" } else { s.hwdec.as_str() };
        let render_mode = match &s.session {
            Some(ses) if ses.surface().is_some() => "GPU (zero-copy)",
            Some(ses) if ses.pixels().is_some() => "Software",
            _ => "—",
        };
        let trouble = col().w_full()
            .child(toggle_switch(
                "panel-sharp-video",
                s.settings.screen_res_video,
                "Sharp video and subtitles",
                |s: &mut State| {
                    let on = !s.settings.screen_res_video;
                    s.set_screen_res_video(on);
                },
            ))
            .child(hwdec_col)
            .child(panel_readout_row("Decoder in use", hwdec_now))
            .child(panel_readout_row("Render mode", render_mode))
            .child(
                row().w_full().h(36.0).items_center()
                    .child(
                        el().key("panel-reload")
                            .role("button")
                            .label("Reload video".to_owned())
                            .focusable(true)
                            .px(12.0)
                            .py(6.0)
                            .radius(8.0)
                            .fill(t.control_track)
                            .cursor(rune::Cursor::Pointer)
                            .hover(ix::HOVER)
                            .pressable()
                            .on_press(|s: &mut State, _tx: &mut Tx| s.reload_current())
                            .child(text("Reload video (Ctrl+R)").font(type_::LABEL).color(t.text)),
                    ),
            );
        let mut trouble_wrap = col().key("panel-troubleshooting").w_full()
            .child(fold_header(s, "troubleshooting", "Troubleshooting"));
        if let Some(wrap) = fold_body(s, "troubleshooting", trouble) {
            trouble_wrap = trouble_wrap.child(wrap);
        }
        body = body.child(trouble_wrap);
        sections = sections.child(panel_section(s, "picture", "Picture", body));
    }

    // Appearance controls live in Notifications and sounds.
    {
        let style_cur = NotifyStyle::ALL.iter().position(|m| *m == s.settings.notify_style).unwrap_or(0);
        let popups_cur = ChatPopups::ALL.iter().position(|m| *m == s.settings.chat_popups).unwrap_or(0);
        let body = col().w_full()
            .child(crate::view::settings::setting_row(
                "Notifications",
                Some("Toasts pop up bottom left"),
                crate::view::settings::select_control(
                    "notify-style",
                    NotifyStyle::ALL[style_cur].label(),
                    &t,
                    move |s: &mut State, _tx: &mut Tx| {
                        let cur = NotifyStyle::ALL.iter().position(|m| m == &s.settings.notify_style).unwrap_or(0);
                        s.settings.set_notify_style(NotifyStyle::ALL[(cur + 1) % NotifyStyle::ALL.len()]);
                    },
                ),
                None,
                &t,
            ))
            .child(crate::view::settings::setting_row(
                "Chat pop-ups",
                Some("Chat messages pop up like the rest; they are always in Chat & activity (Tab)"),
                crate::view::settings::select_control(
                    "chat-popups",
                    ChatPopups::ALL[popups_cur].label(),
                    &t,
                    move |s: &mut State, _tx: &mut Tx| {
                        let cur = ChatPopups::ALL.iter().position(|m| m == &s.settings.chat_popups).unwrap_or(0);
                        s.settings.set_chat_popups(ChatPopups::ALL[(cur + 1) % ChatPopups::ALL.len()]);
                    },
                ),
                None,
                &t,
            ));
        sections = sections.child(panel_section(s, "over-video", "Over the video", body));
    }

    // Controls
    {
        let wait_cur = WaitDisplay::ALL.iter().position(|d| *d == s.settings.wait_display).unwrap_or(0);
        let size_cur = ControlsSize::ALL.iter().position(|c| *c == s.settings.controls_size).unwrap_or(0);
        let mut body = col().w_full()
            .child(crate::view::settings::player_design(s, &t))
            .child(crate::view::settings::setting_row(
                "Waiting display",
                Some("How waiting for someone who is BRB shows over the paused video"),
                crate::view::settings::select_control(
                    "wait-display",
                    WaitDisplay::ALL[wait_cur].label(),
                    &t,
                    move |s: &mut State, _tx: &mut Tx| {
                        let cur = WaitDisplay::ALL.iter().position(|d| *d == s.settings.wait_display).unwrap_or(0);
                        s.settings.set_wait_display(WaitDisplay::ALL[(cur + 1) % WaitDisplay::ALL.len()]);
                    },
                ),
                None,
                &t,
            ))
            .child(crate::view::settings::setting_row(
                "Controls size",
                Some("Large makes the bar and its buttons a quarter bigger"),
                crate::view::settings::select_control(
                    "controls-size",
                    ControlsSize::ALL[size_cur].label(),
                    &t,
                    move |s: &mut State, _tx: &mut Tx| {
                        let cur = ControlsSize::ALL.iter().position(|c| *c == s.settings.controls_size).unwrap_or(0);
                        s.settings.set_controls_size(ControlsSize::ALL[(cur + 1) % ControlsSize::ALL.len()]);
                    },
                ),
                None,
                &t,
            ))
            .child(toggle_switch(
                "panel-progress-line",
                s.settings.progress_line,
                "Progress line when hidden",
                |s: &mut State| {
                    let on = !s.settings.progress_line;
                    s.settings.set_progress_line(on);
                },
            ));
        let mut buttons = col().w_full().gap(2.0)
            .child(text("Buttons in the bar (hidden ones are in the top bar's ⋯)")
                .font(TextStyle::new(12.0, 400.0)).color(dim()));
        for control in OptionalControl::ALL {
            let shown = !s.settings.hidden_controls.contains(&control);
            let key: &'static str = match control {
                OptionalControl::Chapters => "panel-bar-chapters",
                OptionalControl::Subtitles => "panel-bar-subtitles",
                OptionalControl::Audio => "panel-bar-audio",
                OptionalControl::Chat => "panel-bar-chat",
            };
            buttons = buttons.child(panel_toggle(
                key,
                shown,
                control.label(),
                move |s: &mut State| {
                    let now_shown = !s.settings.hidden_controls.contains(&control);
                    s.settings.set_control_shown(control, !now_shown);
                },
            ));
        }
        body = body.child(buttons);
        sections = sections.child(panel_section(s, "controls", "Controls", body));
    }

    col().key("player-panel")
        .w(312.0)
        .h_full()
        .padding(12.0)
        .gap(4.0)
        .fill(Color::srgba(0x18181CF5))
        .border(0.5, border_color())
        .role("dialog")
        .child(
            row().w_full().h(28.0).items_center().gap(10.0)
                .child(icon_text(glyphs::SETTINGS, 18.0, WHITE.alpha(0.7)))
                .child(text("Player settings").key("panel-title").font(TextStyle::new(14.0, 600.0)).color(WHITE))
                .child(el().grow(1.0))
                .child(
                    el().key("player-panel-close")
                        .role("button")
                        .label("Close (Esc)".to_owned())
                        .help("Close (Esc)".to_owned())
                        .focusable(true)
                        .px(8.0)
                        .py(6.0)
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .pressable()
                        .on_press(|s: &mut State| {
                            s.player_panel_open = false;
                        })
                        .child(icon_text(glyphs::CLOSE, 18.0, WHITE)),
                ),
        )
        .child(
            sections
                .grow(1.0)
                .min_h(0.0)
                .scroll(rune::ScrollSpec { stick_bottom: false }),
        )
        .child(
            row().w_full().items_center().gap(8.0)
                .child(
                    el().key("panel-all-settings")
                        .role("button")
                        .label("All settings".to_owned())
                        .focusable(true)
                        .px(8.0)
                        .py(6.0)
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .pressable()
                        .on_press(|s: &mut State, _tx: &mut Tx| s.open_panel_all_settings())
                        .child(
                            row().gap(4.0).items_center()
                                .child(text("All settings").font(type_::LABEL).color(WHITE))
                                .child(icon_text(glyphs::CHEVRON_RIGHT, 16.0, WHITE)),
                        ),
                )
                .child(el().grow(1.0))
                .child(
                    el().key("panel-mark-problem")
                        .role("button")
                        .label("Mark a problem".to_owned())
                        .help("Ctrl+Shift+B")
                        .focusable(true)
                        .px(8.0)
                        .py(6.0)
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .pressable()
                        .on_press(|s: &mut State| s.problem_open = true)
                        .child(text("Mark a problem").font(type_::LABEL).color(WHITE)),
                ),
        )
        .pop_in_anchored(rune::Vec2::new(1.0, 0.0))
}

/// A player-panel fold body, height-gliding like the settings
/// folds (Dart `SettingFold`'s `AnimatedSize`): clipped to the
/// eased fraction of its measured height while animating,
/// unmounted when settled closed.
fn fold_body(s: &State, id: &'static str, content: El) -> Option<El> {
    let open = !s.panel_folded.contains(&id);
    let progress = s.fold_progress(id, open);
    if !open && progress <= 0.001 {
        return None;
    }
    let measured = s.fold_measured_h(id);
    let inner = content.on_layout(move |s: &mut State, r: [f32; 4]| {
        s.set_fold_measured(id, r[3]);
    });
    let mut wrap = el().key(format!("panel-fold-body-{id}")).w_full().clip_rounded(0.0);
    if progress < 0.999 {
        wrap = wrap.h(measured * progress).child(inner.absolute(0.0, 0.0));
    } else {
        wrap = wrap.child(inner);
    }
    Some(wrap)
}

fn swap_bar(s: &State, t: &tok::Theme, vw: f32) -> El {
    let w = (vw - 24.0).clamp(240.0, 640.0);
    row().key("swap-row")
        .w(w)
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
        .child(
            // The link mode (Dart's picker, shared state): cycles
            // Through me → Everyone fetches it → Server fetches it.
            el().key("swap-link-mode")
                .role("button")
                .label(format!("Link way: {}", s.link_relay.handoff_way()))
                .focusable(true)
                .px(10.0)
                .py(6.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| {
                    s.link_relay = match s.link_relay {
                        starsync_core::LinkRelay::Me => starsync_core::LinkRelay::Direct,
                        starsync_core::LinkRelay::Direct => starsync_core::LinkRelay::Server,
                        starsync_core::LinkRelay::Server => starsync_core::LinkRelay::Me,
                    };
                })
                .child(text(s.link_relay.handoff_way().to_owned()).font(type_::LABEL).color(t.text)),
        )
        .child(
            el().key("swap-open")
                .role("button")
                .label("Open")
                .focusable(true)
                .px(12.0)
                .py(6.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(State::submit_swap)
                .child(text("Open").font(type_::LABEL).color(t.text)),
        )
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
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.diag("file dialog request: Open file (file)");
                    let options = rune::FileDialogOptions {
                        title: "Open file".to_owned(),
                        ..Default::default()
                    };
                    tx.open_file(options, |s: &mut State, result, tx| match result {
                        Ok(Some(path)) => {
                            s.diag("file dialog result: Open file picked");
                            s.swap_file_path(&path);
                        }
                        Ok(None) => s.diag("file dialog result: Open file cancelled"),
                        Err(e) => {
                            s.diag(&format!("file dialog result: Open file error: {e}"));
                            s.show_toast_at(tx.clock(), format!("Couldn't open the file picker: {e}"));
                        }
                    });
                })
                .child(text("Open file…").font(type_::LABEL).color(t.text)),
        )
}

/// Record the video area's laid-out size for render-target sizing and
/// chrome placement. A report of the same size (a move, or a pure
/// display-scale change) changes nothing the view reads, so it says
/// live-only instead of costing an extra view commit.
pub(crate) fn report_video_layout(s: &mut State, r: [f32; 4], tx: &mut Tx) {
    // First layout after a mount arms the 3 s hide countdown (Dart
    // ControlsFrame initState `_hideLater`).
    if s.last_pointer_at.is_none() {
        s.last_pointer_at = Some(tx.clock());
    }
    let size = (r[2], r[3]);
    if s.video_size == size {
        tx.live_only();
    } else {
        s.video_size = size;
    }
}

pub(crate) fn session_view(s: &State, cx: &mut Cx<State>, dark: bool) -> El {
    let t = crate::view::theme(dark);
    let (win_w, win_h) = cx.window_size();
    let vw = if s.video_size.0 > 0.0 { s.video_size.0 } else { win_w };
    let vh = if s.video_size.1 > 0.0 {
        s.video_size.1
    } else if s.fullscreen {
        win_h.max(1.0)
    } else {
        (win_h - 60.0).max(1.0)
    };
    let visible = s.transport_visible;
    let standard = s.standard_controls();
    let ui_scale = s.settings.controls_size.scale();
    let bottom_h = if visible {
        s.controls_height()
    } else if s.settings.progress_line {
        if standard { 2.0 } else { 3.0 }
    } else {
        0.0
    };

    let media: El = match &s.session {
        Some(session) if session.has_frame() => {
            if let Some(surface) = session.surface() {
                el()
                    .key("video")
                    .w_full()
                    .h_full()
                    .on_layout_tx(report_video_layout)
                    .native_surface(surface, SurfaceFit::Fit)
            } else if let Some(pixels) = session.pixels() {
                el()
                    .key("video")
                    .w_full()
                    .h_full()
                    .on_layout_tx(report_video_layout)
                    .pixels_fit(pixels, SurfaceFit::Fit)
            } else {
                el().w_full().h_full().center().child(text("loading…").font(type_::BODY).color(t.text_secondary))
            }
        }
        Some(_) => el().w_full().h_full().center().child(text("loading…").font(type_::BODY).color(t.text_secondary)),
        None => el().w_full().h_full().center().child(
            text(if s.local_play.is_some() {
                "loading…"
            } else {
                "nothing is playing yet — open a video from the room"
            })
            .font(type_::BODY)
            .color(t.text_secondary)
            .wrap(),
        ),
    };

    // Dart frame.dart:179: the player MouseRegion cursor is
    // `basic` when the controls show, `none` when they hide —
    // the cursor hides with the chrome (pin Cursor::Hidden).
    // Buttons/timeline keep their own Pointer on top.
    let mut stack = el().key("video-area")
        .w_full()
        .grow(1.0)
        .cursor(if visible { rune::Cursor::Default } else { rune::Cursor::Hidden })
        .fill(Color::BLACK)
        .on_layout_tx(report_video_layout)
        // Dart ControlsFrame's MouseRegion (frame.dart:175-191): the
        // player frame owns the controls' wake clock; a real move
        // restarts the 3 s hide countdown and leaving hides at once.
        .on_pointer_move_local(|s: &mut State, p, tx: &mut Tx| {
            let visible = s.transport_visible;
            s.note_video_pointer(tx.clock(), p.window_x, p.window_y);
            if visible == s.transport_visible {
                tx.live_only();
            }
        })
        .on_hover_change(|s: &mut State, inside: bool, tx: &mut Tx| {
            if inside {
                s.video_pointer_enter(tx.clock());
            } else if !s.any_overlay_open() {
                // A hold (open menu/panel, Dart ControlsFrame.hold)
                // blocks the exit-hide: opening a menu under the
                // pointer reports a frame leave here, but Dart's held
                // frame stays up (and wakes on release).
                s.video_pointer_exit();
            }
        })
        .pointer_buttons([PointerButton::Primary, PointerButton::Secondary])
        .on_drag(radial::drag)
        .on_press(|s: &mut State, tx: &mut Tx| {
            if tx.button() == PointerButton::Primary {
                s.video_primary_press(tx);
            }
        })
        .on_wheel(|s: &mut State, ev: rune::WheelEvent, tx: &mut Tx| s.video_wheel(&ev, tx.clock()))
        .child(media);

    if let Some(lines) = crate::danmaku::view(s, dark) {
        stack = stack.child(lines);
    }
    if let Some(card) = start_card(s) {
        stack = stack.child(card.absolute(0.0, 0.0));
    }

    if visible {
        stack = stack.child(top_bar(s, dark, vw).absolute(0.0, 0.0));
        if s.fullscreen && let Some(party) = super::party::fullscreen_party(s, &t, vw) {
            stack = stack.child(party);
        }
        stack = stack.child(
            (if standard {
                standard::bar(s, dark, vw)
            } else {
                bottom_buttons(s, dark, vw)
            })
                .absolute(0.0, (vh - bottom_h - if standard { 24.0 * ui_scale } else { 0.0 }).max(0.0))
                .w_full()
                .opacity(1.0)
                .transition(rune::Transition::opacity())
                .transition_motion(ease_tween(0.15), ease_tween(0.15)),
        );
    }
    // Timeline: the band while controls are up, else the 3 px line.
    // On live the band keeps its height when hidden (blank). With
    // "Progress line when hidden" off, no line renders at all.
    let show_timeline = visible || s.is_live() || s.settings.progress_line;
    if standard && !visible && s.settings.progress_line && !s.is_live() {
        stack = stack.child(standard::progress(s, dark).absolute(0.0, (vh - 2.0).max(0.0)));
    } else if !standard && show_timeline {
        let timeline_h = if visible || s.is_live() { 36.0 * ui_scale } else { 3.0 };
        stack = stack.child(
            timeline(s, dark, visible).absolute(0.0, (vh - timeline_h).max(0.0)).w_full(),
        );
    }

    // Volume flash readout (Dart `_volumeReadout` + `VolumeReadout`,
    // session_player.dart:720-730, volume.dart:144-177): a glass pill
    // under the top bar (topHeight 72 + 8), shown 1 s after a wheel or
    // arrow-key step or M, independent of the controls' visibility.
    if s.volume_flash_at.is_some() {
        let v = if s.muted { 0.0 } else { s.volume.clamp(0.0, 150.0) };
        let icon_glyph = if v <= 0.0 { glyphs::VOLUME_OFF } else { glyphs::VOLUME_ON };
        let icon_color = if v > 100.0 { VOLUME_BOOST } else { Color::WHITE };
        let (track, tick, thumb) = volume_bar_art(v, &t, dark, 96.0, "volume-readout-bar");
        let readout = glass(999.0)
            .key("volume-readout")
            .items_center()
            .pl(12.0)
            .pr(14.0)
            .py(4.0)
            .child(icon_text(icon_glyph, 20.0, icon_color).key("volume-readout-icon"))
            .child(el().w(8.0))
            .child(
                el().key("volume-readout-bar")
                    .w(96.0)
                    .h(24.0)
                    .items_center()
                    .child(track)
                    .child(tick)
                    .child(thumb),
            )
            .child(el().w(10.0))
            .child(
                text(format!("{} %", v.round()))
                    .key("volume-readout-percent")
                    .font(TextStyle::new(13.0, 400.0))
                    .color(Color::WHITE)
                    .w(44.0)
                    .align(rune::Align::End),
            );
        stack = stack.child(
            row().key("volume-readout-row")
                .w_full()
                .justify_center()
                .absolute(0.0, 72.0 + 8.0)
                .child(readout),
        );
    }

    // Out: the dim scrim over the picture + the centred out card
    // (Dart `OutScrim`/`OutCard`); the scrim takes no clicks, the
    // controls stay usable over it.
    if s.self_is_out() {
        stack = stack.child(
            el().key("out-scrim")
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(crate::view::argb(0x99000000))
                .a11y_hidden(),
        );
        if let Some(card) = out_card(s, dark, false) {
            stack = stack.child(
                row().w_full().h_full().justify_center().items_center().padding(16.0)
                    .absolute(0.0, 0.0)
                    .child(card),
            );
        }
    }

    // The waiting display card (Centre card / fading card modes).
    if let Some(card) = wait_card(s, dark, visible) {
        stack = stack.child(card);
    }

    // Status pill (centre above the bottom cluster) and the action
    // pills/card at the right (end card wins over the skip pill).
    // Out suppresses the pill: the card says it (player_status).
    if visible && !s.self_is_out() {
        if let Some(pill) = status_pill(s, vw) {
            stack = stack.child(
                row().w_full().justify_center()
                    .absolute(0.0, (vh - bottom_h - 52.0).max(0.0))
                    .child(pill),
            );
        }
    }
    if let Some(card) = end_card(s, dark) {
        let card_w = 400.0;
        stack = stack.child(
            card.absolute((vw - card_w - 12.0).max(0.0), (vh - bottom_h - 210.0).max(0.0)),
        );
    } else {
        let mut y = (vh - bottom_h - 52.0).max(0.0);
        let skip = s.skip_pill_showing().then(|| skip_pill(s)).flatten();
        for pill in [next_episode_pill(s), skip].into_iter().flatten() {
            stack = stack.child(
                row().w_full().justify_end().pr(12.0)
                    .absolute(0.0, y)
                    .child(pill),
            );
            y = (y - 42.0).max(0.0);
        }
    }

    // Change-video bar (above the bottom cluster).
    if s.swap_open && s.sync.is_some() {
        let t = crate::view::theme(dark);
        stack = stack.child(
            row().w_full().justify_center()
                .absolute(0.0, (vh - bottom_h - 96.0).max(0.0))
                .child(swap_bar(s, &t, vw)),
        );
    }

    // Quick chat (Enter): a centred box in the control bar's place,
    // sharing the panel's draft; Enter sends, Esc closes.
    if s.quick_chat_open && s.sync.is_some() {
        stack = stack.child(
            row().key("quick-chat-box").w_full().justify_center()
                .absolute(0.0, (vh - bottom_h - 58.0).max(0.0))
                .child(
                    glass(14.0).px(8.0).py(6.0)
                        .child(
                            rune::text_input(&s.chat_draft, type_::BODY)
                                .key("quick-chat-input")
                                .label("Quick chat")
                                .placeholder("Message…", WHITE.alpha(0.5))
                                .color(WHITE)
                                .w(420.0)
                                .h(34.0)
                                .px(10.0)
                                .single_line()
                                .on_edit(|s: &mut State| &mut s.chat_draft)
                                .on_submit(|s: &mut State, _tx: &mut Tx| s.submit_quick_chat()),
                        ),
                ),
        );
    }

    if let Some(preview) = up_next_preview(s, vw, vh) {
        stack = stack.child(preview);
    }

    // Menus: scrim + card anchored to their buttons.
    if s.more_menu_open {
        if let Some(menu) = more_menu(s) {
            stack = stack.child(
                el().key("more-menu-layer")
                    .scrim_fade()
                    .absolute(0.0, 0.0).w_full().h_full()
                    .child(
                        el().key("more-menu-scrim")
                            .absolute(0.0, 0.0).w_full().h_full()
                            .cursor(rune::Cursor::Default)
                            .on_press(|s: &mut State| {
                                s.more_menu_open = false;
                            }),
                    )
                    .child(menu.absolute((vw - 248.0 - 10.0).max(0.0), 80.0)),
            );
        }
    }
    if s.chapters_menu_open {
        if let Some(menu) = chapters_menu(s) {
            stack = stack.child(
                el().key("chapters-menu-layer")
                    .scrim_fade()
                    .absolute(0.0, 0.0).w_full().h_full()
                    .child(
                        el().key("chapters-menu-scrim")
                            .absolute(0.0, 0.0).w_full().h_full()
                            .cursor(rune::Cursor::Default)
                            .on_press(|s: &mut State| {
                                s.chapters_menu_open = false;
                            }),
                    )
                    .child(menu.absolute((vw - 248.0 - 10.0).max(0.0), 80.0)),
            );
        }
    }
    if let Some(kind) = s.track_menu {
        if let Some(menu) = track_menu(s, kind) {
            let mut rows = s.tracks.iter().filter(|t| t.ty == kind).count();
            if kind == mpv_session::TrackKind::Sub {
                let bili = s.page_request.bili.as_deref();
                rows += 1 + usize::from(s.room_captions.label(bili).is_some())
                    + usize::from(bili.is_some_and(|b| b.item().is_some()));
            }
            let card_h = rows.clamp(1, 12) as f32 * 38.0 + 12.0;
            stack = stack.child(
                el().key("track-menu-layer")
                    .scrim_fade()
                    .absolute(0.0, 0.0).w_full().h_full()
                    .child(
                        el().key("track-menu-scrim")
                            .absolute(0.0, 0.0).w_full().h_full()
                            .cursor(rune::Cursor::Default)
                            .on_press(|s: &mut State| {
                                s.track_menu = None;
                            }),
                    )
                    .child(
                        menu.absolute(
                            (vw - 248.0 - 12.0).max(0.0),
                            (vh - bottom_h - card_h - 8.0).max(0.0),
                        ),
                    ),
            );
        }
    }
    if s.queue_panel_open && s.sync.is_some() {
        // The Up next panel hangs under the NEXT chip, right edges
        // aligned (Dart LeafPopover topRight/bottomRight, spacing 8).
        stack = stack.child(
            el().key("queue-panel-layer")
                .scrim_fade()
                // The modal includes the scrim so drops anywhere reach Up next.
                .modal(true, |s: &mut State| s.close_queue_panel())
                .on_drop_files(State::drop_media_files)
                .on_drop_text(State::drop_media_text)
                .absolute(0.0, 0.0).w_full().h_full()
                .child(
                    el().key("queue-panel-scrim")
                        .absolute(0.0, 0.0).w_full().h_full()
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| {
                            s.close_queue_panel();
                        }),
                )
                .child(
                    crate::view::queue_panel::queue_panel(s, vw, vh)
                        .absolute((vw - 424.0 - 10.0).max(0.0), 80.0),
                ),
        );
    }
    if s.player_panel_open {
        // Dart: right edge, between the top bar and the bottom
        // controls (the gear stays reachable to close it). Not a
        // full-screen layer: the picture beside it stays over the
        // volume wheel (Dart puts the panel over `VolumeWheel`, so a
        // wheel on the bare picture still steps volume).
        let panel_h = (vh - 80.0 - bottom_h - 12.0).max(120.0);
        stack = stack.child(
            player_panel(s, dark)
                .h(panel_h)
                .absolute((vw - 312.0 - 12.0).max(0.0), 80.0),
        );
    }

    if let Some(wheel) = radial::wheel(s) {
        stack = stack.child(wheel);
    }

    // The screenshot area selection (S): topmost over everything,
    // video keeps playing under it for everyone else.
    if s.shot.is_some() {
        if let Some(overlay) = crate::view::shot_overlay::shot_overlay(s, vw, vh) {
            stack = stack.child(overlay);
        }
    }

    col().key("session-screen")
        .w_full()
        .h_full()
        .fill(Color::BLACK)
        .child(stack)
}
