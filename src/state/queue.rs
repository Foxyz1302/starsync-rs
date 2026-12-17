//! Up next adds (Dart `QueueController.add`/`_build`/
//! `_addContinuation`, queue_controller.dart:149-296,547-561): what
//! a pick becomes on the wire per source (jellyfin ref item, file
//! item with its library ref + thumb, link item direct/through-me
//! after a probe), and the continuation resolution the coordinator
//! gates (`continuation_request`): Jellyfin adjacent next episode
//! when loaded, else our own file's next episode in the library.
//! The coordinator sends the intents; this module builds items and
//! keeps the local key map (`register_queue_local` there).

pub(super) mod jellyfin;
pub(super) mod web_art;

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map as JsonMap, Value};
use starsync_core::{
    JellyfinRef, Media, MediaOrigin, QueueHow, QueueItem, clean_queue_text, parse_release_name,
};

use super::{State, file_name_of, lock};

/// A 24-hex adder-only key (Dart `_newKey`, queue_controller.dart:299;
/// the server accepts `^[A-Za-z0-9_-]{8,64}$`).
pub(super) fn new_queue_key() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos
        ^ ((std::process::id() as u64) << 32)
        ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut key = String::with_capacity(24);
    for _ in 0..12 {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let byte = state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56;
        key.push_str(&format!("{byte:02x}"));
    }
    key
}

/// Standard-alphabet base64 (Dart `base64Encode` for thumbs).
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Dart `linkMediaRef` (media_refs.dart:44-57): a link's best-effort
/// identity from its name.
fn link_media_ref(name: &str) -> Value {
    let p = parse_release_name(name);
    let title = if p.series.trim().is_empty() {
        name.trim().to_owned()
    } else {
        p.series.trim().to_owned()
    };
    let mut map = JsonMap::new();
    let kind = match p.kind() {
        starsync_core::ReleaseKind::Episode => "episode",
        starsync_core::ReleaseKind::Extra => "extra",
        _ => "movie",
    };
    map.insert("kind".into(), Value::String(kind.into()));
    if !title.is_empty() {
        map.insert("title".into(), Value::String(title));
    }
    if kind == "episode" {
        if let Some(season) = p.season {
            map.insert("season".into(), Value::from(season));
        }
        if p.season.is_some() {
            if let Some(ep) = p.episode {
                map.insert("ep".into(), Value::from(ep));
            }
        } else if let Some(ep) = p.episode {
            map.insert("absolute".into(), Value::from(ep));
        }
    } else if kind == "extra" {
        if let Some(season) = p.season {
            map.insert("season".into(), Value::from(season));
        }
    }
    Value::Object(map)
}

/// `media.ref` for a library file (Dart's `fileRef`): the grouped
/// library's reading of [episode] under [show_title].
fn file_media_ref(
    episode: &starsync_core::LocalEpisode,
    show_title: &str,
    identification: &super::identification::Identification,
) -> Value {
    use starsync_core::LocalKind;
    let mut map = JsonMap::new();
    let kind = match episode.kind {
        LocalKind::Episode => "episode",
        LocalKind::Extra => "extra",
        LocalKind::Movie => "movie",
        LocalKind::Other => "movie",
    };
    map.insert("kind".into(), Value::String(kind.into()));
    if !show_title.is_empty() {
        map.insert("title".into(), Value::String(show_title.to_owned()));
    }
    if let Some(season) = episode.season {
        map.insert("season".into(), Value::from(season));
    }
    if let Some(target) = identification.episode_target(episode) {
        map.insert("anilistId".into(), Value::from(target.id));
        if let Some(n) = target.number {
            map.insert("anilistEp".into(), Value::from(n));
        }
        if let Some(id) = target.tvdb {
            map.insert("tvdbId".into(), Value::from(id));
        }
    }
    if kind == "episode" {
        let number = episode.episode.and_then(|n| n.checked_add(identification.offset_of(episode)))
            .filter(|n| *n > 0);
        match (episode.season, number) {
            (Some(_), Some(ep)) => {
                map.insert("ep".into(), Value::from(ep));
            }
            (None, Some(ep)) => {
                map.insert("absolute".into(), Value::from(ep));
            }
            _ => {}
        }
    }
    Value::Object(map)
}

impl State {
    fn queue_guard(&self) -> Result<(), String> {
        // Dart also refuses while stale ("reconnecting — add it
        // again once back"); here outbound frames queue in
        // `pending_out` and flush on reconnect (as swaps do), so
        // only "never welcomed" refuses: no token, no state.
        let Some(side) = &self.sync else {
            return Err("not in a server".to_owned());
        };
        if side.coord.own_token().is_empty() || side.coord.last_state().is_none() {
            return Err("not in a server".to_owned());
        }
        let queued = side
            .coord
            .last_state()
            .map(|s| s.queue.iter().filter(|q| !q.auto).count())
            .unwrap_or(0);
        if queued as i64 >= starsync_core::constants::MAX_QUEUE_ITEMS {
            return Err(format!(
                "Up next is full ({} items)",
                starsync_core::constants::MAX_QUEUE_ITEMS
            ));
        }
        Ok(())
    }

    fn toast_added(&mut self, title: &str, now_s: f64) {
        self.show_toast_at(now_s, format!("Added to Up next: {title}"));
    }

    /// The cached thumb's base64 for [path] (bounded read), or "".
    fn thumb_b64_for_path(&self, path: &str) -> String {
        let Some(entry) = self.thumbs.get(path) else {
            return String::new();
        };
        let jpg = crate::files::thumbnails::default_cache_dir()
            .join(&entry.key)
            .with_extension("jpg");
        match crate::files::store::read_bounded_bytes(
            &jpg,
            starsync_core::constants::MAX_POSTER_BYTES as u64,
        ) {
            Some(bytes) if !bytes.is_empty() => base64_encode(&bytes),
            _ => String::new(),
        }
    }

    /// Immediate swaps only attach a public identity for matched library files.
    pub(super) fn matched_file_ref(&self, path: &str) -> Option<Value> {
        let ep = self.files_libs.values().find_map(|lib| lib.by_path(path))?;
        let matched = self.identification.effective_match(ep)?;
        Some(file_media_ref(ep, &matched.entry.title, &self.identification))
    }

    /// Build a file queue item (Dart `_build` FileMedia,
    /// queue_controller.dart:196-230): library ref when known, the
    /// thumb's duration, thumb bytes when cached.
    pub(super) fn build_file_item(&self, path: &str) -> Result<(QueueItem, String, MediaOrigin), String> {
        let meta = std::fs::metadata(path)
            .map_err(|_| "file not found — check the path".to_owned())?;
        if !meta.is_file() {
            return Err("file not found — check the path".to_owned());
        }
        let name = file_name_of(path);
        let parsed = parse_release_name(&name);
        // The grouped library's reading, when it has seen the file.
        let mut found: Option<(String, starsync_core::LocalEpisode)> = None;
        for lib in self.files_libs.values() {
            for show in &lib.shows {
                if let Some(ep) = show.files().into_iter().find(|e| e.path() == path) {
                    found = Some((show.title.clone(), ep.clone()));
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        let (title, sub, ref_value) = match &found {
            Some((show_title, ep)) => {
                let ep_line = match (ep.season, ep.episode) {
                    (Some(s), Some(e)) => format!("S{s}E{e}"),
                    (None, Some(e)) => format!("E{e}"),
                    (Some(s), None) => format!("S{s}"),
                    (None, None) => ep.extra.clone().unwrap_or_default(),
                };
                let extra_line = if ep.episode.is_none() {
                    ep.extra.clone().unwrap_or_default()
                } else {
                    ep_line
                };
                (
                    if show_title.is_empty() {
                        name.clone()
                    } else {
                        show_title.clone()
                    },
                    extra_line,
                    Some(file_media_ref(ep, show_title, &self.identification)),
                )
            }
            None => {
                let ep = [
                    parsed.season.map(|s| format!("S{s}")),
                    parsed.episode.map(|e| format!("E{e}")),
                    if parsed.episode.is_none() {
                        parsed.extra.clone()
                    } else {
                        None
                    },
                ]
                .into_iter()
                .flatten()
                .collect::<String>();
                let title = if parsed.series.trim().is_empty() {
                    name.clone()
                } else {
                    parsed.series.trim().to_owned()
                };
                (title, ep, None)
            }
        };
        let duration = self
            .thumb_duration_ms(path)
            .map(|ms| ms as f64 / 1000.0)
            .unwrap_or(0.0);
        let item = QueueItem {
            media: Media {
                name: name.clone(),
                size: meta.len() as i64,
                ref_: ref_value,
                ..Media::default()
            },
            how: QueueHow::File,
            title: clean_queue_text(&title),
            sub: clean_queue_text(&sub),
            duration,
            key: new_queue_key(),
            ..QueueItem::default()
        };
        let thumb = self.thumb_b64_for_path(path);
        Ok((
            item,
            thumb,
            MediaOrigin::File { path: path.to_owned() },
        ))
    }

    /// Add a local file to Up next (the panel's drop/open and the
    /// file details' button). Errors are plain words for a toast.
    pub(crate) fn add_file_to_queue(&mut self, path: &str, next: bool, now_s: f64) -> Result<(), String> {
        self.queue_guard()?;
        let (item, thumb, origin) = self.build_file_item(path)?;
        let title = item.title.clone();
        let now_ms = crate::sync::now_ms();
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.queue_add(item, next, &thumb, Some(origin), now_ms);
            self.send_msgs(msgs);
        }
        self.toast_added(&title, now_s);
        Ok(())
    }

    /// Queue a reference already resolved by the caller.
    pub(crate) fn add_jellyfin_to_queue(&mut self, ref_: &JellyfinRef, now_s: f64) -> Result<(), String> {
        self.add_jellyfin_to_queue_at(ref_, false, now_s)
    }

    pub(crate) fn add_jellyfin_to_queue_at(&mut self, ref_: &JellyfinRef, next: bool, now_s: f64) -> Result<(), String> {
        self.send_jellyfin_pick(ref_, next, now_s, None, "")
    }

    /// [add_jellyfin_to_queue] with Play-next placement (the episode
    /// page's "Play next", Dart `JellyfinAction.playNext`).
    fn send_jellyfin_pick(&mut self, ref_: &JellyfinRef, next: bool, now_s: f64,
        identity: Option<Value>, thumb: &str) -> Result<(), String> {
        self.queue_guard()?;
        let linked = self.jellyfin_accounts.as_ref().is_some_and(|store| {
            lock(store)
                .account(&ref_.server_id)
                .is_some_and(|a| !a.expired)
        });
        let known = self
            .jellyfin_accounts
            .as_ref()
            .is_some_and(|store| lock(store).account(&ref_.server_id).is_some());
        if !known {
            return Err("that Jellyfin server is not linked any more".to_owned());
        }
        if !linked {
            return Err("Jellyfin sign-in expired — reconnect it in Settings → Library & accounts".to_owned());
        }
        let item = QueueItem {
            media: Media {
                name: if ref_.title.is_empty() {
                    "Jellyfin item".to_owned()
                } else {
                    ref_.title.clone()
                },
                jellyfin: Some(ref_.clone()),
                ref_: identity,
                ..Media::default()
            },
            how: QueueHow::Jellyfin,
            title: clean_queue_text(&ref_.title),
            sub: clean_queue_text(ref_.subtitle.as_deref().unwrap_or("")),
            duration: ref_.runtime_secs.unwrap_or(0.0),
            ..QueueItem::default()
        };
        let title = item.title.clone();
        let now_ms = crate::sync::now_ms();
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.queue_add(item, next, thumb, None, now_ms);
            self.send_msgs(msgs);
        }
        self.toast_added(&title, now_s);
        Ok(())
    }

    /// Add a link to Up next (the panel's field, Dart `_picksFrom`:
    /// links pass on "through me", alone direct): a Jellyfin link
    /// to a linked server resolves by item ID; anything else is
    /// probed first (async; `poll_queue_probes` finishes it).
    pub(crate) fn add_link_to_queue(&mut self, url: &str, now_s: f64) -> Result<(), String> {
        self.add_link_to_queue_mode(url, false, now_s, starsync_core::LinkRelay::Me)
    }

    /// [add_link_to_queue] with Play-next placement (the handoff
    /// card's Play next; the card's mode is the picker's).
    pub(crate) fn add_link_to_queue_at(&mut self, url: &str, next: bool, now_s: f64) -> Result<(), String> {
        let mode = self.link_relay;
        self.add_link_to_queue_mode(url, next, now_s, mode)
    }

    /// [add_link_to_queue_at] with an explicit relay mode.
    pub(crate) fn add_link_to_queue_mode(
        &mut self,
        url: &str,
        next: bool,
        now_s: f64,
        mode: starsync_core::LinkRelay,
    ) -> Result<(), String> {
        self.queue_guard()?;
        let url = url.trim();
        if url.is_empty() {
            return Err("Type or paste a link (http:// or https://)".to_owned());
        }
        if let Some(link) = starsync_core::parse_jellyfin_link(url) {
            if let Some(ref_) = self.bare_jellyfin_ref(&link, url, now_s) {
                return self.queue_jellyfin_link(ref_, next);
            }
        }
        self.queue_web_art = None;
        self.queue_add_seq += 1;
        let generation = self.queue_add_seq;
        self.queue_add_pending = Some((generation, url.to_owned(), next, mode));
        self.queue_add_note = None;
        if let Some(side) = &mut self.sync {
            side.opener.start_probe(url, generation);
        }
        Ok(())
    }

    /// The bare ref for a Jellyfin link whose server this install
    /// is linked to (by the link's ServerId, else by base URL). Keep
    /// this playable fallback if optional queue metadata is unavailable.
    fn bare_jellyfin_ref(
        &self,
        link: &starsync_core::JellyfinLink,
        url: &str,
        _now_s: f64,
    ) -> Option<JellyfinRef> {
        let store = self.jellyfin_accounts.as_ref()?;
        let store = lock(store);
        let server_id = link
            .server_id
            .clone()
            .filter(|id| !id.is_empty() && store.account(id).is_some_and(|a| !a.expired))
            .or_else(|| {
                store
                    .accounts()
                    .iter()
                    .find(|a| !a.expired && a.base_url() == link.base_url)
                    .map(|a| a.server_id.clone())
            })?;
        let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
        let src = query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == "mediaSourceId").then(|| v.to_owned())
        });
        let media_source_id = src.filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && s != &link.item_id
        });
        Some(JellyfinRef {
            server_id,
            item_id: link.item_id.clone(),
            media_source_id,
            title: String::new(),
            subtitle: None,
            runtime_secs: None,
        })
    }

    /// Play [id] now from the panel (Dart `playNow`).
    pub(crate) fn play_queue_item(&mut self, id: &str) {
        let now_ms = crate::sync::now_ms();
        // Send-side art: cached thumb bytes only for non-Jellyfin
        // items (Dart `swapQueued`'s given art). A Jellyfin item's
        // queue thumb is a wide episode still; its cover/banner come
        // from `jellyfinArt` after the swap lands (Dart `_swapTo` ->
        // `swapJellyfin` -> `_sendArt`), never the thumb.
        let item = self
            .sync
            .as_ref()
            .and_then(|side| side.coord.last_state())
            .and_then(|state| state.queue.iter().find(|item| item.id == id))
            .cloned();
        let given = item
            .as_ref()
            .filter(|item| item.media.jellyfin.is_none())
            .and_then(|item| self.art_bytes.get(&item.thumb).cloned());
        // A new swap replaces any pending art job (Dart `_swap`'s
        // `_pendingArt = pending`).
        self.pending_art = None;
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.queue_play_now(id, now_ms);
            self.send_msgs(msgs);
        }
        if let Some(bytes) = given {
            self.note_pending_art(crate::state::art::ArtKind::Given(bytes));
        }
    }

    /// Remove [id] from Up next (Dart `remove`).
    pub(crate) fn remove_queue_item(&mut self, id: &str) {
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.queue_remove(id, "");
            self.send_msgs(msgs);
        }
    }

    /// Move [id] to index [to] (Dart `move`).
    pub(crate) fn move_queue_item(&mut self, id: &str, to: i64) {
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.queue_move(id, to);
            self.send_msgs(msgs);
        }
    }

    /// Clear the continuation for everyone (Dart `clearContinuation`).
    pub(crate) fn clear_queue_continuation(&mut self) {
        if let Some(side) = &mut self.sync {
            let msgs = side.coord.queue_clear_continuation();
            self.send_msgs(msgs);
        }
    }

    /// Submit the panel's add-link field (Dart `_submit`): the first
    /// http(s) token starts the add; anything else is a plain note.
    pub(crate) fn submit_queue_add_field(&mut self, now_s: f64) {
        let text = self.queue_add_text.text.trim().to_owned();
        let token = text
            .split_whitespace()
            .find(|t| t.starts_with("http://") || t.starts_with("https://"))
            .map(str::to_owned);
        match token {
            Some(url) => {
                self.queue_add_typing = false;
                self.queue_add_text = rune::TextEdit::new("");
                if let Err(e) = self.add_link_to_queue(&url, now_s) {
                    self.queue_add_note = Some(e);
                }
            }
            None => {
                if !text.is_empty() {
                    self.queue_add_note =
                        Some("Type or paste a link (http:// or https://)".to_owned());
                }
            }
        }
    }

    /// Land finished queue-add probes (called from poll).
    pub(crate) fn poll_queue_probes(&mut self, now_s: f64) -> bool {
        let Some((generation, url, next, mode)) = self.queue_add_pending.clone() else {
            return false;
        };
        use crate::media::ProbeOutcome;
        let mut thumb = String::new();
        let outcome = if let Some(job) = self.queue_web_art.take() {
            match job.result.try_recv() {
                Ok(encoded) => thumb = encoded,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.queue_web_art = Some(job);
                    return false;
                }
                Err(_) => {}
            }
            ProbeOutcome::Probed(job.link)
        } else {
            let Some(side) = &mut self.sync else { return false };
            self.probe_stash.extend(side.opener.poll_probes());
            let Some(index) = self.probe_stash.iter().position(|(g, _)| *g == generation) else {
                return false;
            };
            let (_, outcome) = self.probe_stash.remove(index);
            if let ProbeOutcome::Probed(link) = &outcome
                && let Some(url) = link.thumbnail.as_ref().filter(|u| !u.is_empty())
            {
                let cached = self.image_bytes.get(url).cloned();
                self.queue_web_art = Some(web_art::WebArt::start(
                    link.clone(), url.clone(), cached, self.waker.clone(),
                ));
                return true;
            }
            outcome
        };
        self.queue_add_pending = None;
        if self.link_queue_pending && !self.queue_adding() {
            self.link_queue_pending = false;
            self.link_busy = false;
        }
        let result = match outcome {
            ProbeOutcome::Failed(text) => Err(text),
            ProbeOutcome::Probed(link) => self.finish_link_add(&url, &link, now_s, next, mode, &thumb),
        };
        if let Err(e) = result {
            self.queue_add_note = Some(e);
        }
        true
    }

    fn finish_link_add(
        &mut self,
        url: &str,
        link: &crate::media::ProbedLink,
        now_s: f64,
        next: bool,
        mode: starsync_core::LinkRelay,
        thumb: &str,
    ) -> Result<(), String> {
        use starsync_core::{LinkRelay, QueueHow};
        // Alone (or live) a link always goes direct (Dart
        // queue_controller.dart:233); otherwise the picker's mode.
        let alone = self
            .sync
            .as_ref()
            .is_some_and(|side| side.coord.link_goes_direct(link.is_live));
        let mode = if alone { LinkRelay::Direct } else { mode };
        // Dart queue add order (:255-265): through-me relayProblem,
        // then the server-password refusal, then the server-mode
        // relayProblem.
        if mode == LinkRelay::Me {
            if link.tracks.is_empty() {
                return Err(
                    "cannot pass this link on: This page has no video a relay can \
                     read. Choose 'Everyone fetches it' instead."
                        .to_owned(),
                );
            }
            if let Some(problem) = link.tracks.iter().find_map(|t| t.pieces.as_ref()?.as_ref().err()) {
                return Err(format!("cannot pass this on: {problem}"));
            }
        }
        if mode == LinkRelay::Server {
            if !self.server_has_password() {
                return Err("server fetch needs a server password".to_owned());
            }
            if link.tracks.is_empty() {
                return Err(
                    "cannot pass this link on: This page has no video a relay can \
                     read. Choose 'Everyone fetches it' instead."
                        .to_owned(),
                );
            }
        }
        let title = if !link.title.is_empty() {
            link.title.clone()
        } else {
            super::link_swap_name(url)
        };
        let host = url
            .split("://")
            .nth(1)
            .unwrap_or(url)
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("")
            .to_owned();
        let duration = link.duration.unwrap_or(0.0);
        let now_ms = crate::sync::now_ms();
        if mode == LinkRelay::Server {
            // The server downloads it once: the item carries the url
            // (Dart queue_controller.dart:281-284); key stays empty.
            let item = QueueItem {
                media: Media {
                    name: title.clone(),
                    url: Some(url.to_owned()),
                    ref_: Some(link_media_ref(&title)),
                    ..Media::default()
                },
                how: QueueHow::Server,
                title: clean_queue_text(&title),
                sub: clean_queue_text(&host),
                duration,
                ..QueueItem::default()
            };
            if let Some(side) = &mut self.sync {
                let msgs = side.coord.queue_add(item, next, thumb, None, now_ms);
                self.send_msgs(msgs);
            }
        } else if mode == LinkRelay::Direct {
            // Alone (or live), or Everyone fetches it: a link everyone
            // opens themselves.
            let item = QueueItem {
                media: Media {
                    name: title.clone(),
                    url: Some(url.to_owned()),
                    ref_: Some(link_media_ref(&title)),
                    ..Media::default()
                },
                how: QueueHow::Direct,
                title: clean_queue_text(&title),
                sub: clean_queue_text(&host),
                duration,
                ..QueueItem::default()
            };
            if let Some(side) = &mut self.sync {
                let msgs = side.coord.queue_add(item, next, thumb, None, now_ms);
                self.send_msgs(msgs);
            }
        } else {
            // Through me (the panel's default): probed tracks ride
            // the local origin; the url never leaves this machine.
            let size: i64 = link.tracks.iter().map(|t| t.size.unwrap_or(0) as i64).sum();
            let tracks: Vec<starsync_core::LinkTrackSource> = link
                .tracks
                .iter()
                .map(|t| starsync_core::LinkTrackSource {
                    kind: t.kind.clone(),
                    url: t.url.clone(),
                    headers: t.headers.clone(),
                    chunk_size: t.chunk_size,
                    known_size: t.size,
                    pieces: t.pieces.as_ref().and_then(|p| p.as_ref().ok()).cloned(),
                })
                .collect();
            let item = QueueItem {
                media: Media {
                    name: title.clone(),
                    size,
                    ref_: Some(link_media_ref(&title)),
                    ..Media::default()
                },
                how: QueueHow::Through,
                title: clean_queue_text(&title),
                sub: clean_queue_text(&host),
                duration,
                key: new_queue_key(),
                ..QueueItem::default()
            };
            let origin = MediaOrigin::Link {
                url: url.to_owned(),
                tracks,
            };
            if let Some(side) = &mut self.sync {
                let msgs = side.coord.queue_add(item, next, thumb, Some(origin), now_ms);
                self.send_msgs(msgs);
            }
        }
        self.toast_added(&title, now_s);
        Ok(())
    }

    /// Resolve and add what continues the playing media when the
    /// coordinator's gate asks (Dart `_continue` +
    /// `_addContinuation`). Called from poll.
    pub(crate) fn poll_queue_continuation(&mut self) -> bool {
        let Some(media_id) = self
            .sync
            .as_ref()
            .and_then(|side| side.coord.continuation_request())
        else {
            return false;
        };
        let Some(state) = self
            .sync
            .as_ref()
            .and_then(|side| side.coord.last_state().cloned())
        else {
            return false;
        };
        if state.media_id != media_id {
            return false;
        }
        let Some(media) = state.media.clone() else {
            return false;
        };
        let now_ms = crate::sync::now_ms();
        if let Some(ref_) = &media.jellyfin {
            // Jellyfin: the adjacent next episode, once loaded
            // (Dart needs the own-account neighbour known). Not
            // loaded / no account here: wait without marking.
            if self.jf_adjacent_for == Some(media_id) {
                if let Some(adj) = &self.jf_adjacent {
                    match &adj.1 {
                        Some(item) => {
                            let next_ref =
                                JellyfinRef::from_item(item, &ref_.server_id);
                            let (identity, thumb) = self.browsed_queue_data(&ref_.server_id, item);
                            let item_q = QueueItem {
                                media: Media {
                                    name: if next_ref.title.is_empty() {
                                        "Jellyfin item".to_owned()
                                    } else {
                                        next_ref.title.clone()
                                    },
                                    jellyfin: Some(next_ref.clone()),
                                    ref_: identity,
                                    ..Media::default()
                                },
                                how: QueueHow::Jellyfin,
                                title: clean_queue_text(&next_ref.title),
                                sub: clean_queue_text(next_ref.subtitle.as_deref().unwrap_or("")),
                                duration: next_ref.runtime_secs.unwrap_or(0.0),
                                ..QueueItem::default()
                            };
                            if let Some(side) = &mut self.sync {
                                let msgs = side.coord.queue_add_continuation(
                                    media_id,
                                    item_q,
                                    &thumb,
                                    None,
                                    now_ms,
                                );
                                self.send_msgs(msgs);
                            }
                        }
                        None => {
                            if let Some(side) = &mut self.sync {
                                side.coord.note_continuation_done(media_id);
                            }
                        }
                    }
                    return true;
                }
            }
            return false;
        }
        // Our own file up: the library's next episode (Dart marks
        // the media before its finder runs).
        let origin = self
            .sync
            .as_ref()
            .and_then(|side| side.coord.own_origin_for_current());
        match origin {
            Some(MediaOrigin::File { path }) => {
                if let Some(side) = &mut self.sync {
                    side.coord.note_continuation_done(media_id);
                }
                if let Some(next) = self.resolve_next_full(&path.clone()) {
                    let next_path = next.episode.path().to_owned();
                    if let Ok((mut item, thumb, origin)) = self.build_file_item(&next_path) {
                        if let Some(gap) = &next.skipped {
                            let note = format!("skips {}", gap.label());
                            item.sub = if item.sub.is_empty() {
                                note
                            } else {
                                format!("{}  ·  {}", item.sub, note)
                            };
                        }
                        if let Some(side) = &mut self.sync {
                            let msgs = side.coord.queue_add_continuation(
                                media_id,
                                item,
                                &thumb,
                                Some(origin),
                                now_ms,
                            );
                            self.send_msgs(msgs);
                        }
                    }
                }
                true
            }
            Some(MediaOrigin::Link { .. }) | Some(MediaOrigin::Jellyfin { .. }) => {
                // A link has no continuation here; a Jellyfin origin
                // without a viewer ref takes the branch above.
                if let Some(side) = &mut self.sync {
                    side.coord.note_continuation_done(media_id);
                }
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_keys_and_base64_shapes() {
        let a = new_queue_key();
        let b = new_queue_key();
        assert_eq!(a.len(), 24);
        assert_ne!(a, b);
        assert!(starsync_core::valid_queue_key(&a), "{a}");
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");
    }

    #[test]
    fn link_ref_kinds() {
        let v = link_media_ref("Some Show - 07");
        assert_eq!(v["kind"], "episode");
        assert_eq!(v["absolute"], 7);
        let v = link_media_ref("A Movie (2023)");
        assert_eq!(v["kind"], "movie");
    }
}
