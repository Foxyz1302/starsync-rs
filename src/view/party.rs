//! The party strip and the person panel.
//!
//! Fidelity (Dart `shell/party_strip.dart`, `shell/person_card.dart`):
//! one chip per member — coloured initial, name, a standing badge
//! (BRB/AFK/out/reconnecting/can't play/loading), the host medal —
//! and a click pins the person's card with the same actions the Dart
//! members card offers (`memberActions`): Don't wait for / Wait for,
//! Back, Set out, Nudge. `in` is only ever sent for oneself (the
//! protocol forbids it on others).

use rune::tok::{self, type_};
use rune::{Color, El, TextStyle, Tx, col, el, row, text};
use starsync_core::{Member, Presence};
use starsync_core::protocol::clean_member_color;

use crate::state::{Place, ShellTab, State};
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::{PopTransition, argb, primary};
use leaf_ui::fade_in_image;


/// The member's colour: their wire `#rrggbb` when valid, else a
/// stable hash-of-name pick from the palette.
pub(crate) fn member_color(member: &Member) -> Color {
    if let Some(raw) = &member.color {
        let cleaned = clean_member_color(raw);
        if cleaned.len() == 7 {
            let hex = u32::from_str_radix(&cleaned[1..], 16).unwrap_or(0);
            let channel = |shift: u32| rune::color::srgb_decode(((hex >> shift) & 0xff) as f32 / 255.0);
            return Color {
                r: channel(16),
                g: channel(8),
                b: channel(0),
                a: 1.0,
            };
        }
    }
    name_color(&member.name)
}

/// Dart `colorForName` (avatar.dart:114-132): a stable pick from
/// Flutter's Material palette by the UTF-16 code-unit hash (masked).
pub(crate) fn name_color(name: &str) -> Color {
    const PALETTE: [u32; 10] = [
        0xFF009688, // teal
        0xFFFF9800, // orange
        0xFFE91E63, // pink
        0xFF2196F3, // blue
        0xFF4CAF50, // green
        0xFF3F51B5, // indigo
        0xFFFFC107, // amber
        0xFF00BCD4, // cyan
        0xFFF44336, // red
        0xFF673AB7, // deepPurple
    ];
    let mut hash: u32 = 0;
    for unit in name.encode_utf16() {
        hash = (hash.wrapping_mul(31).wrapping_add(u32::from(unit))) & 0x7fff_ffff;
    }
    argb(PALETTE[(hash as usize) % PALETTE.len()])
}



fn initial(name: &str) -> String {
    name.trim()
        .chars()
        .next()
        .map(|ch| ch.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "?".to_owned())
}

/// Contrast-aware initial colour: dark letter on pale member
/// colours, white otherwise (Dart `avatar.dart` initial fg flips).
fn initial_color(color: Color) -> Color {
    let lum = 0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b;
    if lum > 0.30 {
        Color { r: 0.08, g: 0.08, b: 0.09, a: 1.0 }
    } else {
        Color::WHITE
    }
}

/// A `#rrggbb` wire colour as a Rune colour (the member_colour path
/// for the stored profile colour when offline).
pub(crate) fn color_from_wire(wire: &str) -> Option<Color> {
    let cleaned = clean_member_color(wire);
    if cleaned.len() != 7 {
        return None;
    }
    let hex = u32::from_str_radix(&cleaned[1..], 16).ok()?;
    let channel = |shift: u32| rune::color::srgb_decode(((hex >> shift) & 0xff) as f32 / 255.0);
    Some(Color { r: channel(16), g: channel(8), b: channel(0), a: 1.0 })
}

/// The standing badge tile's colour per presence (Dart
/// `StateBadge.glyphColor`: BRB #E8C77A, AFK #9FB3C8, Out #A0A0A8,
/// through Rune's sRGB decode).
pub(crate) fn presence_badge_color(presence: Presence) -> Color {
    let (r, g, b) = match presence {
        Presence::Brb => (0xE8, 0xC7, 0x7A),
        Presence::Afk => (0x9F, 0xB3, 0xC8),
        _ => (0xA0, 0xA0, 0xA8),
    };
    let channel = |v: u32| rune::color::srgb_decode(v as f32 / 255.0);
    Color { r: channel(r), g: channel(g), b: channel(b), a: 1.0 }
}

/// Dart `badgeSize` (avatar.dart:507): the standing tile for an
/// avatar of `avatar` px.
pub(crate) fn badge_size(avatar: f32) -> f32 {
    (avatar * 0.42).clamp(12.0, 19.0)
}

/// Hover overlay for a clickable avatar, layered above the picture
/// (InkWell-style 8% white overlay; the paint-only hover group keeps
/// it commit-free).
pub(crate) fn avatar_hover_overlay(av: El, size: f32, circle: bool) -> El {
    let radius = if circle { size / 2.0 } else { size * 0.22 };
    av.hover_group().child(
        el().absolute(0.0, 0.0).size(size, size).radius(radius)
            .fill(Color::TRANSPARENT)
            .group_fill(ix::HOVER)
            .a11y_hidden(),
    )
}

/// Loading progress for an avatar's edge ring (Dart `loadProgressOf`):
/// while [member] loads, its buffer against what the group needs now
/// (`buffer_need_at`, 0..1); `None` when not loading or nothing is
/// needed (the arc spins instead).
pub(crate) fn loading_progress(
    member: &Member,
    loading: bool,
    state: Option<&starsync_core::StateBroadcast>,
    server_now_ms: i64,
) -> Option<f32> {
    if !loading {
        return None;
    }
    let state = state?;
    let need = starsync_core::sync_rules::buffer_need_at(state, server_now_ms);
    if need <= 0.0 {
        return None;
    }
    Some((member.buffered / need).clamp(0.0, 1.0) as f32)
}

/// Centre-line length of a [bw]-wide border ring inside a `size`
/// square with corner [radius] (matches Rune's `ring_arc`: straight
/// edges plus quarter-circle corners).
fn ring_perimeter(size: f32, radius: f32, bw: f32) -> f32 {
    let r = radius.min(size * 0.5);
    let rc = (r - bw * 0.5).max(0.0);
    let straight = (size - bw - 2.0 * rc).max(0.0);
    straight * 4.0 + std::f32::consts::TAU * rc
}

/// The loading/reconnecting ring on an avatar's edge (Dart
/// `AvatarEdge`): a white run from the top of the outline as long as
/// the buffer share when known, else a short white arc going round
/// (22% of the perimeter, 1.6 s/rev), or an amber arc reconnecting
/// (28%, 1.4 s/rev), each over a 4 pt black-45% underlay. Drawn as
/// two coincident dashed border rings (underlay + colour) inside a
/// horizontally mirrored container: the dash-phase loop marches
/// anticlockwise and the mirror turns it clockwise while the
/// top-centre start stays put.
fn avatar_edge_ring(
    size: f32,
    radius: f32,
    gone: bool,
    loading: bool,
    progress: Option<f32>,
) -> Option<El> {
    const STROKE: f32 = 2.5;
    const HALO: f32 = 4.0;
    let (fraction, color, period) = if gone {
        (0.28_f32, argb(0xFFFFC107), Some(1.4_f64))
    } else if loading {
        match progress.filter(|p| *p > 0.0) {
            Some(p) => (p.clamp(0.0, 1.0), Color::WHITE, None),
            None => (0.22_f32, Color::WHITE, Some(1.6_f64)),
        }
    } else {
        return None;
    };
    let perimeter = ring_perimeter(size, radius, STROKE);
    let dash = (fraction * perimeter).clamp(0.0, perimeter);
    let gap = (perimeter - dash).max(0.0);
    // Dart starts at the top middle; Rune's dash pattern starts where
    // the top edge leaves its top-left corner (x = radius).
    let top_mid = (size * 0.5 - radius.min(size * 0.5)).max(0.0);
    let phase = (dash - top_mid).rem_euclid(perimeter.max(1e-3));
    // The halo is inset 0.75 pt further so both rings share one centre line.
    let inset = (HALO - STROKE) * 0.5;
    let ring_size = size + inset * 2.0;
    let dash_phase = |mut e: El| {
        e = e.border_dash(dash, gap).border_dash_phase(phase);
        if let Some(period) = period {
            e = e.looping(rune::LoopSpec::dash_phase(period));
        }
        e
    };
    let underlay = dash_phase(
        el().key("avatar-loading-underlay")
            .absolute(0.0, 0.0)
            .size(ring_size, ring_size)
            .radius(radius + inset)
            .border(HALO, Color::BLACK.alpha(0.45)),
    );
    let line = dash_phase(
        el().key("avatar-loading")
            .absolute(inset, inset)
            .size(size, size)
            .radius(radius)
            .border(STROKE, color),
    );
    Some(
        el().absolute(-inset, -inset)
            .size(ring_size, ring_size)
            .scale_xy(-1.0, 1.0)
            .a11y_hidden()
            .child(underlay)
            .child(line),
    )
}

/// One person's avatar (Dart `StatusAvatar`, avatar.dart:285-392):
/// their picture filling the shape when fetched, else the initial
/// on their colour; AFK/Out darken the picture (0.62 black); the
/// host wears a tilted amber medal top-left, the one passing the
/// video on a tower badge bottom-left, an error a red "!" top-right;
/// BRB/AFK/Out wear the dark state tile a third over the
/// bottom-right corner (cup / "Zz" / eye-off icons, or words per
/// Settings → Party → Badges). Loading/reconnecting draw an edge
/// ring along the shape (`AvatarEdge`); [avatar_el] is the unknown
/// loading-progress form kept for callers without a session state.
/// The tower glyph is `server` (lucide's radio-tower is not in the
/// bundled subset font and no regen tooling lives in this repo).
#[allow(clippy::too_many_arguments)]
pub(crate) fn avatar_el(
    key: String,
    name: &str,
    color: Color,
    image: Option<&rune::Image>,
    presence: Presence,
    gone: bool,
    error: bool,
    words: bool,
    circle: bool,
    size: f32,
    host: bool,
    relaying: bool,
    loading: bool,
) -> El {
    avatar_el_with_progress(
        key, name, color, image, presence, gone, error, words, circle, size, host, relaying,
        loading, None,
    )
}

/// [`avatar_el`] with the loading buffer share (`loadProgressOf`) for
/// the edge run: `Some(share)` draws a white run from the top as long
/// as the buffered share, `None` (or zero) spins the short arc.
#[allow(clippy::too_many_arguments)]
pub(crate) fn avatar_el_with_progress(
    key: String,
    name: &str,
    color: Color,
    image: Option<&rune::Image>,
    presence: Presence,
    gone: bool,
    error: bool,
    words: bool,
    circle: bool,
    size: f32,
    host: bool,
    relaying: bool,
    loading: bool,
    progress: Option<f32>,
) -> El {
    let radius = if circle { size / 2.0 } else { size * 0.22 };
    let img_prefix = format!("{key}-img");
    let mut av = el().key(key)
        .role("button")
        .label(name.to_owned())
        .focusable(true)
        .size(size, size)
        .radius(radius)
        .fill(color)
        // InkWell pressed feedback: the overlay shows on the letter tile,
        // the brightness dim covers picture avatars where it would sit
        // behind the image.
        .press(ix::PRESS)
        .press_brightness(0.86)
        .press_motion(ix::press_down(), ix::press_up());
    if let Some(image) = image {
        // Clip the picture alone. The ring and corner badges overhang it.
        av = av.child(
            el().absolute(0.0, 0.0).size(size, size).clip_rounded(radius)
                .child(fade_in_image(image, img_prefix, rune::SurfaceFit::Fill)),
        );
    } else {
        av = av.child(
            el().absolute(0.0, 0.0).size(size, size).center().a11y_hidden()
                .child(
                    text(initial(name))
                        .font(TextStyle::new(size * 0.42, 600.0))
                        .color(initial_color(color)),
                ),
        );
    }
    // AFK/Out darken the picture itself (never transparency).
    if presence.is_out() {
        av = av.child(
            el().key("avatar-shade")
                .absolute(0.0, 0.0)
                .size(size, size)
                .radius(radius)
                .fill(Color::BLACK.alpha(0.62))
                .a11y_hidden(),
        );
    }
    if let Some(ring) = avatar_edge_ring(size, radius, gone, loading, progress) {
        av = av.child(ring);
    }
    let mark = (size * 0.42).clamp(10.0, 24.0);
    if host {
        av = av.child(
            el().key("host-crown")
                .absolute(-4.0, -6.0)
                .rotate(-0.4)
                .a11y_hidden()
                .child(icon_text(glyphs::AWARD, mark, argb(0xFFFFC107))),
        );
    }
    if relaying {
        av = av.child(
            el().key("relay-badge")
                .absolute(-3.0, size - mark + 3.0)
                .size(mark, mark)
                .radius(mark / 2.0)
                .fill(Color { r: 0.008, g: 0.008, b: 0.01, a: 1.0 })
                .center()
                .a11y_hidden()
                .child(icon_text(glyphs::SERVER, mark * 0.8, argb(0xFF40C4FF))),
        );
    }
    if let Some(p) = if gone { None } else { Some(presence) }.filter(|p| *p != Presence::In) {
        let glyph_color = presence_badge_color(p);
        let tile = badge_size(size);
        // A third over the bottom-right corner (avatar.dart:384-391).
        let at = size - tile * (2.0 / 3.0);
        let mut tile_el = el().key(format!("state-{}", p.wire()))
            .absolute(at, at)
            .h(tile)
            .radius(tile * 0.3)
            .fill(argb(0xFF1C1C21))
            .border(1.0, argb(0xCC000000))
            .center()
            .a11y_hidden();
        if !words {
            // Dart `StateBadge` wraps its glyph in Tooltip(label(presence)).
            tile_el = tile_el.help(match p {
                Presence::Brb => "BRB",
                Presence::Afk => "AFK",
                _ => "Out",
            });
        }
        if words {
            tile_el = tile_el.px(tile * 0.24).child(
                text(match p {
                    Presence::Brb => "BRB",
                    Presence::Afk => "AFK",
                    _ => "Out",
                }.to_owned())
                .font(TextStyle::new(tile * 0.56, 800.0))
                .color(glyph_color),
            );
        } else {
            let g = tile * 0.68;
            let glyph_el = match p {
                Presence::Brb => icon_text(glyphs::COFFEE, g, glyph_color),
                Presence::Afk => el().size(g, g)
                    .child(
                        text("z".to_owned())
                            .absolute(g * 0.02, g * 0.12)
                            .font(TextStyle::new(g * 0.82, 800.0))
                            .color(glyph_color),
                    )
                    .child(
                        text("z".to_owned())
                            .absolute(g * 0.52, -g * 0.06)
                            .font(TextStyle::new(g * 0.55, 800.0))
                            .color(glyph_color),
                    ),
                _ => icon_text(glyphs::EYE_OFF, g, glyph_color),
            };
            tile_el = tile_el.size(tile, tile).child(glyph_el);
        }
        av = av.child(tile_el);
    }
    if error {
        av = av.child(
            el().key("error-mark").absolute(size - mark + 3.0, -3.0).size(mark, mark).radius(mark / 2.0)
                .fill(Color { r: 0.008, g: 0.008, b: 0.01, a: 1.0 })
                .center()
                .a11y_hidden()
                .child(text("!").font(TextStyle::new(mark * 0.8, 800.0)).color(argb(0xFFFF8A80))),
        );
    }
    av
}

/// One strip tab (party_strip.dart:386-452): label w700 primary when
/// selected (w500 onSurfaceVariant otherwise) over a 22×3 underline.
/// The underline width change rides Rune's layout tracks if they
/// animate same-element width at this pin (unverified in-app — the
/// 320 ms grow may land as a cut; flagged in the slice report).
fn strip_tab(s: &State, t: &tok::Theme, dark: bool, tab: ShellTab, compact: bool) -> El {
    let selected = s.tab == tab;
    let prim = primary(dark);
    let key = match tab {
        ShellTab::Library => "tab-library",
        ShellTab::Schedule => "tab-schedule",
        ShellTab::Settings => "tab-settings",
    };
    let mut tab_el = el().key(key)
        .role("button")
        .label(tab.label().to_owned())
        .focusable(true)
        .a11y_selected(selected)
        .px(if compact { 8.0 } else { 12.0 })
        .h_full()
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.stop_library_scrolls(tx);
            s.press_tab(tab);
        });
    if tab == ShellTab::Settings {
        // Dart party_strip.dart:138 ($appName displayVersion(), 600 ms).
        tab_el = tab_el
            .help(format!("Starsync RS {}", crate::sync::APP_VERSION))
            .help_delay(0.6);
    }
    tab_el
        .child(
            // Dart (party_strip.dart:416-448): Column centered in
            // the 60pt strip — [3pt spacer, label, 4pt, underline].
            // `items_center` alone is cross-axis only (horizontal
            // here); the col stretches to the full strip height, so
            // main-axis centring needs justify_center too (the
            // measured 17.75pt top-pin).
            col()
                .h_full()
                .justify_center()
                .items_center()
                .child(el().h(3.0).a11y_hidden())
                .child(
                    text(tab.label().to_owned())
                        .font(TextStyle::new(14.0, if selected { 700.0 } else { 500.0 }))
                        .color(if selected { prim } else { t.text_secondary }),
                )
                .child(el().h(4.0).a11y_hidden())
                .child(
                    el().key(format!("{key}-underline"))
                        .w(if selected { 22.0 } else { 0.0 })
                        .h(3.0)
                        .radius(2.0)
                        .fill(prim)
                        .a11y_hidden(),
                ),
        )
}

/// The strip Invite button (Dart `_InviteButton`, party_strip.dart:323-347):
/// own server only; disabled while the server is not up or an invite is
/// under way. Pressing it shares the server and copies the invite link.
fn invite_button(t: &tok::Theme, dark: bool, compact: bool, enabled: bool, dimmed: bool) -> El {
    // Dart `_InviteButton`: compact is text-only; otherwise a
    // FilledButton.icon (group_add_outlined 18 + "Invite") — Lucide
    // user-plus is the subset's closest.
    let fg = if dimmed { Color::WHITE.alpha(0.38) } else { Color::WHITE };
    let fill = if dimmed { t.control_track } else { primary(dark) };
    let label = if compact {
        text("Invite".to_owned()).font(type_::LABEL).color(fg)
    } else {
        row()
            .items_center()
            .gap(6.0)
            .child(icon_text(glyphs::USER_PLUS, 18.0, fg))
            .child(text("Invite".to_owned()).font(type_::LABEL).color(fg))
    };
    let invite_tip = "Copy an invite friends can join with (opens your server to them)";
    let mut button = el().key("strip-invite")
        .role("button")
        .label(invite_tip.to_owned())
        .help(invite_tip)
        .focusable(true)
        .px(14.0)
        .py(7.0)
        .radius(8.0)
        .fill(fill)
        .child(label);
    if enabled {
        button = button
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(|s: &mut State, tx: &mut Tx| s.invite_pressed(tx));
    } else {
        button = button.cursor(rune::Cursor::Default);
    }
    button
}

/// The "Sharing" chip while your server is open to friends and nobody
/// came yet (Dart `_SharingChip`, party_strip.dart:351-384): click opens
/// the members card (the invite, Stop sharing).
fn sharing_chip(t: &tok::Theme, dark: bool, compact: bool, port: u16) -> El {
    let mut label = row()
        .gap(6.0)
        .items_center()
        .child(icon_text(glyphs::RADIO_TOWER, 16.0, primary(dark)))
        .child(text("Sharing").font(TextStyle::new(14.0, 600.0)).color(t.text));
    if !compact {
        label = label.child(
            text(format!("port {port}"))
                .font(TextStyle::new(12.0, 400.0))
                .color(t.text_secondary),
        );
    }
    let sharing_tip = "Friends can join with your invite. Click for the invite or to stop sharing.";
    el().key("sharing-chip")
        .role("button")
        .label(sharing_tip.to_owned())
        .help(sharing_tip)
        .focusable(true)
        .px(10.0)
        .py(6.0)
        .radius(20.0)
        .fill(t.card)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(|s: &mut State| {
            s.members_open = true;
            s.selected_member = None;
        })
        .child(label)
}

fn strip_button(key: &'static str, label: &str, t: &tok::Theme, filled: bool, dark: bool, press: fn(&mut State)) -> El {
    let (fill, fg) = if filled {
        (primary(dark), Color::WHITE)
    } else {
        (t.control_track, t.text)
    };
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .help(label.to_owned())
        .focusable(true)
        .px(14.0)
        .py(7.0)
        .radius(8.0)
        .fill(fill)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(press)
        .child(text(label.to_owned()).font(type_::LABEL).color(fg))
}

fn is_loading(m: &Member, state: &starsync_core::StateBroadcast) -> bool {
    !m.gone() && state.media.is_some() && !m.presence_parsed().is_out()
        && (m.loading || state.hold.as_ref().is_some_and(|h| h.video.contains(&m.id)))
}

/// Shared between the title strip and the fullscreen controls so cards,
/// presence badges and loading rings stay identical in both places.
fn avatar_stack(s: &State, t: &tok::Theme, shown_cap: usize) -> El {
    let Some(side) = &s.sync else { return el() };
    let Some(state) = side.coord.last_state() else { return el() };
    let members = &state.members;
    let own_id = side.coord.own_member_id();
    let server_now = side.coord.server_now_ms(crate::sync::now_ms());
    let relay_source = state.media.as_ref().and_then(|m| m.relay.as_ref())
        .map_or("", |r| r.source.as_str());
    // Everyone in the server, you included (Dart `partyAvatars` +
    // AvatarStack rank): host, watching, BRB, out, gone.
    let rank = |m: &Member| -> i32 {
        if m.host {
            0
        } else if m.gone() {
            8
        } else if m.presence_parsed().is_out() {
            6
        } else if m.presence_parsed() == Presence::Brb {
            4
        } else {
            2
        }
    };
    let mut ranked: Vec<&Member> = members.iter().collect();
    ranked.sort_by_key(|m| rank(m));
    // Avatars in the top bar (Settings → Party): overlapping
    // (each tucked -14) or side by side (8 px gaps); until
    // picked, as the avatar shape has it.
    let overlap = s.settings.overlap_avatars();
    let mut stack = row().key("party-avatars").items_center();
    for (i, member) in ranked.iter().take(shown_cap).enumerate() {
        let id = member.id.clone();
        let is_self = !own_id.is_empty() && member.id == own_id;
        let image = if is_self {
            s.own_avatar()
                .or_else(|| member.avatar_hash.as_deref().and_then(|h| s.member_avatar(h)))
        } else {
            member.avatar_hash.as_deref().and_then(|h| s.member_avatar(h))
        };
        let anchor = format!("member-{}", member.id);
        let loading = is_loading(member, state);
        let progress = loading_progress(member, loading, Some(state), server_now);
        let avatar = avatar_el_with_progress(
            format!("member-{}", member.id),
            &member.name,
            member_color(member),
            image,
            member.presence_parsed(),
            member.gone(),
            member.error.is_some(),
            s.settings.badge_style == starsync_core::settings_schema::BadgeStyle::Words,
            s.settings.avatar_circle,
            48.0,
            member.host,
            !relay_source.is_empty() && relay_source == member.id,
            loading,
            progress,
        )
        .on_press(move |s: &mut State| s.select_member(&id));
        let mut av = avatar_hover_overlay(avatar, 48.0, s.settings.avatar_circle);
        av = crate::view::profile::with_person_hover(
            av,
            &member.id,
            &member.name,
            member.color.clone(),
            &anchor,
            true,
        );
        if i > 0 {
            av = av.ml(if overlap { -14.0 } else { 8.0 });
        }
        stack = stack.child(av);
    }
    if ranked.len() > shown_cap {
        stack = stack.child(
            el().key("party-more")
                .role("button")
                .label("Everyone in the server".to_owned())
                .help("Everyone in the server")
                .focusable(true)
                .size(48.0, 48.0)
                .ml(if shown_cap == 0 { 0.0 } else if overlap { -14.0 } else { 8.0 })
                .radius(if s.settings.avatar_circle { 24.0 } else { 48.0 * 0.22 })
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| {
                    s.members_open = true;
                    s.selected_member = None;
                })
                .center()
                .child(
                    text(format!("+{}", ranked.len() - shown_cap))
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );
    }
    stack
}

/// Fullscreen hides the strip. Leave room for the settings panel and
/// collapse excess people into the same +N button as the strip.
pub(super) fn fullscreen_party(s: &State, t: &tok::Theme, width: f32) -> Option<El> {
    let side = s.sync.as_ref()?;
    if side.coord.is_alone() { return None; }
    let count = side.coord.last_state()?.members.len();
    let right = if s.player_panel_open { 312. + 24. } else { 12. };
    let step = if s.settings.overlap_avatars() { 34. } else { 56. };
    let space = width - right - 12.;
    if space < 48. || count == 0 { return None; }
    let places = (1 + ((space - 48.) / step) as usize).min(6);
    let cap = if count > places { places - 1 } else { places.min(5) };
    let slots = count.min(cap + 1);
    let w = 48. + (slots - 1) as f32 * step;
    Some(el().key("fullscreen-party")
        .absolute(width - right - w, 80.).size(w, 48.)
        .transition(rune::Transition::opacity())
        .transition_motion(ix::motion_120(), ix::motion_120())
        .child(avatar_stack(s, t, cap)))
}

/// The persistent party strip (party_strip.dart:50-254): own avatar
/// 48, tabs, then the social branch (online: avatar stack of the
/// others ≤5/≤3 compact, server label + ready count, chat button
/// with unread badge, Leave — ours is always a friend's server, no
/// embedded "your server") or the alone branch (Join a friend,
/// Invite). Rune's own-frame caption buttons draw over the trailing
/// reserve (`chrome.trailing`); empty strip space drags the window.
pub(crate) fn party_strip(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    compact: bool,
    leading: f32,
    trailing: f32,
) -> El {
    let prim = primary(dark);
    let online = s
        .sync
        .as_ref()
        .is_some_and(|side| side.conn.state().online() || side.conn.state().retrying());
    // Dart `social`: a friend's server, or your own with others there;
    // alone at home is a plain player (Join, Invite, Sharing chip).
    let friend = s.place == Place::Friend;
    let alone = s
        .sync
        .as_ref()
        .is_none_or(|side| side.coord.is_alone());
    let social = friend || (online && !alone);
    let can_invite = s.your_server.port.is_some() && !s.your_server.busy;
    let invite_dimmed = !can_invite && s.your_server.enabled;
    let own_member = s.sync.as_ref().and_then(|side| {
        let own_id = side.coord.own_member_id();
        side.coord.last_state()?.members.iter().find(|m| m.id == own_id && !own_id.is_empty())
    });

    // Own avatar: the profile picture when one is stored (fetched
    // from the profile, no round trip — Dart `memberAvatarImage`),
    // else the initial on the profile colour; online the member's
    // wire colour/name stand (hello carried the profile).
    let (own_name, own_color, own_presence, own_error) = match own_member {
        Some(m) => (m.name.clone(), member_color(m), m.presence_parsed(), m.error.is_some()),
        None => {
            let color = color_from_wire(&s.hello_color()).unwrap_or(prim);
            (s.profile_name(), color, Presence::In, false)
        }
    };
    // Activity facts for the avatar marks (Dart `activityOf` +
    // `memberAvatarInfo`): the relay's source, who is loading
    // (their flag, or the hold's video list) while media plays, and
    // the buffer share towards what the group needs.
    let now_ms = crate::sync::now_ms();
    let state = s.sync.as_ref().and_then(|side| side.coord.last_state());
    let server_now = s
        .sync
        .as_ref()
        .map(|side| side.coord.server_now_ms(now_ms))
        .unwrap_or(now_ms);
    let relay_source = state.and_then(|st| st.media.as_ref()).and_then(|m| m.relay.as_ref())
        .map_or("", |r| r.source.as_str());
    let own_loading = own_member.is_some_and(|m| state.is_some_and(|st| is_loading(m, st)));
    let own_progress = own_member.and_then(|m| loading_progress(m, own_loading, state, server_now));
    let mut strip = row()
        .key("party-strip")
        .w_full()
        .h(60.0)
        .pl(16.0)
        .pr(8.0)
        .items_center()
        .fill(t.bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.separator.alpha(0.4))
        .window_drag();
    if leading > 0.0 {
        strip = strip.child(el().w(leading).h_full().a11y_hidden());
    }
    let own_avatar = avatar_el_with_progress(
        "strip-profile".to_owned(),
        &own_name,
        own_color,
        s.own_avatar(),
        own_presence,
        false,
        own_error,
        s.settings.badge_style == starsync_core::settings_schema::BadgeStyle::Words,
        s.settings.avatar_circle,
        48.0,
        social && own_member.is_some_and(|m| m.host),
        social && own_member.is_some_and(|m| !relay_source.is_empty() && relay_source == m.id),
        own_loading,
        own_progress,
    )
    .label("Your profile".to_owned())
    .help("Your profile")
    .on_press(|s: &mut State| s.open_profile_card());
    let own_avatar = avatar_hover_overlay(own_avatar, 48.0, s.settings.avatar_circle);
    strip = strip
        .child(own_avatar)
        .child(el().w(12.0).h_full().a11y_hidden())
        .child(strip_tab(s, t, dark, ShellTab::Library, compact))
        .child(strip_tab(s, t, dark, ShellTab::Schedule, compact))
        .child(strip_tab(s, t, dark, ShellTab::Settings, compact))
        .child(el().grow(1.0).h_full().a11y_hidden());

    if social {
        let stack = avatar_stack(s, t, if compact { 3 } else { 5 });
        strip = strip.child(stack).child(el().w(10.0).h_full().a11y_hidden());
        if !compact {
            // Server name (the health probe's name, else the host)
            // + the party line (Dart `status.party`); clicking opens
            // the members card (party_strip.dart:162).
            let (server, party_text) = match &s.sync {
                Some(side) => {
                    let host = side.conn.params().map(|p| p.host.clone()).unwrap_or_default();
                    let port = side.conn.params().map(|p| p.port).unwrap_or(0);
                    let named = if s.place == Place::Home {
                        "Your server".to_owned()
                    } else {
                        match s.health_for(&host, port) {
                            crate::state::RecentHealth::Online { name, .. } if !name.is_empty() => name,
                            _ => host,
                        }
                    };
                    let party = match side.coord.last_state() {
                        None => "connecting…".to_owned(),
                        Some(_) if side.conn.state().retrying() => "reconnecting…".to_owned(),
                        Some(state) => starsync_core::delivery::party_line(&state.members),
                    };
                    (named, party)
                }
                None => (String::new(), String::new()),
            };
            strip = strip.child(
                col()
                    .key("server-label")
                    .role("button")
                    .label("Members".to_owned())
                    .help("Everyone in the server")
                    .help_delay(0.5)
                    .focusable(true)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover_fill(ix::STRIP_LABEL_HOVER)
                    .press_fill(ix::PRESS).press_motion(ix::press_down(), ix::press_up())
                    .on_press(|s: &mut State| {
                        s.members_open = !s.members_open;
                        if s.members_open {
                            s.selected_member = None;
                        }
                    })
                    .gap(1.0)
                    .px(6.0)
                    .child(
                        text(server)
                            .font(TextStyle::new(13.0, 600.0))
                            .color(t.text),
                    )
                    .child(
                        text(party_text)
                            .key("server-ready")
                            .font(TextStyle::new(12.0, 400.0))
                            .color(t.text_secondary),
                    ),
            ).child(el().w(6.0).h_full().a11y_hidden());
        }
        let unread = s.unread_chat();
        // Dart: icon-only IconButton (chat_bubble_outline 20; the
        // selected state colours it primary) with a Badge count
        // overlapping the top-right corner (party_strip.dart:174-186).
        // The Lucide subset's message-circle is the closest glyph;
        // its filled selected variant does not exist in the stroke
        // set, so selection is colour-only (flagged).
        let mut chat = el().key("strip-chat")
            .role("button")
            .label("Chat & activity (Tab)".to_owned())
            .help("Chat & activity (Tab)")
            .focusable(true)
            .size(38.0, 38.0)
            .center()
            .radius(10.0)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(|s: &mut State, _tx: &mut Tx| s.toggle_chat())
            .child(icon_text(
                glyphs::MESSAGE,
                20.0,
                if s.chat_open { prim } else { t.text },
            ));
        if unread > 0 {
            chat = chat.child(
                el().key("strip-chat-badge")
                    .absolute(24.0, -4.0)
                    .min_w(16.0)
                    .px(4.0)
                    .py(1.0)
                    .center()
                    .radius(8.0)
                    .fill(prim)
                    .child(text(format!("{unread}")).font(TextStyle::new(10.0, 700.0)).color(Color::WHITE)),
            );
        }
        strip = strip
            .child(chat)
            .child(el().w(4.0).h_full().a11y_hidden());
        if friend {
            strip = strip.child(
                el().key("strip-leave")
                    .role("button")
                    .label("Leave".to_owned())
                    .help("Leave")
                    .focusable(true)
                    .px(14.0)
                    .py(7.0)
                    .radius(8.0)
                    .fill(t.control_track)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .pressable()
                    .on_press(|s: &mut State| s.request_leave())
                    .child(text("Leave".to_owned()).font(type_::LABEL).color(t.text)),
            );
        } else {
            strip = strip.child(invite_button(t, dark, compact, can_invite, invite_dimmed));
        }
    } else {
        // Dart (party_strip.dart:198-213): sharing chip (alone at home
        // while open to friends), Join, Invite.
        if let Some(shared) = &s.your_server.shared {
            strip = strip
                .child(sharing_chip(t, dark, compact, shared.port))
                .child(el().w(8.0).h_full().a11y_hidden());
        }
        // Dart (party_strip.dart:203-211): compact "Join" text-only;
        // otherwise tonalIcon login_rounded 18 + "Join a friend".
        let join = if compact {
            strip_button("strip-join", "Join", t, false, dark, |s: &mut State| {
                s.open_join_popover();
            })
        } else {
            el().key("strip-join")
                .role("button")
                .label("Join a friend".to_owned())
                .help("Join a friend")
                .focusable(true)
                .px(14.0)
                .py(7.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| s.open_join_popover())
                .child(
                    row()
                        .items_center()
                        .gap(6.0)
                        .child(icon_text(glyphs::LOG_IN, 18.0, t.text))
                        .child(text("Join a friend".to_owned()).font(type_::LABEL).color(t.text)),
                )
        };
        strip = strip
            .child(join)
            .child(el().w(8.0).h_full().a11y_hidden())
            .child(invite_button(t, dark, compact, can_invite, invite_dimmed));
    }
    if trailing > 0.0 {
        strip = strip.child(el().w(trailing).h_full().a11y_hidden());
    }
    strip
}

/// Dart `shortVersion()` (screens/home/ui.dart:28).
pub(crate) fn short_version() -> &'static str {
    if crate::sync::APP_VERSION == "0.0.0-dev" {
        "dev run"
    } else {
        crate::sync::APP_VERSION
    }
}

/// A Starsync version, quiet; amber when it is not the one this
/// app runs (Dart `VersionText`, party_strip.dart:720+).
fn version_text(key: String, label: Option<&str>, version: &str) -> El {
    let differs = version != crate::sync::APP_VERSION;
    let shown = match label {
        Some(label) => format!("{label} {version}"),
        None => version.to_owned(),
    };
    let mut el = text(shown)
        .key(key)
        .font(TextStyle::new(12.0, 400.0))
        .color(if differs { argb(0xFFFFC107) } else { Color::WHITE.alpha(0.55) });
    if differs {
        el = el.help(format!("You run {}", short_version()));
    }
    el
}

/// The members card's source line (Dart `SourceLine`,
/// delivery_line.dart:33-84): where the media comes from, the
/// counts/rates, and the headroom bar (speed against the video's
/// bitrate, mark in the middle). The explain text rides the
/// element's label (no tooltip element at this pin in our shell).
fn source_line(delivery: &starsync_core::delivery::Delivery) -> El {
    use starsync_core::delivery::{DeliveryKind, SourceState};
    let tone = match delivery.state {
        SourceState::Ok => primary(true),
        SourceState::Slow | SourceState::Waiting | SourceState::Gone => argb(0xFFFFC107),
        SourceState::Left => argb(0xFFFF8A80),
    };
    let glyph = match delivery.state {
        SourceState::Left => glyphs::UNLINK,
        SourceState::Waiting => glyphs::HOURGLASS,
        SourceState::Gone => glyphs::WIFI_OFF,
        _ => match delivery.kind {
            DeliveryKind::MemberRelay => glyphs::RADIO_TOWER,
            DeliveryKind::ServerFetch => glyphs::CLOUD_DOWNLOAD,
            DeliveryKind::HostFile => glyphs::FOLDER_GIT,
            DeliveryKind::ServerFile => glyphs::SERVER,
            DeliveryKind::Link => glyphs::GLOBE,
            DeliveryKind::Jellyfin => glyphs::LIBRARY,
        },
    };
    let mut col_inner = col().grow(1.0).min_w(0.0).gap(2.0)
        .child(
            text(delivery.title())
                .key("source-line-title")
                .w_full()
                .wrap()
                .font(TextStyle::new(13.0, 600.0))
                .color(Color::WHITE),
        );
    let detail = delivery.detail();
    if !detail.is_empty() {
        col_inner = col_inner.child(
            text(detail).key("source-line-detail").w_full().wrap().font(TextStyle::new(11.5, 400.0)).color(Color::WHITE.alpha(0.6)),
        );
    }
    if let Some(headroom) = delivery.headroom() {
        let fill = (headroom / 2.0).clamp(0.04, 1.0);
        let bar_color = if delivery.state == SourceState::Slow {
            argb(0xFFFFC107)
        } else {
            argb(0xFF69F0AE)
        };
        col_inner = col_inner.child(
            el().key("headroom-bar").w_full().h(4.0).radius(2.0).fill(Color::WHITE.alpha(0.16))
                .child(
                    el().key("headroom-fill").absolute(0.0, 0.0).h(4.0).w_frac(fill as f32)
                        .radius(2.0)
                        .fill(bar_color)
                        .a11y_hidden(),
                )
                .child(el().absolute(0.0, -1.0).w_full().h(6.0).center().a11y_hidden()
                    .child(el().w(1.5).h(6.0).fill(Color::WHITE.alpha(0.7)))),
        );
    }
    let explain = delivery.explain();
    row().key("source-line")
        .w_full()
        .px(10.0)
        .py(8.0)
        .radius(10.0)
        .label(explain.clone())
        .help(explain)
        .help_delay(0.4)
        .fill(if delivery.state == SourceState::Ok {
            Color::srgba(0x2A2A32E6)
        } else {
            tone.alpha(0.12)
        })
        .gap(10.0)
        .items_start()
        .child(icon_text(glyph, 18.0, tone))
        .child(col_inner)
}

/// One member row of the members card (Dart `_MemberTile`,
/// party_strip.dart:590-695): 40px avatar, name + you + host pill
/// + version, standing + route + buffer dot, ⋮ (opens the person
/// card here — Dart's menu carries the same actions directly).
#[allow(clippy::too_many_arguments)]
fn member_tile(
    s: &State,
    t: &tok::Theme,
    _dark: bool,
    member: &Member,
    delivery: Option<&starsync_core::delivery::MemberDelivery>,
    server_now_ms: i64,
    relay_source: &str,
    is_loading: bool,
    loading_progress: Option<f32>,
) -> El {
    use starsync_core::delivery::BufferHealth;
    let id = member.id.clone();
    let is_self = member.id == s.sync.as_ref().map(|side| side.coord.own_member_id()).unwrap_or_default()
        && !member.id.is_empty();
    let image = member.avatar_hash.as_deref().and_then(|h| s.member_avatar(h));
    let anchor = format!("member-tile-avatar-{}", member.id);
    let avatar = avatar_el_with_progress(
        format!("member-tile-avatar-{}", member.id),
        &member.name,
        member_color(member),
        image,
        member.presence_parsed(),
        member.gone(),
        member.error.is_some(),
        s.settings.badge_style == starsync_core::settings_schema::BadgeStyle::Words,
        s.settings.avatar_circle,
        40.0,
        member.host,
        !relay_source.is_empty() && relay_source == member.id,
        is_loading,
        loading_progress,
    )
    .on_press(move |s: &mut State| s.select_member_in_members(&id));
    let avatar = avatar_hover_overlay(avatar, 40.0, s.settings.avatar_circle);
    let avatar = crate::view::profile::with_person_hover(
        avatar,
        &member.id,
        &member.name,
        member.color.clone(),
        &anchor,
        false,
    );
    // Standing + tone (Dart _MemberTile).
    let (standing, tone) = if member.gone() {
        let since = member
            .gone_since
            .as_deref()
            .and_then(starsync_core::parse_iso8601_utc_ms)
            .map(|at| format!(" ({})", starsync_core::delivery::since_text(at, server_now_ms)))
            .unwrap_or_default();
        (format!("reconnecting…{since}"), argb(0xFFFFC107))
    } else {
        match member.presence_parsed() {
            Presence::Brb => ("BRB".to_owned(), presence_badge_color(Presence::Brb)),
            Presence::Afk => ("AFK".to_owned(), presence_badge_color(Presence::Afk)),
            Presence::Out => ("out".to_owned(), presence_badge_color(Presence::Out)),
            _ => {
                if let Some(error) = member.error.as_deref().filter(|e| !e.is_empty()) {
                    (format!("can't play this: {error}"), argb(0xFFFFCDD2))
                } else if is_loading {
                    ("loading…".to_owned(), t.text)
                } else {
                    ("watching".to_owned(), t.text_secondary)
                }
            }
        }
    };
    let route = match delivery {
        Some(d) if !matches!(d.route, Some(starsync_core::delivery::DeliveryRoute::Source))
            && !member.gone()
            && !member.presence_parsed().is_out() =>
        {
            let short = d.short();
            if short.is_empty() { String::new() } else { format!(" · {short}") }
        }
        _ => String::new(),
    };
    let health = delivery.and_then(|d| d.health);
    let delivery_detail = delivery.map(|d| d.detail()).unwrap_or_default();
    let mut name_row = row().gap(8.0).items_center()
        .child(
            {
                let name_id = member.id.clone();
                let name_anchor = format!("member-tile-name-{}", member.id);
                crate::view::profile::with_person_hover(
                    el().key(format!("member-tile-name-{}", member.id))
                        .role("button")
                        .label(member.name.clone())
                        .focusable(true)
                        .radius(6.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .pressable()
                        .on_press(move |s: &mut State| s.select_member_in_members(&name_id)),
                    &member.id,
                    &member.name,
                    member.color.clone(),
                    &name_anchor,
                    false,
                )
                .child(
                    text(member.name.clone())
                        .w_full()
                        .truncate()
                        .font(TextStyle::new(14.0, 600.0))
                        .color(t.text),
                )
            },
        );
    if is_self {
        name_row = name_row.child(text("you").font(TextStyle::new(12.0, 500.0)).color(t.text_secondary));
    }
    if member.host {
        name_row = name_row.child(
            el().key(format!("member-host-{}", member.id))
                .px(6.0)
                .py(1.0)
                .radius(6.0)
                .fill(argb(0xFFFFC107).alpha(0.15))
                .child(text("host").font(TextStyle::new(10.0, 600.0)).color(argb(0xFFFFC107))),
        );
    }
    if let Some(app) = member.app.as_deref().filter(|a| !a.is_empty()) {
        name_row = name_row.child(version_text(format!("version-{}", member.id), None, app));
    }
    let menu_id = member.id.clone();
    let mut standing_row = row().gap(8.0).items_center()
        .child(
            text(format!("{standing}{route}"))
                .key(format!("member-standing-{}", member.id))
                .w_full()
                .truncate()
                .font(TextStyle::new(12.0, 400.0))
                .color(tone),
        );
    if let Some(health) = health {
        let dot_color = match health {
            BufferHealth::Good => argb(0xFF69F0AE),
            BufferHealth::Low => argb(0xFFFFC107),
            BufferHealth::Starving => argb(0xFFFF8A80),
        };
        standing_row = standing_row.child(
            el().key(format!("member-health-{}", member.id))
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(dot_color)
                .a11y_hidden(),
        );
    }
    if !delivery_detail.is_empty() {
        standing_row = standing_row.help(delivery_detail).help_delay(0.4);
    }
    row().key(format!("member-{}", member.id))
        .w_full()
        .px(16.0)
        .py(5.0)
        .pr(8.0)
        .gap(14.0)
        .items_center()
        .child(avatar)
        .child(
            col().grow(1.0).min_w(0.0).gap(2.0)
                .child(name_row)
                .child(standing_row),
        )
        .child(
            el().key(format!("member-menu-{}", member.id))
                .role("button")
                .label("More".to_owned())
                .help("More")
                .focusable(true)
                .size(32.0, 32.0)
                .center()
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(move |s: &mut State| s.select_member_in_members(&menu_id))
                .child(icon_text(glyphs::MORE_VERTICAL, 18.0, t.text_secondary)),
        )
}

/// Your server in the members card (Dart `YourInvite`, your_invite.dart):
/// not shared: the reach note + Invite; shared: Copy invite link at the
/// picked address, Stop sharing, the lookup/looking or forwarding note,
/// and "Other addresses" (Internet / Home network / VPN) folded under a
/// toggle.
fn your_invite(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let muted = t.text_secondary;
    let small = |text_value: String| -> El {
        text(text_value)
            .font(TextStyle::new(12.0, 400.0))
            .color(muted)
            .wrap()
    };
    let Some(invite) = s.your_server.shared.clone() else {
        let small_note = || {
            text("Only you can reach it. Invite opens it to friends; nothing you watch stops.".to_owned())
                .font(TextStyle::new(12.0, 400.0))
                .color(muted)
                .wrap()
        };
        let busy = s.your_server.busy || s.your_server.port.is_none();
        let fg = if busy { muted } else { prim };
        let mut button = el().key("copy-invite")
            .role("button")
            .label("Invite".to_owned())
            .help("Invite")
            .focusable(true)
            .px(8.0)
            .py(6.0)
            .radius(8.0)
            .child(
                row().gap(8.0).items_center()
                    .child(icon_text(glyphs::USER_PLUS, 16.0, fg))
                    .child(text("Invite".to_owned()).font(type_::LABEL).color(fg)),
            );
        if !busy {
            button = button
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State, tx: &mut Tx| s.invite_pressed(tx));
        }
        return col().key("your-invite")
            .w_full()
            .pl(12.0)
            .pr(12.0)
            .pb(12.0)
            .items_start()
            .child(el().w_full().pl(8.0).pr(8.0).pb(6.0).child(small_note()))
            .child(button);
    };
    let choices = s.your_server.invite_choices(&invite);
    let picked = s.your_server.invite_picked(&invite, &choices);
    let looking = s.your_server.looking();
    let note = s.your_server.invite_note(&invite, &choices);
    let busy = s.your_server.busy || s.your_server.port.is_none();
    let at = invite.at(picked.clone());
    let at_address = at.address();
    let copy = el().key("copy-invite")
        .role("button")
        .label(format!("Copy invite link at {at_address}"))
        .help(at_address)
        .focusable(true)
        .px(14.0)
        .py(7.0)
        .radius(8.0)
        .fill(prim)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(|s: &mut State, tx: &mut Tx| s.copy_own_invite(tx))
        .child(
            row().gap(8.0).items_center()
                .child(icon_text(glyphs::LINK, 18.0, Color::WHITE))
                .child(text("Copy invite link").font(type_::LABEL).color(Color::WHITE)),
        );
    let stop_fg = if busy { muted } else { prim };
    let stop_tip = "Sends everyone else out; you and Up next stay";
    let mut stop = el().key("stop-sharing")
        .role("button")
        .label(stop_tip.to_owned())
        .help(stop_tip)
        .focusable(true)
        .px(8.0)
        .py(6.0)
        .radius(8.0)
        .child(text("Stop sharing").font(type_::LABEL).color(stop_fg));
    if !busy {
        stop = stop
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(|s: &mut State| s.stop_own_sharing());
    }
    let mut column = col().key("your-invite")
        .w_full()
        .pl(12.0)
        .pr(12.0)
        .pb(12.0)
        .items_start()
        .child(
            row().key("invite-actions").w_full().flex_wrap().gap(8.0).items_center()
                .child(copy)
                .child(stop),
        );
    if looking {
        column = column.child(
            row().key("invite-looking")
                .pl(4.0)
                .pr(4.0)
                .pt(8.0)
                .gap(8.0)
                .items_center()
                .child(icon_text(glyphs::LOADER, 12.0, muted))
                .child(small("Looking up your internet address…".to_owned())),
        );
    } else if let Some(note) = note {
        column = column.child(
            el().key("invite-note").pl(4.0).pr(4.0).pt(8.0).child(
                text(note)
                    .font(TextStyle::new(12.0, 400.0))
                    .color(muted)
                    .wrap(),
            ),
        );
    }
    if choices.len() > 1 {
        let open = s.your_server.invite_others_open;
        let arrow = icon_text(glyphs::CHEVRON_DOWN, 16.0, muted);
        let arrow = if open { arrow.rotate(3.14159) } else { arrow };
        column = column.child(
            el().key("invite-other-addresses")
                .role("button")
                .label("Other addresses".to_owned())
                .focusable(true)
                .mt(4.0)
                .px(4.0)
                .py(4.0)
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| s.toggle_invite_others())
                .child(
                    row().gap(6.0).items_center()
                        .child(arrow)
                        .child(text("Other addresses").font(TextStyle::new(12.0, 400.0)).color(muted)),
                ),
        );
        if open {
            for choice in &choices {
                let selected = choice.host == picked;
                let host = choice.host.clone();
                let row_address = invite.at(choice.host.clone()).address();
                let radio = el().size(18.0, 18.0)
                    .radius(9.0)
                    .border(1.5, if selected { prim } else { muted })
                    .center()
                    .child(if selected {
                        el().size(10.0, 10.0).radius(5.0).fill(prim).a11y_hidden()
                    } else {
                        el().size(10.0, 10.0).a11y_hidden()
                    })
                    .a11y_hidden();
                column = column.child(
                    row().key(format!("invite-address-{}", choice.host))
                        .role("button")
                        .label(format!("{} {}", choice.kind.label(), row_address))
                        .focusable(true)
                        .w_full()
                        .px(4.0)
                        .py(2.0)
                        .gap(8.0)
                        .items_center()
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .pressable()
                        .on_press(move |s: &mut State| s.select_invite_address(host.clone()))
                        .child(radio)
                        .child(
                            el().w(96.0).child(
                                text(choice.kind.label().to_owned())
                                    .font(TextStyle::new(12.0, 400.0))
                                    .color(muted),
                            ),
                        )
                        .child(
                            text(row_address)
                                .grow(1.0)
                                .truncate()
                                .font(TextStyle::new(13.0, 400.0).family(rune::Family::Named("ui-monospace")))
                                .color(t.text),
                        ),
                );
            }
        }
    }
    column
}

/// The members card (Dart `MembersCard`, party_strip.dart:468-578):
/// server + version header, the delivery source line, one tile
/// per member (host, watching, BRB, out, gone — you first among
/// equals), then the invite line (your server's own invite at home, a
/// friend's link when in their server).
pub(crate) fn members_card(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let muted = t.text_secondary;
    let Some(side) = &s.sync else {
        return el().key("members-card").a11y_hidden();
    };
    let home = s.place == Place::Home;
    let state = side.coord.last_state();
    let own_id = side.coord.own_member_id().to_owned();
    let now_ms = crate::sync::now_ms();
    let server_now = side.coord.server_now_ms(now_ms);
    let names = &s.member_names;
    let delivery = state
        .as_ref()
        .and_then(|st| starsync_core::delivery::delivery_of(st, &own_id, &|id| names.get(id).cloned(), server_now));
    let (host, port) = side
        .conn
        .params()
        .map(|p| (p.host.clone(), p.port))
        .unwrap_or_default();
    let (server_name, server_version) = if home {
        ("Your server".to_owned(), crate::sync::APP_VERSION.to_owned())
    } else {
        match s.health_for(&host, port) {
            crate::state::RecentHealth::Online { name, version, .. } => {
                (if name.is_empty() { host.clone() } else { name }, version)
            }
            _ => (host.clone(), String::new()),
        }
    };
    let party_text = match state.as_ref() {
        None => String::new(),
        Some(_) if side.conn.state().retrying() => "reconnecting…".to_owned(),
        Some(st) => starsync_core::delivery::party_line(&st.members),
    };
    let mut card = col().key("members-card")
        .w(360.0)
        .radius(14.0)
        .clip_rounded(14.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(0.0, 8.0, Color::BLACK.alpha(0.4))
        .role("dialog")
        .modal(true, |s: &mut State| {
            s.members_open = false;
        });
    let mut header = col().w_full().px(20.0).pt(16.0).pb(12.0).gap(2.0)
        .child(text(server_name).key("members-title").w_full().truncate().font(TextStyle::new(16.0, 700.0)).color(t.text));
    if !party_text.is_empty() {
        header = header.child(text(party_text).font(TextStyle::new(13.0, 400.0)).color(t.text));
    }
    let address = if home { String::new() } else { format!("{host}:{port}") };
    if !address.is_empty() || !server_version.is_empty() {
        let mut line = row().gap(2.0).items_center();
        if !address.is_empty() {
            line = line.child(text(address.clone()).font(TextStyle::new(12.0, 400.0)).color(muted));
        }
        if !address.is_empty() && !server_version.is_empty() {
            line = line.child(text(" · ").font(TextStyle::new(12.0, 400.0)).color(muted));
        }
        if !server_version.is_empty() {
            line = line.child(version_text("server-version".to_owned(), Some("Server"), &server_version));
        }
        header = header.child(line);
    }
    card = card.child(header);
    if let Some(delivery) = &delivery {
        card = card.child(row().w_full().px(12.0).pb(6.0).child(source_line(delivery)));
    }
    card = card.child(el().h(4.0));
    match state.as_ref() {
        None => {
            card = card.child(
                col().px(20.0).pb(16.0).child(text("connecting…").font(type_::BODY).color(muted)),
            );
        }
        Some(st) => {
            let relay_source = st
                .media
                .as_ref()
                .and_then(|m| m.relay.as_ref())
                .map(|r| r.source.clone())
                .unwrap_or_default();
            let hold_video = st.hold.as_ref().map(|h| h.video.clone()).unwrap_or_default();
            let has_media = st.media.is_some();
            let mut rows: Vec<&Member> = st.members.iter().collect();
            let rank = |m: &Member| -> i32 {
                let base = if m.host {
                    0
                } else if m.gone() {
                    8
                } else if m.presence_parsed().is_out() {
                    6
                } else if m.presence_parsed() == Presence::Brb {
                    4
                } else {
                    2
                };
                base + if m.id == own_id && !own_id.is_empty() { 0 } else { 1 }
            };
            rows.sort_by_key(|m| rank(m));
            for member in rows {
                let is_loading = !member.gone()
                    && has_media
                    && !member.presence_parsed().is_out()
                    && (member.loading || hold_video.iter().any(|id| id == &member.id));
                let progress = loading_progress(member, is_loading, state, server_now);
                let md = delivery
                    .as_ref()
                    .map(|d| starsync_core::delivery::member_delivery_of(member, st, d, server_now));
                card = card.child(member_tile(
                    s, t, dark, member, md.as_ref(), server_now, &relay_source, is_loading, progress,
                ));
            }
        }
    }
    card = card
        .child(el().h(4.0))
        .child(el().key("members-divider").w_full().h(1.0).fill(t.separator.alpha(0.5)));
    if home {
        card = card.child(your_invite(s, t, dark));
    } else if !host.is_empty() {
        card = card.child(
            row().w_full().px(12.0).py(6.0).child(
                el().key("copy-invite")
                    .role("button")
                    .label("Copy invite link".to_owned())
                    .help("Copy invite link")
                    .focusable(true)
                    .px(8.0)
                    .py(6.0)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .pressable()
                    .on_press(|s: &mut State, tx: &mut Tx| s.copy_friend_invite(tx))
                    .child(
                        row().gap(8.0).items_center()
                            .child(icon_text(glyphs::COPY, 16.0, prim))
                            .child(text("Copy invite link").font(type_::LABEL).color(prim)),
                    ),
            ),
        );
    }
    card.pop_in_anchored(rune::Vec2::new(1.0, 0.0))
}

#[test]
fn avatar_corners_overhang_pictures_and_initials() {
    use rune::{Env, Runtime};
    let cache = rune::ImageCache::new(std::sync::Arc::new(|| {}));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(8, 8).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    let photo = cache.load_resized(bytes.into_inner(), [64.0; 2], 1.0, rune::SurfaceFit::Fill);
    for size in [38.0, 40.0, 48.0, 64.0] {
        for picture in [None, Some(photo.clone())] {
            let mut rt = Runtime::new((size, picture), |(size, pic), _| {
                el().grow(1.0).center().child(avatar_el(
                    "avatar".into(), "Bob", Color::BLACK, pic.as_ref(), Presence::Afk,
                    false, true, false, true, *size, true, true, true,
                ))
            }, (140.0, 140.0), Env { system_dark: true, scale: 1.0 });
            rt.frame(0.1);
            let bounds = |key: &str| rt.presented(key).unwrap().0;
            let [x, y, w, h] = bounds("avatar");
            let [a, b, c, d] = bounds("state-afk");
            let near = |n: f32, expected: f32| assert!((n - expected).abs() < 0.1, "{n} vs {expected}");
            near(a + c - x - w, badge_size(size) / 3.0);
            near(b + d - y - h, badge_size(size) / 3.0);
            let [a, b, _, d] = bounds("relay-badge");
            near(a - x, -3.0);
            near(b + d - y - h, 3.0);
            let [a, b, c, _] = bounds("error-mark");
            near(a + c - x - w, 3.0);
            near(b - y, -3.0);
            let [a, b, _, _] = bounds("host-crown");
            assert!(a < x && b < y);
        }
    }
}
