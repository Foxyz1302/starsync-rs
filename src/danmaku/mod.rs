//! Full-player rendering for notices already admitted by the notification policy.
mod lanes;
mod style;
use crate::{
    state::{
        PlayerMode, State,
        notify::{Notice, NoticeCategory, NoticeEvent},
    },
    view::{
        chat::readable_on,
        party::{member_color, name_color},
    },
};
use lanes::{DanmakuLanes, estimate_text_width};
use rune::{Color, El, TextStyle, Tx, col, el, row, text, tok};
use starsync_core::settings_schema::NotifyStyle;
pub(crate) use style::DanmakuStyle;

impl DanmakuStyle {
    pub fn read(raw: &str) -> Self {
        serde_json::from_str(raw)
            .ok()
            .as_ref()
            .map(Self::from_json)
            .unwrap_or_default()
    }
}
struct Line {
    prefix: String,
    body: String,
    tint: Color,
    avatar: Option<String>,
    own: bool,
}
impl Line {
    fn width(&self, font: f32, style: &DanmakuStyle) -> f32 {
        estimate_text_width(&self.prefix, font)
            + estimate_text_width(&self.body, font)
            + font
                * if style.avatars && !self.prefix.is_empty() {
                    2.5
                } else {
                    1.0
                }
    }
}
#[derive(Default)]
pub(crate) struct Overlay {
    demo: bool,
    lanes: DanmakuLanes<Line>,
    style: DanmakuStyle,
    raw: String,
    size: (f32, f32),
}
impl Overlay {
    fn font(&self) -> f32 {
        (self.size.1 * 0.042).clamp(13., 44.) * self.style.size as f32
    }
    fn height(&self) -> f32 {
        self.font() * 1.5
    }
    fn busy(&self) -> bool {
        self.lanes.waiting() > 0 || !self.lanes.flights.is_empty()
    }
}
impl State {
    fn flies(&self) -> bool {
        (self.danmaku.demo || self.settings.notify_style == NotifyStyle::Danmaku)
            && self.player_mode() == PlayerMode::Full
    }
    pub(crate) fn fly_notice(
        &mut self,
        n: &Notice,
        event: &NoticeEvent,
        body: &str,
        now: f64,
    ) -> bool {
        use NoticeCategory::*;
        let name = n.actor.as_deref().unwrap_or("");
        if !self.flies()
            || !match n.category {
                Chat | People | Start => true,
                UpNext => !name.is_empty(),
                _ => false,
            }
        {
            return false;
        }
        let id = match event {
            NoticeEvent::Chat(c) => Some(c.from_id.as_str()),
            NoticeEvent::Feed { feed, .. } => feed.actor_id.as_deref(),
            _ => None,
        };
        let member = id.and_then(|id| {
            self.sync
                .as_ref()?
                .coord
                .members()
                .into_iter()
                .find(|m| m.id == id)
        });
        let prefix = if name.is_empty() {
            String::new()
        } else if n.chat {
            format!("{name}: ")
        } else {
            format!("{name} ")
        };
        let body = if name.is_empty() {
            format!("▶  {body}")
        } else {
            body.strip_prefix(&prefix).unwrap_or(body).to_string()
        };
        let single = |s: &str| {
            s.chars()
                .take(512)
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect::<String>()
        };
        self.danmaku.lanes.add(
            Line {
                prefix: single(&prefix),
                body: single(&body),
                own: n.own,
                tint: readable_on(
                    member
                        .as_ref()
                        .map(member_color)
                        .unwrap_or_else(|| name_color(name)),
                    Color::BLACK,
                ),
                avatar: member.and_then(|m| m.avatar_hash),
            },
            now as f32,
        );
        true
    }
    pub(crate) fn poll_danmaku(&mut self, now: f64, tx: &mut Tx) -> bool {
        if !self.danmaku.busy() {
            return false;
        }
        if !self.flies() {
            self.danmaku = Overlay::default();
            return true;
        }
        let o = &mut self.danmaku;
        if o.raw != self.settings.danmaku_style || o.size != self.video_size {
            // Reusing old lane positions after a resize can put two lines on top of one another.
            o.lanes.flights.clear();
            o.size = self.video_size;
            o.raw.clone_from(&self.settings.danmaku_style);
            o.style = DanmakuStyle::read(&o.raw);
        }
        let style = &o.style;
        let font = o.font();
        let band = (style.band_bottom - style.band_top) as f32 * o.size.1;
        if o.size.0 > 0. && o.size.1 > 0. {
            o.lanes.tick(
                now as f32,
                o.size.0,
                ((band / o.height()) as usize).max(1),
                style.max_on_screen as usize,
                style.cross_secs as f32,
                |l| l.width(font, style),
            );
        }
        if o.busy() {
            tx.wake_after(std::time::Duration::from_millis(16));
            tx.animated();
        }
        true
    }
}

pub(crate) fn view(s: &State) -> Option<El> {
    let o = &s.danmaku;
    if !s.flies() || o.lanes.flights.is_empty() {
        return None;
    }
    let mut layer = el()
        .key("danmaku")
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .clip_rounded(0.)
        .a11y_hidden();
    let style = &o.style;
    let font = o.font();
    let alpha = style.opacity as f32;
    let edge = style.outline as f32;
    let label = |body: &str, color: Color| {
        let mut label = text(body.to_owned())
            .font(TextStyle::new(font, style.weight as f32))
            .color(color.alpha(alpha));
        if edge > 0. {
            for (x, y) in [(edge, 0.), (-edge, 0.), (0., edge), (0., -edge)] {
                label = label.text_shadow(x, y, 0., Color::BLACK.alpha(alpha));
            }
        }
        label
    };
    for f in &o.lanes.flights {
        let l = &f.item;
        let y = style.band_top as f32 * o.size.1 + f.lane as f32 * o.height();
        let mut line = row()
            .key(format!("danmaku-{}", f.key))
            .absolute(f.x(s.ui_clock as f32, o.size.0), y)
            .h(o.height())
            .items_center()
            .pl(font * 0.4)
            .pr(font * 0.4);
        if style.highlight_own && l.own {
            line = line
                .radius(font)
                .fill(l.tint.alpha(alpha * 0.14))
                .border(1.2, l.tint.alpha(alpha * 0.85));
        }
        if !l.prefix.is_empty() {
            if style.avatars {
                let mut av = el()
                    .size(font * 1.15, font * 1.15)
                    .radius(font)
                    .clip_rounded(font)
                    .fill(l.tint.alpha(alpha))
                    .center();
                if let Some(pic) = l.avatar.as_ref().and_then(|h| s.member_avatar(h)) {
                    av = av.child(
                        el().w_full()
                            .h_full()
                            .pixels_fit(pic.pixels(), rune::SurfaceFit::Fill),
                    );
                } else {
                    av = av.child(
                        text(l.prefix.chars().next().unwrap_or('?').to_string())
                            .font(TextStyle::new(font * 0.7, 600.))
                            .color(Color::BLACK.alpha(alpha)),
                    );
                }
                line = line.child(av).child(el().w(font * 0.3));
            }
            line = line.child(label(&l.prefix, l.tint));
        }
        layer = layer.child(line.child(label(&l.body, Color::WHITE)));
    }
    Some(layer)
}

pub fn demo(s: &mut State) {
    crate::scene_minimal_demo(s);
    s.danmaku.demo = true;
    for (name, body, own) in [
        ("Mara", "I love this opening!", false),
        ("Kenji", "Here we go", true),
        ("Alice", "joined", false),
    ] {
        s.danmaku.lanes.add(
            Line {
                prefix: format!("{name} "),
                body: body.into(),
                own,
                tint: name_color(name),
                avatar: None,
            },
            0.,
        );
    }
}

pub fn controls(s: &State, t: &tok::Theme, dark: bool) -> El {
    use crate::view::settings::{action_button, slider_row, switch_row};
    let d = DanmakuStyle::read(&s.settings.danmaku_style);
    let mut out = col().w_full();
    macro_rules! slider {
        ($key:literal,$label:literal,$field:ident,$min:expr,$max:expr,$step:expr) => {
            out = out.child(slider_row(
                concat!("danmaku-", $key),
                $label,
                "",
                format!("{}", d.$field),
                None,
                d.$field as f64,
                $min,
                $max,
                $step,
                t,
                dark,
                |s, v, _| {
                    let mut style = DanmakuStyle::read(&s.settings.danmaku_style);
                    style.$field = ((v * 100.).round() / 100.) as _;
                    // Moving either edge can push the other to maintain the minimum band.
                    if style.band_bottom - style.band_top + f64::EPSILON < 0.05 {
                        if $key == "top" {
                            style.band_bottom = (style.band_top * 100. + 5.).round() / 100.;
                        } else {
                            style.band_top = (style.band_bottom * 100. - 5.).round() / 100.;
                        }
                    }
                    s.settings.set_danmaku_style(style);
                },
            ));
        };
    }
    slider!("time", "Crossing time (seconds)", cross_secs, 4., 16., 1.);
    slider!("cap", "Maximum lines", max_on_screen, 1., 40., 1.);
    slider!("top", "Top of band", band_top, 0., 0.85, 0.05);
    slider!("bottom", "Bottom of band", band_bottom, 0.05, 0.9, 0.05);
    slider!("opacity", "Opacity", opacity, 0.3, 1., 0.05);
    slider!("size", "Text scale", size, 0.6, 1.8, 0.1);
    slider!("weight", "Font weight", weight, 400., 900., 100.);
    slider!("outline", "Outline", outline, 0., 4., 0.2);
    out.child(switch_row(
        "danmaku-highlight",
        "Highlight my messages",
        "",
        d.highlight_own,
        t,
        dark,
        |s, _| {
            let mut style = DanmakuStyle::read(&s.settings.danmaku_style);
            style.highlight_own = !style.highlight_own;
            s.settings.set_danmaku_style(style);
        },
    ))
    .child(switch_row(
        "danmaku-avatars",
        "Show avatars",
        "",
        d.avatars,
        t,
        dark,
        |s, _| {
            let mut style = DanmakuStyle::read(&s.settings.danmaku_style);
            style.avatars = !style.avatars;
            s.settings.set_danmaku_style(style);
        },
    ))
    .child(action_button(
        "danmaku-reset",
        "Reset Danmaku",
        false,
        t,
        dark,
        |s, _| s.settings.set_danmaku_style(Default::default()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lanes_guard_entry_and_overtaking() {
        let mut lanes = DanmakuLanes::default();
        lanes.add(80., 0.);
        lanes.add(800., 0.);
        let tick = |lanes: &mut DanmakuLanes<f32>, t| lanes.tick(t, 400., 1, 2, 8., |w| *w);
        tick(&mut lanes, 0.);
        assert_eq!(lanes.waiting(), 1);
        tick(&mut lanes, 3.);
        assert!(lanes.flights[0].x(3., 400.) + 80. + 24. < 400.);
        assert_eq!(
            lanes.waiting(),
            1,
            "clear entrance, but line would overtake"
        );
        tick(&mut lanes, 6.);
        assert_eq!(lanes.flights.len(), 2);
        tick(&mut lanes, 14.);
        assert!(lanes.flights.is_empty());
    }
    #[test]
    fn bursts_keep_recent_messages_in_order_and_expire() {
        let mut lanes = DanmakuLanes::default();
        for i in 0..65 {
            lanes.add(i, 0.);
        }
        lanes.tick(0., 400., 3, 2, 8., |_| 50.);
        assert_eq!(lanes.dropped, 5);
        assert_eq!(lanes.flights[0].item, 5);
        assert_eq!(lanes.flights[1].item, 6);
        lanes.tick(16., 400., 3, 2, 8., |_| 50.);
        assert_eq!(lanes.dropped, 63);
        assert!(lanes.flights.is_empty());
        assert_eq!(lanes.waiting(), 0);
    }
    #[test]
    fn flutter_map_roundtrips_and_bounds_invalid_preferences() {
        let style = DanmakuStyle::read(
            r#"{"maxOnScreen":100,"size":0,"opacity":0.45,"bandTop":0.6,"bandBottom":0.2,"weight":644,"avatars":false}"#,
        );
        assert_eq!(style.max_on_screen, 40);
        assert_eq!(style.band_top, 0.1);
        assert_eq!(style.size, 0.6);
        assert_eq!(style.weight, 600);
        assert!(!style.avatars);
        assert_eq!(DanmakuStyle::read(&style.to_json().to_string()), style);
        assert_eq!(DanmakuStyle::read("broken"), DanmakuStyle::default());
    }
}
