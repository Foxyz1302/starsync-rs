//! Where a relay source reads the current media's bytes from: the
//! `ByteSource` the source channel's pull loop reads ranges from
//! (Dart `RelayBytes`, relay.dart:78-196: `size()` + `read(start,
//! end)` streamed). Our read returns the whole requested range —
//! the source client then frames it in 64 KiB binary frames — so a
//! pull's bytes sit in memory once; the server's pulls are slices
//! (256 KiB, possibly a read-ahead run), which bounds this in
//! practice against the real server. **Accepted divergence**: a
//! cancel landing mid-fetch waits for that fetch to finish (the
//! trait has no cancel signal) — wire frames are identical once
//! serving resumes; only upstream bandwidth is wasted.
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
use std::io::{Read, Seek, SeekFrom};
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

/// A range-readable byte source for the relay channel.
pub trait ByteSource: Send + Sync {
    /// Total length in bytes, when known (`None` = cannot tell; the
    /// source then cannot open its `info` and fails in plain words).
    fn len(&self) -> Option<u64>;
    /// Bytes [start]..=[end_inclusive], in order. `Err` is plain
    /// words for the pull's `fail` frame.
    fn read_range(&self, start: u64, end_inclusive: u64) -> Result<Vec<u8>, String>;
}

/// A file on this computer (Dart `FileRelayBytes`, relay.dart:89-101).
pub struct LocalFileSource {
    path: PathBuf,
}

impl LocalFileSource {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }
}

impl ByteSource for LocalFileSource {
    fn len(&self) -> Option<u64> {
        std::fs::metadata(&self.path).ok().map(|m| m.len())
    }

    fn read_range(&self, start: u64, end_inclusive: u64) -> Result<Vec<u8>, String> {
        if end_inclusive < start {
            return Err(format!("bad range {start}..={end_inclusive}"));
        }
        let want = usize::try_from(end_inclusive - start + 1)
            .map_err(|_| "range too large".to_owned())?;
        let mut file = File::open(&self.path)
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        file.seek(SeekFrom::Start(start))
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        let mut out = vec![0u8; want];
        let mut got = 0usize;
        while got < want {
            match file.read(&mut out[got..]) {
                Ok(0) => {
                    return Err(format!(
                        "{}: ended early at {got} of {want} bytes",
                        self.path.display()
                    ))
                }
                Ok(n) => got += n,
                Err(e) => return Err(format!("{}: {e}", self.path.display())),
            }
        }
        Ok(out)
    }
}

/// An HTTP(S) resource with Range support (Dart `HttpRelayBytes`,
/// relay.dart:118-196): a link's stream URL or a file URL, with its
/// headers (auth/cookies — never leave this machine beyond requests
/// to this URL). `chunk_size` bounds each upstream GET (a format's
/// yt-dlp `http_chunk_size`, else [`RELAY_UPSTREAM_CHUNK_BYTES`]).
pub struct HttpRangeSource {
    url: String,
    headers: Vec<(String, String)>,
    chunk_size: u64,
    agent: ureq::Agent,
    /// Probed total length: `Once`-filled by [`Self::len`]. The
    /// probe is authoritative (Dart `size()`); no dump-reported
    /// size is trusted here.
    size: Mutex<Option<Option<u64>>>,
}

enum RangeBody {
    /// A 206 answer: exactly the bytes asked for.
    Ranged(Vec<u8>),
    /// A 200 answer: the whole resource (the server ignored Range);
    /// Dart accepts it only at offset 0 (relay.dart:169-182).
    Full(Vec<u8>),
}

fn http_agent(redirects: u32) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(HTTP_TIMEOUT))
        .timeout_send_request(Some(HTTP_TIMEOUT))
        .timeout_recv_response(Some(HTTP_TIMEOUT))
        .timeout_recv_body(Some(HTTP_TIMEOUT))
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
            let Ok(response) = source.request("bytes=0-0") else { continue };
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
        Self {
            url: url.into(),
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
        let (status, headers) = self.open_head("bytes=0-0").ok()?;
        if require_ranges && status != 206 {
            return None;
        }
        Self::response_len(status, headers)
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
        if !(self.url.starts_with("http://") || self.url.starts_with("https://")) {
            return Err(format!("{}: not an http(s) URL", self.url));
        }
        ureq::http::Uri::from_str(&self.url)
            .map_err(|e| format!("{}: bad URL: {e}", self.url))?;
        let mut req = self
            .agent
            .get(&self.url)
            .header("Range", range)
            // Dart sends Accept-Encoding: identity (relay.dart:137):
            // a gzip body would not be the file's bytes.
            .header("Accept-Encoding", "identity");
        for (name, value) in &self.headers {
            let lower = name.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "range" | "host" | "content-length" | "accept-encoding" | "connection"
            ) {
                continue;
            }
            if ureq::http::HeaderName::from_str(name).is_err()
                || ureq::http::HeaderValue::from_str(value).is_err()
            {
                return Err(format!("bad header {name}"));
            }
            req = req.header(name.as_str(), value.as_str());
        }
        req.call().map_err(|e| match e {
            ureq::Error::Timeout(_) => format!("{}: upstream timed out", self.url),
            other => format!("{}: {other}", self.url),
        })
    }

    /// Status + lower-cased headers of one range GET (body unread).
    fn open_head(&self, range: &str) -> Result<(u16, Vec<(String, String)>), String> {
        let resp = self.request(range)?;
        if resp.status().as_u16() != 200 && resp.status().as_u16() != 206 {
            return Err(format!("upstream HTTP {}", resp.status().as_u16()));
        }
        Ok((resp.status().as_u16(), collect_headers(resp.headers())))
    }

    /// One range GET's body for [start]..=[end]: ranged bytes on a
    /// 206, the requested prefix on a 200 (any other status fails as
    /// Dart's `UpstreamHttpException`, relay.dart:139-143).
    fn get_range(&self, start: u64, end: u64, want: usize) -> Result<RangeBody, String> {
        let range = format!("bytes={start}-{end}");
        let mut resp = self.request(&range)?;
        let status = resp.status().as_u16();
        if status != 200 && status != 206 {
            return Err(format!("upstream HTTP {status}"));
        }
        // Never buffer a whole movie when an origin ignores Range.
        if status == 200 && start != 0 {
            return Err("upstream ignores Range".to_owned());
        }
        let limit = if status == 200 { want as u64 } else { end - start + 1 };
        let mut body = Vec::new();
        resp.body_mut()
            .as_reader()
            .take(limit)
            .read_to_end(&mut body)
            .map_err(|e| format!("upstream ended early: {e}"))?;
        if status == 200 {
            return Ok(RangeBody::Full(body));
        }
        Ok(RangeBody::Ranged(body))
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

    fn read_range(&self, start: u64, end_inclusive: u64) -> Result<Vec<u8>, String> {
        if end_inclusive < start {
            return Err(format!("bad range {start}..={end_inclusive}"));
        }
        let want = (end_inclusive - start + 1) as usize;
        let mut out: Vec<u8> = Vec::new();
        let mut pos = start;
        while pos <= end_inclusive {
            let last = (pos + self.chunk_size - 1).min(end_inclusive);
            match self.get_range(pos, last, want)? {
                RangeBody::Full(body) => {
                    // Dart (relay.dart:169-182): a 200 is the whole
                    // file from 0 — take what was asked in this one
                    // answer; at any later offset the upstream is
                    // ignoring Range and the pull fails.
                    if body.len() < want {
                        return Err("upstream ended early".to_owned());
                    }
                    out.extend_from_slice(&body[..want]);
                    return Ok(out);
                }
                RangeBody::Ranged(mut bytes) => {
                    let need = (last - pos + 1) as usize;
                    if bytes.len() > need {
                        bytes.truncate(need);
                    }
                    if bytes.len() < need {
                        return Err("upstream ended early".to_owned());
                    }
                    out.extend_from_slice(&bytes);
                    pos = last + 1;
                }
            }
        }
        Ok(out)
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
