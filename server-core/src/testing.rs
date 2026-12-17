// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/testing.rs
//! Port of `packages/core/lib/src/testing/flaky_proxy.dart` (CORE-28).
//!
//! Which way bytes go through a [`FlakyLink`]: [`Flow::Up`] client to
//! server, [`Flow::Down`] server to client.
//!
//! A TCP proxy for tests that need a bad link between a client and a server
//! (DEVELOPMENT.md "Tests"): every accepted connection is a [`FlakyLink`]
//! the test steers while it runs: pass through, blackhole (a half-open
//! link), added latency, a late chunk, a cut after N bytes, a reset. It
//! knows nothing about WebSocket or HTTP; a "frame" is one chunk as it was
//! read from the socket (on loopback that is usually one write, e.g. one
//! small WebSocket frame).

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};

/// Which way bytes go through a [`FlakyLink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Client to server.
    Up,
    /// Server to client.
    Down,
    /// Both ways.
    Both,
}

/// Cut counter sentinel: no cut armed (`-1` in Dart terms: null).
const CUT_NONE: i64 = -1;

/// Per-direction forwarding state. All fields are shared between the test
/// thread (the steering calls) and the direction's pump task.
#[derive(Debug)]
struct PipeState {
    forwarded: AtomicU64,
    dropped: AtomicU64,
    /// Bytes still to deliver before the reset; [`CUT_NONE`] when unarmed,
    /// `0` once the cut happened.
    cut_left: AtomicI64,
    /// One-shot lateness for the next chunk (Dart `_holdNext`).
    hold_next: parking_lot::Mutex<Option<Duration>>,
}

impl PipeState {
    fn new() -> Self {
        Self {
            forwarded: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            cut_left: AtomicI64::new(CUT_NONE),
            hold_next: parking_lot::Mutex::new(None),
        }
    }
}

/// One proxied connection. Modes change at once and can be combined
/// ([`Self::set_delay`] with [`Self::hold_next`], say); [`Self::pass`]
/// clears them all.
pub struct FlakyLink {
    /// The client socket before it is handed to the up/down pumps (taken at
    /// spawn); dropped here when the link closes first.
    owned_client: parking_lot::Mutex<Option<TcpStream>>,
    /// The upstream socket before attach; taken at spawn, dropped here when
    /// the link closes before attach.
    owned_upstream: parking_lot::Mutex<Option<TcpStream>>,
    /// Second handles of both sockets (created without `unsafe`, via
    /// `into_std` + `try_clone` + `from_std`). They never carry data; they
    /// exist so [`Self::close`] can arm SO_LINGER 0 on a socket *before*
    /// the pumps let go of it, which makes the final close a reset.
    client_ctl: parking_lot::Mutex<Option<TcpStream>>,
    upstream_ctl: parking_lot::Mutex<Option<TcpStream>>,
    /// Latency added to every chunk, each way (on top of the link's own; a
    /// chunk never overtakes an earlier one).
    delay_micros: AtomicU64,
    blackholed: AtomicBool,
    up: PipeState,
    down: PipeState,
    up_done: AtomicBool,
    down_done: AtomicBool,
    closed_flag: AtomicBool,
    closed_tx: watch::Sender<bool>,
}

impl FlakyLink {
    fn new(client: TcpStream) -> io::Result<Arc<Self>> {
        let _ = client.set_nodelay(true);
        let (client, client_ctl) = split_with_control(client)?;
        let (closed_tx, _) = watch::channel(false);
        Ok(Arc::new(Self {
            owned_client: parking_lot::Mutex::new(Some(client)),
            owned_upstream: parking_lot::Mutex::new(None),
            client_ctl: parking_lot::Mutex::new(Some(client_ctl)),
            upstream_ctl: parking_lot::Mutex::new(None),
            delay_micros: AtomicU64::new(0),
            blackholed: AtomicBool::new(false),
            up: PipeState::new(),
            down: PipeState::new(),
            up_done: AtomicBool::new(false),
            down_done: AtomicBool::new(false),
            closed_flag: AtomicBool::new(false),
            closed_tx,
        }))
    }

    /// Hands the upstream socket to the pumps. A link that closed meanwhile
    /// (the `on_connect` hook reset it, say) destroys the socket instead,
    /// like Dart's `_attach`.
    fn attach_and_pump(self: &Arc<Self>, upstream: TcpStream) -> io::Result<()> {
        if self.is_closed() {
            return Ok(()); // upstream dropped by the caller
        }
        let _ = upstream.set_nodelay(true);
        let (upstream, upstream_ctl) = split_with_control(upstream)?;
        *self.upstream_ctl.lock() = Some(upstream_ctl);
        let Some(client) = self.owned_client.lock().take() else {
            return Ok(()); // closed while we were connecting
        };
        let (client_read, client_write) = client.into_split();
        let (upstream_read, upstream_write) = upstream.into_split();
        tokio::spawn(pump(self.clone(), Flow::Up, client_read, upstream_write));
        tokio::spawn(pump(self.clone(), Flow::Down, upstream_read, client_write));
        Ok(())
    }

    fn pipe(&self, flow: Flow) -> &PipeState {
        match flow {
            Flow::Up => &self.up,
            _ => &self.down,
        }
    }

    /// Bytes delivered client to server.
    pub fn bytes_up(&self) -> u64 {
        self.up.forwarded.load(Ordering::Relaxed)
    }

    /// Bytes delivered server to client.
    pub fn bytes_down(&self) -> u64 {
        self.down.forwarded.load(Ordering::Relaxed)
    }

    /// Bytes swallowed by [`Self::blackhole`] (and by a cut), both ways.
    pub fn dropped(&self) -> u64 {
        self.up.dropped.load(Ordering::Relaxed) + self.down.dropped.load(Ordering::Relaxed)
    }

    pub fn is_closed(&self) -> bool {
        self.closed_flag.load(Ordering::Relaxed)
    }

    /// Completes when the link is gone (both ends closed, a reset, a cut).
    pub async fn closed(&self) {
        let mut rx = self.closed_tx.subscribe();
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// The latency added to every chunk, each way.
    pub fn delay(&self) -> Duration {
        Duration::from_micros(self.delay_micros.load(Ordering::Relaxed))
    }

    /// Latency added to every chunk, each way (on top of the link's own; a
    /// chunk never overtakes an earlier one).
    pub fn set_delay(&self, delay: Duration) {
        self.delay_micros
            .store(delay.as_micros() as u64, Ordering::Relaxed);
    }

    /// Plain pass-through again: no blackhole, delay, held chunk or cut.
    /// Bytes swallowed meanwhile stay lost (a WebSocket on it is then
    /// usually broken).
    pub fn pass(&self) {
        self.blackholed.store(false, Ordering::Relaxed);
        self.set_delay(Duration::ZERO);
        for pipe in [&self.up, &self.down] {
            *pipe.hold_next.lock() = None;
            pipe.cut_left.store(CUT_NONE, Ordering::Relaxed);
        }
    }

    /// Keeps both sockets open and drops every byte both ways, a closing
    /// end included: neither side learns anything (a half-open link, like a
    /// laptop lid closed or a NAT forgetting the flow). Chunks already
    /// delayed are dropped too.
    pub fn blackhole(&self) {
        self.blackholed.store(true, Ordering::Relaxed);
    }

    pub fn blackholed(&self) -> bool {
        self.blackholed.load(Ordering::Relaxed)
    }

    /// The next chunk going `flow` (and, as TCP keeps order, everything
    /// behind it) arrives `late` later than it would.
    pub fn hold_next(&self, late: Duration, flow: Flow) {
        for pipe in self.pipes(flow) {
            *pipe.hold_next.lock() = Some(late);
        }
    }

    /// Delivers `bytes` more going `flow` (counted per direction; with
    /// [`Flow::Both`] whichever gets there first), then resets the link.
    pub fn cut_after(&self, bytes: usize, flow: Flow) {
        for pipe in self.pipes(flow) {
            pipe.cut_left.store(bytes as i64, Ordering::Relaxed);
        }
        if bytes == 0 {
            self.reset();
        }
    }

    /// Aborts both ends at once: an RST where the platform lets us ask for
    /// one (SO_LINGER 0, armed on the control handles before the pumps let
    /// go of their halves), otherwise an abrupt close. Nothing queued is
    /// sent.
    pub fn reset(&self) {
        self.close(true);
    }

    fn pipes(&self, flow: Flow) -> [&PipeState; 2] {
        match flow {
            Flow::Up => [&self.up, &self.up],
            Flow::Down => [&self.down, &self.down],
            Flow::Both => [&self.up, &self.down],
        }
    }

    fn close(&self, rst: bool) {
        if self.is_closed() {
            return;
        }
        self.closed_flag.store(true, Ordering::Relaxed);
        // Arm SO_LINGER 0 and release our duplicate handles first: the
        // sockets stay open until the pumps drop their halves after the
        // signal below, then the final close is a reset, like Dart's
        // `_lingerZero`. Without dropping these dup handles the fd would
        // stay alive and the peer would never see the end.
        if let Some(ctl) = self.client_ctl.lock().take() {
            if rst {
                let _ = ctl.set_zero_linger();
            }
            drop(ctl);
        }
        if let Some(ctl) = self.upstream_ctl.lock().take() {
            if rst {
                let _ = ctl.set_zero_linger();
            }
            drop(ctl);
        }
        self.closed_tx.send_replace(true);
        // Sockets not yet handed to the pumps (closed before attach) die
        // here; sockets inside the pumps are dropped when they observe the
        // signal.
        drop(self.owned_client.lock().take());
        drop(self.owned_upstream.lock().take());
    }

    /// One direction saw its end of stream.
    fn note_source_done(&self, flow: Flow) {
        match flow {
            Flow::Up => self.up_done.store(true, Ordering::Relaxed),
            _ => self.down_done.store(true, Ordering::Relaxed),
        }
        if self.up_done.load(Ordering::Relaxed) && self.down_done.load(Ordering::Relaxed) {
            self.close(false);
        }
    }
}

/// Callback for each new link before any byte goes through it, e.g. to
/// blackhole or reset the next connection.
pub type OnConnect = Box<dyn Fn(&FlakyLink) + Send + Sync>;

/// A TCP proxy for tests that need a bad link between a client and a
/// server. Listens on a free loopback port and forwards to
/// `upstream_host`:`upstream_port` (default `127.0.0.1`).
pub struct FlakyProxy {
    port: u16,
    upstream_host: String,
    upstream_port: u16,
    listener: parking_lot::Mutex<Option<Arc<TcpListener>>>,
    links: parking_lot::Mutex<Vec<Arc<FlakyLink>>>,
    on_connect: parking_lot::Mutex<Option<OnConnect>>,
    connections_tx: broadcast::Sender<Arc<FlakyLink>>,
}

impl FlakyProxy {
    /// Listens on a free loopback port and forwards to
    /// `127.0.0.1:upstream_port`.
    pub async fn start(upstream_port: u16) -> io::Result<Arc<FlakyProxy>> {
        Self::start_with(upstream_port, "127.0.0.1", None).await
    }

    /// Like [`Self::start`], with an explicit upstream host and a
    /// [`Self::set_on_connect`] hook.
    pub async fn start_with(
        upstream_port: u16,
        upstream_host: &str,
        on_connect: Option<OnConnect>,
    ) -> io::Result<Arc<FlakyProxy>> {
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        std_listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(std_listener)?;
        let port = listener.local_addr()?.port();
        let (connections_tx, _) = broadcast::channel(64);
        let proxy = Arc::new(FlakyProxy {
            port,
            upstream_host: upstream_host.to_string(),
            upstream_port,
            listener: parking_lot::Mutex::new(Some(Arc::new(listener))),
            links: parking_lot::Mutex::new(Vec::new()),
            on_connect: parking_lot::Mutex::new(on_connect),
            connections_tx,
        });
        tokio::spawn(accept_loop(proxy.clone()));
        Ok(proxy)
    }

    /// The port clients dial instead of the server's.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Every connection so far, in accept order.
    pub fn links(&self) -> Vec<Arc<FlakyLink>> {
        self.links.lock().clone()
    }

    /// The latest link, none before the first.
    pub fn last(&self) -> Option<Arc<FlakyLink>> {
        self.links.lock().last().cloned()
    }

    /// Called with each new link before any byte goes through it, e.g. to
    /// blackhole or reset the next connection.
    pub fn set_on_connect(&self, on_connect: Option<OnConnect>) {
        *self.on_connect.lock() = on_connect;
    }

    /// Each new link as it is accepted.
    pub fn connections(&self) -> broadcast::Receiver<Arc<FlakyLink>> {
        self.connections_tx.subscribe()
    }

    /// Stops accepting and closes every link.
    pub async fn close(&self) {
        self.listener.lock().take(); // stops the accept loop
        let links = self.links.lock().clone();
        for link in &links {
            link.close(false);
        }
    }

    async fn admit(&self, client: TcpStream) {
        let Ok(link) = FlakyLink::new(client) else {
            return; // socket unusable; the connection dies here
        };
        self.links.lock().push(link.clone());
        let _ = self.connections_tx.send(link.clone());
        if let Some(on_connect) = self.on_connect.lock().as_deref() {
            on_connect(&link);
        }
        if link.is_closed() {
            return;
        }
        match TcpStream::connect((self.upstream_host.as_str(), self.upstream_port)).await {
            Ok(upstream) => {
                if link.attach_and_pump(upstream).is_err() {
                    link.close(true);
                }
            }
            // Dart: `catch (_) { link._close(rst: true); }`.
            Err(_) => link.close(true),
        }
    }
}

async fn accept_loop(proxy: Arc<FlakyProxy>) {
    loop {
        let listener = proxy.listener.lock().clone();
        let Some(listener) = listener else { break };
        match listener.accept().await {
            // Like Dart's listen handler, admits run concurrently.
            Ok((client, _)) => {
                let proxy = proxy.clone();
                tokio::spawn(async move { proxy.admit(client).await });
            }
            Err(_) => break,
        }
    }
}

/// A duplicated handle pair for one socket: the stream itself (to be split
/// into pump halves) plus a control handle for SO_LINGER arming at close
/// time. Built without `unsafe` from `into_std` + `try_clone` + `from_std`.
fn split_with_control(stream: TcpStream) -> io::Result<(TcpStream, TcpStream)> {
    let std_stream = stream.into_std()?;
    std_stream.set_nonblocking(true)?;
    let control = std_stream.try_clone()?;
    Ok((
        TcpStream::from_std(std_stream)?,
        TcpStream::from_std(control)?,
    ))
}

/// Forwards one direction until its end of stream, an error, or the link
/// closing. Chunks keep their order: this task reads, steers and writes
/// strictly sequentially.
async fn pump<R, W>(link: Arc<FlakyLink>, flow: Flow, mut src: R, mut dst: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if link.is_closed() {
            return;
        }
        tokio::select! {
            biased;
            _ = link.closed() => return,
            read = src.read(&mut buf) => match read {
                Err(_) => { link.close(false); return; }
                Ok(0) => {
                    if link.is_closed() {
                        return;
                    }
                    if link.blackholed() {
                        // Swallow the end of stream, but keep `dst` alive:
                        // dropping a write half would half-close it and the
                        // far end would learn about it after all.
                        link.note_source_done(flow);
                        link.closed().await;
                    } else {
                        let _ = dst.shutdown().await;
                        link.note_source_done(flow);
                    }
                    return;
                }
                Ok(n) => {
                    if forward(&link, flow, &mut dst, &buf[..n]).await {
                        link.reset();
                        return;
                    }
                }
            },
        }
    }
}

/// Steers and delivers one chunk; true when the link must reset afterwards
/// (an armed cut ran out). Mirrors Dart's `_Pipe._onData`.
async fn forward<W: AsyncWrite + Unpin>(
    link: &Arc<FlakyLink>,
    flow: Flow,
    dst: &mut W,
    mut chunk: &[u8],
) -> bool {
    let pipe = link.pipe(flow);
    if link.blackholed() {
        pipe.dropped
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
        return false;
    }
    let mut cut = false;
    let left = pipe.cut_left.load(Ordering::Relaxed);
    if left >= 0 {
        if chunk.len() as i64 >= left {
            pipe.dropped
                .fetch_add((chunk.len() as i64 - left) as u64, Ordering::Relaxed);
            chunk = &chunk[..left as usize];
            pipe.cut_left.store(0, Ordering::Relaxed);
            cut = true;
        } else {
            pipe.cut_left
                .store(left - chunk.len() as i64, Ordering::Relaxed);
        }
    }
    let arrived = Instant::now();
    let mut due = arrived + link.delay();
    if let Some(hold) = pipe.hold_next.lock().take() {
        due += hold;
    }
    let wait = due.saturating_duration_since(arrived);
    if !wait.is_zero() {
        tokio::select! {
            biased;
            _ = link.closed() => return false,
            _ = tokio::time::sleep(wait) => {}
        }
    }
    if link.is_closed() {
        return false;
    }
    // The link may have been blackholed while the chunk sat delayed.
    if link.blackholed() {
        pipe.dropped
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
        return false;
    }
    if !chunk.is_empty() {
        let write = dst.write_all(chunk);
        tokio::select! {
            biased;
            _ = link.closed() => return false,
            wrote = write => {
                if wrote.is_err() {
                    link.close(false);
                    return false;
                }
            }
        }
        pipe.forwarded
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::tcp::OwnedWriteHalf;

    /// A loopback echo server, like the Dart test's setUp: every chunk is
    /// sent straight back; the socket closes after its end of stream.
    async fn echo_server() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = socket.set_nodelay(true);
                    let (mut rd, mut wr) = socket.into_split();
                    let mut buf = [0u8; 4096];
                    loop {
                        match rd.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if wr.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    let _ = wr.shutdown().await;
                });
            }
        });
        port
    }

    /// A client socket through the proxy, collecting what comes back.
    struct TestClient {
        writer: OwnedWriteHalf,
        received: Arc<parking_lot::Mutex<Vec<u8>>>,
        done_rx: watch::Receiver<bool>,
    }

    impl TestClient {
        async fn dial(proxy: &FlakyProxy) -> io::Result<Self> {
            let socket = TcpStream::connect(("127.0.0.1", proxy.port())).await?;
            let (rd, writer) = socket.into_split();
            let received = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let (done_tx, done_rx) = watch::channel(false);
            let sink = received.clone();
            tokio::spawn(async move {
                let mut rd = rd;
                let mut buf = [0u8; 4096];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => sink.lock().extend_from_slice(&buf[..n]),
                    }
                }
                done_tx.send_replace(true);
            });
            Ok(Self {
                writer,
                received,
                done_rx,
            })
        }

        async fn send(&mut self, text: &str) {
            let _ = self.writer.write_all(text.as_bytes()).await;
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.received.lock()).into_owned()
        }

        /// Completes when the client's read side is done (end of stream or
        /// error), like the Dart `done` completer.
        async fn done(&self) {
            let mut rx = self.done_rx.clone();
            while !*rx.borrow_and_update() {
                if rx.changed().await.is_err() {
                    return;
                }
            }
        }

        async fn close(&mut self) {
            let _ = self.writer.shutdown().await;
        }
    }

    /// Polls a condition like the Dart `until` helper.
    async fn until(ok: impl Fn() -> bool) {
        let limit = Duration::from_secs(3);
        let end = Instant::now() + limit;
        while !ok() {
            assert!(Instant::now() < end, "condition not met in {limit:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn passes_bytes_both_ways_and_counts_them() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start(echo).await.expect("start");
        let mut c = TestClient::dial(&proxy).await.expect("dial");
        c.send("hello").await;
        until(|| c.text() == "hello").await;
        assert_eq!(proxy.links().len(), 1);
        let link = proxy.last().expect("a link");
        assert_eq!(link.bytes_up(), 5);
        assert_eq!(link.bytes_down(), 5);
        c.close().await;
        tokio::time::timeout(Duration::from_secs(3), link.closed())
            .await
            .expect("link closed");
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blackhole_drops_everything_both_ways_and_keeps_the_socket_open() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start(echo).await.expect("start");
        let mut c = TestClient::dial(&proxy).await.expect("dial");
        c.send("a").await;
        until(|| c.text() == "a").await;
        let link = proxy.last().expect("a link");
        link.blackhole();
        c.send("bcd").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(c.text(), "a");
        assert_eq!(link.dropped(), 3);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), c.done())
                .await
                .is_err(),
            "the client socket stays open"
        );
        assert!(!link.is_closed());
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delay_holds_every_chunk() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start(echo).await.expect("start");
        let mut c = TestClient::dial(&proxy).await.expect("dial");
        until(|| proxy.last().is_some()).await;
        proxy
            .last()
            .expect("a link")
            .set_delay(Duration::from_millis(150));
        let started = Instant::now();
        c.send("x").await;
        until(|| c.text() == "x").await;
        // Up and down each wait 150 ms.
        assert!(started.elapsed() >= Duration::from_millis(290));
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hold_next_delivers_one_chunk_late_and_keeps_order() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start(echo).await.expect("start");
        let mut c = TestClient::dial(&proxy).await.expect("dial");
        until(|| proxy.last().is_some()).await;
        proxy
            .last()
            .expect("a link")
            .hold_next(Duration::from_millis(300), Flow::Up);
        let started = Instant::now();
        c.send("1").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        c.send("2").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(c.text(), "", "both still held");
        until(|| c.text() == "12").await;
        assert!(started.elapsed() >= Duration::from_millis(290));
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cut_after_delivers_n_bytes_then_resets() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start(echo).await.expect("start");
        let mut c = TestClient::dial(&proxy).await.expect("dial");
        until(|| proxy.last().is_some()).await;
        proxy.last().expect("a link").cut_after(3, Flow::Up);
        c.send("abcdef").await;
        tokio::time::timeout(Duration::from_secs(3), c.done())
            .await
            .expect("client ends");
        let link = proxy.last().expect("a link");
        assert_eq!(link.bytes_up(), 3);
        assert!(link.is_closed());
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reset_ends_the_client_at_once() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start(echo).await.expect("start");
        let mut c = TestClient::dial(&proxy).await.expect("dial");
        c.send("a").await;
        until(|| c.text() == "a").await;
        proxy.last().expect("a link").reset();
        tokio::time::timeout(Duration::from_secs(3), c.done())
            .await
            .expect("client ends at once");
        assert!(proxy.last().expect("a link").is_closed());
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn on_connect_can_steer_a_link_before_any_byte_goes_through() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start_with(
            echo,
            "127.0.0.1",
            Some(Box::new(|link: &FlakyLink| link.reset())),
        )
        .await
        .expect("start");
        // The RST can beat the connect's own completion: either the dial
        // itself fails, or the socket ends with no bytes and an end/error.
        match TcpStream::connect(("127.0.0.1", proxy.port())).await {
            Ok(socket) => {
                let (mut rd, _wr) = socket.into_split();
                let mut buf = [0u8; 16];
                let outcome = tokio::time::timeout(Duration::from_secs(3), rd.read(&mut buf)).await;
                match outcome {
                    Err(_) => panic!("the reset link never answered"),
                    Ok(Ok(0)) => {}
                    Ok(Err(_)) => {}
                    Ok(Ok(n)) => panic!("bytes got through a reset link: {n}"),
                }
            }
            Err(_) => {}
        }
        assert!(proxy.last().expect("a link").is_closed());
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pass_clears_blackhole_delay_hold_and_cut() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start(echo).await.expect("start");
        let mut c = TestClient::dial(&proxy).await.expect("dial");
        c.send("a").await;
        until(|| c.text() == "a").await;
        let link = proxy.last().expect("a link");
        link.blackhole();
        link.set_delay(Duration::from_millis(100));
        link.hold_next(Duration::from_millis(200), Flow::Both);
        link.cut_after(1000, Flow::Both);
        link.pass();
        assert!(!link.blackholed());
        assert_eq!(link.delay(), Duration::ZERO);
        let started = Instant::now();
        c.send("b").await;
        until(|| c.text() == "ab").await;
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "no delay or hold left: {}ms",
            started.elapsed().as_millis()
        );
        assert_eq!(link.bytes_up(), 2);
        assert_eq!(link.dropped(), 0, "nothing swallowed after pass");
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cut_after_zero_resets_at_once() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start(echo).await.expect("start");
        let c = TestClient::dial(&proxy).await.expect("dial");
        until(|| proxy.last().is_some()).await;
        let link = proxy.last().expect("a link");
        link.cut_after(0, Flow::Down);
        assert!(link.is_closed());
        tokio::time::timeout(Duration::from_secs(3), link.closed())
            .await
            .expect("closed");
        tokio::time::timeout(Duration::from_secs(3), c.done())
            .await
            .expect("client ends");
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blackhole_swallows_a_closing_end() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start(echo).await.expect("start");
        let mut c = TestClient::dial(&proxy).await.expect("dial");
        c.send("a").await;
        until(|| c.text() == "a").await;
        let link = proxy.last().expect("a link");
        link.blackhole();
        c.close().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!link.is_closed(), "the half-open link learns nothing");
        assert_eq!(link.bytes_up(), 1, "the closing end carries no bytes");
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn upstream_connect_failure_resets_the_link() {
        // A port with nobody behind it.
        let dead = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = dead.local_addr().expect("addr").port();
        drop(dead);
        let proxy = FlakyProxy::start(port).await.expect("start");
        let c = TestClient::dial(&proxy).await.expect("dial succeeds");
        tokio::time::timeout(Duration::from_secs(3), c.done())
            .await
            .expect("client ends after the failed upstream connect");
        let link = proxy.last().expect("a link");
        assert!(link.is_closed());
        assert_eq!(link.bytes_up(), 0);
        proxy.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn links_are_listed_in_accept_order() {
        let echo = echo_server().await;
        let proxy = FlakyProxy::start(echo).await.expect("start");
        let mut connections = proxy.connections();
        let mut first = TestClient::dial(&proxy).await.expect("dial");
        let mut second = TestClient::dial(&proxy).await.expect("dial");
        first.send("one").await;
        second.send("two").await;
        until(|| proxy.links().len() == 2 && first.text() == "one" && second.text() == "two").await;
        assert!(
            connections.try_recv().is_ok(),
            "the first link is announced"
        );
        assert!(
            connections.try_recv().is_ok(),
            "the second link is announced"
        );
        let links = proxy.links();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].bytes_up(), 3, "accept order, not completion order");
        assert_eq!(links[1].bytes_up(), 3);
        proxy.close().await;
        assert!(
            links.iter().all(|l| l.is_closed()),
            "close() closes every link"
        );
    }
}
