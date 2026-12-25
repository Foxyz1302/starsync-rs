//! The toast cards (Dart `shell/toasts.dart`): `PartyToasts`' stacked
//! column, `ToastCard`'s face, and `shellToastFor`'s who/what split.
//! Placement is `app_shell.dart`'s `_toasts`: bottom-left at a 16 px
//! inset, lifted above the full player's control bar while the
//! transport shows (`controls_height` + inset), dropping back to the
//! inset when it hides.

use leaf_ui::fade_in_image;
use rune::tok::Theme;
use rune::{
    Beat, Color, Curve, Easing, El, Sequence, SurfaceFit, TextStyle, Transition, col, el, row,
    text,
};
use starsync_core::Presence;

use crate::state::PlayerMode;
use crate::state::State;
use crate::state::toasts::ToastItem;
use crate::view::icons::{glyphs, icon_text};
use crate::view::party::{avatar_el, member_color, name_color};
use crate::view::profile::with_person_hover;
use crate::view::{EASE, ease_tween, primary};

/// Flutter's `toastInset` (app_shell.dart:1067).
const TOAST_INSET: f32 = 16.0;
/// `ToastCard.avatarSize` / `avatarInset` (toasts.dart:256-257).
const AVATAR_SIZE: f32 = 38.0;
/// `ToastCard`'s max width (toasts.dart:268).
const CARD_MAX_W: f32 = 380.0;
/// `ToastCard`'s radius (toasts.dart:266).
const CARD_RADIUS: f32 = 14.0;

/// Entrance (toasts.dart:218-226): fade while sliding in from the
/// left, easeTime (320 ms) on the shell curve. A sequence (not a
/// presence transition) so it plays on poll-driven mounts too —
/// the leaf-ui image-fade pattern. Exit is the presence transition
/// on the card wrapper: fade + slide back out; the gap collapses
/// when the exiting card unmounts (Rune has no height-factor track
/// to animate the collapse itself).
const TOAST_IN_BEATS: &[Beat] = &[
    Beat::new(0.0).opacity(0.0).translate(-24.0, 0.0),
    Beat::new(0.32).opacity(1.0).translate(0.0, 0.0).easing(EASE),
];

fn toast_in_sequence() -> Sequence {
    Sequence::new(TOAST_IN_BEATS)
}

/// The kind icon for an actor toast's rest (toasts.dart:50-66).
/// `set you out` joins Dart's `sat you out`: the notice text says
/// "set", so Dart's own check never matched (its bedtime icon was
/// dead) — match the intent, not the typo.
fn kind_icon(rest: &str) -> &'static str {
    if rest.starts_with("joined") {
        glyphs::LOG_IN
    } else if rest.starts_with("left") {
        glyphs::LOG_OUT
    } else if rest.starts_with("lost connection") {
        glyphs::WIFI_OFF
    } else if rest.starts_with("is back") {
        glyphs::WIFI
    } else if rest.starts_with("sat you out") || rest.starts_with("set you out") {
        glyphs::MOON
    } else if rest.starts_with("nudged") {
        glyphs::BELL
    } else if rest.starts_with("changed") {
        glyphs::SWAP_HORIZ
    } else if rest.starts_with("added") {
        glyphs::LIST_PLUS
    } else {
        glyphs::INFO
    }
}

/// The sender resolved like Dart's `avatarForName` (avatar.dart:930):
/// by member id when the toast carries one, else by display name,
/// from the latest state when still there.
struct Sender {
    name: String,
    id: String,
    wire_color: Option<String>,
    color: Color,
    image: Option<rune::Image>,
    presence: Presence,
}

fn sender(s: &State, item: &ToastItem, actor: &str) -> Sender {
    let own_id = s
        .sync
        .as_ref()
        .map(|side| side.coord.own_member_id().to_owned())
        .unwrap_or_default();
    let member = s.sync.as_ref().and_then(|side| side.coord.last_state()).and_then(|state| {
        if !item.actor_id.is_empty() {
            state.members.iter().find(|m| m.id == item.actor_id)
        } else {
            state.members.iter().find(|m| m.name == actor)
        }
    });
    let name = member.map(|m| m.name.clone()).unwrap_or_else(|| actor.to_owned());
    let is_self = member.is_some_and(|m| !own_id.is_empty() && m.id == own_id);
    let image = member.and_then(|m| {
        if is_self {
            s.own_avatar()
                .or_else(|| m.avatar_hash.as_deref().and_then(|h| s.member_avatar(h)))
        } else {
            m.avatar_hash.as_deref().and_then(|h| s.member_avatar(h))
        }
    });
    Sender {
        color: member.map(member_color).unwrap_or_else(|| name_color(&name)),
        id: member
            .map(|m| m.id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| item.actor_id.clone()),
        wire_color: member.and_then(|m| m.color.clone()),
        image: image.cloned(),
        presence: member.map(|m| m.presence_parsed()).unwrap_or(Presence::In),
        name,
    }
}

/// The shell's who/what split (`shellToastFor`).
struct Split {
    who: Option<Sender>,
    icon: Option<&'static str>,
    body: String,
}

fn split(s: &State, item: &ToastItem) -> Split {
    let Some(actor) = item.actor.as_deref().filter(|a| !a.is_empty()) else {
        return Split { who: None, icon: Some(glyphs::INFO), body: item.text.clone() };
    };
    let who = sender(s, item, actor);
    if item.chat && item.text.starts_with(&format!("{actor}: ")) {
        return Split {
            who: Some(who),
            icon: None,
            body: item.text[actor.len() + 2..].to_owned(),
        };
    }
    let rest = item
        .text
        .strip_prefix(&format!("{actor} "))
        .unwrap_or(item.text.as_str())
        .to_owned();
    let icon = kind_icon(&rest);
    Split { who: Some(who), icon: Some(icon), body: rest }
}

/// A queue item's picture (toasts.dart `_Thumb`): 68x38, a blank
/// until the art landed.
fn thumb_el(s: &State, t: &Theme, item: &ToastItem) -> El {
    let mut thumb = el()
        .key(format!("toast-thumb-{}", item.seq))
        .size(68.0, 38.0)
        .radius(6.0)
        .clip_rounded(6.0)
        .fill(t.separator)
        .a11y_hidden();
    if let Some(image) = s.art_image(&item.thumb) {
        thumb = thumb.child(fade_in_image(
            image,
            format!("toast-thumb-img-{}", item.seq),
            SurfaceFit::Fill,
        ));
    }
    thumb
}

/// A screenshot's own picture (toasts.dart `_Picture`): at most
/// 68x52, its aspect kept.
fn picture_el(t: &Theme, item: &ToastItem) -> El {
    let mut pic = el()
        .key(format!("toast-picture-{}", item.seq))
        .size(68.0, 52.0)
        .radius(6.0)
        .clip_rounded(6.0)
        .fill(t.separator)
        .a11y_hidden();
    if let Some(image) = item
        .picture
        .as_ref()
        .filter(|img| img.is_ready() && img.error().is_none())
    {
        pic = pic.child(fade_in_image(
            image,
            format!("toast-picture-img-{}", item.seq),
            SurfaceFit::Fit,
        ));
    }
    pic
}

/// The sender's avatar with its hover card (toasts.dart:195-208):
/// the sender's picture is theirs, the rest of the card keeps its
/// own click behaviour.
fn sender_avatar_el(s: &State, who: &Sender, seq: u64) -> El {
    let key = format!("toast-person-{seq}");
    let avatar = avatar_el(
        key.clone(),
        &who.name,
        who.color,
        who.image.as_ref(),
        who.presence,
        false,
        false,
        s.settings.badge_style == starsync_core::settings_schema::BadgeStyle::Words,
        s.settings.avatar_circle,
        AVATAR_SIZE,
        false,
        false,
        false,
    );
    with_person_hover(avatar, &who.id, &who.name, who.wire_color.clone(), &key, true)
}

fn toast_card(s: &State, t: &Theme, dark: bool, item: &ToastItem, max_w: f32) -> El {
    let seq = item.seq;
    let accent = primary(dark);
    let split = split(s, item);
    // The text column's cap must reserve the whole row: padding
    // (10+16), the leading visual, one gap per extra child, the
    // trailing queue thumb and the crop action. A flat reserve
    // overflows max_w on sender+thumb cards and paints the thumb
    // outside the card.
    let leading_w = if split.who.is_some() {
        AVATAR_SIZE
    } else if item.picture.is_some() || !item.thumb.is_empty() {
        68.0
    } else {
        AVATAR_SIZE
    };
    let trailing_thumb = split.who.is_some() && !item.thumb.is_empty();
    let mut gaps = 12.0;
    if trailing_thumb {
        gaps += 12.0;
    }
    if item.action.is_some() {
        gaps += 12.0;
    }
    let text_cap = (max_w - 26.0 - gaps - leading_w
        - if trailing_thumb { 68.0 } else { 0.0 }
        - if item.action.is_some() { 18.0 } else { 0.0 })
        .max(1.0);
    // Clicks: chat toasts open the chat, a toast with its own action
    // runs it; the rest let clicks through (toasts.dart:180-190).
    let clickable = item.chat || item.action.is_some();

    // The leading visual (toasts.dart:275-286): the sender, else the
    // toast's own picture, else a queue thumb, else the kind icon in
    // a tinted circle. On a click-through card the sender is NOT in
    // the row (that body is inert, below): a same-size spacer holds
    // the slot and the avatar overlays it afterwards, exactly like
    // Dart's Stack + Positioned PersonHover.
    let leading = if let Some(who) = &split.who {
        if clickable {
            sender_avatar_el(s, who, seq)
        } else {
            el().size(AVATAR_SIZE, AVATAR_SIZE).a11y_hidden()
        }
    } else if item.picture.is_some() {
        picture_el(t, item)
    } else if !item.thumb.is_empty() {
        thumb_el(s, t, item)
    } else {
        el().key(format!("toast-icon-{seq}"))
            .size(AVATAR_SIZE, AVATAR_SIZE)
            .radius(AVATAR_SIZE / 2.0)
            .fill(accent.alpha(0.15))
            .center()
            .a11y_hidden()
            .child(icon_text(split.icon.unwrap_or(glyphs::INFO), 18.0, accent))
    };

    // Name line (bold 15 + the kind icon) over the body; chat bodies
    // are 15, the rest 14 (toasts.dart:292-317).
    let mut text_col = col().grow(1.0).min_w(0.0).max_w(text_cap).gap(2.0);
    if let Some(who) = &split.who {
        let mut name_row = row().gap(6.0).items_center().child(
            text(who.name.clone())
                .key(format!("toast-name-{seq}"))
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .font(TextStyle::new(15.0, 700.0))
                .color(t.text),
        );
        if let Some(icon) = split.icon {
            name_row = name_row.child(icon_text(icon, 16.0, accent).key(format!("toast-kind-{seq}")));
        }
        text_col = text_col.child(name_row);
    }
    let body_color = if item.chat || split.who.is_none() { t.text } else { t.text_secondary };
    text_col = text_col.child(
        text(split.body.clone())
            .key(format!("toast-body-{seq}"))
            .min_w(0.0)
            .max_w(text_cap)
            .wrap()
            .max_lines(3)
            .font(TextStyle::new(if item.chat { 15.0 } else { 14.0 }, 400.0))
            .color(body_color),
    );

    // Padding L10 T10 R16 B10 (toasts.dart:270); the row centres its
    // children on the app's own toasts, tops them on a sender's.
    let mut content = row()
        .pl(10.0)
        .pt(10.0)
        .pr(16.0)
        .pb(10.0)
        .gap(12.0)
        .min_w(0.0)
        .child(leading)
        .child(text_col);
    if split.who.is_none() {
        content = content.items_center();
    } else {
        content = content.items_start();
    }
    // A queue thumb rides at the right of a sender's toast
    // (toasts.dart:322-325); a screenshot's crop affordance marks
    // its click-to-edit (326-330).
    if trailing_thumb {
        content = content.child(thumb_el(s, t, item));
    }
    if item.action.is_some() {
        content = content.child(icon_text(glyphs::CROP, 18.0, t.text_secondary));
    }

    let surface_key = if !clickable {
        format!("toast-card-{seq}")
    } else if item.chat {
        format!("toast-open-chat-{seq}")
    } else {
        format!("toast-tap-{seq}")
    };
    let mut surface = el()
        .key(surface_key)
        .max_w(max_w)
        .radius(CARD_RADIUS)
        .fill(t.card.alpha(0.95))
        .shadow(2.0, 12.0, Color::BLACK.alpha(0.35))
        .child(content);
    if clickable {
        surface = surface
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut State| s.activate_toast(seq));
    } else {
        // Dart wraps a non-clickable card in IgnorePointer
        // (toasts.dart:181-182): inert here, so presses reach
        // whatever is under the card. The sender overlay below
        // stays live for its hover card.
        surface = surface.a11y_hidden();
    }

    let mut wrapper = el()
        .key(format!("toast-{seq}"))
        .transition(Transition::asymmetric(
            Transition::identity(),
            Transition::opacity().combined(Transition::offset(-24.0, 0.0)),
        ))
        .transition_motion(ease_tween(0.32), Curve::tween(0.32, Easing::EASE_IN))
        .sequence(toast_in_sequence())
        .child(surface);
    if !clickable {
        if let Some(who) = &split.who {
            wrapper = wrapper.child(sender_avatar_el(s, who, seq).absolute(10.0, 10.0));
        }
    }
    wrapper
}

/// The stacked toast column (app_shell.dart `_toasts`): bottom-left,
/// newest six, lifted over the full player's bottom control bar
/// while the transport shows. None when no toast is up.
pub(crate) fn toast_column(s: &State, t: &Theme, dark: bool, win_w: f32) -> Option<El> {
    let visible = s.toasts.visible();
    if visible.is_empty() {
        return None;
    }
    let over_player = s.player_mode() == PlayerMode::Full && s.transport_visible;
    let bottom = if over_player { s.controls_height() + TOAST_INSET } else { TOAST_INSET };
    let max_w = CARD_MAX_W.min((win_w - 2.0 * TOAST_INSET).max(1.0));
    // A growing spacer pins the cards to the bottom padding (the
    // stack's bottom edge rides at `bottom` whatever their heights);
    // the 8 px gap is Flutter's per-card top padding.
    let mut column = col()
        .key("toasts")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .pl(TOAST_INSET)
        .pr(TOAST_INSET)
        .pb(bottom)
        .gap(8.0)
        .items_start()
        .child(el().grow(1.0).a11y_hidden());
    for item in visible.iter() {
        column = column.child(toast_card(s, t, dark, item, max_w));
    }
    Some(column)
}
