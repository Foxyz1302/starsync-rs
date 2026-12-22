use super::*;
use mpv_session::{SessionOptions, TrackKind};
use serde_json::json;
use std::time::{Duration, Instant};

const ZH: &str = "1\n00:00:00,000 --> 00:00:12,000\n谢谢你。\n\n";
const EN: &str = "1\n00:00:00,000 --> 00:00:12,000\nThank you.\n\n";

fn fixture(english: bool) -> Box<Playback> {
    fixture_in(english, tempfile::tempdir().unwrap().path())
}
fn fixture_in(english: bool, dir: &Path) -> Box<Playback> {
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
    Playback::prepare_in(
        &json!({"_type":"playlist","entries":[null,dump]}),
        &mut media,
        dir,
    )
}

#[test]
fn inline_captions_follow_the_page_lifetime() {
    assert!(is_bili("https://www.bilibili.com/video/example"));
    assert!(is_bili("https://b23.tv/example"));
    assert!(!is_bili("https://bilibili.com.example.org/"));
    let mut p = fixture(true);
    p.start_for_room();
    assert!(!p.busy());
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
        preview: Arc::default(),
        result,
    });
    p.cancel();
    assert!(tx.send(translation(EN)).is_err());
    if ollama {
        p.cache_path = None;
        p.start_for_room();
    } else {
        let (tx, result) = mpsc::channel();
        p.job = Some(Job {
            progress: Arc::default(),
            preview: Arc::new(Mutex::new(Some(translation(EN).unwrap()))),
            result,
        });
        while session.external_subtitle_ids().len() < 3 || session.subtitles_pending() {
            session.poll();
            p.poll(&mut session);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(p.busy());
        assert!(
            session
                .tracks()
                .iter()
                .any(|t| t.selected && t.title == "Translated from Chinese")
        );
        tx.send(translation(&format!("{EN}2\n00:00:12,000 --> 00:00:14,000\nBye!\n\n")))
            .unwrap();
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

#[test]
fn cached_translation_is_preferred_only_for_matching_chinese_and_model() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let p = fixture_in(false, root);
    let path = p.cache_path.as_ref().unwrap();
    assert_ne!(*path, cache::path(root, ZH, "other-model"));
    assert_ne!(
        *path,
        cache::path(root, &ZH.replace("谢谢你", "再见"), &p.model)
    );
    assert_eq!(p.preferred(), None);
    cache::save(path, EN).unwrap();
    let mut cached = fixture_in(false, root);
    cached.start_for_room();
    assert!(!cached.busy());
    assert_eq!(cached.preferred(), Some(ENGLISH));
    assert_eq!(cached.tracks.len(), 3);
    assert_eq!(std::fs::read_to_string(&cached.tracks[2].url).unwrap(), EN);
    let native = fixture_in(true, root);
    assert_eq!(native.preferred(), None);
    assert_eq!(native.tracks.len(), 3);
    assert!(
        cache::load(
            path,
            &format!("{ZH}2\n00:00:12,000 --> 00:00:14,000\n再见\n\n")
        )
        .is_none()
    );
    cache::save(path, &EN.replace("12,000", "10,000")).unwrap();
    assert_eq!(fixture_in(false, root).preferred(), None);
    std::fs::write(path, "bad file").unwrap();
    assert_eq!(fixture_in(false, root).preferred(), None);
}

#[test]
fn later_batch_renders_during_playback() {
    let mut p = fixture(false);
    let mut session = Session::open_sw(
        "av://lavfi:color=c=black:size=640x360:rate=24:duration=15".into(),
        vec![],
        (640, 360),
        Arc::new(|| {}),
        SessionOptions::silent(),
    )
    .unwrap();
    let first = "1\n00:00:00,000 --> 00:00:00,400\nHello!\n\n";
    p.publish(&mut session, translation(first).unwrap(), false)
        .unwrap();
    let start = Instant::now();
    let until = |s: &mut Session, time: f64| {
        loop {
            s.poll();
            assert!(start.elapsed() < Duration::from_secs(10));
            if s.has_frame() && s.position().unwrap_or_default() > time && !s.subtitles_pending() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    until(&mut session, 0.9);
    let dark = session.pixels().unwrap().to_rgba().unwrap().2;
    let full = format!("{first}2\n00:00:01,100 --> 00:00:14,000\nLater batch!\n\n");
    p.publish(&mut session, translation(&full).unwrap(), true)
        .unwrap();
    until(&mut session, 1.7);
    let shown = session.pixels().unwrap().to_rgba().unwrap().2;
    let bright = |frame: &[u8]| frame.chunks_exact(4).filter(|px| px[0] > 150).count();
    assert_eq!(bright(&dark), 0);
    assert!(bright(&shown) > 20);
    assert_eq!(session.external_subtitle_ids().len(), 1);
}

impl Playback {
    pub(crate) fn cached_for_test() -> Box<Self> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        cache::save(&cache::path(root, ZH, &translate::model()), EN).unwrap();
        fixture_in(false, root)
    }
}

#[test]
fn cached_translation_sends_only_after_opt_in_and_can_be_withdrawn() {
    use crate::sync::{captions::Room, link::LinkEvent};
    use starsync_core::ClientMsg;
    let cached = Playback::cached_for_test();
    let mut room = Room::default();
    assert!(room.label(Some(&cached)).is_none());
    room.event(&LinkEvent::Frame(
        serde_json::from_value(json!({
            "t":"welcome","memberId":"m1","state":{"mediaId":8}
        }))
        .unwrap(),
    ));
    assert!(!room.enabled());
    assert_eq!(room.label(None), None);
    assert_eq!(room.label(Some(&cached)), Some("Server lacks subtitle sharing"));
    room.toggle();
    assert!(room.outgoing(Some(&cached)).is_none());
    room.event(&LinkEvent::Frame(
        serde_json::from_value(json!({
            "t":"welcome","memberId":"m1","liveCaptions":true,"state":{"mediaId":8}
        }))
        .unwrap(),
    ));
    assert!(room.outgoing(Some(&cached)).is_none());
    assert_eq!(room.label(Some(&cached)), Some("Share translation with room"));
    room.toggle();
    let Some(ClientMsg::Captions(c)) = room.outgoing(Some(&cached)) else {
        panic!("expected cached translation");
    };
    assert_eq!(c.media_id, 8);
    assert_eq!(c.cues, vec![(0, 12000, "Thank you.".into())]);
    assert!(room.outgoing(Some(&cached)).is_none());
    room.toggle();
    assert!(matches!(room.outgoing(None), Some(ClientMsg::Captions(c)) if c.cues.is_empty()));
}

#[test]
fn snapshot_accepts_spaced_and_dotted_srt_times() {
    let srt = "1\r\n  00:00:01.100\t-->  00:00:02,200   \r\nHello\r\n\r\n2\r\n00:00:03,000-->00:00:04.000\r\nBye";
    let captions = snapshot(1, srt).unwrap();
    assert_eq!(captions.cues, vec![(1100, 2200, "Hello".into()), (3000, 4000, "Bye".into())]);
    assert!(snapshot(1, "1\n00:00:01,000.5 --> 00:00:02,000\nBad").is_none());
}

#[test]
fn completed_translation_supersedes_unread_preview_and_includes_skipped_batches() {
    let mut builder = TranslationBuilder::default();
    let preview = builder.prepare(EN, false).unwrap();
    let text = format!(
        "{EN}2\n00:00:12,000 --> 00:00:14,000\nTwo\n\n3\n00:00:14,000 --> 00:00:16,000\nThree\n\n"
    );
    let (tx, result) = mpsc::channel();
    let job = Job {
        progress: Arc::default(),
        preview: Arc::new(Mutex::new(Some(preview))),
        result,
    };
    tx.send(builder.prepare(&text, true)).unwrap();
    let (update, done) = job.next().unwrap().unwrap();
    assert!(done);
    assert_eq!(update.snapshot, snapshot(0, &text));
    assert_eq!(std::fs::read_to_string(update.file.path()).unwrap(), text);
}

#[test]
fn invalid_later_cue_keeps_the_whole_track_private() {
    let mut builder = TranslationBuilder::default();
    assert!(builder.prepare(EN, false).unwrap().snapshot.is_some());
    let bad = format!("{EN}2\n00:00:12,000 --> 00:00:11,000\nInvalid\n\n");
    assert!(builder.prepare(&bad, false).unwrap().snapshot.is_none());
    let final_text = format!("{bad}{EN}");
    assert!(builder.prepare(&final_text, true).unwrap().snapshot.is_none());
}

#[test]
fn translation_previews_require_growth_or_a_slow_batch() {
    let mut builder = TranslationBuilder::default();
    assert!(builder.preview_due(800, Duration::ZERO));
    builder.parsed = 800;
    assert!(!builder.preview_due(1600, Duration::from_millis(200)));
    assert!(builder.preview_due(900, Duration::from_millis(250)));
    assert!(!builder.preview_due(899, Duration::from_secs(1)));
    assert!(builder.preview_due(801, Duration::from_secs(2)));
}

#[test]
fn slow_translation_has_linear_total_preview_bytes() {
    let mut builder = TranslationBuilder::default();
    let mut total = 0u64;
    let size = 8 * 1024 * 1024;
    for length in (512..=size).step_by(512) {
        if builder.preview_due(length, Duration::from_secs(3)) {
            builder.parsed = length;
            total += length as u64;
        }
    }
    assert!(total <= 65 * size as u64);
    assert!(size - builder.parsed < size.div_ceil(64));
}
