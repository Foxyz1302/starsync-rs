use super::*;
use crate::jellyfin::{AccountSnap, AccountsStore};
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
    board.shift(-100);
    assert_eq!(board.day, start);
    board.shift(100);
    assert_eq!(board.day, start + Days::new(27));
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
