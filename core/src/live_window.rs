//! How far back a live stream lets this player rewind (Dart
//! `apps/desktop/lib/src/playback/live_window.dart`): its playlist's
//! window back from its live edge. mpv never says where the edge is
//! while it plays behind (its cache ends where its read-ahead stops),
//! so the edge is taken from the report `edge` while that is within
//! [`LiveWindow::NEAR_EDGE`] of this player's position ([`LiveWindow::note_edge`],
//! the furthest seen), and runs on with the clock.
//!
//! The playlist read itself (HTTP) is the app layer's; this module
//! owns the pure math and the playlist parsing (`parse_hls_window`,
//! `hls_variant_of`, `playlist_url_of`).

/// How many segments behind its edge a live HLS stream opens
/// (ffmpeg's default is three; Dart `liveOpenSegments`,
/// player_host.dart:258).
pub const LIVE_OPEN_SEGMENTS: i64 = 6;

/// ffmpeg's demuxer option that opens a live HLS stream [segments]
/// behind its edge (Dart `liveStartOption`, player_host.dart:264);
/// other formats ignore it.
pub fn live_start_option(segments: i64) -> String {
    format!("live_start_index=-{segments}")
}

/// A live HLS playlist's window: [count](HlsWindow::count) segments,
/// [secs](HlsWindow::secs) long in all (Dart `HlsWindow`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HlsWindow {
    pub secs: f64,
    pub count: i64,
}

/// The stream's playlist inside what mpv opens: an EDL's first part
/// (the app's `edl://` of a page's video and audio), else [url]
/// itself (Dart `playlistUrlOf`, live_window.dart:103-110).
pub fn playlist_url_of(url: &str) -> String {
    let Some(rest) = url.strip_prefix("edl://") else {
        return url.to_owned();
    };
    let Some(pct) = rest.find('%') else {
        return url.to_owned();
    };
    let Some(end) = rest[pct + 1..].find('%') else {
        return url.to_owned();
    };
    let Ok(len) = rest[pct + 1..pct + 1 + end].parse::<usize>() else {
        return url.to_owned();
    };
    let part = &rest[pct + 1 + end + 1..];
    // Dart measures the length in UTF-8 bytes of the remainder and
    // decodes that slice (a length splitting a character throws there
    // and the read fails; here the whole URL is the fallback).
    if len <= part.len() && part.is_char_boundary(len) {
        part[..len].to_owned()
    } else {
        url.to_owned()
    }
}

/// A live media playlist's window; null for a master playlist (see
/// [`hls_variant_of`]), a playlist that ended (`#EXT-X-ENDLIST`) or
/// anything else (Dart `parseHlsWindow`, live_window.dart:115-127).
pub fn parse_hls_window(body: &str) -> Option<HlsWindow> {
    if !body.trim_start().starts_with("#EXTM3U") || body.contains("#EXT-X-ENDLIST") {
        return None;
    }
    let mut secs = 0.0;
    let mut count: i64 = 0;
    for line in body.lines() {
        let Some(rest) = line.strip_prefix("#EXTINF:") else {
            continue;
        };
        let d: f64 = match rest.split(',').next().unwrap_or("").trim().parse::<f64>() {
            Ok(d) if d.is_finite() && d > 0.0 => d,
            _ => continue,
        };
        secs += d;
        count += 1;
    }
    (count > 0).then_some(HlsWindow { secs, count })
}

/// A master playlist's first variant, resolved against [base]; `None`
/// for a media playlist (Dart `hlsVariantOf`, live_window.dart:131-139).
pub fn hls_variant_of(body: &str, base: &str) -> Option<String> {
    let lines: Vec<&str> = body.lines().collect();
    for i in 0..lines.len().saturating_sub(1) {
        if !lines[i].starts_with("#EXT-X-STREAM-INF") {
            continue;
        }
        let next = lines[i + 1].trim();
        if !next.is_empty() && !next.starts_with('#') {
            return Some(resolve_against(base, next));
        }
    }
    None
}

/// `base.resolve(next)` for the http(s) playlist URLs this sees
/// (Dart `Uri.resolve`): an absolute URL as-is, a root-relative path
/// against the authority, else against the base's directory. Query
/// and fragment in [next] ride along as written.
fn resolve_against(base: &str, next: &str) -> String {
    if next.starts_with("http://") || next.starts_with("https://") {
        return next.to_owned();
    }
    let Some(scheme_end) = base.find("://") else {
        return next.to_owned();
    };
    let authority_end = base[scheme_end + 3..]
        .find('/')
        .map(|i| scheme_end + 3 + i)
        .unwrap_or(base.len());
    if next.starts_with('/') {
        return format!("{}{next}", &base[..authority_end]);
    }
    // The base's directory: up to its last '/', ignoring the query.
    let path_end = base.find('?').unwrap_or(base.len());
    match base[..path_end].rfind('/') {
        Some(slash) if slash >= authority_end => {
            format!("{}{next}", &base[..slash + 1])
        }
        _ => format!("{}/{}", &base[..authority_end], next.trim_start_matches("./")),
    }
}

/// How far back a live stream lets this player rewind (Dart
/// `LiveWindow`, live_window.dart:21-99). All times are stream-time
/// seconds except [at](LiveWindow::note_edge), a local-clock second
/// stamp the edge runs on with.
#[derive(Debug, Clone, Default)]
pub struct LiveWindow {
    playlist: Option<HlsWindow>,
    read_for: Option<String>,
    edge_offset: Option<f64>,
}

impl LiveWindow {
    /// A cache end this close to the position is the stream's edge
    /// (the read-ahead, 150 s, is not what stops it).
    pub const NEAR_EDGE: f64 = 100.0;

    // The window offered to the group leaves out its oldest
    // [_safeSegments] (they leave the playlist while players open
    // them); an open reaches one segment short of the window, so a
    // point at the offered start opens a segment or two before it.
    const SAFE_SEGMENTS: i64 = 3;

    pub fn new() -> Self {
        Self::default()
    }

    /// A new media starts it over (Dart `_resetLive`); a live reopen
    /// keeps it.
    pub fn reset(&mut self) {
        self.playlist = None;
        self.read_for = None;
        self.edge_offset = None;
    }

    /// The playlist's window; `None` until read, or when the stream
    /// has none. `None` also once read and found none — tell those
    /// apart with [`LiveWindow::needs_read`].
    pub fn playlist(&self) -> Option<HlsWindow> {
        self.playlist
    }

    /// Whether [url]'s window still needs reading (read once per URL;
    /// a failed or empty read is not retried for it, as in Dart).
    pub fn needs_read(&self, url: &str) -> bool {
        self.read_for.as_deref() != Some(url)
    }

    /// Record the read of [url]: [window] the playlist window found
    /// (`None` when the stream has none or the read failed).
    pub fn note_read(&mut self, url: &str, window: Option<HlsWindow>) {
        self.read_for = Some(url.to_owned());
        self.playlist = window;
    }

    /// The player at [own] holds the stream up to [edge] (stream
    /// time) at [at] (local clock): close enough, that is the edge.
    pub fn note_edge(&mut self, edge: f64, own: f64, at: f64) {
        if edge <= 0.0 || edge - own > Self::NEAR_EDGE {
            return;
        }
        let offset = edge - at;
        // The cache end comes in segments, and after an open it climbs
        // to the edge: the furthest seen is the edge.
        if self.edge_offset.is_none_or(|known| offset > known) {
            self.edge_offset = Some(offset);
        }
    }

    /// The stream's edge at [at] (stream time); `None` before
    /// [`LiveWindow::note_edge`] saw it.
    pub fn edge_at(&self, at: f64) -> Option<f64> {
        self.edge_offset.map(|o| at + o)
    }

    /// The oldest moment this player can rewind to at [at] (stream
    /// time); `None` when it cannot (no window read, no edge seen).
    pub fn from_at(&self, at: f64) -> Option<f64> {
        let (p, edge) = (self.playlist?, self.edge_at(at)?);
        if p.count <= Self::SAFE_SEGMENTS + LIVE_OPEN_SEGMENTS {
            return None;
        }
        Some(edge - p.secs + Self::SAFE_SEGMENTS as f64 * p.secs / p.count as f64)
    }

    /// The segments back from the edge ([`live_start_option`]) that
    /// open the stream a little before [target] (stream time) at
    /// [at]; `None` when the window is unknown. Never further back
    /// than the window allows, never nearer than a fresh open.
    pub fn segments_back(&self, target: f64, at: f64) -> Option<i64> {
        let (p, edge) = (self.playlist?, self.edge_at(at)?);
        let most = p.count - 1;
        if most <= LIVE_OPEN_SEGMENTS {
            return Some(LIVE_OPEN_SEGMENTS);
        }
        let n = ((edge - target) / (p.secs / p.count as f64)).ceil() as i64 + 2;
        Some(n.clamp(LIVE_OPEN_SEGMENTS, most))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playlist(count: i64, seg: f64, ended: bool) -> String {
        let mut s = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:4643\n",
            seg.ceil()
        );
        for i in 0..count {
            s += &format!("#EXTINF:{seg},\nseg{i}.ts\n");
        }
        if ended {
            s += "#EXT-X-ENDLIST\n";
        }
        s
    }

    #[test]
    fn a_live_playlists_window_none_once_it_ended_or_for_anything_else() {
        assert_eq!(parse_hls_window(&playlist(450, 2.0, false)), Some(HlsWindow { secs: 900.0, count: 450 }));
        assert_eq!(parse_hls_window(&playlist(450, 2.0, true)), None);
        assert_eq!(parse_hls_window("<html>"), None);
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nlow/index.m3u8\n";
        assert_eq!(parse_hls_window(master), None);
        assert_eq!(
            hls_variant_of(master, "https://cdn/x/master.m3u8").as_deref(),
            Some("https://cdn/x/low/index.m3u8")
        );
        assert_eq!(hls_variant_of(&playlist(3, 2.0, false), "https://cdn/x.m3u8"), None);
    }

    #[test]
    fn the_playlist_inside_an_edl_is_its_first_parts() {
        let video = "https://cdn/v/index.m3u8?a=1;b=%2";
        let audio = "https://cdn/a/index.m3u8";
        assert_eq!(playlist_url_of(&crate::yt_dlp::mpv_edl(&[video.to_owned(), audio.to_owned()])), video);
        assert_eq!(playlist_url_of(audio), audio);
    }

    #[test]
    fn the_window_back_from_the_edge_the_edge_taken_while_the_cache_reaches_it() {
        let mut w = LiveWindow::new();
        assert_eq!(w.from_at(100.0), None, "nothing known");
        // Read ahead only (far behind): not the edge.
        w.note_edge(5150.0, 5000.0, 100.0);
        assert_eq!(w.edge_at(100.0), None);
        w.note_edge(5012.0, 5000.0, 100.0);
        w.note_edge(5010.0, 5000.0, 100.5);
        assert_eq!(w.edge_at(110.0), Some(5022.0), "the furthest seen, on with the clock");
    }

    #[test]
    fn paused_the_window_runs_on_with_the_clock_so_a_long_pause_falls_out_of_it() {
        let mut w = LiveWindow::new();
        w.note_edge(5012.0, 5000.0, 100.0);
        // A 120 s window of 60 segments; paused at 5000 for five
        // minutes, the player's cache stays where it stopped (no edge
        // from it).
        w.note_read("u", Some(HlsWindow { secs: 120.0, count: 60 }));
        let from = w.from_at(100.0).unwrap();
        assert!(from < 5000.0);
        w.note_edge(5150.0, 5000.0, 400.0);
        assert_eq!(w.from_at(400.0), Some(from + 300.0), "the edge on with the clock, the window with it");
        assert!(w.from_at(400.0).unwrap() > 5000.0, "the paused moment is out of reach");
        assert_eq!(w.segments_back(5000.0, 400.0), Some(59), "an open as far back as the window allows");
    }

    #[test]
    fn segments_back_to_open_a_little_before_a_point_within_the_window() {
        let mut w = LiveWindow::new();
        w.note_edge(5012.0, 5000.0, 100.0);
        assert_eq!(w.segments_back(4000.0, 100.0), None, "no window read");
        w.note_read("u", Some(HlsWindow { secs: 900.0, count: 450 }));
        // 900 s back from the edge, three segments kept out of reach.
        assert_eq!(w.from_at(100.0), Some(5012.0 - 900.0 + 6.0));
        assert_eq!(w.segments_back(4812.0, 100.0), Some(102), "200 s back: 100 segments, and two before the point");
        assert_eq!(w.segments_back(5010.0, 100.0), Some(LIVE_OPEN_SEGMENTS), "never nearer than a fresh open");
        assert_eq!(w.segments_back(0.0, 100.0), Some(449), "never further back than the window");
    }

    #[test]
    fn read_once_per_url_and_reset() {
        let mut w = LiveWindow::new();
        assert!(w.needs_read("u1"));
        w.note_read("u1", None);
        assert!(!w.needs_read("u1"), "a failed read is not retried for the URL");
        assert!(w.needs_read("u2"));
        w.reset();
        assert!(w.needs_read("u1"));
        assert_eq!(w.playlist(), None);
        assert_eq!(live_start_option(6), "live_start_index=-6");
    }
}
