//! Private playback resources, owned only by the viewer's current page.
mod cache;
mod reader;
mod translate;
use mpv_session::{ExternalSubtitle, Session};
use serde_json::Value;
use starsync_core::captions::Captions;
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};
use tempfile::NamedTempFile;

type Result<T> = std::result::Result<T, &'static str>;
const ENGLISH: i64 = i64::MIN;

// The current mpv-session pin only supports synchronous reload. The
// inherent Session methods win once the queued reload API is pinned.
// Remove this compatibility trait and its import with that pin update.
pub(crate) trait SubtitleReloadCompat {
    fn queue_local_subtitle_reload(&mut self, index: i64) -> bool;
    fn take_subtitle_reload_error(&mut self, index: i64) -> bool;
}

impl SubtitleReloadCompat for Session {
    fn queue_local_subtitle_reload(&mut self, index: i64) -> bool {
        self.reload_local_subtitle(index)
    }

    fn take_subtitle_reload_error(&mut self, _index: i64) -> bool {
        // Synchronous failure is already returned by reload_local_subtitle.
        false
    }
}

pub(crate) fn is_bili(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.host_str().is_some_and(|h| {
                matches!(h, "bilibili.com" | "b23.tv") || h.ends_with(".bilibili.com")
            })
    })
}
fn language(code: &str) -> Option<&'static str> {
    match code
        .to_ascii_lowercase()
        .trim_start_matches("ai-")
        .split(['-', '_'])
        .next()?
    {
        "zh" | "zho" | "chi" => Some("zho"),
        "en" | "eng" => Some("eng"),
        _ => None,
    }
}
fn file(text: &str) -> Result<NamedTempFile> {
    let mut f = tempfile::Builder::new()
        .suffix(".srt")
        .tempfile()
        .map_err(|_| "Cannot create subtitles")?;
    f.write_all(text.as_bytes())
        .map_err(|_| "Cannot save subtitles")?;
    Ok(f)
}

// Prepare the optional room payload alongside the mpv file on the worker.
// A track outside the wire limits is still valid for private playback.
struct Translation {
    file: NamedTempFile,
    snapshot: Option<Captions>,
}

fn translation(text: &str) -> Result<Translation> {
    Ok(Translation {
        file: file(text)?,
        snapshot: snapshot(0, text),
    })
}

pub(crate) fn snapshot(media_id: i64, srt: &str) -> Option<Captions> {
    fn ms(s: &str) -> Option<u64> {
        let mut parts = s.trim().split([':', ',', '.']);
        let mut number = || parts.next()?.parse::<u64>().ok();
        let (h, m, s, ms) = (number()?, number()?, number()?, number()?);
        (parts.next().is_none() && h < 100 && m < 60 && s < 60 && ms < 1000).then(|| ((h * 60 + m) * 60 + s) * 1000 + ms)
    }
    let mut c = Captions {
        media_id,
        from_id: String::new(),
        cues: vec![],
    };
    let normalized = srt.replace("\r\n", "\n");
    for block in normalized.trim().split("\n\n").filter(|b| !b.trim().is_empty()) {
        let mut lines = block.trim().lines();
        let (start, end) = lines.nth(1)?.split_once("-->")?;
        c.cues
            .push((ms(start)?, ms(end)?, lines.collect::<Vec<_>>().join(" ")));
    }
    (c.valid() && !c.cues.is_empty()).then_some(c)
}

// The translator appends complete SRT blocks. Parse only the suffix since
// the last published preview, even when several batches were skipped.
#[derive(Default)]
struct TranslationBuilder {
    parsed: usize,
    captions: Option<Captions>,
}

impl TranslationBuilder {
    // A preview rewrites, reloads and potentially broadcasts the entire
    // track. For fast models, wait for meaningful growth as the file gets
    // larger. Slow models publish each early batch, then require at
    // least 1/64 growth. Even if every request takes seconds, the sum
    // of full previews after warmup is bounded by 65 final tracks.
    // Completion bypasses this gate and includes every translated cue.
    fn preview_due(&self, bytes: usize, elapsed: std::time::Duration) -> bool {
        let growth = bytes.saturating_sub(self.parsed);
        self.parsed == 0
            || (elapsed >= std::time::Duration::from_secs(2)
                && (self.parsed < 32 * 1024 || growth >= self.parsed.div_ceil(64)))
            || (elapsed >= std::time::Duration::from_millis(250)
                && growth >= self.parsed.div_ceil(8))
    }


    fn prepare(&mut self, text: &str, done: bool) -> Result<Translation> {
        if self.parsed == 0 {
            self.captions = snapshot(0, text);
        } else if let Some(mut prior) = self.captions.take() {
            if let Some(next) = snapshot(0, &text[self.parsed..]) {
                prior.cues.extend(next.cues);
                self.captions = prior.valid().then_some(prior);
            }
        }
        self.parsed = text.len();
        // Protocol 17 replaces the whole track. An oversized track stays
        // available privately, just like a translation loaded from cache.
        let snapshot = if done { self.captions.take() } else { self.captions.clone() };
        Ok(Translation { file: file(text)?, snapshot })
    }
}

struct Job {
    progress: Arc<AtomicUsize>,
    preview: Arc<Mutex<Option<Translation>>>,
    result: mpsc::Receiver<Result<Translation>>,
}

impl Job {
    fn next(&self) -> Option<Result<(Translation, bool)>> {
        // Completion supersedes an unconsumed preview, including on error.
        match self.result.try_recv() {
            Ok(result) => Some(result.map(|update| (update, true))),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("Translation stopped")),
            Err(mpsc::TryRecvError::Empty) => {
                self.preview.lock().unwrap().take().map(|update| Ok((update, false)))
            }
        }
    }
}

#[derive(PartialEq)]
enum MenuState {
    Progress(usize),
    Loading,
    Retry(&'static str),
    Translate,
}

#[derive(Default)]
pub(crate) struct Playback {
    reader: Option<reader::Reader>,
    files: Vec<NamedTempFile>,
    pub tracks: Vec<ExternalSubtitle>,
    chinese: Option<Arc<str>>,
    job: Option<Job>,
    english: bool,
    cache_path: Option<PathBuf>,
    model: String,
    translated: Option<tempfile::TempPath>,
    revision: u64,
    snapshot: Option<Captions>,
    complete: bool,
    attaching: bool,
    error: Option<&'static str>,
    last_label: Option<MenuState>,
}
impl std::fmt::Debug for Playback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Playback")
            .field("captions", &self.files.len())
            .finish_non_exhaustive()
    }
}

impl Playback {
    // On the resolver worker. Neither files nor caption text enter room state.
    pub fn prepare(dump: &Value, media: &mut starsync_core::ResolvedMedia) -> Box<Self> {
        use crate::platform::paths;
        let dir = paths::cache_dir(paths::current(), paths::env()).join("bili-translations");
        Self::prepare_in(dump, media, &dir)
    }

    fn prepare_in(dump: &Value, media: &mut starsync_core::ResolvedMedia, dir: &Path) -> Box<Self> {
        if dump["_type"] == "playlist" {
            if let Some(first) = dump["entries"]
                .as_array()
                .and_then(|v| v.iter().find(|e| e.is_object()))
            {
                return Self::prepare_in(first, media, dir);
            }
        }
        let mut this = Box::<Self>::default();
        if !media.is_live {
            if let Some((load, reader)) = reader::open(dump) {
                this.reader = Some(reader);
                media.load = load;
                media.headers.clear();
            }
        }
        if let Some(requested) = dump["requested_subtitles"].as_object() {
            let mut bytes_left = 8 * 1024 * 1024;
            let mut entries: Vec<_> = requested
                .iter()
                .filter_map(|(code, sub)| {
                    let lang = language(code)?;
                    let text = sub["data"].as_str()?;
                    (sub["ext"] == "srt"
                        && text.len() <= 4 * 1024 * 1024
                        && !text.trim().is_empty())
                    .then_some((lang, code, text))
                })
                .collect();
            entries.sort_by_key(|(lang, code, _)| (*lang != "eng", code.starts_with("ai-")));
            for (lang, code, text) in entries.into_iter().take(32) {
                if text.len() > bytes_left {
                    continue;
                }
                let Ok(f) = file(text) else { continue };
                bytes_left -= text.len();
                this.tracks.push(ExternalSubtitle {
                    index: -(this.tracks.len() as i64) - 1,
                    url: f.path().to_string_lossy().into_owned(),
                    title: if code.starts_with("ai-") {
                        "Bilibili AI"
                    } else {
                        "Bilibili"
                    }
                    .into(),
                    language: lang.into(),
                });
                this.files.push(f);
                if lang == "zho" && this.chinese.is_none() {
                    this.chinese = Some(text.into())
                }
                media.subtitles.retain(|t| &t.lang != code);
            }
        }
        if let Some(source) = this.chinese.as_deref() {
            this.model = translate::model();
            let path = cache::path(dir, source, &this.model);
            if !this.tracks.iter().any(|t| t.language == "eng")
                && !media
                    .subtitles
                    .iter()
                    .any(|s| language(&s.lang) == Some("eng"))
            {
                if let Some(Translation { file: f, snapshot }) =
                    cache::load(&path, source).and_then(|s| translation(&s).ok())
                {
                    this.snapshot = snapshot;
                    this.tracks.push(Self::english_track(f.path()));
                    this.files.push(f);
                }
            }
            this.cache_path = Some(path);
        }
        this
    }

    fn english_track(path: &Path) -> ExternalSubtitle {
        ExternalSubtitle {
            index: ENGLISH,
            url: path.to_string_lossy().into_owned(),
            title: "Translated from Chinese".into(),
            language: "eng".into(),
        }
    }
    pub(crate) fn translation(&self) -> Option<(u64, Option<&Captions>)> {
        (self.translated.is_some() || self.tracks.iter().any(|t| t.index == ENGLISH))
            .then_some((self.revision, self.snapshot.as_ref()))
    }
    pub fn preferred(&self) -> Option<i64> {
        self.tracks
            .iter()
            .any(|t| t.index == ENGLISH)
            .then_some(ENGLISH)
    }

    fn menu_state(&self) -> Option<MenuState> {
        if self.english || self.chinese.is_none() {
            return None;
        }
        Some(if let Some(job) = &self.job {
            MenuState::Progress(job.progress.load(Ordering::Relaxed))
        } else if self.attaching {
            MenuState::Loading
        } else if let Some(err) = self.error {
            MenuState::Retry(err)
        } else {
            MenuState::Translate
        })
    }

    pub fn item(&self) -> Option<String> {
        Some(match self.menu_state()? {
            MenuState::Progress(n) => format!("Translating · {n}%"),
            MenuState::Loading => "Loading English subtitles…".into(),
            MenuState::Retry(err) => format!("{err} · Retry"),
            MenuState::Translate => "English · Translate Chinese locally".into(),
        })
    }
    pub fn busy(&self) -> bool {
        self.job.is_some() || self.attaching
    }
    pub fn picking_translation(&self, session: &Session, id: Option<i64>) -> bool {
        session
            .external_subtitle_ids()
            .iter()
            .any(|&(sid, index)| Some(sid) == id && index == ENGLISH)
    }
    pub fn cancel(&mut self) {
        self.job = None;
        self.error = None;
    }
    /// At page open mpv has not attached the tracks yet. Check the page
    /// itself for native or cached English before starting the local worker.
    pub fn start_for_room(&mut self) {
        if !self.tracks.iter().any(|t| t.language == "eng") {
            self.start();
        }
    }

    pub fn start(&mut self) {
        if self.busy() || self.english {
            return;
        }
        let Some(text) = self.chinese.clone() else {
            return;
        };
        let (tx, result) = mpsc::channel();
        let preview = Arc::new(Mutex::new(None));
        let pending = Arc::clone(&preview);
        let model = self.model.clone();
        let path = self.cache_path.clone();
        let progress = Arc::new(AtomicUsize::new(0));
        let weak = Arc::downgrade(&progress);
        self.error = None;
        if std::thread::Builder::new()
            .name("bili-translate".into())
            .spawn(move || {
                let mut builder = TranslationBuilder::default();
                // Keep one preview. A busy player must never stall the model
                // or cause a backlog of temporary files and subtitle reloads.
                let mut last_partial: Option<std::time::Instant> = None;
                let result = translate::translate(&text, &model, &weak, |s| {
                    if pending.lock().unwrap().is_some()
                        || !builder.preview_due(s.len(), last_partial.map_or(std::time::Duration::ZERO, |at| at.elapsed()))
                    {
                        return Ok(());
                    }
                    let update = builder.prepare(s, false)?;
                    *pending.lock().unwrap() = Some(update);
                    last_partial = Some(std::time::Instant::now());
                    Ok(())
                })
                .and_then(|s| {
                    if let Some(path) = path {
                        let _ = cache::save(&path, &s);
                    }
                    builder.prepare(&s, true)
                });
                let _ = tx.send(result);
            })
            .is_ok()
        {
            self.job = Some(Job { progress, preview, result })
        } else {
            self.error = Some("Cannot start translation")
        }
    }
    fn publish(&mut self, session: &mut Session, update: Translation, done: bool) -> Result<bool> {
        let Translation { file, snapshot } = update;
        if let Some(path) = &self.translated {
            file.persist(path).map_err(|_| "Cannot update subtitles")?;
            if !session.queue_local_subtitle_reload(ENGLISH) {
                return Err("Cannot refresh English");
            }
            self.english = done;
        } else {
            session.append_subtitle(Self::english_track(file.path()));
            self.translated = Some(file.into_temp_path());
            self.attaching = true;
        }
        self.snapshot = snapshot;
        self.revision += 1;
        self.complete = done;
        Ok(done)
    }
    pub fn poll(&mut self, session: &mut Session) -> bool {
        if self.chinese.is_none() {
            return false;
        }
        if session.take_subtitle_reload_error(ENGLISH) {
            self.error = Some("Cannot refresh English");
            self.job = None;
            self.complete = false;
            self.english = false;
        }
        if !session.subtitles_pending() {
            let ids = session.external_subtitle_ids();
            let attached = ids.iter().any(|&(_, index)| index == ENGLISH);
            self.english = (attached && self.complete)
                || ids.iter().any(|&(_, index)| {
                    self.tracks
                        .iter()
                        .any(|t| t.index == index && t.language == "eng")
                });
            if self.attaching {
                self.attaching = false;
                if !attached {
                    self.job = None;
                    self.translated = None;
                    self.error = Some("Cannot load English");
                }
            }
            if let Some(job) = &self.job {
                if let Some(update) = job.next() {
                    match update.and_then(|(file, done)| self.publish(session, file, done)) {
                        Ok(true) => self.job = None,
                        Ok(false) => {}
                        Err(e) => {
                            self.job = None;
                            self.error = Some(e);
                        }
                    }
                }
            }
        }
        let label = self.menu_state();
        let changed = self.last_label != label;
        self.last_label = label;
        changed
    }
}

#[cfg(test)]
mod tests;
