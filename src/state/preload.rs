//! One paused Up next player. Only the coordinator's ordinary open
//! can promote it. Preparation never starts a progress reporter.
use super::{State, lock};
use crate::jellyfin::guest::Input;
use crate::jellyfin::{AccountSnap, client::JellyfinClient};
use crate::media::ytdlp::{Page, PageConfig};
use mpv_session::{Session, SessionOptions};
use rune::Waker;
use starsync_core::{JellyfinRef, MediaOrigin, QueueHow, QueueItem, ServerEndpoint};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{sync::mpsc, time::Duration};

#[derive(Clone, PartialEq)]
enum Source {
    Load(String),
    Page(String, PageConfig, Option<String>),
    Own(AccountSnap, JellyfinRef),
}

struct Resolved {
    url: String,
    headers: Vec<(String, String)>,
    page: Option<Page>,
    guest: Option<Input>,
}

impl Source {
    fn resolve(self, cancel: &AtomicBool) -> Option<Resolved> {
        match self {
            Self::Page(url, config, shared) => {
                let page = config.resolve(&url, cancel)?;
                if page.0.is_live {
                    return None;
                }
                Some(Resolved {
                    headers: if shared.is_some() {
                        vec![]
                    } else {
                        page.0.headers.clone()
                    },
                    url: shared.unwrap_or_else(|| page.0.load.clone()),
                    page: Some(page),
                    guest: None,
                })
            }
            Self::Load(url) => Some(Resolved {
                url,
                headers: vec![],
                page: None,
                guest: None,
            }),
            Self::Own(account, item) => {
                let client = JellyfinClient::with_auth(
                    &account.base_url,
                    account.client_info.clone(),
                    Some(account.token.clone()),
                    Some(account.user_id.clone()),
                    Duration::from_secs(10),
                );
                let id = item.media_source_id.as_deref();
                let info = client.playback_info(&item.item_id, id).ok()?;
                let source = id
                    .and_then(|id| info.media_sources.iter().find(|s| s.id == id))
                    .or_else(|| info.primary_source())?;
                let url = client.stream_url(&item.item_id, Some(&source.id)).ok()?;
                let (tracks, _) = crate::jellyfin::subtitles::external_tracks(
                    &account,
                    &item.item_id,
                    source,
                    None,
                );
                Some(Resolved {
                    guest: Some(Input::new(&url, source, &tracks)),
                    url,
                    headers: vec![],
                    page: None,
                })
            }
        }
    }
}

fn source_for(
    head: &QueueItem,
    endpoint: &ServerEndpoint,
    relay_next: bool,
    local: Option<&MediaOrigin>,
    account: Option<AccountSnap>,
    config: Option<PageConfig>,
) -> Option<Source> {
    if head.media.live || head.id.is_empty() {
        return None;
    }
    let direct = |url: &str| {
        if !starsync_core::media_plan::safe_room_url(url) {
            return None;
        }
        if starsync_core::is_page_url(url) {
            if crate::sync::session_sink::url_is_on_server(url, &endpoint.host, endpoint.port) {
                return None;
            }
            return Some(Source::Page(url.to_owned(), config?, None));
        }
        ((url.starts_with("https://") || url.starts_with("http://"))
            && starsync_core::has_media_extension(url))
        .then(|| Source::Load(url.to_owned()))
    };
    let relay = || {
        let relay = head.media.relay.as_ref()?;
        if !relay.live || endpoint.token.is_empty() {
            return None;
        }
        let name = if head.media.name.is_empty() {
            &head.title
        } else {
            &head.media.name
        };
        Some(Source::Load(endpoint.relay_url(
            name,
            &head.id,
            &relay.tracks,
        )))
    };
    match head.how {
        QueueHow::Direct => direct(head.media.url.as_deref()?),
        QueueHow::Jellyfin => {
            let item = head.media.jellyfin.as_ref()?;
            if let Some(account) = account {
                Some(Source::Own(account, item.clone()))
            } else if relay_next && !endpoint.token.is_empty() {
                Some(Source::Load(endpoint.jellyfin_url(&item.item_id)))
            } else {
                relay()
            }
        }
        QueueHow::File => match local {
            Some(MediaOrigin::File { path }) => Some(Source::Load(path.clone())),
            _ => relay(),
        },
        QueueHow::Through => match local {
            Some(MediaOrigin::Link { url, .. }) => direct(url),
            _ => relay(),
        },
        QueueHow::Server => relay(),
    }
}

#[derive(Clone, PartialEq)]
struct Want {
    id: String,
    source: Source,
}

#[derive(Default)]
struct Cancellation(Arc<AtomicBool>);

impl Drop for Cancellation {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct Prepared {
    player: Session,
    page: Option<Page>,
    guest: Option<Input>,
}

// Session owns its render thread and joins it on drop. Give one retired
// player time to detach without stalling the next UI frame. A burst of
// swaps must not create an unbounded queue of GPU surfaces and decoders.
#[derive(Default)]
struct Retirement(Option<std::thread::JoinHandle<()>>);

impl Retirement {
    fn retire(&mut self, value: impl Send + 'static) {
        if self.0.as_ref().is_some_and(|worker| !worker.is_finished()) {
            // At capacity, drop this one here as before.
            return;
        }
        // If spawning fails the closure and its payload drop here too.
        self.0 = std::thread::Builder::new()
            .name("player-dispose".into())
            .spawn(move || drop(value))
            .ok();
    }
}

impl Drop for Retirement {
    fn drop(&mut self) {
        if let Some(worker) = self.0.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Default)]
pub(crate) struct QueuePreload {
    // Drain disposal before dropping shared source links at shutdown.
    retirement: Retirement,
    pub(crate) links: crate::media::shared::Links,
    #[cfg(test)]
    pub(super) promotions: usize,
    requested: Option<Want>,
    // One job at a time. A reorder invalidates the result immediately.
    opening: Option<mpsc::Receiver<Option<Prepared>>>,
    prepared: Option<Prepared>,
    lifetime: Cancellation,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    Opening,
    Ready,
    Failed,
}

impl QueuePreload {
    pub(crate) fn retire_player(&mut self, slot: &mut Option<Session>) {
        if let Some(mut player) = slot.take() {
            // Stop audio synchronously before handing off teardown.
            player.pause();
            self.retirement.retire(player);
        }
    }

    fn discard_prepared(&mut self) {
        if let Some(prepared) = self.prepared.take() {
            // Preloads are always paused. Retain their page and guest
            // resources until the player has been destroyed.
            self.retirement.retire(prepared);
        }
    }

    pub(crate) fn readiness(&self, id: &str) -> Option<Readiness> {
        if self.requested.as_ref()?.id != id {
            return None;
        }
        Some(match &self.prepared {
            Some(p) if p.player.position().is_some() => Readiness::Ready,
            None if self.opening.is_none() => Readiness::Failed,
            _ => Readiness::Opening,
        })
    }

    fn poll(&mut self, want: Option<Want>, target: (u32, u32), audio: bool, wake: Waker) {
        self.poll_with(want, target, audio, wake, Session::open_exported);
    }

    fn poll_with(
        &mut self,
        want: Option<Want>,
        target: (u32, u32),
        audio: bool,
        wake: Waker,
        open: impl FnOnce(
            String,
            Vec<(String, String)>,
            (u32, u32),
            Waker,
            SessionOptions,
        ) -> Result<Session, String>
        + Send
        + 'static,
    ) {
        if self.requested != want && self.requested.is_some() {
            self.lifetime = Default::default();
            self.discard_prepared();
            self.requested = None;
        }
        if let Some(rx) = &self.opening {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Ok(result) if self.requested.is_some() => self.prepared = result,
                Ok(Some(stale)) => self.retirement.retire(stale),
                _ => {}
            }
            self.opening = None;
        }
        if let Some(Prepared { player, .. }) = &mut self.prepared {
            player.poll();
            if player.take_error().is_some() {
                self.discard_prepared();
            }
        }
        let Some(want) = want else {
            return;
        };
        if self.requested.is_some() {
            return;
        }
        let lifetime = self.lifetime.0.clone();
        let source = want.source.clone();
        self.requested = Some(want);
        let (tx, rx) = mpsc::channel();
        self.opening = Some(rx);
        let _ = std::thread::Builder::new()
            .name("queue-preload".into())
            .spawn(move || {
                let session = (|| {
                    let Resolved {
                        url,
                        headers,
                        page,
                        guest,
                    } = source.resolve(&lifetime)?;
                    if lifetime.load(Ordering::Acquire) {
                        return None;
                    }
                    let player = open(
                        url,
                        headers,
                        target,
                        wake.clone(),
                        SessionOptions {
                            audio,
                            live: false,
                            start_paused: true,
                            ..Default::default()
                        }
                        .with_cache_dir(crate::platform::paths::mpv_cache_dir_current()),
                    )
                    .ok()?;
                    Some(Prepared {
                        player,
                        page,
                        guest,
                    })
                })();
                if tx.send(session).is_ok() {
                    wake();
                }
            });
    }

    pub(super) fn guest_input(
        &self,
        id: &str,
        item: &JellyfinRef,
    ) -> Option<(&AccountSnap, &Input)> {
        let want = self.requested.as_ref()?;
        let Source::Own(account, reference) = &want.source else {
            return None;
        };
        if want.id != id || reference != item {
            return None;
        }
        Some((account, self.prepared.as_ref()?.guest.as_ref()?))
    }

    // Transfer the reader and subtitles only on the original page open.
    // The backend then checks the final load and headers before taking mpv.
    pub(crate) fn take_page(&mut self, url: &str, config: &PageConfig) -> Option<Page> {
        let Source::Page(original, settings, _) = &self.requested.as_ref()?.source else {
            return None;
        };
        if original != url || settings != config {
            return None;
        }
        let prepared = self.prepared.as_mut()?;
        prepared.player.poll();
        prepared.player.position()?;
        if prepared.player.take_error().is_some() {
            self.discard_prepared();
            return None;
        }
        prepared.page.take()
    }

    pub(crate) fn promote(
        &mut self,
        load: &str,
        headers: &[(String, String)],
        live: bool,
    ) -> Option<Session> {
        let mut prepared = self.prepared.take()?;
        self.requested = None;
        let player = &mut prepared.player;
        if prepared.page.is_some()
            || live
            || !player.opened_load().is_some_and(|(url, fields)| url == load && fields == headers)
            || player.position().is_none()
            || player.take_error().is_some()
        {
            self.retirement.retire(prepared);
            return None;
        }
        #[cfg(test)]
        {
            self.promotions += 1;
        }
        Some(prepared.player)
    }
}

impl State {
    pub(crate) fn poll_preload(&mut self, target: (u32, u32)) {
        let Some(side) = &self.sync else {
            return;
        };
        // Keep a guest upload alive even if its sender sits out locally.
        let head = side.coord.last_state().and_then(|s| s.queue.first());
        let shared = if let Some(head) = head.filter(|h| {
            side.conn.state().online()
                && !h.id.is_empty()
                && !h.key.is_empty()
                && !h.by.is_empty()
                && h.how == QueueHow::Through
                && !h.media.live
                && h.by == side.coord.own_member_id()
                && h.media
                    .relay
                    .as_ref()
                    .is_some_and(|r| r.source == h.by && !r.fetch)
        }) {
            self.preload
                .links
                .warm(&head.id, side.coord.queue_local_origin(&head.key))
        } else {
            self.preload.links.warm("", None)
        };
        if !side.conn.state().online()
            || side.coord.own_presence().is_out()
            || side.coord.playback_unloaded()
        {
            self.preload
                .poll(None, target, side.audio, side.waker.clone());
            return;
        }
        // The ordinary own-account resolve is still in flight. Retain
        // the matching player until its final URL can be compared.
        if side.jellyfin.as_ref().is_some_and(|jf| jf.resolving_own()) {
            return;
        }
        let want = (|| {
            let state = side.coord.last_state()?;
            let head = state.queue.first()?;
            let params = side.conn.params()?;
            let endpoint = ServerEndpoint {
                host: params.host.clone(),
                port: params.port,
                token: side.coord.own_token().to_owned(),
            };
            let account = head.media.jellyfin.as_ref().and_then(|item| {
                let store = lock(self.jellyfin_accounts.as_ref()?);
                let a = store.account(&item.server_id).filter(|a| !a.expired)?;
                Some(AccountSnap {
                    server_id: a.server_id.clone(),
                    base_url: a.base_url().to_owned(),
                    token: a.token.clone(),
                    user_id: a.user_id.clone(),
                    client_info: store.client_info(),
                })
            });
            let local = (head.by == side.coord.own_member_id())
                .then(|| side.coord.queue_local_origin(&head.key))
                .flatten();
            let source = source_for(
                head,
                &endpoint,
                state.relay_next,
                local,
                account,
                side.opener.page_config(),
            )?;
            let source = match (source, shared) {
                (Source::Page(url, config, _), shared) => Source::Page(url, config, shared),
                (Source::Load(_), Some(load)) => Source::Load(load),
                (other, _) => other,
            };
            Some(Want {
                id: head.id.clone(),
                source,
            })
        })();
        self.preload
            .poll(want, target, side.audio, side.waker.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::MediaRelay;
    use std::sync::Arc;

    #[test]
    fn preload_sources_respect_ownership_and_relay_readiness() {
        let endpoint = ServerEndpoint {
            host: "localhost".into(),
            port: 8080,
            token: "viewer".into(),
        };
        let mut item = QueueItem {
            id: "q3".into(),
            title: "Episode".into(),
            ..Default::default()
        };
        let load = |item: &QueueItem, login, local| match source_for(
            item, &endpoint, login, local, None, None,
        ) {
            Some(Source::Load(url)) => Some(url),
            _ => None,
        };
        for url in [
            "https://site/watch",
            "file:///tmp/foreign.mkv",
            "edl://foo",
            "https://site/clip.mp4\n",
        ] {
            item.media.url = Some(url.into());
            assert_eq!(load(&item, false, None), None);
        }
        item.media.url = Some("https://site/clip.mp4".into());
        assert_eq!(load(&item, false, None), item.media.url);
        item.media.live = true;
        assert_eq!(load(&item, false, None), None);
        item.media.live = false;
        item.how = QueueHow::File;
        let file = MediaOrigin::File {
            path: "/local.mkv".into(),
        };
        assert_eq!(
            load(&item, false, Some(&file)).as_deref(),
            Some("/local.mkv")
        );
        item.media.relay = Some(MediaRelay::default());
        assert_eq!(load(&item, false, None), None);
        item.media.relay.as_mut().unwrap().live = true;
        for how in [QueueHow::File, QueueHow::Through, QueueHow::Server] {
            item.how = how;
            assert_eq!(
                load(&item, false, None),
                Some(endpoint.relay_url("Episode", "q3", &[]))
            );
        }
        item.how = QueueHow::Jellyfin;
        item.media.jellyfin = Some(JellyfinRef {
            item_id: "item1".into(),
            ..Default::default()
        });
        assert_eq!(
            load(&item, true, None),
            Some(endpoint.jellyfin_url("item1"))
        );
        assert_eq!(
            load(&item, false, None),
            Some(endpoint.relay_url("Episode", "q3", &[]))
        );
    }

    #[test]
    fn pages_use_the_resolver_only_for_direct_or_locally_owned_links() {
        use crate::media::{MediaOpener, YtDlpResolver};
        let opener = YtDlpResolver::missing(Arc::new(|| {}));
        let url = "https://site/watch";
        let mut item = QueueItem {
            id: "q1".into(),
            ..Default::default()
        };
        item.media.url = Some(url.into());
        let page = |head: &QueueItem, local| {
            matches!(
                source_for(head, &ServerEndpoint::default(), false, local, None, opener.page_config()),
                Some(Source::Page(original, _, _)) if original == url
            )
        };
        assert!(page(&item, None));
        item.media.live = true;
        assert!(!page(&item, None));
        item.media.live = false;
        item.how = QueueHow::Through;
        assert!(!page(&item, None));
        let link = MediaOrigin::Link {
            url: url.into(),
            tracks: vec![],
        };
        assert!(page(&item, Some(&link)));
    }

    #[test]
    fn jellyfin_preload_resolves_the_requested_version_without_reporting() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut data = [0; 4096];
            let n = stream.read(&mut data).unwrap();
            assert!(
                String::from_utf8_lossy(&data[..n]).starts_with("POST /Items/ep/PlaybackInfo?")
            );
            let body = r#"{"MediaSources":[{"Id":"other"},{"Id":"preferred"}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let account = AccountSnap {
            server_id: "jf".into(),
            base_url: base.clone(),
            token: "test".into(),
            user_id: "u".into(),
            client_info: crate::jellyfin::AccountsStore::ephemeral().client_info(),
        };
        let mut item = QueueItem {
            id: "q1".into(),
            how: QueueHow::Jellyfin,
            ..Default::default()
        };
        item.media.jellyfin = Some(JellyfinRef {
            server_id: "jf".into(),
            item_id: "ep".into(),
            media_source_id: Some("preferred".into()),
            ..Default::default()
        });
        let source = source_for(
            &item,
            &ServerEndpoint::default(),
            true,
            None,
            Some(account),
            None,
        )
        .unwrap();
        assert_eq!(
            source.resolve(&AtomicBool::default()).unwrap().url,
            format!("{base}/Videos/ep/stream?static=true&mediaSourceId=preferred&api_key=test")
        );
        server.join().unwrap();
    }

    #[test]
    fn reorder_invalidates_an_inflight_result_even_if_head_returns() {
        let want = |id: &str| Want {
            id: id.into(),
            source: Source::Load("same".into()),
        };
        let (tx, rx) = mpsc::channel();
        let mut queue = QueuePreload {
            requested: Some(want("a")),
            opening: Some(rx),
            ..Default::default()
        };
        let wake: Waker = Arc::new(|| {});
        let cancel = queue.lifetime.0.clone();
        queue.poll(Some(want("b")), (64, 64), false, wake.clone());
        assert!(cancel.load(Ordering::Acquire));
        assert!(queue.requested.is_none());
        queue.poll(Some(want("a")), (64, 64), false, wake.clone());
        assert!(queue.requested.is_none());
        tx.send(None).unwrap();
        queue.poll(None, (64, 64), false, wake);
        assert!(queue.opening.is_none() && queue.prepared.is_none());
    }

    #[test]
    fn retirement_moves_one_drop_off_thread_and_bounds_bursts() {
        struct Probe(mpsc::Sender<std::thread::ThreadId>, Option<mpsc::Receiver<()>>);
        impl Drop for Probe {
            fn drop(&mut self) {
                let _ = self.0.send(std::thread::current().id());
                if let Some(rx) = &self.1 {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
            }
        }
        let (tx, rx) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let mut retirement = Retirement::default();
        let here = std::thread::current().id();
        retirement.retire(Probe(tx.clone(), Some(blocked)));
        assert_ne!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), here);
        retirement.retire(Probe(tx, None));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), here);
        release.send(()).unwrap();
        drop(retirement);
    }

    #[test]
    fn preload_stays_paused_then_promotes_only_the_matching_session() {
        let clip = std::env::temp_dir().join(format!("starsync-warm-{}.mkv", std::process::id()));
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=64x64:duration=4",
                "-c:v",
                "ffv1",
            ])
            .arg(&clip)
            .status();
        if !matches!(status, Ok(s) if s.success()) {
            eprintln!("skipping preload smoke: ffmpeg unavailable");
            return;
        }
        let url = clip.to_string_lossy().into_owned();
        let wake: Waker = Arc::new(|| {});
        let mut queue = QueuePreload::default();
        let want = Want {
            id: "q".into(),
            source: Source::Load(url.clone()),
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        for promote in [false, true] {
            loop {
                queue.poll_with(
                    Some(want.clone()),
                    (64, 64),
                    false,
                    wake.clone(),
                    Session::open_sw,
                );
                if queue
                    .prepared
                    .as_ref()
                    .and_then(|p| p.player.position())
                    .is_some()
                {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(200));
            let prepared = &queue.prepared.as_ref().unwrap().player;
            assert!(prepared.is_paused());
            assert!(prepared.position().unwrap() < 0.1);
            if !promote {
                assert!(queue.promote("other", &[], false).is_none());
                assert!(queue.retirement.0.is_some());
                continue;
            }
            let mut active = queue.promote(&url, &[], false).unwrap();
            assert!(queue.prepared.is_none());
            active.play();
            while active.position().unwrap_or_default() < 0.15 {
                active.poll();
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut slot = Some(active);
            queue.retire_player(&mut slot);
            assert!(slot.is_none());
        }
        drop(queue);
        let _ = std::fs::remove_file(clip);
    }

    #[test]
    #[ignore = "requires yt-dlp and a playable STARSYNC_TEST_PAGE_URL"]
    fn queue_page_to_playback() {
        use crate::media::{MediaOpener, YtDlpResolver};
        use crate::sync::{
            coordinator::PlayerSink,
            session_sink::{RealBackend, SessionSink},
        };
        use std::time::Instant;
        let url = std::env::var("STARSYNC_TEST_PAGE_URL").unwrap();
        let mut item = QueueItem {
            id: "q".into(),
            ..Default::default()
        };
        item.media.url = Some(url.clone());
        let wake: Waker = Arc::new(|| {});
        let mut opener = YtDlpResolver::new(wake.clone());
        opener.set_cookies(None, None);
        let source = source_for(
            &item,
            &ServerEndpoint::default(),
            false,
            None,
            None,
            opener.page_config(),
        )
        .unwrap();
        let want = Want {
            id: item.id,
            source,
        };
        let target = (320, 180);
        let mut queue = QueuePreload::default();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            queue.poll_with(
                Some(want.clone()),
                target,
                false,
                wake.clone(),
                Session::open_sw,
            );
            if let Some(p) = &queue.prepared {
                if p.player.position().is_some() {
                    assert!(p.player.is_paused());
                    assert!(p.page.is_some());
                    break;
                }
            }
            assert!(
                Instant::now() < deadline && (queue.prepared.is_some() || queue.opening.is_some()),
                "page failed to preload"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            queue
                .take_page("wrong", &opener.page_config().unwrap())
                .is_none()
        );
        opener.set_cookies(Some("changed".into()), None);
        assert!(
            queue
                .take_page(&url, &opener.page_config().unwrap())
                .is_none()
        );
        opener.set_cookies(None, None);
        let mut active = None;
        let settings = Default::default();
        let mut problem = None;
        let mut sink = SessionSink::new(
            RealBackend {
                session: &mut active,
                preload: &mut queue,
                target,
                waker: wake,
                audio: false,
                settings: &settings,
                shader_open_problem: &mut problem,
                live: false,
                no_player: false,
            },
            &mut opener,
            None,
        );
        sink.open(&url);
        assert!(!sink.resolving() && sink.take_opened());
        sink.play();
        // Retain the page reader until the promoted player produces frames.
        assert!(sink.resolved_media().is_some());
        let _page = sink.page;
        assert_eq!(queue.promotions, 1);
        assert!(queue.prepared.is_none());
        let mut player = active.unwrap();
        while !player.has_frame() || player.position().unwrap_or_default() < 0.25 {
            player.poll();
            assert!(player.take_error().is_none() && Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
impl QueuePreload {
    pub(super) fn test_ready(&self) -> bool {
        self.prepared
            .as_ref()
            .is_some_and(|p| p.player.position().is_some() && p.player.is_paused())
    }
}
