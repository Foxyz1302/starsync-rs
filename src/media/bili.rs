//! Private playback resources, owned only by the viewer's current page.
mod reader;
mod translate;
use mpv_session::{ExternalSubtitle, Session};
use serde_json::Value;
use std::{
    io::Write,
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
    result: mpsc::Receiver<Result<NamedTempFile>>,
}
#[derive(Default)]
pub(crate) struct Playback {
    reader: Option<reader::Reader>,
    files: Vec<NamedTempFile>,
    pub tracks: Vec<ExternalSubtitle>,
    chinese: Option<Arc<str>>,
    job: Option<Job>,
    english: bool,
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
        if dump["_type"] == "playlist" {
            if let Some(first) = dump["entries"]
                .as_array()
                .and_then(|v| v.iter().find(|e| e.is_object()))
            {
                return Self::prepare(first, media);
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
        this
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
        let (tx, result) = mpsc::channel();
        let progress = Arc::new(AtomicUsize::new(0));
        let weak = Arc::downgrade(&progress);
        self.error = None;
        if std::thread::Builder::new()
            .name("bili-translate".into())
            .spawn(move || {
                let _ = tx.send(translate::translate(&text, &weak).and_then(|s| file(&s)));
            })
            .is_ok()
        {
            self.job = Some(Job { progress, result })
        } else {
            self.error = Some("Cannot start translation")
        }
    }
    pub fn poll(&mut self, session: &mut Session) -> bool {
        if self.chinese.is_none() {
            return false;
        }
        if !session.subtitles_pending() {
            self.english = session.external_subtitle_ids().iter().any(|&(_, index)| {
                index == ENGLISH
                    || self
                        .tracks
                        .iter()
                        .any(|t| t.index == index && language(&t.language) == Some("eng"))
            });
            if self.attaching {
                self.attaching = false;
                if !self.english {
                    self.error = Some("Cannot load English")
                }
            }
        }
        if let Some(job) = &self.job {
            match job.result.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {}
                result => {
                    self.job = None;
                    match result.unwrap_or(Err("Translation stopped")) {
                        Ok(f) => {
                            session.append_subtitle(ExternalSubtitle {
                                index: ENGLISH,
                                url: f.path().to_string_lossy().into_owned(),
                                title: "Translated from Chinese".into(),
                                language: "eng".into(),
                            });
                            self.files.push(f);
                            self.attaching = true;
                        }
                        Err(error) => self.error = Some(error),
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
