//! Adapted from poland4000’s Starsync port, starsync-desktop/src/state/settings.rs.
use serde_json::{Map, Value};
/// The range of each [`DanmakuStyle`] knob (the settings' sliders use
/// them too).
pub struct DanmakuStyleLimits;

impl DanmakuStyleLimits {
    /// Seconds a line may take across the picture.
    pub const CROSS_SECS: (f64, f64) = (4.0, 16.0);
    /// Lines on screen at once.
    pub const MAX_ON_SCREEN: (i64, i64) = (1, 40);
    /// The lane band, as fractions of the picture height from the top.
    pub const BAND: (f64, f64) = (0.0, 0.9);
    /// The smallest `bandBottom - bandTop`.
    pub const MIN_BAND: f64 = 0.05;
    pub const OPACITY: (f64, f64) = (0.3, 1.0);
    pub const SIZE: (f64, f64) = (0.6, 1.8);
    pub const WEIGHT: (i64, i64) = (400, 900);
    pub const OUTLINE: (f64, f64) = (0.0, 4.0);
}

/// How danmaku lines look and move. Persisted as JSON
/// ([`DanmakuStyle::to_json`], Settings → Notifications & sounds);
/// [`DanmakuStyle::from_json`] clamps every value to its range
/// ([`DanmakuStyleLimits`]), so a hand-edited or older box never breaks
/// it.
#[derive(Debug, Clone, PartialEq)]
pub struct DanmakuStyle {
    /// Seconds a line takes from the right edge until it has left on the
    /// left, whatever its length.
    pub cross_secs: f64,
    /// Lines on screen at once; more wait.
    pub max_on_screen: i64,
    /// The band the lanes fill, as fractions of the height from the top:
    /// below where top signs sit, never down into the dialogue.
    pub band_top: f64,
    pub band_bottom: f64,
    pub opacity: f64,
    /// Text size relative to the picture's height.
    pub size: f64,
    /// Font weight of the text, 400 (regular) to 900 (black); the
    /// sender's name is a step bolder.
    pub weight: i64,
    /// Width of the dark outline round the white text, logical px.
    pub outline: f64,
    pub highlight_own: bool,
    /// The sender's avatar before the line.
    pub avatars: bool,
}

impl Default for DanmakuStyle {
    fn default() -> Self {
        Self {
            cross_secs: 8.0,
            max_on_screen: 12,
            band_top: 0.10,
            band_bottom: 0.45,
            opacity: 0.92,
            size: 1.0,
            weight: 600,
            outline: 1.4,
            highlight_own: true,
            avatars: true,
        }
    }
}

fn clamp_f64(v: f64, range: (f64, f64)) -> f64 {
    v.clamp(range.0, range.1)
}

fn clamp_i64(v: i64, range: (i64, i64)) -> i64 {
    v.clamp(range.0, range.1)
}

fn num_field(map: &Map<String, Value>, key: &str, default: f64, range: (f64, f64)) -> f64 {
    match map.get(key).and_then(Value::as_f64) {
        Some(v) if v.is_finite() => clamp_f64(v, range),
        _ => default,
    }
}

fn int_field(map: &Map<String, Value>, key: &str, default: i64, range: (i64, i64)) -> i64 {
    match map.get(key).and_then(Value::as_f64) {
        Some(v) if v.is_finite() => clamp_i64(v.round() as i64, range),
        _ => default,
    }
}

fn bool_field(map: &Map<String, Value>, key: &str, default: bool) -> bool {
    map.get(key).and_then(Value::as_bool).unwrap_or(default)
}

impl DanmakuStyle {
    /// The text size in a picture `height` px tall: 4.2 % of it (about
    /// 30 px on a 720 px player), 13 to 44 px, times [`DanmakuStyle::size`].
    #[must_use]
    pub fn font_size_for(&self, height: f32) -> f32 {
        (height * 0.042).clamp(13.0, 44.0) * self.size as f32
    }

    /// A lane: the line's height plus a little air.
    #[must_use]
    pub fn lane_height_for(&self, height: f32) -> f32 {
        self.font_size_for(height) * 1.5
    }

    /// Lanes in the band of a picture `height` px tall (at least one).
    #[must_use]
    pub fn lanes_for(&self, height: f32) -> usize {
        let band = (self.band_bottom - self.band_top).clamp(0.0, 1.0) as f32 * height;
        (band / self.lane_height_for(height)).floor().max(1.0) as usize
    }

    /// The sender's name: a step bolder than the text, at most 900.
    #[must_use]
    pub fn name_weight(&self) -> f32 {
        (self.weight + 100).min(DanmakuStyleLimits::WEIGHT.1) as f32
    }

    /// The stored JSON (`toJson` in Dart).
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("crossSecs".to_string(), Value::from(self.cross_secs));
        m.insert("maxOnScreen".to_string(), Value::from(self.max_on_screen));
        m.insert("bandTop".to_string(), Value::from(self.band_top));
        m.insert("bandBottom".to_string(), Value::from(self.band_bottom));
        m.insert("opacity".to_string(), Value::from(self.opacity));
        m.insert("size".to_string(), Value::from(self.size));
        m.insert("weight".to_string(), Value::from(self.weight));
        m.insert("outline".to_string(), Value::from(self.outline));
        m.insert("highlightOwn".to_string(), Value::Bool(self.highlight_own));
        m.insert("avatars".to_string(), Value::Bool(self.avatars));
        Value::Object(m)
    }

    /// A stored JSON (`fromJson` in Dart); missing or wrong values take
    /// the default, out-of-range ones the nearest end of their range.
    pub fn from_json(json: &Map<String, Value>) -> Self {
        let d = Self::default();
        let mut top = num_field(json, "bandTop", d.band_top, DanmakuStyleLimits::BAND);
        let mut bottom = num_field(json, "bandBottom", d.band_bottom, DanmakuStyleLimits::BAND);
        if bottom - top + f64::EPSILON < DanmakuStyleLimits::MIN_BAND {
            top = d.band_top;
            bottom = d.band_bottom;
        }
        // Rounded to hundreds, like Dart: weight stays on the 100 steps
        // the picker offers.
        let weight = int_field(json, "weight", d.weight, DanmakuStyleLimits::WEIGHT);
        Self {
            cross_secs: num_field(
                json,
                "crossSecs",
                d.cross_secs,
                DanmakuStyleLimits::CROSS_SECS,
            ),
            max_on_screen: int_field(
                json,
                "maxOnScreen",
                d.max_on_screen,
                DanmakuStyleLimits::MAX_ON_SCREEN,
            ),
            band_top: top,
            band_bottom: bottom,
            opacity: num_field(json, "opacity", d.opacity, DanmakuStyleLimits::OPACITY),
            size: num_field(json, "size", d.size, DanmakuStyleLimits::SIZE),
            weight: (weight as f64 / 100.0).round() as i64 * 100,
            outline: num_field(json, "outline", d.outline, DanmakuStyleLimits::OUTLINE),
            highlight_own: bool_field(json, "highlightOwn", d.highlight_own),
            avatars: bool_field(json, "avatars", d.avatars),
        }
    }
}
