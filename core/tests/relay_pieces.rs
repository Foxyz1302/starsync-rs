//! Playlist and piece-list parity cases for Flutter relay_pieces_test.dart.
use starsync_core::relay_pieces::{
    DRM_TEXT, DashFragment, LIVE_STREAM_TEXT, PieceSource, RelayPiece, RelayPieceList,
    RelayPiecesException, UpstreamPieces, dash_pieces, parse_hls_playlist,
};
use url::Url;

fn base() -> Url {
    Url::parse("https://cdn.example/v/index.m3u8").unwrap()
}

fn seg(url: &str, offset: Option<u64>, length: Option<u64>) -> PieceSource {
    PieceSource {
        url: Url::parse(url).unwrap(),
        offset,
        length,
    }
}

/// Port of the first Dart test.
#[test]
fn byte_ranges_fold_and_map_key_sequence_carry_over() {
    let base = base();
    let text = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:5
#EXT-X-MAP:URI=\"main.mp4\",BYTERANGE=\"700@0\"
#EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.example/k1\",IV=0x00000000000000000000000000000001
#EXTINF:6.0,
#EXT-X-BYTERANGE:1000@700
main.mp4
#EXTINF:5.5,
#EXT-X-BYTERANGE:2000
main.mp4
#EXT-X-KEY:METHOD=NONE
#EXT-X-DISCONTINUITY
#EXTINF:4,
seg/3.ts?tok=a
#EXT-X-ENDLIST
";
    let p = parse_hls_playlist(text, &base).unwrap();
    assert_eq!(
        p.sources,
        vec![
            seg("https://cdn.example/v/main.mp4", Some(0), Some(700)),
            seg("https://keys.example/k1", None, None),
            seg("https://cdn.example/v/main.mp4", Some(700), Some(1000)),
            // offset: end of the previous range
            seg("https://cdn.example/v/main.mp4", Some(1700), Some(2000)),
            seg("https://cdn.example/v/seg/3.ts?tok=a", None, None),
        ]
    );
    let iv = "0x00000000000000000000000000000001".to_owned();
    assert_eq!(p.list.seq, 5);
    assert_eq!(
        p.list.pieces,
        vec![
            RelayPiece::init(),
            RelayPiece::key(),
            RelayPiece::segment(6.0, Some(0), Some(1), Some(iv.clone()), false),
            RelayPiece::segment(5.5, Some(0), Some(1), Some(iv.clone()), false),
            RelayPiece::segment(4.0, Some(0), None, None, true),
        ]
    );
    // Through the wire and back: same shape, same playlist.
    let list = RelayPieceList::from_json(&p.list.to_json()).expect("round trip");
    assert!(list.same_shape(&p.list));
    let expected = "\
#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:5
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI=\"p/0\"
#EXT-X-KEY:METHOD=AES-128,URI=\"p/1\",IV=0x00000000000000000000000000000001
#EXTINF:6.000000,
p/2
#EXTINF:5.500000,
p/3
#EXT-X-DISCONTINUITY
#EXT-X-KEY:METHOD=NONE
#EXTINF:4.000000,
p/4
#EXT-X-ENDLIST
";
    assert_eq!(list.playlist(), expected);
}

fn refused(r: Result<UpstreamPieces, RelayPiecesException>, text: &str) {
    assert_eq!(r.expect_err("should refuse").message, text);
}

fn pl(body: &str, end: bool) -> String {
    format!(
        "#EXTM3U\n{}\n#EXTINF:4,\na.ts\n{}",
        body,
        if end { "#EXT-X-ENDLIST" } else { "" }
    )
}

/// Port of the second Dart test.
#[test]
fn refused_drm_live_master_and_a_malformed_piece_list() {
    let base = base();
    refused(
        parse_hls_playlist(
            &pl("#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"", true),
            &base,
        ),
        DRM_TEXT,
    );
    refused(
        parse_hls_playlist(
            &pl("#EXT-X-KEY:METHOD=AES-128,URI=\"skd://x\"", true),
            &base,
        ),
        DRM_TEXT,
    );
    refused(
        parse_hls_playlist(
            &pl(
                "#EXT-X-KEY:METHOD=AES-128,URI=\"k\",KEYFORMAT=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"",
                true,
            ),
            &base,
        ),
        DRM_TEXT,
    );
    // Without a key tag it parses.
    let ok = parse_hls_playlist(&pl("", true), &base).expect("plain playlist parses");
    assert_eq!(ok.list.len(), 1);
    assert_eq!(ok.list.duration(), 4.0);
    assert!(
        RelayPieceList::from_json(&ok.list.to_json()).is_some_and(|l| l.same_shape(&ok.list)),
        "round trip keeps the shape"
    );
    // No EXT-X-ENDLIST: live.
    refused(parse_hls_playlist(&pl("", false), &base), LIVE_STREAM_TEXT);
    // A master playlist.
    refused(
        parse_hls_playlist("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n", &base),
        "a master playlist, not a media playlist",
    );
    // `map` must name an init piece; an IV with an injection attempt is bad.
    assert_eq!(
        RelayPieceList::from_json(&serde_json::json!({
            "pieces": [ { "d": 4.0, "map": 0 } ],
        })),
        None,
        "map must name an init piece"
    );
    assert_eq!(
        RelayPieceList::from_json(&serde_json::json!({
            "pieces": [ { "d": 4.0, "iv": "0x1\"\n#EXT" } ],
        })),
        None
    );
}
#[test]
fn refusals_with_exact_messages() {
    let base = base();
    assert_eq!(
        parse_hls_playlist("", &base).unwrap_err().message,
        "not an HLS playlist"
    );
    assert_eq!(
        parse_hls_playlist("   \n#EXTM3U\n", &base)
            .unwrap_err()
            .message,
        "not an HLS playlist",
        "only the first line counts"
    );
    refused(
        parse_hls_playlist(
            "#EXTM3U\n#EXT-X-I-FRAMES-ONLY\n#EXTINF:1,\ns.ts\n#EXT-X-ENDLIST\n",
            &base,
        ),
        "an I-frame playlist",
    );
    refused(
        parse_hls_playlist(
            "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"https://k\"\n#EXTINF:1,\ns.ts\n#EXT-X-ENDLIST\n",
            &base,
        ),
        DRM_TEXT,
    );
    refused(
        parse_hls_playlist("#EXTM3U\nftp://cdn.example/s.ts\n#EXT-X-ENDLIST\n", &base),
        "the playlist has a segment that is not http(s)",
    );
    refused(
        parse_hls_playlist("#EXTM3U\n#EXT-X-ENDLIST\n", &base),
        "the playlist has no segments",
    );
    refused(
        parse_hls_playlist(
            "#EXTM3U\n#EXT-X-MAP:BYTERANGE=\"1@0\"\n#EXTINF:1,\ns.ts\n#EXT-X-ENDLIST\n",
            &base,
        ),
        "EXT-X-MAP without a URI",
    );
    for key_line in [
        "#EXT-X-KEY:URI=\"https://k\"",                       // no METHOD
        "#EXT-X-KEY:METHOD=AES-128",                          // no URI
        "#EXT-X-KEY:METHOD=AES-128,URI=\"\"",                 // empty URI
        "#EXT-X-KEY:METHOD=AES-128,URI=\"https://k\",IV=123", // bad IV
    ] {
        let text = format!("#EXTM3U\n{key_line}\n#EXTINF:1,\ns.ts\n#EXT-X-ENDLIST\n");
        let err = parse_hls_playlist(&text, &base)
            .expect_err("key line must refuse")
            .message;
        assert!(
            err == DRM_TEXT || err == "bad IV in the playlist",
            "unexpected refusal message: {err}"
        );
    }
    refused(
        parse_hls_playlist(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://k\",IV=123\n#EXTINF:1,\ns.ts\n#EXT-X-ENDLIST\n",
            &base,
        ),
        "bad IV in the playlist",
    );
}

#[test]
fn bad_byte_ranges_are_refused() {
    let base = base();
    for bad in ["0@5", "-5", "x", "5@", "5@-1"] {
        let text = format!("#EXTM3U\n#EXT-X-BYTERANGE:{bad}\ns.ts\n#EXT-X-ENDLIST\n");
        refused(
            parse_hls_playlist(&text, &base),
            "bad byte range in the playlist",
        );
    }
    // Extra `@` parts after the offset are ignored, like Dart's split.
    let extra = "#EXTM3U\n#EXT-X-BYTERANGE:1@2@9\ns.ts\n#EXT-X-ENDLIST\n";
    assert!(parse_hls_playlist(extra, &base).is_ok());
    // A MAP's BYTERANGE is checked the same way.
    let text =
        "#EXTM3U\n#EXT-X-MAP:URI=\"i.mp4\",BYTERANGE=\"0@5\"\n#EXTINF:1,\ns.ts\n#EXT-X-ENDLIST\n";
    refused(
        parse_hls_playlist(text, &base),
        "bad byte range in the playlist",
    );
}

#[test]
fn dash_fragments_make_init_plus_segments() {
    let frags = [
        DashFragment {
            url: Url::parse("https://a/i.mp4").unwrap(),
            duration: None,
        },
        DashFragment {
            url: Url::parse("https://a/f1.m4s").unwrap(),
            duration: Some(6.0),
        },
        DashFragment {
            url: Url::parse("https://a/f2.m4s").unwrap(),
            duration: None,
        },
    ];
    let p = dash_pieces(&frags).unwrap();
    assert_eq!(
        p.list.pieces,
        vec![
            RelayPiece::init(),
            RelayPiece::segment(6.0, Some(0), None, None, false),
            RelayPiece::segment(0.0, Some(0), None, None, false),
        ]
    );
    assert_eq!(p.sources.len(), 3);
    assert!(
        p.sources
            .iter()
            .all(|s| s.offset.is_none() && s.length.is_none()),
        "DASH fragments are read whole"
    );
    assert_eq!(p.list.seq, 0);
    assert_eq!(p.list.to_json().get("seq"), None, "seq 0 is omitted");

    // A first fragment with a duration is a segment: no init at all.
    let no_init = dash_pieces(&[
        DashFragment {
            url: Url::parse("https://a/f0.m4s").unwrap(),
            duration: Some(1.0),
        },
        DashFragment {
            url: Url::parse("https://a/f1.m4s").unwrap(),
            duration: Some(2.0),
        },
    ])
    .unwrap();
    assert_eq!(
        no_init.list.pieces,
        vec![
            RelayPiece::segment(1.0, None, None, None, false),
            RelayPiece::segment(2.0, None, None, None, false),
        ]
    );

    assert_eq!(dash_pieces(&[]).unwrap_err().message, "no fragments");
    assert_eq!(
        dash_pieces(&[DashFragment {
            url: Url::parse("https://a/i.mp4").unwrap(),
            duration: None,
        }])
        .unwrap_err()
        .message,
        "no fragments",
        "init alone is not a playable track"
    );
}
