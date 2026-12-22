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
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, TrySendError, sync_channel},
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
            let mut workers = Vec::new();
            for socket in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let Ok(socket) = socket else { break };
                dispatch(&mut workers, socket, &streams, &stopped);
            }
        })
        .ok()?;
    Some((load, reader))
}

/// Grow only when all existing workers are busy. A rendezvous channel
/// has no backlog, so a seek never queues behind an old network read.
/// Closing the listener drops all senders and wakes idle workers.
fn dispatch(
    workers: &mut Vec<SyncSender<TcpStream>>,
    mut socket: TcpStream,
    streams: &Arc<Vec<Stream>>,
    stopped: &Arc<AtomicBool>,
) {
    let mut i = 0;
    while i < workers.len() {
        match workers[i].try_send(socket) {
            Ok(()) => return,
            Err(TrySendError::Full(returned)) => {
                socket = returned;
                i += 1;
            }
            Err(TrySendError::Disconnected(returned)) => {
                socket = returned;
                workers.swap_remove(i);
            }
        }
    }
    if workers.len() >= 8 {
        return;
    }
    let (tx, rx) = sync_channel(0);
    let streams = streams.clone();
    let stop = stopped.clone();
    if std::thread::Builder::new()
        .name("bili-range".into())
        .spawn(move || {
            for socket in std::iter::once(socket).chain(rx) {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let _ = serve(socket, &streams, &stop);
            }
        })
        .is_ok()
    {
        workers.push(tx);
    }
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
    let mut used: usize = 0;
    // A bounded number of bodyless requests can share one socket and worker.
    // Keep bytes following the head for pipelined requests.
    for turn in 0..64 {
        let mut scan = 0;
        while !buf[scan..used].windows(4).any(|w| w == b"\r\n\r\n") {
            scan = used.saturating_sub(3);
            let n = socket.read(&mut buf[used..])?;
            if n == 0 { return Ok(()); }
            used += n;
        }
        if stop.load(Ordering::Acquire) { return Ok(()); }
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut headers);
        let Ok(httparse::Status::Complete(consumed)) = req.parse(&buf[..used]) else {
            return Ok(());
        };
        if !matches!(req.method, Some("GET" | "HEAD")) { return Ok(()); }
        let keep = turn < 63 && req.version == Some(1) && !req.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("Transfer-Encoding")
                || h.name.eq_ignore_ascii_case("Content-Length") && h.value != b"0"
                || h.name.eq_ignore_ascii_case("Connection")
                    && h.value.split(|&b| b == b',').any(|v| v.trim_ascii().eq_ignore_ascii_case(b"close"))
        });
        if !reply(&mut socket, streams, stop, &req, keep)? || !keep {
            return Ok(());
        }
        buf.copy_within(consumed..used, 0);
        used -= consumed;
    }
    Ok(())
}

fn reply(
    socket: &mut TcpStream,
    streams: &[Stream],
    stop: &AtomicBool,
    req: &httparse::Request<'_, '_>,
    keep: bool,
) -> io::Result<bool> {
    let Some(stream) = streams.iter().find(|s| Some(s.path.as_str()) == req.path) else {
        socket.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n")?;
        return Ok(false);
    };
    let len = stream.len;
    let (start, end) = if let Some(range) = req
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("Range"))
    {
        let Some((start, end)) = std::str::from_utf8(range.value)
            .ok()
            .and_then(|v| bounds(v, len))
        else {
            write!(
                socket,
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nConnection: close\r\n\r\n"
            )?;
            return Ok(false);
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
        "Content-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: {}\r\n\r\n",
        end - start + 1, if keep { "keep-alive" } else { "close" }
    )?;
    if req.method != Some("HEAD") && !stop.load(Ordering::Acquire) {
        // HttpRangeSource already splits at the configured CDN limit.
        stream.source.stream_range(start, end, &mut |chunk| {
            if stop.load(Ordering::Acquire) {
                return Err("stopped".into());
            }
            socket.write_all(chunk).map_err(|_| "player closed".into())
        }).map_err(|_| io::Error::other("stream unavailable"))?;
    }
    Ok(true)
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

#[test]
fn range_workers_reuse_threads_and_release_on_shutdown() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let streams = Arc::new(Vec::new());
    let stopped = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for _ in 0..16 {
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        client.write_all(b"HEAD /missing HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
        dispatch(&mut workers, listener.accept().unwrap().0, &streams, &stopped);
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 404"));
    }
    assert!(workers.len() <= 8);
    drop(workers);
    let start = std::time::Instant::now();
    while Arc::strong_count(&streams) > 1 {
        assert!(start.elapsed() < Duration::from_secs(3), "idle workers retained stream URLs");
        std::thread::yield_now();
    }
}
