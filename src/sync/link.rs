//! The server link: a `Link` trait (so every consumer above it is
//! testable without sockets) and its real implementation, a blocking
//! tungstenite socket on a dedicated thread.
//!
//! Events flow thread -> UI over an mpsc queue; the UI side drains them
//! in `poll_events` and is woken via the Rune `Waker`. Commands (connect,
//! frames to send, disconnect) flow UI -> thread over a second mpsc.
//! The thread loops with a ~100 ms socket read timeout so it notices
//! commands and shutdown promptly. Its connect sequence is: `/health`
//! probe (version gate, see `connection::probe_health`) -> TCP/WebSocket
//! handshake -> hello. A health refusal is reported as
//! `LinkEvent::Refused`, never as a dial.
//!
//! Plain `ws://` only (no TLS): the hosted server speaks ws; a `wss://`
//! address is a later slice.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use rune::Waker;
use starsync_core::{ClientMsg, ServerMsg};
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::client::ClientHandshake;
use tungstenite::protocol::{Message, WebSocket};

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
    },
    Send(String),
    Disconnect,
    /// The handle is gone: finish queued commands, close the socket, exit.
    Shutdown,
}

type Socket = WebSocket<TcpStream>;

/// Real transport: one blocking tungstenite socket on its own thread.
pub struct WsLink {
    cmd_tx: mpsc::Sender<LinkCmd>,
    event_rx: mpsc::Receiver<LinkEvent>,
    open: bool,
    join: Option<JoinHandle<()>>,
}

impl WsLink {
    pub fn new(waker: Waker) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<LinkCmd>();
        let (event_tx, event_rx) = mpsc::channel::<LinkEvent>();
        let join = std::thread::Builder::new()
            .name("starsync-link".to_owned())
            .spawn(move || link_thread(cmd_rx, event_tx, waker))
            .ok();
        Self {
            cmd_tx,
            event_rx,
            open: false,
            join,
        }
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
        self.open = false;
        if let Ok(hello_json) = serde_json::to_string(hello) {
            let _ = self.cmd_tx.send(LinkCmd::Connect {
                host: host.to_owned(),
                port,
                hello_json,
            });
        }
    }

    fn disconnect(&mut self) {
        self.open = false;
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
        // thread that may sit in a read timeout or a dial.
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
    cmd_rx: mpsc::Receiver<LinkCmd>,
    event_tx: mpsc::Sender<LinkEvent>,
    waker: Waker,
) {
    let mut socket: Option<Socket> = None;
    loop {
        match &mut socket {
            None => {
                // Idle: wait for a connect (or shutdown / stray sends).
                match cmd_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(LinkCmd::Connect {
                        host,
                        port,
                        hello_json,
                    }) => {
                        socket = dial(&event_tx, &waker, &host, port, &hello_json);
                    }
                    Ok(LinkCmd::Send(_)) => {} // nowhere to send yet
                    Ok(LinkCmd::Disconnect) => {}
                    Ok(LinkCmd::Shutdown) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            Some(sock) => {
                // Drain outbound frames first…
                let mut disconnected = false;
                let mut shutdown = false;
                if let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        LinkCmd::Send(text) => {
                            if let Err(e) = sock
                                .write(Message::Text(text.into()))
                                .and_then(|_| sock.flush())
                            {
                                emit(
                                    &event_tx,
                                    &waker,
                                    LinkEvent::Closed {
                                        detail: format!("send failed: {e}"),
                                        code: None,
                                    },
                                );
                                disconnected = true;
                            }
                        }
                        LinkCmd::Disconnect => disconnected = true,
                        LinkCmd::Shutdown => {
                            disconnected = true;
                            shutdown = true;
                        }
                        LinkCmd::Connect { .. } => {
                            // A fresh dial supersedes: drop and redial by
                            // requeueing is overkill — close and let the
                            // idle branch take the next Connect.
                            disconnected = true;
                        }
                    }
                }
                if disconnected {
                    let _ = sock.close(None);
                    socket = None;
                    if shutdown {
                        break;
                    }
                    continue;
                }
                // …then one read (≤100 ms timeout on the TCP stream).
                match sock.read() {
                    Ok(Message::Text(text)) => {
                        if let Ok(msg) = serde_json::from_str::<ServerMsg>(&text) {
                            emit(&event_tx, &waker, LinkEvent::Frame(msg));
                        }
                        // Unparseable frames are dropped, as Dart does.
                    }
                    Ok(Message::Ping(payload)) => {
                        let _ = sock.write(Message::Pong(payload));
                    }
                    Ok(Message::Pong(_)) => {}
                    Ok(Message::Binary(_)) => {}
                    Ok(Message::Frame(_)) => {}
                    Ok(Message::Close(frame)) => {
                        emit(
                            &event_tx,
                            &waker,
                            LinkEvent::Closed {
                                detail: frame
                                    .as_ref()
                                    .map(|f| f.reason.to_string())
                                    .unwrap_or_else(|| "closed".to_owned()),
                                code: frame.map(|f| i64::from(u16::from(f.code))),
                            },
                        );
                        socket = None;
                    }
                    Err(tungstenite::Error::Io(e))
                        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(tungstenite::Error::ConnectionClosed) => {
                        socket = None;
                    }
                    Err(e) => {
                        emit(
                            &event_tx,
                            &waker,
                            LinkEvent::Closed {
                                detail: format!("read failed: {e}"),
                                code: None,
                            },
                        );
                        socket = None;
                    }
                }
            }
        }
    }
}

/// Health gate, then the WebSocket handshake, then the hello.
fn dial(
    event_tx: &mpsc::Sender<LinkEvent>,
    waker: &Waker,
    host: &str,
    port: u16,
    hello_json: &str,
) -> Option<Socket> {
    if let Err(HealthFail { code, message }) = probe_health(host, port) {
        emit(
            event_tx,
            waker,
            LinkEvent::Refused { code, message },
        );
        return None;
    }
    let url = format!("ws://{host}:{port}/sync");
    let request = match url.as_str().into_client_request() {
        Ok(request) => request,
        Err(e) => {
            emit(
                event_tx,
                waker,
                LinkEvent::Closed {
                    detail: format!("bad address: {e}"),
                    code: None,
                },
            );
            return None;
        }
    };
    // Our own TCP stream (100 ms read timeout for the command loop),
    // handshake done by hand: `client::connect` hides the stream.
    let tcp = match TcpStream::connect((host, port)) {
        Ok(tcp) => tcp,
        Err(e) => {
            emit(
                event_tx,
                waker,
                LinkEvent::Closed {
                    detail: format!("connect failed: {e}"),
                    code: None,
                },
            );
            return None;
        }
    };
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
    // Generous timeout until the handshake completes: the 100 ms
    // poll timeout (set after, below) would abort slow internet
    // handshakes — a 119 ms RTT to the real server was enough to
    // trip it live, and tungstenite reports that starved read as
    // Interrupted (retry), not failure.
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
    let mut mid = match ClientHandshake::<TcpStream>::start(tcp, request, None) {
        Err(e) => {
            emit(
                event_tx,
                waker,
                LinkEvent::Closed {
                    detail: format!("connect failed: {e}"),
                    code: None,
                },
            );
            return None;
        }
        Ok(mid) => mid,
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut sock = loop {
        match mid.handshake() {
            Ok((sock, _response)) => break sock,
            Err(tungstenite::handshake::HandshakeError::Interrupted(m)) => {
                if std::time::Instant::now() >= deadline {
                    emit(
                        event_tx,
                        waker,
                        LinkEvent::Closed {
                            detail: "connect failed: handshake interrupted".to_owned(),
                            code: None,
                        },
                    );
                    return None;
                }
                mid = m;
            }
            Err(tungstenite::handshake::HandshakeError::Failure(e)) => {
                emit(
                    event_tx,
                    waker,
                    LinkEvent::Closed {
                        detail: format!("connect failed: {e}"),
                        code: None,
                    },
                );
                return None;
            }
        }
    };
    let _ = sock.get_ref().set_read_timeout(Some(Duration::from_millis(100)));
    if let Err(e) = sock
        .write(Message::Text(hello_json.to_owned().into()))
        .and_then(|_| sock.flush())
    {
        emit(
            event_tx,
            waker,
            LinkEvent::Closed {
                detail: format!("hello failed: {e}"),
                code: None,
            },
        );
        return None;
    }
    emit(event_tx, waker, LinkEvent::Open);
    Some(sock)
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
    fn ws_link_disconnect_is_quiet_without_a_server() {
        // No dial: constructing and dropping must not hang or panic.
        let waker: Waker = Arc::new(|| {});
        let mut link = WsLink::new(waker);
        assert!(link.poll_events().is_empty());
        assert!(!link.is_open());
        link.disconnect();
    }

    #[test]
    fn tcp_stream_read_timeout_helper_compiles() {
        use std::io::Read;
        // The read-timeout plumbing `dial` relies on (100 ms loop).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut buf = [0u8; 1];
        let mut stream = stream;
        assert_eq!(
            stream.read(&mut buf).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }
}
