//! Where a relay source reads the current media's bytes from: the
//! `ByteSource` the source channel's pull loop reads ranges from
//! (Dart `RelayBytes`, relay.dart:78-196: `size()` + `read(start,
//! end)` streamed). Our read returns the whole requested range —
//! the source client then frames it in 64 KiB binary frames — so a
//! pull's bytes sit in memory once; the server's pulls are slices
//! (256 KiB, possibly a read-ahead run), which bounds this in
//! practice against the real server.
//!
//! Implementations are used only off the UI thread (the source
//! thread and its pull workers; the link-probe worker for a size
//! probe). `HttpRangeSource` is plain `http://` over a std
//! `TcpStream` (one range GET per sub-range, ≤5 redirects, ~10 s
//! timeouts) — TLS (`https://`) needs the HTTP client a later slice
//! adopts, and fails here in plain words instead of pretending.
//! Dart's `HttpRelayBytes` chunks upstream GETs at
//! `relayUpstreamChunkBytes` (10 MiB, a format's `http_chunk_size`
//! when yt-dlp gives one) because YouTube throttles longer ranges;
//! the same chunking applies here inside one `read_range`.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use starsync_core::constants::RELAY_UPSTREAM_CHUNK_BYTES;

/// Upstream socket timeouts (Dart's HttpClient reads time out at
/// 20 s, relay.dart:132-138; ~10 s here per this slice's brief).
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Redirects one range GET follows (Dart HttpClient's default).
pub const MAX_REDIRECTS: usize = 5;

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

/// An HTTP resource with Range support (Dart `HttpRelayBytes`,
/// relay.dart:118-196): a link's stream URL or a file URL, with its
/// headers (auth/cookies — never leave this machine beyond requests
/// to this URL). `chunk_size` bounds each upstream GET (a format's
/// yt-dlp `http_chunk_size`, else [`RELAY_UPSTREAM_CHUNK_BYTES`]).
pub struct HttpRangeSource {
    url: String,
    headers: Vec<(String, String)>,
    chunk_size: u64,
    /// Probed (or preset) total length: `Once`-filled by [`Self::len`].
    size: Mutex<Option<Option<u64>>>,
}

enum RangeBody {
    /// A 206 answer: exactly the bytes asked for.
    Ranged(Vec<u8>),
    /// A 200 answer: the whole resource (the server ignored Range);
    /// the caller slices its range out of it.
    Full(Vec<u8>),
}

impl HttpRangeSource {
    pub fn new(url: impl Into<String>, headers: Vec<(String, String)>) -> Self {
        Self::with_chunk(url, headers, None, None)
    }

    /// With an upstream chunk bound and/or a known total length
    /// (yt-dlp's `filesize` when it gave one — probing then skipped).
    pub fn with_chunk(
        url: impl Into<String>,
        headers: Vec<(String, String)>,
        chunk_size: Option<u64>,
        known_len: Option<u64>,
    ) -> Self {
        Self {
            url: url.into(),
            headers,
            chunk_size: chunk_size
                .filter(|n| *n > 0)
                .unwrap_or(RELAY_UPSTREAM_CHUNK_BYTES as u64),
            size: Mutex::new(known_len.map(Some)),
        }
    }

    /// Probe the total length (Dart `HttpRelayBytes.size`,
    /// relay.dart:148-161): a `bytes=0-0` GET, the total out of its
    /// `Content-Range` (or `Content-Length` on a 200). Cached.
    fn probe_len(&self) -> Option<u64> {
        let range = format!("bytes=0-0");
        let (_reader, status, headers) = self.open(&range).ok()?;
        let header = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        // A web page (YouTube and co.) only a player can resolve,
        // not a file (relay.dart:153-154).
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

    /// One GET of `range` (following ≤[`MAX_REDIRECTS`] redirects):
    /// the response reader, status and lower-cased headers. The body
    /// is not read yet.
    fn open(
        &self,
        range: &str,
    ) -> Result<(BufReader<TcpStream>, u16, Vec<(String, String)>), String> {
        let mut url = self.url.clone();
        for redirect in 0..=MAX_REDIRECTS {
            let target = parse_http_url(&url)?;
            let mut stream = connect(&target)?;
            let mut request = format!(
                "GET {} HTTP/1.1\r\nHost: {}\r\n",
                target.path, target.host_header
            );
            for (name, value) in &self.headers {
                let lower = name.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "range" | "host" | "content-length" | "accept-encoding" | "connection"
                ) {
                    continue;
                }
                request.push_str(&format!("{name}: {value}\r\n"));
            }
            if !self
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            {
                request.push_str("User-Agent: starsync-rune/0.1\r\n");
            }
            // Dart sends Accept-Encoding: identity (relay.dart:137):
            // a gzip body would not be the file's bytes.
            request.push_str(&format!(
                "Range: {range}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
            ));
            stream
                .write_all(request.as_bytes())
                .map_err(|e| format!("{}: {e}", self.url))?;
            let mut reader = BufReader::new(stream);
            let (status, headers) = read_head(&mut reader)?;
            if !matches!(status, 301 | 302 | 303 | 307 | 308) {
                return Ok((reader, status, headers));
            }
            if redirect == MAX_REDIRECTS {
                return Err(format!("{}: too many redirects", self.url));
            }
            let location = headers
                .iter()
                .find(|(k, _)| k == "location")
                .map(|(_, v)| v.clone())
                .ok_or_else(|| format!("{}: redirect without a location", self.url))?;
            url = resolve_location(&url, &location)?;
        }
        Err(format!("{}: too many redirects", self.url))
    }

    /// One range GET's body for [start]..=[end]: ranged bytes on a
    /// 206, the whole resource on a 200 (any other status fails as
    /// Dart's `UpstreamHttpException`).
    fn get_range(&self, start: u64, end: u64) -> Result<RangeBody, String> {
        let range = format!("bytes={start}-{end}");
        let (mut reader, status, headers) = self.open(&range)?;
        if status != 200 && status != 206 {
            return Err(format!("upstream HTTP {status}"));
        }
        let body = read_body(&mut reader, &headers)?;
        if status == 200 {
            return Ok(RangeBody::Full(body));
        }
        Ok(RangeBody::Ranged(body))
    }
}

impl ByteSource for HttpRangeSource {
    fn len(&self) -> Option<u64> {
        let mut slot = self.size.lock().ok()?;
        if slot.is_none() {
            *slot = Some(self.probe_len());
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
            match self.get_range(pos, last)? {
                RangeBody::Full(body) => {
                    // The whole resource: slice this pull out of it.
                    // (Dart refuses a 200 mid-resource — relay.dart:
                    // 170-173 — slicing is strictly more forgiving
                    // and matches this slice's brief.)
                    let from = usize::try_from(pos).map_err(|_| "range too large".to_owned())?;
                    if from >= body.len() {
                        return Err("upstream ended early".to_owned());
                    }
                    let take = (want - out.len()).min(body.len() - from);
                    out.extend_from_slice(&body[from..from + take]);
                    if out.len() < want {
                        return Err("upstream ended early".to_owned());
                    }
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

#[derive(Debug)]
struct ParsedUrl {
    host: String,
    port: u16,
    host_header: String,
    path: String,
}

/// Splits an `http://` URL (https fails in plain words: no TLS
/// client in this slice). Bare hostnames, ports, IPv6 brackets and
/// user-info are handled; the path keeps its query.
fn parse_http_url(url: &str) -> Result<ParsedUrl, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("{url}: not an http URL"))?;
    match scheme.to_ascii_lowercase().as_str() {
        "http" => {}
        "https" => {
            return Err(format!(
                "{url}: https needs the TLS client (a later slice)"
            ))
        }
        _ => return Err(format!("{url}: not an http URL")),
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_owned()),
        None => (rest, "/".to_owned()),
    };
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port, host_header) = if let Some(v6) = authority.strip_prefix('[') {
        let (inside, after) = v6
            .split_once(']')
            .ok_or_else(|| format!("{url}: bad address"))?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| format!("{url}: bad port"))?,
            None if after.is_empty() => 80,
            _ => return Err(format!("{url}: bad address")),
        };
        (inside.to_owned(), port, format!("[{inside}]:{port}"))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => {
                let port = p.parse::<u16>().unwrap();
                (h.to_owned(), port, format!("{h}:{port}"))
            }
            _ => (authority.to_owned(), 80, authority.to_owned()),
        }
    };
    if host.is_empty() {
        return Err(format!("{url}: no host"));
    }
    Ok(ParsedUrl {
        host,
        port,
        host_header,
        path,
    })
}

/// Resolves a redirect `Location` against the URL that produced it
/// (absolute, scheme-relative, absolute-path and relative shapes).
fn resolve_location(base: &str, location: &str) -> Result<String, String> {
    let location = location.trim();
    if location.contains("://") {
        return Ok(location.to_owned());
    }
    let scheme = base.split_once("://").map(|(s, _)| s).unwrap_or("http");
    if let Some(rest) = location.strip_prefix("//") {
        return Ok(format!("{scheme}://{rest}"));
    }
    let authority_end = base.find("://").map(|i| i + 3).unwrap_or(0);
    let authority = base[authority_end..]
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    if location.starts_with('/') {
        return Ok(format!("{scheme}://{authority}{location}"));
    }
    let base_path = base[authority_end + authority.len()..]
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    let dir = match base_path.rfind('/') {
        Some(i) => &base_path[..=i],
        None => "/",
    };
    Ok(format!("{scheme}://{authority}{dir}{location}"))
}

fn connect(target: &ParsedUrl) -> Result<TcpStream, String> {
    let addrs: Vec<std::net::SocketAddr> = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| format!("{}:{}: {e}", target.host, target.port))?
        .collect();
    let addr = addrs
        .first()
        .ok_or_else(|| format!("{}:{}: no address", target.host, target.port))?;
    let stream = TcpStream::connect_timeout(addr, HTTP_TIMEOUT)
        .map_err(|e| format!("{}:{}: {e}", target.host, target.port))?;
    let _ = stream.set_read_timeout(Some(HTTP_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_TIMEOUT));
    Ok(stream)
}

/// Status line + headers (lower-cased names) of one response.
fn read_head(reader: &mut BufReader<TcpStream>) -> Result<(u16, Vec<(String, String)>), String> {
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("upstream closed without answering".to_owned());
    }
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| format!("bad status line: {}", status_line.trim()))?;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    Ok((status, headers))
}

/// The response body by its framing: chunked, `Content-Length`, or
/// to close (we asked for `Connection: close`).
fn read_body(
    reader: &mut BufReader<TcpStream>,
    headers: &[(String, String)],
) -> Result<Vec<u8>, String> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    let chunked = header("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if chunked {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).map_err(|e| e.to_string())? == 0 {
                return Err("upstream ended inside a chunk".to_owned());
            }
            let size_text = size_line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|_| format!("bad chunk size: {size_text}"))?;
            if size == 0 {
                // Trailers to the blank line.
                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                return Ok(out);
            }
            let start = out.len();
            out.resize(start + size, 0);
            reader
                .read_exact(&mut out[start..])
                .map_err(|e| format!("upstream ended early: {e}"))?;
            let mut crlf = [0u8; 2];
            reader
                .read_exact(&mut crlf)
                .map_err(|e| format!("upstream ended early: {e}"))?;
        }
    }
    if let Some(len) = header("content-length").and_then(|v| v.trim().parse::<usize>().ok()) {
        let mut out = vec![0u8; len];
        reader
            .read_exact(&mut out)
            .map_err(|e| format!("upstream ended early: {e}"))?;
        return Ok(out);
    }
    let mut out = Vec::new();
    reader
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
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

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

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
                        let response = respond(&head);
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
    fn http_200_body_is_sliced_client_side_and_len_probes_total() {
        let stub = stub(|head| {
            if header_value(head, "range") == Some("bytes=0-0") {
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Type: video/mp4\r\n\r\n0123456789".to_vec()
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Type: video/mp4\r\n\r\n0123456789".to_vec()
            }
        });
        let src = HttpRangeSource::new(stub.url("/v.mp4"), vec![]);
        assert_eq!(src.len(), Some(10), "200 + Content-Length is the size probe");
        let _ = stub.next_request();
        assert_eq!(src.read_range(3, 6).unwrap(), b"3456", "200 body sliced");
        let _ = stub.next_request();
        assert!(src.read_range(8, 99).is_err(), "past the resource ends early");
        let _ = stub.next_request();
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
    fn http_errors_are_plain_and_https_is_refused() {
        let stub = stub(|_| b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_vec());
        let src = HttpRangeSource::new(stub.url("/v"), vec![]);
        assert_eq!(src.read_range(0, 0).unwrap_err(), "upstream HTTP 403");
        let _ = stub.next_request();

        let https = HttpRangeSource::new("https://cdn.example/v.mp4", vec![]);
        assert!(https.read_range(0, 0).unwrap_err().contains("TLS"), "https fails plainly");
        assert_eq!(https.len(), None);
    }

    #[test]
    fn url_parsing_and_redirect_resolution() {
        let p = parse_http_url("http://user@[::1]:8080/a/b?x=1").unwrap();
        assert_eq!((p.host.as_str(), p.port, p.path.as_str()), ("::1", 8080, "/a/b?x=1"));
        assert_eq!(p.host_header, "[::1]:8080");
        let p = parse_http_url("http://example.org/v").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("example.org", 80));
        assert!(parse_http_url("ftp://x/v").is_err());
        assert!(parse_http_url("https://x/v").unwrap_err().contains("TLS"));
        assert_eq!(
            resolve_location("http://h:9/a/b?x=1", "c/d").unwrap(),
            "http://h:9/a/c/d"
        );
        assert_eq!(
            resolve_location("http://h:9/a/b", "/abs").unwrap(),
            "http://h:9/abs"
        );
        assert_eq!(
            resolve_location("http://h:9/a/b", "//other/x").unwrap(),
            "http://other/x"
        );
        assert_eq!(
            resolve_location("http://h:9/a/b", "https://z/y").unwrap(),
            "https://z/y"
        );
    }
}
