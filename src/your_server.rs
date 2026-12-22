//! "Your server": the embedded Starsync server this app runs for its whole
//! life, plus the invite address helpers (Dart `session/your_server.dart`,
//! `state/server_isolate.dart`, `session/invite.dart`,
//! `session/public_address.dart`). Adapted in part from the MIT-licensed
//! rustysync desktop port (poland4000); checked against the Flutter app.
//!
//! The server runs on its own thread with its own tokio runtime, driven by
//! `starsync_server::serve` (the desktop hosting isolate's library form).
//! The UI thread stays synchronous: it sends control commands over a
//! tokio unbounded channel and drains [`ServerNotice`]s from a std mpsc in
//! its poll, waking through the Rune `Waker`.
//!
//! Address helpers are pure over injected interfaces/services so tests
//! pin the Dart classification (public VPN/LAN, fake-IP filter, bridge
//! filter, ordering).

use std::net::IpAddr;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE;
use ring::rand::{SecureRandom, SystemRandom};
use rune::Waker;
use starsync_server::serve::{
    ServeControl, ServeEvent, ServerFile, serve, serve_config_map,
};
use starsync_server_core::config::{AppConfig, JellyfinCredential};
use tokio::sync::mpsc as tokio_mpsc;

/// Where friends can reach the server while shared: the internet address
/// (once looked up) and this machine's; `None` when not shared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct InviteReach {
    pub(crate) public: Option<String>,
    pub(crate) local: Vec<String>,
    /// The internet lookup is still under way.
    pub(crate) looking: bool,
}

impl InviteReach {
    pub(crate) fn new(public: Option<String>, local: Vec<String>, looking: bool) -> Self {
        Self { public, local, looking }
    }

    /// True when the internet address is the router's, not this machine's:
    /// friends elsewhere get in only when the port is forwarded to it.
    pub(crate) fn forwarding(&self) -> bool {
        match &self.public {
            Some(p) => !self.local.contains(p),
            None => false,
        }
    }

    /// Every address, best first, each once: the internet one, then this
    /// machine's.
    pub(crate) fn choices(&self) -> Vec<InviteAddress> {
        let mut out = Vec::new();
        if let Some(p) = &self.public {
            out.push(InviteAddress {
                host: p.clone(),
                kind: address_kind(p),
            });
        }
        for l in &self.local {
            if Some(l) != self.public.as_ref() {
                out.push(InviteAddress {
                    host: l.clone(),
                    kind: address_kind(l),
                });
            }
        }
        out
    }

    /// The address an invite carries unless the user picks another: the
    /// internet one when known, else the best of this machine's.
    pub(crate) fn best(&self) -> Option<String> {
        self.choices().into_iter().next().map(|c| c.host)
    }
}

/// One address an invite can carry and where it works.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InviteAddress {
    pub(crate) host: String,
    pub(crate) kind: AddressKind,
}

/// Where an invite address works.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddressKind {
    /// The internet: anyone, when the port is open to them.
    Public,
    /// The same home network.
    Lan,
    /// A mesh VPN (Tailscale and the like): everyone on it.
    Vpn,
}

impl AddressKind {
    /// The row label (Dart `_kindLabel`).
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Public => "Internet",
            Self::Lan => "Home network",
            Self::Vpn => "VPN",
        }
    }
}

/// What a friend needs to join your server: where (`host`, `port`), what
/// it is called (`name`), whether it asks a password (`password`; the
/// password itself is never in it) and which Starsync runs it (`version`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Invite {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) name: String,
    pub(crate) password: bool,
    pub(crate) version: String,
    pub(crate) fp: Option<String>,
}

impl Invite {
    pub(crate) fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            name: String::new(),
            password: false,
            version: String::new(),
            fp: None,
        }
    }

    /// What goes in the Join card's address and port.
    pub(crate) fn address(&self) -> String {
        format!("{}:{}", bracket_ipv6(&self.host), self.port)
    }

    /// The same invite at another of this machine's addresses.
    pub(crate) fn at(&self, host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            ..self.clone()
        }
    }

    /// Its bare `starsync://` link with the server's password (`secret`,
    /// empty when none).
    pub(crate) fn link(&self, secret: &str) -> starsync_core::InviteLink {
        starsync_core::InviteLink {
            host: self.host.clone(),
            port: self.port,
            name: (!self.name.is_empty()).then(|| self.name.clone()),
            password: (!secret.is_empty()).then(|| secret.to_owned()),
        }
    }
}

fn bracket_ipv6(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

// ---------------------------------------------------------------------------
// Addresses of this machine (Dart invite.dart).
// ---------------------------------------------------------------------------

/// One machine interface entry as [`invite_addresses`] takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InterfaceAddress {
    pub(crate) name: String,
    pub(crate) address: IpAddr,
}

/// The proxy fake-IP range (198.18.0.0/15, benchmarking space that TUN
/// proxies like Clash hand out): this machine's address on it is useless
/// to anyone else.
pub(crate) fn is_fake_ip(b: [u8; 4]) -> bool {
    b[0] == 198 && (b[1] == 18 || b[1] == 19)
}

fn is_private(b: [u8; 4]) -> bool {
    b[0] == 10 || (b[0] == 192 && b[1] == 168) || (b[0] == 172 && (16..32).contains(&b[1]))
}

/// Shared address space (100.64.0.0/10): mesh VPNs like Tailscale (and
/// carrier-grade NAT).
fn is_shared(b: [u8; 4]) -> bool {
    b[0] == 100 && (64..128).contains(&b[1])
}

/// [`AddressKind`] of an IPv4 address (non-IPv4 input reads as public).
pub(crate) fn address_kind(ip: &str) -> AddressKind {
    match ip.trim().parse::<std::net::Ipv4Addr>() {
        Ok(a) => {
            let b = a.octets();
            if is_private(b) {
                AddressKind::Lan
            } else if is_shared(b) {
                AddressKind::Vpn
            } else {
                AddressKind::Public
            }
        }
        Err(_) => AddressKind::Public,
    }
}

/// `ip` is an IPv4 address the internet routes to this network: not
/// private, shared, loopback, link-local, fake-IP, multicast or reserved
/// (the documentation ranges pass: tests use them).
pub(crate) fn is_public_ipv4(ip: &str) -> bool {
    let Ok(a) = ip.trim().parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let b = a.octets();
    !(b[0] == 0
        || b[0] == 127
        || b[0] >= 224
        || (b[0] == 169 && b[1] == 254)
        || is_private(b)
        || is_shared(b)
        || is_fake_ip(b))
}

/// Interface names of container and VM bridges, never a way in for a
/// friend (Docker, Podman, libvirt, LXC, VirtualBox, VMware, WSL/Hyper-V).
fn is_virtual_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const PREFIXES: [&str; 12] = [
        "docker", "br-", "veth", "virbr", "vmnet", "vboxnet", "cni", "flannel", "podman",
        "lxcbr", "lxdbr", "vethernet",
    ];
    PREFIXES.iter().any(|p| lower.starts_with(p))
        || lower.starts_with("virtualbox")
        || lower.starts_with("vmware")
}

/// The addresses of `interfaces` a friend could dial, best first: IPv4,
/// no loopback, link-local or fake-IP address, no container or VM bridge;
/// home networks (192.168, then 10, then 172.16/12) first, then a mesh
/// VPN's, then anything else (a public address). No repeats.
pub(crate) fn invite_addresses(interfaces: &[InterfaceAddress]) -> Vec<String> {
    fn rank(b: [u8; 4]) -> u8 {
        if b[0] == 192 && b[1] == 168 {
            0
        } else if is_private(b) {
            1
        } else if is_shared(b) {
            2
        } else {
            3
        }
    }
    let mut usable: Vec<(usize, std::net::Ipv4Addr)> = interfaces
        .iter()
        .enumerate()
        .filter_map(|(n, i)| match i.address {
            IpAddr::V4(a) => {
                let b = a.octets();
                (!a.is_loopback()
                    && !a.is_link_local()
                    && !(b[0] == 169 && b[1] == 254)
                    && !is_fake_ip(b)
                    && !is_virtual_name(&i.name))
                .then_some((n, a))
            }
            IpAddr::V6(_) => None,
        })
        .collect();
    usable.sort_by_key(|(n, a)| (rank(a.octets()), *n));
    let mut out: Vec<String> = Vec::new();
    for (_, a) in usable {
        let s = a.to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// This machine's interfaces as [`invite_addresses`] takes them (empty
/// when they can't be listed).
///
/// Reads the kernel tables on Linux (`/proc/net/fib_trie` for local
/// addresses, `/proc/net/route` to pair them with interface names, which
/// is what the container/VM-bridge filter needs); elsewhere empty, like
/// the Dart failure path.
pub(crate) fn machine_interfaces() -> Vec<InterfaceAddress> {
    let Ok(trie) = std::fs::read_to_string("/proc/net/fib_trie") else {
        return Vec::new();
    };
    let mut locals: Vec<std::net::Ipv4Addr> = Vec::new();
    let mut pending: Option<std::net::Ipv4Addr> = None;
    for line in trie.lines() {
        let t = line.trim();
        if let Some(addr) = t.strip_prefix("|-- ") {
            pending = addr.split('/').next().and_then(|a| a.trim().parse().ok());
        } else if t == "/32 host LOCAL" {
            if let Some(a) = pending.take() {
                if !locals.contains(&a) {
                    locals.push(a);
                }
            }
        } else if !t.is_empty() && !t.starts_with('/') {
            pending = None;
        }
    }
    if locals.is_empty() {
        return Vec::new();
    }
    let routes: Vec<(String, u32, u32)> = std::fs::read_to_string("/proc/net/route")
        .map(|text| {
            text.lines()
                .skip(1)
                .filter_map(|line| {
                    let cols: Vec<&str> = line.split_whitespace().collect();
                    if cols.len() < 8 {
                        return None;
                    }
                    let dest = u32::from_be(u32::from_str_radix(cols[1], 16).ok()?);
                    let mask = u32::from_be(u32::from_str_radix(cols[7], 16).ok()?);
                    Some((cols[0].to_string(), dest, mask))
                })
                .collect()
        })
        .unwrap_or_default();
    locals
        .into_iter()
        .map(|ip| {
            InterfaceAddress {
                name: route_name(u32::from(ip), &routes),
                address: IpAddr::V4(ip),
            }
        })
        .collect()
}

fn route_name(ip: u32, routes: &[(String, u32, u32)]) -> String {
    routes.iter()
        .filter(|(_, dest, mask)| *mask != 0 && ip & mask == *dest)
        .max_by_key(|(_, _, mask)| mask.leading_ones())
        .map(|(iface, _, _)| iface.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Public address lookup ("what is my IP" services; Dart public_address.dart).
// ---------------------------------------------------------------------------

/// The services, asked in order until one answers with a public IPv4
/// address: each answers the plain address over HTTPS.
pub(crate) const PUBLIC_ADDRESS_SERVICES: [&str; 4] = [
    "https://api.ipify.org",
    "https://ipv4.icanhazip.com",
    "https://checkip.amazonaws.com",
    "https://ifconfig.me/ip",
];

const EACH_SERVICE_TIMEOUT: Duration = Duration::from_secs(3);

/// Fetches a small HTTPS text body (non-200 is an error). Injectable so
/// tests fake the services.
pub(crate) type TextGet<'a> = &'a dyn Fn(&str) -> Result<String, String>;

fn default_text_get(url: &str) -> Result<String, String> {
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(3)
            .timeout_global(Some(EACH_SERVICE_TIMEOUT))
            .user_agent("Starsync")
            .build()
            .new_agent()
    });
    let mut res = AGENT.get(url).call().map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    if status != 200 {
        return Err(format!("status {status}"));
    }
    let mut body = Vec::new();
    let mut reader = res.body_mut().as_reader();
    let mut buf = [0u8; 64];
    loop {
        use std::io::Read as _;
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                body.extend_from_slice(&buf[..n]);
                if body.len() > 256 {
                    body.truncate(256);
                    break;
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    String::from_utf8(body).map_err(|e| e.to_string())
}

/// This network's internet (IPv4) address as the services see it: the
/// first that answers with a public address wins; a failing, slow or odd
/// one is skipped. `None` when none does (offline, all blocked).
pub(crate) fn look_up_public_address_with(
    get: TextGet<'_>,
    services: &[&str],
) -> Option<String> {
    for url in services {
        match get(url) {
            Ok(body) => {
                let ip = body.trim().split_whitespace().next().unwrap_or("");
                if is_public_ipv4(ip) {
                    return Some(ip.to_owned());
                }
            }
            Err(_) => {}
        }
    }
    None
}

pub(crate) fn look_up_public_address() -> Option<String> {
    look_up_public_address_with(&default_text_get, &PUBLIC_ADDRESS_SERVICES)
}

// ---------------------------------------------------------------------------
// Host key persistence (24 random bytes, base64url; mode 0600).
// ---------------------------------------------------------------------------

/// A fresh key: 24 random bytes, base64url (Dart `newHostKey`).
pub(crate) fn new_host_key() -> String {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 24];
    let _ = rng.fill(&mut bytes);
    URL_SAFE.encode(bytes)
}

fn valid_host_key(key: &str) -> bool {
    key.len() == 32 && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Reads the persisted host key at `path`, or creates one (unix 0600,
/// atomic replace). A missing/unwritable directory yields an ephemeral key
/// (the server still runs this session).
pub(crate) fn load_or_create_host_key(path: &Path) -> String {
    if let Ok(text) = std::fs::read_to_string(path) {
        let key = text.trim();
        if valid_host_key(key) {
            return key.to_owned();
        }
    }
    let key = new_host_key();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("key.tmp-{}", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(key.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    key
}

// ---------------------------------------------------------------------------
// The embedded server (background thread + tokio runtime).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostedFile {
    pub(crate) name: String,
    pub(crate) size: i64,
}

/// A log line from the server (Dart's `ServerIsolate.onLog`):
/// `LEVEL logger: message[ (error)][\nstack]`, already formatted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServerLog {
    pub(crate) level: String,
    pub(crate) logger: String,
    pub(crate) message: String,
    pub(crate) line: String,
}

/// What the running server reports / answers on the control channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServerNotice {
    /// The server listens; `port` is the bound loopback port.
    Ready { port: u16 },
    /// Start failed (invalid config or bind failure).
    Error { message: String },
    /// The server died without being asked to stop.
    Crash { message: String },
    /// The server's serve future completed after a requested stop.
    Stopped,
    Log(ServerLog),
    FileSet { id: u64, file: Option<HostedFile> },
    ShareDone { id: u64, result: Result<u16, String> },
    UnshareDone { id: u64 },
}

/// What a new server is launched with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServerConfig {
    /// `/health` name: "<name>'s server", or "server" when unnamed.
    pub(crate) name: String,
    pub(crate) host_key: String,
    pub(crate) yt_dlp_dir: String,
    pub(crate) log_dir: Option<String>,
}

enum ControlCommand {
    QueueSimultaneous(bool),
    SetFile { id: u64, path: String },
    Share {
        id: u64,
        port: u16,
        secret: String,
        jellyfin: Option<Vec<JellyfinCredential>>,
    },
    Unshare { id: u64 },
    Stop,
}

/// This app's own server, running in-process on a dedicated thread with
/// its own tokio runtime.
pub(crate) struct EmbeddedServer {
    cmd_tx: tokio_mpsc::UnboundedSender<ControlCommand>,
    notices: mpsc::Receiver<ServerNotice>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl EmbeddedServer {
    /// Spawns the server thread and runtime. The bind result arrives as
    /// [`ServerNotice::Ready`] or [`ServerNotice::Error`].
    pub(crate) fn start(
        config: ServerConfig,
        waker: Waker,
    ) -> Result<Self, String> {
        let (notice_tx, notice_rx) = mpsc::channel::<ServerNotice>();
        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel::<ControlCommand>();
        let thread_notice_tx = notice_tx.clone();
        let join = std::thread::Builder::new()
            .name("starsync-server".to_owned())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .thread_name("starsync-server-rt")
                    .build()
                {
                    Ok(rt) => rt,
                    Err(error) => {
                        let _ = thread_notice_tx.send(ServerNotice::Error {
                            message: format!("server runtime: {error}"),
                        });
                        waker();
                        return;
                    }
                };
                rt.block_on(run_server(config, cmd_rx, thread_notice_tx, waker));
            })
            .map_err(|error| format!("spawn server thread: {error}"))?;
        Ok(Self {
            cmd_tx,
            notices: notice_rx,
            join: Some(join),
        })
    }

    pub(crate) fn set_queue_simultaneous(&self, on: bool) {
        let _ = self.cmd_tx.send(ControlCommand::QueueSimultaneous(on));
    }

    pub(crate) fn set_file(&self, id: u64, path: String) {
        let _ = self.cmd_tx.send(ControlCommand::SetFile { id, path });
    }

    pub(crate) fn share(
        &self,
        id: u64,
        port: u16,
        secret: String,
        jellyfin: Option<Vec<JellyfinCredential>>,
    ) {
        let _ = self.cmd_tx.send(ControlCommand::Share {
            id,
            port,
            secret,
            jellyfin,
        });
    }

    pub(crate) fn unshare(&self, id: u64) {
        let _ = self.cmd_tx.send(ControlCommand::Unshare { id });
    }

    /// Non-blocking drain of the notices queue.
    pub(crate) fn poll_notices(&mut self) -> (Vec<ServerNotice>, bool) {
        let mut out = Vec::new();
        loop {
            match self.notices.try_recv() {
                Ok(notice) => out.push(notice),
                Err(mpsc::TryRecvError::Empty) => return (out, false),
                Err(mpsc::TryRecvError::Disconnected) => return (out, true),
            }
        }
    }

    /// Asks the server to stop and waits up to `timeout` for it to finish;
    /// leaves the thread detached if it outlives the wait.
    pub(crate) fn shutdown(mut self, timeout: Duration) {
        let _ = self.cmd_tx.send(ControlCommand::Stop);
        let deadline = std::time::Instant::now() + timeout;
        let mut stopped = false;
        while !stopped {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match self.notices.recv_timeout(left) {
                Ok(ServerNotice::Stopped) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    stopped = true;
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => break,
            }
        }
        if stopped {
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
        // Otherwise detach: the process exits soon, or the thread finishes
        // shutting down on its own.
    }
}

impl Drop for EmbeddedServer {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(ControlCommand::Stop);
        if let Some(join) = self.join.take() {
            // Best-effort: wait briefly for a requested stop (tests and
            // app exit); never hang a drop on a wedged server.
            let deadline = std::time::Instant::now() + Duration::from_millis(1200);
            while !join.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if join.is_finished() {
                let _ = join.join();
            }
        }
    }
}

fn notice(tx: &mpsc::Sender<ServerNotice>, waker: &Waker, value: ServerNotice) {
    let _ = tx.send(value);
    waker();
}

async fn run_server(
    config: ServerConfig,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<ControlCommand>,
    notice_tx: mpsc::Sender<ServerNotice>,
    waker: Waker,
) {
    let mut app = AppConfig::new(0, "", config.name);
    app.host_key = config.host_key;
    app.yt_dlp_dir = config.yt_dlp_dir;
    let config_map = serve_config_map(&app, true, config.log_dir.as_deref());
    let (ev_tx, mut ev_rx) = tokio_mpsc::channel::<ServeEvent>(512);
    let mut serve_future = Box::pin(serve(config_map, ev_tx));

    let mut control: Option<ServeControl> = None;
    let mut stopping = false;
    let mut failed_start = false;
    let mut events_open = true;
    let mut finished = false;

    loop {
        tokio::select! {
            ev = ev_rx.recv(), if events_open => {
                match ev {
                    Some(ServeEvent::Ready { port, stop }) => {
                        control = Some(stop);
                        notice(&notice_tx, &waker, ServerNotice::Ready { port });
                    }
                    Some(ServeEvent::Error { message }) => {
                        failed_start = true;
                        notice(&notice_tx, &waker, ServerNotice::Error { message });
                    }
                    Some(ServeEvent::Log(log)) => {
                        let line = log.line();
                        notice(&notice_tx, &waker, ServerNotice::Log(ServerLog {
                            level: log.level,
                            logger: log.logger,
                            message: log.message,
                            line,
                        }));
                    }
                    None => events_open = false,
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(ControlCommand::Stop) | None => {
                        stopping = true;
                        if let Some(control) = &control {
                            control.stop();
                        } else {
                            break;
                        }
                    }
                    Some(ControlCommand::QueueSimultaneous(on)) => {
                        if let Some(control) = &control {
                            control.set_queue_simultaneous(on);
                        }
                    }
                    Some(ControlCommand::SetFile { id, path }) => {
                        match control.clone() {
                            Some(control) => {
                                let tx = notice_tx.clone();
                                let wake = waker.clone();
                                tokio::spawn(async move {
                                    let file = control.set_file(path).await.map(|ServerFile { name, size }| {
                                        HostedFile { name, size }
                                    });
                                    notice(&tx, &wake, ServerNotice::FileSet { id, file });
                                });
                            }
                            None => notice(&notice_tx, &waker, ServerNotice::FileSet { id, file: None }),
                        }
                    }
                    Some(ControlCommand::Share { id, port, secret, jellyfin }) => {
                        match control.clone() {
                            Some(control) => {
                                let tx = notice_tx.clone();
                                let wake = waker.clone();
                                tokio::spawn(async move {
                                    let result = control.share(port, secret, jellyfin).await;
                                    notice(&tx, &wake, ServerNotice::ShareDone { id, result });
                                });
                            }
                            None => notice(&notice_tx, &waker, ServerNotice::ShareDone {
                                id,
                                result: Err("Bad state: the server is not running".to_owned()),
                            }),
                        }
                    }
                    Some(ControlCommand::Unshare { id }) => {
                        match control.clone() {
                            Some(control) => {
                                let tx = notice_tx.clone();
                                let wake = waker.clone();
                                tokio::spawn(async move {
                                    control.unshare().await;
                                    notice(&tx, &wake, ServerNotice::UnshareDone { id });
                                });
                            }
                            None => notice(&notice_tx, &waker, ServerNotice::UnshareDone { id }),
                        }
                    }
                }
            }
            _ = &mut serve_future, if !finished => {
                finished = true;
                if stopping {
                    notice(&notice_tx, &waker, ServerNotice::Stopped);
                } else if !failed_start {
                    notice(&notice_tx, &waker, ServerNotice::Crash {
                        message: "the server stopped unexpectedly".to_owned(),
                    });
                }
                break;
            }
        }
    }
    if stopping && !finished {
        notice(&notice_tx, &waker, ServerNotice::Stopped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn more_specific_interface_wins_in_either_order() {
        let mut routes = [
            ("lan".into(), 0x0a000000, 0xff000000),
            ("docker0".into(), 0x0a010000, 0xffff0000),
        ];
        for _ in 0..2 {
            assert_eq!(route_name(0x0a010001, &routes), "docker0");
            assert_eq!(route_name(0x0a020001, &routes), "lan");
            routes.reverse();
        }
    }

    fn iface(name: &str, ip: &str) -> InterfaceAddress {
        InterfaceAddress {
            name: name.to_owned(),
            address: ip.parse().unwrap(),
        }
    }

    #[test]
    fn address_kinds_match_dart() {
        assert_eq!(address_kind("192.168.1.20"), AddressKind::Lan);
        assert_eq!(address_kind("10.1.2.3"), AddressKind::Lan);
        assert_eq!(address_kind("172.16.0.5"), AddressKind::Lan);
        assert_eq!(address_kind("172.31.255.1"), AddressKind::Lan);
        assert_eq!(address_kind("172.32.0.1"), AddressKind::Public);
        assert_eq!(address_kind("100.64.0.7"), AddressKind::Vpn);
        assert_eq!(address_kind("100.127.0.1"), AddressKind::Vpn);
        assert_eq!(address_kind("100.128.0.1"), AddressKind::Public);
        assert_eq!(address_kind("203.0.113.7"), AddressKind::Public);
        assert_eq!(address_kind("not-an-ip"), AddressKind::Public);
        assert_eq!(AddressKind::Public.label(), "Internet");
        assert_eq!(AddressKind::Lan.label(), "Home network");
        assert_eq!(AddressKind::Vpn.label(), "VPN");
    }

    #[test]
    fn public_ipv4_rejects_private_special_and_fake_ranges() {
        for good in ["203.0.113.7", "198.51.100.4", "8.8.8.8", "192.0.2.1"] {
            assert!(is_public_ipv4(good), "{good}");
        }
        for bad in [
            "0.0.0.0",
            "127.0.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "169.254.1.2",
            "192.168.1.20",
            "10.0.0.1",
            "172.16.0.1",
            "100.64.0.1",
            "198.18.0.1",
            "198.19.1.1",
            "fe80::1",
            "nope",
        ] {
            assert!(!is_public_ipv4(bad), "{bad}");
        }
    }

    #[test]
    fn invite_addresses_filter_and_rank_like_dart() {
        let interfaces = vec![
            iface("lo", "127.0.0.1"),
            iface("docker0", "172.17.0.1"),
            iface("eth0", "203.0.113.7"),
            iface("tailscale0", "100.101.102.103"),
            iface("wlan0", "10.0.0.205"),
            iface("enp0s3", "192.168.1.20"),
            iface("tun0", "198.18.0.1"),
            iface("eth1", "169.254.2.3"),
            iface("eth2", "192.168.1.20"),
            iface("eth3", "fe80::1"),
            iface("br-1234", "192.168.50.1"),
            iface("vEthernet (WSL)", "172.20.0.1"),
        ];
        assert_eq!(
            invite_addresses(&interfaces),
            vec![
                "192.168.1.20".to_string(),
                "10.0.0.205".to_string(),
                "100.101.102.103".to_string(),
                "203.0.113.7".to_string(),
            ]
        );
    }

    #[test]
    fn public_lookup_skips_failing_and_odd_services() {
        let services = ["https://a", "https://b", "https://c", "https://d"];
        let get = |url: &str| match url {
            "https://a" => Err("offline".to_owned()),
            "https://b" => Ok("  not-an-ip\n".to_owned()),
            "https://c" => Ok("198.18.0.2\n".to_owned()),
            "https://d" => Ok("203.0.113.7\n".to_owned()),
            _ => Err("?" .to_owned()),
        };
        assert_eq!(
            look_up_public_address_with(&get, &services).as_deref(),
            Some("203.0.113.7")
        );
        let none = |_url: &str| Err("down".to_owned());
        assert_eq!(look_up_public_address_with(&none, &services), None);
        let labelled = |_url: &str| Ok("Your IP: 203.0.113.9".to_owned());
        assert_eq!(look_up_public_address_with(&labelled, &services), None);
        let spaced = |_url: &str| Ok("203.0.113.9 extra".to_owned());
        assert_eq!(
            look_up_public_address_with(&spaced, &services).as_deref(),
            Some("203.0.113.9")
        );
    }

    #[test]
    fn reach_choices_orders_public_first_and_classifies() {
        let reach = InviteReach::new(
            Some("203.0.113.7".to_owned()),
            vec!["192.168.1.20".to_owned(), "100.64.1.2".to_owned()],
            false,
        );
        assert!(reach.forwarding());
        assert_eq!(
            reach.choices(),
            vec![
                InviteAddress { host: "203.0.113.7".to_owned(), kind: AddressKind::Public },
                InviteAddress { host: "192.168.1.20".to_owned(), kind: AddressKind::Lan },
                InviteAddress { host: "100.64.1.2".to_owned(), kind: AddressKind::Vpn },
            ]
        );
        assert_eq!(reach.best().as_deref(), Some("203.0.113.7"));
        // Same public address as a local interface: not forwarding, listed once.
        let local = InviteReach::new(
            Some("203.0.113.7".to_owned()),
            vec!["203.0.113.7".to_owned(), "192.168.1.20".to_owned()],
            false,
        );
        assert!(!local.forwarding());
        assert_eq!(local.choices().len(), 2);
        assert_eq!(InviteReach::new(None, vec!["192.168.1.20".to_owned()], true).best().as_deref(), Some("192.168.1.20"));
    }

    #[test]
    fn invite_link_shape_and_address_brackets() {
        let mut invite = Invite::new("203.0.113.7", 8080);
        invite.name = "Bob's server".to_owned();
        invite.password = true;
        assert_eq!(invite.address(), "203.0.113.7:8080");
        let uri = invite.link("hunter2").to_uri();
        assert_eq!(uri, "starsync://203.0.113.7:8080/?name=Bob%27s+server&pw=hunter2");
        let v6 = Invite::new("fe80::1", 9000);
        assert_eq!(v6.address(), "[fe80::1]:9000");
        assert_eq!(v6.link("").to_uri(), "starsync://[fe80::1]:9000");
    }

    #[test]
    fn host_key_is_24_bytes_base64url_and_persists_0600() {
        let key = new_host_key();
        assert_eq!(key.len(), 32);
        assert!(key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(key, new_host_key());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("own-server.key");
        let first = load_or_create_host_key(&path);
        assert_eq!(first.len(), 32);
        assert_eq!(load_or_create_host_key(&path), first, "reloaded");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
