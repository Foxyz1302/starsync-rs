use super::*;
use crate::jellyfin::{AccountSnap, AccountsStore};
use chrono::Local;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

fn row(ep: i64) -> Value {
    json!({"airingAt":Local::now().timestamp()-100,"episode":ep,"media":{"id":7,"title":{"romaji":"Series"},"popularity":4000}})
}

#[test]
fn split_numbering_takes_priority_and_library_offsets_do_not_guess() {
    let mut entries: Vec<_> = (1..=3).map(|n| Entry::parse(&row(n)).unwrap()).collect();
    let rows = [
        json!({"anilist_id":3,"episode_anilist_id":7,"anilist_episode":1,"episode":13,"season":2,"status":"available","jellyfin_series_id":"abc"}),
        json!({"anilist_id":7,"episode":2,"season":2,"status":"failed"}),
        json!({"anilist_id":7,"anilist_episode":3,"series_id":9,"season":2,"episode":15,"status":"unmonitored"}),
    ];
    let lookup = data::match_rows(&mut entries, &rows, &[]);
    assert_eq!(lookup["abc"], [(0, 2, 13)]);
    assert_eq!(entries[1].status, None);
    assert_eq!(entries[2].request, Some([9, 2, 15]));
    let library =
        json!({"jellyfin_series_id":"abc","anilist_map":[{"season":4,"offset":12,"anilist_id":7}]});
    let mut entries = [Entry::parse(&row(1)).unwrap()];
    assert_eq!(
        data::match_rows(&mut entries, &[], &[library])["abc"],
        [(0, 4, 13)]
    );
}

#[test]
fn late_night_broadcast_matches_previous_japan_day() {
    let mut r = row(1);
    r["airingAt"] = json!(
        chrono::DateTime::parse_from_rfc3339("2026-10-10T01:30:00+09:00")
            .unwrap()
            .timestamp()
    );
    let mut entries = [Entry::parse(&r).unwrap()];
    data::match_rows(
        &mut entries,
        &[
            json!({"anilist_id":7,"episode":21,"season":1,"air_date":"2026-10-09","status":"downloading","progress":0.5}),
        ],
        &[],
    );
    assert_eq!(entries[0].status.as_deref(), Some("Downloading 50%"));
}

#[test]
fn schedule_pagination_filters_cache_and_failure() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut excluded = row(8);
        excluded["media"]["isAdult"] = json!(true);
        for (page, rows) in [(1, vec![row(1), excluded]), (2, vec![row(1), row(2)])] {
            let (mut socket, _) = listener.accept().unwrap();
            let mut r = BufReader::new(&socket);
            let mut len = 0;
            for line in (&mut r).lines() {
                let line = line.unwrap().to_lowercase();
                if line.is_empty() {
                    break;
                }
                assert!(!line.contains("x-emby-token"));
                if let Some(n) = line.strip_prefix("content-length: ") {
                    len = n.parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["variables"]["page"],
                page
            );
            let answer=json!({"data":{"Page":{"pageInfo":{"hasNextPage":page==1},"airingSchedules":rows}}}).to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                answer.len(),
                answer
            )
            .unwrap();
        }
    });
    let start = data::window(Local::now().date_naive());
    let load = |force| data::load(start, dir.path(), &endpoint, None, force).unwrap();
    assert_eq!(load(false).entries.len(), 2);
    server.join().unwrap();
    assert!(load(false).notice.is_none());
    let stale = load(true);
    assert!(stale.notice.is_some());
    assert_eq!(stale.entries.len(), 2);
    let mut board = Board::default();
    assert!(!board.visible(&stale.entries[0]));
    board.niche = true;
    assert!(board.visible(&stale.entries[0]));
    board.filter = Filter::Jellyfin;
    assert!(!board.visible(&stale.entries[0]));
    board.filter = Filter::All;
    assert!(board.visible(&stale.entries[0]));
    assert_eq!(board.start, data::window(Local::now().date_naive()));
    assert_eq!(start, board.start);
}

#[test]
fn visible_columns_tracks_board_scroll_and_overscan() {
    // 4 visible columns at 1280 wide with no scroll, plus one overscan
    // on each side.
    let range = super::visible_columns([0.0, 0.0, 1280.0, 600.0], 28);
    assert!(range.start == 0 && range.end >= 5 && range.end <= 6, "{range:?}");
    // Today's column (index 10) jumped into view.
    let x = 10.0 * COLUMN_PITCH;
    let range = super::visible_columns([x, 0.0, 1280.0, 600.0], 28);
    assert!(range.start <= 10 && range.end >= 15, "{range:?}");
    // Unknown viewport before first layout fetches nothing.
    assert_eq!(super::visible_columns([0.0; 4], 28), 0..0);
}

fn schedule_runtime() -> rune::Runtime<crate::state::State> {
    let env = rune::Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = rune::Runtime::new(
        crate::state::State::default(),
        crate::view::view,
        (1280.0, 720.0),
        env,
    );
    rt.set_wheel_glide(false);
    rt.frame(0.0);
    rt.update(|s, _| demo(s));
    rt.frame(0.0);
    rt.update(|s, tx| {
        let x = s.schedule_today_x();
        tx.scroll_to_instant("schedule-board", x, 0.0);
    });
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    rt
}

fn tap_key(rt: &mut rune::Runtime<crate::state::State>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is mounted"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    for _ in 0..6 {
        rt.frame(1.0 / 60.0);
    }
}

#[test]
fn schedule_page_mounts_controls_cards_and_toggles_views() {
    let mut rt = schedule_runtime();
    for key in [
        "schedule-screen",
        "schedule-header",
        "schedule-filter",
        "schedule-filter-jellyfin",
        "schedule-filter-all",
        "schedule-compact",
        "schedule-today",
        "schedule-refresh",
        "schedule-requests",
        "schedule-animeflow",
        "schedule-board",
        "card-1-7",
        "action-1-7",
        "watched-1-7",
        "card-2-3",
        "card-3-12",
        "card-4-4",
    ] {
        assert!(rt.find(key).is_some(), "{key} mounted");
    }
    // Default filter follows AnimeFlow (On Jellyfin): untracked, not on
    // Jellyfin cards are hidden.
    assert!(rt.find("card-7-1").is_none());
    assert!(rt.find("card-12-1").is_none());
    assert!(rt.find("schedule-niche").is_none());

    // Request on the unmonitored tracked episode (Moonlit Station).
    assert!(rt.find("action-6-2").is_some(), "Request button mounted");
    tap_key(&mut rt, "action-6-2");
    assert!(rt
        .state
        .schedule
        .requested
        .contains(&"6#2".to_owned()));

    tap_key(&mut rt, "schedule-filter-all");
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.find("card-7-1").is_some());
    assert!(rt.find("card-12-1").is_some());
    assert!(rt.find("schedule-niche").is_some());
    // Untracked series request.
    assert!(rt.find("action-7-1").is_some(), "Request series button mounted");
    tap_key(&mut rt, "action-7-1");
    assert!(rt
        .state
        .schedule
        .requested
        .contains(&"series:7".to_owned()));

    let (tall, _) = rt.presented("card-1-7").expect("normal card presented");
    assert!(tall[3] > 100.0, "normal card height {}", tall[3]);
    tap_key(&mut rt, "schedule-compact");
    assert!(rt.state.schedule.compact, "compact toggled");
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
    let (short, _) = rt.presented("card-1-7").expect("compact card presented");
    assert!(short[3] < 80.0, "compact card height {}", short[3]);
    assert!(rt.find("action-1-7").is_none(), "compact play has no big action button");

    tap_key(&mut rt, "schedule-requests");
    for key in ["requests-sheet", "request-1", "request-2", "retry-1", "decline-2"] {
        assert!(rt.find(key).is_some(), "{key} mounted in sheet");
    }
    assert!(rt.find("retry-2").is_none());
    assert!(rt.find("decline-1").is_none());
    tap_key(&mut rt, "retry-1");
    assert!(rt.find("retry-1").is_none(), "retry approved the failed request");
    assert!(rt.find("decline-1").is_some(), "approved request can now be declined");
    tap_key(&mut rt, "requests-close");
    assert!(rt.find("requests-sheet").is_none());
}

#[test]
fn schedule_board_and_columns_scroll_independently() {
    let mut rt = schedule_runtime();
    let today = Local::now().date_naive();
    let cards_key = format!(
        "schedule-cards-{}-{}-{}",
        chrono::Datelike::year(&today),
        chrono::Datelike::month(&today),
        chrono::Datelike::day(&today)
    );
    let (board_x, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!(board_x > 0.0, "opened on today: board x={board_x}");
    let (_, cards_y0) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    assert_eq!(cards_y0, 0.0);

    // Plain wheel over a day column scrolls that column vertically, not
    // the horizontal board.
    rt.wheel(120.0, 360.0, -160.0);
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let (_, cards_y) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    assert!(cards_y > 20.0, "column scrolled vertically: {cards_y}");
    let (board_x2, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!((board_x2 - board_x).abs() < 0.5, "board did not move: {board_x2}");

    // Horizontal wheel gesture scrolls the board sideways.
    rt.wheel_xy(600.0, 360.0, -200.0, 0.0);
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let (board_x3, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!(board_x3 > board_x2 + 10.0, "board scrolled sideways: {board_x3}");
    let (_, cards_y2) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    assert!((cards_y2 - cards_y).abs() < 0.5, "column stayed put: {cards_y2}");

    // Today button animates back to today's column.
    rt.update(|_, tx| tx.scroll_to_instant("schedule-board", 0.0, 0.0));
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
    let (at_zero, _) = rt.scroll_offset_f64("schedule-board").unwrap_or((0.0, 0.0));
    assert_eq!(at_zero, 0.0);
    tap_key(&mut rt, "schedule-today");
    for _ in 0..200 {
        rt.frame(1.0 / 60.0);
    }
    let (back, _) = rt.scroll_offset_f64("schedule-board").unwrap_or((0.0, 0.0));
    let want = f64::from(rt.state.schedule_today_x());
    assert!((back - want).abs() < 2.0, "today jump back: {back} vs {want}");
}

#[test]
fn schedule_board_mouse_drag_scrolls_sideways_not_columns() {
    let mut rt = schedule_runtime();
    let today = Local::now().date_naive();
    let cards_key = format!(
        "schedule-cards-{}-{}-{}",
        chrono::Datelike::year(&today),
        chrono::Datelike::month(&today),
        chrono::Datelike::day(&today)
    );
    let (board_x, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    let (_, cards_y) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    // Left-mouse drag across a card: board pans (Dart HScroll dragDevices
    // all pointer kinds), the column does not.
    rt.pointer_down(220.0, 360.0);
    for step in 1..=6 {
        rt.pointer_move(220.0 - step as f32 * 20.0, 360.0);
        rt.frame(1.0 / 60.0);
    }
    rt.pointer_up(100.0, 360.0);
    for _ in 0..8 {
        rt.frame(1.0 / 60.0);
    }
    let (board_after, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!(
        board_after > board_x + 10.0,
        "board mouse drag: {board_x} -> {board_after}"
    );
    let (_, cards_y_after) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    assert!((cards_y_after - cards_y).abs() < 0.5);
    // Vertical mouse drag in a column does not scroll it (Dart removes
    // the mouse from the column's dragDevices).
    let (bx, _) = (board_after, 0.0);
    rt.pointer_down(320.0, 320.0);
    for step in 1..=5 {
        rt.pointer_move(320.0, 320.0 + step as f32 * 20.0);
        rt.frame(1.0 / 60.0);
    }
    rt.pointer_up(320.0, 420.0);
    for _ in 0..6 {
        rt.frame(1.0 / 60.0);
    }
    let (_, cards_y_after2) = rt.scroll_offset_f64(&cards_key).unwrap_or((0.0, 0.0));
    assert!((cards_y_after2 - cards_y_after).abs() < 0.5);
    let (board_after2, _) = rt
        .scroll_offset_f64("schedule-board")
        .unwrap_or((0.0, 0.0));
    assert!((board_after2 - bx).abs() < 5.0);
}

#[test]
fn schedule_chooser_menu_and_error_states() {
    let mut rt = schedule_runtime();
    // AniDB chooser with hits, pick one.
    rt.update(|s, _| {
        s.schedule.chooser = Some(Chooser {
            index: 6,
            title: "City of Clouds".into(),
            hits: vec![SearchHit {
                anidb_id: 77,
                title: "Close Enough".into(),
                anilist_id: None,
                series_id: None,
            }],
        });
    });
    rt.frame(0.0);
    for key in ["anidb-choose", "anidb-77", "anidb-cancel"] {
        assert!(rt.find(key).is_some(), "{key} mounted");
    }
    tap_key(&mut rt, "anidb-77");
    assert!(rt.find("anidb-choose").is_none(), "chooser closes on pick");
    // Empty hits: "not found" dialog with OK.
    rt.update(|s, _| {
        s.schedule.chooser = Some(Chooser {
            index: 6,
            title: "City of Clouds".into(),
            hits: vec![],
        });
    });
    rt.frame(0.0);
    assert!(rt.find("anidb-ok").is_some());
    assert!(rt.find("anidb-cancel").is_none());
    tap_key(&mut rt, "anidb-ok");
    assert!(rt.find("anidb-choose").is_none());

    // Right-click menu for a playable card.
    rt.update(|s, _| {
        s.schedule.menu = Some(Menu {
            index: 0,
            x: 300.0,
            y: 220.0,
        });
    });
    rt.frame(0.0);
    for key in [
        "schedule-menu",
        "schedule-menu-play",
        "schedule-menu-queue",
        "schedule-menu-next",
    ] {
        assert!(rt.find(key).is_some(), "{key} mounted");
    }
    tap_key(&mut rt, "schedule-menu-queue");
    assert!(rt.find("schedule-menu").is_none(), "menu closes on pick");

    // Loading and error panel states.
    rt.update(|s, _| {
        s.schedule.snapshot = None;
        s.schedule.error = None;
    });
    rt.frame(0.0);
    assert!(rt.find("schedule-loading").is_some());
    rt.update(|s, _| {
        s.schedule.error = Some("AniList unreachable: boom".into());
    });
    rt.frame(0.0);
    assert!(rt.find("schedule-error").is_some());
    assert!(rt.find("schedule-try-again").is_some());
}

#[test]
fn board_posters_prune_without_requeue_on_apply() {
    let mut board = Board::default();
    board.posters.insert("https://s4.anilist.co/a.jpg".into());
    board.posters.insert("https://s4.anilist.co/old.jpg".into());
    let mut e = Entry::parse(&row(1)).unwrap();
    e.cover = Some("https://s4.anilist.co/a.jpg".into());
    board.apply(Ok(Snapshot {
        entries: vec![e],
        notice: None,
        flow: true,
        configured: true,
        me: None,
        stale_since: None,
    }));
    assert!(board.posters.contains("https://s4.anilist.co/a.jpg"));
    assert!(!board.posters.contains("https://s4.anilist.co/old.jpg"));
}

#[test]
fn flow_requests_decide_and_search_endpoints() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let account = AccountSnap {
        server_id: "srv".into(),
        base_url: base.clone(),
        user_id: "viewer".into(),
        token: "fixture".into(),
        client_info: AccountsStore::ephemeral().client_info(),
    };
    let flow = Flow::paired(&base, account, false).unwrap();
    let server = std::thread::spawn(move || {
        for (first, answer) in [
            ("GET /requests ", json!({"items":[{"id":3,"kind":"episode","status":"failed","title":"Req 3","series_id":8,"season":1,"episode":3,"reason":"no release","user_name":"Alice"}]})),
            ("GET /requests?scope=all ", json!({"items":[]})),
            ("POST /requests/3/approve ", json!({"id":3})),
            ("POST /requests/3/reject ", json!({"id":3})),
            ("GET /search?q=Some+Show ", json!({"items":[{"anidb_id":77,"title":"Some Show","anilist_id":9}]})),
            ("POST /requests ", json!({"id":4})),
        ] {
            let (mut socket, _) = listener.accept().unwrap();
            let mut r = BufReader::new(&socket);
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            assert!(line.starts_with(first), "{line} vs {first}");
            let mut len = 0;
            for line in (&mut r).lines() {
                let line = line.unwrap().to_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.strip_prefix("content-length: ") {
                    len = n.parse().unwrap();
                }
            }
            if first.starts_with("POST") && len > 0 {
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
            }
            let text = answer.to_string();
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",text.len(),text).unwrap();
        }
    });
    let list = flow.requests(false).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].what(), "Req 3 · S1E3");
    assert_eq!(list[0].status, "failed");
    assert_eq!(list[0].reason.as_deref(), Some("no release"));
    assert_eq!(list[0].user_name.as_deref(), Some("Alice"));
    assert!(flow.requests(true).unwrap().is_empty());
    flow.decide(3, true).unwrap();
    flow.decide(3, false).unwrap();
    let hits = flow.search("Some Show").unwrap();
    assert_eq!(hits[0].anidb_id, 77);
    flow.request_series(77).unwrap();
    server.join().unwrap();
}

#[test]
fn flow_is_scoped_to_the_selected_account_and_confirms_playable_episode() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let account = AccountSnap {
        server_id: "srv".into(),
        base_url: base.clone(),
        user_id: "viewer".into(),
        token: "fixture".into(),
        client_info: AccountsStore::ephemeral().client_info(),
    };
    assert!(Flow::paired("https://unrelated.invalid", account.clone(), false).is_none());
    let flow = Flow::paired(&base, account, false).unwrap();
    let server = std::thread::spawn(move || {
        for (path, answer) in [
            (
                "GET /schedule?",
                json!({"items":[{"anilist_id":7,"episode":1,"season":2,"status":"available","jellyfin_series_id":"abc"},{"anilist_id":7,"episode":2,"season":2,"series_id":3,"status":"unmonitored"}]}),
            ),
            ("GET /library ", json!({"items":[]})),
            ("GET /me ", json!({"scopes":["request"]})),
            (
                "GET /Shows/abc/Episodes?",
                json!({"Items":[{"Id":"ep","Name":"One","Type":"Episode","ParentIndexNumber":2,"IndexNumber":1,"UserData":{"Played":true}}]}),
            ),
            ("POST /requests ", json!({"id":1})),
        ] {
            let (mut socket, _) = listener.accept().unwrap();
            let mut r = BufReader::new(&socket);
            let mut first = String::new();
            r.read_line(&mut first).unwrap();
            assert!(first.starts_with(path), "{path}");
            let mut len = 0;
            for line in (&mut r).lines() {
                let line = line.unwrap().to_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.strip_prefix("content-length: ") {
                    len = n.parse().unwrap();
                }
            }
            if path.starts_with("POST") {
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap(),
                    json!({"series_id":3,"season":2,"episode":2})
                );
            }
            let text = answer.to_string();
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",text.len(),text).unwrap();
        }
    });
    let mut entries = [
        Entry::parse(&row(1)).unwrap(),
        Entry::parse(&row(2)).unwrap(),
    ];
    flow.overlay(&data::agent(), 1, 3601, &mut entries).unwrap();
    assert!(entries[0].watched);
    assert_eq!(entries[0].play.as_ref().unwrap().item_id, "ep");
    flow.request(entries[1].request.unwrap()).unwrap();
    server.join().unwrap();
}
