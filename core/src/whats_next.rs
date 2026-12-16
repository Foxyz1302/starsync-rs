//! Up next performer rules (`queue.dart` `QueueHow`/`QueueItem` and
//! `whats_next.dart`, `packages/core/lib/src/`): who puts an Up next
//! item up, who may add the current media's continuation, and the
//! advance countdown — pure rules every side reads the same way from
//! what `state` carries.
//!
//! [`QueueItemInput`] carries only the fields these rules read
//! (`how`, `by`, `by_name`, the Jellyfin `serverId`); a strong-typed
//! [`crate::protocol::QueueItem`] converts with
//! [`QueueItem::performer_input`].

use std::cmp::Ordering;

use crate::protocol::{Member, QueueAdvance, QueueItem};

impl QueueItem {
    /// The performer-rule fields of this item (see [`QueueItemInput`]).
    pub fn performer_input(&self) -> QueueItemInput {
        QueueItemInput {
            how: self.how,
            by: self.by.clone(),
            by_name: self.by_name.clone(),
            jellyfin_server_id: self
                .media
                .jellyfin
                .as_ref()
                .map(|r| r.server_id.clone())
                .filter(|id| !id.is_empty()),
        }
    }
}
use crate::time::parse_iso8601_utc_ms;

/// How a queued item plays (Dart `QueueHow`, `queue.dart:14-35`):
/// the wire name is the variant's lowercase name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueHow {
    /// A link everyone opens themselves: anyone puts it up.
    Direct,
    /// A link the server fetches: anyone puts it up.
    Server,
    /// A link the adder's app reads and passes on: only the adder.
    Through,
    /// A file on the adder's computer: only the adder.
    File,
    /// A Jellyfin item: someone with an account on that server.
    Jellyfin,
}

impl QueueHow {
    pub fn wire(&self) -> &'static str {
        match self {
            QueueHow::Direct => "direct",
            QueueHow::Server => "server",
            QueueHow::Through => "through",
            QueueHow::File => "file",
            QueueHow::Jellyfin => "jellyfin",
        }
    }

    /// Dart `QueueHow.parse` (`queue.dart:26-31`): null for anything else.
    pub fn parse(value: &str) -> Option<QueueHow> {
        match value {
            "direct" => Some(QueueHow::Direct),
            "server" => Some(QueueHow::Server),
            "through" => Some(QueueHow::Through),
            "file" => Some(QueueHow::File),
            "jellyfin" => Some(QueueHow::Jellyfin),
            _ => None,
        }
    }

    /// Only the adder's app has what it needs (Dart
    /// `QueueHow.adderOnly`, `queue.dart:34`).
    pub fn adder_only(&self) -> bool {
        matches!(self, QueueHow::Through | QueueHow::File)
    }
}

/// The fields of a queue item these rules read (see module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueItemInput {
    pub how: QueueHow,
    /// Member id of who added it ("" when unknown).
    pub by: String,
    /// The adder's name as it was then ("" when unknown).
    pub by_name: String,
    /// `media.jellyfin.serverId` for a Jellyfin item; None otherwise.
    pub jellyfin_server_id: Option<String>,
}

impl Default for QueueItemInput {
    fn default() -> Self {
        Self {
            how: QueueHow::Direct,
            by: String::new(),
            by_name: String::new(),
            jellyfin_server_id: None,
        }
    }
}

/// Who puts an Up next item up (Dart's `QueuePerformer` record,
/// `whats_next.dart:13`): `id` is a member id; `id=Some, why=None`
/// plays now; `id=None, why=Some` nobody can (the server skips the
/// item); both None means nobody is around right now (it waits).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuePerformer {
    pub id: Option<String>,
    pub why: Option<String>,
}

impl QueuePerformer {
    fn none_waiting() -> Self {
        Self { id: None, why: None }
    }
    fn skipped(why: String) -> Self {
        Self {
            id: None,
            why: Some(why),
        }
    }
    fn plays(id: &str) -> Self {
        Self {
            id: Some(id.to_string()),
            why: None,
        }
    }
}

/// Connected and not out (`in` or `brb`, loading or not): can do
/// things for the party now (Dart `isPresentMember`,
/// `whats_next.dart:17`).
pub fn is_present_member(member: &Member) -> bool {
    !member.gone() && !member.presence_parsed().is_out()
}

/// Who puts [item] up (`queuePerformer`, `whats_next.dart:30-50`):
///
/// - adder-only (`through`/`file`): only the adder — gone waits for
///   them, left for good is skipped as `"<name> left"`. An out
///   adder still puts their own item up, and [pass] never applies.
/// - Jellyfin: the adder when present with access
///   (`jf[serverId] == true`), else the lowest such member id;
///   nobody: skipped as `"nobody here has that Jellyfin server"`.
/// - otherwise: the adder when present, else the lowest present
///   member id; nobody present: waits (both None).
///
/// [pass] (`state.queuePass`): members passed over for this play
/// request count as unable, unless the item is theirs alone.
pub fn queue_performer(
    item: &QueueItemInput,
    members: &[Member],
    pass: &[String],
) -> QueuePerformer {
    // Dart's loop keeps the last member matching `by`.
    let adder = members.iter().rev().find(|m| m.id == item.by);

    if item.how.adder_only() {
        return match adder {
            None => QueuePerformer::skipped(format!(
                "{} left",
                if item.by_name.is_empty() {
                    "who added it"
                } else {
                    &item.by_name
                }
            )),
            Some(adder) if adder.gone() => QueuePerformer::none_waiting(),
            Some(adder) => QueuePerformer::plays(&adder.id),
        };
    }

    let present = |m: &Member| is_present_member(m) && !pass.iter().any(|id| id == &m.id);

    if item.how == QueueHow::Jellyfin
        && let Some(server_id) = &item.jellyfin_server_id
    {
        let can = |m: &Member| {
            present(m)
                && m.jf
                    .as_ref()
                    .and_then(|jf| jf.get(server_id))
                    .copied()
                    .unwrap_or(false)
        };
        if let Some(adder) = adder
            && can(adder)
        {
            return QueuePerformer::plays(&adder.id);
        }
        return match lowest_member_id(&members.iter().filter(|m| can(m)).collect::<Vec<_>>()) {
            Some(id) => QueuePerformer::plays(id),
            None => QueuePerformer::skipped("nobody here has that Jellyfin server".to_string()),
        };
    }

    if let Some(adder) = adder
        && present(adder)
    {
        return QueuePerformer::plays(&adder.id);
    }
    match lowest_member_id(&members.iter().filter(|m| present(m)).collect::<Vec<_>>()) {
        Some(id) => QueuePerformer::plays(id),
        None => QueuePerformer::none_waiting(),
    }
}

/// The lowest member id of [members] ("m2" before "m10"), or None
/// (Dart `lowestMemberId`, `whats_next.dart:53-56`).
pub fn lowest_member_id<'a>(members: &[&'a Member]) -> Option<&'a str> {
    members
        .iter()
        .map(|m| m.id.as_str())
        .min_by(|a, b| compare_member_ids(a, b))
}

/// "m2" before "m10": numeric-suffix order, then plain text (Dart
/// `compareMemberIds`, `whats_next.dart:59-64`). The numeric suffix
/// is whatever follows the leading non-digits, parsed as a whole
/// (Dart `int.tryParse` of the remainder); if either side has none,
/// or they are equal, the strings compare plain.
pub fn compare_member_ids(a: &str, b: &str) -> Ordering {
    let numeric = |id: &str| -> Option<i64> {
        let rest = id.trim_start_matches(|c: char| !c.is_ascii_digit());
        if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        rest.parse::<i64>().ok()
    };
    if let (Some(na), Some(nb)) = (numeric(a), numeric(b))
        && na != nb
    {
        return na.cmp(&nb);
    }
    a.cmp(b)
}

/// Who may add the continuation ([`QueueItemInput`] `auto`) of the
/// current media (Dart `mayAddContinuation`, `whats_next.dart:70-76`):
/// who put it up ([swap_by], a member id), or, when that member is
/// not present ([`is_present_member`]), the first member (in
/// [members] order, the join order) who is.
pub fn may_add_continuation(member_id: &str, swap_by: Option<&str>, members: &[Member]) -> bool {
    if member_id.is_empty() {
        return false;
    }
    if Some(member_id) == swap_by {
        return true;
    }
    if let Some(swapper) = swap_by.and_then(|id| members.iter().find(|m| m.id == id))
        && is_present_member(swapper)
    {
        return false;
    }
    members
        .iter()
        .find(|m| is_present_member(m))
        .is_some_and(|m| m.id == member_id)
}

/// Whole seconds left of [advance] at [now_ms] (server clock), at
/// least 0 (Dart `advanceSecondsLeft`, `whats_next.dart:79-83`:
/// ceil of the remaining time). An unparseable `advance.at` reads
/// as 0 left; Dart's typed `DateTime` cannot fail to parse, the
/// raw-string port can (see `time.rs` divergence 3).
pub fn advance_seconds_left(advance: &QueueAdvance, now_ms: i64) -> i64 {
    let Some(at_ms) = parse_iso8601_utc_ms(&advance.at) else {
        return 0;
    };
    let remaining_ms = at_ms + advance.secs * 1_000 - now_ms;
    if remaining_ms <= 0 {
        0
    } else {
        (remaining_ms + 999) / 1_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Member;
    use std::collections::BTreeMap;

    fn member(id: &str, presence: &str, gone: bool, jf: Option<&str>) -> Member {
        Member {
            id: id.to_string(),
            presence: presence.to_string(),
            gone_since: if gone {
                Some("2026-01-01T00:00:00Z".to_string())
            } else {
                None
            },
            jf: jf.map(|server| {
                BTreeMap::from([(server.to_string(), true)])
            }),
            ..Member::default()
        }
    }

    fn present(id: &str) -> Member {
        member(id, "in", false, None)
    }

    fn item(how: QueueHow) -> QueueItemInput {
        QueueItemInput {
            how,
            by: "m2".to_string(),
            by_name: "Bob".to_string(),
            jellyfin_server_id: if how == QueueHow::Jellyfin {
                Some("S".to_string())
            } else {
                None
            },
        }
    }

    fn with_access(id: &str, presence: &str) -> Member {
        member(id, presence, false, Some("S"))
    }

    // Dart `whats_next_test.dart`, verbatim cases.

    #[test]
    fn adder_only_link_or_file_only_the_adder_gone_waits_left_skips() {
        for how in [QueueHow::Through, QueueHow::File] {
            let out_adder = queue_performer(
                &item(how),
                &[present("m1"), member("m2", "out", false, None)],
                &[],
            );
            assert_eq!(out_adder.id.as_deref(), Some("m2"), "out, its app still puts its own item up");

            let waits = queue_performer(
                &item(how),
                &[present("m1"), member("m2", "in", true, None)],
                &[],
            );
            assert_eq!(waits, QueuePerformer { id: None, why: None }, "a gone adder may come back");

            let left = queue_performer(&item(how), &[present("m1"), present("m3")], &[]);
            assert_eq!(left.id, None);
            assert_eq!(left.why.as_deref(), Some("Bob left"));
        }
    }

    #[test]
    fn adder_only_without_a_name_says_who_added_it_left() {
        let mut it = item(QueueHow::File);
        it.by_name = String::new();
        let left = queue_performer(&it, &[present("m1")], &[]);
        assert_eq!(left.why.as_deref(), Some("who added it left"));
    }

    #[test]
    fn jellyfin_adder_with_access_else_lowest_with_access_else_skipped() {
        let members = vec![with_access("m1", "in"), with_access("m2", "in")];
        assert_eq!(
            queue_performer(&item(QueueHow::Jellyfin), &members, &[]).id.as_deref(),
            Some("m2")
        );
        let members = vec![with_access("m10", "in"), with_access("m3", "in"), present("m2")];
        assert_eq!(
            queue_performer(&item(QueueHow::Jellyfin), &members, &[]).id.as_deref(),
            Some("m3")
        );
        let members = vec![with_access("m3", "afk"), present("m2")];
        let skipped = queue_performer(&item(QueueHow::Jellyfin), &members, &[]);
        assert_eq!(skipped.why.as_deref(), Some("nobody here has that Jellyfin server"));
    }

    #[test]
    fn direct_or_server_link_adder_else_lowest_present_nobody_waits() {
        for how in [QueueHow::Direct, QueueHow::Server] {
            let members = vec![present("m1"), present("m2")];
            assert_eq!(queue_performer(&item(how), &members, &[]).id.as_deref(), Some("m2"));

            let members = vec![present("m4"), member("m2", "in", true, None), present("m3")];
            assert_eq!(queue_performer(&item(how), &members, &[]).id.as_deref(), Some("m3"));

            let nobody = queue_performer(&item(how), &[member("m2", "out", false, None)], &[]);
            assert_eq!(nobody, QueuePerformer { id: None, why: None }, "nobody around is not a skip");
        }
    }

    #[test]
    fn member_ids_order_by_number() {
        assert_eq!(compare_member_ids("m9", "m10"), Ordering::Less);
        assert_eq!(compare_member_ids("m10", "m9"), Ordering::Greater);
        assert_eq!(compare_member_ids("m2", "m2"), Ordering::Equal);
        // No numeric suffix: plain text order.
        assert_eq!(compare_member_ids("alice", "bob"), Ordering::Less);
        let members = vec![present("m10"), present("m9")];
        let refs: Vec<&Member> = members.iter().collect();
        assert_eq!(lowest_member_id(&refs), Some("m9"));
        assert_eq!(lowest_member_id(&[]), None);
    }

    #[test]
    fn passed_over_someone_else_who_can_never_the_adder_of_its_own_file() {
        let members = vec![with_access("m1", "in"), with_access("m2", "in"), present("m3")];
        assert_eq!(
            queue_performer(&item(QueueHow::Jellyfin), &members, &["m2".to_string()]).id.as_deref(),
            Some("m1")
        );
        let skipped = queue_performer(
            &item(QueueHow::Jellyfin),
            &members,
            &["m1".to_string(), "m2".to_string()],
        );
        assert!(skipped.why.is_some());
        assert_eq!(
            queue_performer(&item(QueueHow::Direct), &members, &["m2".to_string()]).id.as_deref(),
            Some("m1")
        );
        assert_eq!(
            queue_performer(&item(QueueHow::File), &members, &["m2".to_string()]).id.as_deref(),
            Some("m2"),
            "only its adder has the file"
        );
    }

    #[test]
    fn continuation_who_put_it_up_else_the_first_member_present() {
        let members = vec![
            member("m1", "out", false, None),
            member("m2", "brb", false, None),
            present("m3"),
        ];
        assert!(may_add_continuation("m1", Some("m1"), &members), "the swapper itself");
        assert!(may_add_continuation("m2", Some("m1"), &members), "swapper out: first present (BRB counts)");
        assert!(!may_add_continuation("m3", Some("m1"), &members));
        assert!(!may_add_continuation("m2", Some("m3"), &members), "the swapper is in");
        assert!(may_add_continuation("m2", None, &members), "the media the server started with");
        assert!(!may_add_continuation("", Some("m1"), &members));
    }

    #[test]
    fn seconds_left_of_a_countdown_on_the_server_clock() {
        let at_ms = parse_iso8601_utc_ms("2026-01-01T00:00:00Z").unwrap();
        let advance = QueueAdvance {
            id: "q1".to_string(),
            at: "2026-01-01T00:00:00Z".to_string(),
            secs: 10,
            ..QueueAdvance::default()
        };
        assert_eq!(advance_seconds_left(&advance, at_ms), 10);
        assert_eq!(advance_seconds_left(&advance, at_ms + 100), 10);
        assert_eq!(advance_seconds_left(&advance, at_ms + 9_001), 1);
        assert_eq!(advance_seconds_left(&advance, at_ms + 12_000), 0);
        // Garbage `at` reads as nothing left (documented).
        let bad = QueueAdvance { at: "junk".to_string(), ..advance };
        assert_eq!(advance_seconds_left(&bad, at_ms), 0);
    }

    #[test]
    fn queue_how_parse_round_trips_and_rejects_unknown() {
        for how in [
            QueueHow::Direct,
            QueueHow::Server,
            QueueHow::Through,
            QueueHow::File,
            QueueHow::Jellyfin,
        ] {
            assert_eq!(QueueHow::parse(how.wire()), Some(how));
        }
        assert_eq!(QueueHow::parse("carrier-pigeon"), None);
        assert!(QueueHow::Through.adder_only() && QueueHow::File.adder_only());
        assert!(!QueueHow::Direct.adder_only() && !QueueHow::Jellyfin.adder_only());
    }
}
