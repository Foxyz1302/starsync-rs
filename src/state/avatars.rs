//! Member-picture fetching worker (Dart `sync/avatar_cache.dart`
//! `PictureCache`): one blocking thread runs bounded HTTP GETs
//! (`/<route>/default/<token>/<hash>` on the dialled host, 10 s
//! connect / 15 s read timeouts there; here a 4 MiB cap matching the
//! wire/server limit — an unending body must not grow without bound).
//! The app drains results each
//! frame, keeps a bounded cache keyed by content hash, and retries
//! failures after 10 s (the Dart `_retryAfter`).

use std::io::Read as _;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use rune::Waker;

/// Largest avatar body accepted (Dart reads to EOF; the cap only
/// changes behaviour for bodies no honest avatar reaches).
pub const MAX_AVATAR_FETCH_BYTES: usize = starsync_core::constants::MAX_AVATAR_BYTES as usize;

type FetchJob = (u64, String, Option<super::art::ArtSlot>);

struct Inner {
    tx: Mutex<Option<mpsc::Sender<FetchJob>>>,
    rx: Mutex<mpsc::Receiver<(u64, Result<Vec<u8>, String>)>>,
}

/// The avatar fetch worker: cloneable handle, one thread.
#[derive(Clone)]
pub struct AvatarFetcher {
    inner: Arc<Inner>,
}

impl AvatarFetcher {
    pub fn start(waker: Waker) -> Self {
        let (job_tx, job_rx) = mpsc::channel::<FetchJob>();
        let (res_tx, res_rx) = mpsc::channel::<(u64, Result<Vec<u8>, String>)>();
        let spawned = std::thread::Builder::new()
            .name("starsync-avatars".to_owned())
            .spawn(move || {
                let agent = ureq::Agent::config_builder()
                    .timeout_connect(Some(Duration::from_secs(10)))
                    .timeout_recv_response(Some(Duration::from_secs(15)))
                    .timeout_recv_body(Some(Duration::from_secs(15)))
                    .http_status_as_error(false)
                    .user_agent("Starsync/0.1")
                    .build()
                    .new_agent();
                while let Ok((generation, url, slot)) = job_rx.recv() {
                    let result = fetch(&agent, &url).and_then(|bytes| match slot {
                        Some(slot) => super::art::fit_upload(bytes, slot)
                            .ok_or_else(|| "art exceeds upload limit".to_owned()),
                        None => Ok(bytes),
                    });
                    let _ = res_tx.send((generation, result));
                    waker();
                }
            })
            .is_ok();
        Self {
            inner: Arc::new(Inner {
                tx: Mutex::new(spawned.then_some(job_tx)),
                rx: Mutex::new(res_rx),
            }),
        }
    }

    pub fn fetch(&self, generation: u64, url: &str) {
        self.queue(generation, url, None);
    }

    pub(super) fn fetch_art(&self, generation: u64, url: &str, slot: super::art::ArtSlot) {
        self.queue(generation, url, Some(slot));
    }

    fn queue(&self, generation: u64, url: &str, slot: Option<super::art::ArtSlot>) {
        let guard = self.inner.tx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = &*guard {
            let _ = tx.send((generation, url.to_owned(), slot));
        }
    }

    pub fn drain(&self) -> Vec<(u64, Result<Vec<u8>, String>)> {
        let guard = self.inner.rx.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while let Ok(item) = guard.try_recv() {
            out.push(item);
        }
        out
    }
}

pub(super) fn fetch(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let mut resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("GET avatar: {e}"))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("GET avatar -> {status}"));
    }
    let mut bytes = Vec::new();
    resp.body_mut()
        .as_reader()
        .take((MAX_AVATAR_FETCH_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("GET avatar: {e}"))?;
    if bytes.len() > MAX_AVATAR_FETCH_BYTES {
        return Err("avatar too large".to_owned());
    }
    Ok(bytes)
}

/// The picture URL for [hash] (avatar_cache.dart:77-81): the sid
/// segment is the literal `default`, then the session token.
pub fn avatar_url(host: &str, port: u16, token: &str, hash: &str) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    format!("http://{host}:{port}/a/default/{token}/{hash}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatar_url_shape() {
        assert_eq!(
            avatar_url("example.org", 9000, "tok123", "abc123"),
            "http://example.org:9000/a/default/tok123/abc123"
        );
        assert_eq!(
            avatar_url("::1", 9000, "t", "h"),
            "http://[::1]:9000/a/default/t/h"
        );
    }
}
