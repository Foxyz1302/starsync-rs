use super::*;
use mpv_session::{SessionOptions, TrackKind};
use serde_json::json;
use std::time::{Duration, Instant};

const ZH: &str = "1\n00:00:00,000 --> 00:00:12,000\n谢谢你。\n\n";
const EN: &str = "1\n00:00:00,000 --> 00:00:12,000\nThank you.\n\n";

fn fixture(english: bool) -> Box<Playback> {
    let mut dump = json!({"url":"https://example.org/movie", "protocol":"m3u8_native",
    "requested_subtitles":{
        "ai-zh":{"ext":"srt","data":ZH},
        "danmaku":{"ext":"srt","data":"comments"},
        "zh-Hans":{"ext":"srt","data":ZH},
        "en-US":{"ext":"srt","data":""}
    }});
    if english {
        dump["requested_subtitles"]["ai-en"] = json!({"ext":"srt","data":EN});
    }
    let mut media = starsync_core::ResolvedMedia::from_dump(&dump).unwrap();
    Playback::prepare(
        &json!({"_type":"playlist","entries":[null,dump]}),
        &mut media,
    )
}

#[test]
fn inline_captions_follow_the_page_lifetime() {
    assert!(is_bili("https://www.bilibili.com/video/example"));
    assert!(is_bili("https://b23.tv/example"));
    assert!(!is_bili("https://bilibili.com.example.org/"));
    let p = fixture(true);
    assert_eq!(p.tracks.len(), 3);
    assert_eq!(p.tracks[0].language, "eng");
    assert_eq!(p.tracks[1].title, "Bilibili");
    assert_eq!(p.tracks[2].title, "Bilibili AI");
    let path = p.files[0].path().to_owned();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), EN);
    drop(p);
    assert!(!path.exists());
}

fn check_player(native: bool, ollama: bool) {
    let mut p = fixture(native);
    let mut session = Session::open_sw(
        "av://lavfi:testsrc2=size=320x180:rate=24:duration=15".into(),
        vec![],
        (320, 180),
        Arc::new(|| {}),
        SessionOptions {
            start_paused: true,
            ..SessionOptions::silent()
        },
    )
    .unwrap();
    session.attach_subtitles(p.tracks.clone(), None);
    let deadline = Instant::now() + Duration::from_secs(if ollama { 210 } else { 10 });
    let wait = |p: &mut Playback, session: &mut Session| {
        loop {
            session.poll();
            p.poll(session);
            assert!(session.take_error().is_none());
            if !session.subtitles_pending() && !p.busy() {
                break;
            }
            assert!(Instant::now() < deadline, "caption timeout");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait(&mut p, &mut session);
    assert_eq!(session.external_subtitle_ids().len(), p.tracks.len());
    if native {
        assert!(p.item().is_none());
        return;
    }
    assert!(p.item().unwrap().contains("Translate"));
    let (tx, result) = mpsc::channel();
    p.job = Some(Job {
        progress: Arc::default(),
        result,
    });
    p.cancel();
    assert!(tx.send(Ok(file(EN).unwrap())).is_err());
    if ollama {
        p.start();
    } else {
        let (tx, result) = mpsc::channel();
        p.job = Some(Job {
            progress: Arc::default(),
            result,
        });
        tx.send(Ok(file(EN).unwrap())).unwrap();
    }
    wait(&mut p, &mut session);
    assert!(p.item().is_none(), "{:?}", p.item());
    assert_eq!(session.external_subtitle_ids().len(), 3);
    assert!(
        session
            .tracks()
            .iter()
            .any(|t| t.ty == TrackKind::Sub && t.selected && t.title == "Translated from Chinese")
    );
}

#[test]
fn native_english_or_appended_translation() {
    check_player(true, false);
    check_player(false, false);
}

#[test]
#[ignore = "requires a running Ollama with the configured local model"]
fn local_ollama_in_player() {
    check_player(false, true)
}
