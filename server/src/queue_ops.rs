// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/queue_ops.rs
//! `queue` messages (Up next, see PROTOCOL.md "Queue"): what an added item
//! may carry, and the ops applied to the engine's queue.
//!
//! Port of `packages/server/lib/src/queue_ops.dart`. The Dart function
//! takes the hub and the socket; here the hub passes the engine, the
//! session's password state and a `who` label, and gets back what to send
//! and log, so this module stays independent of the socket layer (see
//! [`QueueOutcome`]).

use serde_json::Value;
use starsync_core::constants::RelayConstants;
use starsync_core::errors::ProtocolException;
#[cfg(test)]
use starsync_core::protocol::ErrCode;
use starsync_core::protocol::{ErrorFrame, HelloMedia, MediaRelay};
use starsync_core::queue::{QueueHow, QueueIntent, QueueItem, clean_queue_text};
use starsync_core::sync_engine::{SyncEngine, decode_picture};

use crate::state::{err_frame, sanitize_jellyfin_ref, sanitize_media_name};

/// An added item as the server keeps it: names cleaned like a swap's, how
/// it plays checked against what it carries, a server-fetched link's URL
/// taken out ([`private_url`](CleanQueueAdd::private_url): never
/// broadcast).
#[derive(Debug, Clone)]
pub struct CleanQueueAdd {
    pub item: QueueItem,
    /// A `server` item's link; the engine keeps it to itself.
    pub private_url: Option<String>,
}

/// One `queue` message applied: what the hub does with it
/// (`handleQueueIntent`'s sends and log lines, gathered).
#[derive(Debug, Clone, Default)]
pub struct QueueOutcome {
    /// The queue (or countdown) changed: the hub syncs its warm relay and
    /// broadcasts a state (`hub.changed()`).
    pub changed: bool,
    /// A refused `add`: this `err` goes to the sender (the socket stays
    /// open) and nothing changed.
    pub refused: Option<ErrorFrame>,
    /// The hub's log line, `who` label included.
    pub log: Option<String>,
}

/// Whether `url` is a link the server or every member can open
/// (`_httpUrl`): parseable, `http`/`https`, with a host.
fn http_url(url: Option<&str>) -> bool {
    let Some(url) = url else {
        return false;
    };
    match url::Url::parse(url) {
        Ok(u) => {
            let http = u.scheme() == "http" || u.scheme() == "https";
            http && !u.host_str().unwrap_or_default().is_empty()
        }
        Err(_) => false,
    }
}

/// An adder-only item's `key`: 8 to 64 of `[A-Za-z0-9_-]` (the Dart
/// `_key` regex `^[A-Za-z0-9_-]{8,64}$`). It never leaves its app.
pub fn valid_queue_key(key: &str) -> bool {
    (8..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Checks what an added item may carry and rebuilds it as the server
/// keeps it (`cleanQueueAdd`). Throws [`ProtocolException`] with the
/// reason for the sender (the hub answers `err` `bad message: ...`).
pub fn clean_queue_add(
    raw: &QueueItem,
    server_has_password: bool,
) -> Result<CleanQueueAdd, ProtocolException> {
    let media = &raw.media;
    let mut name = sanitize_media_name(&media.name);
    let r#ref = media.jellyfin.as_ref();
    let item;
    let mut private_url: Option<String> = None;
    if r#ref.is_some() || raw.how == QueueHow::Jellyfin {
        let clean = r#ref.and_then(sanitize_jellyfin_ref);
        let Some(clean) = clean else {
            return Err(ProtocolException::new("bad queue item"));
        };
        if name.is_empty() {
            name = clean.title.clone();
        }
        item = QueueItem::new(
            HelloMedia {
                live: Default::default(),
                name,
                size: 0,
                duration: 0.0,
                url: None,
                jellyfin: Some(clean),
                relay: None,
                r#ref: media.r#ref.clone(),
            },
            QueueHow::Jellyfin,
            "",
        );
    } else {
        match raw.how {
            QueueHow::Direct => {
                if !http_url(media.url.as_deref()) {
                    return Err(ProtocolException::new("a queued link needs an http(s) url"));
                }
                item = QueueItem::new(
                    HelloMedia {
                        live: Default::default(),
                        name,
                        size: 0,
                        duration: 0.0,
                        url: media.url.clone(),
                        jellyfin: None,
                        relay: None,
                        r#ref: media.r#ref.clone(),
                    },
                    raw.how,
                    "",
                );
            }
            QueueHow::Server => {
                if !http_url(media.url.as_deref()) {
                    return Err(ProtocolException::new("relay fetch needs an http(s) url"));
                }
                if !server_has_password {
                    return Err(ProtocolException::new(
                        "server fetch needs a server password",
                    ));
                }
                private_url = media.url.clone();
                item = QueueItem::new(
                    HelloMedia {
                        live: Default::default(),
                        name,
                        size: 0,
                        duration: 0.0,
                        url: None,
                        jellyfin: None,
                        relay: Some(MediaRelay {
                            fetch: true,
                            ..MediaRelay::default()
                        }),
                        r#ref: media.r#ref.clone(),
                    },
                    raw.how,
                    "",
                );
            }
            QueueHow::Through | QueueHow::File => {
                if !valid_queue_key(&raw.key) {
                    return Err(ProtocolException::new("a queued item of yours needs a key"));
                }
                item = QueueItem::new(
                    HelloMedia {
                        live: Default::default(),
                        name,
                        size: media.size.max(0),
                        duration: 0.0,
                        url: None,
                        jellyfin: None,
                        relay: None,
                        r#ref: media.r#ref.clone(),
                    },
                    raw.how,
                    "",
                )
                .copy_with(
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(raw.key.clone()),
                    None,
                    None,
                );
            }
            // A ref-less `jellyfin` item never gets here (the outer `if`),
            // but the Dart switch refuses it all the same.
            QueueHow::Jellyfin => {
                return Err(ProtocolException::new("bad queue item"));
            }
        }
    }
    let mut title = clean_queue_text(&sanitize_media_name(&raw.title));
    if title.is_empty() {
        title = clean_queue_text(if item.media.name.is_empty() {
            "media"
        } else {
            &item.media.name
        });
    }
    Ok(CleanQueueAdd {
        item: item.copy_with(
            None,
            None,
            Some(title),
            Some(clean_queue_text(&sanitize_media_name(&raw.sub))),
            Some(raw.duration),
            None,
            None,
            None,
            None,
            Some(raw.auto),
            Some(if raw.auto { raw.for_media } else { 0 }),
        ),
        private_url,
    })
}

/// Applies one `queue` message from `token` (`handleQueueIntent`): the op
/// on the engine's queue, a refusal for the sender (`err`, socket stays
/// open) and the hub's log line. A [`ProtocolException`] (a frame that is
/// not a queue message, or [`clean_queue_add`] refusing what it carries)
/// goes to the sender as `err` `bad message: ...` — the caller's catch.
///
/// `who` is the hub's `who(token)` for the log (`name (id)`).
pub fn handle_queue_intent(
    engine: &mut SyncEngine,
    server_has_password: bool,
    token: &str,
    who: &str,
    decoded: &Value,
) -> Result<QueueOutcome, ProtocolException> {
    let intent = QueueIntent::from_json(decoded)?;
    let mut outcome = QueueOutcome::default();
    let mut changed = false;
    match intent.op.as_str() {
        "add" => {
            let raw = intent
                .item
                .as_ref()
                .ok_or_else(|| ProtocolException::new("queue add needs an item"))?;
            let cleaned = clean_queue_add(raw, server_has_password)?;
            let thumb = if intent.thumb.is_empty() {
                None
            } else {
                decode_picture(&intent.thumb, RelayConstants::MAX_POSTER_BYTES)
            };
            let refused = engine.apply_queue_add_at(
                token,
                cleaned.item.clone(),
                intent.next,
                cleaned.private_url,
                thumb,
            );
            match refused {
                Some(refusal) => {
                    outcome.log = Some(format!(
                        "{who}: add \"{}\" ({}) refused: {}",
                        cleaned.item.title,
                        cleaned.item.how.name(),
                        refusal.message
                    ));
                    outcome.refused = Some(err_frame(
                        refusal.code,
                        refusal.message.clone(),
                        Some("queue"),
                    ));
                }
                None => {
                    let extra = if cleaned.item.auto {
                        format!(", continues media {}", cleaned.item.for_media)
                    } else if intent.next {
                        ", next".to_string()
                    } else {
                        String::new()
                    };
                    outcome.log = Some(format!(
                        "{who}: add \"{}\" ({}{})",
                        cleaned.item.title,
                        cleaned.item.how.name(),
                        extra
                    ));
                    changed = true;
                }
            }
        }
        "move" => {
            changed = engine.apply_queue_move(token, &intent.id, intent.to);
        }
        "remove" => {
            changed = engine.apply_queue_remove_with_reason(token, &intent.id, &intent.why);
        }
        "play" => {
            changed = engine.apply_queue_play(token, &intent.id);
        }
        "skip" => {
            changed = engine.apply_queue_play(token, "");
        }
        "cancel" => {
            changed = engine.apply_queue_cancel(token);
        }
        other => {
            // `QueueIntent::from_json` only yields the six known ops.
            return Err(ProtocolException::new(format!("unknown queue op {other}")));
        }
    }
    if intent.op != "add" {
        outcome.log = Some(format!(
            "{who}: {}{}{}{}",
            intent.op,
            if intent.id.is_empty() {
                String::new()
            } else {
                format!(" {}", intent.id)
            },
            if intent.op == "move" {
                format!(" to {}", intent.to)
            } else {
                String::new()
            },
            if changed {
                String::new()
            } else {
                " (no change)".to_string()
            }
        ));
    }
    outcome.changed = changed;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use serde_json::json;
    use starsync_core::queue::{EngineQueue, QUEUE_OPS};
    use starsync_core::sync_engine::SyncEngine;

    fn link_item(title: &str, url: &str, how: QueueHow) -> QueueItem {
        QueueItem::new(
            HelloMedia {
                live: Default::default(),
                name: url.to_string(),
                size: 0,
                duration: 0.0,
                url: Some(url.to_string()),
                jellyfin: None,
                relay: None,
                r#ref: None,
            },
            how,
            title,
        )
    }

    fn plain_item(name: &str, size: i64, how: QueueHow) -> QueueItem {
        QueueItem::new(HelloMedia::new(name, size, 0.0), how, "")
    }

    fn intent_json(intent: QueueIntent) -> Value {
        intent.to_json_value()
    }

    fn engine_with_member() -> (SyncEngine, String) {
        let mut engine = SyncEngine::new();
        engine.apply_join("token-alice", "alice", "");
        (engine, "token-alice".to_string())
    }

    // ------------------------------------------------------------- clean

    #[test]
    fn direct_add_keeps_the_link_and_cleans_the_name() {
        let raw = link_item(
            "A video",
            "https://example.com/v?token=secret",
            QueueHow::Direct,
        );
        let cleaned = clean_queue_add(&raw, true).expect("clean");
        assert_eq!(cleaned.private_url, None);
        assert_eq!(cleaned.item.how, QueueHow::Direct);
        // The name was a URL: reduced to its last segment, query dropped.
        assert_eq!(cleaned.item.media.name, "v");
        assert_eq!(
            cleaned.item.media.url.as_deref(),
            Some("https://example.com/v?token=secret")
        );
        assert_eq!(cleaned.item.title, "A video");
        assert_eq!(cleaned.item.media.size, 0);
        assert_eq!(cleaned.item.media.relay, None);
    }

    #[test]
    fn direct_add_needs_an_http_url() {
        let raw = link_item("v", "ftp://example.com/v", QueueHow::Direct);
        let err = clean_queue_add(&raw, true).expect_err("no ftp");
        assert_eq!(err.message, "a queued link needs an http(s) url");
        let raw = link_item("v", "", QueueHow::Direct);
        let err = clean_queue_add(&raw, true).expect_err("no url");
        assert_eq!(err.message, "a queued link needs an http(s) url");
        let raw = link_item("v", "not a url", QueueHow::Direct);
        assert!(clean_queue_add(&raw, true).is_err());
    }

    #[test]
    fn server_add_takes_the_url_for_itself_and_needs_a_password() {
        let raw = link_item(
            "A video",
            "https://example.com/v?token=secret",
            QueueHow::Server,
        );
        // No password: refused before anything else.
        let err = clean_queue_add(&raw, false).expect_err("open server");
        assert_eq!(err.message, "server fetch needs a server password");
        let cleaned = clean_queue_add(&raw, true).expect("clean");
        // The link never broadcasts; the item says "the server fetches".
        assert_eq!(
            cleaned.private_url.as_deref(),
            Some("https://example.com/v?token=secret")
        );
        assert_eq!(cleaned.item.media.url, None);
        assert_eq!(cleaned.item.media.relay.expect("fetch relay").fetch, true);
        assert_eq!(cleaned.item.how, QueueHow::Server);
    }

    #[test]
    fn server_add_needs_an_http_url_too() {
        let raw = link_item("v", "file:///home/me/f.mkv", QueueHow::Server);
        let err = clean_queue_add(&raw, true).expect_err("no file scheme");
        assert_eq!(err.message, "relay fetch needs an http(s) url");
    }

    #[test]
    fn adder_only_items_need_a_key_and_drop_their_path() {
        let mut raw = QueueItem::new(
            HelloMedia {
                live: Default::default(),
                name: "f.mkv".to_string(),
                size: 10,
                duration: 0.0,
                url: Some("file:///home/me/f.mkv".to_string()),
                jellyfin: None,
                relay: None,
                r#ref: None,
            },
            QueueHow::File,
            "f",
        );
        // No key: refused (queue_test: 'a bad add answers the sender').
        let err = clean_queue_add(&raw, true).expect_err("no key");
        assert_eq!(err.message, "a queued item of yours needs a key");
        raw.key = "short".to_string();
        assert!(clean_queue_add(&raw, true).is_err(), "under 8 chars");
        raw.key = "k1234567890".to_string();
        let cleaned = clean_queue_add(&raw, true).expect("clean");
        // An adder-only item carries no path or link (queue_test).
        assert_eq!(cleaned.item.media.url, None);
        assert_eq!(cleaned.item.key, "k1234567890");
        assert_eq!(cleaned.item.how, QueueHow::File);
        assert_eq!(cleaned.item.media.size, 10);
        // A negative size clamps to 0 (Dart: `media.size < 0 ? 0 : size`).
        raw.media.size = -5;
        let cleaned = clean_queue_add(&raw, true).expect("clean");
        assert_eq!(cleaned.item.media.size, 0);
        // The key rule is exact: 64 of the set is fine, 65 and others are not.
        raw.key = "a".repeat(64);
        assert!(clean_queue_add(&raw, true).is_ok());
        raw.key = "a".repeat(65);
        assert!(clean_queue_add(&raw, true).is_err());
        raw.key = "has space!".to_string();
        assert!(clean_queue_add(&raw, true).is_err());
    }

    #[test]
    fn jellyfin_adds_clean_the_ref_and_take_its_title() {
        let mut raw = plain_item("", 0, QueueHow::Jellyfin);
        // No ref at all: a bad queue item.
        let err = clean_queue_add(&raw, true).expect_err("no ref");
        assert_eq!(err.message, "bad queue item");
        raw.media.jellyfin = Some(starsync_core::protocol::JellyfinRef::new(
            "server1", "item-2",
        ));
        raw.media.jellyfin.as_mut().expect("ref").title = "Episode 6".to_string();
        let cleaned = clean_queue_add(&raw, true).expect("clean");
        assert_eq!(cleaned.item.how, QueueHow::Jellyfin);
        assert_eq!(cleaned.item.media.jellyfin.expect("ref").title, "Episode 6");
        assert_eq!(
            cleaned.item.title, "Episode 6",
            "empty name takes the title"
        );
        assert_eq!(cleaned.item.media.url, None, "a ref carries no url");
        // Unusable ref ids: bad queue item.
        raw.media.jellyfin = Some(starsync_core::protocol::JellyfinRef::new("bad!", "i"));
        assert_eq!(
            clean_queue_add(&raw, true).expect_err("bad ids").message,
            "bad queue item"
        );
    }

    #[test]
    fn titles_fall_back_and_are_cut_to_the_cap() {
        let raw = plain_item("", 0, QueueHow::Direct);
        // No url: refused before the title fallback matters.
        assert!(clean_queue_add(&raw, true).is_err());
        // Title from the media's name (the cleaned link's last segment).
        let raw = link_item("", "https://example.com/v.mp4", QueueHow::Direct);
        let cleaned = clean_queue_add(&raw, true).expect("clean");
        assert_eq!(cleaned.item.title, "v.mp4");
        // Nothing at all to name it: `media`.
        let raw = QueueItem::new(
            HelloMedia {
                live: Default::default(),
                name: String::new(),
                size: 0,
                duration: 0.0,
                url: Some("https://example.com/v.mp4".to_string()),
                jellyfin: None,
                relay: None,
                r#ref: None,
            },
            QueueHow::Direct,
            "",
        );
        let cleaned = clean_queue_add(&raw, true).expect("clean");
        assert_eq!(
            cleaned.item.media.name, "",
            "the link itself is not the name"
        );
        assert_eq!(cleaned.item.title, "media");
        // Long titles and subs are cut to 200 characters, on one line.
        let mut long = link_item(
            &"x".repeat(300),
            "https://example.com/v.mp4",
            QueueHow::Direct,
        );
        long.sub = "y ".repeat(120);
        let cleaned = clean_queue_add(&long, true).expect("clean");
        assert_eq!(cleaned.item.title.chars().count(), 200);
        assert_eq!(cleaned.item.sub.chars().count(), 200);
    }

    #[test]
    fn auto_adds_keep_for_media_only_when_auto() {
        let mut raw = link_item("Next ep", "https://example.com/e2.mp4", QueueHow::Direct);
        raw.auto = true;
        raw.for_media = 7;
        let cleaned = clean_queue_add(&raw, true).expect("clean");
        assert!(cleaned.item.auto);
        assert_eq!(cleaned.item.for_media, 7);
        // Not auto: `for` is forced back to 0 (Dart: `auto ? forMedia : 0`).
        raw.auto = false;
        raw.for_media = 7;
        let cleaned = clean_queue_add(&raw, true).expect("clean");
        assert!(!cleaned.item.auto);
        assert_eq!(cleaned.item.for_media, 0);
    }

    // ----------------------------------------------------------- handle

    #[test]
    fn queued_items_reach_the_engine_and_ordering_holds() {
        let (mut engine, token) = engine_with_member();
        // The queue test's adds: a server-fetched link, then a direct `next`.
        let server_add = QueueIntent::add_at(
            link_item(
                "A video",
                "https://example.com/v?token=secret",
                QueueHow::Server,
            ),
            false,
            "",
        );
        let direct_next = QueueIntent::add_at(
            link_item("Direct", "https://example.com/x.mp4", QueueHow::Direct),
            true,
            "",
        );
        let first = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(server_add),
        )
        .expect("apply");
        assert!(first.changed);
        assert!(first.refused.is_none());
        assert_eq!(
            first.log.expect("log"),
            "alice (m1): add \"A video\" (server)"
        );
        let second = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(direct_next),
        )
        .expect("apply");
        assert!(second.changed);
        assert_eq!(
            second.log.expect("log"),
            "alice (m1): add \"Direct\" (direct, next)"
        );
        // queue_test: `['Direct', 'A video']` — `next` went first.
        let items = engine.queue.items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Direct");
        assert_eq!(items[1].title, "A video");
        assert_eq!(items[1].by_name, "alice");
        // The fetched URL never broadcasts (queue_test encodes the whole
        // state and asserts `secret` is absent).
        let state = engine.broadcast().to_json().to_string();
        assert!(!state.contains("secret"));
        assert!(!state.contains("example.com/v"));
        assert_eq!(
            engine.queue.items()[1]
                .media
                .relay
                .as_ref()
                .expect("fetch")
                .fetch,
            true
        );
        assert_eq!(
            engine.queue.private_url_of(&items[1].id),
            Some("https://example.com/v?token=secret")
        );
    }

    #[test]
    fn a_bad_add_answers_the_sender_via_the_caller() {
        let (mut engine, token) = engine_with_member();
        // A `file` item without a key throws: the hub's catch turns it into
        // `err` `bad message: ...` (queue_test expects a message with `key`).
        let raw = plain_item("f.mkv", 10, QueueHow::File);
        let err = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::add(raw)),
        )
        .expect_err("key");
        assert!(err.message.contains("key"));
        // With a key it lands in the queue, without its path (queue_test).
        let mut raw = plain_item("f.mkv", 10, QueueHow::File);
        raw.key = "k1234567890".to_string();
        raw.title = "f".to_string();
        raw.media.url = Some("file:///home/me/f.mkv".to_string());
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::add(raw)),
        )
        .expect("apply");
        assert!(outcome.changed);
        let item = &engine.queue.items()[0];
        assert_eq!(item.media.url, None);
        assert_eq!(item.key, "k1234567890");
    }

    #[test]
    fn a_refused_add_from_the_engine_goes_back_as_an_err_frame() {
        let (mut engine, token) = engine_with_member();
        // An auto item with nothing up: the engine refuses (`bad`).
        let mut raw = link_item("Next ep", "https://example.com/e2.mp4", QueueHow::Direct);
        raw.auto = true;
        raw.for_media = 1;
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::add(raw)),
        )
        .expect("apply");
        assert!(!outcome.changed);
        let refused = outcome.refused.expect("refused");
        assert_eq!(refused.code, Some(ErrCode::Bad));
        assert_eq!(refused.for_type.as_deref(), Some("queue"));
        assert!(
            refused
                .message
                .contains("auto item must name the current media")
        );
        assert_eq!(
            outcome.log.expect("log"),
            "alice (m1): add \"Next ep\" (direct) refused: bad message: an auto item must name the current media"
        );
        assert!(engine.queue.is_empty());
    }

    #[test]
    fn not_a_queue_message_is_a_protocol_error_for_the_caller() {
        let (mut engine, token) = engine_with_member();
        let err = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &json!({"t": "chat", "text": "hi"}),
        )
        .expect_err("not a queue intent");
        assert_eq!(err.message, "not a queue intent");
        // An unknown op is refused by the intent reader too.
        let err = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &json!({"t": "queue", "op": "purge"}),
        )
        .expect_err("unknown op");
        assert_eq!(err.message, "unknown queue op");
        // An add without an item is refused by the intent reader.
        let err = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &json!({"t": "queue", "op": "add"}),
        )
        .expect_err("no item");
        assert_eq!(err.message, "queue add needs an item");
    }

    #[test]
    fn move_play_skip_remove_wire_through_with_log_lines() {
        let (mut engine, token) = engine_with_member();
        for title in ["one", "two", "three"] {
            let outcome = handle_queue_intent(
                &mut engine,
                true,
                &token,
                "alice (m1)",
                &intent_json(QueueIntent::add(link_item(
                    title,
                    &format!("https://example.com/{title}.mp4"),
                    QueueHow::Direct,
                ))),
            )
            .expect("apply");
            assert!(outcome.changed);
        }
        let ids: Vec<String> = engine.queue.items().iter().map(|q| q.id.clone()).collect();
        assert_eq!(
            engine
                .queue
                .items()
                .iter()
                .map(|q| q.title.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "two", "three"]
        );

        // move: `three` to the front.
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::move_to(&ids[2], 0)),
        )
        .expect("apply");
        assert!(outcome.changed);
        assert_eq!(
            outcome.log.expect("log"),
            format!("alice (m1): move {} to 0", ids[2])
        );
        assert_eq!(engine.queue.items()[0].title, "three");

        // play: `two` is asked for now (it moves first, `queuePlay` is set).
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::play(&ids[1])),
        )
        .expect("apply");
        assert!(outcome.changed);
        assert_eq!(engine.queue.play.as_deref(), Some(ids[1].as_str()));

        // skip: play of the first item — `two` is already asked for: none.
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::skip()),
        )
        .expect("apply");
        assert!(!outcome.changed);
        assert_eq!(outcome.log.expect("log"), "alice (m1): skip (no change)");

        // remove with a why: a skip line in the feed.
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::remove_why(&ids[0], "Bob left")),
        )
        .expect("apply");
        assert!(outcome.changed);
        assert_eq!(
            outcome.log.expect("log"),
            format!("alice (m1): remove {}", ids[0])
        );
        let feed = engine.feed.drain();
        let skip = feed
            .iter()
            .find(|line| line.action == "queue-skip")
            .expect("skip line");
        assert_eq!(skip.reason, "Bob left");

        // Unknown ids change nothing, and the log says so.
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::remove("q999")),
        )
        .expect("apply");
        assert!(!outcome.changed);
        assert_eq!(
            outcome.log.expect("log"),
            "alice (m1): remove q999 (no change)"
        );

        // A swap takes its item: any `queuePlay` ends with it.
        let next = engine.queue.items()[0].clone();
        let media = HelloMedia {
            live: Default::default(),
            name: "swap".to_string(),
            size: 0,
            duration: 0.0,
            url: Some("https://example.com/swap.mp4".to_string()),
            jellyfin: None,
            relay: None,
            r#ref: None,
        };
        assert!(engine.apply_swap_with(&token, media, Some(&next.id), None));
        assert!(engine.queue.play.is_none());
        assert!(!engine.queue.has(&next.id));
        assert_eq!(engine.queue.len(), 1);
        assert_eq!(engine.queue.items()[0].title, "three");
    }

    #[test]
    fn cancel_is_shared_and_only_when_there_is_something_to_drop() {
        let (mut engine, token) = engine_with_member();
        // Nothing queued and no countdown: no change.
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::cancel()),
        )
        .expect("apply");
        assert!(!outcome.changed);
        assert_eq!(outcome.log.expect("log"), "alice (m1): cancel (no change)");

        // An auto item while media is up: the add goes through (feedless),
        // the cancel drops it (feed `advance-cancel`), like queue_test's
        // countdown group.
        let media = HelloMedia {
            live: Default::default(),
            name: "Ep01".to_string(),
            size: 0,
            duration: 20.0,
            url: Some("https://example.com/1.mp4".to_string()),
            jellyfin: None,
            relay: None,
            r#ref: None,
        };
        assert!(engine.apply_swap(&token, media));
        let mut raw = link_item("Next ep", "https://example.com/e2.mp4", QueueHow::Direct);
        raw.auto = true;
        raw.for_media = engine.media_id;
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::add(raw)),
        )
        .expect("apply");
        assert!(outcome.changed);
        assert_eq!(
            outcome.log.expect("log"),
            format!(
                "alice (m1): add \"Next ep\" (direct, continues media {})",
                engine.media_id
            )
        );
        assert!(engine.queue.auto().is_some());
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::cancel()),
        )
        .expect("apply");
        assert!(outcome.changed);
        assert_eq!(outcome.log.expect("log"), "alice (m1): cancel");
        assert!(engine.queue.auto().is_none());
        assert!(engine.advance.is_none());
        let feed = engine.feed.drain();
        assert!(feed.iter().any(|line| line.action == "advance-cancel"));
    }

    #[test]
    fn ops_from_a_member_that_left_change_nothing_but_add_read_none() {
        let (mut engine, token) = engine_with_member();
        assert_eq!(engine.apply_leave(&token), Some("m1".to_string()));
        for op in QUEUE_OPS {
            let decoded = match op {
                "add" => intent_json(QueueIntent::add(link_item(
                    "v",
                    "https://example.com/v.mp4",
                    QueueHow::Direct,
                ))),
                "move" => intent_json(QueueIntent::move_to("q1", 0)),
                "remove" => intent_json(QueueIntent::remove("q1")),
                "play" => intent_json(QueueIntent::play("q1")),
                "skip" => intent_json(QueueIntent::skip()),
                _ => intent_json(QueueIntent::cancel()),
            };
            let outcome = handle_queue_intent(&mut engine, true, &token, "? (gone)", &decoded)
                .expect("known op");
            if op == "add" {
                // `applyQueueAdd` of a unknown member reads no refusal, so
                // the add counts as done — exactly like the Dart server's.
                assert!(outcome.changed, "op {op} after leaving");
                assert!(outcome.refused.is_none());
                assert_eq!(outcome.log.expect("log"), "? (gone): add \"v\" (direct)");
            } else {
                assert!(!outcome.changed, "op {op} after leaving");
                assert!(outcome.log.expect("log").ends_with("(no change)"));
            }
        }
        assert!(engine.queue.is_empty(), "nothing landed from a left member");
    }

    #[test]
    fn thumb_decodes_like_a_poster_and_sets_the_hash() {
        let (mut engine, token) = engine_with_member();
        // A PNG by magic bytes (what `decode_picture` checks).
        let png: Vec<u8> = [0x89u8, 0x50, 0x4E, 0x47]
            .into_iter()
            .chain(0..40u8)
            .collect();
        let thumb = starsync_core::sync_engine::avatar_hash_of(&png);
        let mut intent = QueueIntent::add(link_item(
            "pic",
            "https://example.com/p.mp4",
            QueueHow::Direct,
        ));
        intent.thumb = BASE64_STANDARD.encode(&png);
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(intent),
        )
        .expect("apply");
        assert!(outcome.changed);
        assert_eq!(engine.queue.items()[0].thumb, thumb);
        assert_eq!(engine.queue.thumb_for(&thumb), Some(png.as_slice()));
        // Not a picture: no thumb, the add still goes through.
        let mut intent = QueueIntent::add(link_item(
            "pic2",
            "https://example.com/p2.mp4",
            QueueHow::Direct,
        ));
        intent.thumb = BASE64_STANDARD.encode(b"not an image at all");
        handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(intent),
        )
        .expect("apply");
        assert_eq!(engine.queue.items()[1].thumb, "");
    }

    #[test]
    fn full_queue_refuses_with_the_documented_message() {
        let (mut engine, token) = engine_with_member();
        for i in 0..RelayConstants::MAX_QUEUE_ITEMS {
            let item = link_item(
                &format!("v{i}"),
                &format!("https://example.com/{i}.mp4"),
                QueueHow::Direct,
            );
            let last = handle_queue_intent(
                &mut engine,
                true,
                &token,
                "alice (m1)",
                &intent_json(QueueIntent::add(item)),
            )
            .expect("apply");
            assert!(last.changed);
        }
        let item = link_item(
            "overflow",
            "https://example.com/overflow.mp4",
            QueueHow::Direct,
        );
        let outcome = handle_queue_intent(
            &mut engine,
            true,
            &token,
            "alice (m1)",
            &intent_json(QueueIntent::add(item)),
        )
        .expect("apply");
        let refused = outcome.refused.expect("full");
        assert_eq!(refused.code, Some(ErrCode::Full));
        assert_eq!(refused.message, "Up next is full (100 items)");
        assert!(!outcome.changed);
        assert_eq!(engine.queue.len(), RelayConstants::MAX_QUEUE_ITEMS);
    }

    // A compile-time nod to the pieces the tests use from `EngineQueue`
    // (kept public for the hub: `play`, `private_url_of`, `thumb_for`).
    #[test]
    fn engine_queue_surfaces_stay_reachable() {
        let queue = EngineQueue::new();
        assert!(queue.is_empty());
    }

    // The wire `item` the tests send is what `QueueIntent::from_json`
    // reads: names/keys survive one round trip.
    #[test]
    fn intent_round_trip_keeps_item_fields() {
        let mut raw = plain_item("f.mkv", 10, QueueHow::File);
        raw.key = "k1234567890".to_string();
        raw.title = "f".to_string();
        raw.media.url = Some("file:///home/me/f.mkv".to_string());
        let decoded = QueueIntent::from_json(&intent_json(QueueIntent::add(raw))).expect("parse");
        let item = decoded.item.expect("item");
        assert_eq!(item.how, QueueHow::File);
        assert_eq!(item.key, "k1234567890");
        assert_eq!(item.media.url.as_deref(), Some("file:///home/me/f.mkv"));
        assert_eq!(item.title, "f");
    }
}
