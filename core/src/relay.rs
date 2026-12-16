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

use crate::protocol::RelayTrackSpec;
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
fn authority(host: &str, port: u16) -> String {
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
}
