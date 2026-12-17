# GPU export spike — vendor patches, GBM/Rune modifier findings (2026-12-16)

Machine: NVIDIA GTX 1080 (Pascal), driver 580.196.07, Vulkan 1.4.312,
Wayland host (this shell had no DISPLAY/WAYLAND_DISPLAY; all runs
headless). Rune pin `f1e6c9abc2ff18a69c0dcbe70edd6843c0d2301f`.
mpv-engine: runebooru's patched 0.2.1 copy in `vendor/mpv-engine`.

## Outcome in one line

End-to-end GPU-resident playback works at the pin with **zero Rune
changes** and **one vendor flag change**: mpv-engine's GBM allocation
must prefer `GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT`, which yields
modifier `0x03000000004fe014`; Rune's importer accepts that modifier
and draws real frames (hwdec `nvdec`, no CPU pixel copies on the
display path). The default render-only modifier
`0x0300000000cdb014` is *rejected by Rune's importer* (evidence below).

## Correction to the spike brief's premise

The brief described Rune's dmabuf path as "ARGB8888 + MOD_LINEAR only"
based on `~/sources/rune`. That checkout (`e20578a28`, 2026-12-07) is
**older** than the app pin (`f1e6c9abc`, 2026-12-17). At the pin,
`rune-media`'s Linux dmabuf support is much richer: explicit (never
`MOD_INVALID`) modifiers validated in `DmabufBuffer::from_planes`,
`import_formats()` enumeration, direct-sample vs GPU-copy import
modes selected per `(fourcc, modifier)`. `DmabufBuffer::new` accepts
any explicit modifier (non-linear planes only get offset/bounds
checks). So there is **no linear-only gate at the pin** and no
upstream patch was needed for this spike. (If a future pin reverted
to the `e20578a` importer, the old linear-only check would matter
again — it does not at `f1e6c9abc`.)

## GBM modifier probe (this machine, fresh 2026-12-16)

Standalone libgbm C probe (`gbm_bo_create` 640x360 AR24/XR24 on
`/dev/dri/renderD128`; constants from `/usr/include/gbm.h`:
`SCANOUT=1<<0`, `CURSOR=1<<1`, `RENDERING=1<<2`, `WRITE=1<<3`,
`LINEAR=1<<4` — note the brief's "`GBM_USE_SCANOUT = 1<<1`" is wrong,
`1<<1` is CURSOR):

| flags | result |
|---|---|
| `RENDERING` | OK, modifier `0x0300000000cdb014`, stride 2560 |
| `RENDERING\|SCANOUT` | OK, modifier `0x03000000004fe014`, stride 2560 |
| `RENDERING\|LINEAR` | NULL, EINVAL (22) |
| `RENDERING\|SCANOUT\|LINEAR` | NULL, EINVAL |
| `LINEAR` | OK, modifier `0` (linear), stride 2560 |
| `SCANOUT\|LINEAR` | OK, modifier `0` |
| `SCANOUT` | OK, `0x03000000004fe014` |
| `RENDERING\|WRITE` (and +SCANOUT) | NULL, EINVAL |
| `gbm_bo_create_with_modifiers2(RENDERING, [LINEAR])` | NULL, EINVAL |
| `...2(SCANOUT, [LINEAR])` | OK, modifier `0` |
| `...2(RENDERING\|SCANOUT, [LINEAR])` | NULL, EINVAL |
| `...2(RENDERING, [0x...cdb014])` | OK, that modifier |

So a LINEAR *allocation* is obtainable on this driver, but only
without `RENDERING`. Whether mpv can render into a linear-only bo via
EGLImage/FBO was **not tested** (unnecessary once SCANOUT worked;
mpv-engine's existing fallback is the `RENDERING|LINEAR` combo that
NVIDIA refuses). Untested claim, flagged as such.

## Vendor patch made (only change to our vendor copy)

`vendor/mpv-engine/src/export/linux.rs`, in `create_bo`: the preferred
(driver-chosen) allocation now uses
`GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT` instead of
`GBM_BO_USE_RENDERING` alone. New const `GBM_USE_SCANOUT = 1 << 0`
with a comment citing `/usr/include/gbm.h`. The forced-linear fallback
(`RENDERING|LINEAR` retry in `SurfaceBuffer::new`) is unchanged.

Verified: `cargo test --manifest-path vendor/mpv-engine/Cargo.toml
--features export --test export_linux` — 3 passed with the patch
(baseline unpatched copy also passed 3/3 earlier, with the render
modifier).

Caveat: this preference is NVIDIA/Pascal evidence, not a universal
default. On other drivers `RENDERING|SCANOUT` may yield a different
modifier (or fail, falling through to the linear retry). A more
general fix (future work, not this spike) is for the producer to pick
a `(fourcc, modifier)` pair from Rune's `import_formats()` for the
target device and allocate that via
`gbm_bo_create_with_modifiers2`; today the app hardcodes the GBM flag
preference and surfaces any importer rejection in the status line.

## Rune acceptance evidence (pin f1e6c9abc, headless `--snap --realtime`)

Run 1 (unpatched vendor, render modifier): `DmabufBuffer::new`
**accepted** `0x0300000000cdb014`; at draw time the importer rejected
it via `on_read`:

```
dmabuf modifier 0x300000000cdb014 isn't supported for ARGB8888 (0x34325241 ('AR24')) on this GPU device
```

(that string is `plan_import`'s not-found error: the modifier was not
in the device's filtered supported list for `B8G8R8A8_UNORM` — raw
enumeration or tiling-feature/importable filtering. *Inference,
labeled*: `vulkaninfo` on this box does not print DRM modifier lists
(`--show-formats`/`--json` checked), and no Vulkan headers are
installed for a C enumeration probe, so the exact filter stage is
unverified.)

Run 2+ (SCANOUT patch): same clip, `--at 2`: modifier
`0x03000000004fe014` **accepted and drawn** — snap PNG shows the
correct testsrc2 frame (timecode burned in by ffmpeg visible),
121 frames rendered, zero `on_read` errors, exit 0. Whether Rune
direct-samples this modifier or GPU-copies it internally is **not
observable from the app API** (both are zero-CPU-copy); flagged
unknown.

`import_target()` evidence: `None` in every headless run, even though
a Vulkan device was created and the importer worked. At the pin,
`note_device` records the target only for a *presented* (window)
device (`draws_surfaces = surface.is_some() || presented`); the
headless snap device is neither, so `import_target()`/`import_formats()`
stay empty while the importer still queries the draw device directly.
Windowed `Some(render_node)` is expected but **unverified here** (no
display in this environment).

`hwdec-current` under export: **`nvdec`** (logged once at engagement,
status line in snap/tree). I.e. with the export backend's DRM render
fd handed to mpv, hardware decode engaged on this NVIDIA box — no
vaapi-copy/software fallback. (Enum mechanism is mpv-internal; the
property value is the evidence.)

## Buffer-cache evidence

`DmabufBuffer` is cached per pool buffer keyed by
`(raw_fd, dev, ino, w, h, fourcc, modifier, stride, offset)` — the
fd/inode come from safe `std::fs::metadata("/proc/self/fd/<fd>")`.
In the `--at 2` run: 4 "new dmabuf buffer" logs total (1 at the
initial 1280x698 size, then 3 pool buffers at 1280x708 after the
layout-driven resize cleared the cache) across 121 frames — pool
identity is stable, so Rune imports each pool allocation once, not
per frame. Per-frame construction was the fallback plan if keying
failed; it did not.

## Snap/tree verification (final, after shared/mpv-session extraction)

Command: `starsync --snap gpu-snap4.png --tree gpu-tree4.json
--realtime --at 2 /tmp/opencode/gpu-testclip.mp4` (1280x720 testsrc2,
8 s), exit 0. PNG: correct video content in-scene; status text
`1.9 / 8.0s · buffered 1.2s · hwdec: nvdec · playing · mod
0x3000000004fe014`. Tree JSON contains the same status string and the
`video` image node. (Default snap without `--at` captures frame 0 —
mpv's pre-load clear frame, black; that is tooling timing, not a
render failure. `--at` + `--realtime` is required for content.)

## Remaining risks / open questions

- **Direct-sample vs GPU copy** for `0x...4fe014`: unknown (above).
  Either satisfies "no CPU copies"; direct-sample would be strictly
  better. Determine later via Rune-side logging or a device probe.
- **Pool exhaustion semantics**: pool_size=4 in the app. A frame's
  slot frees only when `on_read` runs (after Rune's GPU read) or when
  the frame is dropped un-drawn (callback dropped without running;
  `ExportedFrame` drop returns the slot). If Rune holds frames longer
  than expected (e.g. copy-slot leases), mpv drops frames
  (newest-wins) rather than blocking — acceptable, but pacing under
  load is unmeasured beyond this 2 s headless run.
- **Headless vs windowed**: `import_target()` gating differs
  (above); windowed presentation, vsync pacing and resize behavior
  are unverified on a real display from this environment.
- **Other drivers**: SCANOUT preference is proven only on this
  Pascal/NVIDIA driver. Intel/AMD modifiers differ; the
  `import_formats()`-driven allocation described above is the robust
  generalization.
- **LINEAR renderability**: untested (above); moot unless a driver
  enumerates only linear for ARGB8888.
- Long-run stability (memory growth in Rune's import cache, fd
  lifetime across many resizes): only ~2 s runs evidenced.

## Upstream Rune patch

None prepared and none needed at pin `f1e6c9abc`: the pin's importer
already handles explicit tiled modifiers, and the blocker was purely
which modifier GBM hands out. No `[patch]` scaffolding in the app.

## AMD Mesa implicit layouts (2026-12-17)

On Mesa 26.3.2 both the RX 9070 XT and Ryzen 9 9950X3D integrated
GPU returned DRM_FORMAT_MOD_INVALID for AR24 with either scanout
or linear usage flags. Both returned one plane with modifier zero
when given an explicit linear modifier list. Reject implicit layouts
before EGL import and let the existing linear retry allocate fresh
storage. Preserve explicit native scanout modifiers on the first try.

To check the full path, run a local H.264 clip with STARSYNC_DMABUF_LOG=1
and capture a headless snapshot. On the RX 9070 XT the player reported
vaapi, Rune imported AR24 with modifier zero and the clip was visible.
A successful decoder probe alone missed the original black frame.
