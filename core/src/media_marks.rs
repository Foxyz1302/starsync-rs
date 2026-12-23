//! Chapters, segments and the skip rules built on them (port of
//! Dart `apps/desktop/lib/src/playback/media_marks.dart`): chapter
//! ends, OP/ED title rules, opening/ending ranges (Jellyfin segments
//! first, then chapter titles), chapter stepping, the skip-pill
//! offer (including the 1:30 fallback), and the cached-range spans
//! the timeline stripes from. Pure values in seconds.

use crate::jellyfin::{MediaSegment, SegmentType, TICKS_PER_SECOND};

/// One chapter. `end` is the next chapter's start, or the duration
/// for the last (`start` while the duration is unknown).
#[derive(Debug, Clone, PartialEq)]
pub struct MarkedChapter {
    pub index: usize,
    pub title: String,
    pub start: f64,
    pub end: f64,
}

/// Chapters from (title, start) pairs in start order
/// (`chaptersFromStarts`, media_marks.dart:100-110).
pub fn chapters_from_starts(starts: &[(String, f64)], duration: f64) -> Vec<MarkedChapter> {
    starts
        .iter()
        .enumerate()
        .map(|(i, (title, start))| MarkedChapter {
            index: i,
            title: title.clone(),
            start: *start,
            end: if i + 1 < starts.len() {
                starts[i + 1].1
            } else if duration > *start {
                duration
            } else {
                *start
            },
        })
        .collect()
}

fn word_match(title: &str, keywords: &[&str]) -> bool {
    // Dart's `\b(kw1|kw2|...)\d*\b`, case-insensitive, no regex
    // crate: a keyword at a word boundary, optional digits, then a
    // non-word boundary.
    let lower: Vec<char> = title.chars().map(|c| c.to_ascii_lowercase()).collect();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    for kw in keywords {
        let kw: Vec<char> = kw.chars().collect();
        if kw.is_empty() || kw.len() > lower.len() {
            continue;
        }
        for at in 0..=(lower.len() - kw.len()) {
            if at > 0 && word(lower[at - 1]) {
                continue;
            }
            if lower[at..at + kw.len()] != kw[..] {
                continue;
            }
            let mut end = at + kw.len();
            while end < lower.len() && lower[end].is_ascii_digit() {
                end += 1;
            }
            if end == lower.len() || !word(lower[end]) {
                return true;
            }
        }
    }
    false
}

/// "OP", "OP1", "Opening", "Intro" (whole words, any case).
pub fn is_opening_title(title: &str) -> bool {
    word_match(title, &["op", "opening", "intro"])
}

/// "ED", "ED2", "Ending", "Credits", "Outro" (whole words, any case).
pub fn is_ending_title(title: &str) -> bool {
    word_match(title, &["ed", "ending", "credits", "outro"])
}

/// An opening or ending: skipping it seeks to `end`.
#[derive(Debug, Clone, PartialEq)]
pub struct SkipRange {
    pub start: f64,
    pub end: f64,
    /// From a Jellyfin segment (vs a chapter, when `title` is set).
    pub from_segment: bool,
    pub title: Option<String>,
}

fn segment_secs(segment: &MediaSegment) -> (f64, f64) {
    (
        segment.start_ticks as f64 / TICKS_PER_SECOND as f64,
        segment.end_ticks as f64 / TICKS_PER_SECOND as f64,
    )
}

fn range(
    segments: &[MediaSegment],
    chapters: &[MarkedChapter],
    kind: SegmentType,
    title_matches: fn(&str) -> bool,
) -> Option<SkipRange> {
    for segment in segments {
        if segment.segment_type == kind {
            let (start, end) = segment_secs(segment);
            if end > start {
                return Some(SkipRange { start, end, from_segment: true, title: None });
            }
        }
    }
    for chapter in chapters {
        if chapter.end > chapter.start && title_matches(&chapter.title) {
            return Some(SkipRange {
                start: chapter.start,
                end: chapter.end,
                from_segment: false,
                title: Some(chapter.title.clone()),
            });
        }
    }
    None
}

/// The opening: the first Jellyfin Intro segment, else the first
/// chapter titled like an opening.
pub fn opening_range(segments: &[MediaSegment], chapters: &[MarkedChapter]) -> Option<SkipRange> {
    range(segments, chapters, SegmentType::Intro, is_opening_title)
}

/// The ending: the first Jellyfin Outro segment, else the first
/// chapter titled like an ending.
pub fn ending_range(segments: &[MediaSegment], chapters: &[MarkedChapter]) -> Option<SkipRange> {
    range(segments, chapters, SegmentType::Outro, is_ending_title)
}

/// Index of the chapter playing at `position`, or None (before the
/// first chapter, or none).
pub fn chapter_index_at(chapters: &[MarkedChapter], position: f64) -> Option<usize> {
    let mut at = None;
    for chapter in chapters {
        if chapter.start <= position {
            at = Some(chapter.index);
        }
    }
    at
}

/// mpv's `chapter-seek-threshold`: going back within this much of a
/// chapter's start goes to the chapter before it.
pub const CHAPTER_BACK_THRESHOLD: f64 = 5.0;

/// Target of a chapter step (+1 forward, -1 back), as mpv (`chapterStepTarget`).
pub fn chapter_step_target(
    chapters: &[MarkedChapter],
    position: f64,
    delta: i32,
) -> Option<f64> {
    if chapters.is_empty() || delta == 0 {
        return None;
    }
    let at = chapter_index_at(chapters, position);
    if delta > 0 {
        let next = at.map(|i| i as i32 + delta).unwrap_or(-1 + delta);
        return chapters.get(next.max(0) as usize).map(|c| c.start);
    }
    let at = at? as i32;
    let mut target = at + delta + 1;
    if position - chapters[at as usize].start < CHAPTER_BACK_THRESHOLD {
        target -= 1;
    }
    if target < 0 {
        Some(0.0)
    } else {
        chapters.get(target as usize).map(|c| c.start)
    }
}

/// What the skip pill offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipKind {
    /// "Skip OP": to the opening's end.
    Opening,
    /// "Skip ED": to the ending's end, nothing further.
    Ending,
    /// "Skip 1:30": no opening known, +90 s from where it plays.
    Fixed,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SkipOffer {
    pub kind: SkipKind,
    pub target: f64,
}

/// The fixed skip (pill without an opening).
pub const FALLBACK_SKIP: f64 = 90.0;
/// The fallback pill needs media longer than this.
pub const FALLBACK_MIN_DURATION: f64 = 20.0 * 60.0;
/// ... and shows during this first part only.
pub const FALLBACK_WINDOW: f64 = 6.0 * 60.0;
const SKIP_TAIL: f64 = 1.0;

/// The skip pill at `position` (`skipOfferAt`, media_marks.dart:250-265).
pub fn skip_offer_at(
    position: f64,
    duration: f64,
    opening: Option<&SkipRange>,
    ending: Option<&SkipRange>,
    chaptered: bool,
) -> Option<SkipOffer> {
    let inside = |r: &SkipRange| position >= r.start && position < r.end - SKIP_TAIL;
    if let Some(opening) = opening {
        if inside(opening) {
            return Some(SkipOffer { kind: SkipKind::Opening, target: opening.end });
        }
    }
    if let Some(ending) = ending {
        if inside(ending) {
            return Some(SkipOffer { kind: SkipKind::Ending, target: ending.end });
        }
    }
    if opening.is_none()
        && !chaptered
        && duration > FALLBACK_MIN_DURATION
        && position < FALLBACK_WINDOW
    {
        let to = position + FALLBACK_SKIP;
        return Some(SkipOffer {
            kind: SkipKind::Fixed,
            target: if to < duration { to } else { duration },
        });
    }
    None
}

/// A stretch of the media.
pub type MediaSpan = (f64, f64);

/// What mpv's demuxer cache holds (`CachedRanges`): ranges, and
/// whether the last reaches the end.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CachedRanges {
    pub ranges: Vec<MediaSpan>,
    pub to_end: bool,
}

/// Gaps and slivers shorter than this are not drawn.
pub const CACHE_SLIVER: f64 = 0.5;

/// What the timeline shows as cached (`cachedSpans`): the ranges
/// within duration (gaps under the sliver closed), else the start
/// to the end of the cache ahead.
pub fn cached_spans(
    cached: &CachedRanges,
    position: f64,
    buffered_end: f64,
    duration: f64,
) -> Vec<MediaSpan> {
    if duration <= 0.0 {
        return Vec::new();
    }
    let clamp = |d: f64| if d < 0.0 { 0.0 } else if d > duration { duration } else { d };
    if cached.ranges.is_empty() {
        // Only the read-ahead window is known: don't pretend everything
        // from 0 is cached (it made the bar show more past than future).
        if buffered_end <= 0.0 {
            return Vec::new();
        }
        let start = clamp(position.max(0.0));
        let end = clamp(buffered_end.max(position));
        if end <= start {
            return Vec::new();
        }
        return vec![(start, end)];
    }
    let mut out: Vec<MediaSpan> = Vec::new();
    for &(start, end) in &cached.ranges {
        let (s, e) = (clamp(start), clamp(end));
        if e <= s {
            continue;
        }
        if let Some(last) = out.last_mut() {
            if s - last.1 < CACHE_SLIVER {
                if e > last.1 {
                    last.1 = e;
                }
                continue;
            }
        }
        out.push((s, e));
    }
    if cached.to_end {
        if let Some(last) = out.last_mut() {
            last.1 = duration;
        }
    }
    out
}

/// The rest of `duration` after `cached` (`uncachedSpans`): the
/// stripes the timeline draws.
pub fn uncached_spans(cached: &[MediaSpan], duration: f64) -> Vec<MediaSpan> {
    if cached.is_empty() || duration <= 0.0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut from = 0.0;
    for (start, end) in cached.iter().copied().chain(std::iter::once((duration, duration))) {
        if start - from > CACHE_SLIVER {
            out.push((from, start));
        }
        if end > from {
            from = end;
        }
    }
    out
}

/// "1:05", "1:02:03" (Dart `formatClock`; fields truncate).
pub fn format_clock(secs: f64) -> String {
    let neg = secs < 0.0;
    let t = secs.abs();
    let h = (t / 3600.0) as i64;
    let m = ((t / 60.0) as i64) % 60;
    let s = (t % 60.0) as i64;
    let body = if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin::TICKS_PER_SECOND;

    fn seg(kind: SegmentType, start: f64, end: f64) -> MediaSegment {
        MediaSegment {
            segment_type: kind,
            start_ticks: (start * TICKS_PER_SECOND as f64) as i64,
            end_ticks: (end * TICKS_PER_SECOND as f64) as i64,
            ..MediaSegment::default()
        }
    }

    #[test]
    fn titles_match_dart_regexes() {
        for t in ["OP", "op", "OP1", "Opening", "Opening 1", "Intro", "the intro2 thing", "OP2"] {
            assert!(is_opening_title(t), "{t}");
        }
        for t in ["Open", "Opener", "Episode 1", "Stop", ""] {
            assert!(!is_opening_title(t), "{t}");
        }
        for t in ["ED", "ED2", "Ending", "Credits", "Outro", "ending theme"] {
            assert!(is_ending_title(t), "{t}");
        }
        for t in ["Endless", "Medicine", ""] {
            assert!(!is_ending_title(t), "{t}");
        }
    }

    #[test]
    fn ranges_prefer_segments_then_chapters() {
        let chapters = chapters_from_starts(
            &[
                ("Cold open".to_owned(), 0.0),
                ("OP".to_owned(), 30.0),
                ("Main".to_owned(), 120.0),
                ("ED".to_owned(), 1300.0),
            ],
            1400.0,
        );
        assert_eq!(chapters[1].end, 120.0);
        assert_eq!(chapters[3].end, 1400.0, "last ends at the duration");
        let opening = opening_range(&[], &chapters).unwrap();
        assert_eq!((opening.start, opening.end, opening.from_segment), (30.0, 120.0, false));
        let ending = ending_range(&[], &chapters).unwrap();
        assert_eq!((ending.start, ending.end), (1300.0, 1400.0));
        // A Jellyfin intro segment wins over the chapter.
        let segs = vec![seg(SegmentType::Intro, 10.0, 100.0)];
        let opening = opening_range(&segs, &chapters).unwrap();
        assert!(opening.from_segment && opening.start == 10.0);
        // Zero-length segment ignored.
        let segs = vec![seg(SegmentType::Intro, 10.0, 10.0)];
        assert!(!opening_range(&segs, &chapters).unwrap().from_segment);
    }

    #[test]
    fn chapter_steps_follow_mpv() {
        let chapters = chapters_from_starts(
            &[("A".to_owned(), 0.0), ("B".to_owned(), 30.0), ("C".to_owned(), 60.0)],
            90.0,
        );
        assert_eq!(chapter_index_at(&chapters, 29.0), Some(0));
        assert_eq!(chapter_index_at(&chapters, 30.0), Some(1));
        assert_eq!(chapter_step_target(&chapters, 35.0, 1), Some(60.0));
        assert_eq!(chapter_step_target(&chapters, 65.0, 1), None);
        // Back: to this chapter's start, or the previous within 5 s.
        assert_eq!(chapter_step_target(&chapters, 35.0, -1), Some(30.0));
        assert_eq!(chapter_step_target(&chapters, 32.0, -1), Some(0.0));
        assert_eq!(chapter_step_target(&chapters, 2.0, -1), Some(0.0));
        assert!(chapter_step_target(&[], 0.0, 1).is_none());
        assert!(chapter_step_target(&chapters, 0.0, 0).is_none());
    }

    #[test]
    fn skip_offers_mirror_skip_offer_at() {
        let chapters = chapters_from_starts(
            &[("OP".to_owned(), 30.0), ("Main".to_owned(), 120.0), ("ED".to_owned(), 1300.0)],
            1400.0,
        );
        let opening = opening_range(&[], &chapters);
        let ending = ending_range(&[], &chapters);
        assert_eq!(
            skip_offer_at(60.0, 1400.0, opening.as_ref(), ending.as_ref(), true),
            Some(SkipOffer { kind: SkipKind::Opening, target: 120.0 })
        );
        // Last second of the range: no pill.
        assert_eq!(skip_offer_at(119.5, 1400.0, opening.as_ref(), ending.as_ref(), true), None);
        assert_eq!(
            skip_offer_at(1350.0, 1400.0, opening.as_ref(), ending.as_ref(), true),
            Some(SkipOffer { kind: SkipKind::Ending, target: 1400.0 })
        );
        // Fallback: no opening, no chapters, long media, first 6 min.
        assert_eq!(
            skip_offer_at(100.0, 1500.0, None, None, false),
            Some(SkipOffer { kind: SkipKind::Fixed, target: 190.0 })
        );
        assert_eq!(skip_offer_at(100.0, 1500.0, None, None, true), None, "chaptered: none on purpose");
        assert_eq!(skip_offer_at(100.0, 1100.0, None, None, false), None, "under 20 min");
        assert_eq!(skip_offer_at(400.0, 1500.0, None, None, false), None, "past the window");
    }

    #[test]
    fn cached_spans_close_slivers_and_stripe_the_rest() {
        // No ranges: start to the cache ahead (at least the position).
        assert_eq!(cached_spans(&CachedRanges::default(), 10.0, 40.0, 100.0), vec![(10.0, 40.0)]);
        assert!(cached_spans(&CachedRanges::default(), 10.0, 0.0, 100.0).is_empty());
        let cached = CachedRanges { ranges: vec![(0.0, 30.0), (30.3, 50.0), (80.0, 90.0)], to_end: true };
        let spans = cached_spans(&cached, 0.0, 0.0, 100.0);
        assert_eq!(spans, vec![(0.0, 50.0), (80.0, 100.0)]);
        assert_eq!(uncached_spans(&spans, 100.0), vec![(50.0, 80.0)]);
        assert!(uncached_spans(&[], 100.0).is_empty());
    }

    #[test]
    fn clock_formats_like_dart() {
        assert_eq!(format_clock(65.0), "1:05");
        assert_eq!(format_clock(3723.0), "1:02:03");
        assert_eq!(format_clock(0.0), "0:00");
        assert_eq!(format_clock(59.9), "0:59");
        assert_eq!(format_clock(-90.0), "-1:30");
    }
}
