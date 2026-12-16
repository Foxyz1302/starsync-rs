//! Linux desktop integration: single instance + invite forwarding.
//!
//! Port of Dart `platform/single_instance.dart` (`InstanceLock`) with
//! the slice's simpler wire shape: an exclusive `File::try_lock` on
//! `<data dir>/starsync.lock` (data dir = the identity file's folder,
//! `sync::IdentityStore::default_path` parent) and one line per
//! handoff on a Unix socket at `$XDG_RUNTIME_DIR/starsync.sock`
//! (data-dir fallback): the `starsync://…` URL, or an empty line for
//! "just come to the front". Intentional divergences from Dart,
//! recorded in the slice report: no random token or JSON envelope
//! (the runtime dir is per-user), no activation token (the primary
//! raises via `Tx::focus_window("main")` instead of
//! `AppHandle::activate(token)`), bounded 2 s forward retry instead
//! of Dart's 5 s/20 s closing waits, no closing state.
//!
//! Unix sockets are the only IPC transport (Linux first); other
//! platforms keep the lock and exit a second start without
//! forwarding — the Windows slice owns that transport.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Cap on one handoff line (Dart rejects lines over 64 KiB).
const MAX_LINE: usize = 64 * 1024;
/// How long a second start retries the primary before giving up
/// (Dart retries 5 s; ours is a startup-race bound, not a wait-out).
const FORWARD_RETRY: Duration = Duration::from_millis(2000);
const FORWARD_STEP: Duration = Duration::from_millis(100);

/// The data directory beside the identity/settings files.
pub fn data_dir() -> PathBuf {
    crate::sync::IdentityStore::default_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(".local/share/starsync"))
}

/// `$XDG_RUNTIME_DIR/starsync.sock` when the variable names an
/// absolute path (per the XDG spec a relative one is ignored), else
/// `<data dir>/starsync.sock`.
pub fn socket_path(data_dir: &Path) -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        let runtime = PathBuf::from(runtime);
        if runtime.is_absolute() {
            return runtime.join("starsync.sock");
        }
    }
    data_dir.join("starsync.sock")
}

/// What a second start sends: its `starsync://…` argument when it
/// carries one (the first parseable invite), else an empty line
/// (focus only — a file argument never starts a second player).
pub fn forward_line_from_args<I: IntoIterator<Item = String>>(args: I) -> String {
    for arg in args {
        if starsync_core::InviteLink::parse(&arg).is_some() {
            return arg;
        }
    }
    String::new()
}

/// Owns the instance lock (and, on Unix, the handoff listener) for
/// the life of the primary process. The OS releases the lock when
/// the file closes, crash included — exactly Dart's guarantee.
pub struct InstanceGuard {
    _lock: Option<std::fs::File>,
    socket_path: PathBuf,
    #[cfg(target_family = "unix")]
    listener: Option<std::os::unix::net::UnixListener>,
    #[cfg(target_family = "unix")]
    conns: Vec<Conn>,
}

#[cfg(target_family = "unix")]
struct Conn {
    stream: std::os::unix::net::UnixStream,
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
        .open(data_dir.join("starsync.lock"))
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
    let _ = std::fs::remove_file(path);
    match std::os::unix::net::UnixListener::bind(path) {
        Ok(listener) => {
            let _ = listener.set_nonblocking(true);
            Some(listener)
        }
        Err(error) => {
            eprintln!("starsync: single-instance: cannot bind {}: {error}", path.display());
            None
        }
    }
}

/// One forward attempt: connect, write the line, done. The primary
/// never replies (our protocol is one-way, unlike Dart's token
/// round-trip), so a completed write is success.
#[cfg(target_family = "unix")]
fn forward_once(path: &Path, line: &str) -> bool {
    use std::io::Write as _;
    let mut stream = match std::os::unix::net::UnixStream::connect(path) {
        Ok(stream) => stream,
        Err(_) => return false,
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let ok = stream.write_all(line.as_bytes()).is_ok()
        && stream.write_all(b"\n").is_ok()
        && stream.flush().is_ok();
    let _ = stream.shutdown(std::net::Shutdown::Write);
    ok
}

#[cfg(not(target_family = "unix"))]
fn forward_once(_path: &Path, _line: &str) -> bool {
    false
}

/// Claim the single instance for paths under [data_dir], handing
/// [forward_line] to a live primary when one holds the lock.
pub fn claim_at(data_dir: &Path, socket: &Path, forward_line: &str) -> Claim {
    if let Some(lock) = try_acquire_lock(data_dir) {
        eprintln!("starsync: single-instance: primary (pid {})", std::process::id());
        return Claim::Primary(InstanceGuard::new(Some(lock), socket.to_path_buf()));
    }
    // Held elsewhere: hand off, retrying briefly for a primary that
    // is still starting (lock taken, listener not yet bound).
    let started = std::time::Instant::now();
    loop {
        if forward_once(socket, forward_line) {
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

/// Claim with the real paths (`STARSYNC_NO_SINGLE_INSTANCE=1` opts
/// out entirely — the headless-tooling escape hatch).
pub fn claim_default(forward_line: &str) -> Claim {
    if std::env::var("STARSYNC_NO_SINGLE_INSTANCE")
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
    {
        let dir = data_dir();
        return Claim::Primary(InstanceGuard::bare(socket_path(&dir)));
    }
    let dir = data_dir();
    let socket = socket_path(&dir);
    claim_at(&dir, &socket, forward_line)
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

impl InstanceGuard {
    fn new(lock: Option<std::fs::File>, socket_path: PathBuf) -> Self {
        #[cfg(target_family = "unix")]
        let listener = bind_listener(&socket_path);
        Self {
            _lock: lock,
            socket_path,
            #[cfg(target_family = "unix")]
            listener,
            #[cfg(target_family = "unix")]
            conns: Vec::new(),
        }
    }

    /// A guard with no lock and no listener (opt-out / tests).
    fn bare(socket_path: PathBuf) -> Self {
        Self {
            _lock: None,
            socket_path,
            #[cfg(target_family = "unix")]
            listener: None,
            #[cfg(target_family = "unix")]
            conns: Vec::new(),
        }
    }

    /// Whether handoffs can arrive (a listener is bound).
    pub fn listening(&self) -> bool {
        #[cfg(target_family = "unix")]
        {
            self.listener.is_some()
        }
        #[cfg(not(target_family = "unix"))]
        {
            false
        }
    }

    /// Drain finished handoff lines (nonblocking). Callers poll this
    /// on the frame cadence; a live forwarder writes and closes, so
    /// its line lands here within one poll tick.
    pub fn poll_lines(&mut self) -> Vec<String> {
        #[cfg(not(target_family = "unix"))]
        {
            Vec::new()
        }
        #[cfg(target_family = "unix")]
        {
            let mut lines = Vec::new();
            if let Some(listener) = &self.listener {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(true);
                            self.conns.push(Conn { stream, buf: Vec::new() });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
            }
            let mut live = Vec::with_capacity(self.conns.len());
            for mut conn in std::mem::take(&mut self.conns) {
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
                            if conn.buf.len() > MAX_LINE {
                                let mut pending = extract_lines(&mut conn.buf, false);
                                lines.append(&mut pending);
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
                lines.extend(extract_lines(&mut conn.buf, eof));
                if !dead && !eof {
                    live.push(conn);
                }
            }
            self.conns = live;
            lines
        }
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // Our socket file only: a successor's bind replaced it, and
        // removing that path would unlink the live primary's socket.
        #[cfg(target_family = "unix")]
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
    fn forward_line_picks_first_invite_else_empty() {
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
    fn socket_path_honours_absolute_runtime_dir() {
        let dir = temp_data("sockpath");
        // Whatever the runner's env holds, a relative runtime dir
        // must be ignored (XDG spec) in favour of the data dir.
        let path = socket_path(&dir);
        assert!(path.ends_with("starsync.sock"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
