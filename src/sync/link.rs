//! The server link: a `Link` trait (so every consumer above it is
//! testable without sockets) and its real implementation, an async
//! tungstenite socket on a dedicated thread.
//!
//! Events flow thread -> UI over an mpsc queue; the UI side drains them
//! in `poll_events` and is woken via the Rune `Waker`. Commands (connect,
//! frames to send, disconnect) flow UI -> thread over a second mpsc.
//! The worker waits for commands and network readiness together.
//! Its connect sequence is: `/health`
//! probe (version gate, see `connection::probe_health`) -> TCP/WebSocket
//! handshake -> hello. A health refusal is reported as
//! `LinkEvent::Refused`, never as a dial.
//!
//! Plain `ws://` only (no TLS): the hosted server speaks ws; a `wss://`
//! address is a later slice.

use futures_util::{SinkExt, StreamExt};
use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::{net::TcpStream, sync::mpsc as commands, time::timeout};

use rune::Waker;
use starsync_core::{ClientMsg, ServerMsg};
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message};

use super::connection::{HealthFail, probe_health};

/// What the transport tells the app (in order).
#[derive(Debug, Clone, PartialEq)]
pub enum LinkEvent {
    /// Socket open and hello sent; a welcome may follow.
    Open,
    /// One parsed server frame.
    Frame(ServerMsg),
    /// The `/health` gate refused the dial before connecting:
    /// `code` is `"version"` or `""` (offline), `message` plain words.
    Refused { code: String, message: String },
    /// The socket closed or failed. `code` is the WebSocket close code
    /// when the server sent one (4010..4016 map in `connection.rs`).
    Closed { detail: String, code: Option<i64> },
}

/// The transport the connection/coordinator logic runs over.
pub trait Link {
    /// Drain queued inbound events (non-blocking).
    fn poll_events(&mut self) -> Vec<LinkEvent>;
    /// Queue one outbound frame (serialized by the transport).
    fn send(&mut self, msg: &ClientMsg);
    /// (Re)dial `host:port` and send `hello` once the socket is open.
    fn connect(&mut self, host: &str, port: u16, hello: &ClientMsg);
    /// Close the socket now (the thread survives for a later `connect`).
    fn disconnect(&mut self);
    fn is_open(&self) -> bool;
}

enum LinkCmd {
    Connect {
        host: String,
        port: u16,
        hello_json: String,
        events: mpsc::Sender<LinkEvent>,
        cancelled: tokio::sync::oneshot::Receiver<()>,
    },
    Send(String),
    Disconnect,
    /// The handle is gone: finish queued commands, close the socket, exit.
    Shutdown,
}

type Socket = WebSocketStream<TcpStream>;

/// Real transport: one async tungstenite socket on its own thread.
pub struct WsLink {
    cmd_tx: commands::UnboundedSender<LinkCmd>,
    event_rx: mpsc::Receiver<LinkEvent>,
    cancel_dial: Option<tokio::sync::oneshot::Sender<()>>,
    open: bool,
    join: Option<JoinHandle<()>>,
}

impl WsLink {
    pub fn new(waker: Waker) -> Self {
        let (cmd_tx, cmd_rx) = commands::unbounded_channel::<LinkCmd>();
        let (event_tx, event_rx) = mpsc::channel::<LinkEvent>();
        let join = std::thread::Builder::new()
            .name("starsync-link".to_owned())
            .spawn(move || link_thread(cmd_rx, event_tx, waker))
            .ok();
        Self {
            cmd_tx,
            event_rx,
            cancel_dial: None,
            open: false,
            join,
        }
    }

    // Each dial owns its event queue. Retiring the receiver discards both
    // buffered events and future writes from the previous socket.
    fn retire(&mut self) {
        self.open = false;
        self.cancel_dial = None;
        self.event_rx = mpsc::channel().1;
    }

    fn note(&mut self, events: &[LinkEvent]) {
        for event in events {
            match event {
                LinkEvent::Open => self.open = true,
                LinkEvent::Closed { .. } | LinkEvent::Refused { .. } => self.open = false,
                LinkEvent::Frame(_) => {}
            }
        }
    }
}

impl Link for WsLink {
    fn poll_events(&mut self) -> Vec<LinkEvent> {
        let mut out = Vec::new();
        while let Ok(event) = self.event_rx.try_recv() {
            out.push(event);
        }
        self.note(&out);
        out
    }

    fn send(&mut self, msg: &ClientMsg) {
        if let Ok(text) = serde_json::to_string(msg) {
            let _ = self.cmd_tx.send(LinkCmd::Send(text));
        }
    }

    fn connect(&mut self, host: &str, port: u16, hello: &ClientMsg) {
        self.retire();
        if let Ok(hello_json) = serde_json::to_string(hello) {
            let (events, receiver) = mpsc::channel();
            let (cancel, cancelled) = tokio::sync::oneshot::channel();
            self.event_rx = receiver;
            self.cancel_dial = Some(cancel);
            let _ = self.cmd_tx.send(LinkCmd::Connect {
                events,
                cancelled,
                host: host.to_owned(),
                port,
                hello_json,
            });
        }
    }

    fn disconnect(&mut self) {
        self.retire();
        let _ = self.cmd_tx.send(LinkCmd::Disconnect);
    }

    fn is_open(&self) -> bool {
        self.open
    }
}

impl Drop for WsLink {
    fn drop(&mut self) {
        // Finish queued frames (a `bye` sent just before leaving) and let
        // the thread exit on its own; don't block the UI thread joining a
        // thread that may still be writing or dialing.
        let _ = self.cmd_tx.send(LinkCmd::Shutdown);
        if let Some(join) = self.join.take() {
            drop(join);
        }
    }
}

fn emit(tx: &mpsc::Sender<LinkEvent>, waker: &Waker, event: LinkEvent) {
    if tx.send(event).is_ok() {
        waker();
    }
}

fn link_thread(
    cmd_rx: commands::UnboundedReceiver<LinkCmd>,
    event_tx: mpsc::Sender<LinkEvent>,
    waker: Waker,
) {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(run_link(cmd_rx, event_tx, waker)),
        Err(e) => emit(&event_tx, &waker, failed(format!("connection worker: {e}"))),
    }
}

fn failed(detail: String) -> LinkEvent {
    LinkEvent::Closed { detail, code: None }
}

const WRITE_LIMIT: Duration = Duration::from_secs(5);

async fn run_link(
    mut commands: commands::UnboundedReceiver<LinkCmd>,
    mut events: mpsc::Sender<LinkEvent>,
    waker: Waker,
) {
    let mut socket: Option<Socket> = None;
    loop {
        let cmd = if let Some(sock) = socket.as_mut() {
            tokio::select! {
                cmd = commands.recv() => cmd,
                frame = sock.next() => {
                    let closed = match frame {
                        Some(Ok(Message::Text(text))) => {
                            if let Ok(msg) = serde_json::from_str(&text) {
                                emit(&events, &waker, LinkEvent::Frame(msg));
                            }
                            continue;
                        }
                        Some(Ok(Message::Close(frame))) => {
                            // Flush tungstenite's automatic close reply.
                            let _ = timeout(WRITE_LIMIT, sock.flush()).await;
                            LinkEvent::Closed {
                                detail: frame.as_ref().map(|f| f.reason.to_string())
                                    .unwrap_or_else(|| "closed".to_owned()),
                                code: frame.map(|f| i64::from(u16::from(f.code))),
                            }
                        }
                        // The next read also flushes automatic pong replies.
                        Some(Ok(_)) => continue,
                        Some(Err(e)) => failed(format!("read failed: {e}")),
                        None => failed("closed".to_owned()),
                    };
                    emit(&events, &waker, closed);
                    socket = None;
                    continue;
                }
            }
        } else {
            commands.recv().await
        };
        if let Some(LinkCmd::Send(text)) = cmd {
            if let Some(sock) = socket.as_mut() {
                let error = match timeout(WRITE_LIMIT, sock.send(Message::Text(text.into()))).await
                {
                    Ok(Ok(())) => continue,
                    Ok(Err(e)) => format!("send failed: {e}"),
                    Err(_) => "send timed out".to_owned(),
                };
                emit(&events, &waker, failed(error));
                socket = None;
            }
            continue;
        }
        // Connect replaces an existing socket. Process earlier sends (including
        // bye) first, even when the UI has already dropped its handle.
        if let Some(mut old) = socket.take() {
            let _ = timeout(WRITE_LIMIT, old.close(None)).await;
        }
        match cmd {
            Some(LinkCmd::Connect {
                host,
                port,
                hello_json,
                events: next_events,
                cancelled,
            }) => {
                events = next_events;
                let result = tokio::select! {
                    biased;
                    _ = cancelled => continue,
                    result = dial(&host, port, hello_json) => result,
                };
                match result {
                    Ok(sock) => {
                        socket = Some(sock);
                        emit(&events, &waker, LinkEvent::Open);
                    }
                    Err(event) => emit(&events, &waker, event),
                }
            }
            Some(LinkCmd::Disconnect) => {}
            _ => break,
        }
    }
}

async fn dial(host: &str, port: u16, hello: String) -> Result<Socket, LinkEvent> {
    // A retired probe can finish on the blocking pool without delaying
    // the replacement dial or opening a WebSocket for the old room.
    let probe_host = host.to_owned();
    tokio::task::spawn_blocking(move || probe_health(&probe_host, port))
        .await
        .map_err(|e| failed(format!("health worker: {e}")))?
        .map_err(|HealthFail { code, message }| LinkEvent::Refused { code, message })?;
    let connect = async {
        let tcp = TcpStream::connect((host, port)).await?;
        tcp.set_nodelay(true)?;
        let authority = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        client_async(format!("ws://{authority}:{port}/sync"), tcp).await
    };
    let (mut socket, _) = timeout(Duration::from_secs(10), connect)
        .await
        .map_err(|_| failed("connect timed out".to_owned()))?
        .map_err(|e| failed(format!("connect failed: {e}")))?;
    timeout(WRITE_LIMIT, socket.send(Message::Text(hello.into())))
        .await
        .map_err(|_| failed("hello timed out".to_owned()))?
        .map_err(|e| failed(format!("hello failed: {e}")))?;
    Ok(socket)
}

/// Test double: queued inbound events, recorded outbound frames.
pub struct FakeLink {
    inbound: VecDeque<LinkEvent>,
    pub sent: Vec<ClientMsg>,
    pub connects: Vec<(String, u16, ClientMsg)>,
    open: bool,
    pub disconnects: usize,
}

impl Default for FakeLink {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeLink {
    pub fn new() -> Self {
        Self {
            inbound: VecDeque::new(),
            sent: Vec::new(),
            connects: Vec::new(),
            open: false,
            disconnects: 0,
        }
    }

    /// Queue an inbound event for the next `poll_events`.
    pub fn push(&mut self, event: LinkEvent) {
        self.inbound.push_back(event);
    }

    pub fn push_frame(&mut self, msg: ServerMsg) {
        self.push(LinkEvent::Frame(msg));
    }
}

impl Link for FakeLink {
    fn poll_events(&mut self) -> Vec<LinkEvent> {
        let out: Vec<LinkEvent> = self.inbound.drain(..).collect();
        for event in &out {
            match event {
                LinkEvent::Open => self.open = true,
                LinkEvent::Closed { .. } | LinkEvent::Refused { .. } => self.open = false,
                LinkEvent::Frame(_) => {}
            }
        }
        out
    }

    fn send(&mut self, msg: &ClientMsg) {
        self.sent.push(msg.clone());
    }

    fn connect(&mut self, host: &str, port: u16, hello: &ClientMsg) {
        self.connects.push((host.to_owned(), port, hello.clone()));
        self.open = true;
    }

    fn disconnect(&mut self) {
        self.open = false;
        self.disconnects += 1;
    }

    fn is_open(&self) -> bool {
        self.open
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starsync_core::{Caps, ClientMsg, HelloMessage, User};

    #[test]
    fn fake_link_records_sends_connects_and_queues_events() {
        let mut link = FakeLink::new();
        let hello = ClientMsg::Hello(HelloMessage {
            secret: "pw".to_owned(),
            user: User {
                name: "Rune".to_owned(),
                ..User::default()
            },
            caps: Caps {
                source: true,
                resolve: true,
                jellyfin: false,
            },
            ..HelloMessage::default()
        });
        link.connect("127.0.0.1", 18082, &hello);
        assert!(link.is_open());
        assert_eq!(link.connects.len(), 1);
        assert_eq!(link.connects[0].0, "127.0.0.1");
        assert_eq!(link.connects[0].1, 18082);

        link.send(&ClientMsg::Play);
        assert_eq!(link.sent, vec![ClientMsg::Play]);

        link.push_frame(ServerMsg::Pong(starsync_core::PongMessage {
            client_ms: 1,
            server_ms: 2,
        }));
        let events = link.poll_events();
        assert_eq!(events.len(), 1);
        assert!(link.poll_events().is_empty(), "drained");

        link.disconnect();
        assert!(!link.is_open());
        assert_eq!(link.disconnects, 1);
    }

    #[test]
    fn retired_dial_cannot_reopen_or_close_its_replacement() {
        let (cmd_tx, mut commands) = commands::unbounded_channel();
        let mut link = WsLink {
            cmd_tx,
            event_rx: mpsc::channel().1,
            cancel_dial: None,
            open: false,
            join: None,
        };
        let hello = ClientMsg::Hello(HelloMessage::default());
        link.connect("localhost", 1, &hello);
        let LinkCmd::Connect { events, mut cancelled, .. } = commands.try_recv().unwrap() else {
            panic!("missing first dial");
        };
        events.send(LinkEvent::Open).unwrap();
        link.disconnect();
        assert!(cancelled.try_recv().is_err_and(|e| e == tokio::sync::oneshot::error::TryRecvError::Closed));
        assert!(link.poll_events().is_empty());
        assert!(!link.is_open());
        assert!(matches!(commands.try_recv(), Ok(LinkCmd::Disconnect)));
        link.connect("localhost", 2, &hello);
        let LinkCmd::Connect { events: current, .. } = commands.try_recv().unwrap() else {
            panic!("missing second dial");
        };
        current.send(LinkEvent::Open).unwrap();
        assert!(events.send(failed("old socket".into())).is_err());
        assert_eq!(link.poll_events(), vec![LinkEvent::Open]);
        assert!(link.is_open());
    }

    #[test]
    fn ws_link_disconnect_is_quiet_without_a_server() {
        // No dial: constructing and dropping must not hang or panic.
        let waker: Waker = Arc::new(|| {});
        let mut link = WsLink::new(waker);
        assert!(link.poll_events().is_empty());
        assert!(!link.is_open());
        link.disconnect();
    }

    #[test]
    fn replacement_dial_does_not_wait_for_stalled_health_probe() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut link = WsLink::new(Arc::new(|| {}));
        let hello = ClientMsg::Hello(HelloMessage::default());
        link.connect("127.0.0.1", port, &hello);
        let (mut stalled, _) = listener.accept().unwrap();
        stalled.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert!(stalled.read(&mut [0; 1024]).unwrap() > 0);
        link.disconnect();
        link.connect("127.0.0.1", port, &hello);
        listener.set_nonblocking(true).unwrap();
        let start = std::time::Instant::now();
        while listener.accept().is_err() {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(link.poll_events().iter().all(|event| !matches!(event, LinkEvent::Open)));
    }

    #[test]
    fn quiet_peer_receives_burst_in_order_before_shutdown() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut link = WsLink::new(Arc::new(|| {}));
        link.connect(
            "127.0.0.1",
            port,
            &ClientMsg::Hello(HelloMessage::default()),
        );
        let (mut health, _) = listener.accept().unwrap();
        let mut buf = [0; 1024];
        assert!(health.read(&mut buf).unwrap() > 0);
        write!(health, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{{\"ok\":true,\"proto\":17,\"protoMin\":17,\"protoMax\":17}}").unwrap();
        drop(health);
        listener.set_nonblocking(true).unwrap();
        let start = std::time::Instant::now();
        let tcp = loop {
            if let Ok((tcp, _)) = listener.accept() {
                break tcp;
            }
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "{:?}",
                link.poll_events()
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        tcp.set_nonblocking(false).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut peer = tungstenite::accept(tcp).unwrap();
        assert!(peer.read().unwrap().is_text());
        let start = std::time::Instant::now();
        for client_ms in 0..12 {
            link.send(&ClientMsg::Ping(starsync_core::PingMessage { client_ms }));
        }
        drop(link);
        for i in 0..12 {
            let message = peer.read().unwrap();
            let value: serde_json::Value =
                serde_json::from_str(message.to_text().unwrap()).unwrap();
            assert_eq!(value["c"], i);
        }
        assert!(start.elapsed() < Duration::from_millis(500));
    }
}
