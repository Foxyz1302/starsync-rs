//! Adapted from poland4000’s Starsync port, starsync-desktop/src/danmaku/engine.rs.
use std::collections::VecDeque;
pub const LETTER_SPACING: f32 = 0.2;
pub const DEFAULT_GAP: f32 = 24.0;
pub const DEFAULT_MAX_WAIT_SECS: f32 = 15.0;
pub const DEFAULT_MAX_WAITING: usize = 60;
pub fn estimate_text_width(text: &str, font_size: f32) -> f32 {
    let mut width = 0.0;
    let mut chars = 0usize;
    for c in text.chars() {
        width += if is_wide_char(c) {
            font_size
        } else {
            font_size * 0.62
        };
        chars += 1;
    }
    width + LETTER_SPACING * chars as f32
}

/// True for characters drawn about a full em wide (East Asian scripts,
/// fullwidth forms and most emoji).
fn is_wide_char(c: char) -> bool {
    let cp = c as u32;
    matches!(cp,
        0x1100..=0x115F        // Hangul Jamo
        | 0x2E80..=0x303E      // CJK radicals, Kangxi, CJK punctuation
        | 0x3041..=0x33FF      // Hiragana, Katakana, CJK extras
        | 0x3400..=0x4DBF      // CJK extension A
        | 0x4E00..=0x9FFF      // CJK unified
        | 0xA000..=0xA4CF      // Yi
        | 0xAC00..=0xD7A3      // Hangul syllables
        | 0xF900..=0xFAFF      // CJK compatibility
        | 0xFE10..=0xFE19      // Vertical forms
        | 0xFE30..=0xFE6F      // CJK compatibility forms
        | 0xFF00..=0xFF60      // Fullwidth forms
        | 0xFFE0..=0xFFE6      // Fullwidth signs
        | 0x1F300..=0x1FAFF    // Emoji and symbols
        | 0x1F000..=0x1F0FF    // Game tiles (cards, mahjong)
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct DanmakuFlight<Item> {
    pub key: u64,
    pub item: Item,
    pub lane: usize,
    pub start: f32,
    pub width: f32,
    pub cross_secs: f32,
}

impl<Item> DanmakuFlight<Item> {
    /// Its left edge at [t] in a picture [w] px wide: [w] at the start,
    /// -[width](DanmakuFlight::width) at the end.
    #[must_use]
    pub fn x(&self, t: f32, w: f32) -> f32 {
        w - (w + self.width) * ((t - self.start) / self.cross_secs)
    }

    /// When it has fully left (seconds).
    #[must_use]
    pub fn end(&self) -> f32 {
        self.start + self.cross_secs
    }

    /// It is gone by [t].
    #[must_use]
    pub fn done_at(&self, t: f32) -> bool {
        t >= self.end()
    }
}

/// Lane assignment, pure (`DanmakuLanes`): lines queue in order of
/// arrival; [`tick`](DanmakuLanes::tick) lets the waiting ones in while
/// a lane is free and fewer than the cap fly. A lane is free for a new
/// line when the last line in it has fully entered with
/// [gap](DanmakuLanes::gap) behind it and the new one, at its own speed,
/// cannot catch up with it before it has left.
#[derive(Debug, Clone)]
pub struct DanmakuLanes<Item> {
    /// Space kept between two lines in a lane, px.
    pub gap: f32,
    /// A line waiting longer than this is dropped (a burst on a crowded
    /// picture would otherwise fly long after it was said).
    pub max_wait_secs: f32,
    /// Lines kept waiting at most; older ones go first when it is full.
    pub max_waiting: usize,
    /// Everything in flight now.
    pub flights: Vec<DanmakuFlight<Item>>,
    waiting: VecDeque<(Item, f32)>,
    /// Lines dropped for crowding or for waiting too long.
    pub dropped: usize,
    next_key: u64,
}

impl<Item> Default for DanmakuLanes<Item> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Item> DanmakuLanes<Item> {
    /// The default lanes: 24 px gap, 15 s of patience, 60 waiting at
    /// most.
    pub fn new() -> Self {
        Self {
            gap: DEFAULT_GAP,
            max_wait_secs: DEFAULT_MAX_WAIT_SECS,
            max_waiting: DEFAULT_MAX_WAITING,
            flights: Vec::new(),
            waiting: VecDeque::new(),
            dropped: 0,
            next_key: 0,
        }
    }
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    pub fn add(&mut self, item: Item, t: f32) {
        self.waiting.push_back((item, t));
        while self.waiting.len() > self.max_waiting {
            self.waiting.pop_front();
            self.dropped += 1;
        }
    }

    /// Advances to [t] in a picture [w] px wide with [lanes] lanes: drops
    /// what has left and what waited too long, then places waiting lines
    /// in order (the topmost free lane each) until the cap or no lane is
    /// free. [measure] gives a line's width. Returns the lines placed.
    ///
    /// A [cross_secs] that is zero or not finite falls back to 8 s (the
    /// default style's crossing) instead of dividing by it.
    pub fn tick(
        &mut self,
        t: f32,
        w: f32,
        lanes: usize,
        cap: usize,
        cross_secs: f32,
        mut measure: impl FnMut(&Item) -> f32,
    ) {
        let cross_secs = if cross_secs.is_finite() && cross_secs > 0.0 {
            cross_secs
        } else {
            8.0
        };
        self.flights.retain(|f| !f.done_at(t));
        loop {
            let Some((_, arrived)) = self.waiting.front() else {
                break;
            };
            if t - *arrived <= self.max_wait_secs {
                break;
            }
            self.waiting.pop_front();
            self.dropped += 1;
        }

        while !self.waiting.is_empty() && self.flights.len() < cap {
            let width = measure(&self.waiting.front().expect("checked non-empty").0);
            let Some(lane) = self.free_lane(t, w, lanes, width, cross_secs) else {
                break;
            };
            let (item, _) = self.waiting.pop_front().expect("checked non-empty");
            let flight = DanmakuFlight {
                key: self.next_key,
                item,
                lane,
                start: t,
                width,
                cross_secs,
            };
            self.next_key += 1;
            self.flights.push(flight);
        }
    }

    /// The topmost lane a line [width] px wide can start in at [t], or
    /// `None`.
    #[must_use]
    pub fn free_lane(
        &self,
        t: f32,
        w: f32,
        lanes: usize,
        width: f32,
        cross_secs: f32,
    ) -> Option<usize> {
        let mut last: Vec<Option<&DanmakuFlight<Item>>> = vec![None; lanes];
        for f in &self.flights {
            if f.lane >= lanes {
                continue;
            }
            match last[f.lane] {
                Some(prev) if prev.start >= f.start => {}
                _ => last[f.lane] = Some(f),
            }
        }
        (0..lanes).find(|&lane| match last[lane] {
            None => true,
            Some(prev) => Self::fits(prev, t, w, width, cross_secs, self.gap),
        })
    }

    /// A new line ([width], [cross_secs]) may follow [prev] in its lane
    /// at [t]. Both move linearly, so checking now and the moment [prev]
    /// has left is enough (`DanmakuLanes.fits`).
    #[must_use]
    pub fn fits(
        prev: &DanmakuFlight<Item>,
        t: f32,
        w: f32,
        width: f32,
        cross_secs: f32,
        gap: f32,
    ) -> bool {
        // Fully in, with the gap behind it.
        if prev.x(t, w) + prev.width + gap > w {
            return false;
        }
        let leaves = prev.end();
        if leaves <= t {
            return true;
        }
        // Where the new line's head is when prev's tail reaches the left
        // edge.
        let head = w - (w + width) * ((leaves - t) / cross_secs);
        head >= gap
    }
}
