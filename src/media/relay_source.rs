//! This member as a relay source: its media's bytes (a file, or a
//! link's resolved tracks) served to the server's buffer over the
//! source channel (`ws://<host>/r/default/<token>/source`), a port
//! of Dart `RelaySource` (relay.dart:336-560) behind the `WsLink`
//! task pattern (`sync/link.rs`).
//!
//! One client task owns the tungstenite socket: it dials,
//! sends `info` FIRST (the server closes with 4001 unless it
//! matches the swap's declared tracks — `relay_routes.dart`
//! `_channelInfo`), then reads server frames. Each `pull` runs on
//! the source runtime's blocking pool, reading the range from its
//! [`ByteSource`], framing it in [`RELAY_FRAME_BYTES`] binary
//! frames behind the adaptive [`RelayWindow`] (Dart's, relay.dart:
//! 198-267: in-flight budget from delivery rate × min RTT, fed by
//! the server's `ack`s), and ending with `end` — or `fail` with the
//! reason. A `cancel` marks the pull; workers check before every
//! frame and the socket task drops queued frames of cancelled
//! pulls. Drops that are not the stop codes (4001/4002/4003)
//! reconnect after Dart's relay backoff ([`relay_backoff_ms`]) and
//! resend the identical `info`, so the server continues the same
//! buffer (relay_routes `_firstInfo`). The connected loop sends a
//! tungstenite Ping every [`PING_INTERVAL`] (Dart's
//! `ws.pingInterval`, relay.dart:420) and drops the channel when
//! no frame (Pong included) has arrived for [`SILENCE_SECS`] —
//! Dart's half-open detection is its missing pong
//! (relay.dart:418-420); the 15 s window is core's /sync silence
//! constant, belt-and-braces over the framework ping.
//!
//! Nothing here runs on the UI thread: `start`/`stop` are channel
//! sends, state comes back as [`SourceEvent`]s for the status line.
//! Piece and byte pulls share the same window. A mismatched pull is
//! ignored, as Dart's
//! `_onText` ignores one (relay.dart:473-475).

use std::collections::{HashMap, VecDeque};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc as channel;
use tokio::time::timeout;
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use rune::Waker;
use starsync_core::constants::{
    PING_INTERVAL_SECS, RELAY_FRAME_BYTES, RELAY_MAX_WINDOW_BYTES, RELAY_MIN_WINDOW_BYTES,
    SILENCE_SECS,
};
use starsync_core::relay::{
    DEFAULT_SID, SourceInfo, SourceTrackInfo, is_relay_stop_code,
    parse_source_frame, source_frame_text,
};
use starsync_core::constants::CloseCodes;
use starsync_core::SourceFrame;
use super::source::ByteSource;

/// How often the source loop pings the server (`pingIntervalSecs`,
/// constants.dart:65; Dart sets it on the channel websocket,
/// relay.dart:420).
pub const PING_INTERVAL: Duration = Duration::from_secs(PING_INTERVAL_SECS as u64);

/// Inbound-silence window before the channel counts as half-open
/// and is closed for a redial: core's /sync silence constant
/// (`SILENCE_SECS`, constants.dart:71). Any frame — Pong included
/// — resets it; Dart's own detection is the missing pong to its
/// 5 s pings (relay.dart:418-420).
pub const SILENCE_WINDOW: Duration = Duration::from_secs(SILENCE_SECS as u64);

/// Dart `RelaySource`'s reconnect wait (relay.dart:362):
/// `min(8000, 500 * 2^min(attempt, 4))` ms, no jitter. `attempt`
/// is the loop counter reset to 0 on connect (relay.dart:422)
/// and post-incremented per failure (relay.dart:440), so the
/// waits run 500, 1000, 2000, 4000, 8000, 8000, …
pub fn relay_backoff_ms(attempt: i64) -> i64 {
    let shift = attempt.max(0).min(4) as u32;
    (500i64 << shift).min(8000)
}

#[derive(Clone)]
pub enum TrackSource {
    Bytes(Arc<dyn ByteSource>),
    Pieces(Arc<super::pieces::PieceReader>),
}

/// One track to serve: its kind (`""` for a single file held alone,
/// `video`/`audio` in a tracks media) and where its bytes live.
pub struct ServeTrack {
    pub kind: String,
    pub source: TrackSource,
}

/// Everything one serving run needs (the app builds it at claim
/// time from the swap's origin; this module never learns about
/// swaps, states or files beyond the specs).
pub struct ServeSpec {
    pub queue_id: Option<String>,
    pub host: String,
    pub port: u16,
    pub token: String,
    pub name: String,
    pub duration: f64,
    pub tracks: Vec<ServeTrack>,
}

impl ServeSpec {
    /// The `info` this spec sends on every dial (sizes probed here,
    /// off the UI thread; Dart `RelaySource.start` relay.dart:384-404).
    /// `Err` is plain words for the Failed event.
    fn info(&self) -> Result<SourceInfo, String> {
        let mut tracks = Vec::with_capacity(self.tracks.len());
        for track in &self.tracks {
            tracks.push(match &track.source {
                TrackSource::Bytes(source) => SourceTrackInfo::new(&track.kind,
                    source.len().filter(|n| *n > 0)
                        .ok_or_else(|| "cannot read it here (its size is unknown)".to_owned())?),
                TrackSource::Pieces(source) => SourceTrackInfo {
                    kind: track.kind.clone(), size: 0, pieces: Some(source.pieces.list.clone()),
                },
            });
        }
        Ok(SourceInfo::tracks(tracks, &self.name, self.duration))
    }

    fn channel_url(&self) -> String {
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let mut url = format!(
            "ws://{}:{}/r/{}/{}/source",
            host, self.port, DEFAULT_SID, self.token
        );
        if let Some(id) = &self.queue_id {
            url.push_str("?q=");
            url.push_str(&starsync_core::jellyfin::links::encode_query_component(id));
        }
        url
    }
}

/// What the source task tells the app (in order).
#[derive(Debug, Clone, PartialEq)]
pub enum SourceEvent {
    /// Channel up, `info` sent (also after each reconnect).
    Serving,
    /// The media cannot be served (its size unknown, bad info):
    /// Dart's `RelayFailed` (`media_pipeline` announce path).
    Failed(String),
    /// The server ended this source for good (4001/4002/4003);
    /// `detail` is Dart's plain words for the code
    /// (relay.dart:428).
    Stopped { code: i64, detail: String },
}

enum SourceCmd {
    Start(ServeSpec),
    Stop,
    Shutdown,
}

enum Out {
    Text(String),
    // Keep cancellation attached even after removal from the pull map.
    // A new socket can reuse the same numeric pull id.
    Frame(Arc<PullState>, Message),
}

/// Dart's per-connection in-flight budget (relay.dart:198-267):
/// 2 × (delivery rate × min RTT), clamped to
/// `RELAY_MIN_WINDOW_BYTES`..=`RELAY_MAX_WINDOW_BYTES`; the rate is
/// the max of the last 2 s of samples (BBR's max-filter), so a
/// pause or a burst of cancels does not collapse it. A cancelled
/// pull's unacked bytes are written off.
struct RelayWindow {
    state: Mutex<WindowState>,
    room: Condvar,
}

struct WindowState {
    window: u64,
    inflight: i64,
    min_rtt_us: u64,
    sent_total: u64,
    acked_total: u64,
    written_off: u64,
    start: Instant,
    send_times: VecDeque<(u64, u128)>,
    acks: VecDeque<(u128, u64)>,
    rates: VecDeque<(u128, f64)>,
}

impl RelayWindow {
    fn new() -> Self {
        Self {
            state: Mutex::new(WindowState {
                window: RELAY_MIN_WINDOW_BYTES as u64,
                inflight: 0,
                min_rtt_us: 1 << 40,
                sent_total: 0,
                acked_total: 0,
                written_off: 0,
                start: Instant::now(),
                send_times: VecDeque::new(),
                acks: VecDeque::new(),
                rates: VecDeque::new(),
            }),
            room: Condvar::new(),
        }
    }

    // Reserve before publishing a frame. Cancellation must see either
    // the entire reservation or none of it, including across reconnects.
    fn reserve(&self, pull: &PullState, n: u64) -> bool {
        let mut st = self.state.lock().unwrap();
        while st.inflight >= st.window as i64 && !pull.cancelled.load(Ordering::Acquire) {
            st = self.room.wait(st).unwrap();
        }
        if pull.cancelled.load(Ordering::Acquire) {
            return false;
        }
        pull.sent.fetch_add(n, Ordering::AcqRel);
        st.sent_total += n;
        st.inflight += n as i64;
        let now = st.start.elapsed().as_micros();
        let total = st.sent_total;
        st.send_times.push_back((total, now));
        true
    }

    fn acked(&self, n: u64) {
        let mut st = self.state.lock().unwrap();
        st.inflight -= n as i64;
        st.acked_total += n;
        let now = st.start.elapsed().as_micros();
        while let Some((cum, at)) = st.send_times.front().copied() {
            if cum <= st.acked_total + st.written_off {
                st.min_rtt_us = st.min_rtt_us.min(now.saturating_sub(at).min(u64::MAX as u128) as u64);
                st.send_times.pop_front();
            } else {
                break;
            }
        }
        let acked_total = st.acked_total;
        st.acks.push_back((now, acked_total));
        let horizon = (2 * st.min_rtt_us as u128).max(200_000);
        while st.acks.len() > 2 {
            match st.acks.front().copied() {
                Some((at, _)) if now.saturating_sub(at) > horizon => {
                    st.acks.pop_front();
                }
                _ => break,
            }
        }
        if st.acks.len() >= 2 && st.min_rtt_us < (1 << 40) {
            let (first_at, first_acked) = st.acks[0];
            let dt = now.saturating_sub(first_at) as f64 / 1e6;
            if dt > 0.02 {
                let rate = (st.acked_total - first_acked) as f64 / dt;
                // Keep the two-second maximum at front. A newer higher
                // sample dominates older, lower rates until they expire.
                while st.rates.back().is_some_and(|&(_, r)| r <= rate) {
                    st.rates.pop_back();
                }
                st.rates.push_back((now, rate));
                while let Some((at, _)) = st.rates.front().copied() {
                    if now.saturating_sub(at) > 2_000_000 {
                        st.rates.pop_front();
                    } else {
                        break;
                    }
                }
                if let Some(&(_, max_rate)) = st.rates.front() {
                    let want = 2.0 * max_rate * st.min_rtt_us as f64 / 1e6;
                    let lo = RELAY_MIN_WINDOW_BYTES as f64;
                    let hi = RELAY_MAX_WINDOW_BYTES as f64;
                    st.window = want.clamp(lo, hi) as u64;
                }
            }
        }
        drop(st);
        self.room.notify_all();
    }

    fn cancel(&self, pull: &PullState) {
        let mut st = self.state.lock().unwrap();
        if pull.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        let sent = pull.sent.load(Ordering::Acquire);
        let unacked = sent.saturating_sub(pull.acked.swap(sent, Ordering::AcqRel));
        st.inflight -= unacked as i64;
        st.written_off += unacked;
        drop(st);
        self.room.notify_all();
    }
}

/// One pull in flight (Dart `_Pull`, relay.dart:327-334).
struct PullState {
    cancelled: AtomicBool,
    finished: AtomicBool,
    sent: AtomicU64,
    acked: AtomicU64,
}

impl PullState {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            sent: AtomicU64::new(0),
            acked: AtomicU64::new(0),
        }
    }

    fn settled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
            || (self.finished.load(Ordering::Acquire)
                && self.acked.load(Ordering::Acquire) >= self.sent.load(Ordering::Acquire))
    }
}

/// The app's handle on the source task (mirrors `WsLink`).
pub struct RelaySourceHandle {
    cmd_tx: channel::UnboundedSender<SourceCmd>,
    event_rx: mpsc::Receiver<SourceEvent>,
    serving: bool,
}

impl RelaySourceHandle {
    pub fn new(waker: Waker) -> Self {
        Self::new_inner(waker, PING_INTERVAL, SILENCE_WINDOW)
    }

    /// Shortened keepalive timings (tests: the silent-peer case in
    /// milliseconds instead of waiting out 5 s/15 s).
    fn new_inner(waker: Waker, ping_interval: Duration, silence: Duration) -> Self {
        let (cmd_tx, cmd_rx) = channel::unbounded_channel::<SourceCmd>();
        let (event_tx, event_rx) = mpsc::channel::<SourceEvent>();
        if let Some(runtime) = crate::client_runtime::runtime() {
            runtime.spawn(source_task(cmd_rx, event_tx, waker, ping_interval, silence));
        } else {
            emit(&event_tx, &waker, SourceEvent::Failed("source worker unavailable".into()));
        }
        Self {
            cmd_tx,
            event_rx,
            serving: false,
        }
    }

    /// Serve [spec] (superseding anything serving now).
    pub fn start(&mut self, spec: ServeSpec) {
        self.serving = false;
        let _ = self.cmd_tx.send(SourceCmd::Start(spec));
    }

    /// Stop serving now (the task survives for a later `start`).
    pub fn stop(&mut self) {
        self.serving = false;
        let _ = self.cmd_tx.send(SourceCmd::Stop);
    }

    /// Whether the channel is up and serving (per the events seen).
    pub fn is_serving(&self) -> bool {
        self.serving
    }

    /// Drain queued source events (non-blocking).
    pub fn poll_events(&mut self) -> Vec<SourceEvent> {
        let mut out = Vec::new();
        while let Ok(event) = self.event_rx.try_recv() {
            out.push(event);
        }
        for event in &out {
            match event {
                SourceEvent::Serving => self.serving = true,
                SourceEvent::Failed(_) | SourceEvent::Stopped { .. } => self.serving = false,
            }
        }
        out
    }
}

impl Drop for RelaySourceHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(SourceCmd::Shutdown);
    }
}

type Socket = WebSocketStream<tokio::net::TcpStream>;
const WRITE_LIMIT: Duration = Duration::from_secs(5);

struct Active {
    spec: ServeSpec,
    info_text: String,
    sizes: Vec<u64>,
    /// Bytes framed to the server (Dart `bytesSent`).
    bytes_sent: Arc<AtomicU64>,
    attempt: i64,
}

fn emit(tx: &mpsc::Sender<SourceEvent>, waker: &Waker, event: SourceEvent) {
    if tx.send(event).is_ok() {
        waker();
    }
}

fn stop_detail(code: i64) -> String {
    // Dart's log words (relay.dart:428), as a status note.
    match code {
        c if c == CloseCodes::RELAY_NOT_SOURCE => {
            "not the source any more — stopped passing it on".to_owned()
        }
        c if c == CloseCodes::RELAY_OTHER_MEDIA => {
            "another media than the relay's — stopped passing it on".to_owned()
        }
        _ => "replaced by a newer channel — stopped passing it on".to_owned(),
    }
}

async fn source_task(
    mut commands: channel::UnboundedReceiver<SourceCmd>,
    events: mpsc::Sender<SourceEvent>,
    waker: Waker,
    ping_interval: Duration,
    silence: Duration,
) {
    let mut next = commands.recv().await;
    while let Some(command) = next {
        let spec = match command {
            SourceCmd::Shutdown => break,
            SourceCmd::Stop => {
                next = commands.recv().await;
                continue;
            }
            SourceCmd::Start(spec) => spec,
        };
        // A replacement also interrupts a dial, a blocked write or backoff.
        next = tokio::select! {
            biased;
            cmd = commands.recv() => cmd,
            () = serve_source(spec, &events, &waker, ping_interval, silence) => commands.recv().await,
        };
    }
}

async fn serve_source(
    spec: ServeSpec,
    events: &mpsc::Sender<SourceEvent>,
    waker: &Waker,
    ping_interval: Duration,
    silence: Duration,
) {
    // Size probes may use a blocking HTTP client with its own runtime.
    // Keep the announced sizes for pull validation on this connection.
    let probe = tokio::task::spawn_blocking(move || -> Result<Active, String> {
        let info = spec.info()?;
        let sizes = info.tracks.iter().map(|track| track.size).collect();
        Ok(Active {
            spec,
            sizes,
            info_text: info.to_json_text()?,
            bytes_sent: Arc::new(AtomicU64::new(0)),
            attempt: 0,
        })
    });
    let mut active = match probe.await {
        Ok(Ok(active)) => active,
        Ok(Err(e)) => return emit(events, waker, SourceEvent::Failed(e)),
        Err(_) => {
            return emit(
                events,
                waker,
                SourceEvent::Failed("source probe failed".into()),
            );
        }
    };
    loop {
        match connected(&mut active, events, waker, ping_interval, silence).await {
            Ok(code) => {
                eprintln!(
                    "starsync: relay channel stopped ({code}), sent {} bytes",
                    active.bytes_sent.load(Ordering::Relaxed)
                );
                emit(
                    events,
                    waker,
                    SourceEvent::Stopped {
                        code,
                        detail: stop_detail(code),
                    },
                );
                return;
            }
            Err(error) if active.attempt < 3 => eprintln!("starsync: relay channel down: {error}"),
            Err(_) => {}
        }
        let wait = relay_backoff_ms(active.attempt).max(0) as u64;
        active.attempt += 1;
        tokio::time::sleep(Duration::from_millis(wait)).await;
    }
}

// Never replay queued frames or leave a reader waiting for credit when a
// connection ends, including when the command loop cancels this future.
struct ConnectionPulls {
    pulls: HashMap<u32, Arc<PullState>>,
    window: Arc<RelayWindow>,
}

impl Drop for ConnectionPulls {
    fn drop(&mut self) {
        for pull in self.pulls.values() {
            self.window.cancel(pull);
        }
    }
}

async fn connected(
    active: &mut Active,
    events: &mpsc::Sender<SourceEvent>,
    waker: &Waker,
    ping_interval: Duration,
    silence: Duration,
) -> Result<i64, String> {
    let mut sock = dial(
        &active.spec.host,
        active.spec.port,
        &active.spec.channel_url(),
    )
    .await?;
    timeout(
        WRITE_LIMIT,
        sock.send(Message::Text(active.info_text.clone().into())),
    )
    .await
    .map_err(|_| "info timed out")?
    .map_err(|e| e.to_string())?;
    active.attempt = 0;
    emit(events, waker, SourceEvent::Serving);
    let mut state = ConnectionPulls {
        pulls: HashMap::new(),
        window: Arc::new(RelayWindow::new()),
    };
    let (out_tx, mut out_rx) = channel::unbounded_channel::<Out>();
    let mut next_ping = tokio::time::Instant::now() + ping_interval;
    let mut deadline = tokio::time::Instant::now() + silence;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return Err("silent peer".into()),
            _ = tokio::time::sleep_until(next_ping) => {
                timeout(WRITE_LIMIT, sock.send(Message::Ping(Default::default())))
                    .await.map_err(|_| "ping timed out")?.map_err(|e| e.to_string())?;
                next_ping = tokio::time::Instant::now() + ping_interval;
            }
            incoming = sock.next() => {
                let msg = incoming.ok_or("connection closed")?.map_err(|e| e.to_string())?;
                deadline = tokio::time::Instant::now() + silence;
                match msg {
                    Message::Text(text) => {
                        handle_text(&text, active, &mut state.pulls, &state.window, &out_tx);
                    }
                    Message::Ping(_) => {
                        // Tungstenite queued the matching Pong.
                        timeout(WRITE_LIMIT, sock.flush())
                            .await.map_err(|_| "pong timed out")?.map_err(|e| e.to_string())?;
                    }
                    Message::Close(frame) => {
                        let code = frame.map(|f| i64::from(u16::from(f.code)));
                        if let Some(code) = code.filter(|c| is_relay_stop_code(*c)) {
                            return Ok(code);
                        }
                        return Err("peer closed".into());
                    }
                    _ => {}
                }
            }
            Some(first) = out_rx.recv() => {
                // Drain at most four ready frames before servicing reads and
                // commands again. A partial burst never waits for another frame.
                timeout(WRITE_LIMIT, async {
                    let ready = std::iter::once(first).chain(std::iter::from_fn(|| out_rx.try_recv().ok()));
                    for out in ready.take(4) {
                        let message = match out {
                            Out::Text(text) => Message::Text(text.into()),
                            Out::Frame(pull, _) if pull.cancelled.load(Ordering::Acquire) => continue,
                            Out::Frame(_, message) => message,
                        };
                        sock.feed(message).await?;
                    }
                    sock.flush().await
                }).await.map_err(|_| "upload timed out")?.map_err(|e| e.to_string())?;
            }
        }
        state.pulls.retain(|_, p| !p.settled());
    }
}

/// A server text frame: pull / ack / cancel (Dart `_onText`,
/// relay.dart:458-495).
fn handle_text(
    text: &str,
    act: &Active,
    pulls: &mut HashMap<u32, Arc<PullState>>,
    window: &Arc<RelayWindow>,
    out_tx: &channel::UnboundedSender<Out>,
) {
    let Some(frame) = parse_source_frame(text) else { return };
    let id = match &frame {
        SourceFrame::Pull { id, .. } => *id,
        SourceFrame::Ack { id, .. } => *id,
        SourceFrame::Cancel { id } => *id,
        _ => return,
    };
    match frame {
        SourceFrame::Pull {
            track,
            start,
            end,
            piece,
            ..
        } => {
            let Some(serve_track) = act.spec.tracks.get(track) else {
                return;
            };
            let mut end = end;
            if piece.is_some() != matches!(serve_track.source, TrackSource::Pieces(_)) {
                return;
            }
            if matches!(serve_track.source, TrackSource::Bytes(_)) {
                let len = act.sizes[track];
                if len == 0 || start >= len {
                    let _ = out_tx.send(Out::Text(
                        source_frame_text(&SourceFrame::Fail {
                            id,
                            reason: "range past the end".to_owned(),
                        })
                        .unwrap_or_default(),
                    ));
                    return;
                }
                end = end.min(len - 1);
            }
            if let Some(old) = pulls.remove(&id) {
                window.cancel(&old);
            }
            let pull = Arc::new(PullState::new());
            pulls.insert(id, Arc::clone(&pull));
            let source = serve_track.source.clone();
            let worker_window = Arc::clone(window);
            let worker_out = out_tx.clone();
            let bytes_sent = Arc::clone(&act.bytes_sent);
            // Reuse idle blocking workers without serializing independent
            // ranges behind an upstream read or a wait for relay credit.
            // A queued job may have been cancelled before it starts.
            tokio::task::spawn_blocking(move || {
                if !pull.cancelled.load(Ordering::Acquire) {
                    serve_pull(source, pull, id, start, end, piece, worker_out, worker_window, bytes_sent);
                }
            });
        }
        SourceFrame::Ack { n, .. } => {
            let Some(pull) = pulls.get(&id) else { return };
            if pull.cancelled.load(Ordering::Acquire) {
                return;
            }
            pull.acked.fetch_add(n, Ordering::AcqRel);
            window.acked(n);
        }
        SourceFrame::Cancel { .. } => {
            if let Some(pull) = pulls.remove(&id) {
                window.cancel(&pull);
            }
        }
        _ => {}
    }
}

/// Read straight into the WebSocket frame allocation. A short upstream
/// read must still go out immediately. Compact small fragments so they
/// cannot pin a full 64 KiB each while waiting for acknowledgements.
fn forward_frames(
    reader: &mut dyn std::io::Read,
    mut remaining: Option<u64>,
    id: u32,
    cancelled: &AtomicBool,
    early_eof: &str,
    mut emit: impl FnMut(Vec<u8>, u64) -> Result<(), String>,
) -> Result<(), String> {
    let header = id.to_be_bytes();
    let mut frame = Vec::new();
    while remaining != Some(0) {
        if cancelled.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        let limit = remaining.unwrap_or(u64::MAX).min(RELAY_FRAME_BYTES as u64) as usize;
        frame.resize(header.len() + limit, 0);
        frame[..header.len()].copy_from_slice(&header);
        let n = reader.read(&mut frame[header.len()..]).map_err(|_| "media read failed")?;
        if n == 0 {
            return if remaining.is_some() { Err(early_eof.into()) } else { Ok(()) };
        }
        let used = header.len() + n;
        let outgoing = if used < frame.capacity() / 2 {
            // Keep the scratch space initialized across short HTTP reads.
            frame[..used].to_vec()
        } else {
            frame.truncate(used);
            std::mem::take(&mut frame)
        };
        emit(outgoing, n as u64)?;
        if let Some(left) = remaining.as_mut() {
            *left -= n as u64;
        }
    }
    Ok(())
}

/// One pull's worker: read the range, frame what fits the window,
/// then `end` (or `fail` with the reason) unless cancelled.
#[allow(clippy::too_many_arguments)]
fn serve_pull(
    source: TrackSource,
    pull: Arc<PullState>,
    id: u32,
    start: u64,
    end: u64,
    piece: Option<i64>,
    out_tx: channel::UnboundedSender<Out>,
    window: Arc<RelayWindow>,
    bytes_sent: Arc<AtomicU64>,
) {
    let send = |msg| out_tx.send(Out::Frame(Arc::clone(&pull), msg)).map_err(|_| "channel closed");
    let emit = |frame: Vec<u8>, n| -> Result<(), String> {
        if !window.reserve(&pull, n) {
            return Err("cancelled".into());
        }
        send(Message::Binary(frame.into()))?;
        bytes_sent.fetch_add(n, Ordering::Relaxed);
        Ok(())
    };
    let result = (|| -> Result<(), String> {
        match source {
            TrackSource::Bytes(src) => src.with_readers(start, end, &mut |reader, count| {
                forward_frames(reader, Some(count), id, &pull.cancelled, "upstream ended early", &emit)
            }),
            TrackSource::Pieces(src) => {
                let (mut reader, remaining) = src.open(piece.ok_or("missing piece")? as usize)?;
                forward_frames(&mut reader, remaining, id, &pull.cancelled, "incomplete piece range", emit)
            }
        }
    })();
    if !pull.cancelled.load(Ordering::Acquire) {
        let frame = match result {
            Ok(()) => SourceFrame::End { id },
            Err(reason) => {
                eprintln!("starsync: relay read {id} failed: {reason}");
                SourceFrame::Fail { id, reason }
            }
        };
        let _ = send(Message::Text(source_frame_text(&frame).unwrap_or_default().into()));
    }
    pull.finished.store(true, Ordering::Release);
}

async fn dial(host: &str, port: u16, url: &str) -> Result<Socket, String> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let connect = async {
        let addrs: Vec<_> = tokio::net::lookup_host((host, port)).await?.collect();
        let start = Instant::now();
        let mut last = std::io::Error::from(std::io::ErrorKind::AddrNotAvailable);
        // Preserve connect_resolved's fallback budget for dual-stack hosts.
        for (i, addr) in addrs.iter().enumerate() {
            let remaining = Duration::from_secs(10).saturating_sub(start.elapsed());
            let budget = remaining / (addrs.len() - i) as u32;
            match timeout(budget, tokio::net::TcpStream::connect(addr)).await {
                Ok(Ok(tcp)) => return Ok(tcp),
                Ok(Err(e)) => last = e,
                Err(_) => last = std::io::ErrorKind::TimedOut.into(),
            }
        }
        Err(last)
    };
    let tcp = timeout(Duration::from_secs(10), connect)
        .await
        .map_err(|_| "connect timed out")?
        .map_err(|e| e.to_string())?;
    tcp.set_nodelay(true).map_err(|e| e.to_string())?;
    let (socket, _) = timeout(Duration::from_secs(5), client_async(url, tcp))
        .await
        .map_err(|_| "upgrade timed out")?
        .map_err(|_| "relay upgrade failed")?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::ErrorKind;
    use std::net::{TcpListener, TcpStream};
    use tungstenite::protocol::{CloseFrame, Message, WebSocket};
    use std::sync::atomic::AtomicUsize;

    fn waker() -> Waker {
        Arc::new(|| {}) as Waker
    }

    fn temp_bytes(name: &str, len: usize) -> (std::path::PathBuf, Vec<u8>) {
        let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let path = std::env::temp_dir().join(format!("starsync-relay-{name}-{}", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        (path, bytes)
    }

    fn file_spec(port: u16, path: &std::path::Path, name: &str) -> ServeSpec {
        ServeSpec {
            queue_id: None,
            host: "127.0.0.1".to_owned(),
            port,
            token: "tok1".to_owned(),
            name: name.to_owned(),
            duration: 0.0,
            tracks: vec![ServeTrack {
                kind: String::new(),
                source: TrackSource::Bytes(Arc::new(super::super::source::LocalFileSource::new(path))),
            }],
        }
    }

    /// A fake relay server: accepts source channels and hands each
    /// accepted socket to the test over a channel.
    struct FakeRelay {
        port: u16,
        conns: mpsc::Receiver<WebSocket<TcpStream>>,
        count: Arc<AtomicUsize>,
    }

    fn fake_relay() -> FakeRelay {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        let count = Arc::new(AtomicUsize::new(0));
        let thread_count = Arc::clone(&count);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                thread_count.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                match tungstenite::accept(stream) {
                    Ok(mut ws) => {
                        let _ = ws.get_mut().set_read_timeout(Some(Duration::from_millis(100)));
                        if tx.send(ws).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        FakeRelay {
            port,
            conns: rx,
            count,
        }
    }

    type ServerSocket = WebSocket<TcpStream>;

    fn send_text<S: AsRef<str>>(ws: &mut ServerSocket, text: S) {
        ws.write(Message::Text(text.as_ref().to_owned().into())).unwrap();
        ws.flush().unwrap();
    }

    fn next_conn(relay: &FakeRelay) -> ServerSocket {
        relay
            .conns
            .recv_timeout(Duration::from_secs(10))
            .expect("the source dialled the fake relay")
    }

    fn read_text(ws: &mut ServerSocket, what: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match ws.read() {
                Ok(Message::Text(text)) => return text.to_string(),
                Ok(Message::Ping(payload)) => {
                    let _ = ws.write(Message::Pong(payload));
                }
                Ok(Message::Pong(_)) | Ok(Message::Binary(_)) | Ok(Message::Frame(_)) => {}
                Ok(Message::Close(_)) => panic!("{what}: channel closed by the source"),
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    assert!(Instant::now() < deadline, "{what}: timed out waiting");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("{what}: read failed: {e}"),
            }
        }
    }

    fn read_frame(ws: &mut ServerSocket, what: &str) -> Option<(u32, Vec<u8>, String)> {
        // (id, payload, _) for binary; ("", _, text) for text frames.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match ws.read() {
                Ok(Message::Binary(bytes)) => {
                    let (id, payload) =
                        starsync_core::decode_binary_frame(&bytes).expect("binary frame");
                    return Some((id, payload.to_vec(), String::new()));
                }
                Ok(Message::Text(text)) => return Some((0, Vec::new(), text.to_string())),
                Ok(Message::Ping(payload)) => {
                    let _ = ws.write(Message::Pong(payload));
                }
                Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
                Ok(Message::Close(_)) => panic!("{what}: channel closed by the source"),
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    assert!(Instant::now() < deadline, "{what}: timed out waiting");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("{what}: read failed: {e}"),
            }
        }
    }

    fn wait_serving(handle: &mut RelaySourceHandle) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let events = handle.poll_events();
            if events.iter().any(|e| matches!(e, SourceEvent::Serving)) {
                return;
            }
            assert!(Instant::now() < deadline, "serving never came up");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn full_frame_moves_reader_storage_and_preserves_wire_format() {
        use std::cell::Cell;
        struct Reader<'a>(&'a Cell<*const u8>);
        impl std::io::Read for Reader<'_> {
            fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
                self.0.set(dst.as_ptr());
                dst.fill(0x85);
                Ok(dst.len())
            }
        }
        let addr = Cell::new(std::ptr::null());
        let mut sizes = Vec::new();
        let count = RELAY_FRAME_BYTES as u64 + 17;
        forward_frames(&mut Reader(&addr), Some(count), u32::MAX, &AtomicBool::new(false),
            "early", |frame, n| {
                let message = super::Message::Binary(frame.into());
                let super::Message::Binary(bytes) = message else { unreachable!() };
                assert_eq!(bytes[4..].as_ptr(), addr.get());
                assert_eq!(&bytes[..], starsync_core::encode_binary_frame(u32::MAX, &vec![0x85; n as usize]));
                sizes.push(n);
                Ok(())
            }).unwrap();
        assert_eq!(sizes, [RELAY_FRAME_BYTES as u64, 17]);
    }

    #[test]
    fn tiny_fragments_do_not_pin_a_frame_or_read_past_cancellation() {
        let cancelled = AtomicBool::new(false);
        let mut input = &b"tiny"[..];
        let result = forward_frames(&mut input, None, 5, &cancelled, "early", |frame, n| {
            assert_eq!(n, 4);
            assert!(frame.capacity() < 64);
            assert_eq!(frame, starsync_core::encode_binary_frame(5, b"tiny"));
            cancelled.store(true, Ordering::Release);
            Ok(())
        });
        assert_eq!(result.unwrap_err(), "cancelled");
        assert_eq!(forward_frames(&mut input, Some(1), 5, &AtomicBool::new(false),
            "early", |_, _| unreachable!()).unwrap_err(), "early");
    }

    #[test]
    fn dropping_one_source_retires_its_task_while_another_keeps_serving() {
        let (path, _) = temp_bytes("shared-runtime", 100);
        let relay = fake_relay();
        let mut first = RelaySourceHandle::new(waker());
        first.start(file_spec(relay.port, &path, "first"));
        let mut a = next_conn(&relay);
        read_text(&mut a, "info");
        let mut second = RelaySourceHandle::new(waker());
        second.start(file_spec(relay.port, &path, "second"));
        let mut b = next_conn(&relay);
        read_text(&mut b, "info");
        drop(first);
        a.get_mut().set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        match a.read() {
            Err(tungstenite::Error::Io(e)) => {
                assert!(!matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut));
            }
            Err(_) | Ok(Message::Close(_)) => {}
            other => panic!("first source still active: {other:?}"),
        }
        b.get_mut().set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        b.send(Message::Ping(vec![9].into())).unwrap();
        assert_eq!(b.read().unwrap(), Message::Pong(vec![9].into()));
        drop(second);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn idle_source_flushes_server_ping_before_its_own_heartbeat() {
        let (path, _) = temp_bytes("pong", 100);
        let relay = fake_relay();
        let mut handle = RelaySourceHandle::new(waker());
        handle.start(file_spec(relay.port, &path, "clip.mp4"));
        let mut ws = next_conn(&relay);
        read_text(&mut ws, "info");
        ws.get_mut().set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        ws.send(Message::Ping(vec![42].into())).unwrap();
        assert_eq!(ws.read().unwrap(), Message::Pong(vec![42].into()));
        handle.stop();
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn delayed_upgrade_is_not_limited_by_socket_poll_interval() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("ws://localhost:{port}/source");
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(150));
            tungstenite::accept(tcp).unwrap()
        });
        let _client = dial("localhost", port, &url).await.unwrap();
        let _peer = server.join().unwrap();
    }

    #[test]
    fn first_frame_reaches_server_while_http_range_is_still_open() {
        use std::io::{BufRead, BufReader, Write};
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/clip", origin.local_addr().unwrap());
        let (release, wait) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            for probe in [true, false] {
                let (mut tcp, _) = origin.accept().unwrap();
                let mut request = BufReader::new(&tcp);
                let mut line = String::new();
                while request.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                let size = if probe { 1 } else { 8 };
                write!(tcp, "HTTP/1.1 206 Partial Content\r\nContent-Length: {size}\r\nContent-Range: bytes 0-{}/8\r\nConnection: close\r\n\r\n", size - 1).unwrap();
                if probe {
                    tcp.write_all(b"h").unwrap();
                } else {
                    tcp.write_all(b"head").unwrap();
                    wait.recv_timeout(Duration::from_secs(3)).unwrap();
                    tcp.write_all(b"tail").unwrap();
                }
            }
        });
        let relay = fake_relay();
        let mut handle = RelaySourceHandle::new(waker());
        let mut spec = file_spec(relay.port, std::path::Path::new("unused"), "clip");
        let source = super::super::source::HttpRangeSource::new(url, vec![]);
        spec.tracks[0].source = TrackSource::Bytes(Arc::new(source));
        handle.start(spec);
        let mut ws = next_conn(&relay);
        read_text(&mut ws, "info");
        send_text(&mut ws, r#"{"t":"pull","id":1,"start":0,"end":7}"#);
        let mut bytes = Vec::new();
        loop {
            let (id, payload, text) = read_frame(&mut ws, "streamed range").unwrap();
            if !text.is_empty() {
                assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap(), json!({"t":"end","id":1}));
                break;
            }
            assert_eq!(id, 1);
            if bytes.is_empty() {
                release.send(()).unwrap();
            }
            bytes.extend(payload);
        }
        assert_eq!(bytes, b"headtail");
        worker.join().unwrap();
    }

    #[test]
    fn replacement_interrupts_a_stalled_upgrade() {
        let (path, _) = temp_bytes("stalled-upgrade", 256);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted, ready) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = accepted.send(listener.accept().unwrap().0);
        });
        let mut handle = RelaySourceHandle::new(waker());
        handle.start(file_spec(port, &path, "old"));
        let _stalled = ready.recv_timeout(Duration::from_secs(3)).unwrap();
        let relay = fake_relay();
        handle.start(file_spec(relay.port, &path, "replacement"));
        assert!(matches!(
            handle.event_rx.recv_timeout(Duration::from_secs(2)),
            Ok(SourceEvent::Serving)
        ));
        let mut ws = next_conn(&relay);
        assert!(read_text(&mut ws, "info").contains("replacement"));
        handle.stop();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn invalid_replacement_cannot_redial_the_old_source() {
        let (path, _) = temp_bytes("replacement", 256);
        let relay = fake_relay();
        let mut handle = RelaySourceHandle::new(waker());
        handle.start(file_spec(relay.port, &path, "old"));
        wait_serving(&mut handle);
        let mut ws = next_conn(&relay);
        read_text(&mut ws, "info");
        let mut invalid = file_spec(relay.port, &path, "new");
        invalid.tracks.clear();
        handle.start(invalid);
        assert!(matches!(handle.event_rx.recv_timeout(Duration::from_secs(3)), Ok(SourceEvent::Failed(_))));
        assert!(relay.conns.recv_timeout(Duration::from_millis(300)).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn pulls_reuse_workers_while_another_range_is_blocked() {
        struct Probe {
            started: mpsc::Sender<std::thread::ThreadId>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl ByteSource for Probe {
            fn len(&self) -> Option<u64> { Some(16) }

            fn with_readers(
                &self,
                start: u64,
                _: u64,
                consume: &mut dyn FnMut(&mut dyn std::io::Read, u64) -> Result<(), String>,
            ) -> Result<(), String> {
                self.started.send(std::thread::current().id()).unwrap();
                if start == 0 {
                    self.release.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
                }
                consume(&mut &[start as u8][..], 1)
            }
        }

        let relay = fake_relay();
        let (started, workers) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let mut spec = file_spec(relay.port, std::path::Path::new("unused"), "probe");
        spec.tracks[0].source = TrackSource::Bytes(Arc::new(Probe {
            started,
            release: Mutex::new(blocked),
        }));
        let mut handle = RelaySourceHandle::new(waker());
        handle.start(spec);
        wait_serving(&mut handle);
        let mut ws = next_conn(&relay);
        read_text(&mut ws, "info");
        send_text(&mut ws, r#"{"t":"pull","id":1,"start":0,"end":0}"#);
        let busy = workers.recv_timeout(Duration::from_secs(3)).unwrap();
        let mut seen = std::collections::HashSet::new();
        for id in 2..=9u32 {
            send_text(&mut ws, json!({"t":"pull","id":id,"start":id,"end":id}).to_string());
            let worker = workers.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_ne!(worker, busy);
            seen.insert(worker);
            let (received, bytes, _) = read_frame(&mut ws, "range").unwrap();
            assert_eq!(received, id);
            assert_eq!(bytes, [id as u8]);
            let end = read_text(&mut ws, "end");
            assert_eq!(serde_json::from_str::<serde_json::Value>(&end).unwrap(), json!({"t":"end","id":id}));
        }
        assert!(seen.len() < 8, "every consecutive pull started a new thread");
        release.send(()).unwrap();
        let (id, bytes, _) = read_frame(&mut ws, "released range").unwrap();
        assert_eq!((id, bytes), (1, vec![0]));
        handle.stop();
    }

    #[test]
    fn pull_serves_file_slice_in_order_then_end() {
        let (path, bytes) = temp_bytes("pull", 200_000);
        let relay = fake_relay();
        let mut handle = RelaySourceHandle::new(waker());
        handle.start(file_spec(relay.port, &path, "clip.mp4"));
        wait_serving(&mut handle);

        let mut ws = next_conn(&relay);
        let info_text = read_text(&mut ws, "info");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&info_text).unwrap(),
            json!({"t":"info","size":200000,"name":"clip.mp4"}),
            "info first, single-file form: {info_text}"
        );
        send_text(&mut ws, r#"{"t":"pull","id":7,"start":1000,"end":1999}"#);
        let mut got = Vec::new();
        loop {
            let (id, payload, text) = read_frame(&mut ws, "pull").unwrap();
            if !text.is_empty() {
                assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap(), json!({"t":"end","id":7}));
                break;
            }
            assert_eq!(id, 7);
            assert!(payload.len() <= RELAY_FRAME_BYTES as usize, "64 KiB frames");
            got.extend_from_slice(&payload);
        }
        assert_eq!(got, bytes[1000..=1999]);

        // A read past the end fails the pull, plainly.
        send_text(&mut ws, r#"{"t":"pull","id":8,"start":200000,"end":200010}"#);
        let (_, _, text) = read_frame(&mut ws, "fail").unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap()["t"], json!("fail"), "{text}");
        assert!(text.contains(r#""id":8"#), "{text}");

        handle.stop();
        let _ = ws.close(None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn acks_gate_the_window_and_tracks_dispatch() {
        // 700_000 bytes > the 256 KiB initial window: without acks
        // the source stalls; acking each frame lets it finish.
        let (vpath, vbytes) = temp_bytes("v", 700_000);
        let (apath, abytes) = temp_bytes("a", 3000);
        let relay = fake_relay();
        let mut handle = RelaySourceHandle::new(waker());
        let mut spec = file_spec(relay.port, &vpath, "Page");
        spec.tracks[0].kind = "video".to_owned();
        spec.tracks.push(ServeTrack {
            kind: "audio".to_owned(),
            source: TrackSource::Bytes(Arc::new(super::super::source::LocalFileSource::new(&apath))),
        });
        handle.start(spec);
        wait_serving(&mut handle);

        let mut ws = next_conn(&relay);
        let info_text = read_text(&mut ws, "info");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&info_text).unwrap(),
            json!({"t":"info","tracks":[{"kind":"video","size":700000},{"kind":"audio","size":3000}],"name":"Page"}),
            "tracks form: {info_text}"
        );
        // Track 1 (audio), whole.
        send_text(&mut ws, r#"{"t":"pull","id":3,"track":1,"start":0,"end":2999}"#);
        let mut got = Vec::new();
        loop {
            let (id, payload, text) = read_frame(&mut ws, "audio pull").unwrap();
            if !text.is_empty() {
                assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap(), json!({"t":"end","id":3}));
                break;
            }
            assert_eq!(id, 3);
            got.extend_from_slice(&payload);
        }
        assert_eq!(got, abytes);

        // Track 0 whole file, acking every frame.
        send_text(&mut ws, r#"{"t":"pull","id":4,"track":0,"start":0,"end":699999}"#);
        let mut got = Vec::new();
        loop {
            let (id, payload, text) = read_frame(&mut ws, "video pull").unwrap();
            if !text.is_empty() {
                assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap(), json!({"t":"end","id":4}));
                break;
            }
            assert_eq!(id, 4);
            let n = payload.len();
            got.extend_from_slice(&payload);
            send_text(&mut ws, format!(r#"{{"t":"ack","id":4,"n":{n}}}"#));
        }
        assert_eq!(got, vbytes);

        handle.stop();
        let _ = ws.close(None);
        let _ = std::fs::remove_file(&vpath);
        let _ = std::fs::remove_file(&apath);
    }

    #[test]
    fn source_answers_ping_while_an_upload_waits_for_credit() {
        let (path, _) = temp_bytes("upload-ping", 1_000_000);
        let relay = fake_relay();
        let mut handle = RelaySourceHandle::new(waker());
        handle.start(file_spec(relay.port, &path, "clip.mp4"));
        let mut ws = next_conn(&relay);
        read_text(&mut ws, "info");
        send_text(&mut ws, r#"{"t":"pull","id":10,"start":0,"end":999999}"#);
        read_frame(&mut ws, "first frame").unwrap();
        ws.send(Message::Ping(vec![19].into())).unwrap();
        ws.get_mut().set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        loop {
            match ws.read().unwrap() {
                Message::Binary(_) => continue,
                Message::Pong(bytes) => {
                    assert_eq!(&bytes[..], &[19]);
                    break;
                }
                other => panic!("unexpected response: {other:?}"),
            }
        }
        handle.stop();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn cancel_mid_pull_stops_frames_without_end() {
        let (path, _bytes) = temp_bytes("cancel", 1_000_000);
        let relay = fake_relay();
        let mut handle = RelaySourceHandle::new(waker());
        handle.start(file_spec(relay.port, &path, "big.mkv"));
        wait_serving(&mut handle);

        let mut ws = next_conn(&relay);
        let _ = read_text(&mut ws, "info");
        send_text(&mut ws, r#"{"t":"pull","id":9,"start":0,"end":999999}"#);
        // First frame in, then cancel (no acks: the 256 KiB window
        // bounds what can be in flight).
        let (id, first, _) = read_frame(&mut ws, "first frame").unwrap();
        assert_eq!(id, 9);
        let mut total = first.len();
        send_text(&mut ws, r#"{"t":"cancel","id":9}"#);
        // Collect to quiet: in-flight frames may land, but no end
        // and nowhere near the whole megabyte.
        let deadline = Instant::now() + Duration::from_millis(800);
        ws.get_mut()
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mut ended = false;
        while Instant::now() < deadline {
            match ws.read() {
                Ok(Message::Binary(bytes)) => {
                    let (fid, payload) = starsync_core::decode_binary_frame(&bytes).unwrap();
                    assert_eq!(fid, 9);
                    total += payload.len();
                }
                Ok(Message::Text(text)) => {
                    assert!(!text.contains("\"end\""), "cancelled pull ends nothing: {text}");
                    ended = true;
                }
                Ok(Message::Ping(payload)) => {
                    let _ = ws.write(Message::Pong(payload));
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => panic!("cancel collect: {e}"),
            }
        }
        assert!(!ended);
        assert!(
            total <= 5 * RELAY_FRAME_BYTES as usize,
            "cancel bounded the pull (window + one in flight): {total} bytes"
        );
        assert!(total < 1_000_000);

        handle.stop();
        let _ = ws.close(None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn close_4001_stops_for_good_without_reconnect() {
        let (path, _) = temp_bytes("stop", 1000);
        let relay = fake_relay();
        let mut handle = RelaySourceHandle::new(waker());
        handle.start(file_spec(relay.port, &path, "clip.mp4"));
        wait_serving(&mut handle);
        let first_count = relay.count.load(Ordering::SeqCst);

        let mut ws = next_conn(&relay);
        let _ = read_text(&mut ws, "info");
        let _ = ws.write(Message::Close(Some(CloseFrame {
            code: tungstenite::protocol::frame::coding::CloseCode::Library(4001),
            reason: "not the source".into(),
        })))
        ;
        let _ = ws.flush();
        // The Stopped event arrives and no second dial happens
        // (past the first reconnect backoff of 1 s).
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stopped = None;
        while Instant::now() < deadline && stopped.is_none() {
            for event in handle.poll_events() {
                if let SourceEvent::Stopped { code, detail } = event {
                    stopped = Some((code, detail));
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let (code, detail) = stopped.expect("4001 surfaces as Stopped");
        assert_eq!(code, 4001);
        assert!(detail.contains("not the source"), "{detail}");
        assert!(!handle.is_serving());
        std::thread::sleep(Duration::from_millis(1_600));
        assert_eq!(
            relay.count.load(Ordering::SeqCst),
            first_count,
            "no reconnect after a stop code"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn drop_reconnects_and_resends_identical_info() {
        let (path, bytes) = temp_bytes("reconnect", 4000);
        let relay = fake_relay();
        let mut handle = RelaySourceHandle::new(waker());
        handle.start(file_spec(relay.port, &path, "clip.mp4"));
        wait_serving(&mut handle);

        let mut ws = next_conn(&relay);
        let info1 = read_text(&mut ws, "info 1");
        // Abrupt TCP drop (no close frame).
        ws.get_mut().shutdown(std::net::Shutdown::Both).unwrap();
        drop(ws);

        let mut ws = next_conn(&relay);
        let info2 = read_text(&mut ws, "info 2");
        assert_eq!(info1, info2, "identical info resent on reconnect");
        send_text(&mut ws, r#"{"t":"pull","id":5,"start":10,"end":19}"#);
        let mut got = Vec::new();
        loop {
            let (id, payload, text) = read_frame(&mut ws, "pull after reconnect").unwrap();
            if !text.is_empty() {
                assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap(), json!({"t":"end","id":5}));
                break;
            }
            assert_eq!(id, 5);
            got.extend_from_slice(&payload);
        }
        assert_eq!(got, bytes[10..=19]);

        handle.stop();
        let _ = ws.close(None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn relay_backoff_matches_dart_schedule() {
        // Dart (relay.dart:362): min(8000, 500 * 2^min(a,4)) ms,
        // attempt reset on connect, post-incremented per failure —
        // no jitter anywhere in the formula.
        assert_eq!(relay_backoff_ms(0), 500);
        assert_eq!(relay_backoff_ms(1), 1000);
        assert_eq!(relay_backoff_ms(2), 2000);
        assert_eq!(relay_backoff_ms(3), 4000);
        assert_eq!(relay_backoff_ms(4), 8000);
        assert_eq!(relay_backoff_ms(5), 8000);
        assert_eq!(relay_backoff_ms(99), 8000);
        assert_eq!(relay_backoff_ms(-3), 500);
        assert_eq!(PING_INTERVAL, Duration::from_secs(5));
        assert_eq!(SILENCE_WINDOW, Duration::from_secs(15));
    }

    #[test]
    fn silent_peer_gets_pings_then_a_redial() {
        // Shortened keepalive (200 ms ping / 900 ms silence): the
        // fake server never Pongs and never sends; the client must
        // ping, notice the silence, close, and redial with the
        // identical info (relay.dart:418-420).
        let (path, _) = temp_bytes("silent", 1000);
        let relay = fake_relay();
        let mut handle =
            RelaySourceHandle::new_inner(waker(), Duration::from_millis(200), Duration::from_millis(900));
        handle.start(file_spec(relay.port, &path, "clip.mp4"));
        wait_serving(&mut handle);

        let mut ws = next_conn(&relay);
        let info1 = read_text(&mut ws, "info");
        // Observe pings without answering them.
        let mut saw_ping = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        ws.get_mut()
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        while Instant::now() < deadline && !saw_ping {
            match ws.read() {
                Ok(Message::Ping(_)) => saw_ping = true, // deliberately no Pong back
                Ok(Message::Pong(_)) => panic!("server never pongs in this test"),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => break,
            }
        }
        assert!(saw_ping, "client pinged the silent channel");
        // Silence window lapses: the client closes and redials.
        let mut ws2 = next_conn(&relay);
        let info2 = read_text(&mut ws2, "info after silent-peer redial");
        assert_eq!(info1, info2, "identical info resent");

        handle.stop();
        let _ = ws.close(None);
        let _ = ws2.close(None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn url_and_stop_code_words() {
        let mut spec = file_spec(9000, std::path::Path::new("/tmp/x"), "x");
        spec.host = "srv.example".to_owned();
        assert_eq!(spec.channel_url(), "ws://srv.example:9000/r/default/tok1/source");
        spec.host = "::1".to_owned();
        assert_eq!(spec.channel_url(), "ws://[::1]:9000/r/default/tok1/source");
        spec.queue_id = Some("q&1".into());
        assert_eq!(spec.channel_url(), "ws://[::1]:9000/r/default/tok1/source?q=q%261");
        assert!(stop_detail(4001).contains("not the source"));
        assert!(stop_detail(4002).contains("another media"));
        assert!(stop_detail(4003).contains("replaced"));
    }

    #[test]
    fn hls_and_dash_source_serve_indexed_pulls_without_disclosing_locations() {
        use crate::media::pieces::{PieceReader, probe};
        use std::io::{BufRead, BufReader, Write};
        let cdn = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", cdn.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for (path, range, body) in [
                (
                    "/video.m3u8",
                    false,
                    "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init\"\n#EXTINF:2.5,\n#EXT-X-BYTERANGE:4@3\nvideo?private=1\n#EXT-X-ENDLIST\n",
                ),
                ("/init", false, "INIT"),
                ("/video?private=1", true, "HLS!"),
                ("/video?private=1", true, "abcHLS!extra"),
                ("/audio.m4s", false, "DASH"),
            ] {
                let (mut stream, _) = cdn.accept().unwrap();
                let lines: Vec<_> = BufReader::new(&stream)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|l| !l.is_empty())
                    .collect();
                assert!(lines[0].starts_with(&format!("GET {path} ")));
                assert!(
                    lines
                        .iter()
                        .any(|l| l.eq_ignore_ascii_case("Cookie: private=1"))
                );
                assert_eq!(
                    lines
                        .iter()
                        .any(|l| l.eq_ignore_ascii_case("Range: bytes=3-6")),
                    range
                );
                let status = if range && body.len() == 4 {
                    "206 Partial Content\r\nContent-Range: bytes 3-6/20"
                } else {
                    "200 OK"
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let track = |kind: &str, value: serde_json::Value| {
            let mut format = starsync_core::yt_dlp::YtDlpFormat::of(value.as_object().unwrap());
            format.headers.push(("Cookie".into(), "private=1".into()));
            let pieces = probe(&format).unwrap();
            ServeTrack {
                kind: kind.into(),
                source: TrackSource::Pieces(Arc::new(PieceReader::new(
                    pieces,
                    format.url,
                    format.headers,
                ))),
            }
        };
        let video = track(
            "video",
            json!({"protocol":"m3u8_native","url":format!("{base}/video.m3u8")}),
        );
        let audio = track(
            "audio",
            json!({"protocol":"http_dash_segments","url":format!("{base}/dir/index.mpd?x=/"),
                "fragments":[{"path":"init"},{"path":"../audio.m4s","duration":2.5}]}),
        );
        let relay = fake_relay();
        let mut handle = RelaySourceHandle::new(waker());
        handle.start(ServeSpec {
            queue_id: None,
            host: "127.0.0.1".into(),
            port: relay.port,
            token: "test".into(),
            name: "Clip".into(),
            duration: 2.5,
            tracks: vec![video, audio],
        });
        wait_serving(&mut handle);
        let mut ws = next_conn(&relay);
        let info = read_text(&mut ws, "piece metadata");
        assert!(!info.contains(&base) && !info.contains("private"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&info).unwrap()["tracks"],
            json!([
                {"kind":"video","as":"pieces","seq":7,"pieces":[{"init":true},{"d":2.5,"map":0}]},
                {"kind":"audio","as":"pieces","pieces":[{"init":true},{"d":2.5,"map":0}]}
            ])
        );
        for (id, track, piece, expected) in [(1, 0, 0, "INIT"), (2, 0, 1, "HLS!"), (5, 0, 1, "HLS!"), (3, 1, 1, "DASH")] {
            send_text(
                &mut ws,
                json!({"t":"pull","id":id,"track":track,"piece":piece}).to_string(),
            );
            let mut got = Vec::new();
            loop {
                let (frame_id, bytes, text) = read_frame(&mut ws, "piece").unwrap();
                if !text.is_empty() {
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(&text).unwrap(),
                        json!({"t":"end","id":id})
                    );
                    break;
                }
                assert_eq!(frame_id, id);
                got.extend(bytes);
            }
            assert_eq!(got, expected.as_bytes());
            send_text(
                &mut ws,
                json!({"t":"ack","id":id,"n":got.len()}).to_string(),
            );
        }
        send_text(&mut ws, r#"{"t":"pull","id":4,"track":0,"piece":99}"#);
        let fail = read_text(&mut ws, "out of range");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&fail).unwrap()["t"],
            "fail"
        );
        worker.join().unwrap();
        handle.stop();
    }
}
