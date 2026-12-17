//! Private playback resources, owned only by the viewer's current page.
mod cache;
mod reader;
mod translate;
use mpv_session::{ExternalSubtitle, Session};
use serde_json::Value;
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};
use tempfile::NamedTempFile;

type Result<T> = std::result::Result<T, &'static str>;
const ENGLISH: i64 = i64::MIN;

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

struct Job {
    progress: Arc<AtomicUsize>,
    result: mpsc::Receiver<Result<(NamedTempFile, bool)>>,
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
    complete: bool,
    attaching: bool,
    error: Option<&'static str>,
    last_label: Option<String>,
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
                if let Some(f) = cache::load(&path, source).and_then(|s| file(&s).ok()) {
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
    pub(crate) fn translation(&self) -> Option<(u64, &Path)> {
        if let Some(path) = &self.translated {
            return Some((self.revision, path.as_ref()));
        }
        self.tracks
            .iter()
            .find(|t| t.index == ENGLISH)
            .map(|t| (0, Path::new(&t.url)))
    }
    pub fn preferred(&self) -> Option<i64> {
        self.tracks
            .iter()
            .any(|t| t.index == ENGLISH)
            .then_some(ENGLISH)
    }

    pub fn item(&self) -> Option<String> {
        if self.english || self.chinese.is_none() {
            return None;
        }
        Some(if let Some(job) = &self.job {
            format!("Translating · {}%", job.progress.load(Ordering::Relaxed))
        } else if self.attaching {
            "Loading English subtitles…".into()
        } else if let Some(err) = self.error {
            format!("{err} · Retry")
        } else {
            "English · Translate Chinese locally".into()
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
    pub fn start(&mut self) {
        if self.busy() || self.english {
            return;
        }
        let Some(text) = self.chinese.clone() else {
            return;
        };
        let (tx, result) = mpsc::sync_channel(1);
        let model = self.model.clone();
        let path = self.cache_path.clone();
        let progress = Arc::new(AtomicUsize::new(0));
        let weak = Arc::downgrade(&progress);
        self.error = None;
        if std::thread::Builder::new()
            .name("bili-translate".into())
            .spawn(move || {
                let result = translate::translate(&text, &model, &weak, |s| {
                    tx.send(Ok((file(s)?, false))).map_err(|_| "Cancelled")
                })
                .and_then(|s| {
                    if let Some(path) = path {
                        let _ = cache::save(&path, &s);
                    }
                    Ok((file(&s)?, true))
                });
                let _ = tx.send(result);
            })
            .is_ok()
        {
            self.job = Some(Job { progress, result })
        } else {
            self.error = Some("Cannot start translation")
        }
    }
    fn publish(&mut self, session: &mut Session, file: NamedTempFile, done: bool) -> Result<bool> {
        if let Some(path) = &self.translated {
            file.persist(path).map_err(|_| "Cannot update subtitles")?;
            if !session.reload_local_subtitle(ENGLISH) {
                return Err("Cannot refresh English");
            }
            self.english = done;
        } else {
            session.append_subtitle(Self::english_track(file.path()));
            self.translated = Some(file.into_temp_path());
            self.attaching = true;
        }
        self.revision += 1;
        self.complete = done;
        Ok(done)
    }
    pub fn poll(&mut self, session: &mut Session) -> bool {
        if self.chinese.is_none() {
            return false;
        }
        if !session.subtitles_pending() {
            let ids = session.external_subtitle_ids();
            let attached = ids.iter().any(|&(_, index)| index == ENGLISH);
            self.english = (attached && self.complete)
                || ids.iter().any(|&(_, index)| {
                    self.tracks
                        .iter()
                        .any(|t| t.index == index && language(&t.language) == Some("eng"))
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
                let update = match job.result.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => Some(Err("Translation stopped")),
                    Ok(result) => Some(result),
                };
                if let Some(update) = update {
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
        let label = self.item();
        let changed = self.last_label != label;
        self.last_label = label;
        changed
    }
}

#[cfg(test)]
mod tests;
