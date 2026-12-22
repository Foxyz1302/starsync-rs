// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/relay_pieces.rs
//! Segmented relay pieces: port of `packages/core/lib/src/relay_pieces.dart`.
//!
//! Pieces tracks: a segmented stream (an HLS media playlist, or yt-dlp's
//! DASH fragments) relayed piece by piece. A piece is one upstream GET
//! served whole: a segment, an init section (`EXT-X-MAP`) or an AES-128
//! key. The fetcher (the source member, or the server for a link it reads
//! itself) parses the upstream playlist into a [`RelayPieceList`] (no
//! URLs); the server turns that into the VOD media playlist viewers open,
//! whose entries are its own `p/<i>` piece URLs (see
//! [`RelayPieceList::playlist`]).
//!
//! # Sibling-module assumptions
//!
//! `relay.rs` was still a stub when this module was written. The two
//! network helpers here use this assumed API; if the `relay.rs` port names
//! or shapes them differently, reconcile there or at these call sites:
//!
//! - `crate::relay::UpstreamHttpException::new(status: u16, url: url::Url)`
//!   — an `Error`, shown as `upstream HTTP <status>`.
//! - `crate::relay::log_upstream_refusal(status: u16, url: &url::Url,
//!   what: &str, header_names: &[String])`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use futures_util::Stream;
use regex::Regex;
use serde_json::{Value, json};
use url::Url;

use crate::relay::{UpstreamHttpException, log_upstream_refusal};

/// The text for DRM-protected media.
pub const DRM_TEXT: &str = "This video is DRM-protected; it can't be relayed.";

/// The text for a live stream.
pub const LIVE_STREAM_TEXT: &str =
    "Live streams can't be passed on. Choose 'Everyone fetches it' instead.";

/// Why a segmented stream cannot be relayed (DRM, live, a master playlist,
/// ...). The [`RelayPiecesException::message`] is the user-facing text.
#[derive(Debug, Clone, PartialEq)]
pub struct RelayPiecesException {
    pub message: String,
}

impl RelayPiecesException {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RelayPiecesException {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for RelayPiecesException {}

/// The role of a piece in a [`RelayPieceList`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayPieceRole {
    /// A media segment (`EXTINF` + URL line).
    Segment,
    /// An init section (`EXT-X-MAP`).
    Init,
    /// An AES-128 key (`EXT-X-KEY`).
    Key,
}

impl RelayPieceRole {
    fn name(self) -> &'static str {
        match self {
            Self::Segment => "segment",
            Self::Init => "init",
            Self::Key => "key",
        }
    }
}

/// The payload of a segment [`RelayPiece`]: its duration `d` (seconds), the
/// init piece [`SegmentPiece::map`] and AES-128 key piece
/// [`SegmentPiece::key`] (with an explicit [`SegmentPiece::iv`]) that apply
/// to it, and [`SegmentPiece::disc`] when an `EXT-X-DISCONTINUITY` precedes
/// it.
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentPiece {
    pub d: f64,
    pub map: Option<usize>,
    pub key: Option<usize>,
    pub iv: Option<String>,
    pub disc: bool,
}

/// One piece of a [`RelayPieceList`]: an init section, an AES-128 key, or a
/// segment (see [`SegmentPiece`]).
#[derive(Debug, Clone, PartialEq)]
pub enum RelayPiece {
    /// An init section, fetched whole.
    Init,
    /// An AES-128 key, fetched whole.
    Key,
    /// A segment, with its init/key references and duration.
    Segment(SegmentPiece),
}

impl RelayPiece {
    /// A segment of [`SegmentPiece::d`] seconds that uses the given init
    /// (`map`) and key (`key`) pieces.
    pub fn segment(
        d: f64,
        map: Option<usize>,
        key: Option<usize>,
        iv: Option<String>,
        disc: bool,
    ) -> Self {
        Self::Segment(SegmentPiece {
            d,
            map,
            key,
            iv,
            disc,
        })
    }

    /// An init section (`EXT-X-MAP`).
    pub fn init() -> Self {
        Self::Init
    }

    /// An AES-128 key.
    pub fn key() -> Self {
        Self::Key
    }

    pub fn role(&self) -> RelayPieceRole {
        match self {
            Self::Init => RelayPieceRole::Init,
            Self::Key => RelayPieceRole::Key,
            Self::Segment(_) => RelayPieceRole::Segment,
        }
    }

    pub fn is_segment(&self) -> bool {
        matches!(self, Self::Segment(_))
    }

    /// The duration in seconds (0 for init and key pieces), like Dart's
    /// `p.d`.
    pub fn d(&self) -> f64 {
        match self {
            Self::Segment(s) => s.d,
            _ => 0.0,
        }
    }

    pub fn map(&self) -> Option<usize> {
        match self {
            Self::Segment(s) => s.map,
            _ => None,
        }
    }

    /// The AES-128 key piece index for a segment (Dart's `key` field; the
    /// `key()` constructor can't share the name in Rust).
    pub fn key_index(&self) -> Option<usize> {
        match self {
            Self::Segment(s) => s.key,
            _ => None,
        }
    }

    pub fn iv(&self) -> Option<&str> {
        match self {
            Self::Segment(s) => s.iv.as_deref(),
            _ => None,
        }
    }

    pub fn disc(&self) -> bool {
        match self {
            Self::Segment(s) => s.disc,
            _ => false,
        }
    }

    /// `{"init":true}`, `{"key":true}`, or `{"d":...,"map":...,"key":...,
    /// "iv":...,"disc":true}` — only present fields are set (see
    /// PROTOCOL.md "Relay").
    pub fn to_json(&self) -> Value {
        match self {
            Self::Init => json!({ "init": true }),
            Self::Key => json!({ "key": true }),
            Self::Segment(s) => {
                let mut m = serde_json::Map::new();
                m.insert("d".into(), json!(s.d));
                if let Some(map) = s.map {
                    m.insert("map".into(), json!(map));
                }
                if let Some(key) = s.key {
                    m.insert("key".into(), json!(key));
                }
                if let Some(iv) = &s.iv {
                    m.insert("iv".into(), json!(iv));
                }
                if s.disc {
                    m.insert("disc".into(), json!(true));
                }
                Value::Object(m)
            }
        }
    }
}

/// `0x`/`0X` + 1..=32 hex digits (Dart: `RegExp(r'^0[xX][0-9a-fA-F]{1,32}$')`).
fn is_iv(v: &str) -> bool {
    let b = v.as_bytes();
    if b.len() < 3 || b.len() > 34 || b[0] != b'0' || (b[1] != b'x' && b[1] != b'X') {
        return false;
    }
    b[2..].iter().all(u8::is_ascii_hexdigit)
}

/// The shape of a pieces track: what the server needs to serve it (no
/// upstream URLs). Sent in the relay channel's `info` (see PROTOCOL.md).
#[derive(Debug, Clone, PartialEq)]
pub struct RelayPieceList {
    pub pieces: Vec<RelayPiece>,
    /// `EXT-X-MEDIA-SEQUENCE` of the first segment (AES-128 without an
    /// explicit IV uses the segment's sequence number). Can be negative for
    /// an upstream HLS playlist, but the wire (`from_json`) refuses that.
    pub seq: i64,
}

impl RelayPieceList {
    /// The most pieces a track may have.
    pub const MAX_PIECES: usize = 200000;

    /// A list whose first segment is media sequence 0.
    pub fn new(pieces: Vec<RelayPiece>) -> Self {
        Self { pieces, seq: 0 }
    }

    /// A list whose first segment is media sequence `seq`.
    pub fn with_seq(pieces: Vec<RelayPiece>, seq: i64) -> Self {
        Self { pieces, seq }
    }

    pub fn len(&self) -> usize {
        self.pieces.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// The whole track's duration: the segments' durations summed (init and
    /// key pieces are 0).
    pub fn duration(&self) -> f64 {
        self.pieces.iter().map(RelayPiece::d).sum()
    }

    /// Same piece count and roles (a re-resolve or a reconnect of the same
    /// media).
    pub fn same_shape(&self, o: &RelayPieceList) -> bool {
        o.pieces.len() == self.pieces.len()
            && o.pieces
                .iter()
                .zip(&self.pieces)
                .all(|(a, b)| a.role() == b.role())
    }

    /// `{"seq":...,"pieces":[...]}` — `seq` only when not 0.
    pub fn to_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        if self.seq != 0 {
            m.insert("seq".into(), json!(self.seq));
        }
        m.insert(
            "pieces".into(),
            Value::Array(self.pieces.iter().map(RelayPiece::to_json).collect()),
        );
        Value::Object(m)
    }

    /// Parses and checks a track entry's `seq` / `pieces`; `None` when
    /// malformed (an index out of range or of the wrong role, a bad IV).
    pub fn from_json(j: &Value) -> Option<Self> {
        let obj = j.as_object()?;
        let raw = obj.get("pieces")?.as_array()?;
        let seq = match obj.get("seq") {
            None | Some(Value::Null) => 0,
            Some(v) => v.as_i64()?,
        };
        if raw.is_empty() || raw.len() > Self::MAX_PIECES || seq < 0 {
            return None;
        }
        let mut roles = Vec::with_capacity(raw.len());
        for e in raw {
            let e = e.as_object()?;
            roles.push(if e.get("init").and_then(Value::as_bool) == Some(true) {
                RelayPieceRole::Init
            } else if e.get("key").and_then(Value::as_bool) == Some(true) {
                RelayPieceRole::Key
            } else {
                RelayPieceRole::Segment
            });
        }
        let mut out = Vec::with_capacity(raw.len());
        for (i, e) in raw.iter().enumerate() {
            let e = e.as_object()?;
            match roles[i] {
                RelayPieceRole::Init => out.push(RelayPiece::init()),
                RelayPieceRole::Key => out.push(RelayPiece::key()),
                RelayPieceRole::Segment => {
                    let d = e.get("d").and_then(Value::as_f64)?;
                    if !d.is_finite() || d < 0.0 || d > 3600.0 {
                        return None;
                    }
                    let iv = match e.get("iv") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(s)) if is_iv(s) => Some(s.clone()),
                        _ => return None,
                    };
                    let map = ref_piece(e.get("map"), RelayPieceRole::Init, &roles)?;
                    let key = ref_piece(e.get("key"), RelayPieceRole::Key, &roles)?;
                    let disc = e.get("disc").and_then(Value::as_bool) == Some(true);
                    out.push(RelayPiece::segment(d, map, key, iv, disc));
                }
            }
        }
        if !out.iter().any(RelayPiece::is_segment) {
            return None;
        }
        Some(Self { pieces: out, seq })
    }

    /// The VOD media playlist viewers open: every entry is `p/<i>`
    /// (relative to the playlist's URL), init and key pieces included.
    pub fn playlist(&self) -> String {
        let mut max_d = 0.0f64;
        for p in &self.pieces {
            if p.is_segment() {
                max_d = max_d.max(p.d());
            }
        }
        let target = (max_d.ceil() as i64).max(1);
        let mut b = String::new();
        b.push_str("#EXTM3U\n");
        b.push_str("#EXT-X-VERSION:6\n");
        b.push_str(&format!("#EXT-X-TARGETDURATION:{target}\n"));
        b.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", self.seq));
        b.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
        let mut map: Option<usize> = None;
        let mut key: Option<usize> = None;
        let mut iv: Option<&str> = None;
        for (i, p) in self.pieces.iter().enumerate() {
            let RelayPiece::Segment(s) = p else {
                continue;
            };
            if s.disc {
                b.push_str("#EXT-X-DISCONTINUITY\n");
            }
            if s.map.is_some() && s.map != map {
                b.push_str(&format!("#EXT-X-MAP:URI=\"p/{}\"\n", s.map.unwrap()));
            }
            if s.key != key || s.iv.as_deref() != iv {
                match (&s.key, &s.iv) {
                    (None, _) => b.push_str("#EXT-X-KEY:METHOD=NONE\n"),
                    (Some(k), Some(v)) => {
                        b.push_str(&format!("#EXT-X-KEY:METHOD=AES-128,URI=\"p/{k}\",IV={v}\n"))
                    }
                    (Some(k), None) => {
                        b.push_str(&format!("#EXT-X-KEY:METHOD=AES-128,URI=\"p/{k}\"\n"))
                    }
                }
            }
            map = s.map;
            key = s.key;
            iv = s.iv.as_deref();
            b.push_str(&format!("#EXTINF:{:.6},\n", s.d));
            b.push_str(&format!("p/{i}\n"));
        }
        b.push_str("#EXT-X-ENDLIST\n");
        b
    }
}

/// A segment's `map` / `key` reference: absent stays absent; present, it
/// must name an existing piece of the wanted role (else the whole list is
/// malformed).
fn ref_piece(
    v: Option<&Value>,
    want: RelayPieceRole,
    roles: &[RelayPieceRole],
) -> Option<Option<usize>> {
    let Some(v) = v else {
        return Some(None);
    };
    if v.is_null() {
        return Some(None);
    }
    let at = v.as_u64()? as usize;
    if at >= roles.len() || roles[at] != want {
        return None;
    }
    Some(Some(at))
}

/// Where a fetcher reads piece `i`: one GET of [`PieceSource::url`], of
/// [`PieceSource::length`] bytes at [`PieceSource::offset`] when it is a
/// byte range of a bigger file.
#[derive(Debug, Clone, PartialEq)]
pub struct PieceSource {
    pub url: Url,
    pub offset: Option<u64>,
    pub length: Option<u64>,
}

/// A parsed upstream stream: the shape plus where each piece lives.
#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamPieces {
    pub list: RelayPieceList,
    pub sources: Vec<PieceSource>,
}

/// One yt-dlp DASH fragment (`http_dash_segments`): a first fragment
/// without a [`DashFragment::duration`] is the init section, every other
/// one a segment.
#[derive(Debug, Clone, PartialEq)]
pub struct DashFragment {
    pub url: Url,
    pub duration: Option<f64>,
}

/// Anything the network helpers can fail with: an
/// [`UpstreamHttpException`] for a non-2xx upstream answer (downcast to
/// inspect), a [`RelayPiecesException`] for a refused playlist, or a
/// network / decode error.
pub type PieceError = Box<dyn std::error::Error + Send + Sync>;

/// HLS attribute-list entries: `NAME=value` or `NAME="quoted"` (Dart:
/// `RegExp(r'([A-Z0-9-]+)=("[^"]*"|[^,]*)')`); later duplicates overwrite
/// earlier ones.
fn attrs(s: &str) -> HashMap<String, String> {
    static ATTRS_RE: OnceLock<Regex> = OnceLock::new();
    let re = ATTRS_RE.get_or_init(|| Regex::new(r#"([A-Z0-9-]+)=("[^"]*"|[^,]*)"#).unwrap());
    let mut out = HashMap::new();
    for c in re.captures_iter(s) {
        let name = c.get(1).unwrap().as_str();
        let mut v = c.get(2).unwrap().as_str();
        if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
            v = &v[1..v.len() - 1];
        }
        out.insert(name.to_owned(), v.to_owned());
    }
    out
}

/// `length` or `length@offset`; offset omitted: the end of the previous
/// range of the same URI.
fn parse_range(v: &str) -> Result<(u64, Option<u64>), RelayPiecesException> {
    let parts: Vec<&str> = v.split('@').collect();
    let len = parts[0].parse::<i64>().ok();
    let off = if parts.len() > 1 {
        parts[1].parse::<i64>().ok()
    } else {
        None
    };
    let bad_len = !matches!(len, Some(l) if l > 0);
    let bad_off = parts.len() > 1 && !matches!(off, Some(o) if o >= 0);
    if bad_len || bad_off {
        return Err(RelayPiecesException::new("bad byte range in the playlist"));
    }
    Ok((len.unwrap() as u64, off.map(|o| o as u64)))
}

/// The parser state of one HLS media playlist: the pieces and their
/// sources, the end of the last byte range of each URI, and the shared
/// init/key pieces by `"<role> <url> <offset> <length>"` (equal init
/// sections and keys are fetched, and served, once).
struct HlsParser<'a> {
    base: &'a Url,
    pieces: Vec<RelayPiece>,
    sources: Vec<PieceSource>,
    last_end: HashMap<String, u64>,
    shared: HashMap<String, usize>,
}

impl<'a> HlsParser<'a> {
    fn new(base: &'a Url) -> Self {
        Self {
            base,
            pieces: Vec::new(),
            sources: Vec::new(),
            last_end: HashMap::new(),
            shared: HashMap::new(),
        }
    }

    /// Registers a piece whose upstream read is one GET of `url`, of `len`
    /// bytes at `off` when it is a byte range of a bigger file. The offset
    /// defaults to the end of the previous range of the same URI. Returns
    /// the piece index.
    fn add(&mut self, piece: RelayPiece, url: Url, len: Option<u64>, off: Option<u64>) -> usize {
        let mut resolved = off;
        if let Some(len) = len {
            let at = off.unwrap_or_else(|| self.last_end.get(url.as_str()).copied().unwrap_or(0));
            self.last_end
                .insert(url.as_str().to_owned(), at.saturating_add(len));
            resolved = Some(at);
        }
        self.pieces.push(piece);
        self.sources.push(PieceSource {
            url,
            offset: if len.is_none() { None } else { resolved },
            length: len,
        });
        self.pieces.len() - 1
    }

    /// Registers (or finds) the shared init/key piece of `uri`, optionally
    /// a byte range. A non-http(s) URI is a DRM refusal, like Dart's
    /// `isScheme` check. An unresolvable URI refuses the playlist too (Dart
    /// throws a `FormatException` there; the refusal message folds into the
    /// nearest defined one).
    fn shared_piece(
        &mut self,
        piece: RelayPiece,
        uri: &str,
        range: Option<(u64, Option<u64>)>,
    ) -> Result<usize, RelayPiecesException> {
        let url = self
            .base
            .join(uri)
            .map_err(|_| RelayPiecesException::new(DRM_TEXT))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err(RelayPiecesException::new(DRM_TEXT));
        }
        let (len, off) = match range {
            Some((l, o)) => (Some(l), o),
            None => (None, None),
        };
        let k = format!(
            "{} {} {:?} {:?}",
            piece.role().name(),
            url.as_str(),
            off,
            len
        );
        if let Some(&at) = self.shared.get(&k) {
            return Ok(at);
        }
        let at = self.add(piece, url, len, off);
        self.shared.insert(k, at);
        Ok(at)
    }
}

/// An HLS media playlist at `base` as pieces: every segment, `EXT-X-MAP`
/// and AES-128 `EXT-X-KEY` becomes a piece; `EXT-X-BYTERANGE` (and a MAP's
/// `BYTERANGE`) is folded into the piece (the offset defaults to the end of
/// the previous range of the same URI). Fails with [`RelayPiecesException`]
/// for DRM (SAMPLE-AES, `skd:`, any non-identity key format), a live
/// playlist (no `EXT-X-ENDLIST`), a master playlist or no segments.
pub fn parse_hls_playlist(text: &str, base: &Url) -> Result<UpstreamPieces, RelayPiecesException> {
    // Dart's LineSplitter: `\r\n`, `\r` and `\n` all end a line.
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').map(str::trim).collect();
    if !lines.first().is_some_and(|l| l.starts_with("#EXTM3U")) {
        return Err(RelayPiecesException::new("not an HLS playlist"));
    }
    let mut parser = HlsParser::new(base);
    let mut seq: i64 = 0;
    let mut ended = false;
    let mut extinf: Option<f64> = None;
    let mut br_len: Option<u64> = None;
    let mut br_off: Option<u64> = None;
    let mut map: Option<usize> = None;
    let mut key: Option<usize> = None;
    let mut iv: Option<String> = None;
    let mut disc = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if !line.starts_with('#') {
            // Like above: an unresolvable URI folds into the http(s)
            // refusal instead of Dart's FormatException.
            let url = base.join(line).map_err(|_| {
                RelayPiecesException::new("the playlist has a segment that is not http(s)")
            })?;
            if url.scheme() != "http" && url.scheme() != "https" {
                return Err(RelayPiecesException::new(
                    "the playlist has a segment that is not http(s)",
                ));
            }
            parser.add(
                RelayPiece::segment(extinf.unwrap_or(0.0), map, key, iv.clone(), disc),
                url,
                br_len,
                br_off,
            );
            extinf = None;
            br_len = None;
            br_off = None;
            disc = false;
            continue;
        }
        let (tag, value) = match line.find(':') {
            Some(i) => (&line[..i], &line[i + 1..]),
            None => (line, ""),
        };
        match tag {
            "#EXT-X-STREAM-INF" => {
                return Err(RelayPiecesException::new(
                    "a master playlist, not a media playlist",
                ));
            }
            "#EXT-X-I-FRAMES-ONLY" => {
                return Err(RelayPiecesException::new("an I-frame playlist"));
            }
            "#EXT-X-SESSION-KEY" => {
                return Err(RelayPiecesException::new(DRM_TEXT));
            }
            "#EXT-X-MEDIA-SEQUENCE" => {
                seq = value.parse::<i64>().unwrap_or(0);
            }
            "#EXT-X-ENDLIST" => ended = true,
            "#EXT-X-DISCONTINUITY" => disc = true,
            "#EXTINF" => {
                extinf = value
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .parse::<f64>()
                    .ok();
            }
            "#EXT-X-BYTERANGE" => {
                let (len, off) = parse_range(value)?;
                br_len = Some(len);
                br_off = off;
            }
            "#EXT-X-MAP" => {
                let a = attrs(value);
                let uri = a
                    .get("URI")
                    .ok_or_else(|| RelayPiecesException::new("EXT-X-MAP without a URI"))?;
                let range = match a.get("BYTERANGE") {
                    Some(br) => Some(parse_range(br)?),
                    None => None,
                };
                map = Some(parser.shared_piece(RelayPiece::init(), uri, range)?);
            }
            "#EXT-X-KEY" => {
                let a = attrs(value);
                let method = match a.get("METHOD") {
                    Some(m) => m.to_uppercase(),
                    None => String::new(),
                };
                if method == "NONE" {
                    key = None;
                    iv = None;
                    continue;
                }
                let bad_format = match a.get("KEYFORMAT") {
                    Some(f) => f != "identity",
                    None => false,
                };
                let uri = match a.get("URI") {
                    Some(u) => u.as_str(),
                    None => "",
                };
                if method != "AES-128" || bad_format || uri.is_empty() {
                    return Err(RelayPiecesException::new(DRM_TEXT));
                }
                let v = a.get("IV");
                if let Some(v) = v {
                    if !is_iv(v) {
                        return Err(RelayPiecesException::new("bad IV in the playlist"));
                    }
                }
                key = Some(parser.shared_piece(RelayPiece::key(), uri, None)?);
                iv = v.cloned();
            }
            _ => {}
        }
    }
    if !ended {
        return Err(RelayPiecesException::new(LIVE_STREAM_TEXT));
    }
    if !parser.pieces.iter().any(RelayPiece::is_segment) {
        return Err(RelayPiecesException::new("the playlist has no segments"));
    }
    if parser.pieces.len() > RelayPieceList::MAX_PIECES {
        return Err(RelayPiecesException::new("the playlist is too long"));
    }
    Ok(UpstreamPieces {
        list: RelayPieceList::with_seq(parser.pieces, seq),
        sources: parser.sources,
    })
}

/// yt-dlp's DASH `fragments` (`http_dash_segments`) as pieces: a first
/// fragment without a duration is the init section, every other one a
/// segment (so no MPD parser of our own).
pub fn dash_pieces(fragments: &[DashFragment]) -> Result<UpstreamPieces, RelayPiecesException> {
    if fragments.is_empty() {
        return Err(RelayPiecesException::new("no fragments"));
    }
    let mut pieces = Vec::with_capacity(fragments.len());
    let mut sources = Vec::with_capacity(fragments.len());
    let mut map: Option<usize> = None;
    for (i, f) in fragments.iter().enumerate() {
        if i == 0 && f.duration.is_none() {
            map = Some(0);
            pieces.push(RelayPiece::init());
        } else {
            pieces.push(RelayPiece::segment(
                f.duration.unwrap_or(0.0),
                map,
                None,
                None,
                false,
            ));
        }
        sources.push(PieceSource {
            url: f.url.clone(),
            offset: None,
            length: None,
        });
    }
    if !pieces.iter().any(RelayPiece::is_segment) {
        return Err(RelayPiecesException::new("no fragments"));
    }
    Ok(UpstreamPieces {
        list: RelayPieceList::new(pieces),
        sources,
    })
}

/// Builds a request header map the way Dart's `req.headers.set` does: each
/// entry replaces the header of the same name; a malformed name or value
/// fails the request.
fn header_map(headers: &HashMap<String, String>) -> Result<reqwest::header::HeaderMap, PieceError> {
    let mut out = reqwest::header::HeaderMap::new();
    for (k, v) in headers {
        let name: reqwest::header::HeaderName = k
            .parse()
            .map_err(|_| PieceError::from(format!("invalid header name {k:?}")))?;
        let value = reqwest::header::HeaderValue::from_str(v)
            .map_err(|_| PieceError::from(format!("invalid header value for {k:?}")))?;
        out.insert(name, value);
    }
    Ok(out)
}

/// Fetches an HLS media playlist with `headers` and parses it
/// ([`parse_hls_playlist`]). Relative entries resolve against where the
/// playlist ended up (the final URL after redirects).
///
/// Timing: Dart bounds the response headers at 20 s and the body join at
/// 30 s; here the whole request is bounded at 30 s and connecting at 20 s.
pub async fn fetch_hls_playlist(
    client: &reqwest::Client,
    url: Url,
    headers: &HashMap<String, String>,
) -> Result<UpstreamPieces, PieceError> {
    let req = client
        .get(url.clone())
        .timeout(Duration::from_secs(30))
        .headers(header_map(headers)?);
    let res = req.send().await?;
    if res.status().as_u16() != 200 {
        let status = res.status().as_u16();
        let names: Vec<String> = headers.keys().cloned().collect();
        log_upstream_refusal(status, &url, "the playlist", &names);
        return Err(Box::new(UpstreamHttpException::new(status, url)));
    }
    let at = res.url().clone();
    let bytes = res.bytes().await?;
    let text = String::from_utf8(bytes.to_vec())?;
    Ok(parse_hls_playlist(&text, &at)?)
}

/// How [`read_piece`] cuts a piece out of a bigger answer: which bytes of
/// the first chunk to skip (a server ignoring Range sends the whole file)
/// and how many bytes are still wanted.
#[derive(Clone, Copy)]
struct PieceCut {
    skip: u64,
    left: u64,
}

enum PieceStart {
    /// No length: the whole body streams through.
    Raw(reqwest::Response),
    /// A byte range: cut the piece out of the body.
    Cut(reqwest::Response, PieceCut),
}

/// Each resolved track owns its request defaults. Parse lazily so
/// malformed DASH headers still fail on the first read, not at list time.
#[derive(Default)]
pub(crate) struct PieceHeaders {
    raw: HashMap<String, String>,
    parsed: OnceLock<Result<reqwest::header::HeaderMap, String>>,
}

impl PieceHeaders {
    pub(crate) fn new(raw: HashMap<String, String>) -> Self {
        Self { raw, parsed: OnceLock::new() }
    }

    fn defaults(&self) -> Result<&reqwest::header::HeaderMap, PieceError> {
        self.parsed
            .get_or_init(|| {
                let mut map = header_map(&self.raw).map_err(|e| e.to_string())?;
                map.insert(
                    reqwest::header::ACCEPT_ENCODING,
                    reqwest::header::HeaderValue::from_static("identity"),
                );
                Ok(map)
            })
            .as_ref()
            .map_err(|e| PieceError::from(e.clone()))
    }

    fn for_piece(&self, s: &PieceSource) -> Result<reqwest::header::HeaderMap, PieceError> {
        // reqwest owns each request's map; HeaderValues share their bytes.
        let mut hm = self.defaults()?.clone();
        if let Some(len) = s.length {
            let off = s.offset.unwrap_or(0);
            let value = format!("bytes={off}-{}", off.saturating_add(len).saturating_sub(1));
            hm.insert(
                reqwest::header::RANGE,
                reqwest::header::HeaderValue::from_str(&value)
                    .map_err(|_| PieceError::from("invalid Range header".to_owned()))?,
            );
        }
        Ok(hm)
    }
}

async fn start_piece_read(
    client: &reqwest::Client,
    s: &PieceSource,
    headers: &PieceHeaders,
) -> Result<PieceStart, PieceError> {
    let hm = headers.for_piece(s)?;
    let res = client.get(s.url.clone()).headers(hm).send().await?;
    let status = res.status().as_u16();
    if status != 200 && status != 206 {
        let names: Vec<String> = headers.raw.keys().cloned().collect();
        log_upstream_refusal(status, &s.url, "a piece", &names);
        return Err(Box::new(UpstreamHttpException::new(status, s.url.clone())));
    }
    match s.length {
        None => Ok(PieceStart::Raw(res)),
        Some(len) => Ok(PieceStart::Cut(
            res,
            PieceCut {
                skip: if status == 200 {
                    s.offset.unwrap_or(0)
                } else {
                    0
                },
                left: len,
            },
        )),
    }
}

/// Reads one piece: a GET of its URL (with its byte range), whole. Cold
/// like Dart's `async*`: nothing happens until the stream is polled; a
/// refusal surfaces as the first stream item. The arguments are owned (all
/// cheap to clone), so the returned stream is `&'static`-independent.
///
/// Timing: Dart bounds connecting and the response headers at 20 s; here
/// connecting is bounded at 20 s and the piece body is unbounded (a slow
/// piece may take longer than that).
pub fn read_piece(
    client: reqwest::Client,
    source: PieceSource,
    headers: HashMap<String, String>,
) -> impl Stream<Item = Result<Bytes, PieceError>> {
    read_prepared_piece(client, source, Arc::new(PieceHeaders::new(headers)))
}

pub(crate) fn read_prepared_piece(
    client: reqwest::Client,
    source: PieceSource,
    headers: Arc<PieceHeaders>,
) -> impl Stream<Item = Result<Bytes, PieceError>> {
    futures_util::stream::unfold(
        (client, source, headers, PiecePhase::Begin),
        |(client, source, headers, mut phase)| async move {
            loop {
                match phase {
                    PiecePhase::Begin => match start_piece_read(&client, &source, &headers).await {
                        Ok(PieceStart::Raw(res)) => {
                            phase = PiecePhase::Body { res, cut: None };
                        }
                        Ok(PieceStart::Cut(res, cut)) => {
                            phase = PiecePhase::Body {
                                res,
                                cut: Some(cut),
                            };
                        }
                        Err(e) => {
                            return Some((Err(e), (client, source, headers, PiecePhase::Done)));
                        }
                    },
                    PiecePhase::Body { mut res, cut } => {
                        let c = match res.chunk().await {
                            Err(e) => {
                                let err: PieceError = Box::new(e);
                                return Some((
                                    Err(err),
                                    (client, source, headers, PiecePhase::Done),
                                ));
                            }
                            Ok(None) => {
                                if cut.as_ref().is_some_and(|cut| cut.left > 0) {
                                    return Some((
                                        Err(PieceError::from("upstream ended early")),
                                        (client, source, headers, PiecePhase::Done),
                                    ));
                                }
                                return None;
                            }
                            Ok(Some(c)) => c,
                        };
                        let Some(mut cut) = cut else {
                            return Some((
                                Ok(c),
                                (client, source, headers, PiecePhase::Body { res, cut: None }),
                            ));
                        };
                        let mut from = 0usize;
                        if cut.skip > 0 {
                            from = cut.skip.min(c.len() as u64) as usize;
                            cut.skip -= from as u64;
                        }
                        let take = ((c.len() - from) as u64).min(cut.left) as usize;
                        cut.left -= take as u64;
                        if take == 0 {
                            phase = PiecePhase::Body {
                                res,
                                cut: Some(cut),
                            };
                            continue;
                        }
                        let out = c.slice(from..from + take);
                        if cut.left == 0 {
                            return Some((Ok(out), (client, source, headers, PiecePhase::Done)));
                        }
                        return Some((
                            Ok(out),
                            (
                                client,
                                source,
                                headers,
                                PiecePhase::Body {
                                    res,
                                    cut: Some(cut),
                                },
                            ),
                        ));
                    }
                    PiecePhase::Done => return None,
                }
            }
        },
    )
}

/// The polling states of [`read_piece`].
enum PiecePhase {
    /// Send the request, check the answer.
    Begin,
    /// Stream (and maybe cut) the body.
    Body {
        res: reqwest::Response,
        cut: Option<PieceCut>,
    },
    /// A refusal or error already surfaced; the stream is over.
    Done,
}

#[cfg(test)]
mod piece_header_tests {
    use super::*;

    #[test]
    fn piece_headers_share_defaults_without_leaking_ranges() {
        let headers = PieceHeaders::new(HashMap::from([
            ("Cookie".into(), "session=fixture".into()),
            ("Accept-Encoding".into(), "gzip".into()),
        ]));
        let mut source = PieceSource {
            url: Url::parse("https://example.invalid/segment").unwrap(),
            offset: Some(11),
            length: Some(7),
        };
        let defaults = headers.defaults().unwrap();
        let first = headers.for_piece(&source).unwrap();
        assert_eq!(first["range"], "bytes=11-17");
        source.length = None;
        let next = headers.for_piece(&source).unwrap();
        assert!(std::ptr::eq(defaults, headers.defaults().unwrap()));
        assert!(!next.contains_key("range"));
        assert_eq!(next["cookie"], "session=fixture");
        assert_eq!(next["accept-encoding"], "identity");
    }

    #[test]
    fn invalid_piece_headers_fail_lazily_without_exposing_values() {
        let headers = PieceHeaders::new(HashMap::from([("Cookie".into(), "secret\n".into())]));
        assert!(headers.parsed.get().is_none());
        assert!(!headers.defaults().unwrap_err().to_string().contains("secret"));
        assert!(headers.parsed.get().unwrap().is_err());
    }
}
