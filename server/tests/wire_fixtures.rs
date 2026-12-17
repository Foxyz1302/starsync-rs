//! Cross-check the server's protocol 17 wire shapes against the client
//! fixtures in `fixtures/wire/` (captured from the Flutter protocol).

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use starsync_core::protocol::parse_server_frame_str;
use starsync_server::hub::{ServerHub, ServerHubOptions, SessionMap};
use starsync_server::sync_server::health_json;

const WELCOME: &str = include_str!("../../fixtures/wire/welcome.json");
const STATE: &str = include_str!("../../fixtures/wire/state.json");
const PONG: &str = include_str!("../../fixtures/wire/pong.json");
const ERR_SECRET: &str = include_str!("../../fixtures/wire/err-secret.json");
const HEALTH: &str = include_str!("../../fixtures/wire/health.json");

#[test]
fn server_frames_parse_and_round_trip_the_client_fixtures() {
    for (name, text) in [
        ("welcome", WELCOME),
        ("state", STATE),
        ("pong", PONG),
        ("err-secret", ERR_SECRET),
    ] {
        let original: Value = serde_json::from_str(text).expect("fixture JSON");
        let frame = parse_server_frame_str(text)
            .into_frame()
            .unwrap_or_else(|| panic!("{name} fixture did not parse"));
        assert_eq!(frame.to_json(), original, "{name} fixture round-trips");
    }
}

#[test]
fn health_json_matches_the_client_fixture() {
    let mut hub = ServerHub::with_options(SessionMap::new(), "shh", ServerHubOptions::default());
    hub.session_mut()
        .issue_token("Probe", "")
        .expect("issue viewer token");
    let start = DateTime::parse_from_rfc3339("2026-12-16T19:30:13.933985Z")
        .expect("fixture time")
        .with_timezone(&Utc);
    let now = start + Duration::seconds(31);
    let body = health_json(&hub, "probe", Some(start), now);
    let fixture: Value = serde_json::from_str(HEALTH).expect("health fixture JSON");
    assert_eq!(body, fixture);
}
