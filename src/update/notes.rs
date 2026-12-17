//! Release notes from the signed manifest (Dart `updater.dart`
//! `ReleaseChanges`/`ReleaseNotes`, `whats_new.dart`, `whats_new_card.dart`).
//! Older manifests carry only a one-line `notes`; newer ones add
//! `highlights` and `changes` (Added / Changed / Fixed).
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChangeKind {
    Added,
    Changed,
    Fixed,
}

impl ChangeKind {
    pub(crate) const ALL: [ChangeKind; 3] = [ChangeKind::Added, ChangeKind::Changed, ChangeKind::Fixed];

    pub(crate) fn name(self) -> &'static str {
        match self {
            ChangeKind::Added => "added",
            ChangeKind::Changed => "changed",
            ChangeKind::Fixed => "fixed",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            ChangeKind::Added => "Added",
            ChangeKind::Changed => "Changed",
            ChangeKind::Fixed => "Fixed",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReleaseChanges {
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub fixed: Vec<String>,
}

fn trimmed_strings(value: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

impl ReleaseChanges {
    /// Lenient manifest/JSON read: non-map, wrong fields or blank entries
    /// are dropped; an empty change set reads as `None`.
    pub(crate) fn from_json(json: &Value) -> Option<Self> {
        let map = json.as_object()?;
        let changes = Self {
            added: trimmed_strings(map.get("added")),
            changed: trimmed_strings(map.get("changed")),
            fixed: trimmed_strings(map.get("fixed")),
        };
        (!changes.is_empty()).then_some(changes)
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "added".to_owned(),
            Value::Array(self.added.iter().cloned().map(Value::String).collect()),
        );
        map.insert(
            "changed".to_owned(),
            Value::Array(self.changed.iter().cloned().map(Value::String).collect()),
        );
        map.insert(
            "fixed".to_owned(),
            Value::Array(self.fixed.iter().cloned().map(Value::String).collect()),
        );
        Value::Object(map)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.fixed.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.added.len() + self.changed.len() + self.fixed.len()
    }

    pub(crate) fn of(&self, kind: ChangeKind) -> &[String] {
        match kind {
            ChangeKind::Added => &self.added,
            ChangeKind::Changed => &self.changed,
            ChangeKind::Fixed => &self.fixed,
        }
    }

    /// First `n` items, Added before Changed before Fixed
    /// (`topChanges`).
    pub(crate) fn top(&self, n: usize) -> Vec<(ChangeKind, String)> {
        let mut out = Vec::new();
        for kind in ChangeKind::ALL {
            for item in self.of(kind) {
                if out.len() >= n {
                    return out;
                }
                out.push((kind, item.clone()));
            }
        }
        out
    }
}

/// The manifest's `highlights`, read leniently (`releaseHighlights`).
pub(crate) fn release_highlights(json: Option<&Value>) -> Vec<String> {
    trimmed_strings(json)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReleaseNotes {
    pub version: String,
    /// The one-line notes (all a manifest from before the changelog has).
    pub notes: String,
    /// `None` in manifests from before the changelog (show `notes` then).
    pub changes: Option<ReleaseChanges>,
    /// The few lines shown first; empty in manifests from before them.
    pub highlights: Vec<String>,
}

impl ReleaseNotes {
    pub(crate) fn new(version: impl Into<String>) -> Self {
        Self {
            version: version.into(),
            ..Self::default()
        }
    }

    /// The card's content for a checked or installed manifest
    /// (`ReleaseNotes.of`).
    pub(crate) fn of(release: &super::feed::Release) -> Self {
        Self {
            version: release.version.to_string(),
            notes: release.notes.clone(),
            changes: release.changes.clone(),
            highlights: release.highlights.clone(),
        }
    }

    /// `None` for anything unreadable (`ReleaseNotes.fromJson`).
    pub(crate) fn from_json(json: &Value) -> Option<Self> {
        let map = json.as_object()?;
        let version = map
            .get("version")
            .and_then(Value::as_str)
            .filter(|version| !version.is_empty())?;
        let notes = map.get("notes").and_then(Value::as_str).unwrap_or("");
        Some(Self {
            version: version.to_owned(),
            notes: notes.to_owned(),
            changes: map.get("changes").and_then(ReleaseChanges::from_json),
            highlights: release_highlights(map.get("highlights")),
        })
    }

    /// Kept-notes settings shape (`ReleaseNotes.toJson`).
    pub(crate) fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("version".to_owned(), Value::String(self.version.clone()));
        map.insert("notes".to_owned(), Value::String(self.notes.clone()));
        if let Some(changes) = &self.changes {
            map.insert("changes".to_owned(), changes.to_json());
        }
        if !self.highlights.is_empty() {
            map.insert(
                "highlights".to_owned(),
                Value::Array(self.highlights.iter().cloned().map(Value::String).collect()),
            );
        }
        Value::Object(map)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.notes.trim().is_empty()
            && self.changes.as_ref().is_none_or(ReleaseChanges::is_empty)
            && self.highlights.is_empty()
    }

    /// The manifest carries structured notes (`changes` or `highlights`).
    pub(crate) fn told(&self) -> bool {
        self.changes.is_some() || !self.highlights.is_empty()
    }

    /// How many items the card shows before "All changes" without
    /// highlights.
    pub(crate) const FIRST_ITEMS: usize = 4;

    /// The card folds "All changes" behind a button.
    pub(crate) fn folded(&self) -> bool {
        self.changes.as_ref().is_some_and(|changes| {
            !self.highlights.is_empty() || changes.len() > Self::FIRST_ITEMS
        })
    }

    /// The mask preview lines: highlights, else the first changes.
    pub(crate) fn preview(&self, n: usize) -> Vec<(Option<ChangeKind>, String)> {
        if !self.highlights.is_empty() {
            return self
                .highlights
                .iter()
                .take(n)
                .map(|item| (None, item.clone()))
                .collect();
        }
        self.changes
            .as_ref()
            .map(|changes| {
                changes
                    .top(n)
                    .into_iter()
                    .map(|(kind, item)| (Some(kind), item))
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn changes_read_leniently_and_drop_blanks_unknown_keys() {
        let parsed = ReleaseChanges::from_json(&json!({
            "added": [" One ", "", 7],
            "changed": "nope",
            "fixed": ["Two"],
            "other": ["ignored"],
        }))
        .unwrap();
        assert_eq!(parsed.added, ["One"]);
        assert_eq!(parsed.changed, Vec::<String>::new());
        assert_eq!(parsed.fixed, ["Two"]);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed.top(3),
            vec![
                (ChangeKind::Added, "One".to_owned()),
                (ChangeKind::Fixed, "Two".to_owned())
            ]
        );
        assert!(ReleaseChanges::from_json(&json!({"added": [" "], "fixed": []})).is_none());
        assert!(ReleaseChanges::from_json(&json!("x")).is_none());
    }

    #[test]
    fn notes_round_trip_and_rules() {
        let notes = ReleaseNotes {
            version: "1.3.3".to_owned(),
            notes: "Chat, relay".to_owned(),
            changes: Some(ReleaseChanges {
                added: vec!["A".to_owned()],
                changed: vec![],
                fixed: vec!["F".to_owned()],
            }),
            highlights: vec!["H".to_owned()],
        };
        let back = ReleaseNotes::from_json(&notes.to_json()).unwrap();
        assert_eq!(back, notes);
        assert!(notes.told());
        assert!(notes.folded());
        assert_eq!(
            notes.preview(3),
            vec![(None, "H".to_owned())]
        );

        let old = ReleaseNotes::from_json(&json!({"version":"1.2.0","notes":"Fix"}))
            .unwrap();
        assert_eq!(old.changes, None);
        assert!(old.highlights.is_empty());
        assert!(!old.told());
        let back_old = ReleaseNotes::from_json(&old.to_json()).unwrap();
        assert_eq!(back_old, old);

        assert!(ReleaseNotes::from_json(&json!({"notes":"no version"})).is_none());
        assert!(ReleaseNotes::from_json(&json!({"version":"","notes":"x"})).is_none());
        assert!(ReleaseNotes::from_json(&json!("junk")).is_none());
        assert!(ReleaseNotes::new("1.0.0").is_empty());
        assert!(!ReleaseNotes {
            version: "1.0.0".to_owned(),
            notes: "Fixes".to_owned(),
            ..Default::default()
        }
        .is_empty());
    }

    #[test]
    fn folded_only_with_highlights_or_more_than_four_items() {
        let few = ReleaseNotes {
            version: "1.0.0".to_owned(),
            changes: Some(ReleaseChanges {
                added: vec!["a".to_owned()],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!few.folded());
        let many = ReleaseNotes {
            version: "1.0.0".to_owned(),
            changes: Some(ReleaseChanges {
                added: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
                fixed: vec!["d".to_owned(), "e".to_owned()],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(many.folded());
        assert_eq!(
            many.preview(3).iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
    }
}
