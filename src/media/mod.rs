//! The media pipeline's open step: classify a URL (direct file vs
//! web page), and for pages, resolve it off the UI thread into
//! stream URLs + headers. The player sink owns the pending state;
//! this module owns classification and resolution.

pub(crate) mod bili;
pub mod cookies;
pub mod relay_source;
pub mod pieces;
pub mod source;
pub(crate) mod shared;
pub mod ytdlp;
pub mod ytdlp_download;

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
    Resolved(ResolvedMedia, Option<Box<bili::Playback>>),
    /// Plain words, ready for the status line / report.
    Failed(String),
}

/// One relayable stream of a probed link (Dart's `RelayTrack` over
/// `HttpRelayBytes`): where its bytes live, its headers (never
/// leaving this machine beyond requests to that URL), and its size
/// as learned on the worker — a `bytes=0-0` range probe first
/// (authoritative, as Dart's swap check reads sizes), the exact
/// yt-dlp `filesize` only as fallback metadata when the probe
/// cannot tell (`filesize_approx` never). Serving re-probes.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbedTrack {
    pub kind: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub chunk_size: Option<u64>,
    pub size: Option<u64>,
    pub pieces: Option<Result<std::sync::Arc<starsync_core::relay_pieces::UpstreamPieces>, String>>,
}

/// What a link probe learned (Dart `LinkProbe` + the swap check's
/// track sizes, session_coordinator.dart:1692-1708): title,
/// duration, live-ness, and the byte tracks a relay would read.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbedLink {
    pub title: String,
    /// The page's uploader/channel (yt-dlp `uploader`); empty for
    /// direct media files. The Link preview's second line.
    pub uploader: String,
    pub duration: Option<f64>,
    pub is_live: bool,
    /// A web page (yt-dlp resolved it) vs a direct media file.
    pub is_page: bool,
    pub tracks: Vec<ProbedTrack>,
    /// The page's thumbnail URL (yt-dlp `thumbnail`; the send
    /// side's link art source, Dart `thumbnailArt`).
    pub thumbnail: Option<String>,
}

/// A finished probe (through-me swap check), addressed by the
/// generation the swapper asked with.
#[derive(Clone, Debug, PartialEq)]
pub enum ProbeOutcome {
    Probed(ProbedLink),
    /// Plain words, ready for the status line.
    Failed(String),
}

/// Classification + asynchronous resolution, injected into the
/// player sink. Implementations resolve off the calling thread;
/// `poll` drains finished resolutions without blocking.
pub trait MediaOpener {
    fn page_config(&self) -> Option<ytdlp::PageConfig> { None }
    fn remember_page(&mut self, _media: &ResolvedMedia) {}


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

    /// Start probing [url] for a through-me swap (generation is the
    /// swapper's own counter, distinct from open generations).
    /// Never blocks the caller.
    fn start_probe(&mut self, url: &str, generation: u64);

    /// Forget the cached binary path (a fresh managed yt-dlp just
    /// landed; the next resolve re-locates). Default: no-op.
    fn invalidate_binary(&mut self) {}

    /// Settings → Web links cookies witness (8a): a cookies file
    /// and/or a `--cookies-from-browser` spec (`browser[:profile]`)
    /// for subsequent resolutions. Default: ignored (fakes).
    fn set_cookies(&mut self, _file: Option<std::path::PathBuf>, _browser: Option<String>) {}

    /// Drain finished probes (generation, outcome). Default: none
    /// (an opener with no probe support never answers; the swapper
    /// treats a probe it started through its own impls only).
    fn poll_probes(&mut self) -> Vec<(u64, ProbeOutcome)> {
        Vec::new()
    }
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
    probe_outcomes: HashMap<String, ProbeOutcome>,
    probed: Vec<String>,
    ready_probes: Vec<(u64, ProbeOutcome)>,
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
            probe_outcomes: HashMap::new(),
            probed: Vec::new(),
            ready_probes: Vec::new(),
        }
    }

    pub fn plan_url(mut self, url: &str, plan: OpenPlan) -> Self {
        self.plans.insert(url.to_owned(), plan);
        self
    }

    pub fn outcome_resolved(mut self, url: &str, media: ResolvedMedia) -> Self {
        self.outcomes.insert(url.to_owned(), ResolveOutcome::Resolved(media, None));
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

    pub fn outcome_probed(mut self, url: &str, link: ProbedLink) -> Self {
        self.probe_outcomes
            .insert(url.to_owned(), ProbeOutcome::Probed(link));
        self
    }

    pub fn outcome_probe_failed(mut self, url: &str, text: &str) -> Self {
        self.probe_outcomes
            .insert(url.to_owned(), ProbeOutcome::Failed(text.to_owned()));
        self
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
            Some(ResolveOutcome::Resolved(m, _)) => ResolveOutcome::Resolved(m.clone(), None),
            Some(ResolveOutcome::Failed(t)) => ResolveOutcome::Failed(t.clone()),
            None => ResolveOutcome::Failed("no scripted outcome".to_owned()),
        };
        self.ready.push((generation, outcome));
    }

    fn poll(&mut self) -> Vec<(u64, ResolveOutcome)> {
        let out: Vec<(u64, ResolveOutcome)> = self.ready.drain(..).collect();
        for (_, outcome) in &out {
            if let ResolveOutcome::Resolved(m, _) = outcome {
                self.resolved = Some(m.clone());
            }
        }
        out
    }

    fn resolved(&self) -> Option<&ResolvedMedia> {
        self.resolved.as_ref()
    }

    fn start_probe(&mut self, url: &str, generation: u64) {
        self.probed.push(url.to_owned());
        let outcome = self.probe_outcomes.get(url).cloned().unwrap_or_else(|| {
            ProbeOutcome::Failed("no scripted probe".to_owned())
        });
        self.ready_probes.push((generation, outcome));
    }

    fn poll_probes(&mut self) -> Vec<(u64, ProbeOutcome)> {
        std::mem::take(&mut self.ready_probes)
    }
}
