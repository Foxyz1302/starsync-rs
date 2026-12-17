// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/tests/e2e_sync.rs
#![allow(clippy::all)]
//! End-to-end protocol 17 test over a real in-process [`SyncServer`]: HTTP
//! `/health`, real WebSocket clients (`tokio-tungstenite`) on loopback port
//! 0, the ready gate with force/seek, chat and presence, a hosted local file
//! served at `/m/...` with Range, Up next, and leaving.
//!
//! Behavior oracle: `docs/PROTOCOL.md` and `packages/server/test/*_test.dart`
//! (`server_test.dart`, `server_auth_test.dart`, `hardening_test.dart`,
//! `queue_test.dart`, `lifecycle_test.dart`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use starsync_core::config::AppConfig;
use starsync_core::constants::APP_VERSION;
use starsync_core::protocol::CloseCodes;
use starsync_server::state::media_url;
use starsync_server::sync_server::{SyncServer, SyncServerOptions};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

const WAIT: Duration = Duration::from_secs(5);
const SECRET: &str = "s3cret";
const SERVER_NAME: &str = "e2e-test";
const ALICE: &str = "m1";
const BOB: &str = "m2";

// ------------------------------------------------------------------ client

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CloseInfo {
    code: Option<u16>,
    reason: String,
}

#[derive(Debug, Default)]
struct Inbox {
    frames: Vec<Value>,
    /// Only frames from `cursor` on can match a later wait: each wait
    /// consumes up to and including its matched frame, in arrival order.
    cursor: usize,
    close: Option<CloseInfo>,
    ended: bool,
}

struct Client {
    out: mpsc::UnboundedSender<Message>,
    inbox: Arc<Mutex<Inbox>>,
    tasks: Vec<JoinHandle<()>>,
}

impl Client {
    async fn connect(port: u16) -> Client {
        let url = format!("ws://127.0.0.1:{port}/sync");
        let (ws, _response) =
            tokio::time::timeout(WAIT, tokio_tungstenite::connect_async(url.as_str()))
                .await
                .expect("websocket connect timed out")
                .expect("websocket connect failed");
        let (mut sink, mut stream) = ws.split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let writer = tokio::spawn(async move {
            while let Some(message) = out_rx.recv().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        // Clients send a ping every second in the app; a slower cadence here
        // keeps the server's 15 s silence sweep from firing on a loaded
        // machine without touching sync state.
        let keepalive = {
            let out = out.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(2));
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    if out
                        .send(Message::text(json!({"t": "ping", "c": 0}).to_string()))
                        .is_err()
                    {
                        break;
                    }
                }
            })
        };
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let reader_inbox = Arc::clone(&inbox);
        let reader = tokio::spawn(async move {
            loop {
                match stream.next().await {
                    Some(Ok(Message::Text(text))) => {
                        let frame: Value =
                            serde_json::from_str(text.as_str()).expect("server text frame is JSON");
                        reader_inbox.lock().expect("inbox lock").frames.push(frame);
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let close = match frame {
                            Some(frame) => {
                                let code = u16::from(frame.code);
                                let reason = frame.reason.as_str().to_owned();
                                CloseInfo {
                                    code: Some(code),
                                    reason,
                                }
                            }
                            None => CloseInfo::default(),
                        };
                        let mut inbox = reader_inbox.lock().expect("inbox lock");
                        inbox.close = Some(close);
                        inbox.ended = true;
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        reader_inbox.lock().expect("inbox lock").ended = true;
                        break;
                    }
                }
            }
        });
        Client {
            out,
            inbox,
            tasks: vec![writer, reader, keepalive],
        }
    }

    fn send_json(&self, frame: &Value) {
        self.out
            .send(Message::text(frame.to_string()))
            .expect("client writer is running");
    }

    /// The next frame (in arrival order) matching `matches`, bounded by
    /// [`WAIT`].
    async fn wait_for<F>(&self, what: &str, mut matches: F) -> Value
    where
        F: FnMut(&Value) -> bool,
    {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            {
                let mut inbox = self.inbox.lock().expect("inbox lock");
                let found = inbox.frames[inbox.cursor..]
                    .iter()
                    .position(|frame| matches(frame));
                if let Some(offset) = found {
                    let index = inbox.cursor + offset;
                    inbox.cursor = index + 1;
                    return inbox.frames[index].clone();
                }
                if inbox.ended {
                    panic!(
                        "connection ended while waiting for {what}; remaining frames: {:?}",
                        &inbox.frames[inbox.cursor..]
                    );
                }
            }
            if tokio::time::Instant::now() >= deadline {
                let inbox = self.inbox.lock().expect("inbox lock");
                panic!(
                    "timed out after {WAIT:?} waiting for {what}; remaining frames: {:?}",
                    &inbox.frames[inbox.cursor..]
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_state<F>(&self, what: &str, mut matches: F) -> Value
    where
        F: FnMut(&Value) -> bool,
    {
        self.wait_for(what, |frame| {
            frame.get("t").and_then(Value::as_str) == Some("state") && matches(frame)
        })
        .await
    }

    async fn wait_feed<F>(&self, what: &str, mut matches: F) -> Value
    where
        F: FnMut(&Value) -> bool,
    {
        self.wait_for(what, |frame| {
            frame.get("t").and_then(Value::as_str) == Some("feed") && matches(frame)
        })
        .await
    }

    async fn wait_close(&self, what: &str) -> CloseInfo {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            {
                let inbox = self.inbox.lock().expect("inbox lock");
                if let Some(close) = &inbox.close {
                    return close.clone();
                }
                if inbox.ended {
                    panic!("connection ended without a close frame while waiting for {what}");
                }
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out after {WAIT:?} waiting for close ({what})");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

// ----------------------------------------------------------------- helpers

fn hello(name: &str) -> Value {
    json!({
        "t": "hello",
        "proto": 17,
        "protoMin": 17,
        "secret": SECRET,
        "user": {"name": name, "avatar": ""},
        "media": {},
        "app": APP_VERSION,
        "platform": "linux",
        "caps": {"source": true, "resolve": true, "jellyfin": true}
    })
}

fn old_hello() -> Value {
    json!({
        "t": "hello",
        "proto": 16,
        "secret": SECRET,
        "user": {"name": "old", "avatar": ""},
        "media": {"name": "", "size": 0, "duration": 0},
        "resume": "deadbeef"
    })
}

async fn connect_and_hello(port: u16, frame: &Value) -> (Client, Value) {
    let client = Client::connect(port).await;
    client.send_json(frame);
    let welcome = client
        .wait_for("welcome", |frame| {
            frame.get("t").and_then(Value::as_str) == Some("welcome")
        })
        .await;
    (client, welcome)
}

async fn health(http: &reqwest::Client, port: u16) -> Value {
    let url = format!("http://127.0.0.1:{port}/health");
    let response = tokio::time::timeout(WAIT, http.get(url.as_str()).send())
        .await
        .expect("health request timed out")
        .expect("health request failed");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.starts_with("application/json"),
        "health content type: {content_type}"
    );
    tokio::time::timeout(WAIT, response.json::<Value>())
        .await
        .expect("health JSON timed out")
        .expect("health JSON failed")
}

fn member<'a>(state: &'a Value, id: &str) -> Option<&'a Value> {
    state
        .get("members")?
        .as_array()?
        .iter()
        .find(|member| member.get("id").and_then(Value::as_str) == Some(id))
}

fn member_count(state: &Value) -> usize {
    state
        .get("members")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

fn has_members(state: &Value, expected: &[&str]) -> bool {
    let Some(members) = state.get("members").and_then(Value::as_array) else {
        return false;
    };
    members.len() == expected.len()
        && expected.iter().all(|id| {
            members
                .iter()
                .any(|member| member.get("id").and_then(Value::as_str) == Some(*id))
        })
}

fn wants_play(state: &Value) -> bool {
    state["wish"] == "play"
}

fn media_name_is(state: &Value, name: &str) -> bool {
    state
        .get("media")
        .and_then(|media| media.get("name"))
        .and_then(Value::as_str)
        == Some(name)
}

fn approx_position(state: &Value, expected: f64) -> bool {
    state["position"]
        .as_f64()
        .is_some_and(|position| (position - expected).abs() < 1e-9)
}

// ------------------------------------------------------------------- test

#[tokio::test]
async fn protocol_17_end_to_end_sync_flow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = AppConfig::new(0, SECRET, SERVER_NAME);
    config.yt_dlp = false;
    config.yt_dlp_dir = dir.path().join("yt-dlp").to_string_lossy().into_owned();
    let mut server = SyncServer::with_options(
        config,
        SyncServerOptions {
            loopback_only: true,
            ..SyncServerOptions::default()
        },
    );
    server.start().await.expect("server start");
    assert!(server.is_running());
    let port = server.bound_port();
    assert!(port > 0);
    let http = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");

    // ---- health endpoint before anyone joins
    let initial = health(&http, port).await;
    assert_eq!(initial["ok"], true);
    assert_eq!(initial["name"], SERVER_NAME);
    assert_eq!(initial["proto"], 17);
    assert_eq!(initial["protoMin"], 17);
    assert_eq!(initial["protoMax"], 17);
    assert_eq!(initial["version"], APP_VERSION);
    assert_eq!(initial["tls"], false);
    assert_eq!(initial["viewers"], 0);
    assert_eq!(initial["bytesServed"], 0);
    assert!(initial["uptimeSecs"].as_i64().is_some_and(|secs| secs >= 0));
    assert!(initial.get("media").is_none(), "health leaks no media name");

    // ---- alice and bob join: hello proto 17 -> welcome (memberId, token,
    // state) and the broadcast state is visible to both
    let (alice, alice_welcome) = connect_and_hello(port, &hello("alice")).await;
    assert_eq!(alice_welcome["t"], "welcome");
    assert_eq!(alice_welcome["proto"], 17);
    assert_eq!(alice_welcome["memberId"], ALICE);
    assert_eq!(alice_welcome["resumed"], false);
    assert_eq!(alice_welcome["grace"], 600);
    assert!(
        alice_welcome["instance"]
            .as_str()
            .is_some_and(|instance| !instance.is_empty())
    );
    assert!(alice_welcome.get("mediaUrl").is_none());
    let alice_token = alice_welcome["token"]
        .as_str()
        .expect("alice token")
        .to_owned();
    assert_eq!(alice_token.len(), 32);

    let welcome_state = &alice_welcome["state"];
    assert_eq!(welcome_state["t"], "state");
    assert_eq!(member_count(welcome_state), 1);
    let alice_view = member(welcome_state, ALICE).expect("alice in welcome state");
    assert_eq!(alice_view["name"], "alice");
    assert_eq!(alice_view["presence"], "in");
    assert!(alice_view.get("ready").is_none());
    assert!(alice_view.get("inSet").is_none());

    alice
        .wait_state("alice join state", |state| has_members(state, &[ALICE]))
        .await;
    let alice_join_feed = alice
        .wait_feed("alice join feed", |feed| {
            feed["action"] == "join" && feed["actorId"] == ALICE
        })
        .await;
    assert_eq!(alice_join_feed["actor"], "alice");

    let (bob, bob_welcome) = connect_and_hello(port, &hello("bob")).await;
    assert_eq!(bob_welcome["t"], "welcome");
    assert_eq!(bob_welcome["proto"], 17);
    assert_eq!(bob_welcome["memberId"], BOB);
    assert_eq!(bob_welcome["resumed"], false);
    let bob_token = bob_welcome["token"].as_str().expect("bob token").to_owned();
    assert_eq!(bob_token.len(), 32);
    assert_ne!(bob_token, alice_token);
    assert_eq!(member_count(&bob_welcome["state"]), 2);
    assert!(member(&bob_welcome["state"], ALICE).is_some());
    assert!(member(&bob_welcome["state"], BOB).is_some());

    let alice_sees_bob = alice
        .wait_state("alice sees bob join", |state| {
            has_members(state, &[ALICE, BOB])
        })
        .await;
    let bob_sees_both = bob
        .wait_state("bob sees both members", |state| {
            has_members(state, &[ALICE, BOB])
        })
        .await;
    for state in [&alice_sees_bob, &bob_sees_both] {
        assert_eq!(member_count(state), 2);
        for id in [ALICE, BOB] {
            let view = member(state, id).expect("member view");
            assert!(view.get("ready").is_none());
            assert!(view.get("inSet").is_none());
            assert_eq!(view["presence"], "in");
        }
    }
    let bob_join_feed = alice
        .wait_feed("alice sees bob join feed", |feed| {
            feed["action"] == "join" && feed["actorId"] == BOB
        })
        .await;
    assert_eq!(bob_join_feed["actor"], "bob");
    bob.wait_feed("bob join feed", |feed| {
        feed["action"] == "join" && feed["actorId"] == BOB
    })
    .await;

    let after_join = health(&http, port).await;
    assert_eq!(after_join["viewers"], 2);
    assert_eq!(after_join["bytesServed"], 0);

    // ---- protocol 16 hello: stable `err` version, then close 4010, and no
    // member/token is created
    let old = Client::connect(port).await;
    old.send_json(&old_hello());
    let refusal = old
        .wait_for("version refusal err", |frame| frame["t"] == "err")
        .await;
    assert_eq!(refusal["code"], "version");
    assert_eq!(refusal["for"], "hello");
    assert_eq!(refusal["min"], 17);
    assert_eq!(refusal["max"], 17);
    assert_eq!(refusal["server"], APP_VERSION);
    let refusal_message = refusal["message"].as_str().expect("refusal message");
    assert!(refusal_message.starts_with("proto mismatch: got 16"));
    assert_eq!(refusal_message, "proto mismatch: got 16, want 17..17");
    let refusal_close = old.wait_close("version refusal close").await;
    assert_eq!(refusal_close.code, Some(CloseCodes::VERSION));
    drop(old);
    assert_eq!(health(&http, port).await["viewers"], 2);

    // ---- chat: `chat` frame to everyone plus a textless `feed` chat line
    alice.send_json(&json!({"t": "chat", "text": "hello from alice"}));
    let alice_chat = alice
        .wait_for("alice chat echo", |frame| frame["t"] == "chat")
        .await;
    let bob_chat = bob
        .wait_for("bob chat broadcast", |frame| frame["t"] == "chat")
        .await;
    for chat in [&alice_chat, &bob_chat] {
        assert_eq!(chat["text"], "hello from alice");
        assert_eq!(chat["from"], "alice");
        assert_eq!(chat["fromId"], ALICE);
    }
    let alice_chat_feed = alice
        .wait_feed("alice chat feed", |feed| {
            feed["action"] == "chat" && feed["actorId"] == ALICE
        })
        .await;
    let bob_chat_feed = bob
        .wait_feed("bob chat feed", |feed| {
            feed["action"] == "chat" && feed["actorId"] == ALICE
        })
        .await;
    for feed in [&alice_chat_feed, &bob_chat_feed] {
        assert_eq!(feed["actor"], "alice");
        assert!(
            feed.get("text").is_none(),
            "the chat feed line does not repeat the text"
        );
    }

    // ---- presence away/in (no media up: coming back `in` is immediate)
    bob.send_json(&json!({"t": "presence", "state": "out", "reason": "manual"}));
    let alice_away = alice
        .wait_state("bob away state", |state| {
            member(state, BOB).is_some_and(|view| view["presence"] == "out")
        })
        .await;
    assert_eq!(
        member(&alice_away, BOB).expect("bob view")["presence"],
        "out"
    );
    bob.wait_state("bob away state on bob", |state| {
        member(state, BOB).is_some_and(|view| view["presence"] == "out")
    })
    .await;
    let away_feed = alice
        .wait_feed("away feed", |feed| {
            feed["action"] == "out" && feed["actorId"] == BOB
        })
        .await;
    assert_eq!(away_feed["actor"], "bob");
    assert!(
        away_feed.get("target").is_none(),
        "self-away names no target"
    );
    assert_eq!(away_feed["reason"], "");

    bob.send_json(&json!({"t": "presence", "state": "in", "reason": "manual"}));
    let alice_in = alice
        .wait_state("bob back in state", |state| {
            member(state, BOB).is_some_and(|view| view["presence"] == "in")
        })
        .await;
    assert_eq!(member(&alice_in, BOB).expect("bob view")["presence"], "in");
    bob.wait_state("bob back in state on bob", |state| {
        member(state, BOB).is_some_and(|view| view["presence"] == "in")
    })
    .await;
    let in_feed = alice
        .wait_feed("in feed", |feed| {
            feed["action"] == "in" && feed["actorId"] == BOB
        })
        .await;
    assert_eq!(in_feed["actor"], "bob");
    assert_eq!(in_feed["reason"], "");

    // ---- a link swap: the gate holds first for ready, then for buffer,
    // then plays once both are ready and buffered past `MIN_BUFFER_SECS`
    alice.send_json(&json!({
        "t": "swap",
        "media": {
            "name": "Test Movie.mkv",
            "size": 12_345,
            "duration": 600.0,
            "url": "http://127.0.0.1:1/not-fetched.mkv"
        }
    }));
    let alice_swap = alice
        .wait_state("alice swap state", |state| {
            media_name_is(state, "Test Movie.mkv")
        })
        .await;
    let bob_swap = bob
        .wait_state("bob swap state", |state| {
            media_name_is(state, "Test Movie.mkv")
        })
        .await;
    for state in [&alice_swap, &bob_swap] {
        assert_eq!(state["transport"], "held");
        assert_eq!(state["mediaId"], 2);
        assert_eq!(state["position"], 0.0);
        assert_eq!(state["media"]["name"], "Test Movie.mkv");
        assert_eq!(state["media"]["size"], 12_345);
        assert_eq!(state["media"]["duration"], 600.0);
        assert_eq!(state["media"]["url"], "http://127.0.0.1:1/not-fetched.mkv");
        assert_eq!(state["media"]["swapBy"], ALICE);
        assert!(state["media"].get("relay").is_none());
        assert_eq!(state["wish"], "pause");
        assert!(state.get("hold").is_none());
    }
    assert_eq!(alice_swap["eventId"], bob_swap["eventId"]);
    let bob_swap_feed = bob
        .wait_feed("bob swap feed", |feed| {
            feed["action"] == "swap" && feed["actorId"] == ALICE
        })
        .await;
    assert_eq!(bob_swap_feed["actor"], "alice");

    alice.send_json(&json!({"t":"play"}));
    let alice_ready_state = alice
        .wait_state("both ready, held for buffer", |state| {
            state["transport"] == "held" && state["hold"]["video"].is_array() && wants_play(state)
        })
        .await;
    let bob_ready_state = bob
        .wait_state("both ready, held for buffer", |state| {
            state["transport"] == "held" && state["hold"]["video"].is_array() && wants_play(state)
        })
        .await;
    for state in [&alice_ready_state, &bob_ready_state] {
        assert_eq!(member(state, ALICE).expect("alice view")["presence"], "in");
        assert_eq!(member(state, BOB).expect("bob view")["presence"], "in");
        assert!(state["hold"]["video"].is_array());
        assert_eq!(
            state["hold"]["video"]
                .as_array()
                .expect("hold members")
                .len(),
            2
        );
        assert_eq!(state["mediaId"], 2);
    }

    let ready_event = alice_ready_state["eventId"].as_i64().expect("eventId");
    let ready_media = alice_ready_state["mediaId"].as_i64().expect("mediaId");
    let report = json!({
        "t": "report",
        "position": 0.0,
        "buffered": 60.0,
        "eventId": ready_event,
        "duration": 600.0,
        "mediaId": ready_media
    });
    alice.send_json(&report);
    bob.send_json(&report);

    let alice_playing = alice
        .wait_state("alice sees playing", |state| {
            state["transport"] == "playing" && state.get("hold").is_none() && wants_play(state)
        })
        .await;
    let bob_playing = bob
        .wait_state("bob sees playing", |state| {
            state["transport"] == "playing" && state.get("hold").is_none() && wants_play(state)
        })
        .await;
    for state in [&alice_playing, &bob_playing] {
        assert_eq!(state["mediaId"], 2);
        assert_eq!(state["position"], 0.0);
        assert!(
            state["eventId"].as_i64().expect("eventId") > ready_event,
            "playing transition bumps eventId"
        );
        for id in [ALICE, BOB] {
            let view = member(state, id).expect("member view");
            assert!(view.get("ready").is_none());
            assert!(view["buffered"].as_f64().expect("buffered") >= 4.0);
        }
    }
    alice
        .wait_feed("resume feed", |feed| {
            feed["action"] == "resume" && feed["actorId"] == "server"
        })
        .await;

    alice.send_json(&json!({"t":"pause"}));
    let paused = |s: &Value| s["wish"] == "pause" && s["transport"] == "held";
    let alice_force_hold = alice.wait_state("pause", paused).await;
    let bob_force_hold = bob.wait_state("pause", paused).await;
    for state in [&alice_force_hold, &bob_force_hold] {
        assert!(state.get("hold").is_none());
        assert_eq!(state["mediaId"], 2);
    }
    let force_hold_feed = bob
        .wait_feed("force-hold feed", |feed| {
            feed["action"] == "pause" && feed["actorId"] == ALICE
        })
        .await;
    assert_eq!(force_hold_feed["actor"], "alice");

    // ---- seek propagates position, seekBy and seekSeq to both while held
    alice.send_json(&json!({"t": "seek", "position": 42.5, "seq": 7}));
    let alice_seek = alice
        .wait_state("alice seek state", |state| {
            approx_position(state, 42.5) && state["seekBy"] == ALICE && state["seekSeq"] == 7
        })
        .await;
    let bob_seek = bob
        .wait_state("bob seek state", |state| {
            approx_position(state, 42.5) && state["seekBy"] == ALICE && state["seekSeq"] == 7
        })
        .await;
    for state in [&alice_seek, &bob_seek] {
        assert_eq!(state["transport"], "held");
        assert_eq!(state["mediaId"], 2);
        assert!(
            state["eventId"].as_i64().expect("eventId")
                > alice_force_hold["eventId"].as_i64().expect("eventId")
        );
    }
    let seek_feed = bob
        .wait_feed("seek feed", |feed| {
            feed["action"] == "seek" && feed["actorId"] == ALICE
        })
        .await;
    assert_eq!(seek_feed["actor"], "alice");

    // ---- force play (all ready) resumes from the seeked position
    alice.send_json(&json!({"t":"play"}));
    let alice_resumed = alice
        .wait_state("alice force-play state", |state| {
            state["transport"] == "playing" && wants_play(state) && approx_position(state, 42.5)
        })
        .await;
    let bob_resumed = bob
        .wait_state("bob force-play state", |state| {
            state["transport"] == "playing" && wants_play(state) && approx_position(state, 42.5)
        })
        .await;
    for state in [&alice_resumed, &bob_resumed] {
        assert!(state.get("hold").is_none());
        assert_eq!(state["mediaId"], 2);
        assert!(
            state["eventId"].as_i64().expect("eventId")
                > alice_seek["eventId"].as_i64().expect("eventId")
        );
    }

    // ---- hosted local file: set_local_file + swap naming it; the state
    // media carries name/size/duration, and the `/m/...` URL serves Range
    let hosted_name = "ep 2.mkv";
    let hosted_bytes: Vec<u8> = (0..4096).map(|index| (index % 251) as u8).collect();
    let hosted_size = i64::try_from(hosted_bytes.len()).expect("file size fits i64");
    let hosted_path = dir.path().join(hosted_name);
    std::fs::write(&hosted_path, &hosted_bytes).expect("write hosted file");
    assert!(!server.set_local_file(dir.path().join("missing.mkv")).await);
    assert!(server.set_local_file(&hosted_path).await);
    let hosted_session = server.session_media().expect("hosted session media");
    assert_eq!(hosted_session.name, hosted_name);
    assert_eq!(hosted_session.size, hosted_size);
    assert_eq!(hosted_session.file.as_deref(), Some(hosted_path.as_path()));

    alice.send_json(&json!({
        "t": "swap",
        "media": {
            "name": hosted_name,
            "size": hosted_size,
            "duration": 45.0
        }
    }));
    let alice_hosted = alice
        .wait_state("alice hosted swap state", |state| {
            media_name_is(state, hosted_name)
                && state["transport"] == "held"
                && state["mediaId"] == 3
                && state["media"]["duration"] == 45.0
        })
        .await;
    let bob_hosted = bob
        .wait_state("bob hosted swap state", |state| {
            media_name_is(state, hosted_name)
                && state["transport"] == "held"
                && state["mediaId"] == 3
                && state["media"]["duration"] == 45.0
        })
        .await;
    for state in [&alice_hosted, &bob_hosted] {
        assert_eq!(state["mediaId"], 3);
        assert_eq!(state["media"]["name"], hosted_name);
        assert_eq!(state["media"]["size"], hosted_size);
        assert_eq!(state["media"]["duration"], 45.0);
        assert!(
            state["media"].get("url").is_none(),
            "a host-file media has no url in state; clients build /m/..."
        );
        assert!(state["media"].get("relay").is_none());
        assert_eq!(state["media"]["swapBy"], ALICE);
        assert_eq!(state["transport"], "held");
        assert_eq!(state["position"], 0.0);
        assert!(state["hold"]["video"].is_array());
        assert!(wants_play(state), "swap keeps ready flags");
        for id in [ALICE, BOB] {
            assert_eq!(member(state, id).expect("member view")["buffered"], 0.0);
        }
    }

    let origin = format!("http://127.0.0.1:{port}");
    let state_media_name = alice_hosted["media"]["name"]
        .as_str()
        .expect("hosted media name");
    let hosted_url = media_url(&origin, "default", &alice_token, state_media_name);
    assert_eq!(
        hosted_url,
        format!("{origin}/m/default/{alice_token}/ep%202.mkv")
    );

    let range_response = tokio::time::timeout(
        WAIT,
        http.get(hosted_url.as_str())
            .header("range", "bytes=100-199")
            .send(),
    )
    .await
    .expect("range request timed out")
    .expect("range request failed");
    assert_eq!(range_response.status().as_u16(), 206);
    assert_eq!(
        range_response
            .headers()
            .get("accept-ranges")
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        range_response
            .headers()
            .get("content-range")
            .and_then(|value| value.to_str().ok()),
        Some("bytes 100-199/4096")
    );
    assert_eq!(
        range_response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok()),
        Some("100")
    );
    assert_eq!(
        range_response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("video/x-matroska")
    );
    let range_body = tokio::time::timeout(WAIT, range_response.bytes())
        .await
        .expect("range body timed out")
        .expect("range body failed");
    let range_slice: &[u8] = range_body.as_ref();
    assert_eq!(range_slice, &hosted_bytes[100..200]);

    let after_range = health(&http, port).await;
    assert_eq!(after_range["viewers"], 2);
    assert_eq!(after_range["bytesServed"], 100);

    // ---- Up next: add (end and next), skip, play, remove
    bob.send_json(&json!({
        "t": "queue",
        "op": "add",
        "at": "end",
        "item": {
            "media": {
                "name": "Queue One",
                "size": 0,
                "duration": 0,
                "url": "https://example.com/one.mp4"
            },
            "how": "direct",
            "title": "Queue One",
            "sub": "Example"
        }
    }));
    let alice_queue_one = alice
        .wait_state("alice sees queue one", |state| {
            state["queue"]
                .as_array()
                .is_some_and(|queue| queue.len() == 1)
                && state["queue"][0]["title"] == "Queue One"
        })
        .await;
    let bob_queue_one = bob
        .wait_state("bob sees queue one", |state| {
            state["queue"]
                .as_array()
                .is_some_and(|queue| queue.len() == 1)
                && state["queue"][0]["title"] == "Queue One"
        })
        .await;
    for state in [&alice_queue_one, &bob_queue_one] {
        let item = &state["queue"][0];
        assert_eq!(item["title"], "Queue One");
        assert_eq!(item["sub"], "Example");
        assert_eq!(item["how"], "direct");
        assert_eq!(item["media"]["name"], "Queue One");
        assert_eq!(item["media"]["url"], "https://example.com/one.mp4");
        assert_eq!(item["by"], BOB);
        assert_eq!(item["byName"], "bob");
        assert!(item["id"].as_str().is_some_and(|id| id.starts_with('q')));
        assert!(
            state.get("queuePlay").is_none(),
            "with media up an add is not requested at once"
        );
    }
    let first_id = alice_queue_one["queue"][0]["id"]
        .as_str()
        .expect("first queue id")
        .to_owned();
    let queue_one_feed = alice
        .wait_feed("queue-add feed (one)", |feed| {
            feed["action"] == "queue-add" && feed["actorId"] == BOB && feed["target"] == "Queue One"
        })
        .await;
    assert_eq!(queue_one_feed["actor"], "bob");

    alice.send_json(&json!({
        "t": "queue",
        "op": "add",
        "at": "next",
        "item": {
            "media": {
                "name": "Queue Two",
                "size": 0,
                "duration": 0,
                "url": "https://example.com/two.mp4"
            },
            "how": "direct",
            "title": "Queue Two"
        }
    }));
    let alice_queue_two = alice
        .wait_state("alice sees queue two", |state| {
            state["queue"]
                .as_array()
                .is_some_and(|queue| queue.len() == 2)
                && state["queue"][0]["title"] == "Queue Two"
                && state["queue"][1]["title"] == "Queue One"
        })
        .await;
    let bob_queue_two = bob
        .wait_state("bob sees queue two", |state| {
            state["queue"]
                .as_array()
                .is_some_and(|queue| queue.len() == 2)
                && state["queue"][0]["title"] == "Queue Two"
                && state["queue"][1]["title"] == "Queue One"
        })
        .await;
    for state in [&alice_queue_two, &bob_queue_two] {
        let item = &state["queue"][0];
        assert_eq!(item["title"], "Queue Two");
        assert_eq!(item["by"], ALICE);
        assert_eq!(item["byName"], "alice");
        assert_eq!(state["queue"][1]["id"], first_id.as_str());
    }
    let second_id = alice_queue_two["queue"][0]["id"]
        .as_str()
        .expect("second queue id")
        .to_owned();
    assert_ne!(second_id, first_id);
    let queue_two_feed = bob
        .wait_feed("queue-add feed (two)", |feed| {
            feed["action"] == "queue-add"
                && feed["actorId"] == ALICE
                && feed["target"] == "Queue Two"
        })
        .await;
    assert_eq!(queue_two_feed["actor"], "alice");

    // skip asks for the first item (`Queue Two`, added at `next`).
    alice.send_json(&json!({"t": "queue", "op": "skip"}));
    let alice_skipped = alice
        .wait_state("alice sees skip request", |state| {
            state["queuePlay"] == second_id.as_str()
        })
        .await;
    let bob_skipped = bob
        .wait_state("bob sees skip request", |state| {
            state["queuePlay"] == second_id.as_str()
        })
        .await;
    for state in [&alice_skipped, &bob_skipped] {
        assert_eq!(state["queuePlay"], second_id.as_str());
        assert_eq!(state["queue"][0]["id"], second_id.as_str());
        assert_eq!(state["queue"][1]["id"], first_id.as_str());
    }

    // play moves the requested item first and asks for it.
    bob.send_json(&json!({"t": "queue", "op": "play", "id": first_id.as_str()}));
    let alice_played = alice
        .wait_state("alice sees queue play", |state| {
            state["queuePlay"] == first_id.as_str()
                && state["queue"][0]["id"] == first_id.as_str()
                && state["queue"][1]["id"] == second_id.as_str()
        })
        .await;
    let bob_played = bob
        .wait_state("bob sees queue play", |state| {
            state["queuePlay"] == first_id.as_str()
                && state["queue"][0]["id"] == first_id.as_str()
                && state["queue"][1]["id"] == second_id.as_str()
        })
        .await;
    for state in [&alice_played, &bob_played] {
        assert_eq!(state["queue"][0]["title"], "Queue One");
        assert_eq!(state["queue"][1]["title"], "Queue Two");
    }

    alice.send_json(&json!({
        "t": "queue",
        "op": "remove",
        "id": first_id.as_str()
    }));
    let alice_removed_one = alice
        .wait_state("alice sees queue remove one", |state| {
            state["queue"]
                .as_array()
                .is_some_and(|queue| queue.len() == 1 && queue[0]["id"] == second_id.as_str())
                && state.get("queuePlay").is_none()
        })
        .await;
    let bob_removed_one = bob
        .wait_state("bob sees queue remove one", |state| {
            state["queue"]
                .as_array()
                .is_some_and(|queue| queue.len() == 1 && queue[0]["id"] == second_id.as_str())
                && state.get("queuePlay").is_none()
        })
        .await;
    for state in [&alice_removed_one, &bob_removed_one] {
        assert_eq!(state["queue"][0]["title"], "Queue Two");
    }
    let remove_one_feed = bob
        .wait_feed("queue-remove feed (one)", |feed| {
            feed["action"] == "queue-remove"
                && feed["actorId"] == ALICE
                && feed["target"] == "Queue One"
        })
        .await;
    assert_eq!(remove_one_feed["actor"], "alice");

    bob.send_json(&json!({
        "t": "queue",
        "op": "remove",
        "id": second_id.as_str()
    }));
    let alice_empty_queue = alice
        .wait_state("alice sees empty queue", |state| {
            state.get("queue").is_none() && media_name_is(state, hosted_name)
        })
        .await;
    let bob_empty_queue = bob
        .wait_state("bob sees empty queue", |state| {
            state.get("queue").is_none() && media_name_is(state, hosted_name)
        })
        .await;
    assert!(alice_empty_queue.get("queue").is_none());
    assert!(bob_empty_queue.get("queue").is_none());
    let remove_two_feed = bob
        .wait_feed("queue-remove feed (two)", |feed| {
            feed["action"] == "queue-remove"
                && feed["actorId"] == BOB
                && feed["target"] == "Queue Two"
        })
        .await;
    assert_eq!(remove_two_feed["actor"], "bob");

    // ---- leaving: `bye` removes the member from state/party, sends a
    // `leave` feed line (reason `bye`), forgets its token and closes 1000
    alice.send_json(&json!({"t": "bye"}));
    let alice_close = alice.wait_close("alice bye close").await;
    assert_eq!(alice_close.code, Some(CloseCodes::LEFT));
    let bob_after_alice = bob
        .wait_state("bob sees alice leave", |state| {
            member_count(state) == 1
                && member(state, BOB).is_some()
                && member(state, ALICE).is_none()
        })
        .await;
    assert_eq!(member_count(&bob_after_alice), 1);
    assert!(member(&bob_after_alice, ALICE).is_none());
    let leave_feed = bob
        .wait_feed("leave feed for alice", |feed| {
            feed["action"] == "leave" && feed["actorId"] == ALICE && feed["reason"] == "bye"
        })
        .await;
    assert_eq!(leave_feed["actor"], "alice");
    assert_eq!(health(&http, port).await["viewers"], 1);

    bob.send_json(&json!({"t": "bye"}));
    let bob_close = bob.wait_close("bob bye close").await;
    assert_eq!(bob_close.code, Some(CloseCodes::LEFT));
    let final_health = health(&http, port).await;
    assert_eq!(final_health["ok"], true);
    assert_eq!(final_health["viewers"], 0);

    drop(http);
    server.stop().await;
    assert!(!server.is_running());
}

#[tokio::test]
async fn room_captions_replay_and_withdraw() {
    let mut server = SyncServer::with_options(
        AppConfig::new(0, SECRET, SERVER_NAME),
        SyncServerOptions {
            loopback_only: true,
            ..Default::default()
        },
    );
    server.start().await.unwrap();
    let port = server.bound_port();
    let capable = |name: &str| {
        let mut h = hello(name);
        h["liveCaptions"] = json!(true);
        h
    };
    let (alice, welcome) = connect_and_hello(port, &capable("alice")).await;
    assert_eq!(welcome["liveCaptions"], true);
    let (bob, _) = connect_and_hello(port, &capable("bob")).await;
    let (legacy, old) = connect_and_hello(port, &hello("old")).await;
    assert!(old.get("liveCaptions").is_none());
    let swap = |name: &str| {
        json!({"t":"swap","media":{"name":name,"duration":600,
        "url":format!("https://example.org/{name}.mp4")}})
    };
    alice.send_json(&swap("first"));
    bob.wait_state("first", |s| s["mediaId"] == 2).await;
    let mut frame = json!({"t":"captions","mediaId":2,"fromId":"spoof","cues":[[0,2000,"First"]]});
    alice.send_json(&json!({"t":"captions","mediaId":2,"cues":[[5,2,"invalid"]]}));
    alice.send_json(&frame);
    let first = bob
        .wait_for("live captions", |f| f["t"] == "captions")
        .await;
    assert_eq!(first["fromId"], ALICE);
    assert_eq!(first["cues"], frame["cues"]);
    let (late, _) = connect_and_hello(port, &capable("late")).await;
    assert_eq!(
        late.wait_for("replay", |f| f["t"] == "captions").await,
        first
    );
    let clear = json!({"t":"captions","mediaId":2,"cues":[]});
    bob.send_json(&clear);
    bob.send_json(&json!({"t":"ping","c":1}));
    bob.wait_for("ordered", |f| f["t"] == "pong").await;
    frame["cues"]
        .as_array_mut()
        .unwrap()
        .push(json!([2000, 4000, "Second"]));
    alice.send_json(&frame);
    assert_eq!(
        late.wait_for("updated", |f| f["t"] == "captions").await["cues"],
        frame["cues"]
    );
    alice.send_json(&clear);
    assert_eq!(
        late.wait_for("withdrawn", |f| f["t"] == "captions").await["cues"],
        json!([])
    );
    alice.send_json(&frame);
    late.wait_for("published again", |f| f["t"] == "captions")
        .await;
    alice.send_json(&swap("second"));
    alice.wait_state("second", |s| s["mediaId"] == 3).await;
    alice.send_json(&frame);
    alice.send_json(&json!({"t":"ping","c":2}));
    alice.wait_for("ordered", |f| f["t"] == "pong").await;
    let (next, _) = connect_and_hello(port, &capable("next")).await;
    for peer in [&legacy, &next] {
        peer.send_json(&json!({"t":"ping","c":3}));
        peer.wait_for("ordered", |f| f["t"] == "pong").await;
        assert!(
            !peer
                .inbox
                .lock()
                .unwrap()
                .frames
                .iter()
                .any(|f| f["t"] == "captions")
        );
    }
    server.stop().await;
}
