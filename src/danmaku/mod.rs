//! Full-player rendering for notices already admitted by the notification policy.
mod lanes;
mod view;
pub(crate) use view::{controls, view};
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
use rune::{Color, Tx};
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
