//! A protocol-17 Jellyfin source is one seekable file. Prepare it
//! independently of local playback, only for a claimed item with guests.
use crate::media::relay_source::{ServeSpec, ServeTrack, TrackSource};
use crate::media::source::{ByteSource, HttpRangeSource, LocalFileSource};
use crate::platform::paths;
use crate::sync::session_sink::JellyfinPlayback;
use mpv_session::ExternalSubtitle;
use rune::Waker;
use starsync_core::{JellyfinRef, MediaSource, StreamType};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use tempfile::TempDir;

pub(crate) enum Resolution {
    Waiting,
    Ready(Input),
    Unavailable,
}

#[derive(Clone)]
pub(crate) struct Input {
    url: String,
    tracks: Vec<(ExternalSubtitle, bool)>,
    embedded: Vec<String>,
}

impl Input {
    pub fn new(url: &str, source: &MediaSource, tracks: &[ExternalSubtitle]) -> Self {
        Self {
            url: url.into(),
            tracks: tracks
                .iter()
                .map(|t| {
                    let forced = source
                        .media_streams
                        .iter()
                        .any(|s| s.index == t.index && s.is_forced);
                    (t.clone(), forced)
                })
                .collect(),
            embedded: source
                .media_streams
                .iter()
                .filter(|s| s.stream_type == StreamType::Subtitle && !s.is_external)
                .map(|s| s.codec.clone().unwrap_or_default())
                .collect(),
        }
    }
}

struct GuestBytes {
    // Keep the directory alive through the last outstanding range pull.
    source: Box<dyn ByteSource>,
    _lease: Option<File>,
    _dir: Option<TempDir>,
}

impl ByteSource for GuestBytes {
    fn len(&self) -> Option<u64> {
        self.source.len()
    }
    fn with_readers(
        &self,
        start: u64,
        end: u64,
        consume: &mut dyn FnMut(&mut dyn std::io::Read, u64) -> Result<(), String>,
    ) -> Result<(), String> {
        // Generic HTTP errors may include the signed URL.
        self.source
            .with_readers(start, end, consume)
            .map_err(|_| "cannot read Jellyfin range".into())
    }
}

pub(crate) struct Pending {
    warm_input: Option<Input>,
    spec: Option<ServeSpec>,
    item: JellyfinRef,
    link: Option<String>,
    cancel: Arc<AtomicBool>,
    result: Option<mpsc::Receiver<(GuestBytes, bool)>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl Pending {
    pub fn new(spec: ServeSpec, item: JellyfinRef, link: Option<String>) -> Self {
        Self {
            warm_input: None,
            spec: Some(spec),
            item,
            link,
            cancel: Arc::default(),
            result: None,
        }
    }

    pub fn warm(spec: ServeSpec, item: JellyfinRef, input: Input) -> Self {
        let mut pending = Self::new(spec, item, None);
        pending.warm_input = Some(input);
        pending
    }

    pub fn poll(
        &mut self,
        playback: Option<&JellyfinPlayback>,
        wake: &Waker,
        include_subtitles: bool,
    ) -> Result<Option<(ServeSpec, bool)>, ()> {
        if self.result.is_none() {
            let resolution = self
                .warm_input
                .take()
                .map(Resolution::Ready)
                .or_else(|| playback.map(|p| p.guest_input(&self.item)));
            let mut input = match resolution {
                Some(Resolution::Waiting) => return Ok(None),
                Some(Resolution::Ready(input)) => input,
                _ => Input {
                    url: self.link.take().ok_or(())?,
                    tracks: vec![],
                    embedded: vec![],
                },
            };
            if !include_subtitles {
                input.tracks.clear();
            }
            let (tx, rx) = mpsc::channel();
            let cancel = self.cancel.clone();
            let wake = wake.clone();
            std::thread::Builder::new()
                .name("jellyfin-guest".into())
                .spawn(move || {
                    let cache = paths::cache_dir(paths::current(), paths::env());
                    let output = prepare(input, &cache, &cancel);
                    if tx.send(output).is_ok() {
                        wake();
                    }
                })
                .map_err(|_| ())?;
            self.result = Some(rx);
        }
        let (bytes, incomplete) = match self.result.as_ref().unwrap().try_recv() {
            Ok(data) => data,
            Err(mpsc::TryRecvError::Empty) => return Ok(None),
            Err(_) => return Err(()),
        };
        let mut spec = self.spec.take().ok_or(())?;
        let source: Arc<dyn ByteSource> = Arc::new(bytes);
        spec.tracks.push(ServeTrack {
            kind: String::new(),
            source: TrackSource::Bytes(source),
        });
        Ok(Some((spec, incomplete)))
    }
}

fn prepare(input: Input, cache: &Path, cancel: &AtomicBool) -> (GuestBytes, bool) {
    if !input.tracks.is_empty() {
        if let Some(output) = mux(&input, cache, cancel) {
            return output;
        }
    }
    (
        GuestBytes {
            source: Box::new(HttpRangeSource::jellyfin(input.url, cancel)),
            _lease: None,
            _dir: None,
        },
        !input.tracks.is_empty(),
    )
}

fn download(
    agent: &ureq::Agent,
    url: &str,
    path: &Path,
    limit: u64,
    cancel: &AtomicBool,
) -> Option<u64> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let mut response = agent
        .get(url)
        .header("Accept-Encoding", "identity")
        .call()
        .ok()?;
    if response.status().as_u16() != 200 {
        return None;
    }
    let size = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if size.is_some_and(|s| s > limit) {
        return None;
    }
    let mut reader = response.body_mut().as_reader();
    let mut out = File::create(path).ok()?;
    let mut buffer = [0; 65536];
    let mut written = 0;
    loop {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let n = reader.read(&mut buffer).ok()?;
        if n == 0 {
            break;
        }
        written += n as u64;
        if written > limit {
            return None;
        }
        out.write_all(&buffer[..n]).ok()?;
    }
    (written > 0 && size.is_none_or(|s| s == written)).then_some(written)
}

// A crash bypasses TempDir::drop. Only reclaim our marked directories,
// and only when no preparation or outstanding pull still holds the lock.
fn cleanup_abandoned(cache: &Path) {
    let Ok(entries) = fs::read_dir(cache) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir())
            || !entry.file_name().to_string_lossy().starts_with("guest-")
        {
            continue;
        }
        let path = entry.path();
        let Ok(lease) = File::options()
            .read(true)
            .write(true)
            .open(path.join(".starsync-relay-lock"))
        else {
            continue;
        };
        if fs2::FileExt::try_lock_exclusive(&lease).is_ok() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn acquire(dir: &Path) -> Option<File> {
    let lease = File::create_new(dir.join(".starsync-relay-lock")).ok()?;
    fs2::FileExt::try_lock_exclusive(&lease).ok()?;
    Some(lease)
}

const FORMATS: &str = "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,avi,mpeg,mpegts,flv,asf,ogg";

// Jellyfin metadata can describe a different version than the delivered file.
// Probe the same local input and stream order as the muxer when available.
fn subtitle_codecs(path: &Path, cancel: &AtomicBool) -> Option<Vec<String>> {
    let report = path.with_extension("json");
    let mut child = Command::new(which::which("ffprobe").ok()?)
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            FORMATS,
            "-select_streams",
            "s",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "json",
            "-i",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(File::create(&report).ok()?)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None)
                if !cancel.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(20) =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let data: serde_json::Value =
        serde_json::from_reader(File::open(report).ok()?.take(1 << 20)).ok()?;
    Some(
        data["streams"]
            .as_array()?
            .iter()
            .map(|stream| stream["codec_name"].as_str().unwrap_or_default().to_owned())
            .collect(),
    )
}

/// Reserve the full per-track allowance for every simultaneous download.
/// Join in input order so a fast response cannot change subtitle indices.
fn download_subtitles(
    input: &Input,
    root: &Path,
    agent: &ureq::Agent,
    mut remaining: u64,
    cancel: &AtomicBool,
) -> Vec<(usize, &'static str)> {
    const PER_TRACK: u64 = 32 << 20;
    let mut candidates = input.tracks.iter().take(32).enumerate().filter_map(|(i, (track, _))| {
        let format = match track.url.split('?').next()?.rsplit('.').next()? {
            "srt" => "srt",
            "ass" => "ass",
            "vtt" => "webvtt",
            "sup" => "sup",
            _ => return None,
        };
        Some((i, format))
    });
    let mut ready = Vec::new();
    while remaining > 0 && !cancel.load(Ordering::Acquire) {
        let width = (remaining / PER_TRACK).clamp(1, 4) as usize;
        let batch: Vec<_> = candidates.by_ref().take(width).collect();
        if batch.is_empty() { break; }
        let allowance = remaining.min(PER_TRACK);
        let fetch = |i: usize| {
            let path = root.join(format!("sub-{i}"));
            let size = download(agent, &input.tracks[i].0.url, &path, allowance, cancel);
            if size.is_none() {
                let _ = fs::remove_file(path);
            }
            size
        };
        std::thread::scope(|scope| {
            let mut jobs = Vec::new();
            for &(i, _) in &batch[1..] {
                let fetch = &fetch;
                jobs.push(std::thread::Builder::new().name("guest-subtitle".into())
                    .spawn_scoped(scope, move || fetch(i)).ok());
            }
            let first = fetch(batch[0].0);
            let rest = jobs.into_iter().zip(&batch[1..]).map(|(job, &(i, _))| {
                match job {
                    Some(handle) => handle.join().ok().flatten(),
                    None => fetch(i),
                }
            });
            for (&track, size) in batch.iter().zip(std::iter::once(first).chain(rest)) {
                if let Some(n) = size {
                    remaining -= n;
                    ready.push(track);
                }
            }
        });
    }
    ready
}

fn mux(input: &Input, cache: &Path, cancel: &AtomicBool) -> Option<(GuestBytes, bool)> {
    let exe = which::which("ffmpeg").ok()?;
    fs::create_dir_all(cache).ok()?;
    cleanup_abandoned(cache);
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder.prefix("guest-").tempdir_in(cache).ok()?;
    let root = dir.path();
    let lease = acquire(root)?;
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(20)))
        .build()
        .new_agent();
    let mut cmd = Command::new(exe);
    // Only local inputs. Never give FFmpeg URLs, account data or headers.
    let original = root.join("original");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            FORMATS,
            "-i",
        ])
        .arg(&original);
    let limit = fs2::available_space(root).ok()?.saturating_sub(512 << 20) / 3;
    let mut tracks = vec![];
    for (i, format) in download_subtitles(input, root, &agent, limit.min(128 << 20), cancel) {
        let (track, forced) = &input.tracks[i];
        cmd.args(["-protocol_whitelist", "file", "-f", format, "-i"])
            .arg(root.join(format!("sub-{i}")));
        tracks.push((track, *forced, format));
    }
    if tracks.is_empty() {
        return None;
    }
    let size = download(&agent, &input.url, &original, limit, cancel)?;
    if fs2::available_space(root).ok()? < size + (512 << 20) {
        return None;
    }
    cmd.args([
        "-map", "0:v", "-map", "0:a?", "-map", "0:s?", "-map", "0:t?", "-c", "copy",
    ]);
    let probed = subtitle_codecs(&original, cancel);
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let embedded = probed.as_ref().unwrap_or(&input.embedded);
    for (idx, codec) in embedded.iter().enumerate() {
        if matches!(
            codec.to_ascii_lowercase().as_str(),
            "mov_text" | "tx3g" | "webvtt"
        ) {
            cmd.arg(format!("-c:s:{idx}")).arg("srt");
        }
    }
    for (i, (track, forced, format)) in tracks.iter().enumerate() {
        let idx = embedded.len() + i;
        cmd.arg("-map")
            .arg(format!("{}:s:0", i + 1))
            .arg(format!("-metadata:s:s:{idx}"))
            .arg(format!("title={}", track.title))
            .arg(format!("-metadata:s:s:{idx}"))
            .arg(format!("language={}", track.language))
            .arg(format!("-disposition:s:{idx}"))
            .arg(if *forced { "forced" } else { "0" });
        if *format == "webvtt" {
            cmd.arg(format!("-c:s:{idx}")).arg("srt");
        }
    }
    let output = root.join("guest.mkv");
    let mut child = cmd.arg(&output).spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None)
                if !cancel.load(Ordering::Acquire)
                    && start.elapsed() < Duration::from_secs(600)
                    && fs2::available_space(root).unwrap_or(0) > (512 << 20) =>
            {
                std::thread::sleep(Duration::from_millis(100))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let _ = fs::remove_file(original);
    let source = LocalFileSource::new(output);
    if source.len()? == 0 {
        return None;
    }
    Some((
        GuestBytes {
            source: Box::new(source),
            _lease: Some(lease),
            _dir: Some(dir),
        },
        tracks.len() != input.tracks.len(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn cleanup_only_reclaims_abandoned_guest_media() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let active = root.join("guest-active");
        let other = root.join("guest-private");
        fs::create_dir(&active).unwrap();
        fs::create_dir(&other).unwrap();
        let handle = acquire(&active).unwrap();
        cleanup_abandoned(root);
        assert!(active.exists() && other.exists());
        drop(handle);
        cleanup_abandoned(root);
        assert!(!active.exists() && other.exists());
    }

    #[test]
    fn subtitle_requests_overlap_and_keep_input_order_on_partial_failure() {
        let dir = tempfile::tempdir().unwrap();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let mut input = Input { url: String::new(), tracks: vec![], embedded: vec![] };
        for name in ["a.srt", "b.ass", "c.vtt"] {
            input.tracks.push((ExternalSubtitle {
                index: 0, url: format!("{base}/{name}"), title: name.into(), language: "en".into(),
            }, false));
        }
        let worker = std::thread::spawn(move || {
            // No response until all three requests have arrived.
            let mut requests = Vec::new();
            for _ in 0..3 {
                let (socket, _) = server.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&socket).read_line(&mut line).unwrap();
                requests.push((line, socket));
            }
            requests.sort_by(|a, b| b.0.cmp(&a.0));
            for (line, mut socket) in requests {
                let status = if line.contains("b.ass") { "404 Missing" } else { "200 OK" };
                write!(socket, "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok").unwrap();
            }
        });
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(3))).build().new_agent();
        let got = download_subtitles(&input, dir.path(), &agent, 128 << 20, &AtomicBool::new(false));
        worker.join().unwrap();
        assert_eq!(got, [(0, "srt"), (2, "webvtt")]);
        assert!(!dir.path().join("sub-1").exists());
    }

    #[test]
    fn cancellation_and_failed_mux_fall_back_without_leaking_urls() {
        let cache = tempfile::tempdir().unwrap();
        let input = Input {
            url: "invalid://example.test/?api_key=private".into(),
            embedded: vec![],
            tracks: vec![(
                ExternalSubtitle {
                    index: 1,
                    url: "https://example.test/sub.srt".into(),
                    title: "Test".into(),
                    language: "en".into(),
                },
                false,
            )],
        };
        let (bytes, incomplete) = prepare(input, cache.path(), &AtomicBool::new(true));
        assert!(incomplete);
        assert!(bytes._dir.is_none());
        assert_eq!(
            bytes.read_range(0, 1).unwrap_err(),
            "cannot read Jellyfin range"
        );
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn jellyfin_guest_mux_preserves_audio_and_adds_seekable_forced_subtitle() {
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let cache = tempfile::tempdir().unwrap();
        let fixture = cache.path().join("fixture.mkv");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=s=64x64:d=1",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=d=1",
                    "-c:v",
                    "ffv1",
                    "-c:a",
                    "pcm_s16le"
                ])
                .arg(&fixture)
                .status()
                .unwrap()
                .success()
        );
        check_mux(cache.path(), &fixture, false);
        let mp4 = cache.path().join("movie.mp4");
        let sub = cache.path().join("embedded.srt");
        fs::write(&sub, "1\n00:00:00,000 --> 00:00:00,900\nEmbedded\n").unwrap();
        assert!(
            Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&fixture)
                .arg("-i")
                .arg(sub)
                .args(["-c:v", "mpeg4", "-c:a", "aac", "-c:s", "mov_text"])
                .arg(&mp4)
                .status()
                .unwrap()
                .success()
        );
        check_mux(cache.path(), &mp4, true);
    }

    fn check_mux(cache: &Path, fixture: &Path, mp4: bool) {
        let video = fs::read(fixture).unwrap();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for (path, body) in [
                (
                    "/sub.srt",
                    b"1\n00:00:00,000 --> 00:00:00,900\nHello\n".as_slice(),
                ),
                ("/movie", video.as_slice()),
            ] {
                let (mut socket, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("GET {path}?api_key=fixture ")));
                while !line.trim().is_empty() {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                }
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                )
                .unwrap();
                socket.write_all(body).unwrap();
            }
        });
        let input = Input {
            url: format!("{base}/movie?api_key=fixture"),
            embedded: vec![],
            tracks: vec![(
                ExternalSubtitle {
                    index: 8,
                    url: format!("{base}/sub.srt?api_key=fixture"),
                    title: "Spanish".into(),
                    language: "spa".into(),
                },
                true,
            )],
        };
        let (bytes, incomplete) = prepare(input, cache, &AtomicBool::new(false));
        assert!(!incomplete);
        worker.join().unwrap();
        let path = bytes._dir.as_ref().unwrap().path().join("guest.mkv");
        let end = bytes.len().unwrap() - 1;
        assert_eq!(
            bytes.read_range(end - 15, end).unwrap(),
            fs::read(&path).unwrap()[end as usize - 15..]
        );
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&path)
            .output()
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = &info["streams"];
        assert_eq!(streams[0]["codec_name"], if mp4 { "mpeg4" } else { "ffv1" });
        assert_eq!(
            streams[1]["codec_name"],
            if mp4 { "aac" } else { "pcm_s16le" }
        );
        let external = if mp4 { 3 } else { 2 };
        assert_eq!(streams[external]["codec_name"], "subrip");
        assert_eq!(streams[2]["codec_name"], "subrip");
        assert_eq!(streams[external]["tags"]["language"], "spa");
        assert_eq!(streams[external]["tags"]["title"], "Spanish");
        assert_eq!(streams[external]["disposition"]["forced"], 1);
        drop(bytes);
        assert!(!path.exists());
    }
}
