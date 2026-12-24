//! The person card and the profile card (Dart `shell/person_card.dart`,
//! `shell/profile_card.dart`): one design for everyone, tinted glass,
//! live facts and member actions, your own card editable in place, the
//! profile card's app-wide links, the hover-intent card, the full-size
//! picture view and the first-join name card.

use rune::tok;
use rune::{
    Color, Cursor, El, Transition, TextStyle, Tx, Vec2, col, el, row, text, text_input,
};
use starsync_core::delivery::{Delivery, DeliveryKind, delivery_of, member_delivery_of, since_text};
use starsync_core::{Member, Presence, StateBroadcast};

use crate::state::{SettingsSection, State};
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::party::{
    avatar_el_with_progress, color_from_wire, loading_progress, member_color, name_color,
};
use crate::view::profile_edit::{
    self as edit, AvatarSpec, NameClose,
};
use crate::view::{PopTransition, argb, ease_tween, primary};
use leaf_ui::fade_in_image;

const CARD_W: f32 = 328.0;
const PICTURE_SIZE: f32 = 64.0;
const TINT_H: f32 = 190.0;
const GLASS: u32 = 0xD918181C;
const SOLID: u32 = 0xF518181C;
const GLASS_BORDER: u32 = 0x1FFFFFFF;
const GLASS_SHADOW: u32 = 0x66000000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CardSurface {
    Profile,
    Person,
    Hover,
    Settings,
}

impl CardSurface {
    fn close(self, s: &mut State) {
        match self {
            CardSurface::Profile => s.close_profile_card(),
            CardSurface::Person => s.close_person(),
            CardSurface::Hover => s.close_hover_card(),
            CardSurface::Settings => {}
        }
    }
}

struct MemberCardInfo {
    id: String,
    name: String,
    color: Color,
    image: Option<rune::Image>,
    presence: Presence,
    gone: bool,
    error: String,
    delivery: String,
    app: String,
    self_: bool,
    host: bool,
    relaying: bool,
    loading: bool,
    loading_progress: Option<f32>,
    presence_word: String,
    dot_color: Color,
    passing: Option<(String, String)>,
}

struct SessionFacts<'a> {
    state: Option<&'a StateBroadcast>,
    own_id: String,
    delivery: Option<Delivery>,
    server_now: i64,
    now_ms: i64,
}

fn session_facts(s: &State) -> SessionFacts<'_> {
    let now_ms = crate::sync::now_ms();
    let Some(side) = s.sync.as_ref() else {
        return SessionFacts { state: None, own_id: String::new(), delivery: None, server_now: now_ms, now_ms };
    };
    let state = side.coord.last_state();
    let own_id = side.coord.own_member_id().to_owned();
    let server_now = side.coord.server_now_ms(now_ms);
    let delivery = state.and_then(|st| {
        let names = |id: &str| s.member_names.get(id).cloned();
        delivery_of(st, &own_id, &names, server_now)
    });
    SessionFacts { state, own_id, delivery, server_now, now_ms }
}

fn presence_words(member: &Member, loading: bool, now_ms: i64) -> (String, Color) {
    let since = |iso: &Option<String>| -> String {
        let Some(at) = iso.as_deref().and_then(starsync_core::parse_iso8601_utc_ms) else {
            return String::new();
        };
        if now_ms - at < 60_000 {
            String::new()
        } else {
            format!(" · {}", since_text(at, now_ms))
        }
    };
    if member.gone() {
        let standing = match member.presence_parsed() {
            Presence::In => "",
            Presence::Brb => " · BRB",
            _ => " · out",
        };
        let since_gone = member
            .gone_since
            .as_deref()
            .and_then(starsync_core::parse_iso8601_utc_ms)
            .map(|at| format!(" ({})", since_text(at, now_ms)))
            .unwrap_or_default();
        return (
            format!("Reconnecting{since_gone}{standing}"),
            argb(0xFF9E9E9E),
        );
    }
    match member.presence_parsed() {
        Presence::In if loading => ("Loading…".to_owned(), argb(0xFFFFC107)),
        Presence::In => ("Watching".to_owned(), argb(0xFF00E676)),
        Presence::Brb => (format!("BRB{}", since(&member.since)), argb(0xFFE8C77A)),
        Presence::Afk => (format!("AFK{}", since(&member.since)), argb(0xFFB0BEC5)),
        Presence::Out => ("Out".to_owned(), argb(0xFF9E9E9E)),
    }
}

fn card_info(s: &State, facts: &SessionFacts, member: &Member) -> MemberCardInfo {
    let self_ = !facts.own_id.is_empty() && member.id == facts.own_id;
    let color = if self_ {
        color_from_wire(&s.hello_color()).unwrap_or_else(|| member_color(member))
    } else {
        member_color(member)
    };
    let image = if self_ {
        s.own_avatar().cloned().or_else(|| {
            member.avatar_hash.as_deref().and_then(|h| s.member_avatar(h).cloned())
        })
    } else {
        member.avatar_hash.as_deref().and_then(|h| s.member_avatar(h).cloned())
    };
    let relay_source = facts
        .state
        .and_then(|st| st.media.as_ref())
        .and_then(|m| m.relay.as_ref())
        .map(|r| r.source.clone())
        .unwrap_or_default();
    let relaying = !relay_source.is_empty() && relay_source == member.id;
    let hold_video: Vec<String> = facts
        .state
        .and_then(|st| st.hold.as_ref())
        .map(|h| h.video.clone())
        .unwrap_or_default();
    let has_media = facts.state.and_then(|st| st.media.as_ref()).is_some();
    let loading = !member.gone()
        && has_media
        && !member.presence_parsed().is_out()
        && (member.loading || hold_video.iter().any(|id| id == &member.id));
    let progress = loading_progress(member, loading, facts.state, facts.server_now);
    let (presence_word, dot_color) = presence_words(member, loading, facts.now_ms);
    let delivery_detail = facts
        .delivery
        .as_ref()
        .and_then(|d| {
            facts
                .state
                .map(|st| member_delivery_of(member, st, d, facts.server_now).detail())
        })
        .unwrap_or_default();
    let passing = if let Some(d) = facts.state.and(facts.delivery.as_ref()) {
        if !d.source_id.is_empty() && d.source_id == member.id {
            let what = match s.now_playing() {
                Some(np) => match np.episode {
                    Some(ep) => format!("{} · {ep}", np.title),
                    None => np.title,
                },
                None => "the video".to_owned(),
            };
            let verb = if d.kind == DeliveryKind::HostFile { "Hosts" } else { "Passing on" };
            Some((format!("{verb} {what}"), d.detail()))
        } else {
            None
        }
    } else {
        None
    };
    MemberCardInfo {
        id: member.id.clone(),
        name: member.name.clone(),
        color,
        image,
        presence: member.presence_parsed(),
        gone: member.gone(),
        error: member.error.clone().unwrap_or_default(),
        delivery: delivery_detail,
        app: member.app.clone().unwrap_or_default(),
        self_,
        host: member.host,
        relaying,
        loading,
        loading_progress: progress,
        presence_word,
        dot_color,
        passing,
    }
}

fn self_offline_info(s: &State) -> MemberCardInfo {
    let color = color_from_wire(&s.hello_color())
        .unwrap_or_else(|| Color::srgba_u8(0x67, 0x3a, 0xb7, 255));
    MemberCardInfo {
        id: String::new(),
        name: s.settings.name.clone(),
        color,
        image: s.own_avatar().cloned(),
        presence: Presence::In,
        gone: false,
        error: String::new(),
        delivery: String::new(),
        app: String::new(),
        self_: true,
        host: false,
        relaying: false,
        loading: false,
        loading_progress: None,
        presence_word: "Just you".to_owned(),
        dot_color: argb(0xFF757575),
        passing: None,
    }
}

fn fallback_info(h: &crate::state::HoverCard) -> MemberCardInfo {
    let color = h
        .color
        .as_deref()
        .and_then(color_from_wire)
        .unwrap_or_else(|| name_color(&h.name));
    MemberCardInfo {
        id: h.id.clone(),
        name: h.name.clone(),
        color,
        image: None,
        presence: Presence::In,
        gone: false,
        error: String::new(),
        delivery: String::new(),
        app: String::new(),
        self_: false,
        host: false,
        relaying: false,
        loading: false,
        loading_progress: None,
        presence_word: "Not in the server".to_owned(),
        dot_color: argb(0xFF757575),
        passing: None,
    }
}

/// One small rounded label ("host", "passing the video on").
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
    row().key(key)
        .pt(6.0)
        .gap(8.0)
        .items_start()
        .child(icon_text(glyph, 15.0, color))
        .child(body.grow(1.0).min_w(0.0))
}

fn name_style() -> TextStyle {
    TextStyle::new(16.0, 700.0).lh(19.2)
}

fn action_chip<F>(key: String, label: String, glyph: Option<&'static str>, t: &tok::Theme, dark: bool, press: F) -> El
where
    F: Fn(&mut State) + 'static,
{
    let mut inner = row().items_center().gap(5.0);
    if let Some(glyph) = glyph {
        inner = inner.child(icon_text(glyph, 14.0, primary(dark)));
    }
    inner = inner.child(text(label.clone()).font(TextStyle::new(12.0, 600.0)).color(t.text));
    el().key(key)
        .role("button")
        .label(label.clone())
        .help(label)
        .focusable(true)
        .px(8.0)
        .py(6.0)
        .radius(8.0)
        .fill(Color::WHITE.alpha(0.06))
        .border(0.5, argb(0x1FFFFFFF))
        .cursor(Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(press)
        .child(inner)
}

fn short_name(name: &str) -> String {
    let trimmed = name.trim();
    let first = trimmed.split_whitespace().next().unwrap_or("");
    if first.is_empty() { "them".to_owned() } else { first.to_owned() }
}

fn member_action_chips(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    info: &MemberCardInfo,
    surface: CardSurface,
) -> El {
    let first = short_name(&info.name);
    let is_out = info.presence.is_out();
    let waited = info.presence == Presence::Brb || info.loading;
    let id = info.id.clone();
    let mut actions = row().key("person-actions").flex_wrap().gaps(6.0, 6.0);
    if !info.self_ && waited {
        let id = id.clone();
        let label = format!("Don't wait for {first}");
        actions = actions.child(action_chip(
            "person-action-dontWaitFor".to_owned(),
            label,
            Some(glyphs::FAST_FORWARD),
            t,
            dark,
            move |s: &mut State| {
                s.person_dont_wait(&id);
                surface.close(s);
            },
        ));
    } else if !info.self_ && !is_out && !info.gone {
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
                surface.close(s);
            },
        ));
    }
    if !info.self_ {
        let id_nudge = id.clone();
        actions = actions.child(action_chip(
            "person-action-nudge".to_owned(),
            "Nudge".to_owned(),
            None,
            t,
            dark,
            move |s: &mut State| {
                s.person_nudge(&id_nudge);
                surface.close(s);
            },
        ));
    }
    if info.self_ && is_out {
        actions = actions.child(action_chip(
            "person-action-join".to_owned(),
            "Join".to_owned(),
            Some(glyphs::LOG_IN),
            t,
            dark,
            move |s: &mut State| {
                s.person_back_self();
                surface.close(s);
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
                surface.close(s);
            },
        ));
    }
    let _ = s;
    actions
}

fn card_frame(key: &str, tint: Color, glass: bool, child: El) -> El {
    let mut frame = el().key(key.to_owned())
        .w(CARD_W)
        .radius(16.0)
        .clip_rounded(16.0)
        .border(0.5, argb(GLASS_BORDER));
    if glass {
        frame = frame
            .backdrop_blur(rune::BackdropBlur::new(16.0))
            .fill(argb(GLASS))
            .shadow(8.0, 24.0, argb(GLASS_SHADOW));
    } else {
        frame = frame.fill(argb(SOLID));
    }
    frame
        .child(
            el().key("person-tint")
                .absolute(0.0, 0.0)
                .w_full()
                .h(TINT_H)
                .linear_gradient(
                    std::f32::consts::PI,
                    [
                        (0.0, tint.alpha(0.5)),
                        (0.5, tint.alpha(0.2)),
                        (1.0, tint.alpha(0.0)),
                    ],
                )
                .a11y_hidden(),
        )
        .child(child)
}

#[allow(clippy::too_many_arguments)]
fn card_view(
    s: &State,
    _t: &tok::Theme,
    _dark: bool,
    info: &MemberCardInfo,
    here: bool,
    away: Option<&str>,
    passing: Option<(String, String)>,
    edit: bool,
    everyone: bool,
    footer: Vec<El>,
    glass: bool,
    name_key: &str,
    swatch_prefix: &str,
    surface: CardSurface,
) -> El {
    // Profile cards sit on their fixed dark tinted surface, so their
    // contents always use the dark palette (white text) even in light mode.
    let dark_theme = crate::view::theme(true);
    let t = &dark_theme;
    let dark = true;
    let muted = t.text_secondary;
    let has_picture = !s.settings.avatar_png_b64.is_empty();
    let spec = AvatarSpec {
        name: &info.name,
        color: info.color,
        image: info.image.as_ref(),
        presence: info.presence,
        gone: info.gone,
        error: !info.error.is_empty(),
        host: info.host,
        relaying: info.relaying,
        loading: info.loading,
    };
    let words = s.settings.badge_style == starsync_core::settings_schema::BadgeStyle::Words;
    let circle = s.settings.avatar_circle;
    let picture: El = if edit {
        edit::profile_picture(s, t, dark, &spec, here, PICTURE_SIZE)
    } else if let Some(image) = info.image.as_ref() {
        let name = info.name.clone();
        let img = image.clone();
        let avatar = avatar_el_with_progress(
            "person-picture-avatar".to_owned(),
            &info.name,
            info.color,
            Some(image),
            info.presence,
            info.gone,
            !info.error.is_empty(),
            words,
            circle,
            PICTURE_SIZE,
            info.host,
            info.relaying,
            info.loading,
            info.loading_progress,
        )
        .focusable(false)
        .a11y_hidden();
        el().key("person-picture")
            .role("button")
            .label("View picture".to_owned())
            .help("View picture")
            .help_delay(0.5)
            .focusable(true)
            .cursor(Cursor::ZoomIn)
            .press_brightness(0.86)
            .press_motion(ix::press_down(), ix::press_up())
            .on_press(move |s: &mut State, _tx: &mut Tx| s.open_picture_view(name.clone(), img.clone()))
            .child(avatar)
    } else {
        avatar_el_with_progress(
            "person-picture-avatar".to_owned(),
            &info.name,
            info.color,
            None,
            info.presence,
            info.gone,
            !info.error.is_empty(),
            words,
            circle,
            PICTURE_SIZE,
            info.host,
            info.relaying,
            info.loading,
            info.loading_progress,
        )
    };

    let name_el: El = if edit {
        let close = match surface {
            CardSurface::Profile => NameClose::Profile,
            CardSurface::Person => NameClose::Person,
            _ => NameClose::None,
        };
        edit::profile_name(s, t, dark, name_key, close)
    } else {
        let mut name_row = row().key("person-name").w_full().items_start();
        if info.self_ {
            name_row = name_row
                .child(
                    text(info.name.clone())
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap()
                        .max_lines(2)
                        .font(name_style())
                        .color(t.text),
                )
                .child(
                    text("  you".to_owned())
                        .font(TextStyle::new(12.0, 500.0))
                        .color(muted),
                );
        } else {
            name_row = name_row.child(
                text(info.name.clone())
                    .w_full()
                    .wrap()
                    .max_lines(2)
                    .font(name_style())
                    .color(t.text),
            );
        }
        name_row
    };
    let (presence_text, dot) = if here {
        (info.presence_word.clone(), info.dot_color)
    } else {
        (
            away.unwrap_or("Not in the server").to_owned(),
            argb(0xFF757575),
        )
    };
    let mut header_col = col().grow(1.0).min_w(0.0).gap(4.0)
        .child(name_el)
        .child(
            row().w_full().gap(6.0).items_center()
                .child(el().size(8.0, 8.0).radius(4.0).fill(dot).a11y_hidden())
                .child(
                    text(presence_text)
                        .key("person-presence")
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .font(TextStyle::new(12.5, 400.0))
                        .color(t.text.alpha(0.78)),
                ),
        );
    if here && (info.host || info.relaying) {
        let mut pills = row().pt(6.0).flex_wrap().gaps(4.0, 6.0);
        if info.host {
            pills = pills.child(pill("person-host-pill", "host", argb(0xFFFFC107)));
        }
        if info.relaying {
            pills = pills.child(pill(
                "person-relaying-pill",
                "passing the video on",
                argb(0xFF40C4FF),
            ));
        }
        header_col = header_col.child(pills);
    }
    if edit {
        header_col = header_col
            .child(el().h(8.0).a11y_hidden());
    }
    let mut header = col().w_full().px(14.0).pt(14.0).pb(12.0).child(
        row().w_full().gap(14.0).items_center()
            .child(picture)
            .child(header_col),
    );
    if edit {
        header = header
            .child(el().h(4.0).a11y_hidden())
            .child(edit::profile_colors(s, t, dark, swatch_prefix));
    }

    let mut body = col().w_full().px(14.0).pb(10.0);
    if edit {
        if has_picture {
            let kb = s.settings.avatar_kb();
            let remove = el().key("profile-remove-picture")
                .role("button")
                .label("Remove picture".to_owned())
                .help("Remove picture")
                .focusable(true)
                .px(8.0)
                .py(4.0)
                .radius(8.0)
                .cursor(Cursor::Pointer)
                .hover(ix::HOVER)
                .pressable()
                .on_press(|s: &mut State| s.remove_profile_picture())
                .child(
                    text("Remove picture".to_owned())
                        .font(TextStyle::new(12.5, 500.0))
                        .color(primary(dark)),
                );
            body = body.child(
                row().w_full().gap(8.0).items_center()
                    .child(icon_text(glyphs::IMAGE, 15.0, muted))
                    .child(
                        text(format!("Picture · {kb} KB"))
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .font(TextStyle::new(12.0, 400.0))
                            .color(muted),
                    )
                    .child(remove),
            );
        }
        if let Some(error) = &s.party_avatar_error {
            body = body.child(
                el().pt(4.0).child(
                    text(error.clone())
                        .w_full()
                        .wrap()
                        .font(TextStyle::new(12.0, 400.0))
                        .color(edit::error_color()),
                ),
            );
        }
        let explain = if here {
            "Name, picture and colour update for everyone in the server right away."
        } else {
            "Others see your name, picture and colour when they join you or you join them."
        };
        body = body.child(
            el().pt(if has_picture { 0.0 } else { 2.0 }).child(
                text(explain.to_owned())
                    .w_full()
                    .wrap()
                    .font(TextStyle::new(12.0, 400.0))
                    .color(muted),
            ),
        );
    }
    if here {
        body = body
            .child(el().h(10.0).a11y_hidden())
            .child(el().w_full().h(1.0).fill(Color::WHITE.alpha(0.08)).a11y_hidden())
            .child(el().h(2.0).a11y_hidden());
        let mut facts = col().w_full();
        if !info.error.is_empty() {
            facts = facts.child(fact_row(
                "person-error",
                glyphs::ALERT,
                argb(0xFFFF8A80),
                text(format!("Can't play this: {}", info.error))
                    .wrap()
                    .font(TextStyle::new(12.5, 400.0))
                    .color(t.text),
            ));
        }
        if !info.delivery.is_empty() && passing.is_none() {
            facts = facts.child(fact_row(
                "person-route",
                glyphs::SWAP_HORIZ,
                muted,
                text(info.delivery.clone())
                    .wrap()
                    .font(TextStyle::new(12.5, 400.0))
                    .color(t.text),
            ));
        }
        if let Some((what, how)) = &passing {
            let mut lines = col().w_full();
            lines = lines.child(
                text(what.clone())
                    .wrap()
                    .font(TextStyle::new(12.5, 400.0))
                    .color(t.text),
            );
            if !how.is_empty() {
                lines = lines.child(
                    text(how.clone())
                        .wrap()
                        .font(TextStyle::new(11.5, 400.0))
                        .color(muted),
                );
            }
            facts = facts.child(fact_row(
                "person-passing",
                glyphs::RADIO_TOWER,
                argb(0xFF40C4FF),
                lines,
            ));
        }
        if !info.app.is_empty() {
            let differs = info.app != crate::sync::APP_VERSION;
            let version_color = if differs { argb(0xFFFFE082) } else { muted.alpha(0.8) };
            let mut ver = text(info.app.clone())
                .font(TextStyle::new(11.0, if differs { 600.0 } else { 400.0 }))
                .color(version_color);
            if differs {
                ver = ver.help(format!("You run {}", crate::view::party::short_version()));
            }
            let app_row = row().items_center()
                .child(text("Starsync ".to_owned()).font(TextStyle::new(12.5, 400.0)).color(muted))
                .child(ver);
            facts = facts.child(fact_row("person-app", glyphs::INFO, muted, app_row));
        }
        body = body
            .child(facts)
            .child(el().h(10.0).a11y_hidden())
            .child(member_action_chips(s, t, dark, info, surface));
        if everyone {
            body = body.child(
                el().pt(4.0).child(
                    el().key("person-everyone")
                        .role("button")
                        .label("Everyone in the server".to_owned())
                        .help("Everyone in the server")
                        .focusable(true)
                        .px(8.0)
                        .py(8.0)
                        .radius(8.0)
                        .cursor(Cursor::Pointer)
                        .hover(ix::HOVER)
                        .pressable()
                        .on_press(|s: &mut State| s.open_members_from_card())
                        .child(
                            row().items_center().gap(8.0)
                                .child(icon_text(glyphs::USERS, 16.0, primary(dark)))
                                .child(
                                    text("Everyone in the server".to_owned())
                                        .font(TextStyle::new(12.5, 500.0))
                                        .color(primary(dark)),
                                ),
                        ),
                ),
            );
        }
    }
    if !footer.is_empty() {
        let mut links = col().w_full().py(4.0);
        for link in footer {
            links = links.child(link);
        }
        body = body
            .child(el().w_full().h(1.0).fill(Color::WHITE.alpha(0.08)).a11y_hidden())
            .child(links);
    }
    let content = col().w_full().child(header).child(body);
    card_frame("person-card", info.color, glass, content)
}

fn footer_link<F>(
    key: &'static str,
    glyph: &'static str,
    label: String,
    trailing: Option<El>,
    t: &tok::Theme,
    press: F,
) -> El
where
    F: Fn(&mut State) + 'static,
{
    let mut row_el = row().key(key)
        .role("button")
        .label(label.clone())
        .focusable(true)
        .w_full()
        .h(40.0)
        .px(16.0)
        .gap(16.0)
        .items_center()
        .cursor(Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(press)
        .child(icon_text(glyph, 20.0, t.text_secondary))
        .child(
            text(label)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .font(TextStyle::new(16.0, 400.0))
                .color(t.text),
        );
    if let Some(trailing) = trailing {
        row_el = row_el.child(trailing);
    }
    row_el
}

fn profile_footer(s: &State, _t: &tok::Theme, _dark: bool) -> Vec<El> {
    // The profile card's footer is part of the same dark card surface.
    let dark_theme = crate::view::theme(true);
    let t = &dark_theme;
    let small = || TextStyle::new(12.0, 400.0);
    let linked = s
        .jellyfin_accounts
        .as_ref()
        .map(|store| {
            store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .accounts()
                .len()
        })
        .unwrap_or(0);
    let library_trailing = text(if linked == 0 { "none".to_owned() } else { format!("{linked} linked") })
        .font(small())
        .color(t.text_secondary);
    let offer_version = s.updater.offer_version();
    let (updates_label, updates_trailing) = match offer_version {
        Some(version) => (
            format!("Update to {version}"),
            Some(
                el().px(6.0).py(1.0).radius(6.0)
                    .fill(argb(0xFF00E676).alpha(0.15))
                    .child(
                        text("new".to_owned())
                            .font(TextStyle::new(10.0, 600.0))
                            .color(argb(0xFF00E676)),
                    ),
            ),
        ),
        None => ("Updates".to_owned(), None),
    };
    vec![
        footer_link(
            "profile-link-library",
            glyphs::LIBRARY,
            "Library & accounts".to_owned(),
            Some(library_trailing),
            t,
            |s: &mut State| s.open_profile_settings(SettingsSection::Library),
        ),
        footer_link(
            "profile-link-settings",
            glyphs::SETTINGS,
            "Settings".to_owned(),
            None,
            t,
            |s: &mut State| s.open_profile_settings(SettingsSection::Party),
        ),
        footer_link(
            "profile-link-updates",
            glyphs::REFRESH,
            updates_label,
            updates_trailing,
            t,
            |s: &mut State| s.open_profile_settings(SettingsSection::Updates),
        ),
        footer_link(
            "profile-link-help",
            glyphs::INFO,
            "Help & about".to_owned(),
            None,
            t,
            |s: &mut State| s.open_profile_settings(SettingsSection::Help),
        ),
    ]
}

/// The profile card (Dart `ProfileCard`): your own card, editable in
/// place, with the app-wide links under it. Returns the layer with its
/// click-away scrim; anchored at Dart Alignment(-0.97, -0.84).
pub(crate) fn profile_card_layer(
    s: &State,
    t: &tok::Theme,
    dark: bool,
    win_w: f32,
    win_h: f32,
) -> Option<El> {
    if !s.profile_card_open {
        return None;
    }
    let facts = session_facts(s);
    let online = s.sync.as_ref().is_some_and(|side| {
        (side.conn.state().online() || side.conn.state().retrying()) && !side.coord.is_alone()
    });
    let self_member = if online {
        facts.state.and_then(|st| {
            st.members
                .iter()
                .find(|m| !facts.own_id.is_empty() && m.id == facts.own_id)
                .cloned()
        })
    } else {
        None
    };
    let (info, here, away) = match self_member {
        Some(member) => {
            let info = card_info(s, &facts, &member);
            (info, true, None)
        }
        None => (self_offline_info(s), false, Some("Just you".to_owned())),
    };
    let footer = profile_footer(s, t, dark);
    let card = card_view(
        s,
        t,
        dark,
        &info,
        here,
        away.as_deref(),
        if here { info.passing.clone() } else { None },
        true,
        true,
        footer,
        true,
        "profile-name",
        "profile",
        CardSurface::Profile,
    )
    .modal(true, |s: &mut State| s.close_profile_card())
    .focus_return("strip-profile")
    .transition(
        Transition::opacity()
            .combined(Transition::scale_anchor(0.96, Vec2::new(0.0, 0.0))),
    )
    .transition_motion(ease_tween(0.32), rune::Curve::tween(0.32, rune::Easing::EASE_IN));
    let pad_left = ((win_w - CARD_W).max(0.0) * 0.015).max(0.0);
    let _ = win_h;
    Some(
        el().key("profile-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .child(
                el().key("profile-scrim")
                    .absolute(0.0, 0.0)
                    .w_full()
                    .h_full()
                    .cursor(Cursor::Default)
                    .on_press(|s: &mut State| s.close_profile_card()),
            )
            .child(
                // Dart Align(Alignment(-0.97, -0.84)): 1.5 % of the free
                // width from the left, 8 % of the free height from the top.
                col().w_full().h_full()
                    .items_start()
                    .child(el().grow(8.0).a11y_hidden())
                    .child(
                        row().w_full().pl(pad_left).items_start().child(card),
                    )
                    .child(el().grow(92.0).a11y_hidden()),
            ),
    )
}

/// The pinned person card (Dart `showPersonCard`): anchored under the
/// clicked member, editable in place when it is you; a click outside or
/// Esc closes it.
pub(crate) fn person_popover(s: &State, t: &tok::Theme, dark: bool) -> Option<El> {
    let side = s.sync.as_ref()?;
    let selected = s.selected_member.as_ref()?;
    let state = side.coord.last_state()?;
    let member = state.members.iter().find(|m| &m.id == selected)?.clone();
    let facts = session_facts(s);
    let info = card_info(s, &facts, &member);
    let is_self = info.self_;
    // Chat can show members with no mounted strip avatar. If the feed
    // rolls over while pinned, keep the card beside the chat panel.
    let anchor_key = if let Some(row) = s.person_chat_row.filter(|_| s.chat_open) {
        let entry = side.coord.feed_log().iter()
            .filter(|e| s.show_activity || e.action == "chat")
            .nth(row);
        if entry.is_some_and(|e| e.action == "chat" && e.actor_id.as_ref() == Some(selected)) {
            format!("feed-avatar-{row}")
        } else {
            "chat-panel".to_owned()
        }
    } else if !s.person_everyone && s.members_open {
        format!("member-tile-avatar-{}", member.id)
    } else {
        format!("member-{}", member.id)
    };
    let card = card_view(
        s,
        t,
        dark,
        &info,
        true,
        None,
        info.passing.clone(),
        is_self,
        s.person_everyone,
        Vec::new(),
        true,
        "profile-name",
        "profile",
        CardSurface::Person,
    )
    .anchored(anchor_key, rune::Side::Bottom, rune::Align::Start, 8.0)
    .modal(true, |s: &mut State| s.close_person())
    .transition(
        Transition::opacity()
            .combined(Transition::scale_anchor(0.96, Vec2::new(0.0, 0.0))),
    )
    .transition_motion(ease_tween(0.2), rune::Curve::tween(0.12, rune::Easing::EASE_IN));
    Some(card)
}

/// The hover-intent card (`PersonHover`): shown 450 ms after resting on
/// a person, kept while the mouse is on it, hidden 220 ms after
/// leaving both, pinned on a click. Not modal.
pub(crate) fn hover_card(s: &State, t: &tok::Theme, dark: bool) -> Option<El> {
    let hover = s.hover_card.as_ref()?;
    if !hover.opened {
        return None;
    }
    let facts = session_facts(s);
    let member = facts
        .state
        .and_then(|st| st.members.iter().find(|m| m.id == hover.id).cloned());
    let (info, here) = match member {
        Some(member) => (card_info(s, &facts, &member), true),
        None => (fallback_info(hover), false),
    };
    let card = card_view(
        s,
        t,
        dark,
        &info,
        here,
        None,
        if here { info.passing.clone() } else { None },
        false,
        hover.everyone && here,
        Vec::new(),
        true,
        "profile-name",
        "profile",
        CardSurface::Hover,
    );
    Some(
        el().key("person-card-hover")
            .anchored(hover.anchor.clone(), rune::Side::Bottom, rune::Align::Start, 8.0)
            .on_hover_change(|s: &mut State, inside, tx| {
                let now = tx.clock();
                if inside {
                    s.hover_card_enter(now, tx);
                } else {
                    s.hover_card_leave(now, tx);
                }
            })
            .press_brightness(0.94)
            .press_motion(ix::press_down(), ix::press_up())
            .on_press(|s: &mut State| s.pin_hover_card())
            .transition(
                Transition::opacity()
                    .combined(Transition::scale_anchor(0.96, Vec2::new(0.0, 0.0))),
            )
            .transition_motion(ease_tween(0.18), rune::Curve::tween(0.1, rune::Easing::EASE_IN))
            .child(card),
    )
}

/// Settings → Party → You: your own card on a solid surface (Dart
/// `YouPanel`'s `PersonCard.you(glass: false, nameKey: party-name)`).
pub(crate) fn settings_you_card(s: &State, t: &tok::Theme, dark: bool) -> El {
    let facts = session_facts(s);
    let online = s.sync.as_ref().is_some_and(|side| {
        (side.conn.state().online() || side.conn.state().retrying()) && !side.coord.is_alone()
    });
    let self_member = if online {
        facts.state.and_then(|st| {
            st.members
                .iter()
                .find(|m| !facts.own_id.is_empty() && m.id == facts.own_id)
                .cloned()
        })
    } else {
        None
    };
    let (info, here, away) = match self_member {
        Some(member) => {
            let info = card_info(s, &facts, &member);
            (info, true, None)
        }
        None => (self_offline_info(s), false, Some("Just you".to_owned())),
    };
    card_view(
        s,
        t,
        dark,
        &info,
        here,
        away.as_deref(),
        if here { info.passing.clone() } else { None },
        true,
        true,
        Vec::new(),
        false,
        "party-name",
        "party",
        CardSurface::Settings,
    )
}

/// The full-size member picture (Dart `showPictureView`): over a
/// black54 backdrop, the picture at up to 320 px with the name under it;
/// a click or Esc closes it.
pub(crate) fn picture_view_layer(
    s: &State,
    _t: &tok::Theme,
    _dark: bool,
    win_w: f32,
    win_h: f32,
) -> Option<El> {
    let (name, image) = s.picture_view.as_ref()?;
    let side = 320.0f32.min(win_w.min(win_h) - 96.0).max(64.0);
    Some(
        el().key("picture-view-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(argb(0x8A000000))
            .cursor(Cursor::Default)
            .modal(true, |s: &mut State| s.close_picture_view())
            .on_press(|s: &mut State| s.close_picture_view())
            .transition(Transition::opacity())
            .transition_opacity_motion(ease_tween(0.16), ease_tween(0.12))
            .child(
                row().w_full().h_full().justify_center().items_center().child(
                    col().key("person-picture-view").items_center().gap(14.0).pop_in()
                        .child(
                            el().size(side, side)
                                .radius(24.0)
                                .clip_rounded(24.0)
                                .fill(argb(0x2218181C))
                                .shadow(12.0, 32.0, argb(0x88000000))
                                .child(fade_in_image(image, "picture-view-img", rune::SurfaceFit::Fill)),
                        )
                        .child(
                            text(name.clone())
                                .font(TextStyle::new(18.0, 700.0))
                                .color(Color::WHITE),
                        ),
                ),
            ),
    )
}

/// The crop picker's centred dim layer (Dart `ProfilePicture._change`'s
/// `showPopover(at: Alignment.center, dim: true)`).
pub(crate) fn picker_layer(s: &State, t: &tok::Theme, dark: bool, _win_w: f32, _win_h: f32) -> Option<El> {
    if !s.picker_open {
        return None;
    }
    Some(
        el().key("picture-picker-layer")
            .scrim_fade()
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .child(
                el().key("picture-picker-scrim")
                    .absolute(0.0, 0.0)
                    .w_full()
                    .h_full()
                    .fill(rune::Color::BLACK.alpha(0.26))
                    .cursor(Cursor::Default)
                    .on_press(|s: &mut State| s.close_picture_picker()),
            )
            .child(
                row().w_full().h_full().justify_center().items_center().padding(16.0)
                    .child(edit::crop_picker_card(s, t, dark)),
            ),
    )
}

/// The first-join name prompt (Dart `NameCard`, profile_card.dart:
/// 98-223): the tinted own-card frame with the picture (pickable), the
/// name field (prefilled with the suggested name), the colour swatches
/// and picker, the explainer, Cancel/OK. Esc or a click outside drops
/// the waiting join.
pub(crate) fn name_card(s: &State, _t: &tok::Theme, _dark: bool) -> El {
    // The first-join name card uses the dark glass frame, so always
    // render its contents with the dark palette (white text).
    let dark_theme = crate::view::theme(true);
    let t = &dark_theme;
    let dark = true;
    let prim = primary(dark);
    let color = color_from_wire(&s.hello_color()).unwrap_or(prim);
    let typed = s.name_prompt_text.text.trim().to_owned();
    let avatar_name = if typed.is_empty() { "?" } else { typed.as_str() };
    let spec = AvatarSpec {
        name: avatar_name,
        color,
        image: s.own_avatar(),
        presence: Presence::In,
        gone: false,
        error: false,
        host: false,
        relaying: false,
        loading: false,
    };
    let picture = edit::profile_picture(s, t, dark, &spec, false, PICTURE_SIZE);
    let name_focused = s.name_prompt_text.focused;
    let name_input = text_input(&s.name_prompt_text, TextStyle::new(16.0, 700.0).lh(19.2))
        .key("name-card-name")
        .label("Your name".to_owned())
        .placeholder("Your name".to_owned(), t.text_secondary)
        .placeholder_font(TextStyle::new(16.0, 700.0).lh(19.2))
        .color(t.text)
        .h(24.0)
        .px(0.0)
        .py(0.0)
        .fill(Color::TRANSPARENT)
        .single_line()
        .max_len(32)
        .on_edit(|s: &mut State| &mut s.name_prompt_text)
        .on_submit(|s: &mut State, _tx| s.name_prompt_ok())
        .on_key_preview(|s: &mut State, key_ev: &rune::KeyEvent, _tx: &mut Tx| {
            if matches!(key_ev.key, rune::Key::Escape) {
                s.name_prompt_cancel();
                true
            } else {
                false
            }
        });
    let name_field = col().w_full().gap(0.0)
        .child(name_input)
        .child(if name_focused {
            el().w_full().h(1.5).fill(prim)
        } else {
            el().w_full().h(1.0).fill(t.text_secondary.alpha(0.5))
        });
    let header = col().w_full().px(14.0).pt(14.0).pb(12.0).gap(12.0)
        .child(
            row().w_full().gap(14.0).items_center()
                .child(picture)
                .child(
                    col().grow(1.0).min_w(0.0).gap(4.0)
                        .child(
                            text("Wait, what do we call you?".to_owned())
                                .key("name-card-title")
                                .font(TextStyle::new(14.0, 500.0))
                                .color(t.text),
                        )
                        .child(name_field),
                ),
        )
        .child(edit::profile_colors(s, t, dark, "name-card"));
    let ok = !typed.is_empty();
    let body = col().w_full()
        .child(header)
        .child(
            el().px(14.0).pt(2.0).child(
                text("Others see your name, picture and colour. You can change them later from your avatar."
                    .to_owned())
                    .w_full()
                    .wrap()
                    .font(TextStyle::new(12.0, 400.0))
                    .color(t.text_secondary),
            ),
        )
        .child(
            row().w_full().justify_end().items_center().gap(8.0).px(14.0).pt(12.0).pb(12.0)
                .child(
                    el().key("name-card-cancel")
                        .role("button")
                        .label("Cancel".to_owned())
                        .focusable(true)
                        .px(12.0)
                        .py(8.0)
                        .radius(8.0)
                        .cursor(Cursor::Pointer)
                        .hover(ix::HOVER)
                        .pressable()
                        .on_press(|s: &mut State| s.name_prompt_cancel())
                        .child(text("Cancel".to_owned()).font(TextStyle::new(14.0, 500.0)).color(prim)),
                )
                .child(
                    el().key("name-card-ok")
                        .role("button")
                        .label("OK".to_owned())
                        .focusable(ok)
                        .px(16.0)
                        .py(8.0)
                        .radius(8.0)
                        .fill(if ok { prim } else { t.control_track })
                        .cursor(if ok { Cursor::Pointer } else { Cursor::Default })
                        .hover(if ok { ix::HOVER } else { Color::TRANSPARENT })
                        .press(if ok { ix::PRESS } else { Color::TRANSPARENT })
                        .press_motion(ix::press_down(), ix::press_up())
                        .on_press(|s: &mut State| s.name_prompt_ok())
                        .child(
                            text("OK".to_owned())
                                .font(TextStyle::new(14.0, 500.0))
                                .color(if ok { Color::WHITE } else { t.text_secondary }),
                        ),
                ),
        );
    card_frame("name-card", color, true, body)
        .role("dialog")
        .modal(true, |s: &mut State| s.name_prompt_cancel())
        .on_key_preview(|s: &mut State, key_ev: &rune::KeyEvent, _tx: &mut Tx| {
            if matches!(key_ev.key, rune::Key::Escape) {
                s.name_prompt_cancel();
                true
            } else {
                false
            }
        })
        .pop_in()
}

/// Attach `PersonHover`'s enter/leave events to a person element
/// (strip avatars, members card rows): resting shows the hover card by
/// the element's own key as anchor.
pub(crate) fn with_person_hover(
    el: El,
    id: &str,
    name: &str,
    color: Option<String>,
    anchor: &str,
    everyone: bool,
) -> El {
    let id_enter = id.to_owned();
    let name_enter = name.to_owned();
    let anchor_enter = anchor.to_owned();
    let id_leave = id.to_owned();
    el.on_hover_change(move |s: &mut State, inside, tx| {
        let now = tx.clock();
        if inside {
            s.hover_person_enter(
                &id_enter,
                &name_enter,
                color.clone(),
                &anchor_enter,
                everyone,
                now,
                tx,
            );
        } else {
            s.hover_person_leave(&id_leave, now, tx);
        }
    })
}

