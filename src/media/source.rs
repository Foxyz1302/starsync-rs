//! Where a relay source reads the current media's bytes from: the
//! `ByteSource` the source channel's pull loop reads ranges from
//! (Dart `RelayBytes`, relay.dart:78-196: `size()` + `read(start,
//! end) streamed). Deliver bounded chunks to the pull worker so a
//! server read-ahead request never delays the first frame or requires
//! buffering the entire range. A sink error stops the upstream read.
//!
//! Implementations are used only off the UI thread (the source
//! thread and its pull workers; the link-probe worker for a size
//! probe). `HttpRangeSource` is ureq 3 (blocking, rustls +
//! webpki-roots, no platform-verifier per
//! `docs/notes/2026-12-16-rust-libs-net.md`): one range GET per
//! sub-range of at most the format's `http_chunk_size` (else
//! `relayUpstreamChunkBytes`, 10 MiB — YouTube throttles longer
//! ranges, relay.dart:25-28 of constants), redirects followed by
//! ureq (≤5, Dart HttpClient's default), ~10 s timeouts. Its
//! size probe and 200 handling mirror Dart's `HttpRelayBytes`
//! exactly (relay.dart:147-192): `size()` is a `bytes=0-0` GET
//! accepting 200 (Content-Length) or 206 (Content-Range total);
//! a 200 to a pull at offset 0 yields the whole file sliced to
//! the request, a 200 at any later offset fails the pull
//! (`upstream ignores Range`).

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use starsync_core::constants::RELAY_UPSTREAM_CHUNK_BYTES;

/// Upstream socket timeouts (Dart's HttpClient stages time out at
/// 20 s, relay.dart:132-138; ~10 s here).
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Redirects one range GET follows (Dart HttpClient's default;
/// ureq's own default is 10 — parity wins).
pub const MAX_REDIRECTS: u32 = 5;

/// Probe split video/audio concurrently, keeping the original track order.
/// Only the two-track case needs a second worker.
pub(super) fn probe_tracks<T: Sync, R: Send>(
    tracks: &[T],
    probe: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    if let [video, audio] = tracks {
        std::thread::scope(|scope| {
            let first = scope.spawn(|| probe(video));
            let second = probe(audio);
            vec![first.join().expect("track probe"), second]
        })
    } else {
        tracks.iter().map(probe).collect()
    }
}

/// A range-readable byte source for the relay channel.
pub trait ByteSource: Send + Sync {
    /// Total length in bytes, when known (`None` = cannot tell; the
    /// source then cannot open its `info` and fails in plain words).
    fn len(&self) -> Option<u64>;
    /// Offer each part of the inclusive range in order. The consumer
    /// reads exactly the advertised count into its own buffers or returns
    /// an error, which stops subsequent requests.
    fn with_readers(
        &self,
        start: u64,
        end: u64,
        consume: &mut dyn FnMut(&mut dyn std::io::Read, u64) -> Result<(), String>,
    ) -> Result<(), String>;

    fn stream_range(
        &self,
        start: u64,
        end: u64,
        emit: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        self.with_readers(start, end, &mut |reader, count| forward(reader, count, emit))
    }

    #[cfg(test)]
    fn read_range(&self, start: u64, end: u64) -> Result<Vec<u8>, String> {
        let mut data = Vec::new();
        self.stream_range(start, end, &mut |chunk| {
            data.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(data)
    }
}

fn forward(
    mut reader: impl Read,
    mut count: u64,
    emit: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut buf = vec![0; starsync_core::constants::RELAY_FRAME_BYTES as usize];
    while count > 0 {
        let limit = count.min(buf.len() as u64) as usize;
        let n = reader.read(&mut buf[..limit]).map_err(|_| "media read failed")?;
        if n == 0 {
            return Err("upstream ended early".into());
        }
        emit(&buf[..n])?;
        count -= n as u64;
    }
    Ok(())
}

/// A file on this computer (Dart `FileRelayBytes`, relay.dart:89-101).
pub struct LocalFileSource {
    path: PathBuf,
    // Pin the file advertised to viewers. Opening is deferred to the
    // size probe / first pull, since construction may be on the UI thread.
    #[cfg(any(unix, windows))]
    pinned: std::sync::OnceLock<File>,
}

impl LocalFileSource {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            #[cfg(any(unix, windows))]
            pinned: std::sync::OnceLock::new(),
        }
    }

    #[cfg(any(unix, windows))]
    fn file(&self) -> std::io::Result<&File> {
        if let Some(file) = self.pinned.get() {
            return Ok(file);
        }
        // Don't block opening a named pipe during the size probe.
        if !self.path.metadata()?.is_file() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let file = File::open(&self.path)?;
        // Concurrent first reads must all use the winning handle. Failed
        // opens stay retryable if the source becomes available later.
        Ok(self.pinned.get_or_init(|| file))
    }
}

#[cfg(any(unix, windows))]
struct FileRange<'a> {
    file: &'a File,
    offset: u64,
}

#[cfg(any(unix, windows))]
impl Read for FileRange<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(self.file, buf, self.offset)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(self.file, buf, self.offset)?;
        self.offset += n as u64;
        Ok(n)
    }
}

impl ByteSource for LocalFileSource {
    fn len(&self) -> Option<u64> {
        #[cfg(any(unix, windows))]
        let metadata = self.file().ok()?.metadata();
        #[cfg(not(any(unix, windows)))]
        let metadata = self.path.metadata();
        metadata.ok().map(|m| m.len())
    }

    fn with_readers(
        &self,
        start: u64,
        end: u64,
        consume: &mut dyn FnMut(&mut dyn std::io::Read, u64) -> Result<(), String>,
    ) -> Result<(), String> {
        let count = end.checked_sub(start).and_then(|n| n.checked_add(1)).ok_or("bad range")?;
        #[cfg(any(unix, windows))]
        let mut reader = FileRange {
            file: self.file().map_err(|_| "cannot open media")?,
            offset: start,
        };
        #[cfg(not(any(unix, windows)))]
        let mut reader = {
            use std::io::{Seek, SeekFrom};
            let mut file = File::open(&self.path).map_err(|_| "cannot open media")?;
            file.seek(SeekFrom::Start(start)).map_err(|_| "cannot seek media")?;
            file
        };
        consume(&mut reader, count)
    }
}

/// An HTTP(S) resource with Range support (Dart `HttpRelayBytes`,
/// relay.dart:118-196): a link's stream URL or a file URL, with its
/// headers (auth/cookies — never leave this machine beyond requests
/// to this URL). `chunk_size` bounds each upstream GET (a format's
/// yt-dlp `http_chunk_size`, else [`RELAY_UPSTREAM_CHUNK_BYTES`]).
pub struct HttpRangeSource {
    url: Result<ureq::http::Uri, String>,
    headers: Result<Vec<(ureq::http::HeaderName, ureq::http::HeaderValue)>, String>,
    chunk_size: u64,
    agent: ureq::Agent,
    /// Probed total length: `Once`-filled by [`Self::len`]. The
    /// probe is authoritative (Dart `size()`); no dump-reported
    /// size is trusted here.
    size: Mutex<Option<Option<u64>>>,
}

fn http_agent(redirects: u32) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(HTTP_TIMEOUT))
        .timeout_send_request(Some(HTTP_TIMEOUT))
        .timeout_recv_response(Some(HTTP_TIMEOUT))
        // Time waiting for relay acknowledgements is not an upstream stall.
        .timeout_per_read(Some(HTTP_TIMEOUT))
        .max_redirects(redirects)
        .http_status_as_error(false)
        .user_agent("starsync-rune/0.1")
        .build()
        .new_agent()
}

impl HttpRangeSource {
    /// Probe on the guest preparation worker, before handing the source
    /// to the relay. A failed first len() would otherwise be cached forever.
    pub(crate) fn jellyfin(url: String, cancel: &AtomicBool) -> Self {
        let mut source = Self { agent: http_agent(0), ..Self::new(url, Vec::new()) };
        let mut size = None;
        // A new episode or an abandoned preload drops Pending and cancels
        // this backoff. Never retry credentials, redirects or invalid media.
        'probe: for delay in [0, 1, 3, 15] {
            for _ in 0..delay * 10 {
                if cancel.load(Ordering::Acquire) {
                    break 'probe;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let Ok(response) = source.probe_response() else { continue };
            let status = response.status().as_u16();
            match status {
                408 | 429 | 500..=599 => continue,
                200 | 206 => size = Self::response_len(status, collect_headers(response.headers())),
                _ => {}
            }
            break;
        }
        source.size = Mutex::new(Some(size));
        source
    }

    pub fn new(url: impl Into<String>, headers: Vec<(String, String)>) -> Self {
        Self::with_chunk(url, headers, None)
    }

    /// With an upstream chunk bound (yt-dlp `http_chunk_size`).
    pub fn with_chunk(
        url: impl Into<String>,
        headers: Vec<(String, String)>,
        chunk_size: Option<u64>,
    ) -> Self {
        use ureq::http::{HeaderName, HeaderValue, Uri};
        let url = url.into();
        let url = if url.starts_with("http://") || url.starts_with("https://") {
            Uri::from_str(&url).map_err(|e| format!("bad URL: {e}"))
        } else {
            Err("not an http(s) URL".into())
        };
        let headers = headers.into_iter().filter(|(name, _)| !matches!(
            name.to_ascii_lowercase().as_str(),
            "range" | "host" | "content-length" | "accept-encoding" | "connection"
        )).map(|(name, value)| {
            let parsed = HeaderName::from_str(&name).map_err(|_| format!("bad header {name}"))?;
            let value = HeaderValue::from_str(&value).map_err(|_| format!("bad header {name}"))?;
            Ok((parsed, value))
        }).collect();
        Self {
            url,
            headers,
            chunk_size: chunk_size
                .filter(|n| *n > 0)
                .unwrap_or(RELAY_UPSTREAM_CHUNK_BYTES as u64),
            agent: http_agent(MAX_REDIRECTS),
            size: Mutex::new(None),
        }
    }

    /// Probe the total length (Dart `HttpRelayBytes.size`,
    /// relay.dart:148-161): a `bytes=0-0` GET, the total out of its
    /// `Content-Range` (or `Content-Length` on a 200). Cached.
    /// A text answer is not a media file. `None` when the probe
    /// cannot tell — the serving side then fails its start in
    /// plain words rather than guessing from dump metadata.
    pub(super) fn probe_len(&self, require_ranges: bool) -> Option<u64> {
        let response = self.probe_response().ok()?;
        let status = response.status().as_u16();
        if !matches!(status, 200 | 206) { return None; }
        if require_ranges && status != 206 {
            return None;
        }
        Self::response_len(status, collect_headers(response.headers()))
    }

    fn response_len(status: u16, headers: Vec<(String, String)>) -> Option<u64> {
        let header = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        let content_type = header("content-type").unwrap_or_default();
        let mime = content_type.split(';').next().unwrap_or("").trim();
        if mime.starts_with("text/") {
            return None;
        }
        if let Some(total) = header("content-range").and_then(|v| {
            v.rsplit('/').next().and_then(|t| t.trim().parse::<u64>().ok())
        }) {
            if total > 0 {
                return Some(total);
            }
        }
        if status == 200 {
            if let Some(n) = header("content-length").and_then(|v| v.trim().parse::<u64>().ok()) {
                if n > 0 {
                    return Some(n);
                }
            }
        }
        None
    }

    /// One GET of `range`, response in hand (redirects followed by
    /// ureq). The custom headers ride along except the ones ureq
    /// owns (`Range`/`Accept-Encoding` are set here, the rest are
    /// hop-by-hop or would clash with ureq's own framing).
    fn request(
        &self,
        range: &str,
    ) -> Result<ureq::http::Response<ureq::Body>, String> {
        let mut req = self
            .agent
            .get(self.url.clone()?)
            .header("Range", range)
            // Dart sends Accept-Encoding: identity (relay.dart:137):
            // a gzip body would not be the file's bytes.
            .header("Accept-Encoding", "identity");
        for (name, value) in self.headers.as_ref().map_err(Clone::clone)? {
            req = req.header(name.clone(), value.clone());
        }
        req.call().map_err(|e| match e {
            ureq::Error::Timeout(_) => "upstream timed out".into(),
            _ => "upstream request failed".into(),
        })
    }

    /// Consume only a correctly framed one-byte range probe to return the
    /// connection to the pool. A server ignoring Range can send a whole film.
    fn probe_response(&self) -> Result<ureq::http::Response<ureq::Body>, String> {
        let mut response = self.request("bytes=0-0")?;
        if response.status().as_u16() == 206
            && response.headers().get("content-length").is_some_and(|v| v == "1")
            && !response.headers().contains_key("transfer-encoding")
        {
            let mut byte = [0u8; 1];
            let _ = response.body_mut().as_reader().read_exact(&mut byte);
        }
        Ok(response)
    }
}

fn collect_headers(
    headers: &ureq::http::HeaderMap,
) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_ascii_lowercase(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

impl ByteSource for HttpRangeSource {
    fn len(&self) -> Option<u64> {
        let mut slot = self.size.lock().ok()?;
        if slot.is_none() {
            *slot = Some(self.probe_len(false));
        }
        (*slot).flatten()
    }

    fn with_readers(
        &self,
        start: u64,
        end: u64,
        consume: &mut dyn FnMut(&mut dyn std::io::Read, u64) -> Result<(), String>,
    ) -> Result<(), String> {
        if end < start || end == u64::MAX {
            return Err("bad range".into());
        }
        let mut pos = start;
        while pos <= end {
            let last = pos.saturating_add(self.chunk_size - 1).min(end);
            let mut resp = self.request(&format!("bytes={pos}-{last}"))?;
            let through = match resp.status().as_u16() {
                206 => last,
                200 if pos == 0 => end,
                200 => return Err("upstream ignores Range".into()),
                status => return Err(format!("upstream HTTP {status}")),
            };
            consume(&mut resp.body_mut().as_reader(), through - pos + 1)?;
            pos = through + 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    fn test_file(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("starsync-source-{name}-{}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn local_file_ranges_and_len() {
        let path = test_file("local", b"0123456789abcdef");
        let src = LocalFileSource::new(&path);
        assert_eq!(src.len(), Some(16));
        assert_eq!(src.read_range(0, 0).unwrap(), b"0");
        assert_eq!(src.read_range(2, 5).unwrap(), b"2345");
        assert_eq!(src.read_range(15, 15).unwrap(), b"f");
        assert_eq!(src.read_range(0, 15).unwrap(), b"0123456789abcdef");
        // Past EOF / backwards: plain errors, no panic.
        assert!(src.read_range(14, 99).is_err());
        assert!(src.read_range(5, 4).is_err());
        assert_eq!(LocalFileSource::new("/nonexistent/x.mkv").len(), None);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn local_file_pins_the_probed_media_and_retries_failed_opens() {
        let path = test_file("pin", b"first");
        let src = LocalFileSource::new(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(src.len(), None);
        std::fs::write(&path, b"selected").unwrap();
        assert_eq!(src.len(), Some(8));
        let old = path.with_extension("old");
        std::fs::rename(&path, &old).unwrap();
        std::fs::write(&path, b"different file").unwrap();
        assert_eq!(src.read_range(0, 7).unwrap(), b"selected");
        assert_eq!(src.len(), Some(8));
        drop(src);
        std::fs::remove_file(old).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn local_file_interleaved_pulls_have_independent_offsets() {
        let path = test_file("interleaved", b"0123456789abcdef");
        let src = LocalFileSource::new(&path);
        src.with_readers(2, 5, &mut |reader, _| {
            let mut buf = [0; 2];
            reader.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"23");
            std::thread::scope(|scope| {
                scope.spawn(|| assert_eq!(src.read_range(10, 13).unwrap(), b"abcd"));
            });
            reader.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"45");
            Ok(())
        }).unwrap();
        drop(src);
        std::fs::remove_file(path).unwrap();
    }

    /// A one-shot stub HTTP server: accepts connections until the
    /// test drops it, records each request head on the channel, and
    /// answers via [respond] (request head -> full response bytes).
    struct Stub {
        addr: std::net::SocketAddr,
        requests: mpsc::Receiver<String>,
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    fn stub<F>(respond: F) -> Stub
    where
        F: Fn(&str) -> Vec<u8> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut head = String::new();
                        loop {
                            let mut line = String::new();
                            match reader.read_line(&mut line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let done = line == "\r\n" || line == "\n";
                                    head.push_str(&line);
                                    if done {
                                        break;
                                    }
                                }
                            }
                        }
                        let _ = tx.send(head.clone());
                        let mut response = respond(&head);
                        // One request per connection here: say so, or
                        // ureq pools the socket and races our close
                        // into intermittent connection-reset failures.
                        let lower: Vec<u8> = response.iter().map(|b| b.to_ascii_lowercase()).collect();
                        if !lower.windows(16).any(|w| w == b"connection: close") {
                            if let Some(pos) = response.windows(4).position(|w| w == b"\r\n\r\n") {
                                let mut owned = Vec::with_capacity(response.len() + 19);
                                owned.extend_from_slice(&response[..pos + 2]);
                                owned.extend_from_slice(b"Connection: close\r\n");
                                owned.extend_from_slice(&response[pos + 2..]);
                                response = owned;
                            }
                        }
                        let _ = stream.write_all(&response);
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Stub {
            addr,
            requests: rx,
            stop,
            join: Some(join),
        }
    }

    impl Stub {
        fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.addr)
        }
        fn next_request(&self) -> String {
            self.requests
                .recv_timeout(Duration::from_secs(10))
                .expect("a request reached the stub")
        }
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
        head.lines()
            .find(|l| l.to_ascii_lowercase().starts_with(&format!("{name}:")))
            .map(|l| l.split_once(':').unwrap().1.trim())
    }

    #[test]
    fn bili_split_streams_require_bounded_ranges_and_their_own_headers() {
        let origin = stub(|head| {
            let role = if head.starts_with("GET /video ") { "video" } else { "audio" };
            let (range, body) = match header_value(head, "range") {
                Some("bytes=0-0") => ("0-0", "0"),
                Some("bytes=2-5") => ("2-5", "2345"),
                _ => return b"HTTP/1.1 403 Forbidden\r\n\r\n".to_vec(),
            };
            if header_value(head, "x-stream") != Some(role) {
                return b"HTTP/1.1 403 Forbidden\r\n\r\n".to_vec();
            }
            format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {range}/10\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
        });
        let dump = serde_json::json!({"requested_formats":[
            {"url":origin.url("/video"), "protocol":"http", "http_headers":{"X-Stream":"video"}},
            {"url":origin.url("/audio"), "protocol":"http", "http_headers":{"X-Stream":"audio"}}
        ]});
        let mut media = starsync_core::ResolvedMedia::from_dump(&dump).unwrap();
        let _playback = crate::media::bili::Playback::prepare(&dump, &mut media);
        assert!(media.load.starts_with("edl://") && media.headers.is_empty());
        let streams: Vec<_> = media.load.split(";!new_stream;").collect();
        assert_eq!(streams.len(), 2);
        for part in streams {
            let url = part.rsplit('%').next().unwrap();
            assert!(url.starts_with("http://127.0.0.1:"));
            let mut resp = ureq::get(url).header("Range", "bytes=2-5").call().unwrap();
            assert_eq!(resp.status(), 206);
            assert_eq!(resp.body_mut().read_to_string().unwrap(), "2345");
        }
    }

    #[test]
    fn bili_reuses_socket_and_respects_cdn_chunk_limit() {
        let origin = stub(|head| {
            let range = header_value(head, "range").unwrap();
            let n = match range {
                "bytes=0-0" => 1,
                "bytes=0-1048576" => 1048577,
                _ => panic!("unexpected range {range}"),
            };
            let mut out = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/1048577\r\nContent-Length: {n}\r\n\r\n", n - 1).into_bytes();
            out.resize(out.len() + n, b'x');
            out
        });
        let dump = serde_json::json!({"url":origin.url("/video"),"protocol":"http"});
        let mut media = starsync_core::ResolvedMedia::from_dump(&dump).unwrap();
        let _playback = crate::media::bili::Playback::prepare(&dump, &mut media);
        let url = url::Url::parse(&media.load).unwrap();
        let mut socket = std::net::TcpStream::connect(("127.0.0.1", url.port().unwrap())).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let path = url.path();
        write!(socket, "HEAD {path} HTTP/1.1\r\nHost: localhost\r\n\r\nGET {path} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-\r\nConnection: close\r\n\r\n").unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK"));
        assert!(reply.contains("Connection: keep-alive\r\n\r\nHTTP/1.1 206"));
        assert_eq!(reply.rsplit("\r\n\r\n").next().unwrap().len(), 1048577);
    }

    #[test]
    fn http_206_slicing_sends_range_and_headers() {
        let body = b"0123456789abcdef";
        let stub = stub(move |head| {
            // Answer the asked range like a real origin server.
            let range = header_value(head, "range").unwrap_or("").to_owned();
            let (s, e) = range
                .strip_prefix("bytes=")
                .and_then(|r| r.split_once('-'))
                .map(|(s, e)| (s.parse::<usize>().unwrap(), e.parse::<usize>().unwrap()))
                .unwrap_or((0, body.len() - 1));
            let mut resp = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{e}/{}\r\nContent-Length: {}\r\n\r\n",
                body.len(),
                e - s + 1
            )
            .into_bytes();
            resp.extend_from_slice(&body[s..=e]);
            resp
        });
        let src = HttpRangeSource::new(
            stub.url("/v.mkv"),
            vec![("X-Auth".to_owned(), "tok".to_owned())],
        );
        assert_eq!(src.read_range(2, 5).unwrap(), b"2345");
        let head = stub.next_request();
        assert!(head.starts_with("GET /v.mkv HTTP/1.1"), "{head}");
        assert_eq!(header_value(&head, "range"), Some("bytes=2-5"));
        assert_eq!(header_value(&head, "x-auth"), Some("tok"));
        assert_eq!(header_value(&head, "accept-encoding"), Some("identity"));
        assert_eq!(src.read_range(0, 15).unwrap(), b"0123456789abcdef");
        let _ = stub.next_request();
    }

    #[test]
    fn http_range_probe_releases_connection_for_first_read() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            for offset in [0, 1] {
                let mut lines = BufReader::new(&stream).lines();
                assert!(lines.next().unwrap().unwrap().starts_with("GET /v "));
                for line in lines {
                    if line.unwrap().is_empty() { break; }
                }
                write!(stream, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {offset}-{offset}/2\r\nContent-Length: 1\r\n\r\n{offset}").unwrap();
            }
        });
        let src = HttpRangeSource::new(url, vec![]);
        assert_eq!(src.len(), Some(2));
        assert_eq!(src.read_range(1, 1).unwrap(), b"1");
        server.join().unwrap();
    }

    #[test]
    fn http_200_at_zero_slices_but_mid_resource_fails_like_dart() {
        // Dart HttpRelayBytes.read (relay.dart:169-182): a 200 at
        // offset 0 is the whole file, take what was asked; a 200
        // at any later offset throws 'upstream ignores Range'.
        // The 200 size probe (Content-Length) stays legitimate
        // (relay.dart:155-157).
        let stub = stub(|_head| {
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Type: video/mp4\r\n\r\n0123456789".to_vec()
        });
        let src = HttpRangeSource::new(stub.url("/v.mp4"), vec![]);
        assert_eq!(src.len(), Some(10), "200 + Content-Length is the size probe");
        let _ = stub.next_request();
        assert_eq!(src.read_range(0, 5).unwrap(), b"012345", "200 at 0: whole file sliced");
        let _ = stub.next_request();
        let err = src.read_range(3, 6).unwrap_err();
        assert_eq!(err, "upstream ignores Range", "Dart's exact words");
        let _ = stub.next_request();
        let err = src.read_range(8, 99).unwrap_err();
        assert_eq!(err, "upstream ignores Range");
        let _ = stub.next_request();
    }

    #[test]
    fn jellyfin_probe_stops_on_denial_or_cancellation() {
        let denied = stub(|_| b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_vec());
        let src = HttpRangeSource::jellyfin(denied.url("/stream"), &AtomicBool::new(false));
        assert_eq!(src.len(), None);
        assert!(denied.next_request().contains("bytes=0-0"));
        assert!(denied.requests.try_recv().is_err());

        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let busy = stub(move |_| {
            flag.store(true, Ordering::Release);
            b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n".to_vec()
        });
        let src = HttpRangeSource::jellyfin(busy.url("/stream"), &cancel);
        assert_eq!(src.len(), None);
        assert!(busy.next_request().contains("bytes=0-0"));
        assert!(busy.requests.try_recv().is_err());
    }

    #[test]
    fn http_len_from_content_range_and_text_refused() {
        let range_stub = stub(|_| {
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/9999\r\nContent-Length: 1\r\n\r\nx".to_vec()
        });
        let src = HttpRangeSource::new(range_stub.url("/v"), vec![]);
        assert_eq!(src.len(), Some(9999));
        let _ = range_stub.next_request();

        let text_stub = stub(|_| {
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Type: text/html\r\n\r\nhello".to_vec()
        });
        let src = HttpRangeSource::new(text_stub.url("/page"), vec![]);
        assert_eq!(src.len(), None, "a text page is not a relayable file");
        let _ = text_stub.next_request();
    }

    #[test]
    fn http_redirects_are_followed_and_chunked_bodies_read() {
        let stub = stub(|head| {
            if head.starts_with("GET /old") {
                b"HTTP/1.1 302 Found\r\nLocation: /new/v.mkv\r\nContent-Length: 0\r\n\r\n".to_vec()
            } else {
                // Chunked 206: "ab" + "cdef".
                b"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 0-5/6\r\n\r\n2\r\nab\r\n4\r\ncdef\r\n0\r\n\r\n".to_vec()
            }
        });
        let src = HttpRangeSource::new(stub.url("/old"), vec![]);
        assert_eq!(src.read_range(0, 5).unwrap(), b"abcdef");
        assert!(stub.next_request().starts_with("GET /old"), "first hop");
        let second = stub.next_request();
        assert!(second.starts_with("GET /new/v.mkv"), "redirect target: {second}");
        assert_eq!(header_value(&second, "range"), Some("bytes=0-5"), "range re-sent");
    }

    #[test]
    fn http_errors_are_plain() {
        let stub = stub(|_| b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_vec());
        let src = HttpRangeSource::new(stub.url("/v"), vec![]);
        assert_eq!(src.read_range(0, 0).unwrap_err(), "upstream HTTP 403");
        let _ = stub.next_request();

        // A refused connection is a plain transport error, and a
        // non-http(s) URL never reaches the transport.
        let dead = HttpRangeSource::new("http://127.0.0.1:1/v", vec![]);
        assert!(dead.read_range(0, 0).is_err());
        let ftp = HttpRangeSource::new("ftp://127.0.0.1/v", vec![]);
        assert!(ftp.read_range(0, 0).unwrap_err().contains("not an http(s) URL"));
        // https goes through ureq/rustls like Dart's HttpClient;
        // no local TLS stub exists, so the https path itself is
        // ureq-standard and unverified here (see slice report).
    }
}
