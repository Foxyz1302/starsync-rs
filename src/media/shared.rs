//! A through-me link has two readers of one bounded buffer. mpv gets
//! the private loopback endpoint and the source worker gets upload bytes.
use super::{
    relay_source::{ServeTrack, TrackSource},
    source::ByteSource,
};
use futures_util::StreamExt;
use starsync_core::MediaOrigin;
use starsync_server::shared_source::SharedSource;
use starsync_server_core::relay::{HttpRelayBytes, RelayBytes, RelayError, RelayMedia, RelayTrack};
use std::sync::{Arc, OnceLock};
use tokio::runtime::Runtime;

fn runtime() -> Option<&'static Runtime> {
    static RT: OnceLock<Option<Runtime>> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("shared-http")
            .enable_all()
            .build()
            .ok()
    })
    .as_ref()
}

// Already resolved by the desktop probe. Opening these tracks does no
// upstream IO. SharedSource starts the size probes on its runtime.
struct Tracks(Vec<RelayTrack>);
#[async_trait::async_trait]
impl RelayMedia for Tracks {
    async fn open(&self) -> Result<Vec<RelayTrack>, RelayError> {
        Ok(self.0.clone())
    }
    async fn close(&self) -> Result<(), RelayError> {
        for track in &self.0 {
            if let Some(bytes) = &track.bytes {
                bytes.close().await?;
            }
        }
        Ok(())
    }
}

struct Upload(&'static Runtime, Arc<dyn RelayBytes>);
impl ByteSource for Upload {
    fn len(&self) -> Option<u64> {
        self.0.block_on(self.1.size()).ok()
    }
    fn with_readers(
        &self,
        start: u64,
        end: u64,
        consume: &mut dyn FnMut(&mut dyn std::io::Read, u64) -> Result<(), String>,
    ) -> Result<(), String> {
        let count = end
            .checked_sub(start)
            .and_then(|n| n.checked_add(1))
            .ok_or("invalid range")?;
        self.0.block_on(async {
            let mut stream = self.1.read(start, end);
            let mut remaining = count;
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(|_| "shared upstream unavailable")?;
                remaining = remaining.checked_sub(bytes.len() as u64).ok_or("long shared range")?;
                consume(&mut bytes.as_ref(), bytes.len() as u64)?;
            }
            if remaining != 0 {
                return Err("short shared range".into());
            }
            Ok(())
        })
    }
}

pub(crate) struct Link {
    origin: MediaOrigin,
    load: String,
    source: Arc<SharedSource>,
    upload: Vec<RelayTrack>,
    rt: &'static Runtime,
}
impl Drop for Link {
    fn drop(&mut self) {
        let source = self.source.clone();
        self.rt.spawn(async move {
            source.close().await;
        });
    }
}
impl Link {
    fn open(origin: &MediaOrigin) -> Option<Self> {
        let MediaOrigin::Link { tracks, .. } = origin else {
            return None;
        };
        if tracks.is_empty() || tracks.iter().any(|t| t.pieces.is_some()) {
            return None;
        }
        // This bridge is called by the synchronous desktop shell. An
        // embedded async caller must not nest Runtime::block_on.
        if tokio::runtime::Handle::try_current().is_ok() {
            return None;
        }
        let rt = runtime()?;
        let mut resolved = Vec::new();
        for t in tracks {
            let url = url::Url::parse(&t.url).ok()?;
            if !matches!(url.scheme(), "http" | "https") {
                return None;
            }
            let mut bytes = HttpRelayBytes::with_headers(url, t.headers.clone());
            if let Some(n) = t.chunk_size.filter(|n| *n > 0) {
                bytes = bytes.chunk_size(n);
            }
            resolved.push(RelayTrack::new(t.kind.clone(), bytes));
        }
        let source = Arc::new(
            SharedSource::new(Tracks(resolved))
                .with_ahead(32 << 20)
                .with_back(16 << 20),
        );
        let upload = rt.block_on(source.upload().open()).ok()?;
        let load = source.player_url().ok()?;
        Some(Self {
            origin: origin.clone(),
            load,
            source,
            upload,
            rt,
        })
    }
    pub fn tracks(&self, origin: &MediaOrigin) -> Option<Vec<ServeTrack>> {
        if &self.origin != origin {
            return None;
        }
        self.upload
            .iter()
            .map(|t| {
                Some(ServeTrack {
                    kind: t.kind.clone(),
                    source: TrackSource::Bytes(Arc::new(Upload(self.rt, t.bytes.clone()?))),
                })
            })
            .collect()
    }
}

#[derive(Default)]
pub(crate) struct Links {
    pub current: Option<Link>,
    pub next: Option<Link>,
    next_id: String,
    media_id: Option<i64>,
}
impl Links {
    pub fn warm(&mut self, id: &str, origin: Option<&MediaOrigin>) -> Option<String> {
        if id != self.next_id || self.next.as_ref().map(|l| &l.origin) != origin {
            self.next = origin.and_then(Link::open);
            self.next_id = id.into();
        }
        self.next.as_ref().map(|l| l.load.clone())
    }
    pub fn select(&mut self, id: i64, queue: &str, origin: Option<&MediaOrigin>) {
        if self.media_id == Some(id) && self.current.as_ref().map(|l| &l.origin) == origin {
            return;
        }
        self.media_id = Some(id);
        self.current = origin.and_then(|origin| {
            if !queue.is_empty()
                && queue == self.next_id
                && self.next.as_ref().is_some_and(|l| l.origin == *origin)
            {
                return self.next.take();
            }
            Link::open(origin)
        });
    }
    pub fn load(&self) -> Option<String> {
        self.current.as_ref().map(|l| l.load.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::LinkTrackSource;
    use std::io::{Read, Write};

    #[test]
    fn upload_forwards_first_chunk_and_stops_reading_on_cancel() {
        struct Upstream;
        #[async_trait::async_trait]
        impl RelayBytes for Upstream {
            async fn size(&self) -> Result<u64, RelayError> {
                Ok(8)
            }
            async fn close(&self) -> Result<(), RelayError> {
                Ok(())
            }
            fn read(&self, _: u64, _: u64) -> starsync_server_core::relay::RelayByteStream {
                Box::pin(futures_util::stream::once(async { Ok(b"head".to_vec().into()) })
                    .chain(futures_util::stream::once(async {
                        panic!("read ahead of the upload window")
                    })))
            }
        }
        let upload = Upload(runtime().unwrap(), Arc::new(Upstream));
        let result = upload.stream_range(0, 7, &mut |data| {
            assert_eq!(data, b"head");
            Err("cancelled".into())
        });
        assert_eq!(result.unwrap_err(), "cancelled");
    }

    #[test]
    fn split_tracks_keep_headers_and_reuse_buffered_bytes_across_promotion() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let track = |kind: &str| LinkTrackSource {
            kind: kind.into(),
            url: format!("{base}/{kind}"),
            headers: vec![("X-Track".into(), kind.into())],
            chunk_size: None,
            known_size: None,
            pieces: None,
        };
        let origin = MediaOrigin::Link {
            url: "https://example.org/page".into(),
            tracks: vec![track("video"), track("audio")],
        };
        let worker = std::thread::spawn(move || {
            let mut seen = std::collections::HashSet::new();
            for _ in 0..4 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|b| b == b"\r\n\r\n") {
                    let n = socket.read(&mut buf).unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                }
                let head = String::from_utf8_lossy(&request).to_ascii_lowercase();
                let kind = if head.starts_with("get /video ") {
                    "video"
                } else {
                    "audio"
                };
                assert!(head.contains(&format!("x-track: {kind}")));
                let probe = head.contains("bytes=0-0\r\n");
                assert!(seen.insert((kind, probe)));
                let body = if probe { &kind[..1] } else { kind };
                write!(socket,"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/5\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()-1,body.len()).unwrap();
            }
        });
        let mut links = Links::default();
        let load = links.warm("q", Some(&origin)).unwrap();
        assert!(load.starts_with("edl://") && !load.contains(&base));
        links.select(1, "q", Some(&origin));
        assert_eq!(links.load().unwrap(), load);
        let tracks = links.current.as_ref().unwrap().tracks(&origin).unwrap();
        for t in tracks {
            let TrackSource::Bytes(bytes) = t.source else {
                panic!()
            };
            assert_eq!(bytes.len(), Some(5));
            assert_eq!(bytes.read_range(0, 4).unwrap(), t.kind.as_bytes());
            assert_eq!(bytes.read_range(1, 3).unwrap(), &t.kind.as_bytes()[1..4]);
        }
        worker.join().unwrap();
        links.select(2, "", None);
        assert!(links.load().is_none());
    }
}
