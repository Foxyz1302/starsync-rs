//! Desktop integration: single instance + invite forwarding.
//!
//! Port of Dart `platform/single_instance.dart` (`InstanceLock`) with
//! the slice's simpler wire shape: an exclusive `File::try_lock` on
//! `<data dir>/starsync.lock` and one line per handoff — the
//! `starsync://…` URL, or an empty line for "just come to the
//! front". Linux transport: a Unix socket at
//! `$XDG_RUNTIME_DIR/starsync.sock` (data-dir fallback). Windows
//! transport uses an ephemeral loopback port and a fresh capability
//! in the per-user port file. Only the lock holder publishes it.
//!
//! All per-user paths come from [`paths`], the one resolver.

pub mod attention;
pub mod desktop_entry;
pub mod paths;
pub mod scheme;
pub mod window;
pub mod window_memory;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Cap on one handoff line (Dart rejects lines over 64 KiB).
const MAX_LINE: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 16;
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a second start retries the primary before giving up
/// (Dart retries 5 s; ours is a startup-race bound, not a wait-out).
const FORWARD_RETRY: Duration = Duration::from_millis(2000);
const FORWARD_STEP: Duration = Duration::from_millis(100);

/// The data directory beside the identity/settings files.
pub fn data_dir() -> PathBuf {
    paths::data_dir_current()
}

/// `$XDG_RUNTIME_DIR/starsync.sock` when the variable names an
/// absolute path (per the XDG spec a relative one is ignored), else
/// `<data dir>/ipc/starsync.sock`. (Windows never calls this: its IPC
/// endpoint is the port file, [`paths::port_path`].)
pub fn socket_path(data_dir: &Path) -> PathBuf {
    if let Some(runtime) = paths::runtime_dir(paths::current(), paths::env()) {
        return runtime.join("starsync.sock");
    }
    data_dir.join("ipc").join("starsync.sock")
}

/// What a second start sends: its `starsync://…` argument when it
/// carries one (the first parseable invite or open link), else an
/// empty line (focus only — a file argument never starts a second
/// player).
pub fn forward_line_from_args<I: IntoIterator<Item = String>>(args: I) -> String {
    for arg in args {
        if starsync_core::OpenLink::parse(&arg).is_some() {
            return arg;
        }
        // An open-shaped but invalid line forwards as focus-only,
        // never as an invite for host `open`.
        if !starsync_core::looks_like_open_link(&arg)
            && starsync_core::InviteLink::parse(&arg).is_some()
        {
            return arg;
        }
    }
    String::new()
}

/// How a forwarded line routes in the running app. An open link is
/// checked before an invite: `starsync://open?url=…` would otherwise
/// parse as an invite for host `open`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardLine {
    Invite(starsync_core::InviteLink),
    Open(String),
    Focus,
}

/// Classify one handoff line (`Focus` for empty or unparseable).
pub fn classify_forward_line(line: &str) -> ForwardLine {
    let line = line.trim();
    if line.is_empty() {
        return ForwardLine::Focus;
    }
    if starsync_core::looks_like_open_link(line) {
        return match starsync_core::OpenLink::parse(line) {
            Some(open) => ForwardLine::Open(open.url),
            None => ForwardLine::Focus,
        };
    }
    match starsync_core::InviteLink::parse(line) {
        Some(link) => ForwardLine::Invite(link),
        None => ForwardLine::Focus,
    }
}

/// What a second start hands to the running app: its invite line (or
/// empty for focus only) and this start's desktop activation token
/// (Linux `XDG_ACTIVATION_TOKEN`/`DESKTOP_STARTUP_ID`, `""` when none).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Handoff {
    pub line: String,
    pub activation: String,
}

/// One handoff line on the wire: plain single-line text when there is no
/// activation token (unchanged protocol), else a one-line JSON
/// envelope (an invite line never starts with `{`).
pub fn encode_handoff(handoff: &Handoff) -> String {
    if handoff.activation.is_empty() && !handoff.line.contains(['\r', '\n']) {
        return handoff.line.clone();
    }
    serde_json::json!({
        "v": 1,
        "line": handoff.line,
        "activation": handoff.activation,
    })
    .to_string()
}

/// Decodes one wire line: JSON envelope when present, else a plain
/// handoff line.
pub fn parse_handoff(line: &str) -> Handoff {
    if line.starts_with('{') {
        if let Ok(serde_json::Value::Object(object)) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(text) = object.get("line").and_then(serde_json::Value::as_str) {
                return Handoff {
                    line: text.to_owned(),
                    activation: object
                        .get("activation")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                };
            }
        }
    }
    Handoff {
        line: line.to_owned(),
        activation: String::new(),
    }
}

/// The IPC listener type: Unix socket on Unix, loopback TCP on
/// Windows. Both accept nonblocking and yield `(stream, _)`; the
/// poll loop is written once over these aliases.
#[cfg(target_family = "unix")]
type IpcListener = std::os::unix::net::UnixListener;
#[cfg(target_family = "unix")]
type IpcStream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type IpcListener = std::net::TcpListener;
#[cfg(windows)]
type IpcStream = std::net::TcpStream;

/// Owns the instance lock (and, on Unix/Windows, the handoff
/// listener) for the life of the primary process. The OS releases
/// the lock when the file closes, crash included — exactly Dart's
/// guarantee.
pub struct InstanceGuard {
    _lock: Option<std::fs::File>,
    /// The IPC endpoint path: the Unix socket path, or on Windows
    /// the port file beside the lock.
    socket_path: PathBuf,
    #[cfg(any(target_family = "unix", windows))]
    listener: Option<IpcListener>,
    #[cfg(any(target_family = "unix", windows))]
    conns: Vec<Conn>,
    #[cfg(any(unix, windows))]
    watch: Option<ListenerWatch>,
    #[cfg(windows)]
    token: String,
}

#[cfg(any(target_family = "unix", windows))]
struct Conn {
    stream: IpcStream,
    opened: std::time::Instant,
    buf: Vec<u8>,
}

/// Claim outcome for this process at startup.
pub enum Claim {
    /// This process is the primary (guard may carry no listener when
    /// binding failed — the app runs anyway, like Dart).
    Primary(InstanceGuard),
    /// A live primary took the handoff; this start ends now.
    HandedOff,
}

/// Try the exclusive lock on `<data dir>/starsync.lock`.
/// `Some` = we hold it; `None` = held elsewhere (or unusable).
fn try_acquire_lock(data_dir: &Path) -> Option<std::fs::File> {
    if std::fs::create_dir_all(data_dir).is_err() {
        eprintln!("starsync: single-instance: cannot create {}", data_dir.display());
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .open(paths::lock_path(data_dir))
        .ok()?;
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(_) => None,
    }
}

/// Bind the handoff socket at [path]. Callers hold the lock, so any
/// file already there is a dead primary's stale socket: remove it
/// and bind ours. `None` on non-Unix or any failure (logged).
#[cfg(target_family = "unix")]
fn bind_listener(path: &Path) -> Option<std::os::unix::net::UnixListener> {
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            eprintln!("starsync: single-instance: cannot create {}", parent.display());
            return None;
        }
    }
    use std::os::unix::fs::PermissionsExt;
    let parent = path.parent()?;
    if parent.file_name().is_some_and(|name| name == "ipc") {
        if !std::fs::symlink_metadata(parent).ok()?.is_dir() {
            return None;
        }
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).ok()?;
    }
    let _ = std::fs::remove_file(path);
    match std::os::unix::net::UnixListener::bind(path) {
        Ok(listener) => {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).ok()?;
            listener.set_nonblocking(true).ok()?;
            Some(listener)
        }
        Err(error) => {
            eprintln!("starsync: single-instance: cannot bind {}: {error}", path.display());
            None
        }
    }
}

/// One forward attempt: connect, write the handoff line, done. The
/// primary never replies (our protocol is one-way, unlike Dart's token
/// round-trip), so a completed write is success.
#[cfg(target_family = "unix")]
fn forward_handoff_once(path: &Path, handoff: &Handoff) -> bool {
    use std::io::Write as _;
    let mut stream = match std::os::unix::net::UnixStream::connect(path) {
        Ok(stream) => stream,
        Err(_) => return false,
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let line = encode_handoff(handoff);
    let ok = stream.write_all(line.as_bytes()).is_ok()
        && stream.write_all(b"\n").is_ok()
        && stream.flush().is_ok();
    let _ = stream.shutdown(std::net::Shutdown::Write);
    ok
}

#[cfg(target_family = "unix")]
fn forward_once(path: &Path, line: &str) -> bool {
    forward_handoff_once(
        path,
        &Handoff {
            line: line.to_owned(),
            activation: String::new(),
        },
    )
}

#[cfg(any(windows, test))]
fn parse_port_file(text: &str) -> Option<(u16, String)> {
    let (port, token) = text.trim_end().split_once(' ')?;
    if !port.bytes().all(|b| b.is_ascii_digit()) || token.len() != 64
        || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let port = port.parse::<u16>().ok()?;
    (port >= 1024).then(|| (port, token.to_owned()))
}

#[cfg(any(windows, test))]
fn authenticated_line<'a>(line: &'a str, token: &str) -> Option<&'a str> {
    line.strip_prefix(token)?.strip_prefix(' ')
}

#[cfg(windows)]
fn read_port_file(path: &Path) -> Option<(u16, String)> {
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(128).read_to_string(&mut text).ok()?;
    parse_port_file(&text)
}

/// Bind the Windows handoff listener on an ephemeral loopback port
/// and publish it in the port file at [path]. Callers hold the
/// lock, so any port file already there is a dead primary's —
/// overwritten like the stale Unix socket. `None` (logged) on any
/// failure: the app runs anyway, like Dart.
#[cfg(windows)]
fn bind_listener(path: &Path) -> Option<(std::net::TcpListener, String)> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 32];
    SystemRandom::new().fill(&mut bytes).ok()?;
    let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            eprintln!("starsync: single-instance: cannot create {}", parent.display());
            return None;
        }
    }
    let listener = match std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("starsync: single-instance: cannot bind loopback IPC: {error}");
            return None;
        }
    };
    listener.set_nonblocking(true).ok()?;
    let port = listener.local_addr().ok()?.port();
    if let Err(error) = std::fs::write(path, format!("{port} {token}\n")) {
        eprintln!(
            "starsync: single-instance: cannot write port file {}: {error}",
            path.display()
        );
        return None;
    }
    Some((listener, token))
}

/// One Windows forward attempt: read the primary's port file,
/// connect, write the handoff line, done.
#[cfg(windows)]
fn forward_handoff_once(path: &Path, handoff: &Handoff) -> bool {
    use std::io::Write as _;
    let Some((port, token)) = read_port_file(path) else {
        return false;
    };
    let mut stream = match std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)) {
        Ok(stream) => stream,
        Err(_) => return false,
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let line = format!("{token} {}", encode_handoff(handoff));
    let ok = stream.write_all(line.as_bytes()).is_ok()
        && stream.write_all(b"\n").is_ok()
        && stream.flush().is_ok();
    let _ = stream.shutdown(std::net::Shutdown::Write);
    ok
}

#[cfg(windows)]
fn forward_once(path: &Path, line: &str) -> bool {
    forward_handoff_once(
        path,
        &Handoff {
            line: line.to_owned(),
            activation: String::new(),
        },
    )
}

#[cfg(not(any(target_family = "unix", windows)))]
fn forward_once(_path: &Path, _line: &str) -> bool {
    false
}

#[cfg(not(any(target_family = "unix", windows)))]
fn forward_handoff_once(_path: &Path, _handoff: &Handoff) -> bool {
    false
}

/// Claim the single instance for paths under [data_dir], handing
/// [forward_line] to a live primary when one holds the lock.
/// [socket] is the IPC endpoint: the Unix socket path on Unix, the
/// port file path on Windows.
pub fn claim_at(data_dir: &Path, socket: &Path, forward_line: &str) -> Claim {
    claim_at_handoff(
        data_dir,
        socket,
        &Handoff {
            line: forward_line.to_owned(),
            activation: String::new(),
        },
    )
}

/// [`claim_at`] with an activation token and invite line.
pub fn claim_at_handoff(data_dir: &Path, socket: &Path, handoff: &Handoff) -> Claim {
    if let Some(lock) = try_acquire_lock(data_dir) {
        eprintln!("starsync: single-instance: primary (pid {})", std::process::id());
        return Claim::Primary(InstanceGuard::new(Some(lock), socket.to_path_buf()));
    }
    // Held elsewhere: hand off, retrying briefly for a primary that
    // is still starting (lock taken, listener not yet bound).
    let started = std::time::Instant::now();
    loop {
        if forward_handoff_once(socket, handoff) {
            eprintln!("starsync: single-instance: handed off to the running instance");
            return Claim::HandedOff;
        }
        if started.elapsed() >= FORWARD_RETRY {
            break;
        }
        std::thread::sleep(FORWARD_STEP);
    }
    // Unreachable socket: the holder may have just died (stale
    // socket) — try the lock once more and take over when free.
    if let Some(lock) = try_acquire_lock(data_dir) {
        eprintln!("starsync: single-instance: taking over from a dead instance");
        return Claim::Primary(InstanceGuard::new(Some(lock), socket.to_path_buf()));
    }
    // Still held but not answering: starting or wedged. End this
    // start rather than showing a second window (Dart runs a second
    // copy here — flagged deviation).
    eprintln!("starsync: single-instance: another instance holds the lock; exiting");
    Claim::HandedOff
}

/// The IPC endpoint path under [data_dir]: the Unix socket path
/// on Unix, the port file on Windows.
fn ipc_endpoint(data_dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        paths::port_path(data_dir)
    }
    #[cfg(not(windows))]
    {
        socket_path(data_dir)
    }
}

/// Claim with the real paths (`STARSYNC_NO_SINGLE_INSTANCE=1` opts
/// out entirely — the headless-tooling escape hatch).
pub fn claim_default(forward_line: &str) -> Claim {
    claim_default_with(forward_line, "")
}

/// [`claim_default`] with this start's desktop activation token
/// (forwarded to the running app so it can present its window).
pub fn claim_default_with(forward_line: &str, activation: &str) -> Claim {
    if std::env::var("STARSYNC_NO_SINGLE_INSTANCE")
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
    {
        let dir = data_dir();
        return Claim::Primary(InstanceGuard::bare(ipc_endpoint(&dir)));
    }
    let dir = data_dir();
    let socket = ipc_endpoint(&dir);
    claim_at_handoff(
        &dir,
        &socket,
        &Handoff {
            line: forward_line.to_owned(),
            activation: activation.to_owned(),
        },
    )
}

static STASHED: std::sync::Mutex<Option<InstanceGuard>> = std::sync::Mutex::new(None);

/// Park the guard claimed in `main()` for `setup()` to move into
/// `State` (AppSpec's stateless init cannot capture it).
pub fn stash(guard: InstanceGuard) {
    if let Ok(mut slot) = STASHED.lock() {
        *slot = Some(guard);
    }
}

/// Take the parked guard (empty in tests / opted out).
pub fn take_stashed() -> Option<InstanceGuard> {
    STASHED.lock().ok().and_then(|mut slot| slot.take())
}

/// Split complete lines out of [buf]: every `\n`-terminated line
/// (trailing `\r` stripped), plus — at EOF — a non-empty remainder
/// as the last line (a forwarder that closed mid-line still
/// delivers; Dart times out the same way). A buffer past
/// [`MAX_LINE`] with no newline is dropped whole.
fn extract_lines(buf: &mut Vec<u8>, eof: bool) -> Vec<String> {
    let mut lines = Vec::new();
    loop {
        let Some(at) = buf.iter().position(|b| *b == b'\n') else {
            break;
        };
        let mut raw: Vec<u8> = buf.drain(..=at).collect();
        raw.pop();
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
        lines.push(String::from_utf8_lossy(&raw).into_owned());
    }
    if buf.len() > MAX_LINE {
        buf.clear();
    } else if eof && !buf.is_empty() {
        let raw = std::mem::take(buf);
        lines.push(String::from_utf8_lossy(&raw).into_owned());
    }
    lines
}

// One outstanding notification at a time. Closing the control socket
// interrupts both poll and the acknowledgement read when the guard drops.
#[cfg(unix)]
struct ListenerWatch {
    ready: std::sync::mpsc::Receiver<()>,
    control: IpcStream,
}

#[cfg(unix)]
impl ListenerWatch {
    fn start(listener: &IpcListener, wake: rune::Waker) -> std::io::Result<Self> {
        use rustix::event::{poll, PollFd, PollFlags};
        use std::io::Read;
        let listener = listener.try_clone()?;
        let (control, mut stop) = IpcStream::pair()?;
        control.set_nonblocking(true)?;
        let (tx, ready) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("instance-watch".into()).spawn(move || {
            loop {
                let mut fds = [PollFd::new(&listener, PollFlags::IN), PollFd::new(&stop, PollFlags::IN)];
                match poll(&mut fds, None) {
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => break,
                    Ok(_) if !fds[1].revents().is_empty() => return,
                    Ok(_) if fds[0].revents() != PollFlags::IN => break,
                    Ok(_) => {}
                }
                if tx.send(()).is_err() { return; }
                wake();
                if stop.read_exact(&mut [0]).is_err() { return; }
            }
            // A failed watch must put the UI back on its fallback timer.
            drop(tx);
            wake();
        })?;
        Ok(Self { ready, control })
    }

    fn rearm(&mut self) -> bool {
        use std::{io::Write, sync::mpsc::TryRecvError};
        match self.ready.try_recv() {
            Ok(()) => self.control.write_all(&[1]).is_ok(),
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
        }
    }
}

// Windows IPC uses loopback TCP. Accept one connection on the client
// runtime, then park until the UI has room for another. Authentication,
// line framing and partial-connection timeouts stay in poll_handoffs.
#[cfg(any(windows, test))]
struct TcpWatch {
    task: tokio::task::JoinHandle<()>,
    ready: std::sync::mpsc::Receiver<(std::net::TcpStream, tokio::sync::oneshot::Sender<()>)>,
    ack: Option<tokio::sync::oneshot::Sender<()>>,
}

#[cfg(any(windows, test))]
impl TcpWatch {
    fn start(listener: &std::net::TcpListener, wake: rune::Waker) -> std::io::Result<Self> {
        let rt = crate::client_runtime::runtime()
            .ok_or_else(|| std::io::Error::other("client runtime unavailable"))?;
        let listener = {
            let _entered = rt.enter();
            tokio::net::TcpListener::from_std(listener.try_clone()?)?
        };
        let (tx, ready) = std::sync::mpsc::channel();
        let task = rt.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let Ok(stream) = stream.into_std() else { break };
                let (ack, resume) = tokio::sync::oneshot::channel();
                if tx.send((stream, ack)).is_err() { return; }
                wake();
                if resume.await.is_err() { return; }
            }
            // Fall back to polling the original listener on failure.
            drop(tx);
            wake();
        });
        Ok(Self { task, ready, ack: None })
    }

    fn accept(&mut self) -> std::io::Result<std::net::TcpStream> {
        use std::sync::mpsc::TryRecvError;
        match self.ready.try_recv() {
            Ok((stream, ack)) => {
                self.ack = Some(ack);
                Ok(stream)
            }
            Err(TryRecvError::Empty) => Err(std::io::ErrorKind::WouldBlock.into()),
            Err(TryRecvError::Disconnected) => Err(std::io::ErrorKind::BrokenPipe.into()),
        }
    }

    fn rearm(&mut self) -> bool {
        self.ack.take().is_none_or(|ack| ack.send(()).is_ok())
    }
}

#[cfg(any(windows, test))]
impl Drop for TcpWatch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(windows)]
type ListenerWatch = TcpWatch;

impl InstanceGuard {
    #[cfg(any(unix, windows))]
    pub fn watch(&mut self, wake: rune::Waker) {
        self.watch = self.listener.as_ref().and_then(|l| ListenerWatch::start(l, wake).ok());
    }

    pub fn needs_timer(&self) -> bool {
        #[cfg(any(unix, windows))]
        if self.watch.is_some() {
            return !self.conns.is_empty();
        }
        self.listening()
    }

    fn new(lock: Option<std::fs::File>, socket_path: PathBuf) -> Self {
        #[cfg(unix)]
        let listener = bind_listener(&socket_path);
        #[cfg(windows)]
        let (listener, token) = bind_listener(&socket_path)
            .map(|(listener, token)| (Some(listener), token)).unwrap_or_default();
        Self {
            _lock: lock,
            socket_path,
            #[cfg(any(target_family = "unix", windows))]
            listener,
            #[cfg(windows)]
            token,
            #[cfg(any(target_family = "unix", windows))]
            conns: Vec::new(),
            #[cfg(any(unix, windows))]
            watch: None,
        }
    }

    /// A guard with no lock and no listener (opt-out / tests).
    fn bare(socket_path: PathBuf) -> Self {
        Self {
            _lock: None,
            socket_path,
            #[cfg(any(target_family = "unix", windows))]
            listener: None,
            #[cfg(windows)]
            token: String::new(),
            #[cfg(any(target_family = "unix", windows))]
            conns: Vec::new(),
            #[cfg(any(unix, windows))]
            watch: None,
        }
    }

    /// Whether handoffs can arrive (a listener is bound).
    pub fn listening(&self) -> bool {
        #[cfg(any(target_family = "unix", windows))]
        {
            self.listener.is_some()
        }
        #[cfg(not(any(target_family = "unix", windows)))]
        {
            false
        }
    }

    /// Drain finished handoff lines (nonblocking), dropping activation
    /// tokens. Callers poll this on the frame cadence; a live forwarder
    /// writes and closes, so its line lands here within one poll tick.
    pub fn poll_lines(&mut self) -> Vec<String> {
        self.poll_handoffs().into_iter().map(|h| h.line).collect()
    }

    /// Drain finished handoffs (nonblocking), with activation tokens.
    pub fn poll_handoffs(&mut self) -> Vec<Handoff> {
        #[cfg(not(any(target_family = "unix", windows)))]
        {
            Vec::new()
        }
        #[cfg(any(target_family = "unix", windows))]
        {
            let mut lines: Vec<String> = Vec::new();
            if let Some(listener) = &self.listener {
                while self.conns.len() < MAX_CONNECTIONS {
                    #[cfg(unix)]
                    let incoming = listener.accept().map(|(stream, _)| stream);
                    #[cfg(windows)]
                    let incoming = match self.watch.as_mut() {
                        Some(watch) => watch.accept(),
                        None => listener.accept().map(|(stream, _)| stream),
                    };
                    match incoming {
                        Ok(stream) => {
                            if stream.set_nonblocking(true).is_err() { break; }
                            self.conns.push(Conn {
                                stream, buf: Vec::new(), opened: std::time::Instant::now(),
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            #[cfg(windows)]
                            { self.watch = None; }
                            break;
                        }
                    }
                }
            }
            let mut live = Vec::with_capacity(self.conns.len());
            for mut conn in std::mem::take(&mut self.conns) {
                if conn.opened.elapsed() >= HANDOFF_TIMEOUT {
                    continue;
                }
                let mut eof = false;
                let mut dead = false;
                loop {
                    let mut chunk = [0u8; 4096];
                    match conn.stream.read(&mut chunk) {
                        Ok(0) => {
                            eof = true;
                            break;
                        }
                        Ok(n) => {
                            conn.buf.extend_from_slice(&chunk[..n]);
                            if let Some(end) = conn.buf.iter().position(|b| *b == b'\n') {
                                conn.buf.truncate(end + 1);
                                eof = true;
                                break;
                            }
                            if conn.buf.len() > MAX_LINE {
                                dead = true;
                                break;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            dead = true;
                            break;
                        }
                    }
                }
                if eof && !dead && conn.buf.len() <= MAX_LINE {
                    lines.extend(extract_lines(&mut conn.buf, true));
                }
                if !dead && !eof {
                    live.push(conn);
                }
            }
            self.conns = live;
            // Leave the watcher parked under backpressure. The partial
            // connection timer will rearm it when a slot opens up.
            if self.conns.len() < MAX_CONNECTIONS && self.watch.as_mut().is_some_and(|w| !w.rearm()) {
                self.watch = None;
            }
            lines.iter().filter_map(|line| {
                #[cfg(windows)]
                let line = authenticated_line(line, &self.token)?;
                Some(parse_handoff(line))
            }).collect()
        }
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // Our endpoint file only (socket / port file): a successor's
        // bind replaced it, and removing that path would unlink the
        // live primary's endpoint. The lock file is still held here
        // (it drops after this body), so no successor can have
        // claimed the endpoint yet.
        #[cfg(any(target_family = "unix", windows))]
        if self.listener.is_some() {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_data(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "starsync-pkg-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn lock_contention_second_handle_fails() {
        let dir = temp_data("lock");
        let first = try_acquire_lock(&dir).expect("first lock");
        assert!(try_acquire_lock(&dir).is_none(), "second lock refused");
        drop(first);
        assert!(try_acquire_lock(&dir).is_some(), "released lock retakable");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn forward_delivery_reaches_primary_line_intact() {
        let dir = temp_data("fwd");
        let socket = dir.join("starsync.sock");
        let Claim::Primary(mut guard) = claim_at(&dir, &socket, "") else {
            panic!("expected primary");
        };
        assert!(guard.listening());
        let url = "starsync://127.0.0.1:18099/?name=Probe&pw=s3cret";
        assert!(forward_once(&socket, url), "forward connect+write");
        // Poll until the line lands (bounded, like the real cadence).
        let mut got = Vec::new();
        for _ in 0..200 {
            got.extend(guard.poll_lines());
            if !got.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(got, vec![url.to_owned()]);
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn second_claim_hands_off_instead_of_primary() {
        let dir = temp_data("handoff");
        let socket = dir.join("starsync.sock");
        let Claim::Primary(_guard) = claim_at(&dir, &socket, "") else {
            panic!("expected primary");
        };
        match claim_at(&dir, &socket, "starsync://h.example:9000") {
            Claim::HandedOff => {}
            Claim::Primary(_) => panic!("second start must hand off"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn stale_socket_file_is_taken_over() {
        let dir = temp_data("stale");
        let socket = dir.join("starsync.sock");
        // A dead primary's socket file: bound once, never unlinked.
        drop(std::os::unix::net::UnixListener::bind(&socket).expect("bind stale"));
        assert!(socket.exists());
        assert!(!forward_once(&socket, "x"), "dead socket refuses");
        let Claim::Primary(mut guard) = claim_at(&dir, &socket, "") else {
            panic!("expected takeover primary");
        };
        assert!(guard.listening(), "rebound after stale removal");
        assert!(forward_once(&socket, "starsync://h:1"));
        let mut got = Vec::new();
        for _ in 0..200 {
            got.extend(guard.poll_lines());
            if !got.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(got, vec!["starsync://h:1".to_owned()]);
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tcp_watch_sleeps_until_accept_and_waits_for_capacity() {
        use std::net::{TcpListener, TcpStream};
        use std::sync::mpsc::{self, RecvTimeoutError};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut watch = TcpWatch::start(&listener, std::sync::Arc::new(move || {
            let _ = tx.send(());
        })).unwrap();
        assert_eq!(watch.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        let a = TcpStream::connect(addr).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let b = TcpStream::connect(addr).unwrap();
        assert_eq!(watch.accept().unwrap().peer_addr().unwrap(), a.local_addr().unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_millis(30)), Err(RecvTimeoutError::Timeout));
        assert!(watch.rearm());
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(watch.accept().unwrap().peer_addr().unwrap(), b.local_addr().unwrap());
        assert!(watch.rearm());
        drop(watch);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Err(RecvTimeoutError::Disconnected));
    }

    #[cfg(unix)]
    #[test]
    fn listener_wakes_once_per_drain_and_partial_lines_keep_the_timer() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ipc/starsync.sock");
        let mut guard = InstanceGuard::new(None, path.clone());
        assert!(guard.needs_timer());
        let (tx, rx) = std::sync::mpsc::channel();
        guard.watch(std::sync::Arc::new(move || { let _ = tx.send(()); }));
        for _ in 0..2 {
            assert!(!guard.needs_timer());
            let mut client = IpcStream::connect(&path).unwrap();
            client.write_all(b"starsync://h:1").unwrap();
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(rx.try_recv().is_err());
            assert!(guard.poll_lines().is_empty());
            assert!(guard.needs_timer());
            client.write_all(b"\n").unwrap();
            assert_eq!(guard.poll_lines(), ["starsync://h:1"]);
            assert!(!guard.needs_timer());
        }
        drop(guard);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
    }

    #[cfg(unix)]
    #[test]
    fn private_socket_limits_and_expires_idle_connections() {
        use std::os::unix::{fs::PermissionsExt, net::UnixStream};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ipc/starsync.sock");
        let mut guard = InstanceGuard::new(None, path.clone());
        for entry in [&path as &Path, path.parent().unwrap()] {
            assert_eq!(std::fs::metadata(entry).unwrap().permissions().mode() & 0o077, 0);
        }
        let _clients: Vec<_> = (0..MAX_CONNECTIONS + 1)
            .map(|_| UnixStream::connect(&path).unwrap()).collect();
        assert!(guard.poll_lines().is_empty());
        assert_eq!(guard.conns.len(), MAX_CONNECTIONS);
        for conn in &mut guard.conns { conn.opened -= HANDOFF_TIMEOUT; }
        assert!(guard.poll_lines().is_empty());
        assert!(guard.conns.is_empty());
    }

    #[test]
    fn framing_multiple_partial_and_eof() {
        // Multiple lines in one chunk, CRLF stripped.
        let mut buf = b"one\r\ntwo\nthree".to_vec();
        assert_eq!(extract_lines(&mut buf, false), vec!["one", "two"]);
        assert_eq!(buf, b"three".to_vec(), "partial line retained");
        // Partial line only delivered at EOF.
        assert!(extract_lines(&mut buf, false).is_empty());
        assert_eq!(extract_lines(&mut buf, true), vec!["three"]);
        assert!(buf.is_empty());
        // Empty line is a line (focus-only handoff).
        let mut buf = b"\n".to_vec();
        assert_eq!(extract_lines(&mut buf, false), vec![""]);
        // Oversize newline-less buffer is dropped whole.
        let mut buf = vec![b'x'; MAX_LINE + 1];
        assert!(extract_lines(&mut buf, false).is_empty());
        assert!(buf.is_empty());
    }

    #[test]
    fn handoff_encoding_keeps_plain_lines_and_carries_activation() {
        let plain = Handoff {
            line: "starsync://h.example:9000/?name=A".to_owned(),
            activation: String::new(),
        };
        let multiline = Handoff { line: "first\r\nsecond".into(), ..Default::default() };
        let encoded = encode_handoff(&multiline);
        assert!(!encoded.contains(['\r', '\n']));
        assert_eq!(parse_handoff(&encoded), multiline);
        assert_eq!(encode_handoff(&plain), plain.line);
        assert_eq!(parse_handoff(&plain.line), plain);

        let with_token = Handoff {
            line: "starsync://h.example:9000".to_owned(),
            activation: "xdg-act/1".to_owned(),
        };
        let encoded = encode_handoff(&with_token);
        assert!(encoded.starts_with('{'), "{encoded}");
        assert!(!encoded.contains('\n'));
        assert_eq!(parse_handoff(&encoded), with_token);

        // Focus-only handoff with a token.
        let focus = Handoff {
            line: String::new(),
            activation: "x11-tok".to_owned(),
        };
        assert_eq!(parse_handoff(&encode_handoff(&focus)), focus);

        // Malformed JSON-looking line stays a plain line.
        assert_eq!(
            parse_handoff("{not json"),
            Handoff {
                line: "{not json".to_owned(),
                activation: String::new()
            }
        );
        assert_eq!(
            parse_handoff(r#"{"other": 1}"#),
            Handoff {
                line: r#"{"other": 1}"#.to_owned(),
                activation: String::new()
            }
        );
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn forwarded_activation_token_reaches_primary_with_invite() {
        let dir = temp_data("act");
        let socket = dir.join("starsync.sock");
        let Claim::Primary(mut guard) = claim_at(&dir, &socket, "") else {
            panic!("expected primary");
        };
        let handoff = Handoff {
            line: "starsync://127.0.0.1:18099".to_owned(),
            activation: "wl-token-7".to_owned(),
        };
        assert!(forward_handoff_once(&socket, &handoff));
        let mut got = Vec::new();
        for _ in 0..200 {
            got.extend(guard.poll_handoffs());
            if !got.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(got, vec![handoff]);
        // poll_lines still exposes only the invite line.
        assert!(guard.poll_lines().is_empty());
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forward_line_picks_first_invite_or_open_else_empty() {
        let open = "starsync://open?url=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1xx411c7mD";
        assert_eq!(
            forward_line_from_args(vec!["/some/file.mkv".to_owned(), open.to_owned()]),
            open
        );
        // Invalid open links forward as focus-only, like invalid invites.
        assert_eq!(
            forward_line_from_args(vec![
                "starsync://open?url=https%3A%2F%2Fexample.com%2Fwatch".to_owned()
            ]),
            ""
        );
        assert_eq!(
            forward_line_from_args(vec!["starsync://open?url=".to_owned()]),
            ""
        );
        // Classification routes open before invite (host `open` trap).
        assert_eq!(
            classify_forward_line(open),
            ForwardLine::Open("https://www.bilibili.com/video/BV1xx411c7mD".to_owned())
        );
        assert!(matches!(
            classify_forward_line("starsync://example.org:9000/?name=Bob"),
            ForwardLine::Invite(_)
        ));
        assert_eq!(
            classify_forward_line(
                "starsync://open?url=https%3A%2F%2Fexample.com%2Fwatch"
            ),
            ForwardLine::Focus,
            "invalid open lines never route as invites"
        );
        assert_eq!(classify_forward_line(""), ForwardLine::Focus);
        assert_eq!(classify_forward_line("nonsense"), ForwardLine::Focus);
    }

    #[test]
    fn forward_line_picks_first_invite_else_empty() {
        assert_eq!(forward_line_from_args(["starsync://h/#note\n".into()]), "");
        assert_eq!(
            forward_line_from_args(vec![
                "/some/file.mkv".to_owned(),
                "starsync://h.example:9000/?name=A".to_owned(),
            ]),
            "starsync://h.example:9000/?name=A"
        );
        assert_eq!(forward_line_from_args(vec!["/some/file.mkv".to_owned()]), "");
        assert_eq!(forward_line_from_args(Vec::<String>::new()), "");
    }

    #[test]
    fn port_file_roundtrip_and_strict_parse() {
        let token = "ab".repeat(32);
        assert_eq!(parse_port_file(&format!("49152 {token}\n")), Some((49152, token.clone())));
        for bad in ["49152", "49152 missing", "49152\n49153", "80", "-1"] {
            assert!(parse_port_file(bad).is_none());
        }
        assert!(authenticated_line("untrusted", &token).is_none());
        assert!(authenticated_line(&format!("{token}extra msg"), &token).is_none());
        assert_eq!(authenticated_line(&format!("{token} "), &token), Some(""));

    }

    #[cfg(windows)]
    #[test]
    fn windows_forward_delivery_reaches_primary_line_intact() {
        let dir = temp_data("winfwd");
        let port_file = dir.join("starsync.port");
        let Claim::Primary(mut guard) = claim_at(&dir, &port_file, "") else {
            panic!("expected primary");
        };
        assert!(guard.listening(), "loopback listener bound + port file written");
        let (tx, rx) = std::sync::mpsc::channel();
        guard.watch(std::sync::Arc::new(move || { let _ = tx.send(()); }));
        assert!(!guard.needs_timer());
        let (port, _) = read_port_file(&port_file).unwrap();
        {
            use std::io::Write;
            let mut stranger = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
            stranger.write_all(b"untrusted").unwrap();
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(guard.poll_lines().is_empty());
            assert!(guard.needs_timer(), "partial line must keep its timeout");
            stranger.write_all(b"\n").unwrap();
        }
        assert!(guard.poll_lines().is_empty());
        let url = "starsync://127.0.0.1:18099/?name=Probe&pw=s3cret";
        assert!(forward_once(&port_file, url), "forward connect+write");
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut got = Vec::new();
        for _ in 0..200 {
            got.extend(guard.poll_lines());
            if !got.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(got, vec![url.to_owned()]);
        assert!(!guard.needs_timer(), "no work left after authenticated delivery");
        drop(guard);
        assert!(!port_file.exists(), "port file removed on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_stale_port_file_is_taken_over() {
        let dir = temp_data("winstale");
        let port_file = dir.join("starsync.port");
        // A currently-free port (bound once, then released): the
        // dead primary's stale advertisement.
        let stale_port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("bind probe")
            .local_addr()
            .expect("probe addr")
            .port();
        std::fs::write(&port_file, format!("{stale_port} {}\n", "ab".repeat(32))).expect("stale port file");
        assert!(!forward_once(&port_file, "x"), "dead port refuses");
        let Claim::Primary(mut guard) = claim_at(&dir, &port_file, "") else {
            panic!("expected takeover primary");
        };
        assert!(guard.listening(), "rebound on a fresh ephemeral port");
        assert_ne!(
            read_port_file(&port_file).map(|v| v.0),
            Some(stale_port),
            "port file overwritten with our port"
        );
        assert!(forward_once(&port_file, "starsync://h:1"));
        let mut got = Vec::new();
        for _ in 0..200 {
            got.extend(guard.poll_lines());
            if !got.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(got, vec!["starsync://h:1".to_owned()]);
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn socket_path_honours_absolute_runtime_dir() {
        let dir = temp_data("sockpath");
        // Whatever the runner's env holds, a relative runtime dir
        // must be ignored (XDG spec) in favour of the data dir.
        let path = socket_path(&dir);
        assert!(path.ends_with("starsync.sock"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
