# Rust libs research — media/player (2026-12-16)

Source: online research agent report (verified 2026-12-16 against
crates.io API/docs.rs/GitHub; full report was at
`/tmp/opencode/research-media/REPORT.md` during the session).
Platform weighting: Linux → Windows → Android-brief (owner order).
Status: recommendations, adopted at their consuming slices (see
`docs/ROADMAP.md`). Networking half:
`2026-12-16-rust-libs-net.md`.

## Stay (current choices validated)

- **libmpv via vendored `mpv-engine` 0.2.1 + `rsmpv` 0.2.1** —
  still the only live embedding lineage. `libmpv-rs` dead since
  2020; plugin crates rejected (wrong tool, GPL-3). Upstream is
  single-author and dormant since its release week — our vendored
  copy is the maintenance surface; keep patches documented.
- **Zero-copy into Rune `NativeSurface`** — `wgpu-external-frame`
  is good but needs wgpu 31 (pin is ~30.0.1) and would duplicate
  Rune's importer. Watch; revisit at wgpu 31 / Android slice.
- **Audio: mpv `ao`** — cpal/rodio/kira rejected for this app.

## Adopt at consuming slices

- **yt-dlp: hand-rolled subprocess** (port Flutter's verified
  SHA256SUMS + daily-refresh pattern) + **`which` 8.0.7** for
  binary lookup. The active Rust `yt-dlp` crate is rejected:
  GPL-3.0-only, tokio download-manager shape (we stream, not
  download). `self_update` rejected (wrong tool).
- **Jellyfin: hand-roll the serde client.** No mature maintained
  Rust Jellyfin client exists (`jellyfin-sdk` dormant,
  `jellyfin-client` young + reqwest/aws-lc-rs Windows hazard,
  `jellyfin_api` generated/incomplete). Watch `jellyfin-client`.
- **Images: `image` 0.25 trimmed + `fast_image_resize` 6.2** for
  downscale/crops. AVIF decode stays off by default (dav1d C build
  cost, rare in posters).
- **Probing: mpv in-player + hand-rolled ffprobe JSON subprocess**
  for library scans. `symphonia` rejected (audio decoder, MPL-2.0,
  can't probe video codecs).
- **Folder watching (library slice): `notify` 9.0 +
  debouncer-mini 0.8** (check MSRV vs toolchain; fallback 8.2.2).
- **Desktop notifications: upstream `rune-notify` at the same git
  rev as the Rune pin** (not the unrelated crates.io namesake).
  `notify-rust` runner-up.

## Windows notes (for the Windows slice)

- mpv-engine's export backend has a Windows path (shared D3D11
  texture, one `CopyResource`/frame → Rune `push_shared`) —
  source-verified only, hardware-unverified.
- Real Windows cost is packaging: bundled **LGPL** (`-Dgpl=false`)
  libmpv DLLs, not bindings.

## Rejected outright

`ffmpeg-next` (second FFmpeg, heavy), `ffthumb` (dead),
symphonia-for-probing, GPL crates (`yt-dlp` crate, mpv plugins).
