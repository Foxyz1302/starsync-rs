//! Some Bili CDNs reject the open-ended GET that mpv issues when probing.
//! Keep signed URLs and per-stream headers behind a per-playback loopback URL.
use crate::media::source::{ByteSource, HttpRangeSource};
use serde_json::Value;
use starsync_core::yt_dlp::{YtDlpFormat, mpv_edl};
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

pub(super) struct Reader {
    addr: SocketAddr,
    stopped: Arc<AtomicBool>,
}
impl Drop for Reader {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        // Wake accept without waiting for an upstream request on the UI thread.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(5));
    }
}

struct Stream {
    path: String,
    source: HttpRangeSource,
    len: u64,
}

pub(super) fn open(dump: &Value) -> Option<(String, Reader)> {
    let picked = dump["requested_formats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(dump));
    if !(1..=2).contains(&picked.len()) {
        return None;
    }
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).ok()?;
    let key = u128::from_le_bytes(bytes);
    let sources = crate::media::source::probe_tracks(picked, |format| {
        let f = YtDlpFormat::of(format.as_object()?);
        if !matches!(f.protocol.as_str(), "" | "http" | "https")
            || !matches!(url::Url::parse(&f.url).ok()?.scheme(), "http" | "https")
        {
            return None;
        }
        let chunk = f.chunk_size.map(|n| (n as u64).min(10 * 1024 * 1024));
        let source = HttpRangeSource::with_chunk(f.url, f.headers, chunk);
        let len = source.probe_len(true)?;
        Some((source, len))
    });
    let mut streams = Vec::new();
    for (i, entry) in sources.into_iter().enumerate() {
        let (source, len) = entry?;
        streams.push(Stream {
            path: format!("/{key:032x}/{i}.mp4"),
            source,
            len,
        });
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
    let addr = listener.local_addr().ok()?;
    let urls: Vec<_> = streams
        .iter()
        .map(|s| format!("http://{addr}{}", s.path))
        .collect();
    let load = if urls.len() == 1 {
        urls[0].clone()
    } else {
        mpv_edl(&urls)
    };
    let stopped = Arc::new(AtomicBool::new(false));
    let reader = Reader {
        addr,
        stopped: stopped.clone(),
    };
    std::thread::Builder::new()
        .name("bili-reader".into())
        .spawn(move || {
            let streams = Arc::new(streams);
            let workers = Arc::new(AtomicUsize::new(0));
            for socket in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let Ok(socket) = socket else { break };
                if workers.load(Ordering::Relaxed) >= 8 {
                    continue;
                }
                let (streams, stop, count) = (streams.clone(), stopped.clone(), workers.clone());
                workers.fetch_add(1, Ordering::Relaxed);
                if std::thread::Builder::new()
                    .name("bili-range".into())
                    .spawn(move || {
                        let _ = serve(socket, &streams, &stop);
                        count.fetch_sub(1, Ordering::Relaxed);
                    })
                    .is_err()
                {
                    workers.fetch_sub(1, Ordering::Relaxed);
                }
            }
        })
        .ok()?;
    Some((load, reader))
}

fn bounds(value: &str, len: u64) -> Option<(u64, u64)> {
    let (left, right) = value.strip_prefix("bytes=")?.split_once('-')?;
    let last = len.checked_sub(1)?;
    if left.is_empty() {
        let count = right.parse::<u64>().ok()?;
        return (count > 0).then_some((len.saturating_sub(count), last));
    }
    let start = left.parse().ok()?;
    let end = if right.is_empty() {
        last
    } else {
        right.parse::<u64>().ok()?.min(last)
    };
    (start <= end).then_some((start, end))
}

fn serve(mut socket: TcpStream, streams: &[Stream], stop: &AtomicBool) -> io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    socket.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = [0; 16384];
    let mut used = 0;
    loop {
        let n = socket.read(&mut buf[used..])?;
        if n == 0 || stop.load(Ordering::Acquire) {
            return Ok(());
        }
        used += n;
        if buf[..used].windows(4).any(|s| s == b"\r\n\r\n") {
            break;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    if !matches!(req.parse(&buf[..used]), Ok(httparse::Status::Complete(_)))
        || !matches!(req.method, Some("GET" | "HEAD"))
    {
        return Ok(());
    }
    let Some(stream) = streams.iter().find(|s| Some(s.path.as_str()) == req.path) else {
        return socket.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n");
    };
    let len = stream.len;
    let (mut start, end) = if let Some(range) = req
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("Range"))
    {
        let Some((start, end)) = std::str::from_utf8(range.value)
            .ok()
            .and_then(|v| bounds(v, len))
        else {
            return write!(
                socket,
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nConnection: close\r\n\r\n"
            );
        };
        write!(
            socket,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{len}\r\n"
        )?;
        (start, end)
    } else {
        socket.write_all(b"HTTP/1.1 200 OK\r\n")?;
        (0, len - 1)
    };
    write!(
        socket,
        "Content-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
        end - start + 1
    )?;
    if req.method == Some("HEAD") {
        return Ok(());
    }
    while start <= end && !stop.load(Ordering::Acquire) {
        let last = start.saturating_add(1024 * 1024 - 1).min(end);
        stream.source.stream_range(start, last, &mut |chunk| {
            if stop.load(Ordering::Acquire) {
                return Err("stopped".into());
            }
            socket.write_all(chunk).map_err(|_| "player closed".into())
        }).map_err(|_| io::Error::other("stream unavailable"))?;
        start = last + 1;
    }
    Ok(())
}

#[test]
fn seek_ranges() {
    assert_eq!(bounds("bytes=7-", 10), Some((7, 9)));
    assert_eq!(bounds("bytes=-3", 10), Some((7, 9)));
    assert_eq!(bounds("bytes=1-90", 10), Some((1, 9)));
    for bad in ["bytes=10-", "bytes=3-1", "bytes=0-1,3-4", "bytes=-0"] {
        assert_eq!(bounds(bad, 10), None);
    }
}
