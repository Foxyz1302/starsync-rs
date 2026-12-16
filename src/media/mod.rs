//! The media pipeline's open step: classify a URL (direct file vs
//! web page), and for pages, resolve it off the UI thread into
//! stream URLs + headers. The player sink owns the pending state;
//! this module owns classification and resolution.

pub mod relay_source;
pub mod source;
pub mod ytdlp;

pub use ytdlp::YtDlpResolver;

use starsync_core::ResolvedMedia;

/// Whether [url] opens in mpv as-is, or is a web page to resolve
/// through yt-dlp first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenPlan {
    Direct,
    Page,
}

/// A finished resolution, addressed by the generation of the open
/// that asked for it (a superseded open's result is dropped).
pub enum ResolveOutcome {
    Resolved(ResolvedMedia),
    /// Plain words, ready for the status line / report.
    Failed(String),
}

/// Classification + asynchronous resolution, injected into the
/// player sink. Implementations resolve off the calling thread;
/// `poll` drains finished resolutions without blocking.
pub trait MediaOpener {
    /// Direct or page? The default is core's page rule (http(s) not
    /// named like a media file — Dart media_plan.dart:221).
    fn plan(&self, url: &str) -> OpenPlan {
        if starsync_core::is_page_url(url) {
            OpenPlan::Page
        } else {
            OpenPlan::Direct
        }
    }

    /// Start resolving [url] for generation [generation]. Never
    /// blocks the caller on the subprocess.
    fn start(&mut self, url: &str, generation: u64);

    /// Drain finished resolutions (generation, outcome), oldest
    /// first. Empty when nothing finished yet.
    fn poll(&mut self) -> Vec<(u64, ResolveOutcome)>;

    /// The media most recently resolved here, when its open landed
    /// (the live slice reads `is_live`/duration from this).
    fn resolved(&self) -> Option<&ResolvedMedia>;
}

#[cfg(test)]
use std::collections::{HashMap, VecDeque};

/// Scripted opener for tests: per-URL plans and outcomes queued on
/// `start`, delivered by the next `poll` (pending → resolved across
/// two drains, like the real subprocess timing).
#[cfg(test)]
pub struct FakeOpener {
    plans: HashMap<String, OpenPlan>,
    outcomes: HashMap<String, ResolveOutcome>,
    queued: VecDeque<(u64, String)>,
    ready: Vec<(u64, ResolveOutcome)>,
    resolved: Option<ResolvedMedia>,
}

#[cfg(test)]
impl FakeOpener {
    pub fn new() -> Self {
        Self {
            plans: HashMap::new(),
            outcomes: HashMap::new(),
            queued: VecDeque::new(),
            ready: Vec::new(),
            resolved: None,
        }
    }

    pub fn plan_url(mut self, url: &str, plan: OpenPlan) -> Self {
        self.plans.insert(url.to_owned(), plan);
        self
    }

    pub fn outcome_resolved(mut self, url: &str, media: ResolvedMedia) -> Self {
        self.outcomes.insert(url.to_owned(), ResolveOutcome::Resolved(media));
        self
    }

    pub fn outcome_failed(mut self, url: &str, text: &str) -> Self {
        self.outcomes.insert(url.to_owned(), ResolveOutcome::Failed(text.to_owned()));
        self
    }

    /// URLs `start` was called with, in order.
    pub fn started(&self) -> Vec<&str> {
        self.queued.iter().map(|(_, u)| u.as_str()).collect()
    }
}

#[cfg(test)]
impl MediaOpener for FakeOpener {
    fn plan(&self, url: &str) -> OpenPlan {
        self.plans.get(url).copied().unwrap_or(OpenPlan::Direct)
    }

    fn start(&mut self, url: &str, generation: u64) {
        self.queued.push_back((generation, url.to_owned()));
        let outcome = match self.outcomes.get(url) {
            Some(ResolveOutcome::Resolved(m)) => ResolveOutcome::Resolved(m.clone()),
            Some(ResolveOutcome::Failed(t)) => ResolveOutcome::Failed(t.clone()),
            None => ResolveOutcome::Failed("no scripted outcome".to_owned()),
        };
        self.ready.push((generation, outcome));
    }

    fn poll(&mut self) -> Vec<(u64, ResolveOutcome)> {
        let out: Vec<(u64, ResolveOutcome)> = self.ready.drain(..).collect();
        for (_, outcome) in &out {
            if let ResolveOutcome::Resolved(m) = outcome {
                self.resolved = Some(m.clone());
            }
        }
        out
    }

    fn resolved(&self) -> Option<&ResolvedMedia> {
        self.resolved.as_ref()
    }
}
