//! The party strip and the person panel.
//!
//! Fidelity (Dart `shell/party_strip.dart`, `shell/person_card.dart`):
//! one chip per member — coloured initial, name, a standing badge
//! (BRB/AFK/out/reconnecting/can't play/loading), the host crown —
//! and a click pins the person's card with the same actions the Dart
//! members card offers (`memberActions`): Don't wait for / Wait for,
//! Back, Set out, Nudge. `in` is only ever sent for oneself (the
//! protocol forbids it on others).

use rune::tok::{self, type_};
use rune::{Color, El, TextStyle, Tx, col, el, row, text};
use starsync_core::{Member, Presence};
use starsync_core::protocol::clean_member_color;

use crate::state::{ShellTab, State};
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::{argb, primary};

fn chip_button(key: String, label: &str, t: &tok::Theme, press: fn(&mut State)) -> El {
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .px(10.0)
        .py(6.0)
        .radius(7.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(press)
        .child(text(label.to_owned()).font(type_::LABEL).color(t.text))
}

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

/// The hash-of-name palette pick (a sender the room no longer lists
/// still gets their colour in the chat log).
pub(crate) fn name_color(name: &str) -> Color {
    const PALETTE: [(f32, f32, f32); 8] = [
        (0.55, 0.35, 0.85),
        (0.25, 0.65, 0.85),
        (0.30, 0.80, 0.55),
        (0.90, 0.65, 0.30),
        (0.90, 0.45, 0.45),
        (0.40, 0.75, 0.75),
        (0.85, 0.50, 0.70),
        (0.55, 0.70, 0.35),
    ];
    let mut hash: u32 = 0;
    for byte in name.bytes() {
        hash = hash.wrapping_mul(31).wrapping_add(u32::from(byte));
    }
    let (r, g, b) = PALETTE[(hash as usize) % PALETTE.len()];
    let channel = rune::color::srgb_decode;
    Color {
        r: channel(r),
        g: channel(g),
        b: channel(b),
        a: 1.0,
    }
}

/// The standing in words for the person panel.
pub(crate) fn standing_words(member: &Member) -> &'static str {
    if member.gone() {
        "Reconnecting"
    } else if member.error.is_some() {
        "Can't play"
    } else if member.loading {
        "Loading…"
    } else {
        match member.presence_parsed() {
            Presence::In => "Watching",
            Presence::Brb => "BRB",
            Presence::Afk => "AFK",
            Presence::Out => "Out",
        }
    }
}

fn first_word(name: &str) -> &str {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        "them"
    } else {
        trimmed.split_whitespace().next().unwrap_or("them")
    }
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

/// One person's avatar (Dart `StatusAvatar`, avatar.dart:285-392):
/// their picture filling the shape when fetched, else the initial
/// on their colour; AFK/Out darken the picture (0.62 black); the
/// host wears a tilted amber crown top-left, the one passing the
/// video on a tower badge bottom-left, an error a red "!" top-right;
/// BRB/AFK/Out wear the dark state tile a third over the
/// bottom-right corner (cup / "Zz" / eye-off icons, or words per
/// Settings → Party → Badges). Loading/reconnecting draw as a
/// spinning loader over the picture — Dart runs an arc along the
/// shape's edge (`AvatarEdge` canvas); the spin is the brief's
/// stand-in (icon leaf only, `LoopSpec::rotation`).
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
    let radius = if circle { size / 2.0 } else { size * 0.22 };
    let mut av = el().key(key)
        .role("button")
        .label(name.to_owned())
        .focusable(true)
        .size(size, size)
        .radius(radius)
        .fill(color);
    if let Some(image) = image {
        av = av.clip_rounded(radius).child(
            el().w_full().h_full().pixels_fit(image.pixels(), rune::SurfaceFit::Fill).a11y_hidden(),
        );
    } else {
        av = av.center().child(
            text(initial(name))
                .font(TextStyle::new(size * 0.42, 600.0))
                .color(initial_color(color)),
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
    let mark = (size * 0.42).clamp(10.0, 24.0);
    if host {
        // Dart hangs it 4/6 px outside the corner; Rune clips the
        // avatar shape's corners, so it sits just inside instead.
        av = av.child(
            el().key("host-crown")
                .absolute(1.0, 1.0)
                .rotate(-0.4)
                .a11y_hidden()
                .child(icon_text(glyphs::CROWN, mark, argb(0xFFFFC107))),
        );
    }
    if relaying {
        av = av.child(
            el().key("relay-badge")
                .absolute(0.0, size - mark * 0.8)
                .size(mark, mark)
                .radius(mark / 2.0)
                .fill(Color { r: 0.008, g: 0.008, b: 0.01, a: 1.0 })
                .center()
                .a11y_hidden()
                .child(icon_text(glyphs::SERVER, mark * 0.8, argb(0xFF40C4FF))),
        );
    }
    if loading || gone {
        let spin_color = if gone {
            argb(0xFFFFC107)
        } else {
            Color::WHITE.alpha(0.9)
        };
        av = av.child(
            el().absolute(0.0, 0.0).size(size, size).center().a11y_hidden().child(
                icon_text(glyphs::LOADER, size * 0.42, spin_color)
                    .key("avatar-loading")
                    .looping(rune::LoopSpec::rotation(1.0)),
            ),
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
            el().key("error-mark").absolute(size - mark * 0.8, 0.0).size(mark, mark).radius(mark / 2.0)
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
    el().key(key)
        .role("button")
        .label(tab.label().to_owned())
        .focusable(true)
        .a11y_selected(selected)
        .px(if compact { 8.0 } else { 12.0 })
        .h_full()
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(move |s: &mut State| s.select_tab(tab))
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

/// The strip Invite button: copies the current server's invite
/// (connected) or opens the join popover (alone) — see
/// `State::invite_pressed`. Dart shows Invite on your own server;
/// ours has none, so online it copies the joined server's link and
/// sits beside Leave (flagged deviation).
fn invite_button(_t: &tok::Theme, dark: bool, compact: bool) -> El {
    // Dart `_InviteButton` (party_strip.dart:334-347): compact is
    // text-only; otherwise a FilledButton.icon (group_add_outlined
    // 18 + "Invite") — Lucide user-plus is the subset's closest.
    let label = if compact {
        text("Invite".to_owned()).font(type_::LABEL).color(Color::WHITE)
    } else {
        row()
            .items_center()
            .gap(6.0)
            .child(icon_text(glyphs::USER_PLUS, 18.0, Color::WHITE))
            .child(text("Invite".to_owned()).font(type_::LABEL).color(Color::WHITE))
    };
    el().key("strip-invite")
        .role("button")
        .label("Invite".to_owned())
        .focusable(true)
        .px(14.0)
        .py(7.0)
        .radius(8.0)
        .fill(primary(dark))
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(|s: &mut State, tx: &mut Tx| s.invite_pressed(tx))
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
        .focusable(true)
        .px(14.0)
        .py(7.0)
        .radius(8.0)
        .fill(fill)
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(press)
        .child(text(label.to_owned()).font(type_::LABEL).color(fg))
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
    // Social = a live session (online, or in the reconnect loop
    // after having been online — the same set `in_session` uses).
    let online = s
        .sync
        .as_ref()
        .is_some_and(|side| side.conn.state().online() || side.conn.state().retrying());
    let members: Vec<Member> = s
        .sync
        .as_ref()
        .map(|side| side.coord.members())
        .unwrap_or_default();
    let own_id = s
        .sync
        .as_ref()
        .map(|side| side.coord.own_member_id().to_owned())
        .unwrap_or_default();
    let own_member = members.iter().find(|m| m.id == own_id && !own_id.is_empty());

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
    let own_key = own_member.map(|m| m.id.clone());
    // Activity facts for the avatar marks (Dart `activityOf` +
    // `memberAvatarInfo`): the relay's source, and who is loading
    // (their flag, or the hold's video list) while media plays.
    let (relay_source, hold_video, has_media) = s
        .sync
        .as_ref()
        .and_then(|side| side.coord.last_state())
        .map(|state| {
            (
                state.media.as_ref().and_then(|m| m.relay.as_ref()).map(|r| r.source.clone()).unwrap_or_default(),
                state.hold.as_ref().map(|h| h.video.clone()).unwrap_or_default(),
                state.media.is_some(),
            )
        })
        .unwrap_or_default();
    let is_loading = |m: &Member| {
        !m.gone()
            && has_media
            && !m.presence_parsed().is_out()
            && (m.loading || hold_video.iter().any(|id| id == &m.id))
    };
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
    let own_avatar = avatar_el(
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
        own_member.is_some_and(|m| m.host),
        own_member.is_some_and(|m| !relay_source.is_empty() && relay_source == m.id),
        own_member.is_some_and(|m| is_loading(m)),
    )
    .on_press(move |s: &mut State| {
        if let Some(id) = &own_key {
            s.select_member(id);
        }
    });
    let own_avatar = avatar_hover_overlay(own_avatar, 48.0, s.settings.avatar_circle);
    strip = strip
        .child(own_avatar)
        .child(el().w(12.0).h_full().a11y_hidden())
        .child(strip_tab(s, t, dark, ShellTab::Library, compact))
        .child(strip_tab(s, t, dark, ShellTab::Schedule, compact))
        .child(strip_tab(s, t, dark, ShellTab::Settings, compact))
        .child(el().grow(1.0).h_full().a11y_hidden());

    if online {
        let others: Vec<&Member> = members
            .iter()
            .filter(|m| m.id != own_id || own_id.is_empty())
            .collect();
        let shown_cap = if compact { 3 } else { 5 };
        // Avatars in the top bar (Settings → Party): overlapping
        // (each tucked -14) or side by side (8 px gaps); until
        // picked, as the avatar shape has it.
        let overlap = s.settings.overlap_avatars();
        let mut stack = row().key("party-avatars").items_center();
        for (i, member) in others.iter().take(shown_cap).enumerate() {
            let id = member.id.clone();
            let image = member.avatar_hash.as_deref().and_then(|h| s.member_avatar(h));
            let mut av = avatar_el(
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
                is_loading(member),
            )
            .on_press(move |s: &mut State| s.select_member(&id));
            av = avatar_hover_overlay(av, 48.0, s.settings.avatar_circle);
            if i > 0 {
                av = av.ml(if overlap { -14.0 } else { 8.0 });
            }
            stack = stack.child(av);
        }
        if others.len() > shown_cap {
            stack = stack.child(
                el().key("party-more")
                    .size(48.0, 48.0)
                    .ml(if overlap { -14.0 } else { 8.0 })
                    .radius(if s.settings.avatar_circle { 24.0 } else { 48.0 * 0.22 })
                    .fill(t.control_track)
                    .center()
                    .child(
                        text(format!("+{}", others.len() - shown_cap))
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    ),
            );
        }
        strip = strip.child(stack).child(el().w(10.0).h_full().a11y_hidden());
        if !compact {
            // Server name (the health probe's name, else the host)
            // + the party line (Dart `status.party`); clicking opens
            // the members card (party_strip.dart:162).
            let (server, party_text) = match &s.sync {
                Some(side) => {
                    let host = side.conn.params().map(|p| p.host.clone()).unwrap_or_default();
                    let port = side.conn.params().map(|p| p.port).unwrap_or(0);
                    let named = match s.health_for(&host, port) {
                        crate::state::RecentHealth::Online { name, .. } if !name.is_empty() => name,
                        _ => host,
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
                    .focusable(true)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover_fill(ix::STRIP_LABEL_HOVER)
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
            .focusable(true)
            .size(38.0, 38.0)
            .center()
            .radius(10.0)
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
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
            .child(el().w(4.0).h_full().a11y_hidden())
            .child(invite_button(t, dark, compact))
            .child(el().w(4.0).h_full().a11y_hidden())
            .child(strip_button("leave", "Leave", t, false, dark, State::leave_session));
    } else {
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
                .focusable(true)
                .px(14.0)
                .py(7.0)
                .radius(8.0)
                .fill(t.control_track)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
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
            .child(invite_button(t, dark, compact));
    }
    if trailing > 0.0 {
        strip = strip.child(el().w(trailing).h_full().a11y_hidden());
    }
    strip
}

/// The standing in words with its dot colour (Dart
/// `presenceText`, person_card.dart:104-118): "Watching",
/// "Loading…", "BRB · 4 min", "AFK · 12 min", "Out",
/// "Reconnecting (2 min)".
pub(crate) fn presence_text(member: &Member, now_ms: i64) -> (String, Color) {
    fn since_text(iso: &Option<String>, now_ms: i64) -> String {
        let Some(at) = iso.as_deref().and_then(starsync_core::parse_iso8601_utc_ms) else {
            return String::new();
        };
        let d = now_ms - at;
        if d >= 60_000 {
            format!("{} min", d / 60_000)
        } else {
            format!("{} s", (d / 1000).clamp(0, 59))
        }
    }
    fn since_suffix(iso: &Option<String>, now_ms: i64) -> String {
        let Some(at) = iso.as_deref().and_then(starsync_core::parse_iso8601_utc_ms) else {
            return String::new();
        };
        if now_ms - at < 60_000 {
            String::new()
        } else {
            format!(" · {}", since_text(iso, now_ms))
        }
    }
    if member.gone() {
        let standing = match member.presence_parsed() {
            Presence::In => "",
            Presence::Brb => " · BRB",
            _ => " · out",
        };
        let gone_since = since_text(&member.gone_since, now_ms);
        let text = if gone_since.is_empty() {
            format!("Reconnecting{standing}")
        } else {
            format!("Reconnecting ({gone_since}){standing}")
        };
        return (text, argb(0xFF9E9E9E));
    }
    match member.presence_parsed() {
        Presence::In if member.loading => ("Loading…".to_owned(), argb(0xFFFFC107)),
        Presence::In => ("Watching".to_owned(), argb(0xFF69F0AE)),
        Presence::Brb => (
            format!("BRB{}", since_suffix(&member.since, now_ms)),
            argb(0xFFE8C77A),
        ),
        Presence::Afk => (
            format!("AFK{}", since_suffix(&member.since, now_ms)),
            argb(0xFFB0BEC5),
        ),
        Presence::Out => ("Out".to_owned(), argb(0xFF9E9E9E)),
    }
}

fn pill(key: &'static str, label: &str, color: Color) -> El {
    el().key(key)
        .px(6.0)
        .py(1.0)
        .radius(6.0)
        .fill(color.alpha(0.15))
        .a11y_hidden()
        .child(text(label.to_owned()).font(TextStyle::new(10.0, 600.0)).color(color))
}

fn fact_row(key: &'static str, glyph: &str, color: Color, body: El) -> El {
    // No `.wrap()` here: wrap is a text-only setting (ignored on
    // this flex container — the pin warning at party.rs:687).
    // The text bodies wrap themselves (call sites); the grow
    // child gets min_w(0) so it can shrink instead of pushing
    // the row past the card.
    row().key(key)
        .pt(6.0)
        .gap(8.0)
        .items_start()
        .child(icon_text(glyph, 15.0, color))
        .child(body.grow(1.0).min_w(0.0))
}

fn action_chip<F>(key: String, label: String, glyph: Option<&'static str>, t: &tok::Theme, dark: bool, press: F) -> El
where
    F: Fn(&mut State) + 'static,
{
    let mut inner = row().items_center().gap(5.0);
    if let Some(glyph) = glyph {
        inner = inner.child(icon_text(glyph, 14.0, crate::view::primary(dark)));
    }
    inner = inner.child(text(label.clone()).font(TextStyle::new(12.0, 600.0)).color(t.text));
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .px(8.0)
        .py(6.0)
        .radius(8.0)
        .fill(Color::WHITE.alpha(0.06))
        .border(0.5, argb(0x1FFFFFFF))
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .on_press(press)
        .child(inner)
}

/// A Starsync version, quiet; amber when it is not the one this
/// app runs (Dart `VersionText`, party_strip.dart:720+).
fn version_text(key: String, label: Option<&str>, version: &str) -> El {
    let differs = version != crate::sync::APP_VERSION;
    let shown = match label {
        Some(label) => format!("{label} {version}"),
        None => version.to_owned(),
    };
    text(shown)
        .key(key)
        .font(TextStyle::new(12.0, 400.0))
        .color(if differs { argb(0xFFFFC107) } else { Color::WHITE.alpha(0.55) })
}

/// The first-join name prompt (Dart `NameCard`,
/// profile_card.dart:84-222): your picture (else the typed name's
/// initial) beside "Wait, what do we call you?" and the name
/// field, the colour swatches, the explainer, Cancel/OK. OK saves
/// the name to the profile and the waiting join goes on.
pub(crate) fn name_card(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let tint = color_from_wire(&s.settings.profile_color).unwrap_or(prim);
    let typed = s.name_prompt_text.text.trim().to_owned();
    let first = if typed.is_empty() {
        "?".to_owned()
    } else {
        typed.chars().next().map(|c| c.to_string()).unwrap_or_else(|| "?".to_owned())
    };
    let img = s.own_avatar();
    let avatar_el = avatar_el(
        "name-card-avatar".to_owned(),
        if typed.is_empty() { "?" } else { &typed },
        tint,
        img,
        Presence::In,
        false,
        false,
        false,
        s.settings.avatar_circle,
        64.0,
        false,
        false,
        false,
    );
    let _ = &first;
    let mut swatches = row().key("name-card-colors").gap(8.0).items_center();
    for wire in starsync_core::settings_schema::PROFILE_COLORS {
        let selected = s.settings.profile_color == wire;
        let owned = wire.to_owned();
        swatches = swatches.child(
            el().key(format!("name-card-color-{wire}"))
                .role("button")
                .label(owned.clone())
                .a11y_selected(selected)
                .focusable(true)
                .size(22.0, 22.0)
                .radius(if s.settings.avatar_circle { 11.0 } else { 6.0 })
                .border(2.0, if selected { t.text } else { Color::TRANSPARENT })
                .fill(color_from_wire(wire).unwrap_or(t.control_track))
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(move |s: &mut State| {
                    s.on_party_color_picked(&owned);
                }),
        );
    }
    let ok_empty = typed.is_empty();
    col().key("name-card")
        .w(360.0)
        .radius(14.0)
        .clip_rounded(14.0)
        .fill(tint.alpha(0.16))
        .border(1.0, tint.alpha(0.5))
        .role("dialog")
        .modal(true, |s: &mut State| s.name_prompt_cancel())
        .child(
            col().w_full().px(14.0).pt(14.0).pb(12.0).gap(12.0)
                .child(
                    row().w_full().gap(14.0).items_center()
                        .child(avatar_el)
                        .child(
                            col().grow(1.0).min_w(0.0).gap(4.0)
                                .child(text("Wait, what do we call you?").key("name-card-title").font(TextStyle::new(14.0, 600.0)).color(t.text))
                                .child(
                                    rune::text_input(&s.name_prompt_text, TextStyle::new(16.0, 400.0))
                                        .key("name-card-name")
                                        .label("Your name".to_owned())
                                        .placeholder("Your name".to_owned(), t.text_secondary)
                                        .color(t.text)
                                        .h(36.0)
                                        .px(10.0)
                                        .w_full()
                                        .radius(8.0)
                                        .fill(t.control_track)
                                        .single_line()
                                        .on_edit(|s: &mut State| &mut s.name_prompt_text)
                                        .on_submit(|s: &mut State, _tx: &mut Tx| s.name_prompt_ok()),
                                ),
                        ),
                )
                .child(swatches),
        )
        .child(
            col().px(14.0).pb(2.0).child(
                text("Others see your name, picture and colour. You can change them later from your avatar.")
                    .w_full()
                    .wrap()
                    .font(TextStyle::new(12.0, 400.0))
                    .color(t.text_secondary),
            ),
        )
        .child(
            row().w_full().justify_end().gap(8.0).px(12.0).pt(12.0).pb(12.0)
                .child(
                    el().key("name-card-cancel")
                        .role("button")
                        .label("Cancel".to_owned())
                        .focusable(true)
                        .px(12.0)
                        .py(7.0)
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(ix::HOVER)
                        .on_press(|s: &mut State| s.name_prompt_cancel())
                        .child(text("Cancel").font(type_::LABEL).color(t.text)),
                )
                .child(
                    el().key("name-card-ok")
                        .role("button")
                        .label("OK".to_owned())
                        .focusable(true)
                        .px(16.0)
                        .py(7.0)
                        .radius(8.0)
                        .fill(if ok_empty { t.control_track } else { prim })
                        .cursor(if ok_empty { rune::Cursor::Default } else { rune::Cursor::Pointer })
                        .hover(if ok_empty { Color::TRANSPARENT } else { ix::HOVER })
                        .on_press(|s: &mut State| s.name_prompt_ok())
                        .child(text("OK").font(type_::LABEL).color(if ok_empty { t.text_secondary } else { Color::WHITE })),
                ),
        )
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
                    el().absolute(0.0, 0.0).h(4.0).w(300.0 * fill as f32)
                        .radius(2.0)
                        .fill(bar_color)
                        .a11y_hidden(),
                )
                .child(el().absolute(149.0, -1.0).w(1.5).h(6.0).fill(Color::WHITE.alpha(0.7)).a11y_hidden()),
        );
    }
    row().key("source-line")
        .w_full()
        .px(10.0)
        .py(8.0)
        .radius(10.0)
        .label(delivery.explain())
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
    dark: bool,
    member: &Member,
    delivery: Option<&starsync_core::delivery::MemberDelivery>,
    server_now_ms: i64,
    relay_source: &str,
    is_loading: bool,
) -> El {
    use starsync_core::delivery::BufferHealth;
    let id = member.id.clone();
    let is_self = member.id == s.sync.as_ref().map(|side| side.coord.own_member_id()).unwrap_or_default()
        && !member.id.is_empty();
    let image = member.avatar_hash.as_deref().and_then(|h| s.member_avatar(h));
    let avatar = avatar_el(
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
    )
    .on_press(move |s: &mut State| s.select_member(&id));
    let avatar = avatar_hover_overlay(avatar, 40.0, s.settings.avatar_circle);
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
    let mut name_row = row().gap(8.0).items_center()
        .child(text(member.name.clone()).w_full().truncate().font(TextStyle::new(14.0, 600.0)).color(t.text));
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
                .focusable(true)
                .size(32.0, 32.0)
                .center()
                .radius(8.0)
                .cursor(rune::Cursor::Pointer)
                .hover(ix::HOVER)
                .on_press(move |s: &mut State| s.select_member(&menu_id))
                .child(icon_text(glyphs::MORE_VERTICAL, 18.0, t.text_secondary)),
        )
}

/// The members card (Dart `MembersCard`, party_strip.dart:468-578):
/// server + version header, the delivery source line, one tile
/// per member (host, watching, BRB, out, gone — you first among
/// equals), then the invite line.
pub(crate) fn members_card(s: &State, t: &tok::Theme, dark: bool) -> El {
    let prim = primary(dark);
    let muted = t.text_secondary;
    let Some(side) = &s.sync else {
        return el().key("members-card").a11y_hidden();
    };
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
    let (server_name, server_version) = match s.health_for(&host, port) {
        crate::state::RecentHealth::Online { name, version, .. } => {
            (if name.is_empty() { host.clone() } else { name }, version)
        }
        _ => (host.clone(), String::new()),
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
    let address = format!("{host}:{port}");
    if !host.is_empty() || !server_version.is_empty() {
        let mut line = row().gap(2.0).items_center();
        if !host.is_empty() {
            line = line.child(text(address).font(TextStyle::new(12.0, 400.0)).color(muted));
        }
        if !host.is_empty() && !server_version.is_empty() {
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
                let md = delivery
                    .as_ref()
                    .map(|d| starsync_core::delivery::member_delivery_of(member, st, d, server_now));
                card = card.child(member_tile(s, t, dark, member, md.as_ref(), server_now, &relay_source, is_loading));
            }
        }
    }
    card = card
        .child(el().h(4.0))
        .child(el().key("members-divider").w_full().h(1.0).fill(t.separator.alpha(0.5)))
        .child(
            row().w_full().px(12.0).py(6.0).child(
                el().key("copy-invite")
                    .role("button")
                    .label("Copy invite link".to_owned())
                    .focusable(true)
                    .px(8.0)
                    .py(6.0)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(ix::HOVER)
                    .on_press(|s: &mut State, tx: &mut Tx| s.invite_pressed(tx))
                    .child(
                        row().gap(8.0).items_center()
                            .child(icon_text(glyphs::COPY, 16.0, prim))
                            .child(text("Copy invite link").font(type_::LABEL).color(prim)),
                    ),
            ),
        );
    card
}

/// The pinned person card (Dart `PersonCard` 328 px): anchored
/// under the member's strip avatar, tinted with their colour,
/// 64 px picture, name + standing, host/passing pills, the facts
/// (can't-play / passing / app version) and the same action chips
/// as Dart's `memberActions`. A click outside or Esc closes it; an
/// action closes it too. Your own card is the same card (in-place
/// profile editing stays on Settings → Party). Anchored at the
/// root (pin `El::anchored` + modal + scale-anchor entrance,
/// 200 ms in — `Tx::popup_menu` is a no-op on Linux).
pub(crate) fn person_popover(s: &State, t: &tok::Theme, dark: bool) -> Option<El> {
    let side = s.sync.as_ref()?;
    let selected = s.selected_member.as_ref()?;
    let state = side.coord.last_state()?;
    let member = state.members.iter().find(|m| &m.id == selected)?.clone();
    let own_id = side.coord.own_member_id().to_owned();
    let is_self = member.id == own_id && !own_id.is_empty();
    let anchor_key = if is_self {
        "strip-profile".to_owned()
    } else {
        format!("member-{}", member.id)
    };
    let relay_source = state
        .media
        .as_ref()
        .and_then(|m| m.relay.as_ref())
        .map(|r| r.source.clone())
        .unwrap_or_default();
    let relaying = !relay_source.is_empty() && relay_source == member.id;
    let hold_video: Vec<String> = state.hold.as_ref().map(|h| h.video.clone()).unwrap_or_default();
    let loading = !member.gone()
        && state.media.is_some()
        && !member.presence_parsed().is_out()
        && (member.loading || hold_video.iter().any(|id| id == &member.id));
    let waited = member.presence_parsed() == Presence::Brb || loading;
    let is_out = member.presence_parsed().is_out();
    let first = first_word(&member.name).to_owned();
    let color = member_color(&member);
    let (presence_label, dot_color) = presence_text(&member, crate::sync::now_ms());

    // Header: picture 64, name, standing, pills.
    let image = member.avatar_hash.as_deref().and_then(|h| s.member_avatar(h));
    let picture = avatar_el(
        "person-picture".to_owned(),
        &member.name,
        color,
        image,
        member.presence_parsed(),
        member.gone(),
        member.error.is_some(),
        s.settings.badge_style == starsync_core::settings_schema::BadgeStyle::Words,
        s.settings.avatar_circle,
        64.0,
        member.host,
        relaying,
        loading,
    );
    let mut name_row = row().items_center().gap(6.0).child(
        text(member.name.clone())
            .key("person-name")
            .font(TextStyle::new(16.0, 700.0))
            .color(t.text),
    );
    if is_self {
        name_row = name_row.child(
            text("you".to_owned())
                .font(TextStyle::new(12.0, 500.0))
                .color(t.text_secondary),
        );
    }
    let mut header_col = col().gap(4.0)
        .child(name_row)
        .child(
            row().items_center().gap(6.0)
                .child(el().size(8.0, 8.0).radius(4.0).fill(dot_color).a11y_hidden())
                .child(
                    text(presence_label)
                        .key("person-presence")
                        .font(TextStyle::new(12.5, 400.0))
                        .color(t.text.alpha(0.78)),
                ),
        );
    if member.host || relaying {
        let mut pills = row().gap(6.0).pt(2.0);
        if member.host {
            pills = pills.child(pill("person-host-pill", "host", argb(0xFFFFC107)));
        }
        if relaying {
            pills = pills.child(pill(
                "person-relaying-pill",
                "passing the video on",
                argb(0xFF40C4FF),
            ));
        }
        header_col = header_col.child(pills);
    }
    let header = row().gap(14.0).items_start()
        .child(picture)
        .child(header_col.grow(1.0));

    // Facts (delivery's route detail needs Dart's deliveryOf — not
    // ported; the passing fact below carries the same news coarsely).
    let mut facts = col().key("person-facts");
    if let Some(error) = member.error.as_deref().filter(|e| !e.is_empty()) {
        facts = facts.child(fact_row(
            "person-error",
            glyphs::ALERT,
            argb(0xFFFF8A80),
            text(format!("Can't play this: {error}"))
                .wrap()
                .font(TextStyle::new(12.5, 400.0))
                .color(t.text),
        ));
    }
    if relaying {
        let what = s.now_playing().map(|np| match &np.episode {
            Some(ep) => format!("{} · {ep}", np.title),
            None => np.title.clone(),
        });
        let line = match what {
            Some(what) => format!("Passing on {what}"),
            None => "Passing on the video".to_owned(),
        };
        facts = facts.child(fact_row(
            "person-passing",
            glyphs::SERVER,
            argb(0xFF40C4FF),
            text(line).wrap().font(TextStyle::new(12.5, 400.0)).color(t.text),
        ));
    }
    if let Some(app) = member.app.as_deref().filter(|a| !a.is_empty()) {
        facts = facts.child(fact_row(
            "person-app",
            glyphs::INFO,
            t.text_secondary,
            row().gap(4.0)
                .child(text("Starsync".to_owned()).font(TextStyle::new(12.5, 400.0)).color(t.text_secondary))
                .child(text(app.to_owned()).font(TextStyle::new(12.5, 400.0)).color(t.text)),
        ));
    }

    // Actions (`memberActions`, person_card.dart:49-79).
    let id = member.id.clone();
    let mut actions = row().key("person-actions").gap(6.0).flex_wrap();
    if !is_self && waited {
        let id = id.clone();
        let label = format!("Don't wait for {first}");
        actions = actions.child(action_chip(
            "person-action-dontWaitFor".to_owned(),
            label,
            Some(glyphs::SKIP_FORWARD),
            t,
            dark,
            move |s: &mut State| {
                s.person_dont_wait(&id);
                s.close_person();
            },
        ));
    } else if !is_self && !is_out && !member.gone() {
        let id = id.clone();
        let label = format!("Wait for {first}");
        actions = actions.child(action_chip(
            "person-action-waitFor".to_owned(),
            label,
            Some(glyphs::COFFEE),
            t,
            dark,
            move |s: &mut State| {
                s.person_wait_for(&id);
                s.close_person();
            },
        ));
    }
    if !is_self {
        let id_nudge = id.clone();
        actions = actions.child(action_chip(
            "person-action-nudge".to_owned(),
            "Nudge".to_owned(),
            None,
            t,
            dark,
            move |s: &mut State| {
                s.person_nudge(&id_nudge);
                s.close_person();
            },
        ));
    }
    if is_self && is_out {
        actions = actions.child(action_chip(
            "person-action-join".to_owned(),
            "Join".to_owned(),
            Some(glyphs::LOG_IN),
            t,
            dark,
            |s: &mut State| {
                s.person_back_self();
                s.close_person();
            },
        ));
    } else if !is_out {
        let id_out = id.clone();
        actions = actions.child(action_chip(
            "person-action-out".to_owned(),
            "Out".to_owned(),
            Some(glyphs::EYE_OFF),
            t,
            dark,
            move |s: &mut State| {
                s.person_set_out(&id_out);
                s.close_person();
            },
        ));
    }

    let body = col()
        .child(el().key("person-header").px(14.0).pt(14.0).pb(12.0).child(header))
        .child(
            el().px(14.0).pb(10.0)
                .child(
                    col()
                        .child(el().h(1.0).fill(Color::WHITE.alpha(0.08)).a11y_hidden())
                        .child(facts)
                        .child(el().h(10.0).a11y_hidden())
                        .child(actions),
                ),
        );
    let card = el().key("person-card")
        .w(328.0)
        .radius(16.0)
        .clip_rounded(16.0)
        .backdrop_blur(rune::BackdropBlur::new(16.0))
        .fill(t.card.alpha(0.94))
        .border(0.5, t.separator.alpha(0.5))
        .child(
            el().key("person-tint")
                .absolute(0.0, 0.0)
                .w_full()
                .h(190.0)
                .linear_gradient(
                    std::f32::consts::PI,
                    [
                        (0.0, color.alpha(0.5)),
                        (0.5, color.alpha(0.2)),
                        (1.0, color.alpha(0.0)),
                    ],
                )
                .a11y_hidden(),
        )
        .child(body)
        .anchored(anchor_key, rune::Side::Bottom, rune::Align::Start, 8.0)
        .modal(true, |s: &mut State| s.close_person())
        .transition(
            rune::Transition::opacity()
                .combined(rune::Transition::scale_anchor(0.96, rune::Vec2::new(0.0, 0.0))),
        )
        .transition_motion(
            crate::view::ease_tween(0.2),
            rune::Curve::tween(0.12, rune::Easing::EASE_IN),
        );
    Some(card)
}
