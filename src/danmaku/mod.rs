//! Full-player rendering for notices already admitted by the notification policy.
mod lanes;
mod view;
pub(crate) use view::{controls, view};
mod style;
use crate::{
    state::{
        PlayerMode, SettingsSection, ShellTab, State,
        notify::{Notice, NoticeCategory, NoticeEvent},
    },
    view::{
        chat::readable_on_min,
        party::{member_color, name_color},
    },
};
use lanes::{DanmakuLanes, estimate_text_width};
use rune::{Color, Tx};
use starsync_core::settings_schema::NotifyStyle;
pub(crate) use style::{DanmakuStyle, DanmakuStyleLimits};

pub(crate) const PREVIEW_HEIGHT: f32 = 190.0;
const PREVIEW_WIDTH_FALLBACK: f32 = 640.0;
const PREVIEW_PLAY_FOR: f64 = 16.0;
const PREVIEW_STEP: f64 = 1.1;
const PREVIEW_FADE_FOR: f64 = 0.2;

const SAMPLE_NAMES: [&str; 6] = ["Alice", "Bob", "Chiyo", "小雪", "Kenji", "Mara"];
const SAMPLE_CHAT: [&str; 20] = [
    "lol",
    "www",
    "草",
    "8888888",
    "NICE",
    "it's so over",
    "she's back!!",
    "wait, who is that?",
    "op skip pls 🙏",
    "the animation in this scene is insane",
    "I can't believe they actually adapted this arc, the manga panel looked exactly like this, chills honestly",
    "brb getting snacks, don't wait for me (actually do wait)",
    "前方高能预警！！！",
    "このシーン最高すぎる",
    "神回確定",
    "画质好清晰啊",
    "🔥🔥🔥",
    "😭😭 my heart",
    "🎉 finally",
    "Himmel would have done the same 🥲",
];

impl DanmakuStyle {
    pub fn read(raw: &str) -> Self {
        serde_json::from_str(raw)
            .ok()
            .as_ref()
            .map(Self::from_json)
            .unwrap_or_default()
    }
}

#[derive(Clone)]
struct Line {
    prefix: String,
    body: String,
    tint: Color,
    avatar: Option<String>,
    own: bool,
    starting: bool,
}

impl Line {
    fn width(&self, font: f32, style: &DanmakuStyle) -> f32 {
        let mut width = estimate_text_width(&self.prefix, font) + estimate_text_width(&self.body, font);
        if style.avatars && !self.prefix.is_empty() {
            width += font * 1.45;
        }
        if self.own && style.highlight_own {
            width += font * 0.8;
        }
        width
    }
}

#[derive(Default)]
struct Preview {
    mounted: bool,
    playing: bool,
    seq: usize,
    rng: u64,
    lanes: DanmakuLanes<Line>,
    rest_deadline: f64,
    next_send: f64,
    fade_until: f64,
    clock: f32,
    last_now: f64,
    size: (f32, f32),
    last_style: String,
    style: DanmakuStyle,
    band_thumb_bottom: bool,
}

impl Preview {
    fn update_style(&mut self, raw: &str) {
        if self.last_style != raw {
            self.last_style = raw.to_owned();
            self.style = DanmakuStyle::read(raw);
        }
    }

    // Input may change settings before the poll that starts a new preview.
    fn style_for(&self, raw: &str) -> DanmakuStyle {
        if self.last_style == raw { self.style.clone() } else { DanmakuStyle::read(raw) }
    }

    fn busy(&self) -> bool {
        self.lanes.waiting() > 0 || !self.lanes.flights.is_empty()
    }
}

#[derive(Default)]
pub(crate) struct Overlay {
    demo: bool,
    lanes: DanmakuLanes<Line>,
    style: DanmakuStyle,
    raw: String,
    size: (f32, f32),
    preview: Preview,
}

impl Overlay {
    fn busy(&self) -> bool {
        self.lanes.waiting() > 0 || !self.lanes.flights.is_empty()
    }
}

fn plain(text: &str) -> String {
    text.chars()
        .take(512)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

impl State {
    fn own_not_watching(&self) -> bool {
        self.sync
            .as_ref()
            .is_some_and(|side| side.coord.own_presence().is_out())
    }

    fn flies(&self) -> bool {
        (self.danmaku.demo || self.settings.notify_style == NotifyStyle::Danmaku)
            && self.player_mode() == PlayerMode::Full
            && !self.own_not_watching()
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
        let (toast_prefix, prefix) = if name.is_empty() {
            (String::new(), String::new())
        } else if n.chat {
            (format!("{name}: "), format!("{name}  "))
        } else {
            (format!("{name} "), format!("{name} "))
        };
        let body = if name.is_empty() {
            format!("▶  {body}")
        } else {
            body.strip_prefix(&toast_prefix).unwrap_or(body).to_owned()
        };
        let tint = readable_on_min(
            member
                .as_ref()
                .map(member_color)
                .unwrap_or_else(|| name_color(name)),
            Color::BLACK,
            3.0,
        );
        let avatar = member.and_then(|m| m.avatar_hash);
        self.danmaku.lanes.add(
            Line {
                prefix: plain(&prefix),
                body: plain(&body),
                tint,
                avatar,
                own: n.own,
                starting: name.is_empty(),
            },
            now as f32,
        );
        true
    }

    fn poll_danmaku_overlay(&mut self, now: f64) -> (bool, bool) {
        if !self.danmaku.busy() {
            return (false, false);
        }
        if !self.flies() {
            self.danmaku.lanes = DanmakuLanes::default();
            self.danmaku.raw.clear();
            self.danmaku.style = DanmakuStyle::default();
            return (true, false);
        }
        let video_size = self.video_size;
        let raw = &self.settings.danmaku_style;
        let o = &mut self.danmaku;
        if &o.raw != raw || o.size != video_size {
            o.lanes.flights.clear();
            o.size = video_size;
            if &o.raw != raw {
                o.raw.clone_from(raw);
                o.style = DanmakuStyle::read(raw);
            }
        }
        let Overlay { lanes, style, size, .. } = o;
        if size.0 > 0.0 && size.1 > 0.0 {
            let font = style.font_size_for(size.1);
            let lanes_count = style.lanes_for(size.1);
            let cap = style.max_on_screen.max(1) as usize;
            lanes.tick(
                now as f32,
                size.0,
                lanes_count,
                cap,
                style.cross_secs as f32,
                |l| l.width(font, style),
            );
        }
        (true, lanes.waiting() > 0 || !lanes.flights.is_empty())
    }

    fn preview_visible(&self) -> bool {
        self.tab == ShellTab::Settings
            && self.settings_section == SettingsSection::Notifications
            && self.player_mode() != PlayerMode::Full
            && self.settings_fold_open("notifications-more")
    }

    fn preview_rand(&mut self, bound: usize) -> usize {
        let p = &mut self.danmaku.preview;
        p.rng = p
            .rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((p.rng >> 33) as usize) % bound.max(1)
    }

    fn preview_self(&self) -> (String, Color) {
        let name = self.profile_name();
        let name = if name.is_empty() { "?".to_owned() } else { name };
        let color = crate::view::party::color_from_wire(&self.hello_color())
            .unwrap_or_else(|| name_color(&name));
        (plain(&name), color)
    }

    fn send_preview(&mut self, now: f64) {
        let i = self.danmaku.preview.seq;
        self.danmaku.preview.seq += 1;
        let line = if i % 7 == 3 {
            let (name, color) = self.preview_self();
            Line {
                prefix: format!("{name}  "),
                body: "this is my line".to_owned(),
                tint: readable_on_min(color, Color::BLACK, 3.0),
                avatar: None,
                own: true,
                starting: false,
            }
        } else {
            let name = SAMPLE_NAMES[self.preview_rand(SAMPLE_NAMES.len())];
            let tint = readable_on_min(name_color(name), Color::BLACK, 3.0);
            if i % 9 == 5 {
                Line {
                    prefix: format!("{name} "),
                    body: "joined".to_owned(),
                    tint,
                    avatar: None,
                    own: false,
                    starting: false,
                }
            } else {
                let pool: Vec<&'static str> = SAMPLE_CHAT
                    .iter()
                    .copied()
                    .filter(|s| s.encode_utf16().count() < 48)
                    .collect();
                let body = pool[self.preview_rand(pool.len())];
                Line {
                    prefix: format!("{name}  "),
                    body: body.to_owned(),
                    tint,
                    avatar: None,
                    own: false,
                    starting: false,
                }
            }
        };
        self.danmaku.preview.lanes.add(line, now as f32);
    }

    fn start_preview_play(&mut self, now: f64) {
        self.danmaku.preview.rest_deadline = now + PREVIEW_PLAY_FOR;
        if self.danmaku.preview.playing {
            return;
        }
        self.danmaku.preview.playing = true;
        self.danmaku.preview.fade_until = now + PREVIEW_FADE_FOR;
        self.danmaku.preview.next_send = now + PREVIEW_STEP;
        self.send_preview(now);
    }

    pub(crate) fn set_danmaku_look(&mut self, style: DanmakuStyle, now: f64) {
        self.settings.set_danmaku_style(style);
        if self.danmaku.preview.mounted {
            self.danmaku.preview.update_style(&self.settings.danmaku_style);
            self.start_preview_play(now);
        }
    }

    pub(crate) fn play_danmaku_preview(&mut self, tx: &mut Tx) {
        let now = tx.clock();
        self.start_preview_play(now);
        tx.animated();
        tx.wake_after(std::time::Duration::from_millis(16));
    }

    fn poll_danmaku_preview(&mut self, now: f64) -> (bool, bool) {
        let visible = self.preview_visible();
        if self.danmaku.preview.mounted != visible {
            self.danmaku.preview = Preview::default();
            self.danmaku.preview.mounted = visible;
            if visible {
                self.danmaku.preview.update_style(&self.settings.danmaku_style);
                self.danmaku.preview.rng = 0x9E37_79B9_7F4A_7C15;
                self.danmaku.preview.last_now = now;
                self.start_preview_play(now);
            }
            return (true, visible);
        }
        if !visible {
            return (false, false);
        }
        let mut changed = false;
        if self.danmaku.preview.last_style != self.settings.danmaku_style {
            self.danmaku.preview.update_style(&self.settings.danmaku_style);
            self.start_preview_play(now);
            changed = true;
        }
        let dt = (now - self.danmaku.preview.last_now).max(0.0) as f32;
        self.danmaku.preview.last_now = now;
        if self.danmaku.preview.playing {
            self.danmaku.preview.clock += dt;
            if now >= self.danmaku.preview.rest_deadline {
                self.danmaku.preview.playing = false;
                self.danmaku.preview.fade_until = now + PREVIEW_FADE_FOR;
                changed = true;
            } else if now >= self.danmaku.preview.next_send {
                self.send_preview(now);
                self.danmaku.preview.next_send = now + PREVIEW_STEP;
                changed = true;
            }
        }
        let style = &self.danmaku.preview.style;
        let size = self.danmaku.preview.size;
        let (w, h) = if size.0 > 0.0 && size.1 > 0.0 {
            size
        } else {
            (PREVIEW_WIDTH_FALLBACK, PREVIEW_HEIGHT)
        };
        if self.danmaku.preview.busy() {
            let font = style.font_size_for(h);
            let lanes_count = style.lanes_for(h);
            let cap = style.max_on_screen.max(1) as usize;
            self.danmaku.preview.lanes.tick(
                now as f32,
                w,
                lanes_count,
                cap,
                style.cross_secs as f32,
                |l| l.width(font, style),
            );
            changed = true;
        }
        let animating = self.danmaku.preview.playing
            || self.danmaku.preview.busy()
            || now < self.danmaku.preview.fade_until;
        (changed || animating, animating)
    }

    pub(crate) fn poll_danmaku(&mut self, now: f64, tx: &mut Tx) -> bool {
        let (overlay_changed, overlay_busy) = self.poll_danmaku_overlay(now);
        let (preview_changed, preview_busy) = self.poll_danmaku_preview(now);
        if overlay_busy || preview_busy {
            tx.wake_after(std::time::Duration::from_millis(16));
            tx.animated();
        }
        overlay_changed || preview_changed
    }

    #[cfg(test)]
    pub(crate) fn danmaku_preview_probe(&self) -> (bool, bool, usize, usize) {
        let p = &self.danmaku.preview;
        (p.mounted, p.playing, p.seq, p.lanes.flights.len())
    }

    #[cfg(test)]
    pub(crate) fn danmaku_preview_force_rest(&mut self) {
        self.danmaku.preview.playing = false;
        self.danmaku.preview.fade_until = 0.0;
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
                starting: false,
                tint: readable_on_min(name_color(name), Color::BLACK, 3.0),
                avatar: None,
            },
            0.,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview_state() -> State {
        let mut s = State::default();
        s.tab = ShellTab::Settings;
        s.settings_section = SettingsSection::Notifications;
        s.settings_open_folds.push("notifications-more");
        s
    }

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
        let numeric = DanmakuStyle::read(r#"{"maxOnScreen":5.7,"weight":644.6}"#);
        assert_eq!(numeric.max_on_screen, 6, "a numeric float rounds like Dart num");
        assert_eq!(numeric.weight, 600, "rounded to the hundreds after clamping");
    }

    #[test]
    fn style_metrics_match_flutter() {
        let s = DanmakuStyle::default();
        assert!((s.font_size_for(720.0) - 30.24).abs() < 1e-3);
        assert_eq!(s.font_size_for(100.0), 13.0);
        assert_eq!(s.font_size_for(4000.0), 44.0);
        assert_eq!(s.lanes_for(720.0), 5);
        assert_eq!(s.name_weight(), 700.0);
        let w900 = DanmakuStyle {
            weight: 900,
            ..DanmakuStyle::default()
        };
        assert_eq!(w900.name_weight(), 900.0);
    }

    #[test]
    fn preview_samples_follow_the_flutter_pattern() {
        let mut s = preview_state();
        s.settings.name = "Bob".to_owned();
        let (changed, busy) = s.poll_danmaku_preview(0.0);
        assert!(changed && busy);
        assert!(s.danmaku.preview.mounted && s.danmaku.preview.playing);
        assert_eq!(s.danmaku.preview.seq, 1);
        assert_eq!(s.danmaku.preview.lanes.waiting(), 1);
        s.poll_danmaku_preview(0.0);
        assert_eq!(s.danmaku.preview.lanes.waiting(), 0);
        assert_eq!(s.danmaku.preview.lanes.flights.len(), 1);
        for step in 1..=160 {
            s.poll_danmaku_preview(step as f64 * 0.1);
        }
        assert_eq!(s.danmaku.preview.seq, 15, "one sample a second-ish for 16 s");
        assert!(!s.danmaku.preview.playing, "rests after 16 s");
        assert!(s.danmaku.preview.lanes.waiting() <= 60);
    }

    #[test]
    fn preview_style_follows_raw_settings_before_and_after_poll() {
        let mut p = Preview::default();
        let raw = r#"{"weight":900}"#;
        assert_eq!(p.style_for(raw).weight, 900);
        p.update_style(raw);
        assert_eq!(p.style_for(raw), p.style);
        p.update_style("broken");
        assert_eq!(p.style, DanmakuStyle::default());
    }

    #[test]
    fn preview_replays_on_a_knob_move_and_after_rest() {
        let mut s = preview_state();
        s.poll_danmaku_preview(0.0);
        let mut style = DanmakuStyle::read(&s.settings.danmaku_style);
        style.size = 1.4;
        s.set_danmaku_look(style, 2.0);
        for i in 0..141 {
            s.poll_danmaku_preview(2.0 + i as f64 * 0.1);
        }
        assert!(s.danmaku.preview.playing, "knob move extends the 16 s run");
        for i in 0..30 {
            s.poll_danmaku_preview(16.2 + i as f64 * 0.1);
        }
        assert!(!s.danmaku.preview.playing);
        let seq = s.danmaku.preview.seq;
        let mut reset = DanmakuStyle::read(&s.settings.danmaku_style);
        reset.size = 1.0;
        s.set_danmaku_look(reset, 20.0);
        assert!(s.danmaku.preview.playing);
        assert_eq!(s.danmaku.preview.seq, seq + 1, "resting preview resumes at once");
    }

    #[test]
    fn preview_stops_when_its_page_unmounts() {
        let mut s = preview_state();
        s.poll_danmaku_preview(0.0);
        assert!(s.danmaku_preview_probe().0);
        s.tab = ShellTab::Library;
        let (changed, busy) = s.poll_danmaku_preview(0.0);
        assert!(changed && !busy);
        assert_eq!(s.danmaku_preview_probe(), (false, false, 0, 0));
    }

}
