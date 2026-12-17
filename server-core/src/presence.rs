// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/presence.rs
//! Port target: `packages/core/lib/src/presence.dart` (see PORT_STATUS.md).
//!
//! Presence (D1, PROTOCOL.md "Presence"): where a member stands, and one
//! table of what each standing counts for. Pure, so the server's engine and
//! the app read the same rules.
//!
//! Wire notes: `Presence` serializes to and parses from exactly the wire
//! names (`joining`, `in`, `away`, `gone` — never `watching`); `PresenceReason`
//! to `manual`, `idle`, `minimised`, `bye`. The serde derives are strict
//! (unknown names error); [`Presence::parse`] / [`PresenceReason::parse`]
//! are the protocol entry points with the Dart fallback semantics.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Mirror of `RelayConstants.joinerHoldSecs` (`constants.dart`): how long a
/// joiner may hold a HELD gate (D2), 15 s (PROTOCOL.md "Presence"). Kept
/// here because `constants.rs` is owned by another worker; the parity test
/// pins the value.
pub const JOINER_HOLD_SECS: u64 = 15;

/// A member's presence, `members[].presence` on the wire ([`Presence::wire`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Presence {
    /// New, back from `gone`, or back from `away`: loading the current media
    /// in the background until its reports hold it with `bufferNeed`, then
    /// [`Presence::Watching`]. Wire `joining`.
    Joining,
    /// Watching, in full (D1 "In"). Wire `in` (`in` is a Dart keyword, hence
    /// the Dart name `watching`).
    #[serde(rename = "in")]
    Watching,
    /// Sat out (by itself or by someone else): still in the server (chat,
    /// feed, chosen notifications), never counted for the gate, the ready
    /// counter or watched tracking. Wire `away`.
    Away,
    /// Disconnected and kept for the grace period (`welcome.grace`) with
    /// everything it had (ready flag, queue items, relay, picture). Wire
    /// `gone`.
    Gone,
}

impl Presence {
    /// The variants in Dart `Presence.values` declaration order.
    pub const ALL: [Presence; 4] = [
        Presence::Joining,
        Presence::Watching,
        Presence::Away,
        Presence::Gone,
    ];

    /// The name on the wire: `in` for watching, else the lower-case name.
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Presence::Joining => "joining",
            Presence::Watching => "in",
            Presence::Away => "away",
            Presence::Gone => "gone",
        }
    }

    /// Parses a wire name; [`None`] for anything else, including
    /// `watching` (the wire says `in`).
    #[must_use]
    pub fn parse(v: &str) -> Option<Presence> {
        match v {
            "in" => Some(Presence::Watching),
            "joining" => Some(Presence::Joining),
            "away" => Some(Presence::Away),
            "gone" => Some(Presence::Gone),
            _ => None,
        }
    }

    /// [`Presence::parse`] on a JSON value; [`None`] unless it is a wire
    /// string (Dart takes any `Object?`).
    #[must_use]
    pub fn parse_value(v: &Value) -> Option<Presence> {
        v.as_str().and_then(Presence::parse)
    }
}

/// Why a member set itself (or someone) `away` or `in`
/// (`presence.reason`): by hand, idle, its window minimised, or the app
/// closing (`bye`, reserved for the app's own record).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PresenceReason {
    /// Set by hand (`presence.reason` `manual`); also the fallback for an
    /// unrecognized reason on the wire.
    Manual,
    /// Set by the idle timer (`idle`).
    Idle,
    /// Set because the window was minimised (`minimised`).
    Minimised,
    /// The app closing (`bye`, reserved for the app's own record).
    Bye,
}

impl Default for PresenceReason {
    fn default() -> Self {
        PresenceReason::Manual
    }
}

impl PresenceReason {
    /// The variants in Dart `PresenceReason.values` declaration order.
    pub const ALL: [PresenceReason; 4] = [
        PresenceReason::Manual,
        PresenceReason::Idle,
        PresenceReason::Minimised,
        PresenceReason::Bye,
    ];

    /// The name on the wire (Dart uses the enum name).
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            PresenceReason::Manual => "manual",
            PresenceReason::Idle => "idle",
            PresenceReason::Minimised => "minimised",
            PresenceReason::Bye => "bye",
        }
    }

    /// Parses a wire name; anything unrecognized is [`PresenceReason::Manual`]
    /// (Dart's fallback).
    #[must_use]
    pub fn parse(v: &str) -> PresenceReason {
        match v {
            "idle" => PresenceReason::Idle,
            "minimised" => PresenceReason::Minimised,
            "bye" => PresenceReason::Bye,
            _ => PresenceReason::Manual,
        }
    }

    /// [`PresenceReason::parse`] on a JSON value; non-strings are
    /// [`PresenceReason::Manual`].
    #[must_use]
    pub fn parse_value(v: &Value) -> PresenceReason {
        v.as_str()
            .map_or(PresenceReason::Manual, PresenceReason::parse)
    }
}

/// What a presence is asked about ([`PresencePolicy::counts_for`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Purpose {
    /// The ready gate: who the server waits for before it plays.
    Gate,
    /// "2/3 ready": who the ready counter counts.
    #[serde(rename = "readyCounter")]
    ReadyCounter,
    /// Watched tracking (Jellyfin played, history): who is watching.
    Tracking,
    /// Getting Up next ready (warm relay readers, preloads).
    Preload,
    /// Social notifications (joins, queue adds, chat pop-ups) in full.
    #[serde(rename = "notifySocial")]
    NotifySocial,
}

impl Purpose {
    /// The variants in Dart `Purpose.values` declaration order.
    pub const ALL: [Purpose; 5] = [
        Purpose::Gate,
        Purpose::ReadyCounter,
        Purpose::Tracking,
        Purpose::Preload,
        Purpose::NotifySocial,
    ];
}

/// The one table of what a presence counts for (D1, D2):
///
/// | purpose      | joining | in | away | gone |
/// |--------------|---------|----|------|------|
/// | gate         | D2 *    | yes | no  | no   |
/// | readyCounter | yes     | yes | no  | no   |
/// | tracking     | no      | yes | no  | no   |
/// | preload      | yes     | yes | no  | no   |
/// | notifySocial | yes     | yes | no  | no   |
///
/// \* A `joining` member never holds a PLAYING gate (it loads in the
/// background and comes in already in sync); while HELD it holds at most
/// [`PresencePolicy::joiner_hold`] from the moment it started joining, then
/// the others go on without it.
#[derive(Clone, Debug)]
pub struct PresencePolicy {
    /// How long a joiner may hold a HELD gate (D2); default
    /// [`JOINER_HOLD_SECS`].
    pub joiner_hold: Duration,
}

impl Default for PresencePolicy {
    fn default() -> Self {
        Self {
            joiner_hold: Duration::from_secs(JOINER_HOLD_SECS),
        }
    }
}

impl PresencePolicy {
    /// The default policy (Dart `const PresencePolicy()`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A policy with a custom joiner hold (Dart `joinerHold:`).
    #[must_use]
    pub fn with_joiner_hold(joiner_hold: Duration) -> Self {
        Self { joiner_hold }
    }

    /// Whether a member with `presence` counts for `purpose`, without
    /// gate context (Dart's default `playing: false`,
    /// `joiningFor: Duration.zero`).
    #[must_use]
    pub fn counts_for(&self, presence: Presence, purpose: Purpose) -> bool {
        self.counts_for_ctx(presence, purpose, false, Duration::ZERO)
    }

    /// Whether a member with `presence` counts for `purpose`, with the
    /// gate's context: `playing` (the transport is `playing`) and
    /// `joining_for` (how long it has been joining, on the server's
    /// clock). Only [`Purpose::Gate`] with a `joining` member reads them.
    #[must_use]
    pub fn counts_for_ctx(
        &self,
        presence: Presence,
        purpose: Purpose,
        playing: bool,
        joining_for: Duration,
    ) -> bool {
        match presence {
            Presence::Watching => true,
            Presence::Away | Presence::Gone => false,
            Presence::Joining => match purpose {
                Purpose::Gate => !playing && joining_for < self.joiner_hold,
                Purpose::Tracking => false,
                Purpose::ReadyCounter | Purpose::Preload | Purpose::NotifySocial => true,
            },
        }
    }
}

/// D9 "alone": no other member is connected. `others` are the presences of
/// everyone but oneself; `in`, `joining` and `away` are company, `gone` is
/// not. Auto sit-out (never when alone) and the social notifications read
/// this one definition.
#[must_use]
pub fn is_alone(others: impl IntoIterator<Item = Presence>) -> bool {
    others.into_iter().all(|p| p == Presence::Gone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(policy: &PresencePolicy, p: Presence) -> String {
        Purpose::ALL
            .iter()
            .map(|&purpose| {
                if policy.counts_for(p, purpose) {
                    'y'
                } else {
                    '-'
                }
            })
            .collect()
    }

    #[test]
    fn the_table_what_each_presence_counts_for() {
        // Port of presence_test.dart "the table".
        let policy = PresencePolicy::new();
        assert_eq!(
            Purpose::ALL,
            [
                Purpose::Gate,
                Purpose::ReadyCounter,
                Purpose::Tracking,
                Purpose::Preload,
                Purpose::NotifySocial
            ]
        );
        assert_eq!(row(&policy, Presence::Joining), "yy-yy");
        assert_eq!(row(&policy, Presence::Watching), "yyyyy");
        assert_eq!(row(&policy, Presence::Away), "-----");
        assert_eq!(row(&policy, Presence::Gone), "-----");
    }

    #[test]
    fn every_table_cell_explicitly() {
        let policy = PresencePolicy::new();
        let cases: [(Presence, Purpose, bool); 20] = [
            // joining: gate is D2 (held, just joined here), no tracking.
            (Presence::Joining, Purpose::Gate, true),
            (Presence::Joining, Purpose::ReadyCounter, true),
            (Presence::Joining, Purpose::Tracking, false),
            (Presence::Joining, Purpose::Preload, true),
            (Presence::Joining, Purpose::NotifySocial, true),
            // watching: everything.
            (Presence::Watching, Purpose::Gate, true),
            (Presence::Watching, Purpose::ReadyCounter, true),
            (Presence::Watching, Purpose::Tracking, true),
            (Presence::Watching, Purpose::Preload, true),
            (Presence::Watching, Purpose::NotifySocial, true),
            // away: nothing.
            (Presence::Away, Purpose::Gate, false),
            (Presence::Away, Purpose::ReadyCounter, false),
            (Presence::Away, Purpose::Tracking, false),
            (Presence::Away, Purpose::Preload, false),
            (Presence::Away, Purpose::NotifySocial, false),
            // gone: nothing.
            (Presence::Gone, Purpose::Gate, false),
            (Presence::Gone, Purpose::ReadyCounter, false),
            (Presence::Gone, Purpose::Tracking, false),
            (Presence::Gone, Purpose::Preload, false),
            (Presence::Gone, Purpose::NotifySocial, false),
        ];
        for (presence, purpose, expected) in cases {
            assert_eq!(
                policy.counts_for(presence, purpose),
                expected,
                "{presence:?} for {purpose:?}"
            );
        }
    }

    #[test]
    fn d2_a_joiner_never_holds_a_playing_gate_a_held_one_at_most_joiner_hold() {
        // Port of presence_test.dart's D2 test.
        let policy = PresencePolicy::new();
        assert!(!policy.counts_for_ctx(Presence::Joining, Purpose::Gate, true, Duration::ZERO));
        assert!(policy.counts_for_ctx(
            Presence::Joining,
            Purpose::Gate,
            false,
            Duration::from_secs(14)
        ));
        assert!(!policy.counts_for_ctx(
            Presence::Joining,
            Purpose::Gate,
            false,
            Duration::from_secs(15)
        ));
        let short = PresencePolicy::with_joiner_hold(Duration::from_secs(2));
        assert!(!short.counts_for_ctx(
            Presence::Joining,
            Purpose::Gate,
            false,
            Duration::from_secs(2)
        ));
        assert!(policy.counts_for_ctx(Presence::Watching, Purpose::Gate, true, Duration::ZERO));
    }

    #[test]
    fn joiner_hold_boundary_is_sub_second_exact() {
        let policy = PresencePolicy::new();
        assert!(policy.counts_for_ctx(
            Presence::Joining,
            Purpose::Gate,
            false,
            Duration::from_millis(14_999)
        ));
        assert!(!policy.counts_for_ctx(
            Presence::Joining,
            Purpose::Gate,
            false,
            Duration::from_millis(15_000)
        ));
    }

    #[test]
    fn joining_context_does_not_touch_the_other_purposes() {
        // Only the gate cell reads playing/joiningFor; a joiner counts for
        // the ready counter, preloads and social notifications no matter
        // how long it has been joining or what the transport does.
        let policy = PresencePolicy::new();
        for &purpose in [
            Purpose::ReadyCounter,
            Purpose::Preload,
            Purpose::NotifySocial,
        ]
        .iter()
        {
            assert!(
                policy.counts_for_ctx(Presence::Joining, purpose, true, Duration::from_secs(3600)),
                "joining for {purpose:?} even while playing, an hour in"
            );
        }
        assert!(!policy.counts_for_ctx(
            Presence::Joining,
            Purpose::Tracking,
            false,
            Duration::from_secs(3600)
        ));
    }

    #[test]
    fn away_and_gone_count_for_nothing_even_with_gate_context() {
        let policy = PresencePolicy::new();
        for &presence in [Presence::Away, Presence::Gone].iter() {
            for &purpose in Purpose::ALL.iter() {
                assert!(
                    !policy.counts_for_ctx(presence, purpose, true, Duration::from_secs(1)),
                    "{presence:?} never counts for {purpose:?}"
                );
            }
        }
    }

    #[test]
    fn watching_counts_with_or_without_context() {
        let policy = PresencePolicy::new();
        for &purpose in Purpose::ALL.iter() {
            assert!(
                policy.counts_for_ctx(Presence::Watching, purpose, true, Duration::from_secs(3600)),
                "watching counts for {purpose:?} even while playing"
            );
            assert!(policy.counts_for(Presence::Watching, purpose));
        }
    }

    #[test]
    fn wire_names_round_trip() {
        // Port of presence_test.dart "wire names".
        assert_eq!(
            Presence::ALL.map(Presence::wire),
            ["joining", "in", "away", "gone"]
        );
        for &p in Presence::ALL.iter() {
            assert_eq!(Presence::parse(p.wire()), Some(p));
        }
        assert_eq!(Presence::parse("watching"), None, "the wire says in");
        assert_eq!(Presence::parse(""), None);
        assert_eq!(Presence::parse("In"), None);
    }

    #[test]
    fn presence_parses_from_json_values() {
        assert_eq!(
            Presence::parse_value(&json!("in")),
            Some(Presence::Watching)
        );
        assert_eq!(Presence::parse_value(&json!("gone")), Some(Presence::Gone));
        assert_eq!(Presence::parse_value(&json!("watching")), None);
        assert_eq!(Presence::parse_value(&json!(null)), None);
        assert_eq!(Presence::parse_value(&json!(42)), None);
    }

    #[test]
    fn reason_parse_falls_back_to_manual() {
        // Port of presence_test.dart's reason lines.
        assert_eq!(
            PresenceReason::parse("minimised"),
            PresenceReason::Minimised
        );
        assert_eq!(PresenceReason::parse("nonsense"), PresenceReason::Manual);
        assert_eq!(PresenceReason::parse("manual"), PresenceReason::Manual);
        assert_eq!(PresenceReason::parse("idle"), PresenceReason::Idle);
        assert_eq!(PresenceReason::parse("bye"), PresenceReason::Bye);
        assert_eq!(PresenceReason::parse(""), PresenceReason::Manual);
        assert_eq!(
            PresenceReason::parse_value(&json!("bye")),
            PresenceReason::Bye
        );
        assert_eq!(
            PresenceReason::parse_value(&json!(null)),
            PresenceReason::Manual
        );
        assert_eq!(
            PresenceReason::parse_value(&json!(7)),
            PresenceReason::Manual
        );
        assert_eq!(PresenceReason::default(), PresenceReason::Manual);
    }

    #[test]
    fn default_policy_holds_for_the_documented_fifteen_seconds() {
        // PROTOCOL.md "Presence": joining holds a HELD gate at most 15 s.
        let policy = PresencePolicy::default();
        assert_eq!(policy.joiner_hold, Duration::from_secs(JOINER_HOLD_SECS));
        assert_eq!(policy.joiner_hold, Duration::from_secs(15));
        assert_eq!(PresencePolicy::new().joiner_hold, policy.joiner_hold);
    }

    #[test]
    fn alone_nobody_else_connected_gone_is_not_company() {
        // Port of presence_test.dart "alone".
        assert!(is_alone([]));
        assert!(is_alone([Presence::Gone, Presence::Gone]));
        assert!(!is_alone([Presence::Gone, Presence::Away]));
        assert!(!is_alone([Presence::Joining]));
        assert!(!is_alone([Presence::Watching]));
        // Every non-gone presence is company.
        assert!(!is_alone([Presence::Away, Presence::Gone, Presence::Gone]));
    }

    #[test]
    fn presence_wire_serde_matches_the_wire_names() {
        assert_eq!(
            serde_json::to_value(Presence::Watching).unwrap(),
            json!("in")
        );
        assert_eq!(
            serde_json::to_value(Presence::Joining).unwrap(),
            json!("joining")
        );
        assert_eq!(serde_json::to_value(Presence::Away).unwrap(), json!("away"));
        assert_eq!(serde_json::to_value(Presence::Gone).unwrap(), json!("gone"));
        for &p in Presence::ALL.iter() {
            assert_eq!(
                serde_json::from_value::<Presence>(json!(p.wire())).unwrap(),
                p
            );
        }
        // `watching` is not a wire name; serde is strict, parse gives None.
        assert!(serde_json::from_value::<Presence>(json!("watching")).is_err());
    }

    #[test]
    fn reason_and_purpose_serde_match_the_dart_names() {
        for &r in PresenceReason::ALL.iter() {
            assert_eq!(
                serde_json::to_value(r).unwrap(),
                json!(r.wire()),
                "reason {r:?} wire"
            );
            assert_eq!(
                serde_json::from_value::<PresenceReason>(json!(r.wire())).unwrap(),
                r
            );
        }
        assert_eq!(
            serde_json::to_value(Purpose::ReadyCounter).unwrap(),
            json!("readyCounter")
        );
        assert_eq!(
            serde_json::to_value(Purpose::NotifySocial).unwrap(),
            json!("notifySocial")
        );
        assert_eq!(
            serde_json::from_value::<Purpose>(json!("readyCounter")).unwrap(),
            Purpose::ReadyCounter
        );
    }
}
