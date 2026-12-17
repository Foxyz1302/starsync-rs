//! One paused Up next player. Only the coordinator's ordinary open
//! can promote it. Preparation never starts a progress reporter.
use super::{State, lock};
use crate::jellyfin::{AccountSnap, client::JellyfinClient};
use mpv_session::{Session, SessionOptions};
use rune::Waker;
use starsync_core::{JellyfinRef, MediaOrigin, QueueHow, QueueItem, ServerEndpoint};
use std::{sync::mpsc, time::Duration};

#[derive(Clone, PartialEq)]
enum Source {
    Load(String),
    Own(AccountSnap, JellyfinRef),
}

impl Source {
    fn resolve(self) -> Option<String> {
        match self {
            Self::Load(url) => Some(url),
            Self::Own(account, item) => {
                let client = JellyfinClient::with_auth(
                    &account.base_url,
                    account.client_info,
                    Some(account.token),
                    Some(account.user_id),
                    Duration::from_secs(10),
                );
                let id = item.media_source_id.as_deref();
                let info = client.playback_info(&item.item_id, id).ok()?;
                let source = id
                    .and_then(|id| info.media_sources.iter().find(|s| s.id == id))
                    .or_else(|| info.primary_source())?;
                client.stream_url(&item.item_id, Some(&source.id)).ok()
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
) -> Option<Source> {
    if head.media.live || head.id.is_empty() {
        return None;
    }
    let direct = |url: &str| {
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
pub(crate) struct QueuePreload {
    requested: Option<Want>,
    // One job at a time. A reorder invalidates the result immediately.
    opening: Option<mpsc::Receiver<Option<Session>>>,
    prepared: Option<Session>,
    lifetime: std::sync::Arc<()>,
}

impl QueuePreload {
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
            self.prepared = None;
            self.requested = None;
        }
        if let Some(rx) = &self.opening {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Ok(result) if self.requested.is_some() => self.prepared = result,
                _ => {}
            }
            self.opening = None;
        }
        if let Some(player) = &mut self.prepared {
            player.poll();
            if player.take_error().is_some() {
                self.prepared = None;
            }
        }
        let Some(want) = want else {
            return;
        };
        if self.requested.is_some() {
            return;
        }
        let lifetime = std::sync::Arc::downgrade(&self.lifetime);
        let source = want.source.clone();
        self.requested = Some(want);
        let (tx, rx) = mpsc::channel();
        self.opening = Some(rx);
        let _ = std::thread::Builder::new()
            .name("queue-preload".into())
            .spawn(move || {
                let session = source.resolve().and_then(|url| {
                    // A cancelled PlaybackInfo lookup must not start another player.
                    lifetime.upgrade()?;
                    open(
                        url,
                        vec![],
                        target,
                        wake.clone(),
                        SessionOptions {
                            audio,
                            live: false,
                            start_paused: true,
                        },
                    )
                    .ok()
                });
                if tx.send(session).is_ok() {
                    wake();
                }
            });
    }

    pub(crate) fn promote(
        &mut self,
        load: &str,
        headers: &[(String, String)],
        live: bool,
    ) -> Option<Session> {
        let mut player = self.prepared.take()?;
        self.requested = None;
        let (url, fields) = player.opened_load()?;
        if live
            || url != load
            || fields != headers
            || player.position().is_none()
            || player.take_error().is_some()
        {
            return None;
        }
        Some(player)
    }
}

impl State {
    pub(crate) fn poll_preload(&mut self, target: (u32, u32)) {
        let Some(side) = &self.sync else {
            return;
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
            let source = source_for(head, &endpoint, state.relay_next, local, account)?;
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
            item, &endpoint, login, local, None,
        ) {
            Some(Source::Load(url)) => Some(url),
            _ => None,
        };
        for url in ["https://site/watch", "file:///tmp/foreign.mkv", "edl://foo"] {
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
        let source =
            source_for(&item, &ServerEndpoint::default(), true, None, Some(account)).unwrap();
        assert_eq!(
            source.resolve().unwrap(),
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
        queue.poll(Some(want("b")), (64, 64), false, wake.clone());
        assert!(queue.requested.is_none());
        queue.poll(Some(want("a")), (64, 64), false, wake.clone());
        assert!(queue.requested.is_none());
        tx.send(None).unwrap();
        queue.poll(None, (64, 64), false, wake);
        assert!(queue.opening.is_none() && queue.prepared.is_none());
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
                    .and_then(Session::position)
                    .is_some()
                {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(200));
            let prepared = queue.prepared.as_ref().unwrap();
            assert!(prepared.is_paused());
            assert!(prepared.position().unwrap() < 0.1);
            if !promote {
                assert!(queue.promote("other", &[], false).is_none());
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
        }
        let _ = std::fs::remove_file(clip);
    }
}
