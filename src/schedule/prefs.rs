//! Schedule board preferences (`schedule_prefs.json` beside `settings.txt`):
//! small per-user view choices, currently whether each day's cards wrap
//! into extra card columns so the whole day fits without vertical scroll.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

const PREFS_VERSION: i64 = 1;
const PREFS_LIMIT: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SchedulePrefs {
    pub wrap: bool,
}

pub(super) fn default_path() -> PathBuf {
    crate::platform::paths::data_dir_current().join("schedule_prefs.json")
}

pub(super) fn load(path: &Path) -> SchedulePrefs {
    let Ok(file) = std::fs::File::open(path) else {
        return SchedulePrefs::default();
    };
    let mut text = String::new();
    if file.take(PREFS_LIMIT).read_to_string(&mut text).is_err() {
        return SchedulePrefs::default();
    }
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return SchedulePrefs::default();
    };
    SchedulePrefs {
        wrap: value.get("wrap").and_then(Value::as_bool).unwrap_or(false),
    }
}

pub(super) fn save(path: &Path, prefs: SchedulePrefs) {
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let value = json!({
        "version": PREFS_VERSION,
        "wrap": prefs.wrap,
    });
    if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(dir) {
        if serde_json::to_writer(&mut tmp, &value).is_ok() && tmp.flush().is_ok() {
            let _ = tmp.persist(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_prefs_round_trip_and_survive_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedule_prefs.json");
        assert_eq!(load(&path), SchedulePrefs { wrap: false });
        save(&path, SchedulePrefs { wrap: true });
        assert_eq!(load(&path), SchedulePrefs { wrap: true });
        save(&path, SchedulePrefs { wrap: false });
        assert_eq!(load(&path), SchedulePrefs { wrap: false });
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(load(&path), SchedulePrefs { wrap: false });
        std::fs::write(&path, br#"{"wrap": true}"#).unwrap();
        assert_eq!(load(&path), SchedulePrefs { wrap: true });
    }
}
