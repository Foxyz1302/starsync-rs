//! Connection layer: transport (`link`), the connection state machine
//! (`connection`), the session coordinator (`coordinator`) and the app's
//! player adapter (`session_sink`). Everything here is transport-agnostic
//! except `WsLink`; coordinator/connection logic is tested against
//! `FakeLink`/`FakePlayer` with injected clocks, never a real socket or
//! engine.

pub(crate) mod captions;
pub mod coordinator;
pub(crate) mod fun;
pub mod link;
pub mod session_sink;

mod connection;
pub use connection::{
    APP_VERSION, ConnIntent, ConnState, ConnectParams, Connection, HealthFail, IdentityStore,
    probe_health_full, version_fit_message,
};

use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Share one TCP budget across DNS results. A stalled first family
/// must leave time for the other addresses, including IPv4 localhost.
pub(crate) fn connect_resolved(target: impl ToSocketAddrs, budget: Duration) -> std::io::Result<TcpStream> {
    let addrs: Vec<_> = target.to_socket_addrs()?.collect();
    let start = Instant::now();
    let mut last = std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "no address");
    for (i, addr) in addrs.iter().enumerate() {
        let remaining = budget.saturating_sub(start.elapsed());
        let timeout = remaining / (addrs.len() - i) as u32;
        if timeout.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        match TcpStream::connect_timeout(addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// Local epoch milliseconds (the app's one wall-clock read; logic modules
/// take `now_ms` parameters instead).
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Minimal xorshift64* — identity ids, reconnect jitter. Not crypto:
/// uniqueness only (Dart uses `Random.secure()` for the id; see
/// `connection.rs` identity notes).
#[derive(Debug, Clone)]
pub struct XorShift64(u64);

impl XorShift64 {
    pub fn seeded(seed: u64) -> Self {
        Self(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }

    pub fn from_time_and_pid() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        Self::seeded(nanos ^ ((std::process::id() as u64) << 32) ^ 0x2545_F491_4F6C_DD1D)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `[0, 1)`.
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn next_byte(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_falls_back_to_a_listening_address() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let targets = ["[::1]:0".parse().unwrap(), addr];
        let stream = super::connect_resolved(&targets[..], std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), addr);
    }

    #[test]
    fn xorshift_is_deterministic_and_varies() {
        let mut a = XorShift64::seeded(42);
        let mut b = XorShift64::seeded(42);
        let seq_a: Vec<u64> = (0..4).map(|_| a.next_u64()).collect();
        let seq_b: Vec<u64> = (0..4).map(|_| b.next_u64()).collect();
        assert_eq!(seq_a, seq_b);
        assert_ne!(seq_a[0], seq_a[1]);
        let f = a.next_f64();
        assert!((0.0..1.0).contains(&f));
    }
}
