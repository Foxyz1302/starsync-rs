//! Device watch history for local and room playback, judged with
//! core's `WatchSession` verdicts. A port of Dart
//! `apps/desktop/lib/src/watch/watch_history.dart`'s `WatchHistory`
//! + `WatchKey.file` record rules (the tracker half,
//! `watch_tracker.dart`, is fed by the player in `state/files.rs`).
//!
//! Persistence: one text file (`watch_history.txt`) beside the
//! identity file, unix 0600, written atomically (temp file +
//! rename) — the `ConnectSettings`/`IdentityStore` pattern. Dart
//! keeps this in a Hive box; the file shape here is the Rust port's
//! (see the slice report). Reads are bounded (8 MiB cap; a larger
//! or unreadable file reads as empty history).
//!
//! Cap: Dart's history is unbounded. Ours keeps at most
//! [`WATCH_CAP`] entries, pruning the oldest by time — a documented
//! addition so the file cannot grow without bound.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use starsync_core::watch_session::{WatchOutcome, WatchVerdict};

use crate::state::settings::{escape, unescape};
use crate::sync::IdentityStore;

/// Entries kept (Dart: unbounded — see module docs).
pub const WATCH_CAP: usize = 2000;

/// Bounded store read (never `fs::read` a store file whole).
const MAX_STORE_BYTES: u64 = 8 << 20;

/// What the history holds for a key: watched (played), or where to
/// resume, and when (Dart `WatchEntry`; the `MediaRef` is dropped —
/// L2/AniList is deferred, and the title carries the display name).
#[derive(Debug, Clone, PartialEq)]
pub struct WatchEntry {
    pub played: bool,
    /// Seconds; 0 when played or none.
    pub resume_at: f64,
    pub title: String,
    /// Epoch milliseconds of the last record.
    pub at_ms: i64,
}

/// The watch key of a local file (Dart `WatchKey.file`).
pub fn file_key(path: &str) -> String {
    format!("file:{path}")
}

type Entries = HashMap<String, WatchEntry>;

/// The queue holds a ticket, not a separate full history per edit.
#[derive(Debug, Clone, Default)]
pub(crate) struct PendingHistory(Arc<Mutex<Option<Arc<Entries>>>>);

impl PendingHistory {
    pub(crate) fn write_latest(self, path: PathBuf) {
        let snapshot = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(entries) = snapshot {
            WatchStore::write(&path, &entries);
        }
    }
}

#[derive(Debug, Clone)]
pub struct WatchStore {
    entries: Arc<Entries>,
    pending: PendingHistory,
    path: Option<PathBuf>,
}

impl Default for WatchStore {
    fn default() -> Self {
        Self::ephemeral()
    }
}

impl WatchStore {
    /// In-memory only until [`WatchStore::load`] gives it a file
    /// (`State::default` and tests must not touch the disk).
    pub fn ephemeral() -> Self {
        Self {
            entries: Arc::default(),
            pending: PendingHistory::default(),
            path: None,
        }
    }

    pub fn load(path: PathBuf) -> Self {
        let mut store = Self {
            entries: Arc::default(),
            pending: PendingHistory::default(),
            path: Some(path.clone()),
        };
        let text = read_bounded(&path, MAX_STORE_BYTES).unwrap_or_default();
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("w=") else { continue };
            let mut parts = rest.split('\t');
            let (Some(key), Some(played), Some(resume), Some(at), Some(title)) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) else {
                continue;
            };
            Arc::make_mut(&mut store.entries).insert(
                unescape(key),
                WatchEntry {
                    played: played == "1",
                    resume_at: resume.parse::<f64>().unwrap_or(0.0),
                    title: unescape(title),
                    at_ms: at.parse::<i64>().unwrap_or(0),
                },
            );
        }
        Self::prune(Arc::make_mut(&mut store.entries));
        store
    }

    /// `watch_history.txt` beside the identity file (same data dir).
    pub fn load_default() -> Self {
        let path = crate::platform::paths::data_dir_current().join("watch_history.txt");
        Self::load(path)
    }

    pub fn entry_for_path(&self, path: &str) -> Option<&WatchEntry> {
        self.entries.get(&file_key(path))
    }

    /// Whether [path] counts as watched here.
    pub fn is_played(&self, path: &str) -> bool {
        self.entry_for_path(path).is_some_and(|e| e.played)
    }

    /// Progress fraction toward played, for tile bars (the caller
    /// supplies the runtime from the thumbnail/duration when known;
    /// a played entry is 1).
    pub fn progress_of(&self, path: &str, runtime_secs: f64) -> f64 {
        match self.entry_for_path(path) {
            None => 0.0,
            Some(e) if e.played => 1.0,
            Some(e) => {
                if runtime_secs > 0.0 && e.resume_at > 0.0 {
                    (e.resume_at / runtime_secs).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            }
        }
    }

    /// One closed watch, by its verdict (Dart `WatchHistory.record`
    /// for file keys): played/keep-played -> played (resume goes);
    /// partial -> resume point unless played before (it stays
    /// played); peek -> no change.
    pub fn record_verdict(&mut self, path: &str, verdict: &WatchVerdict, title: &str, at_ms: i64) {
        self.record_key(file_key(path), verdict, title, at_ms);
    }

    pub(crate) fn entry_for_key(&self, key: &str) -> Option<&WatchEntry> {
        self.entries.get(key)
    }

    pub(crate) fn record_key(&mut self, key: String, verdict: &WatchVerdict, title: &str, at_ms: i64) {
        let before_played = self.entries.get(&key).is_some_and(|e| e.played);
        let next = match verdict.outcome {
            WatchOutcome::Played | WatchOutcome::KeepPlayed => WatchEntry {
                played: true,
                resume_at: 0.0,
                title: title.to_owned(),
                at_ms,
            },
            WatchOutcome::Partial => WatchEntry {
                played: before_played,
                resume_at: if before_played {
                    0.0
                } else {
                    verdict.resume_at.unwrap_or(0.0)
                },
                title: title.to_owned(),
                at_ms,
            },
            WatchOutcome::Peek => return,
        };
        self.update(|entries| { entries.insert(key, next); });
    }

    /// A manual mark (the file details panel's Mark watched).
    pub fn set_played(&mut self, path: &str, played: bool, title: &str, at_ms: i64) {
        let key = file_key(path);
        self.update(|entries| {
            let entry = entries.entry(key).or_insert_with(|| WatchEntry {
                played, resume_at: 0.0, title: title.to_owned(), at_ms,
            });
            if played && entry.title != title {
                entry.title = title.to_owned();
            }
            entry.played = played;
            entry.resume_at = 0.0;
            entry.at_ms = at_ms;
        });
    }

    fn update(&mut self, edit: impl FnOnce(&mut Entries)) {
        // Drop the superseded snapshot before editing so bursts can reuse
        // the same allocation. Copy only if a reader already took it.
        let mut pending = self.pending.0.lock().unwrap_or_else(|e| e.into_inner());
        let queued = pending.take().is_some();
        let entries = Arc::make_mut(&mut self.entries);
        edit(entries);
        Self::prune(entries);
        if let Some(path) = &self.path {
            *pending = Some(self.entries.clone());
            if !queued {
                drop(pending);
                crate::state::settings::persist_history(path.clone(), self.pending.clone());
            }
        }
    }

    /// Every entry, newest first (Dart `WatchHistory.entries`).
    #[cfg(test)]
    pub fn entries_newest_first(&self) -> Vec<(String, WatchEntry)> {
        let mut out: Vec<(String, WatchEntry)> =
            self.entries.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        out.sort_by(|a, b| b.1.at_ms.cmp(&a.1.at_ms));
        out
    }

    fn prune(entries: &mut Entries) {
        while entries.len() > WATCH_CAP {
            let oldest = entries
                .iter()
                .min_by_key(|(_, e)| e.at_ms)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    entries.remove(&k);
                }
                None => break,
            }
        }
    }

    fn write(path: &std::path::Path, entries: &Entries) {
        let Some(parent) = path.parent() else { return };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let mut items: Vec<(&String, &WatchEntry)> = entries.iter().collect();
        items.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let mut body = String::new();
        for (key, e) in items {
            body.push_str(&format!(
                "w={}\t{}\t{}\t{}\t{}\n",
                escape(key),
                if e.played { 1 } else { 0 },
                e.resume_at,
                e.at_ms,
                escape(&e.title)
            ));
        }
        let tmp = parent.join(format!("watch_history.txt.tmp-{}", std::process::id()));
        let written = (|| -> std::io::Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Reads at most [cap] bytes of [path] (never an unbounded read);
/// `None` when the file is missing, unreadable, or over the cap.
pub(crate) fn read_bounded_bytes(path: &std::path::Path, cap: u64) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(cap + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > cap {
        return None;
    }
    Some(buf)
}

/// [`read_bounded_bytes`] as lossy text.
pub(crate) fn read_bounded_str(path: &std::path::Path, cap: u64) -> Option<String> {
    read_bounded_bytes(path, cap).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Reads at most [cap] bytes of [path] as text (never unbounded).
pub(crate) fn read_bounded(path: &std::path::Path, cap: u64) -> Option<String> {
    read_bounded_str(path, cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "starsync-watch-{tag}-{}",
            std::process::id()
        ))
    }

    #[test]
    fn verdict_rules_played_partial_peek_and_keep_played() {
        let mut s = WatchStore::ephemeral();
        let path = "/lib/Show - 01.mkv";
        // Partial: resume point kept.
        s.record_verdict(
            path,
            &WatchVerdict {
                outcome: WatchOutcome::Partial,
                resume_at: Some(450.0),
            },
            "Show - 01",
            1000,
        );
        let e = s.entry_for_path(path).expect("entry");
        assert!(!e.played);
        assert_eq!(e.resume_at, 450.0);
        // Peek: unchanged.
        s.record_verdict(
            path,
            &WatchVerdict {
                outcome: WatchOutcome::Peek,
                resume_at: None,
            },
            "Show - 01",
            2000,
        );
        assert_eq!(s.entry_for_path(path).unwrap().at_ms, 1000);
        // Played: played, resume cleared.
        s.record_verdict(
            path,
            &WatchVerdict {
                outcome: WatchOutcome::Played,
                resume_at: None,
            },
            "Show - 01",
            3000,
        );
        let e = s.entry_for_path(path).unwrap();
        assert!(e.played);
        assert_eq!(e.resume_at, 0.0);
        // Partial after played: stays played, no resume.
        s.record_verdict(
            path,
            &WatchVerdict {
                outcome: WatchOutcome::Partial,
                resume_at: Some(10.0),
            },
            "Show - 01",
            4000,
        );
        let e = s.entry_for_path(path).unwrap();
        assert!(e.played);
        assert_eq!(e.resume_at, 0.0);
        // Manual unmark: played false, resume 0.
        s.set_played(path, false, "Show - 01", 5000);
        let e = s.entry_for_path(path).unwrap();
        assert!(!e.played && e.resume_at == 0.0);
    }

    #[test]
    fn rapid_history_edits_flush_the_latest_state_for_each_file() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("owner.txt");
        let b = dir.path().join("guest.txt");
        let mut owner = WatchStore::load(a.clone());
        let mut guest = WatchStore::load(b.clone());
        for i in 0..100 {
            owner.set_played("clip", i % 2 == 0, "Owner", i);
            guest.set_played("clip", i % 2 != 0, "Guest", i);
        }
        assert!(!owner.is_played("clip"));
        assert!(guest.is_played("clip"));
        drop((owner, guest));
        crate::state::settings::flush_persist_worker();
        let owner = WatchStore::load(a);
        assert!(!owner.is_played("clip"));
        assert_eq!(owner.entry_for_path("clip").unwrap().at_ms, 99);
        assert!(WatchStore::load(b).is_played("clip"));
    }

    #[test]
    fn store_round_trip_cap_and_mode() {
        let dir = temp_path("roundtrip");
        let path = dir.join("watch_history.txt");
        let mut s = WatchStore::load(path.clone());
        s.record_verdict(
            "/lib/A - 01.mkv",
            &WatchVerdict {
                outcome: WatchOutcome::Partial,
                resume_at: Some(61.5),
            },
            "A - 01",
            111,
        );
        s.set_played("/lib/B - 02.mkv", true, "B - 02", 222);
        crate::state::settings::flush_persist_worker();
        let reloaded = WatchStore::load(path.clone());
        let a = reloaded.entry_for_path("/lib/A - 01.mkv").expect("a");
        assert!(!a.played && a.resume_at == 61.5 && a.at_ms == 111);
        assert_eq!(a.title, "A - 01");
        assert!(reloaded.is_played("/lib/B - 02.mkv"));
        let newest = reloaded.entries_newest_first();
        assert_eq!(newest[0].0, file_key("/lib/B - 02.mkv"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "watch store is 0600");
        }

        // Cap: oldest pruned.
        let mut big = WatchStore::ephemeral();
        for i in 0..(WATCH_CAP + 5) {
            big.set_played(&format!("/lib/f{i}.mkv"), true, "t", i as i64);
        }
        assert_eq!(big.entries_newest_first().len(), WATCH_CAP);
        assert!(big.entry_for_path("/lib/f0.mkv").is_none(), "oldest pruned");
        assert!(big.entry_for_path(&format!("/lib/f{WATCH_CAP}.mkv")).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
