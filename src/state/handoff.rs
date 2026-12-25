//! Paste/drop handoff (Dart `shell/handoff.dart` + the shell's
//! Ctrl+V wiring in `app_shell.dart`): classify clipboard files/text
//! and act on the card's choice. Invite text goes to the join offer
//! first (GUIDE: Ctrl+V opens "a pasted link, file or invite").
//! While the Up next panel is open, Ctrl+V adds straight to the
//! queue instead (`queue_ui.dart` `_paste`).

use rune::{TextEdit, Tx};
use starsync_core::library::{FileKind, kind_of};

use crate::state::{LibrarySource, ShellTab, State};

/// What was pasted (`Handoff` in Dart; the image variant has no
/// taker there either and is dropped here).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum HandoffItem {
    Videos(Vec<String>),
    Folder(String),
    Link(String),
}

fn path_of(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        percent_decode(rest)
    } else {
        p.to_owned()
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_absolute(p: &str) -> bool {
    if p.starts_with('/') || p.starts_with("\\\\") {
        return true;
    }
    let b = p.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn is_link(t: &str) -> bool {
    let lower = t.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && !t.chars().any(char::is_whitespace)
        && t.len() > lower.find("://").map(|i| i + 3).unwrap_or(usize::MAX)
}

// Prefer a complete file path before treating spaces as item separators.
fn queue_paste_items(files: &[std::path::PathBuf], text: &str) -> Vec<String> {
    let mut picks = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut add = |raw: &str| {
        let pick = if is_link(raw) {
            raw.to_owned()
        } else {
            let path = if raw.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("file://")) {
                let Some(file) = url::Url::parse(raw).ok().and_then(|url| url.to_file_path().ok()) else {
                    return false;
                };
                file.to_string_lossy().into_owned()
            } else {
                raw.to_owned()
            };
            if kind_of(&path) != FileKind::Video || !std::path::Path::new(&path).is_file() {
                return false;
            }
            path
        };
        if seen.insert(pick.clone()) {
            picks.push(pick);
        }
        true
    };
    for file in files {
        add(&file.to_string_lossy());
    }
    for line in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if !add(line) && line.contains(char::is_whitespace) {
            for part in line.split_whitespace() {
                add(part);
            }
        }
    }
    picks
}

/// Classify pasted [paths] (files first) or [text], mirroring Dart
/// `classifyHandoff`: videos win over folders; nonexistent paths
/// count for nothing.
pub(crate) fn classify_handoff(paths: &[String], text: Option<&str>) -> Option<HandoffItem> {
    let mut list: Vec<String> = paths
        .iter()
        .map(|p| path_of(p.trim()))
        .filter(|p| !p.trim().is_empty())
        .collect();
    if list.is_empty() {
        let t = text?.trim();
        if is_link(t) {
            return Some(HandoffItem::Link(t.to_owned()));
        }
        if let Some(open) = starsync_core::OpenLink::parse(t) {
            return Some(HandoffItem::Link(open.url));
        }
        let lines: Vec<String> = t
            .split(|c| c == '\r' || c == '\n')
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(path_of)
            .collect();
        if lines.is_empty() || !lines.iter().all(|l| is_absolute(l)) {
            return None;
        }
        list = lines;
    }
    classify_local(list)
}

fn classify_local(list: Vec<String>) -> Option<HandoffItem> {
    let videos: Vec<String> = list
        .iter()
        .filter(|p| {
            std::path::Path::new(p.as_str()).is_file() && kind_of(p) == FileKind::Video
        })
        .cloned()
        .collect();
    if !videos.is_empty() {
        return Some(HandoffItem::Videos(videos));
    }
    for p in &list {
        if std::path::Path::new(p).is_dir() {
            return Some(HandoffItem::Folder(p.clone()));
        }
    }
    None
}

/// A short name for a pasted link (its site, without `www.`) or a
/// file (Dart `handoffName`).
pub(crate) fn handoff_name(link_or_path: &str) -> String {
    let lower = link_or_path.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        if let Some(rest) = link_or_path.splitn(2, "://").nth(1) {
            let host = rest.split('/').next().unwrap_or(rest);
            if !host.is_empty() {
                let host = host.rsplit('@').next().unwrap_or(host);
                let host = host.split(':').next().unwrap_or(host);
                return host.strip_prefix("www.").unwrap_or(host).to_owned();
            }
        }
    }
    std::path::Path::new(link_or_path)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| link_or_path.to_owned())
}

impl State {
    /// Native file drops can go directly into an open queue. Text that
    /// looks like a path always goes through the handoff card first.
    pub(crate) fn drop_media_files(&mut self, files: &[std::path::PathBuf], tx: &mut Tx) {
        let mut seen = std::collections::HashSet::new();
        let paths = files
            .iter()
            .filter(|path| path.is_absolute() && seen.insert(path.as_path()))
            .filter_map(|path| path.to_str().map(str::to_owned))
            .collect();
        self.receive_drop(classify_local(paths), true, tx.clock());
    }

    pub(crate) fn drop_media_text(&mut self, text: &str, tx: &mut Tx) {
        let text = text.trim();
        if let Some(open) = starsync_core::OpenLink::parse(text) {
            self.receive_drop(Some(HandoffItem::Link(open.url)), true, tx.clock());
            return;
        }
        if let Some(invite) = starsync_core::invite_in(text) {
            self.offer_invite(invite);
            return;
        }
        if is_link(text) && url::Url::parse(text).is_ok_and(|url| url.host().is_some()) {
            self.receive_drop(Some(HandoffItem::Link(text.to_owned())), true, tx.clock());
            return;
        }
        let paths: Option<Vec<_>> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                let path = if line.starts_with("file://") {
                    url::Url::parse(line).ok()?.to_file_path().ok()?
                } else {
                    std::path::PathBuf::from(line)
                };
                if !path.is_absolute() {
                    return None;
                }
                path.into_os_string().into_string().ok()
            })
            .collect();
        self.receive_drop(paths.and_then(classify_local), false, tx.clock());
    }

    /// An externally triggered open link (`starsync://open?url=…`
    /// from the browser extension): validation already happened at
    /// the parser; show the handoff confirm card exactly like a
    /// dropped link text, but never auto-queue on an open panel —
    /// the card's choice is the second gate.
    pub(crate) fn offer_open_link(&mut self, url: String) {
        self.diag(&format!(
            "open link handoff for {}",
            handoff_name(&url)
        ));
        self.handoff = Some(HandoffItem::Link(url));
    }

    fn receive_drop(&mut self, item: Option<HandoffItem>, queue: bool, now: f64) {
        let Some(item) = item else {
            self.show_toast_at(now, "Drop a video, folder, link or invite");
            return;
        };
        let add =
            queue && self.queue_panel_open && self.sync.is_some() && !matches!(item, HandoffItem::Folder(_));
        self.handoff = Some(item);
        if add {
            self.queue_add_note = None;
            self.handoff_queue(false, now);
        }
    }

    /// Ctrl+V outside a text field with nothing over the shell
    /// (Dart `_paste`): read the clipboard, then invite-offer or
    /// handoff card.
    pub(crate) fn request_handoff_paste(&mut self, tx: &mut Tx) {
        if self.handoff.is_some() || self.paste_read_inflight {
            return;
        }
        self.paste_read_inflight = true;
        self.diag("clipboard read requested (Ctrl+V handoff)");
        tx.read_clipboard(|s: &mut State, content, _tx| {
            s.paste_read_inflight = false;
            let text = content.text().to_owned();
            s.diag(&format!(
                "clipboard read result (Ctrl+V handoff): {} chars, {} files",
                text.chars().count(),
                content.files().len()
            ));
            if s.offer_from_clipboard_text(&text) {
                return;
            }
            let paths: Vec<String> = content
                .files()
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            s.handoff = classify_handoff(&paths, Some(&text));
            if s.handoff.is_some() {
                let kind = match &s.handoff {
                    Some(HandoffItem::Videos(_)) => "videos",
                    Some(HandoffItem::Folder(_)) => "folder",
                    Some(HandoffItem::Link(_)) => "link",
                    None => "none",
                };
                s.diag(&format!("handoff classified: {kind}"));
            }
        });
    }

    /// Ctrl+V while the Up next panel is open (Dart queue `_paste`):
    /// the clipboard's video files and links are added at once.
    pub(crate) fn request_queue_paste(&mut self, tx: &mut Tx) {
        if self.paste_read_inflight {
            return;
        }
        self.paste_read_inflight = true;
        self.diag("clipboard read requested (queue paste)");
        tx.read_clipboard(|s: &mut State, content, tx| {
            s.paste_read_inflight = false;
            s.diag(&format!(
                "clipboard read result (queue paste): {} chars, {} files",
                content.text().chars().count(),
                content.files().len()
            ));
            let now = tx.clock();
            let picks = queue_paste_items(content.files(), content.text());
            if picks.is_empty() {
                s.queue_add_note =
                    Some("Nothing to add: copy a link (http:// or https://) or a video file".to_owned());
                return;
            }
            s.queue_add_note = None;
            for pick in &picks {
                let result = if is_link(pick) {
                    s.add_link_to_queue(pick, now)
                } else {
                    s.add_file_to_queue(pick, false, now)
                };
                if let Err(e) = result {
                    s.queue_add_note = Some(e);
                    break;
                }
            }
        });
    }

    pub(crate) fn close_handoff(&mut self) {
        self.handoff = None;
    }

    /// The card's Put it up / Play (Dart `HandoffAction.putUp`).
    pub(crate) fn handoff_put_up(&mut self) {
        match self.handoff.take() {
            Some(HandoffItem::Videos(paths)) => {
                if let Some(first) = paths.first().cloned() {
                    self.play_file_path(&first);
                }
            }
            Some(HandoffItem::Folder(_)) => {}
            Some(HandoffItem::Link(url)) => {
                self.link_text = TextEdit::new(&url);
                self.open_link_from_library();
                if self.link_note.is_some() {
                    // Nowhere to put it up (no server): show why on
                    // the Link page.
                    self.library_source = LibrarySource::Link;
                    self.select_tab(ShellTab::Library);
                }
            }
            None => {}
        }
    }

    /// The card's Add to queue / Play next (in order; Play next
    /// reverses, as Dart).
    pub(crate) fn handoff_queue(&mut self, next: bool, now: f64) {
        let Some(item) = self.handoff.take() else { return };
        match item {
            HandoffItem::Videos(paths) => {
                let order: Vec<String> = if next {
                    paths.iter().rev().cloned().collect()
                } else {
                    paths
                };
                for p in &order {
                    if let Err(e) = self.add_file_to_queue(p, next, now) {
                        self.show_toast_at(now, e);
                        break;
                    }
                }
            }
            HandoffItem::Folder(_) => {}
            HandoffItem::Link(url) => {
                if let Err(e) = self.add_link_to_queue_at(&url, next, now) {
                    self.show_toast_at(now, e);
                }
            }
        }
    }

    /// The card's Add (its) folder to Files, opened there.
    pub(crate) fn handoff_add_folder(&mut self) {
        let Some(item) = self.handoff.take() else { return };
        let dir = match item {
            HandoffItem::Videos(paths) => paths
                .first()
                .and_then(|p| std::path::Path::new(p).parent().map(|d| d.to_string_lossy().into_owned())),
            HandoffItem::Folder(path) => Some(path),
            HandoffItem::Link(_) => None,
        };
        if let Some(dir) = dir {
            self.add_files_folder(&dir);
            self.library_source = LibrarySource::Files;
            self.select_tab(ShellTab::Library);
        }
    }

    /// The card's Other ways… / Open in Link: the Link page with
    /// the URL filled.
    pub(crate) fn handoff_open_link(&mut self) {
        if let Some(HandoffItem::Link(url)) = self.handoff.take() {
            self.link_text = TextEdit::new(&url);
            self.library_source = LibrarySource::Link;
            self.select_tab(ShellTab::Library);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("starsync-handoff-classify");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn queue_paste_keeps_spaced_paths_decodes_uris_and_deduplicates_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("first clip.mkv");
        let b = dir.path().join("second #2.mp4");
        for file in [&a, &b] { std::fs::write(file, b"x").unwrap(); }
        let uri = url::Url::from_file_path(&b).unwrap();
        let text = format!("{}\r\n{uri}\nhttps://example.org/1 https://example.org/2", a.display());
        let items = queue_paste_items(&[], &text);
        assert_eq!(items, vec![a.display().to_string(), b.display().to_string(),
            "https://example.org/1".into(), "https://example.org/2".into()]);
        assert_eq!(queue_paste_items(&[a, b], &text), items);
    }

    #[test]
    fn open_link_offer_shows_card_without_queueing() {
        let mut s = State::default();
        s.queue_panel_open = true;
        s.offer_open_link("https://www.bilibili.com/video/BV1xx411c7mD".to_owned());
        assert_eq!(
            s.handoff,
            Some(HandoffItem::Link(
                "https://www.bilibili.com/video/BV1xx411c7mD".to_owned()
            ))
        );
        // Nothing queued or played: the card awaits the user's choice.
        assert!(s.queue_add_pending.is_none());
        assert!(s.session.is_none());
    }

    #[test]
    fn classify_matches_dart_handoff() {
        let dir = fixture();
        let video = dir.join("a.mkv");
        std::fs::write(&video, b"x").unwrap();
        let image = dir.join("b.png");
        std::fs::write(&image, b"x").unwrap();
        let vs = video.to_string_lossy().into_owned();

        // Link text (trimmed, single token).
        assert_eq!(
            classify_handoff(&[], Some("  https://Example.org/watch  ")),
            Some(HandoffItem::Link("https://Example.org/watch".to_owned()))
        );
        // An open link pastes as its inner link, never as an invite.
        assert_eq!(
            classify_handoff(
                &[],
                Some("starsync://open?url=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1xx411c7mD")
            ),
            Some(HandoffItem::Link(
                "https://www.bilibili.com/video/BV1xx411c7mD".to_owned()
            ))
        );
        // Absolute path lines.
        assert_eq!(
            classify_handoff(&[], Some(&format!("{vs}\n"))),
            Some(HandoffItem::Videos(vec![vs.clone()]))
        );
        // file:// URI line.
        assert_eq!(
            classify_handoff(&[], Some(&format!("file://{vs}"))),
            Some(HandoffItem::Videos(vec![vs.clone()]))
        );
        // Folder path.
        assert_eq!(
            classify_handoff(&[], Some(&dir.to_string_lossy())),
            Some(HandoffItem::Folder(dir.to_string_lossy().into_owned()))
        );
        // Files win over text; videos win over folders/images.
        assert_eq!(
            classify_handoff(&[dir.to_string_lossy().into_owned(), image.to_string_lossy().into_owned(), vs.clone()], Some("https://x.org/")),
            Some(HandoffItem::Videos(vec![vs.clone()]))
        );
        // Images, relative paths, prose and invites classify to
        // nothing (invites are offered before classification).
        assert_eq!(classify_handoff(&[image.to_string_lossy().into_owned()], None), None);
        assert_eq!(classify_handoff(&[], Some("relative/path.mkv")), None);
        assert_eq!(classify_handoff(&[], Some("hello world")), None);
        assert_eq!(classify_handoff(&[], Some("starsync://example.org:9000")), None);
        assert_eq!(classify_handoff(&[], Some("/does/not/exist.mkv")), None);
        // Names: site without www, file base name.
        assert_eq!(handoff_name("https://www.youtube.com/watch?v=1"), "youtube.com");
        assert_eq!(handoff_name(&vs), "a.mkv");
    }
}
