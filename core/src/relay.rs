//! The URLs a viewer opens on its server: the hosted file (`/m/…`), the
//! Jellyfin relay (`/j/…`) and a member/server relay (`/r/…`, one file,
//! tracks, or a pieces playlist). Pure string builders, a port of Dart
//! `relayViewerUrl`/`relayUrlName`/`mpvEdl` (relay.dart:41-62),
//! `ServerAddress.fileUrl`/`relayUrl` (media_plan.dart:48-55) and
//! `relayUrlFor` (session_media.dart:176-177) — the server builds the
//! same shapes for `welcome.mediaUrl`/`relayUrl` (sync_server.dart:144-148).
//!
//! The session id segment is always [`DEFAULT_SID`]: the server's hub
//! creates its session as `sessions.getOrCreate('default', …)`
//! (server_hub.dart:426) and every client builder hardcodes it; the sid
//! is still a parameter here so fixtures mirroring other sessions work.
//!
//! Host bracketing differs from Dart (which interpolates the dialled
//! host raw, media_plan.dart:49): a bare IPv6 host is bracketed so the
//! URL parses at all. A host already bracketed stays as written.

use serde_json::{Map as JsonMap, Value};

use crate::constants::CloseCodes;
use crate::protocol::{MediaRelay, RelayTrackSpec};
use crate::yt_dlp::mpv_edl;

/// The one server session id clients use (see the module docs).
pub const DEFAULT_SID: &str = "default";

/// Dart `Uri.encodeComponent`: alphanumerics and `-_.!~*'()` pass
/// through, every other UTF-8 byte becomes `%XX` with upper-case hex
/// (a space is `%20`, never `+` — unlike the invite links'
/// `encodeQueryComponent`, core `invite.rs`, whose safe set is only
/// `-_.~` and which writes `+` for a space).
pub fn encode_component(input: &str) -> String {
    let mut output = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'
            | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                output.push(byte as char)
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

/// The `<name>` segment of a `/r/…` URL: slashes and backslashes become
/// `_` first (a page title can hold a URL, and an encoded slash still
/// splits the server's path), then component-encoded. The server
/// ignores the segment (relay.dart:41-44).
pub fn relay_url_name(name: &str) -> String {
    encode_component(&name.replace(['/', '\\'], "_"))
}

/// `host:port` for a URL authority, bracketing a bare IPv6 host.
pub fn authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// This viewer's `/m/…` URL of the hosted file [name]
/// (`http://<host>:<port>/m/<sid>/<token>/<name>`; the name is
/// component-encoded as-is — `%2F` stays inside the one segment the
/// hosted-file route reads, media_endpoint.dart:176).
pub fn hosted_file_url(host: &str, port: u16, sid: &str, token: &str, name: &str) -> String {
    format!(
        "http://{}/m/{}/{}/{}",
        authority(host, port),
        sid,
        token,
        encode_component(name)
    )
}

/// This member's `/j/…` URL of Jellyfin item [item_id] through the
/// server's own Jellyfin login (session_media.dart:176-177).
pub fn jellyfin_relay_url(host: &str, port: u16, sid: &str, token: &str, item_id: &str) -> String {
    format!(
        "http://{}/j/{}/{}/{}",
        authority(host, port),
        sid,
        token,
        encode_component(item_id)
    )
}

/// One track's `/r/…` URL under [base] (`http://<host>/r/<sid>/<token>/<key>`):
/// `<base>/<i>/<name>`, a pieces track's playlist `<base>/<i>/<name>.m3u8`
/// (relay.dart:54).
fn track_url(base: &str, name: &str, track_index: usize, pieces: bool) -> String {
    let n = relay_url_name(name);
    if pieces {
        format!("{base}/{track_index}/{n}.m3u8")
    } else {
        format!("{base}/{track_index}/{n}")
    }
}

/// Track `track_index` of a relayed media (see [`relay_url`]): its byte
/// stream URL, or its `.m3u8` playlist URL when [pieces].
pub fn relay_track_url(
    host: &str,
    port: u16,
    sid: &str,
    token: &str,
    key: &str,
    name: &str,
    track_index: usize,
    pieces: bool,
) -> String {
    let base = format!(
        "http://{}/r/{}/{}/{key}",
        authority(host, port),
        sid,
        token
    );
    track_url(&base, name, track_index, pieces)
}

/// What a viewer opens for relayed media at [base]
/// (`http://<host>/r/<sid>/<token>/<key>`): `<base>/<name>` for one file;
/// with [tracks], each track's URL (`<base>/<i>/<name>`, a pieces
/// track's `<base>/<i>/<name>.m3u8`); one track as-is, several as one
/// mpv EDL (relay.dart:46-56).
///
/// The EDL framing is Dart's and needs no track sizes: `mpvEdl`
/// (relay.dart:61-62, core `yt_dlp::mpv_edl`) frames each URL by the
/// URL's own byte length (`%<len>%<url>`), which is what makes `;` and
/// `,` inside a URL safe for mpv.
pub fn relay_viewer_url(base: &str, name: &str, tracks: &[RelayTrackSpec]) -> String {
    if tracks.is_empty() {
        return format!("{base}/{}", relay_url_name(name));
    }
    let urls: Vec<String> = tracks
        .iter()
        .enumerate()
        .map(|(i, track)| track_url(base, name, i, track.pieces))
        .collect();
    if urls.len() == 1 {
        urls.into_iter().next().expect("one track")
    } else {
        mpv_edl(&urls)
    }
}

/// This viewer's `/r/…` URL of the relayed media [name] under [key] (the
/// media id, or the queue id of a warm relay since promoted), with
/// [tracks] played together (media_plan.dart:54-55).
pub fn relay_url(
    host: &str,
    port: u16,
    sid: &str,
    token: &str,
    key: &str,
    name: &str,
    tracks: &[RelayTrackSpec],
) -> String {
    let base = format!(
        "http://{}/r/{}/{}/{key}",
        authority(host, port),
        sid,
        token
    );
    relay_viewer_url(&base, name, tracks)
}

// ---------------------------------------------------------------------------
// The source channel (`ws://<host>/r/<sid>/<token>/source`): this member
// serving its media's bytes to the server's buffer. Frames mirror Dart
// `RelaySource` (relay.dart:20-31, 336-560) and the server's expectations
// (`relay_routes.dart` `_infoTracks` :357-377, `_matches` :148-154,
// close codes 4001/4002/4003, `relayStopCodes` relay.dart:343):
//
//   source -> server  {"t":"info","size":N}                 one track
//                     {"t":"info","tracks":[{"kind":"video","size":N},...]}
//                     binary [u32 BE pull id][bytes]        in order per pull
//                     {"t":"end","id":1} / {"t":"fail","id":1,"reason":"..."}
//   server -> source  {"t":"pull","id":1,"track":0,"start":0,"end":N}
//                                                         bytes start..end
//                       {"t":"pull","id":2,"track":0,"piece":17}
//                     {"t":"ack","id":1,"n":65536}          n bytes arrived
//                     {"t":"cancel","id":1}                 stop this pull
//
// The `info` also carries the optional `name` and `duration` (Dart
// `RelaySource.start`, relay.dart:399-404: name only when non-empty,
// duration only when > 0 and finite) so the server recognises a re-dial
// after a drop — with the identical `info` — as the same media.
// A piece track describes media structure only. Upstream locations stay local.

/// Close codes after which a source stops for good (Dart
/// `relayStopCodes`, relay.dart:343): not the source (4001), another
/// media than the relay's (4002), replaced by a newer channel (4003).
pub const RELAY_STOP_CODES: [i64; 3] = [
    CloseCodes::RELAY_NOT_SOURCE,
    CloseCodes::RELAY_OTHER_MEDIA,
    CloseCodes::RELAY_REPLACED,
];

/// Whether [code] ends a source for good instead of a reconnect
/// (relay.dart:427-432).
pub fn is_relay_stop_code(code: i64) -> bool {
    RELAY_STOP_CODES.contains(&code)
}

/// One track as a source describes it in `info` (relay_routes.dart
/// `_TrackInfo` / `_infoTracks`): its `kind` (`"video"`/`"audio"`, empty
/// for the single-file form) and either byte size or VOD piece metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceTrackInfo {
    pub pieces: Option<crate::relay_pieces::RelayPieceList>,
    pub kind: String,
    pub size: u64,
}

impl SourceTrackInfo {
    pub fn new(kind: &str, size: u64) -> Self {
        Self {
            kind: kind.to_owned(),
            pieces: None,
            size,
        }
    }
}

/// A source's `info` frame: its tracks plus the optional `name` /
/// `duration` (seconds; 0 = unknown). One track goes out in the single
/// form `{"t":"info","size":N}` (relay.dart:401).
#[derive(Debug, Clone, PartialEq)]
pub struct SourceInfo {
    pub tracks: Vec<SourceTrackInfo>,
    pub name: String,
    pub duration: f64,
}

impl SourceInfo {
    /// One file of [size] bytes.
    pub fn single(size: u64, name: &str, duration: f64) -> Self {
        Self {
            tracks: vec![SourceTrackInfo::new("", size)],
            name: name.to_owned(),
            duration,
        }
    }

    /// Several tracks ([SourceTrackInfo] each with a `video`/`audio`
    /// kind and size).
    pub fn tracks(tracks: Vec<SourceTrackInfo>, name: &str, duration: f64) -> Self {
        Self {
            tracks,
            name: name.to_owned(),
            duration,
        }
    }

    /// The server's `_infoTracks` rules (relay_routes.dart:357-377):
    /// every byte size > 0; the tracks form holds 1..=[`MediaRelay::MAX_TRACKS`]
    /// entries whose kinds are `video`/`audio`. The single form carries
    /// no kind. Piece lists always use the tracks form.
    pub fn validate(&self) -> Result<(), String> {
        if self.tracks.is_empty() {
            return Err("info names no tracks".to_owned());
        }
        if self.tracks.iter().any(|t| t.size == 0 && t.pieces.is_none()) {
            return Err("info track size must be > 0".to_owned());
        }
        if self.tracks.len() == 1 && self.tracks[0].pieces.is_none() {
            return Ok(());
        }
        for track in &self.tracks {
            if let Some(list) = &track.pieces {
                if track.size != 0 || !list.valid_for_wire() {
                    return Err("invalid piece list".into());
                }
            }
        }
        if self.tracks.len() > MediaRelay::MAX_TRACKS {
            return Err("info has too many tracks".to_owned());
        }
        if self.tracks.iter().any(|t| !MediaRelay::TRACK_KINDS.contains(&t.kind.as_str())) {
            return Err("info track kind must be video or audio".to_owned());
        }
        Ok(())
    }

    /// The `info` frame as JSON (relay.dart:399-404; `name`/`duration`
    /// only when Dart would send them).
    pub fn to_frame_json(&self) -> Result<Value, String> {
        self.validate()?;
        let mut map = JsonMap::new();
        map.insert("t".to_owned(), Value::String("info".to_owned()));
        if self.tracks.len() == 1 && self.tracks[0].pieces.is_none() {
            map.insert("size".to_owned(), Value::from(self.tracks[0].size));
        } else {
            let tracks: Vec<Value> = self
                .tracks
                .iter()
                .map(|t| {
                    let mut m = JsonMap::new();
                    m.insert("kind".to_owned(), Value::String(t.kind.clone()));
                    if let Some(list) = &t.pieces {
                        m.insert("as".into(), Value::from("pieces"));
                        if let Value::Object(fields) = list.to_json() {
                            m.extend(fields);
                        }
                    } else {
                        m.insert("size".to_owned(), Value::from(t.size));
                    }
                    Value::Object(m)
                })
                .collect();
            map.insert("tracks".to_owned(), Value::Array(tracks));
        }
        if !self.name.is_empty() {
            map.insert("name".to_owned(), Value::String(self.name.clone()));
        }
        if self.duration > 0.0 && self.duration.is_finite() {
            map.insert(
                "duration".to_owned(),
                serde_json::Number::from_f64(self.duration)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
            );
        }
        Ok(Value::Object(map))
    }

    /// The `info` frame as wire text.
    pub fn to_json_text(&self) -> Result<String, String> {
        let value = self.to_frame_json()?;
        serde_json::to_string(&value).map_err(|e| e.to_string())
    }

    /// Parses an `info` frame the server's way (`_infoTracks` +
    /// `_sourceInfo`, relay_routes.dart:345-377): `size` > 0 for the
    /// single form, else `tracks[]` with valid kinds and sizes > 0;
    /// `name` a string, `duration` a finite positive number, else
    /// dropped. `None` when malformed.
    pub fn from_frame_json(map: &JsonMap<String, Value>) -> Option<SourceInfo> {
        if map.get("t").and_then(Value::as_str) != Some("info") {
            return None;
        }
        let tracks = if let Some(size) = map.get("size").and_then(Value::as_u64) {
            if size == 0 {
                return None;
            }
            vec![SourceTrackInfo::new("", size)]
        } else {
            let list = map.get("tracks")?.as_array()?;
            if list.is_empty() || list.len() > MediaRelay::MAX_TRACKS {
                return None;
            }
            let mut out = Vec::with_capacity(list.len());
            for entry in list {
                let m = entry.as_object()?;
                let kind = m.get("kind").and_then(Value::as_str)?;
                if !MediaRelay::TRACK_KINDS.contains(&kind) {
                    return None;
                }
                if m.get("as").and_then(Value::as_str) == Some("pieces") {
                    out.push(SourceTrackInfo {
                        kind: kind.into(), size: 0,
                        pieces: Some(crate::relay_pieces::RelayPieceList::from_json(entry)?),
                    });
                    continue;
                }
                if m.get("as").is_some() && m.get("as") != Some(&Value::String("bytes".to_owned())) {
                    return None;
                }
                let size = m.get("size")?.as_u64()?;
                if size == 0 {
                    return None;
                }
                out.push(SourceTrackInfo::new(kind, size));
            }
            out
        };
        let info = SourceInfo {
            tracks,
            name: map
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            duration: map
                .get("duration")
                .and_then(Value::as_f64)
                .filter(|d| *d > 0.0 && d.is_finite())
                .unwrap_or(0.0),
        };
        // The parser above already checked sizes, kinds, counts and piece lists.
        Some(info)
    }

    /// Whether these tracks are the ones a swap named (`_matches`,
    /// relay_routes.dart:148-154, including pieces): the buffer count
    /// the swap's `tracks` imply (one for a single file) and matching
    /// byte or piece buffers at each index. A mismatch is why the server closes a
    /// source with 4001 — the `info` must match the swap.
    pub fn matches_swap_tracks(&self, swap_tracks: &[RelayTrackSpec]) -> bool {
        let buffers = if MediaRelay::valid_tracks(swap_tracks) {
            swap_tracks.len()
        } else {
            1
        };
        self.tracks.len() == buffers && self.tracks.iter().enumerate().all(|(i, track)| {
            track.pieces.is_some() == swap_tracks.get(i).is_some_and(|t| t.pieces)
        })
    }

    /// The swap `tracks` these infos imply (relay_routes.dart
    /// `_specsOf` :141-144, byte tracks): empty for one file.
    pub fn swap_track_specs(&self) -> Vec<RelayTrackSpec> {
        if self.tracks.len() == 1 && self.tracks[0].pieces.is_none() {
            return Vec::new();
        }
        self.tracks
            .iter()
            .map(|t| RelayTrackSpec::new(if t.kind == "audio" { "audio" } else { "video" }, t.pieces.is_some()))
            .collect()
    }
}

/// One text frame of the source channel (relay.dart:20-31). `Info` is
/// what this client sends; `Pull`/`Ack`/`Cancel` come from the server;
/// `End`/`Fail` close a pull.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceFrame {
    Info(SourceInfo),
    /// Bytes `start..=end` of `track`, or one whole `piece` of it
    /// when present.
    Pull {
        id: u32,
        track: usize,
        start: u64,
        end: u64,
        piece: Option<i64>,
    },
    /// `n` bytes of pull `id` arrived at the server (flow control).
    Ack { id: u32, n: u64 },
    /// Stop serving pull `id`.
    Cancel { id: u32 },
    /// Pull `id` complete.
    End { id: u32 },
    /// Pull `id` cannot be read, with the reason in plain words.
    Fail { id: u32, reason: String },
}

fn frame_id(map: &JsonMap<String, Value>) -> Option<u32> {
    // Dart reads `j['id'] is int`; ids are the server's counter (≥ 1).
    map.get("id").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
}

/// Parses one source-channel text frame as Dart's `_onText` does
/// (relay.dart:458-495): unparseable frames, a missing/non-integer
/// `id`, an out-of-range `track`, or a malformed range read as `None`
/// and are ignored. Byte-range validation against a track's size is
/// the serving side's, not the parser's.
pub fn parse_source_frame(text: &str) -> Option<SourceFrame> {
    let value: Value = serde_json::from_str(text).ok()?;
    let map = value.as_object()?;
    let id = frame_id(map);
    match map.get("t").and_then(Value::as_str)? {
        "info" => SourceInfo::from_frame_json(map).map(SourceFrame::Info),
        "pull" => {
            let id = id?;
            let track = match map.get("track") {
                None | Some(Value::Null) => 0usize,
                Some(v) => usize::try_from(v.as_u64()?).ok()?,
            };
            let piece = match map.get("piece") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_i64()?),
            };
            if piece.is_some() {
                let piece = piece.unwrap();
                if piece < 0 {
                    return None;
                }
                return Some(SourceFrame::Pull {
                    id,
                    track,
                    start: 0,
                    end: 0,
                    piece: Some(piece),
                });
            }
            let start = map.get("start")?.as_u64()?;
            let end = map.get("end")?.as_u64()?;
            if end < start {
                return None;
            }
            Some(SourceFrame::Pull {
                id,
                track,
                start,
                end,
                piece: None,
            })
        }
        "ack" => {
            let id = id?;
            let n = map.get("n")?.as_u64()?;
            Some(SourceFrame::Ack { id, n })
        }
        "cancel" => Some(SourceFrame::Cancel { id: id? }),
        "end" => Some(SourceFrame::End { id: id? }),
        "fail" => Some(SourceFrame::Fail {
            id: id?,
            reason: map
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }),
        _ => None,
    }
}

/// The wire JSON of [frame] (pulls are built by the server; a `Pull`
/// built here is for tests/tools). `Err` when an `Info` is invalid.
pub fn source_frame_json(frame: &SourceFrame) -> Result<Value, String> {
    let mut map = JsonMap::new();
    let put_id = |map: &mut JsonMap<String, Value>, id: u32| {
        map.insert("id".to_owned(), Value::from(id));
    };
    match frame {
        SourceFrame::Info(info) => return info.to_frame_json(),
        SourceFrame::Pull {
            id,
            track,
            start,
            end,
            piece,
        } => {
            map.insert("t".to_owned(), Value::String("pull".to_owned()));
            put_id(&mut map, *id);
            if *track != 0 || piece.is_some() {
                map.insert("track".to_owned(), Value::from(*track as u64));
            }
            match piece {
                Some(piece) => {
                    map.insert("piece".to_owned(), Value::from(*piece));
                }
                None => {
                    map.insert("start".to_owned(), Value::from(*start));
                    map.insert("end".to_owned(), Value::from(*end));
                }
            }
        }
        SourceFrame::Ack { id, n } => {
            map.insert("t".to_owned(), Value::String("ack".to_owned()));
            put_id(&mut map, *id);
            map.insert("n".to_owned(), Value::from(*n));
        }
        SourceFrame::Cancel { id } => {
            map.insert("t".to_owned(), Value::String("cancel".to_owned()));
            put_id(&mut map, *id);
        }
        SourceFrame::End { id } => {
            map.insert("t".to_owned(), Value::String("end".to_owned()));
            put_id(&mut map, *id);
        }
        SourceFrame::Fail { id, reason } => {
            map.insert("t".to_owned(), Value::String("fail".to_owned()));
            put_id(&mut map, *id);
            map.insert("reason".to_owned(), Value::String(reason.clone()));
        }
    }
    Ok(Value::Object(map))
}

/// [frame] as wire text.
pub fn source_frame_text(frame: &SourceFrame) -> Result<String, String> {
    serde_json::to_string(&source_frame_json(frame)?).map_err(|e| e.to_string())
}

/// One binary relay frame: 4-byte big-endian pull id, then payload
/// (Dart `encodeRelayFrame`, relay.dart:65-70).
pub fn encode_binary_frame(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Splits one binary relay frame (Dart `decodeRelayFrame`,
/// relay.dart:72-75): the pull id and the payload view.
pub fn decode_binary_frame(frame: &[u8]) -> Result<(u32, &[u8]), String> {
    if frame.len() < 4 {
        return Err("short relay frame".to_owned());
    }
    let id = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
    Ok((id, &frame[4..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::RelayTrackSpec;
    use serde_json::json;

    const HOST: &str = "srv.example";
    const PORT: u16 = 8080;
    const SID: &str = DEFAULT_SID;
    const TOK: &str = "tok1";

    fn video() -> RelayTrackSpec {
        RelayTrackSpec::new("video", false)
    }

    fn audio() -> RelayTrackSpec {
        RelayTrackSpec::new("audio", false)
    }

    fn pieces() -> RelayTrackSpec {
        RelayTrackSpec::new("video", true)
    }

    #[test]
    fn encode_component_mirrors_dart_uri_encode_component() {
        // Verified against Dart `Uri.encodeComponent` (dart:core): the
        // safe set is alphanumerics plus -_.!~*'(), space is %20.
        assert_eq!(
            encode_component("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.!~*'()"),
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.!~*'()"
        );
        assert_eq!(
            encode_component("Ep 06: a/b\\c?d&e=f+g%h#i@j[k]"),
            "Ep%2006%3A%20a%2Fb%5Cc%3Fd%26e%3Df%2Bg%25h%23i%40j%5Bk%5D"
        );
        assert_eq!(encode_component("café 日本"), "caf%C3%A9%20%E6%97%A5%E6%9C%AC");
        assert_eq!(encode_component(""), "");
        // …unlike the invite query encoding (no `!~*'()` pass-through,
        // space as `+`): pinned here so the two never drift together.
        assert_eq!(encode_component("a b'c"), "a%20b'c");
    }

    #[test]
    fn hosted_file_url_shape_and_default_sid() {
        // Dart media_plan.dart:49 / media_plan_test.dart:53.
        assert_eq!(DEFAULT_SID, "default");
        assert_eq!(
            hosted_file_url("h", 9, SID, "TOK", "Ep 1.mkv"),
            "http://h:9/m/default/TOK/Ep%201.mkv"
        );
        assert_eq!(
            hosted_file_url(HOST, PORT, SID, TOK, "Ep 06.mkv"),
            "http://srv.example:8080/m/default/tok1/Ep%2006.mkv"
        );
        // A slash in the hosted name percent-encodes in place (no `_`
        // substitution on /m/ — that is relay-only).
        assert_eq!(
            hosted_file_url(HOST, PORT, SID, TOK, "a/b.mkv"),
            "http://srv.example:8080/m/default/tok1/a%2Fb.mkv"
        );
    }

    #[test]
    fn jellyfin_relay_url_shape() {
        // Dart session_media.dart:176-177, media_plan_test.dart:94.
        assert_eq!(
            jellyfin_relay_url("h", 9, SID, "TOK", "I1"),
            "http://h:9/j/default/TOK/I1"
        );
        assert_eq!(
            jellyfin_relay_url(HOST, PORT, SID, TOK, "a b"),
            "http://srv.example:8080/j/default/tok1/a%20b"
        );
    }

    #[test]
    fn relay_single_track_and_key_shapes() {
        // Dart media_plan_test.dart:63,78 (media id / queue id keys).
        assert_eq!(
            relay_url("h", 9, SID, "TOK", "7", "f.mkv", &[]),
            "http://h:9/r/default/TOK/7/f.mkv"
        );
        assert_eq!(
            relay_url("h", 9, SID, "TOK", "q3", "p", &[]),
            "http://h:9/r/default/TOK/q3/p"
        );
        assert_eq!(
            relay_track_url("h", 9, SID, "TOK", "7", "f.mkv", 0, false),
            "http://h:9/r/default/TOK/7/0/f.mkv"
        );
    }

    #[test]
    fn relay_name_sanitizes_slashes_then_encodes() {
        // relay.dart:44: [/\\] -> _ first, then encodeComponent.
        assert_eq!(relay_url_name("a/b"), "a_b");
        assert_eq!(relay_url_name("a\\b"), "a_b");
        assert_eq!(relay_url_name("http://x/y?z=1"), "http%3A__x_y%3Fz%3D1");
        assert_eq!(
            relay_url(HOST, PORT, SID, TOK, "7", "My Page/Ep 1.mkv", &[]),
            "http://srv.example:8080/r/default/tok1/7/My%20Page_Ep%201.mkv"
        );
    }

    #[test]
    fn source_info_checks_local_piece_fields_without_round_tripping() {
        use crate::relay_pieces::{RelayPiece, RelayPieceList};
        let check = |d, map, key, iv: Option<&str>, seq| {
            let mut list = RelayPieceList::new(vec![
                RelayPiece::segment(d, map, key, iv.map(str::to_owned), false),
                RelayPiece::init(),
                RelayPiece::key(),
            ]);
            list.seq = seq;
            let track = SourceTrackInfo { kind: "video".into(), size: 0, pieces: Some(list) };
            SourceInfo::tracks(vec![track], "test", 0.0).validate().is_ok()
        };
        assert!(check(3600., Some(1), Some(2), Some("0x01"), 1));
        for d in [f64::NAN, f64::INFINITY, -0.1, 3600.1] {
            assert!(!check(d, None, None, None, 0));
        }
        assert!(!check(1., Some(2), None, None, 0));
        assert!(!check(1., None, Some(3), None, 0));
        assert!(!check(1., None, None, Some("bad"), 0));
        assert!(!check(1., None, None, None, -1));
    }

    #[test]
    fn source_info_piece_lists_round_trip_and_match_swap_shape() {
        use serde_json::json;
        let list = json!({"kind":"video","as":"pieces","seq":7,"pieces":[{"init":true},{"d":2.5,"map":0}]});
        for tracks in [vec![list.clone()], vec![list, json!({"kind":"audio","size":99})]] {
            let wire = json!({"t":"info","tracks":tracks});
            let Some(SourceFrame::Info(info)) = parse_source_frame(&wire.to_string()) else { panic!() };
            assert_eq!(info.to_frame_json().unwrap(), wire);
            assert!(info.matches_swap_tracks(&info.swap_track_specs()));
            assert!(!info.matches_swap_tracks(&[]));
            assert_eq!(info.swap_track_specs()[0], pieces());
        }
    }

    #[test]
    fn relay_tracks_pieces_and_edl_framing() {
        // One pieces track: its playlist URL as-is (relay.dart:54-55).
        assert_eq!(
            relay_url(HOST, PORT, SID, TOK, "7", "Ep", &[pieces()]),
            "http://srv.example:8080/r/default/tok1/7/0/Ep.m3u8"
        );
        assert_eq!(
            relay_track_url(HOST, PORT, SID, TOK, "7", "Ep", 0, true),
            "http://srv.example:8080/r/default/tok1/7/0/Ep.m3u8"
        );
        // Video + audio: one EDL, each URL framed by its own byte
        // length (relay.dart:61-62) — no track-size probe anywhere.
        let u0 = "http://srv.example:8080/r/default/tok1/7/0/Ep";
        let u1 = "http://srv.example:8080/r/default/tok1/7/1/Ep";
        let want = format!(
            "edl://!no_clip;%{}%{};!new_stream;!no_clip;%{}%{}",
            u0.len(),
            u0,
            u1.len(),
            u1
        );
        let got = relay_url(HOST, PORT, SID, TOK, "7", "Ep", &[video(), audio()]);
        assert_eq!(got, want);
        assert_eq!(
            json!(got),
            json!(mpv_edl(&[u0.to_owned(), u1.to_owned()]))
        );
        // A pieces track among several gets its .m3u8 in the EDL too.
        let got = relay_url(HOST, PORT, SID, TOK, "7", "Ep", &[pieces(), audio()]);
        assert!(got.contains("/0/Ep.m3u8;"), "{got}");
        assert!(got.contains("/1/Ep"), "{got}");
    }

    #[test]
    fn ipv6_hosts_are_bracketed_once() {
        // Dart interpolates the dialled host raw (media_plan.dart:49);
        // in Rust a bare IPv6 host is bracketed (as core's
        // `InviteLink::address` and the health probe already do), an
        // already-bracketed one left alone.
        for host in ["::1", "fe80::1", "[::1]"] {
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            let url = hosted_file_url(host, 8080, SID, TOK, "f.mkv");
            assert_eq!(
                url,
                format!("http://[{bare}]:8080/m/default/tok1/f.mkv"),
                "host {host}"
            );
        }
        assert_eq!(
            jellyfin_relay_url("2001:db8::1", 9, SID, "TOK", "I1"),
            "http://[2001:db8::1]:9/j/default/TOK/I1"
        );
        assert_eq!(
            relay_url("[::1]", 9, SID, TOK, "7", "f", &[]),
            "http://[::1]:9/r/default/tok1/7/f"
        );
    }

    #[test]
    fn sid_is_a_parameter_but_default_is_the_fixture() {
        assert_eq!(
            hosted_file_url(HOST, PORT, "other", TOK, "f"),
            "http://srv.example:8080/m/other/tok1/f"
        );
    }

    #[test]
    fn info_single_form_matches_dart_and_the_server() {
        // Dart RelaySource.start (relay.dart:399-404): one track is
        // {"t":"info","size":N}; name/duration only when given.
        let info = SourceInfo::single(1234, "Ep 06.mkv", 95.5);
        assert_eq!(
            info.to_frame_json().unwrap(),
            json!({"t":"info","size":1234,"name":"Ep 06.mkv","duration":95.5})
        );
        let bare = SourceInfo::single(7, "", 0.0);
        assert_eq!(bare.to_frame_json().unwrap(), json!({"t":"info","size":7}));
        let infinite = SourceInfo::single(7, "x", f64::INFINITY);
        assert_eq!(
            infinite.to_frame_json().unwrap(),
            json!({"t":"info","size":7,"name":"x"}),
            "a non-finite duration is dropped, as Dart's isFinite check"
        );
        // The server's parse (relay_routes _infoTracks): same shape back.
        assert_eq!(
            SourceInfo::from_frame_json(json!({"t":"info","size":1234,"name":"Ep 06.mkv","duration":95.5}).as_object().unwrap()),
            Some(info)
        );
        assert_eq!(
            parse_source_frame(r#"{"t":"info","size":7}"#),
            Some(SourceFrame::Info(SourceInfo::single(7, "", 0.0)))
        );
    }

    #[test]
    fn info_tracks_form_and_swap_matching() {
        // {"t":"info","tracks":[{"kind":"video","size":N},...]}.
        let info = SourceInfo::tracks(
            vec![SourceTrackInfo::new("video", 100), SourceTrackInfo::new("audio", 25)],
            "Page",
            0.0,
        );
        assert_eq!(
            info.to_frame_json().unwrap(),
            json!({"t":"info","tracks":[{"kind":"video","size":100},{"kind":"audio","size":25}],"name":"Page"})
        );
        // _specsOf: several -> their specs; one file -> [] (one buffer).
        assert_eq!(
            info.swap_track_specs(),
            vec![RelayTrackSpec::new("video", false), RelayTrackSpec::new("audio", false)]
        );
        assert!(SourceInfo::single(9, "", 0.0).swap_track_specs().is_empty());
        // _matches against the swap's tracks: a mismatch is the 4001 case.
        let specs = vec![RelayTrackSpec::new("video", false), RelayTrackSpec::new("audio", false)];
        assert!(info.matches_swap_tracks(&specs));
        assert!(!info.matches_swap_tracks(&[]), "two tracks cannot match a one-file swap");
        assert!(SourceInfo::single(9, "", 0.0).matches_swap_tracks(&[]));
        assert!(!SourceInfo::single(9, "", 0.0).matches_swap_tracks(&specs));
        assert_eq!(
            SourceInfo::from_frame_json(
                json!({"t":"info","tracks":[{"kind":"video","size":100},{"kind":"audio","size":25}]})
                    .as_object()
                    .unwrap()
            ),
            Some(SourceInfo::tracks(
                vec![SourceTrackInfo::new("video", 100), SourceTrackInfo::new("audio", 25)],
                "",
                0.0
            ))
        );
    }

    #[test]
    fn info_validation_rejects_what_the_server_rejects() {
        // _infoTracks (relay_routes.dart:357-377): size <= 0, empty or
        // over-long tracks, unknown kinds are malformed -> 4001.
        for bad in [
            SourceInfo::single(0, "", 0.0),
            SourceInfo::tracks(vec![], "", 0.0),
            SourceInfo::tracks(vec![SourceTrackInfo::new("video", 0), SourceTrackInfo::new("audio", 1)], "", 0.0),
            SourceInfo::tracks(vec![SourceTrackInfo::new("subs", 1), SourceTrackInfo::new("audio", 1)], "", 0.0),
            SourceInfo::tracks(
                (0..5).map(|_| SourceTrackInfo::new("video", 1)).collect(),
                "",
                0.0,
            ),
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
            assert!(bad.to_frame_json().is_err(), "{bad:?}");
        }
        for text in [
            r#"{"t":"info","size":0}"#,
            r#"{"t":"info","size":-1}"#,
            r#"{"t":"info"}"#,
            r#"{"t":"info","tracks":[]}"#,
            r#"{"t":"info","tracks":[{"kind":"subs","size":1}]}"#,
            r#"{"t":"info","tracks":[{"kind":"video","size":0}]}"#,
            r#"{"t":"info","tracks":[{"kind":"video","as":"pieces","pieces":[{"d":1.0,"map":0}]}]}"#,
        ] {
            assert_eq!(parse_source_frame(text), None, "{text}");
        }
        // Four tracks is the server's cap, still fine.
        let four = SourceInfo::tracks(
            (0..4).map(|_| SourceTrackInfo::new("audio", 1)).collect(),
            "",
            0.0,
        );
        assert!(four.validate().is_ok());
    }

    #[test]
    fn binary_frame_is_u32_big_endian_pull_id_then_bytes() {
        // Dart encodeRelayFrame/decodeRelayFrame (relay.dart:64-75).
        assert_eq!(encode_binary_frame(0x0102_0304, b"ab"), vec![1, 2, 3, 4, b'a', b'b']);
        assert_eq!(encode_binary_frame(0, &[]), vec![0, 0, 0, 0]);
        let frame = encode_binary_frame(258, &[9, 8, 7]);
        assert_eq!(decode_binary_frame(&frame), Ok((258, &[9, 8, 7][..])));
        assert_eq!(decode_binary_frame(&frame[..3]), Err("short relay frame".to_owned()));
        assert_eq!(decode_binary_frame(&[]), Err("short relay frame".to_owned()));
    }

    #[test]
    fn source_frames_parse_and_build_like_the_wire() {
        // Server -> source (relay.dart:27-31; relay_buffer.dart pull/ack).
        assert_eq!(
            parse_source_frame(r#"{"t":"pull","id":1,"start":0,"end":99}"#),
            Some(SourceFrame::Pull {
                id: 1,
                track: 0,
                start: 0,
                end: 99,
                piece: None
            })
        );
        assert_eq!(
            parse_source_frame(r#"{"t":"pull","id":2,"track":1,"start":5,"end":6}"#),
            Some(SourceFrame::Pull {
                id: 2,
                track: 1,
                start: 5,
                end: 6,
                piece: None
            })
        );
        assert_eq!(
            parse_source_frame(r#"{"t":"pull","id":3,"track":0,"piece":17}"#),
            Some(SourceFrame::Pull {
                id: 3,
                track: 0,
                start: 0,
                end: 0,
                piece: Some(17)
            }),
            "a piece pull parses"
        );
        assert_eq!(parse_source_frame(r#"{"t":"ack","id":1,"n":65536}"#), Some(SourceFrame::Ack { id: 1, n: 65536 }));
        assert_eq!(parse_source_frame(r#"{"t":"cancel","id":1}"#), Some(SourceFrame::Cancel { id: 1 }));
        // Source -> server closers.
        assert_eq!(
            source_frame_json(&SourceFrame::End { id: 1 }).unwrap(),
            json!({"t":"end","id":1})
        );
        assert_eq!(
            source_frame_json(&SourceFrame::Fail {
                id: 1,
                reason: "nope".to_owned()
            })
            .unwrap(),
            json!({"t":"fail","id":1,"reason":"nope"})
        );
        assert_eq!(
            parse_source_frame(r#"{"t":"end","id":1}"#),
            Some(SourceFrame::End { id: 1 })
        );
        // Dart _onText ignores: no/invalid id, bad ranges, unknown t.
        for text in [
            r#"{"t":"pull","start":0,"end":1}"#,
            r#"{"t":"pull","id":"1","start":0,"end":1}"#,
            r#"{"t":"pull","id":1,"start":5,"end":4}"#,
            r#"{"t":"pull","id":1,"track":-1,"start":0,"end":1}"#,
            r#"{"t":"pull","id":1,"piece":-1}"#,
            r#"{"t":"ack","id":1}"#,
            r#"{"t":"bogus","id":1}"#,
            "not json",
            r#"{"id":1}"#,
        ] {
            assert_eq!(parse_source_frame(text), None, "{text}");
        }
    }

    #[test]
    fn relay_stop_codes_are_4001_4002_4003() {
        assert_eq!(RELAY_STOP_CODES, [4001, 4002, 4003]);
        for code in RELAY_STOP_CODES {
            assert!(is_relay_stop_code(code));
        }
        for code in [1000, 1006, 4010, 0] {
            assert!(!is_relay_stop_code(code), "{code} reconnects");
        }
    }
}
