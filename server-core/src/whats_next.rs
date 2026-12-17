// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/whats_next.rs
//! What's next, the rules every side reads the same way (PROTOCOL.md
//! "Queue", ARCHITECTURE.md "What's next"): who puts an Up next item up.
//! Pure and only on what `state` carries, so the server (which holds the
//! countdown and skips what nobody can play) and every app agree without
//! a wire message.
//!
//! Port of `packages/core/lib/src/whats_next.dart`.

use std::cmp::Ordering;

use chrono::{DateTime, Utc};

use crate::presence::Presence;
use crate::protocol::{MemberView, QueueAdvance};
use crate::queue::{QueueHow, QueueItem};

/// Who puts an Up next item up: `id` a member id; `None` with `why` set
/// when nobody here can (the server skips the item), `None` with `why`
/// `None` when nobody is around right now (it waits).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuePerformer {
    pub id: Option<String>,
    pub why: Option<String>,
}

/// Connected and watching (`in` or `joining`): can do things for the
/// party now (put an Up next item up).
pub fn is_present_member(m: &MemberView) -> bool {
    matches!(m.presence, Presence::Watching | Presence::Joining)
}

/// - A link passed on by its adder, or the adder's file: only the adder
///   (their app has the file, the cookies). Gone (disconnected, in its
///   grace): it waits for them; left for good: skipped.
/// - Jellyfin: the adder when it plays that server with its own account,
///   else the lowest member id that does (`jf[serverId] == true`,
///   present). Nobody: skipped.
/// - A link everyone opens, or one the server fetches: the adder when
///   present, else the lowest present member id; nobody present: it waits.
pub fn queue_performer(item: &QueueItem, members: &[MemberView]) -> QueuePerformer {
    let mut adder: Option<&MemberView> = None;
    for m in members {
        if m.id == item.by {
            adder = Some(m);
        }
    }
    if item.how.adder_only() {
        let Some(adder) = adder else {
            let who = if item.by_name.is_empty() {
                "who added it"
            } else {
                item.by_name.as_str()
            };
            return QueuePerformer {
                id: None,
                why: Some(format!("{who} left")),
            };
        };
        if matches!(adder.presence, Presence::Gone) {
            // A gone adder may come back within its grace: it waits.
            return QueuePerformer {
                id: None,
                why: None,
            };
        }
        return QueuePerformer {
            id: Some(adder.id.clone()),
            why: None,
        };
    }
    let jf_ref = item.media.jellyfin.as_ref();
    if item.how == QueueHow::Jellyfin {
        if let Some(r) = jf_ref {
            let can = |m: &MemberView| -> bool {
                is_present_member(m) && m.jf.get(&r.server_id) == Some(&true)
            };
            if let Some(a) = adder {
                if can(a) {
                    return QueuePerformer {
                        id: Some(a.id.clone()),
                        why: None,
                    };
                }
            }
            let id = lowest_member_id(members.iter().filter(|m| can(m)));
            return if id.is_none() {
                QueuePerformer {
                    id: None,
                    why: Some("nobody here has that Jellyfin server".to_string()),
                }
            } else {
                QueuePerformer { id, why: None }
            };
        }
    }
    if let Some(a) = adder {
        if is_present_member(a) {
            return QueuePerformer {
                id: Some(a.id.clone()),
                why: None,
            };
        }
    }
    QueuePerformer {
        id: lowest_member_id(members.iter().filter(|m| is_present_member(m))),
        why: None,
    }
}

/// The lowest member id of `members` ("m2" before "m10"), or `None`.
pub fn lowest_member_id<'a, I>(members: I) -> Option<String>
where
    I: IntoIterator<Item = &'a MemberView>,
{
    let mut ids: Vec<&str> = members.into_iter().map(|m| m.id.as_str()).collect();
    ids.sort_by(|a, b| compare_member_ids(a, b));
    ids.first().map(|s| (*s).to_string())
}

/// "m2" before "m10": numeric suffix order, then plain text.
pub fn compare_member_ids(a: &str, b: &str) -> Ordering {
    let na = numeric_suffix(a);
    let nb = numeric_suffix(b);
    if let (Some(na), Some(nb)) = (na, nb) {
        if na != nb {
            return na.cmp(&nb);
        }
    }
    a.cmp(b)
}

/// The number after the leading run of non-digits, if the rest parses
/// whole (`int.tryParse(a.replaceFirst(RegExp(r'^\D+'), ''))` in Dart).
fn numeric_suffix(s: &str) -> Option<i64> {
    s.trim_start_matches(|c: char| !c.is_ascii_digit())
        .parse::<i64>()
        .ok()
}

/// Who may add the continuation (`QueueItem.auto`) of the current media:
/// who put it up (`swap_by`, a member id), or, when that member is not
/// `in`, the first member (in `members` order, the join order) who is.
pub fn may_add_continuation(
    member_id: &str,
    swap_by: Option<&str>,
    members: &[MemberView],
) -> bool {
    if member_id.is_empty() {
        return false;
    }
    if Some(member_id) == swap_by {
        return true;
    }
    let swapper = members.iter().find(|m| Some(m.id.as_str()) == swap_by);
    if let Some(s) = swapper {
        if matches!(s.presence, Presence::Watching) {
            return false;
        }
    }
    members
        .iter()
        .find(|m| matches!(m.presence, Presence::Watching))
        .map(|m| m.id.as_str())
        == Some(member_id)
}

/// Whole seconds left of `advance` at `now` (server clock), at least 0.
pub fn advance_seconds_left(advance: &QueueAdvance, now: DateTime<Utc>) -> i64 {
    let end = advance.at + chrono::Duration::seconds(advance.secs);
    let ms = (end - now).num_milliseconds();
    if ms <= 0 {
        0
    } else {
        // `(ms / 1000).ceil()` for a positive count of milliseconds.
        (ms + 999) / 1000
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// A `MemberView` as `state.members` carries it (`presence` in its
    /// wire form; `ready`/`inSet`/`buffered` as the Dart tests make them).
    fn member(id: &str) -> MemberView {
        view(json!({
            "id": id,
            "name": id,
            "ready": false,
            "inSet": true,
            "buffered": 0,
            "presence": "in",
        }))
    }

    fn member_with(id: &str, presence: &str) -> MemberView {
        view(json!({
            "id": id,
            "name": id,
            "ready": false,
            "inSet": true,
            "buffered": 0,
            "presence": presence,
        }))
    }

    fn member_jf(id: &str, jf: Value) -> MemberView {
        view(json!({
            "id": id,
            "name": id,
            "ready": false,
            "inSet": true,
            "buffered": 0,
            "presence": "in",
            "jf": jf,
        }))
    }

    fn view(v: Value) -> MemberView {
        serde_json::from_value(v).expect("member view parses")
    }

    /// A queue item by `how`, added by member `m2` ("Bob"), like the Dart
    /// test's `item()`.
    fn item(how: QueueHow) -> QueueItem {
        let media = if how == QueueHow::Jellyfin {
            media_value(json!({
                "name": "ep", "size": 0, "duration": 0,
                "jellyfin": {"serverId": "S", "itemId": "i", "title": ""},
            }))
        } else {
            media_value(json!({"name": "x", "size": 0, "duration": 0, "url": "https://x/y"}))
        };
        let mut q = QueueItem::new(media, how, "x");
        q.by = "m2".to_string();
        q.by_name = "Bob".to_string();
        q
    }

    /// A `HelloMedia` from its wire shape.
    fn media_value(v: Value) -> crate::protocol::HelloMedia {
        serde_json::from_value(v).expect("hello media parses")
    }

    fn performer_why(p: &QueuePerformer) -> (Option<&str>, Option<&str>) {
        (p.id.as_deref(), p.why.as_deref())
    }

    #[test]
    fn adder_only_items_belong_to_their_adder_only() {
        for how in [QueueHow::Through, QueueHow::File] {
            // Sitting out, the adder comes back to put its own item up.
            let members = [member("m1"), member_with("m2", "away")];
            assert_eq!(
                queue_performer(&item(how), &members).id.as_deref(),
                Some("m2")
            );
            // A gone adder may come back within its grace: it waits.
            let waits = queue_performer(&item(how), &[member("m1"), member_with("m2", "gone")]);
            assert_eq!(performer_why(&waits), (None, None));
            // Left for good: skipped, with the adder's name.
            let left = queue_performer(&item(how), &[member("m1"), member("m3")]);
            assert_eq!(performer_why(&left), (None, Some("Bob left")));
        }
    }

    #[test]
    fn adder_only_without_a_known_adder_names_nobody() {
        let mut q = item(QueueHow::File);
        q.by_name.clear();
        let left = queue_performer(&q, &[member("m1"), member("m3")]);
        assert_eq!(performer_why(&left), (None, Some("who added it left")));
    }

    #[test]
    fn jellyfin_needs_an_account_on_that_server() {
        let access = json!({"S": true});
        // The adder itself has access.
        let members = [
            member_jf("m1", access.clone()),
            member_jf("m2", access.clone()),
        ];
        assert_eq!(
            queue_performer(&item(QueueHow::Jellyfin), &members)
                .id
                .as_deref(),
            Some("m2")
        );
        // Else the lowest member id with access ("m3" before "m10").
        let members = [
            member_jf("m10", access.clone()),
            member_jf("m3", access.clone()),
            member("m2"),
        ];
        assert_eq!(
            queue_performer(&item(QueueHow::Jellyfin), &members)
                .id
                .as_deref(),
            Some("m3")
        );
        // Nobody present with access: skipped. Away does not count.
        let members = [member_jf_away("m3", access.clone()), member("m2")];
        let p = queue_performer(&item(QueueHow::Jellyfin), &members);
        assert_eq!(
            performer_why(&p),
            (None, Some("nobody here has that Jellyfin server"))
        );
    }

    fn member_jf_away(id: &str, jf: Value) -> MemberView {
        view(json!({
            "id": id,
            "name": id,
            "ready": false,
            "inSet": true,
            "buffered": 0,
            "presence": "away",
            "jf": jf,
        }))
    }

    #[test]
    fn direct_and_server_items_go_to_the_adder_then_the_lowest_present() {
        for how in [QueueHow::Direct, QueueHow::Server] {
            let members = [member("m1"), member("m2")];
            assert_eq!(
                queue_performer(&item(how), &members).id.as_deref(),
                Some("m2")
            );
            // A gone adder steps aside; the lowest present member takes it.
            let members = [member("m4"), member_with("m2", "gone"), member("m3")];
            assert_eq!(
                queue_performer(&item(how), &members).id.as_deref(),
                Some("m3")
            );
            // Nobody around is not a skip: it waits.
            let nobody = queue_performer(&item(how), &[member_with("m2", "away")]);
            assert_eq!(performer_why(&nobody), (None, None));
        }
    }

    #[test]
    fn member_ids_order_by_number_m2_before_m10() {
        assert_eq!(compare_member_ids("m9", "m10"), Ordering::Less);
        assert_eq!(compare_member_ids("m10", "m9"), Ordering::Greater);
        assert_eq!(compare_member_ids("m2", "m2"), Ordering::Equal);
        // Not both numeric: plain text.
        assert_eq!(compare_member_ids("a", "b"), Ordering::Less);
        assert_eq!(compare_member_ids("m2x", "m10"), Ordering::Greater);
        let lowest = lowest_member_id([member("m10"), member("m9")].iter());
        assert_eq!(lowest.as_deref(), Some("m9"));
        let none: Vec<MemberView> = Vec::new();
        assert_eq!(lowest_member_id(none.iter()), None);
    }

    #[test]
    fn continuation_adder_is_the_swapper_else_the_first_member_in() {
        let members = [member_with("m1", "away"), member("m2"), member("m3")];
        // The swapper itself.
        assert!(may_add_continuation("m1", Some("m1"), &members));
        // The swapper is away: the first member in.
        assert!(may_add_continuation("m2", Some("m1"), &members));
        assert!(!may_add_continuation("m3", Some("m1"), &members));
        // The swapper is in: nobody else.
        assert!(!may_add_continuation("m2", Some("m3"), &members));
        // The media the server started with (no swapper).
        assert!(may_add_continuation("m2", None, &members));
        assert!(!may_add_continuation("", Some("m1"), &members));
    }

    #[test]
    fn seconds_left_of_a_countdown_on_the_server_clock() {
        let at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("parse")
            .with_timezone(&Utc);
        let a = QueueAdvance {
            id: "q1".to_string(),
            at,
            secs: 10,
        };
        assert_eq!(advance_seconds_left(&a, at), 10);
        assert_eq!(
            advance_seconds_left(&a, at + chrono::Duration::milliseconds(100)),
            10
        );
        assert_eq!(
            advance_seconds_left(
                &a,
                at + chrono::Duration::seconds(9) + chrono::Duration::milliseconds(1)
            ),
            1
        );
        assert_eq!(
            advance_seconds_left(&a, at + chrono::Duration::seconds(12)),
            0
        );
    }
}
