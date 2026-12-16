# Rust libs research — networking/data (2026-12-16)

Source: online research agent report (verified 2026-12-16 against
crates.io/docs.rs/GitHub; full report was at
`/tmp/opencode/research-net/REPORT.md` during the session).
Status: recommendations, adopted at their consuming slices (see
`docs/ROADMAP.md` follow-ups). Media-stack half researched separately.

## Adopt

- **WebSocket client: tungstenite 0.30** (blocking, MIT/Apache).
  Only mainstream blocking-native option. Already in use by the
  connection slice. No permessage-deflate (never negotiated).
- **HTTP client (when Jellyfin lands): ureq 3.x** — blocking, pure
  Rust, rustls with webpki roots. Reqwest-blocking rejected: it
  spawns a hidden tokio runtime thread (verified in source).
  Don't enable platform-verifier TLS (runebooru Android evidence).
- **RNG: fastrand** for ids/jitter when the hand-rolled xorshift is
  next touched; `rand` only if secrets appear.
- **Single-instance: std `File::try_lock`** (stable since Rust 1.89)
  + hand-rolled IPC. Cross-platform.
- **Dirs: `dirs` 7.0** when settings-path code lands.
- **Logging (when it lands): tracing + tracing-appender** (daily
  rotation, bounded retention for server-shared diagnostics).
- **URL: `url` crate** if parsing outgrows invite links (keep the
  raw invite string separately; WHATWG normalization doesn't
  round-trip).

## Keep / defer

- **Date: keep the hand-rolled ISO-8601 parser in core** — it
  matches Dart `tryParse` quirks (roll-overs aside) that `jiff`
  would reject. `jiff` is the app-layer choice later if local-time
  formatting is needed. **Chrono: rejected** — docs.rs marks it
  deprecated/unmaintained (RUSTSEC-2026-0543).
- **Persistence: plain atomic serde files (0600), no database.**
  Revisit triggers: redb if watch history scales, rusqlite if SQL
  is actually needed. confy/figment/config/sled rejected.
- **Server crates (only if a Rust server is ever written):** watch
  axum 0.8 / poem; warp/tiny_http rejected. Hosted Dart server
  stays for the MVP regardless.

## Unverified at research time

Autobahn compliance status of tungstenite 0.30; Dart server's
deflate behavior; ureq redirect/streaming details at integration
time; whether Rune transitively ships tokio anywhere relevant.
Re-verify at adoption time.
