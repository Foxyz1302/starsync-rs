//! The chat panel (Dart `shell/chat_panel.dart`): ONE merged log —
//! chat lines (avatar, coloured name, time, message) and, behind the
//! Activity FilterChip (default off), activity lines (14px icon,
//! coloured wording, HH:MM at right). Width is fixed at 340
//! (`ChatPanel.width`); the shell slides it in and out. The list
//! sticks to the bottom; lines come from the coordinator's merged
//! `feed_log` (feed frames + chat frames synthesized into feed lines).

use std::{borrow::Cow, cell::OnceCell, collections::HashMap, rc::Rc};
use rune::tok::{self, type_};
use rune::{Color, El, ScrollSpec, TextStyle, Tx, col, el, row, text, text_input};
use starsync_core::{FeedMessage, Presence};

use crate::state::State;
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction::PressFeedback;
use crate::view::party::{avatar_el, member_color, name_color};
use crate::view::{argb, primary};

/// `ChatPanel.width` (chat_panel.dart:22). The one source for the
/// panel width: the shell's layout reserve and the mini-player snap
/// area read it from here too.
pub(crate) const CHAT_PANEL_WIDTH: f32 = 340.0;

/// Icon, colour and wording of a member's feed action
/// (chat_panel.dart `feedStyle`, glyphs in `view::icons`).
/// `primary` is the theme accent (Dart `scheme.primary`).
pub(crate) fn feed_style(f: &FeedMessage, prim: Color) -> (&'static str, Color, String) {
    let target = f.target.as_deref().unwrap_or("");
    match f.action.as_str() {
        "join" | "in" => (glyphs::LOG_IN, argb(0xFF4CAF50), "joined".to_owned()),
        "leave" => {
            let reason = if f.reason == "grace" { " · lost signal too long" } else { "" };
            (glyphs::LOG_OUT, argb(0xFF9E9E9E), format!("left{reason}"))
        }
        "play" => (glyphs::PLAY, argb(0xFF4CAF50), "pressed play".to_owned()),
        "pause" => (glyphs::PAUSE, argb(0xFFFF9800), "paused".to_owned()),
        "brb" => {
            let text = if target.is_empty() {
                "is BRB".to_owned()
            } else {
                format!("waits for {target} (BRB)")
            };
            (glyphs::COFFEE, argb(0xFFFFC107), text)
        }
        "back" => (glyphs::HAND, argb(0xFF4CAF50), "is back".to_owned()),
        "continue" => {
            let text = if target.is_empty() {
                "went on without the others".to_owned()
            } else {
                format!("doesn't wait for {target}")
            };
            (glyphs::FAST_FORWARD, argb(0xFFFF9800), text)
        }
        "seek" => {
            let text = if f.reason == "live" { "went back to live" } else { "seeked" };
            (glyphs::FAST_FORWARD, prim, text.to_owned())
        }
        "swap" => {
            let text = if f.reason == "restore" { "put back what was playing" } else { "changed the media" };
            (glyphs::SWAP_HORIZ, prim, text.to_owned())
        }
        "gone" => (glyphs::CLOUD_OFF, argb(0xFFFF9800), "lost signal".to_owned()),
        // Dart `return` is Material cloud_done (cloud + check); the
        // pinned lucide 0.469.0 subset has no cloud-check glyph, so
        // the check alone stands in (flagged substitution).
        "return" => (glyphs::CHECK, argb(0xFF4CAF50), "is back".to_owned()),
        "afk" => (glyphs::MOON, argb(0xFF607D8B), "is AFK".to_owned()),
        "out" => {
            let why = match f.reason.as_str() {
                "minimised" => " · minimised",
                "closed" => " · closed the player",
                "continue" => " · the others went on",
                _ => "",
            };
            let who = if target.is_empty() {
                "is out".to_owned()
            } else {
                format!("set {target} out")
            };
            (glyphs::EYE_OFF, argb(0xFF607D8B), format!("{who}{why}"))
        }
        "queue-add" => (glyphs::LIST_PLUS, prim, format!("added {target} to Up next")),
        "queue-remove" => (glyphs::LIST_MINUS, argb(0xFF9E9E9E), format!("removed {target} from Up next")),
        "queue-skip" => {
            let why = if f.reason.is_empty() { String::new() } else { format!(" · {}", f.reason) };
            (glyphs::REDO, argb(0xFFFF9800), format!("skipped {target}{why}"))
        }
        "advance-cancel" => {
            let what = if target.is_empty() {
                String::new()
            } else {
                format!(" ({target} is off Up next)")
            };
            (glyphs::CANCEL, argb(0xFF9E9E9E), format!("cancelled what plays next{what}"))
        }
        "fetch-fail" => {
            let what = if target.is_empty() { "the video" } else { target };
            (glyphs::CLOUD_OFF, argb(0xFFF44336), format!("couldn't fetch {what}"))
        }
        _ => {
            let suffix = if target.is_empty() { String::new() } else { format!(" {target}") };
            (glyphs::INFO, argb(0xFF9E9E9E), format!("{}{suffix}", f.action))
        }
    }
}

/// The server's own lines (chat_panel.dart `serverFeedStyle`).
pub(crate) fn server_feed_style(f: &FeedMessage) -> (&'static str, Color, String) {
    match f.action.as_str() {
        "resume" => (glyphs::PLAY, argb(0xFF4CAF50), "Playback resumed".to_owned()),
        "finished" => (glyphs::STOP_CIRCLE, argb(0xFF9E9E9E), "Finished".to_owned()),
        "queue-skip" => {
            let why = if f.reason.is_empty() { String::new() } else { format!(" · {}", f.reason) };
            (glyphs::REDO, argb(0xFFFF9800), format!("Skipped {}{why}", f.target.as_deref().unwrap_or("")))
        }
        _ => (glyphs::PAUSE, argb(0xFFFF9800), "Waiting for a video to load".to_owned()),
    }
}

fn luminance(c: Color) -> f32 {
    0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b
}

fn contrast_ratio(a: Color, b: Color) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// [color] as text on [background] (widgets/contrast.dart
/// `readableOn`): itself at 4.5:1, else its lightness moved away
/// from the background's in 0.02 steps (hue/saturation kept), at
/// most 50 steps.
pub(crate) fn readable_on(color: Color, background: Color) -> Color {
    readable_on_min(color, background, 4.5)
}

pub(crate) fn readable_on_min(color: Color, background: Color, min: f32) -> Color {
    if contrast_ratio(color, background) >= min {
        return color;
    }
    let (mut h, mut s, mut l) = rgb_to_hsl(color);
    let up = luminance(background) < 0.5;
    for _ in 0..50 {
        l = (l + if up { 0.02 } else { -0.02 }).clamp(0.0, 1.0);
        let c = hsl_to_rgb(h, s, l);
        if contrast_ratio(c, background) >= min || l == 0.0 || l == 1.0 {
            return Color { a: color.a, ..c };
        }
    }
    let c = hsl_to_rgb(h, s, l);
    Color { a: color.a, ..c }
}

/// Text drawn on [background] (a letter avatar's initial; Dart
/// `textOn`): white while it reads (3:1, the large-text bar), else
/// whichever of white and `initialsDark` contrasts more.
pub(crate) fn text_on(background: Color) -> Color {
    let white = contrast_ratio(Color::WHITE, background);
    if white >= 3.0 {
        return Color::WHITE;
    }
    let dark = argb(0xFF1B1B1F);
    if white >= contrast_ratio(dark, background) {
        Color::WHITE
    } else {
        dark
    }
}

fn rgb_to_hsl(c: Color) -> (f32, f32, f32) {
    let (r, g, b) = (c.r, c.g, c.b);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if (max - min).abs() < f32::EPSILON {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r {
        (((g - b) / d).rem_euclid(6.0)) / 6.0
    } else if max == g {
        ((b - r) / d + 2.0) / 6.0
    } else {
        ((r - g) / d + 4.0) / 6.0
    };
    (h, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> Color {
    if s <= f32::EPSILON {
        return Color { r: l, g: l, b: l, a: 1.0 };
    }
    let m2 = if l <= 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let m1 = 2.0 * l - m2;
    let hue = |m1: f32, m2: f32, mut hh: f32| -> f32 {
        if hh < 0.0 {
            hh += 1.0;
        }
        if hh > 1.0 {
            hh -= 1.0;
        }
        if hh * 6.0 < 1.0 {
            m1 + (m2 - m1) * hh * 6.0
        } else if hh * 2.0 < 1.0 {
            m2
        } else if hh * 3.0 < 2.0 {
            m1 + (m2 - m1) * (2.0 / 3.0 - hh) * 6.0
        } else {
            m1
        }
    };
    Color {
        r: hue(m1, m2, h + 1.0 / 3.0),
        g: hue(m1, m2, h),
        b: hue(m1, m2, h - 1.0 / 3.0),
        a: 1.0,
    }
}

/// The feed line's clock (`_clock`: local `HH:MM`). DEVIATION: this
/// port has no timezone source without unsafe FFI (the workspace
/// forbids `unsafe_code`) or a new dependency, so stamps render in
/// UTC; unparsable stamps read their `HH:MM` fields literally, else
/// `--:--`.
pub(crate) fn feed_clock(at: &str) -> String {
    // UTC stamps already carry the displayed fields. Other time zones
    // still need the parser to convert them to UTC.
    if at.ends_with('Z')
        && let Some((_, time)) = at.split_once('T')
        && let Some(clock) = time.get(..5)
        && let [a, b, b':', c, d] = clock.as_bytes()
        && [a, b, c, d].into_iter().all(u8::is_ascii_digit)
    {
        return clock.to_owned();
    }
    if let Some(ms) = starsync_core::parse_iso8601_utc_ms(at) {
        let rem = ms.rem_euclid(86_400_000);
        return format!("{:02}:{:02}", rem.div_euclid(3_600_000), rem.rem_euclid(3_600_000).div_euclid(60_000));
    }
    if let Some((_, time)) = at.split_once('T')
        && let Some(clock) = time.get(..5)
        && let [a, b, b':', c, d] = clock.as_bytes()
        && [a, b, c, d].into_iter().all(u8::is_ascii_digit)
    {
        return clock.to_owned();
    }
    "--:--".to_owned()
}

pub(crate) fn chat_panel(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let show_activity = s.show_activity;

    let feed = s.sync.as_ref().map_or(&[][..], |side| side.coord.feed_log());
    let shown: Rc<[_]> = feed.iter().enumerate()
        .filter_map(|(i, entry)| (show_activity || entry.action == "chat").then_some(i))
        .collect();
    let list = if shown.is_empty() {
        col().key("chat-empty-wrap").w_full().grow(1.0).min_h(0.0).center().child(
            text(if show_activity { "Nothing yet" } else { "No messages yet" }.to_owned())
                .key("chat-empty")
                .font(TextStyle::new(12.0, 400.0))
                .color(t.text_secondary),
        )
    } else {
        let side = s.sync.as_ref().expect("nonempty feed");
        let base = side.coord.feed_base();
        let mut members = HashMap::new();
        if let Some(state) = side.coord.last_state() {
            for (i, member) in state.members.iter().enumerate() {
                members.entry(member.id.clone()).or_insert((i, OnceCell::new()));
            }
        }
        let theme = *t;
        let keys = shown.clone();
        let rows = col().key("chat-rows").w_full().gap(2.0)
            .growth(rune::GrowthSpec::default())
            .virtual_rows(
                shown.len(), 46.0,
                move |_: &State, index| Cow::Owned(format!("chat-arrival-{}", base + keys[index] as u64)),
                move |s: &State, index| {
                    let Some(side) = &s.sync else { return el() };
                    if side.coord.feed_base() != base { return el(); }
                    let Some(entry) = side.coord.feed_log().get(shown[index]) else { return el() };
                    let line = if entry.action == "chat" {
                        let actor = entry.actor_id.as_deref().unwrap_or("");
                        let member = members.get(actor).and_then(|(i, colors)| {
                            let m = side.coord.last_state()?.members.get(*i)?;
                            if m.id != actor { return None; }
                            let (color, readable) = *colors.get_or_init(|| {
                                let color = member_color(m);
                                (color, readable_on(color, theme.card))
                            });
                            Some((m, color, readable))
                        });
                        chat_row(s, &theme, member, entry, index)
                    } else {
                        activity_row(&theme, entry, prim, index)
                    };
                    // Keep the display-index keys used by menus and avatar anchors.
                    col().w_full().child(line)
                },
            );
        col().key("chat-list").w_full().px(12.0).py(8.0)
            .grow(1.0).min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: true })
            .child(rows)
    };

    col()
        .key("chat-panel")
        .w(CHAT_PANEL_WIDTH)
        .h_full()
        .fill(t.card)
        .child(
            row().key("chat-header").w_full().px(16.0).pt(8.0).pr(4.0).gap(8.0).items_center()
                .child(text("Chat").key("chat-title").font(TextStyle::new(14.0, 600.0)).color(t.text))
                .child(el().grow(1.0).a11y_hidden())
                .child(
                    el().key("chat-activity")
                        .role("button")
                        .label("Activity".to_owned())
                        .help("Show joins, BRBs, seeks and other activity")
                        .focusable(true)
                        .a11y_selected(show_activity)
                        .px(10.0)
                        .py(4.0)
                        .radius(16.0)
                        .fill(if show_activity { prim.alpha(0.25) } else { t.control_track })
                        .cursor(rune::Cursor::Pointer)
                        .hover(crate::view::interaction::HOVER)
                        .pressable()
                        .on_press(|s: &mut State| s.show_activity = !s.show_activity)
                        .child(text("Activity").font(TextStyle::new(12.0, 400.0)).color(if show_activity { prim } else { t.text_secondary })),
                )
                .child(
                    el().key("chat-close")
                        .role("button")
                        .label("Close (Tab)".to_owned())
                        .help("Close (Tab)".to_owned())
                        .focusable(true)
                        .px(7.0)
                        .py(6.0)
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(crate::view::interaction::HOVER)
                        .pressable()
                        .on_press(|s: &mut State| s.close_chat())
                        .child(icon_text(glyphs::CLOSE, 16.0, t.text)),
                ),
        )
        .child(list)
        .child(
            row().key("chat-input-row").w_full().gap(8.0).items_center().padding(12.0)
                .child(
                    text_input(&s.chat_draft, type_::BODY)
                        .key("chat-input")
                        .label("Message")
                        .placeholder("Message (Enter)", t.text_secondary)
                        .color(t.text)
                        .h(36.0)
                        .py(9.0)
                        .px(12.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .radius(12.0)
                        .fill(t.control_track)
                        .single_line()
                        .on_edit(|s: &mut State| &mut s.chat_draft)
                        .on_submit(|s: &mut State, _tx: &mut rune::Tx| {
                            s.send_chat_draft();
                        }),
                )
                .child(
                    el().key("chat-send")
                        .role("button")
                        .label("Send")
                        .help("Send")
                        .focusable(true)
                        .px(10.0)
                        .py(8.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .cursor(rune::Cursor::Pointer)
                        .hover(crate::view::interaction::HOVER)
                        .pressable()
                        .on_press(|s: &mut State| s.send_chat_draft())
                        .center()
                        .child(icon_text(glyphs::SEND, 16.0, t.text)),
                ),
        )
}

/// A chat line (chat_panel.dart `ActivityRow` chat branch): avatar,
/// name in the member's readable colour + time, then the message.
fn chat_row(
    s: &State,
    t: &tok::Theme,
    sender: Option<(&starsync_core::Member, Color, Color)>,
    entry: &FeedMessage,
    index: usize,
) -> El {
    let actor_id = entry.actor_id.as_deref().unwrap_or("");
    let member = sender.map(|(m, _, _)| m);
    let name = if entry.actor.is_empty() { "?" } else { entry.actor.as_str() };
    let (color, readable) = match sender {
        Some((_, color, readable)) => (color, readable),
        None => {
            let color = name_color(name);
            (color, readable_on(color, t.card))
        }
    };
    let image = member.and_then(|m| m.avatar_hash.as_deref()).and_then(|h| s.member_avatar(h));
    let presence = member.map(|m| m.presence_parsed()).unwrap_or(Presence::In);
    let avatar = avatar_el(
        format!("feed-avatar-{index}"),
        name,
        color,
        image,
        presence,
        false,
        false,
        s.settings.badge_style == starsync_core::settings_schema::BadgeStyle::Words,
        s.settings.avatar_circle,
        34.0,
        false,
        false,
        false,
    );
    let avatar = if member.is_none() {
        avatar
    } else {
        let id = actor_id.to_owned();
        crate::view::party::avatar_hover_overlay(
            avatar.on_press(move |s: &mut State| {
                s.select_member(&id);
                s.person_chat_row = Some(index);
            }),
            34.0,
            s.settings.avatar_circle,
        )
    };
    let menu_text = entry.reason.clone();
    row().key(format!("feed-line-{index}"))
        .w_full()
        .py(6.0)
        .gap(10.0)
        .items_start()
        .on_secondary_press(move |s: &mut State, p, _tx: &mut Tx| {
            s.open_chat_menu_at(p.x, p.y, menu_text.clone());
        })
        .child(avatar)
        .child(
            col().grow(1.0).min_w(0.0).gap(1.0)
                .child(
                    row().gap(6.0).items_center()
                        .child(
                            text(name.to_owned())
                                .key(format!("feed-name-{index}"))
                                .truncate()
                                .font(TextStyle::new(13.0, 700.0))
                                .color(readable),
                        )
                        .child(
                            text(feed_clock(&entry.at))
                                .key(format!("feed-time-{index}"))
                                .font(TextStyle::new(11.0, 400.0))
                                .color(t.text_secondary),
                        ),
                )
                .child(
                    text(entry.reason.clone())
                        .key(format!("feed-text-{index}"))
                        .w_full()
                        .wrap()
                        .font(TextStyle::new(13.0, 400.0))
                        .color(t.text),
                ),
        )
}

/// An activity line (chat_panel.dart `ActivityRow` non-chat branch):
/// 8px inset, 14px icon, the wording, HH:MM at the right.
fn activity_row(t: &tok::Theme, entry: &FeedMessage, prim: Color, index: usize) -> El {
    let (glyph, color, wording) = if entry.actor == "server" {
        server_feed_style(entry)
    } else {
        feed_style(entry, prim)
    };
    let line = if entry.actor == "server" {
        wording
    } else {
        format!("{} {}", entry.actor, wording)
    };
    row().key(format!("feed-line-{index}"))
        .w_full()
        .py(4.0)
        .items_center()
        .child(el().w(8.0).a11y_hidden())
        .child(icon_text(glyph, 14.0, color).key(format!("feed-icon-{index}")))
        .child(el().w(8.0).a11y_hidden())
        .child(
            text(line)
                .key(format!("feed-text-{index}"))
                .grow(1.0)
                .min_w(0.0)
                .wrap()
                .font(TextStyle::new(12.0, 400.0))
                .color(t.text_secondary),
        )
        .child(
            text(feed_clock(&entry.at))
                .key(format!("feed-time-{index}"))
                .font(TextStyle::new(11.0, 400.0))
                .color(t.text_secondary),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(action: &str, actor: &str, target: Option<&str>, reason: &str) -> FeedMessage {
        FeedMessage {
            action: action.to_owned(),
            actor: actor.to_owned(),
            target: target.map(str::to_owned),
            reason: reason.to_owned(),
            ..FeedMessage::default()
        }
    }

    #[test]
    fn feed_style_mapping_matches_dart() {
        let prim = argb(0xFFD0BCFF);
        let cases: Vec<(&str, &str, Option<&str>, &str, &str, &str)> = vec![
            ("join", "Ann", None, "", "joined", glyphs::LOG_IN),
            ("leave", "Ann", None, "grace", "left · lost signal too long", glyphs::LOG_OUT),
            ("play", "Ann", None, "", "pressed play", glyphs::PLAY),
            ("pause", "Ann", None, "", "paused", glyphs::PAUSE),
            ("brb", "Ann", None, "", "is BRB", glyphs::COFFEE),
            ("brb", "Ann", Some("Bob"), "", "waits for Bob (BRB)", glyphs::COFFEE),
            ("back", "Ann", None, "", "is back", glyphs::HAND),
            ("continue", "Ann", Some("Bob"), "", "doesn't wait for Bob", glyphs::FAST_FORWARD),
            ("continue", "Ann", None, "", "went on without the others", glyphs::FAST_FORWARD),
            ("seek", "Ann", None, "live", "went back to live", glyphs::FAST_FORWARD),
            ("seek", "Ann", None, "", "seeked", glyphs::FAST_FORWARD),
            ("swap", "Ann", None, "restore", "put back what was playing", glyphs::SWAP_HORIZ),
            ("gone", "Ann", None, "", "lost signal", glyphs::CLOUD_OFF),
            ("return", "Ann", None, "", "is back", glyphs::CHECK),
            ("afk", "Ann", None, "", "is AFK", glyphs::MOON),
            ("out", "Ann", Some("Bob"), "closed", "set Bob out · closed the player", glyphs::EYE_OFF),
            ("queue-add", "Ann", Some("Ep 1"), "", "added Ep 1 to Up next", glyphs::LIST_PLUS),
            ("queue-remove", "Ann", Some("Ep 1"), "", "removed Ep 1 from Up next", glyphs::LIST_MINUS),
            ("queue-skip", "Ann", Some("Ep 1"), "gone", "skipped Ep 1 · gone", glyphs::REDO),
            ("advance-cancel", "Ann", Some("Ep 1"), "", "cancelled what plays next (Ep 1 is off Up next)", glyphs::CANCEL),
            ("fetch-fail", "Ann", Some("Ep 1"), "", "couldn't fetch Ep 1", glyphs::CLOUD_OFF),
            ("mystery", "Ann", Some("x"), "", "mystery x", glyphs::INFO),
        ];
        for (action, actor, target, reason, want_text, want_icon) in cases {
            let f = feed(action, actor, target, reason);
            let (icon, _color, text) = feed_style(&f, prim);
            assert_eq!(text, want_text, "{action}");
            assert_eq!(icon, want_icon, "{action}");
        }
        // Server lines (actor == "server" routes here in the row).
        let (icon, _, text) = server_feed_style(&feed("resume", "server", None, ""));
        assert_eq!((icon, text.as_str()), (glyphs::PLAY, "Playback resumed"));
        let (icon, _, text) = server_feed_style(&feed("finished", "server", None, ""));
        assert_eq!((icon, text.as_str()), (glyphs::STOP_CIRCLE, "Finished"));
        let (icon, _, text) = server_feed_style(&feed("queue-skip", "server", Some("Ep 1"), "gone"));
        assert_eq!((icon, text.as_str()), (glyphs::REDO, "Skipped Ep 1 · gone"));
        let (icon, _, text) = server_feed_style(&feed("whatever", "server", None, ""));
        assert_eq!((icon, text.as_str()), (glyphs::PAUSE, "Waiting for a video to load"));
    }

    #[test]
    fn readable_on_lifts_dark_colours_only() {
        let bg = argb(0xFF1B1B1F);
        let dark = argb(0xFF311B92); // deep purple: unreadable on the panel
        let lifted = readable_on(dark, bg);
        assert!(contrast_ratio(lifted, bg) >= 4.5, "lifted to readable: {lifted:?}");
        let bright = argb(0xFFFFEB3B);
        assert_eq!(readable_on(bright, bg), bright, "already readable stays itself");
    }

    #[test]
    fn feed_clock_formats_hh_mm() {
        let s = feed_clock("2026-12-16T19:30:44.933Z");
        assert_eq!(s, "19:30");
        assert_eq!(feed_clock("2026-12-16T19:30:44+02:00"), "17:30");
        assert_eq!(&s[2..3], ":");
        assert!(s.chars().take(2).all(|c| c.is_ascii_digit()));
        assert_eq!(feed_clock("unknownT07:25"), "07:25");
        assert_eq!(feed_clock("unknownT13:41:59Z"), "13:41");
        assert_eq!(feed_clock("unknownT07:☃"), "--:--");
        assert_eq!(feed_clock("garbage"), "--:--");
        assert_eq!(feed_clock("2026-12-16 09:05:00"), "09:05", "literal fields for odd stamps");
    }

    #[test]
    fn panel_width_is_the_dart_340() {
        assert_eq!(CHAT_PANEL_WIDTH, 340.0);
    }
}
