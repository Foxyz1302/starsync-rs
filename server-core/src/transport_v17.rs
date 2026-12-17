// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/transport_v17.rs
//! Protocol 17 group transport for seekable, finite media.
//! The caller owns clock anchoring and filters reports by media/event id.
use crate::constants::{DRIFT_SEEK_THRESHOLD_SECS, END_SLACK_SECS, MIN_BUFFER_SECS};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Standing {
    #[default]
    #[serde(rename = "in")]
    Watching,
    Brb,
    Afk,
    Out,
}

impl Standing {
    pub fn is_out(self) -> bool {
        matches!(self, Self::Out | Self::Afk)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Intent {
    Play,
    Pause,
    Presence {
        state: Standing,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        target: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resume: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Continue {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        target: String,
    },
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hold {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub brb: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub video: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub source: bool,
}

#[derive(Default, Debug)]
pub struct Viewer {
    pub color: Option<String>,
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    pub spot: Option<f64>,
    pub dropped: Option<f64>,
    pub edge: f64,
    pub from: f64,
    pub ended: Option<f64>,
    pub standing: Standing,
    pub gone: bool,
    pub loading: bool,
    pub skipped: bool,
    pub error: bool,
    pub buffered: f64,
}
impl Viewer {
    pub fn counts_for_preload(&self) -> bool {
        !self.gone && !self.standing.is_out()
    }
    pub fn counts_for_tracking(&self) -> bool {
        self.counts_for_preload() && !self.loading
    }
    pub(crate) fn counts(&self, playing: bool) -> bool {
        self.standing == Standing::Watching
            && !self.gone
            && !self.error
            && !self.skipped
            && !(playing && self.loading)
    }
}

#[derive(Debug, Default)]
pub struct Gate {
    pub pass: Vec<String>,
    pub pass_for: Option<String>,
    pub reasked: bool,
    pub live_anchor: Option<(chrono::DateTime<chrono::Utc>, f64)>,
    pub live_seek: Option<chrono::DateTime<chrono::Utc>>,
    pub viewers: IndexMap<String, Viewer>,
    pub wants_play: bool,
    pub playing: bool,
    pub has_media: bool,
    /// Seconds still to play. None means an unknown duration.
    pub remaining: Option<f64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Forbidden;

impl Gate {
    fn need(&self) -> f64 {
        self.remaining.map_or(MIN_BUFFER_SECS, |left| {
            (left - END_SLACK_SECS).clamp(0., MIN_BUFFER_SECS)
        })
    }
    fn has_brb(&self) -> bool {
        self.viewers.values().any(|m| m.standing == Standing::Brb)
    }

    pub fn swap(&mut self, duration: Option<f64>) {
        self.live_anchor = None;
        self.live_seek = None;
        self.has_media = true;
        self.remaining = duration.filter(|d| d.is_finite() && *d > 0.);
        self.playing = false;
        for m in self.viewers.values_mut() {
            m.edge = 0.;
            m.from = 0.;
            m.ended = None;
            m.spot = None;
            m.dropped = None;
            m.skipped = false;
            m.buffered = 0.;
            m.error = false;
        }
    }

    pub fn leave(&mut self, id: &str) {
        if self
            .viewers
            .shift_remove(id)
            .is_some_and(|m| m.standing == Standing::Brb)
            && !self.has_brb()
        {
            self.wants_play = false;
        }
        self.evaluate();
    }

    pub fn apply(&mut self, actor: &str, intent: Intent) -> Result<(), Forbidden> {
        if !self.viewers.contains_key(actor) {
            return Ok(());
        }
        match intent {
            Intent::Play => self.wants_play = true,
            Intent::Pause => self.wants_play = false,
            Intent::Presence {
                state,
                target,
                resume,
                ..
            } => {
                let id = if target.is_empty() { actor } else { &target };
                let first = !self.has_brb();
                let Some(m) = self.viewers.get_mut(id) else {
                    return Ok(());
                };
                if actor != id && matches!(state, Standing::Watching | Standing::Afk) {
                    return Err(Forbidden);
                }
                if state == m.standing
                    || (state == Standing::Afk
                        && (self.playing || m.standing != Standing::Watching))
                {
                    return Ok(());
                }
                if state == Standing::Brb && actor == id && first && resume {
                    self.wants_play = true;
                }
                if m.standing.is_out() && !state.is_out() {
                    m.loading = self.has_media;
                }
                m.standing = state;
            }
            Intent::Continue { target } => {
                let all = target.is_empty();
                if !all && !self.viewers.contains_key(&target) {
                    return Ok(());
                }
                let need = self.need();
                for (id, m) in &mut self.viewers {
                    if !all && id != &target {
                        continue;
                    }
                    if m.standing == Standing::Brb {
                        m.standing = if all && id == actor {
                            Standing::Watching
                        } else {
                            Standing::Out
                        };
                    } else if m.counts(self.playing) && (m.loading || m.buffered < need) {
                        m.skipped = true;
                        m.loading = true;
                    }
                }
                if all {
                    self.wants_play = true;
                }
            }
        }
        self.evaluate();
        Ok(())
    }

    /// A report for the current clock event, with drift in seconds.
    pub fn report(&mut self, id: &str, buffered: f64, drift: f64, error: bool) {
        let need = self.need();
        let Some(m) = self.viewers.get_mut(id) else {
            return;
        };
        m.buffered = if buffered.is_finite() {
            buffered.max(0.)
        } else {
            0.
        };
        m.error = error;
        if m.loading
            && !m.standing.is_out()
            && (error || (drift.abs() <= DRIFT_SEEK_THRESHOLD_SECS && m.buffered >= need))
        {
            m.loading = false;
            m.skipped = false;
        }
        self.evaluate();
    }

    pub fn evaluate(&mut self) {
        if !self.has_media
            || !self.wants_play
            || self.has_brb()
            || self.remaining.is_some_and(|left| left <= 0.)
        {
            self.playing = false;
            return;
        }
        let need = self.need();
        let mut watched = self
            .viewers
            .values()
            .filter(|m| m.counts(self.playing))
            .peekable();
        self.playing =
            (self.playing || watched.peek().is_some()) && watched.all(|m| m.buffered >= need);
    }

    pub fn hold(&self, source_gone: bool) -> Option<Hold> {
        if self.playing || !self.has_media {
            return None;
        }
        let mut hold = Hold::default();
        for (id, m) in &self.viewers {
            if m.standing == Standing::Brb {
                hold.brb.push(id.clone());
            } else if self.wants_play && m.counts(false) && (m.loading || m.buffered < self.need())
            {
                hold.video.push(id.clone());
            }
        }
        hold.source = source_gone && !hold.video.is_empty();
        (!hold.brb.is_empty() || !hold.video.is_empty()).then_some(hold)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn group() -> Gate {
        let mut g = Gate::default();
        g.swap(Some(300.));
        for id in ["a", "b"] {
            g.viewers.insert(id.into(), Viewer::default());
            g.report(id, 10., 0., false);
        }
        g
    }
    fn cmd(g: &mut Gate, actor: &str, frame: serde_json::Value) -> Result<(), Forbidden> {
        let intent: Intent = serde_json::from_value(frame.clone()).unwrap();
        assert_eq!(serde_json::to_value(&intent).unwrap(), frame);
        g.apply(actor, intent)
    }
    #[test]
    fn explicit_play_and_resume_only_after_last_brb() {
        let mut g = group();
        assert!(!g.playing);
        cmd(&mut g, "a", json!({"t":"play"})).unwrap();
        assert!(g.playing);
        cmd(&mut g, "b", json!({"t":"pause"})).unwrap();
        cmd(
            &mut g,
            "b",
            json!({"t":"presence","state":"brb","resume":true}),
        )
        .unwrap();
        cmd(&mut g, "a", json!({"t":"presence","state":"brb"})).unwrap();
        assert_eq!(
            serde_json::to_value(g.hold(false)).unwrap(),
            json!({"brb":["a","b"]})
        );
        cmd(&mut g, "a", json!({"t":"presence","state":"in"})).unwrap();
        assert!(!g.playing);
        cmd(&mut g, "b", json!({"t":"presence","state":"in"})).unwrap();
        assert!(g.playing);
    }
    #[test]
    fn brb_survives_drop_and_swap_but_departure_pauses() {
        let mut g = group();
        g.apply("a", Intent::Play).unwrap();
        cmd(
            &mut g,
            "a",
            json!({"t":"presence","state":"brb","target":"b"}),
        )
        .unwrap();
        assert_eq!(
            cmd(
                &mut g,
                "a",
                json!({"t":"presence","state":"in","target":"b"})
            ),
            Err(Forbidden)
        );
        g.viewers["b"].gone = true;
        g.swap(None);
        g.report("a", 12., 0., false);
        assert!(!g.playing && g.wants_play);
        g.leave("b");
        assert!(!g.playing && !g.wants_play);
    }
    #[test]
    fn continue_skips_short_video_until_caught_up() {
        let mut g = group();
        g.apply("a", Intent::Play).unwrap();
        g.report("b", 0., 0., false);
        assert_eq!(
            serde_json::to_value(g.hold(true)).unwrap(),
            json!({"video":["b"],"source":true})
        );
        cmd(&mut g, "a", json!({"t":"continue"})).unwrap();
        assert!(g.playing && g.viewers["b"].skipped);
        g.report("b", 9., 6., false);
        assert!(!g.viewers["b"].counts_for_tracking());
        g.report("b", 9., 0., false);
        assert!(g.viewers["b"].counts_for_tracking());
        g.report("b", 0., 0., false);
        assert!(!g.playing);
    }
    #[test]
    fn afk_and_targeted_continue_do_not_start_playback() {
        let mut g = group();
        cmd(&mut g, "b", json!({"t":"presence","state":"afk"})).unwrap();
        assert!(!g.viewers["b"].counts_for_preload());
        cmd(
            &mut g,
            "a",
            json!({"t":"presence","state":"brb","target":"b"}),
        )
        .unwrap();
        cmd(&mut g, "a", json!({"t":"continue","target":"b"})).unwrap();
        assert_eq!(g.viewers["b"].standing, Standing::Out);
        assert!(!g.wants_play);
        assert!(serde_json::from_value::<Intent>(json!({"t":"ready","ready":true})).is_err());
    }
}

/// Protocol 17 fields that are independent of the clock anchor.
#[derive(Clone, Debug, Default)]
pub struct GroupState {
    pub wants_play: bool,
    pub members: IndexMap<String, MemberState>,
    pub hold: Option<Hold>,
    pub queue_pass: Vec<String>,
    pub behind: f64,
    pub live_from: f64,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MemberState {
    #[serde(rename = "presence")]
    pub standing: Standing,
    pub loading: bool,
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    pub color: Option<String>,
}

pub fn color(text: &str) -> Option<String> {
    (text.len() == 7
        && text.starts_with('#')
        && text.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit))
    .then(|| text.to_ascii_lowercase())
}

impl GroupState {
    pub fn read(map: &serde_json::Map<String, serde_json::Value>) -> Option<Self> {
        use serde_json::Value;
        let wants_play = map.get("wish")?.as_str()? == "play";
        let mut members = IndexMap::new();
        for item in map
            .get("members")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(id) = item["id"].as_str() {
                let standing = serde_json::from_value(item["presence"].clone()).unwrap_or_default();
                members.insert(
                    id.to_owned(),
                    MemberState {
                        standing,
                        loading: item["loading"] == true,
                        since: serde_json::from_value(item["since"].clone()).ok(),
                        color: item["color"].as_str().and_then(color),
                    },
                );
            }
        }
        Some(Self {
            wants_play,
            members,
            hold: map
                .get("hold")
                .and_then(|v| serde_json::from_value(v.clone()).ok()),
            queue_pass: map
                .get("queuePass")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default(),
            behind: map
                .get("behind")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            live_from: map
                .get("liveFrom")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
        })
    }
    pub fn write(&self, map: &mut serde_json::Map<String, serde_json::Value>) {
        use serde_json::json;
        map.insert(
            "wish".into(),
            json!(if self.wants_play { "play" } else { "pause" }),
        );
        map.remove("hold");
        if let Some(h) = &self.hold {
            map.insert("hold".into(), json!(h));
        }
        if !self.queue_pass.is_empty() {
            map.insert("queuePass".into(), json!(self.queue_pass));
        }
        if self.live_from > 0. {
            map.insert("liveFrom".into(), json!(self.live_from));
        }
        if self.behind > 0. {
            map.insert("behind".into(), json!(self.behind));
        }
        for m in map
            .get_mut("members")
            .and_then(|v| v.as_array_mut())
            .into_iter()
            .flatten()
        {
            if let Some(view) = m["id"].as_str().and_then(|id| self.members.get(id)) {
                let fields = m.as_object_mut().unwrap();
                fields.remove("ready");
                fields.remove("inSet");
                fields.insert("presence".into(), json!(view.standing));
                if view.loading {
                    fields.insert("loading".into(), json!(true));
                }
                if let Some(since) = view.since {
                    fields.insert("since".into(), json!(since));
                }
                if let Some(color) = &view.color {
                    fields.insert("color".into(), json!(color));
                }
            }
        }
    }
}
