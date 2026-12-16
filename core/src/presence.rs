//! Presence standings and what each standing counts for
//! (`presence.dart`). Pure rules shared by server and app.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A member's standing, `members[].presence` on the wire. One each;
/// Loading (`members[].loading`) and Reconnecting
/// (`members[].goneSince`) are only labels on top of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Presence {
    /// Watching. The group waits only for their video. Wire `in`.
    #[serde(rename = "in")]
    In,
    /// Be right back, set on purpose: the group waits until they are back
    /// or someone continues without them.
    #[serde(rename = "brb")]
    Brb,
    /// Out, set automatically (no input for a while with nothing
    /// playing). Counts exactly like [`Presence::Out`].
    #[serde(rename = "afk")]
    Afk,
    /// Out: not waited for, not counted as watched.
    #[serde(rename = "out")]
    Out,
}

impl Presence {
    /// The wire name (`in` for [`Presence::In`]).
    pub fn wire(&self) -> &'static str {
        match self {
            Presence::In => "in",
            Presence::Brb => "brb",
            Presence::Afk => "afk",
            Presence::Out => "out",
        }
    }

    /// [`Presence::as_str`] is the wire name; kept as a short alias.
    pub fn as_str(&self) -> &'static str {
        self.wire()
    }

    /// Not watching and not waited for (`afk` or `out`).
    pub fn is_out(&self) -> bool {
        matches!(self, Presence::Afk | Presence::Out)
    }

    /// Parses a wire name; `None` for anything else (including the Dart
    /// enum name `watching` — the wire says `in`).
    pub fn parse(value: &str) -> Option<Presence> {
        match value {
            "in" => Some(Presence::In),
            "brb" => Some(Presence::Brb),
            "afk" => Some(Presence::Afk),
            "out" => Some(Presence::Out),
            _ => None,
        }
    }
}

impl std::fmt::Display for Presence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.wire())
    }
}

impl std::str::FromStr for Presence {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Presence::parse(s).ok_or(())
    }
}

/// Why a member went out (`presence.reason`, the feed line's `reason`):
/// by hand, its window minimised while it played, its player closed, or
/// left out by someone continuing without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PresenceReason {
    #[default]
    Manual,
    Minimised,
    Closed,
    Continued,
}

impl PresenceReason {
    /// The wire name (`continue` for [`PresenceReason::Continued`]).
    pub fn wire(&self) -> &'static str {
        match self {
            PresenceReason::Manual => "manual",
            PresenceReason::Minimised => "minimised",
            PresenceReason::Closed => "closed",
            PresenceReason::Continued => "continue",
        }
    }

    /// Dart `PresenceReason.parse`: tolerant — `continue` (and the enum
    /// name `continued`) map to [`PresenceReason::Continued`], every
    /// other unknown value to [`PresenceReason::Manual`].
    pub fn parse(value: &str) -> PresenceReason {
        match value {
            "continue" | "continued" => PresenceReason::Continued,
            "minimised" => PresenceReason::Minimised,
            "closed" => PresenceReason::Closed,
            "manual" => PresenceReason::Manual,
            _ => PresenceReason::Manual,
        }
    }
}

impl Serialize for PresenceReason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.wire())
    }
}

impl<'de> Deserialize<'de> for PresenceReason {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(PresenceReason::parse(&value))
    }
}

/// What a standing is asked about ([PresencePolicy::counts_for]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Purpose {
    /// Watched tracking (Jellyfin played, history): who is watching.
    Tracking,
    /// Getting Up next ready (warm relay readers, preloads).
    Preload,
    /// Social notifications (joins, queue adds, chat pop-ups) in full.
    NotifySocial,
}

/// The one table of what a standing counts for:
///
/// | purpose      | in  | brb | afk | out | gone (any) |
/// |--------------|-----|-----|-----|-----|------------|
/// | tracking     | yes | yes | no  | no  | no         |
/// | preload      | yes | yes | no  | no  | no         |
/// | notifySocial | yes | yes | no  | no  | no         |
///
/// A member still loading (`loading`) counts like `in` for preload and
/// notifications, not for tracking.
pub struct PresencePolicy;

impl PresencePolicy {
    /// Whether a member with [presence] counts for [purpose]; `gone`: it
    /// is disconnected (in its grace), `loading`: its player is not with
    /// the group yet.
    pub fn counts_for(presence: Presence, purpose: Purpose, gone: bool, loading: bool) -> bool {
        if gone || presence.is_out() {
            return false;
        }
        match purpose {
            Purpose::Tracking => !loading,
            Purpose::Preload | Purpose::NotifySocial => true,
        }
    }
}

/// "Alone": no other member is connected. `others_gone` says, for
/// everyone but oneself, whether they are disconnected; anyone
/// connected (whatever their standing) is company.
pub fn is_alone(others_gone: &[bool]) -> bool {
    others_gone.iter().all(|gone| *gone)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(presence: Presence, gone: bool, loading: bool) -> String {
        [Purpose::Tracking, Purpose::Preload, Purpose::NotifySocial]
            .iter()
            .map(|purpose| {
                if PresencePolicy::counts_for(presence, *purpose, gone, loading) {
                    'y'
                } else {
                    '-'
                }
            })
            .collect()
    }

    #[test]
    fn the_table_what_each_standing_counts_for() {
        assert_eq!(row(Presence::In, false, false), "yyy");
        assert_eq!(row(Presence::Brb, false, false), "yyy");
        assert_eq!(row(Presence::Afk, false, false), "---");
        assert_eq!(row(Presence::Out, false, false), "---");
        assert_eq!(row(Presence::In, false, true), "-yy");
        assert_eq!(row(Presence::In, true, false), "---");
        assert_eq!(row(Presence::Brb, true, false), "---");
        assert_eq!(row(Presence::Brb, false, true), "-yy");
        assert_eq!(row(Presence::Afk, false, true), "---");
        assert_eq!(row(Presence::Out, true, true), "---");
    }

    #[test]
    fn wire_names_afk_and_out_are_both_out() {
        let all = [Presence::In, Presence::Brb, Presence::Afk, Presence::Out];
        assert_eq!(
            all.iter().map(|p| p.wire()).collect::<Vec<_>>(),
            ["in", "brb", "afk", "out"]
        );
        for presence in all {
            assert_eq!(Presence::parse(presence.wire()), Some(presence));
        }
        assert_eq!(Presence::parse("watching"), None);
        assert_eq!(Presence::parse("away"), None);
        assert_eq!(
            all.iter().map(|p| p.is_out()).collect::<Vec<_>>(),
            [false, false, true, true]
        );
        assert_eq!(
            PresenceReason::parse("minimised"),
            PresenceReason::Minimised
        );
        assert_eq!(PresenceReason::parse("continue"), PresenceReason::Continued);
        assert_eq!(PresenceReason::Continued.wire(), "continue");
        assert_eq!(PresenceReason::parse("nonsense"), PresenceReason::Manual);
        assert_eq!(
            PresenceReason::parse("continued"),
            PresenceReason::Continued
        );
    }

    #[test]
    fn alone_nobody_else_connected() {
        assert!(is_alone(&[]));
        assert!(is_alone(&[true, true]));
        assert!(!is_alone(&[true, false]));
    }

    #[test]
    fn presence_serde_uses_wire_names() {
        assert_eq!(serde_json::to_string(&Presence::In).unwrap(), "\"in\"");
        assert_eq!(
            serde_json::from_str::<Presence>("\"brb\"").unwrap(),
            Presence::Brb
        );
        assert!(serde_json::from_str::<Presence>("\"watching\"").is_err());
        assert_eq!(
            serde_json::from_str::<PresenceReason>("\"continue\"").unwrap(),
            PresenceReason::Continued
        );
        assert_eq!(
            serde_json::from_str::<PresenceReason>("\"nonsense\"").unwrap(),
            PresenceReason::Manual
        );
        assert_eq!(
            serde_json::to_string(&PresenceReason::Continued).unwrap(),
            "\"continue\""
        );
    }
}
