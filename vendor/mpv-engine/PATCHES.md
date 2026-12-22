# Local patches to mpv-engine 0.2.1

Upstream: `mpv-engine 0.2.1` from crates.io
(`~/.cargo/registry/src/.../mpv-engine-0.2.1/`). The package name and
version are unchanged, so imports (`use mpv_engine::...`) are untouched.
The export hooks report whether a buffer can be rendered or published.
Linux and macOS always succeed after their existing barriers. Windows
records WGL lock changes only on driver success and skips the render or
shared texture copy if the ownership transfer fails.

## Why

On this machine (NVIDIA GTX 1080, proprietary driver, Wayland, Vulkan
1.4), every `attach_exported_render` silently failed and the app fell back
to software video. A standalone libgbm probe showed the cause is the
upstream allocation flags:

| flags                             | result |
|-----------------------------------|--------|
| `GBM_BO_USE_RENDERING`            | ok, modifier `0x0300000000cdb014`, stride 2560 (640 px) |
| `GBM_BO_USE_RENDERING \| ...SCANOUT` | ok |
| `GBM_BO_USE_RENDERING \| GBM_BO_USE_LINEAR` | **`gbm_bo_create` returns NULL (EINVAL)** |

NVIDIA's GBM backend refuses a renderable *and* linear bo. Upstream asked
for exactly that combination and destroyed the import error into "no
usable DRM render node", which the engine reported as an unavailable
export backend. Even if allocation had succeeded, upstream also hardcoded
`DRM_FORMAT_MOD_LINEAR` in `ExportedFrame::modifier()` and imported the
dmabuf into EGL without modifier attributes, so a tiled allocation would
have been decoded as linear.

Everything downstream already supports tiled DMA-BUF: Vulkan exposes
`VK_EXT_external_memory_dma_buf` + `VK_EXT_image_drm_format_modifier`,
NVIDIA EGL exposes `EGL_EXT_image_dma_buf_import_modifiers`, and
`wgpu-external-frame` imports explicit modifiers.

## What changed

`src/export/linux.rs`

- `create_bo` now prefers `GBM_BO_USE_RENDERING` alone (driver-chosen
  layout), tries AR24 then XR24, and captures
  `gbm_bo_get_modifier`, `gbm_bo_get_plane_count`, and per-plane
  `gbm_bo_get_stride_for_plane` / `gbm_bo_get_offset`. The old
  `RENDERING | LINEAR` allocation is a fallback only.
- `SurfaceBuffer::new` retries the whole setup with the forced-linear
  allocation if the driver-chosen path fails at any step (allocation,
  EGL import, GL texture/FBO), so drivers that need linear still work.
- The EGL import builds its attribute list per plane and, when the
  modifier is not `DRM_FORMAT_MOD_LINEAR`, adds
  `EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT`/`..._HI_EXT` (0x3443/0x3444, plus
  2 per extra plane). It errors with a precise message if the display
  lacks `EGL_EXT_image_dma_buf_import_modifiers`. Multi-plane is handled
  defensively via `gbm_bo_get_fd_for_plane` even though AR24/XR24 are
  single-plane formats.
- `SurfaceBuffer` stores its planes (fd + offset + stride) and modifier
  instead of one fd/stride.
- `copy_pixels` maps plane 0 at its real offset. For a linear buffer it
  still returns packed BGRA rows. For a tiled modifier it returns the raw
  mapped plane bytes clipped/padded to `width * height * 4` (length and
  content checks only; not usable pixel coordinates). GPU import is the
  correct read path for tiled frames.

`src/export/mod.rs`

- `ExportedFrame::modifier()` returns the buffer's real modifier instead
  of hardcoded `DRM_FORMAT_MOD_LINEAR`; docs updated.
- Added `ExportedFrame::plane_offset()` (0 for these allocations) so
  import code need not hardcode the plane offset.
- `dma_buf_fd`/doc comments describe modifier-qualified Vulkan/EGL
  imports.

`src/export/wgpu_linux.rs`

- The crate's own wgpu import creates the Vulkan image with the frame's
  real modifier and plane offset instead of `MODIFIER_LINEAR`/offset 0.

## Verification (this machine)

- `gpui/examples/export_probe.rs`: 5 s headless run, `updates=75
  frames=70 errors=0`, first frame `640x360 fourcc=0x34325241
  modifier=0x0300000000cdb014 stride=2560 plane_offset=0 fd_ok=true`.
- `renderer/examples/import_engine_probe.rs` (wgpu 30 Vulkan, the
  crate's `into_wgpu_texture`): 640x360 imported, readback
  `pixels=230400 non_black=230400 distinct_colors=19119 alpha_zero=0`.
- `cargo test --manifest-path vendor/mpv-engine/Cargo.toml --features
  export --test export_linux`: 3 passed.
- `... --features wgpu --test export_wgpu`: 3 passed.

## Downstream note

The leafbooru **gpui** shell imports through `wgpu-external-frame` on the
wgpu 29 device gpui-ce creates. wgpu-hal 29 never enables
`VK_EXT_image_drm_format_modifier` (wgpu-hal 30 does), and
`wgpu-external-frame` asserts it is enabled, so that import path is
blocked on wgpu 29 regardless of the export patch. The engine's own
wgpu 30 path (used by the desktop renderer) works.

## Rune port addition: `render_update` + `report_swap`

The Rune shell renders software frames on its own worker. Upstream's public API had
`render_sw_with` but no way to consume `mpv_render_context_update` or call
`mpv_render_context_report_swap`, so mpv had no presentation feedback and paced playback off its
fallback clock (a 3 s clip advanced ~0.25 s of media in ~1.4 s of wall time in headless runs).

- `Engine::render_update()` already existed upstream and is now called on the render worker
  before each render to consume the update flag.
- New public `Engine::report_swap()` forwards to `mpv_render_context_report_swap` on the attached
  backend (GL and software; exported frames are a no-op). Called right after a successful
  `render_sw_with`.

## Starsync GPU-spike addition: prefer `RENDERING|SCANOUT` on Linux

- `create_bo`'s preferred allocation is now
  `GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT` (`GBM_BO_USE_SCANOUT = 1 << 0`
  per `/usr/include/gbm.h`) instead of `GBM_BO_USE_RENDERING` alone.
  On NVIDIA Pascal / driver 580 this changes the allocated modifier from
  `0x0300000000cdb014` to `0x03000000004fe014`. Rationale (Starsync, not
  upstream): Rune's pin importer accepts the scanout modifier but
  rejects the render-only one (`plan_import` not-found for ARGB8888).
  Full evidence: `docs/notes/gpu-export-vendor-patches.md` in the
  Starsync repo. The forced-linear retry path is unchanged.

Additive API only; the GPUI path is unchanged and does not call it. Verified by
`rune/app/src/video.rs::tests::the_fixture_clip_renders_a_frame`: the fixture clip reports
`duration 3.0`, and 0.8 s of polling advances `time-pos` to 0.79 s.

## Starsync addition: error-level log events (`PlaybackEvent::Log`)

Shader compile/load failures in mpv surface only as log lines (the
`glsl-shaders` property still reads back as set, and mpv renders
without the shader). Starsync's shader failure path (mirroring the
Flutter app) needs to observe them, so:

- `EngineBuilder::build` requests error-level log messages
  (`mpv_request_log_messages("error")`, best-effort).
- `pump_events` maps `Event::LogMessage` to the new additive
  `PlaybackEvent::Log { prefix, level, text }` variant instead of
  dropping it.

Consumers that ignore the variant are unaffected. Removal condition:
upstream surfaces log messages (or a shader-failure property) itself.


## Optional Linux wgpu import

Linux callers pass the matching queue to `into_wgpu_texture(&device, &queue)`.
The importer records an external ownership acquire from GENERAL into the
shader-read layout through a wgpu command encoder. It holds the imported
allocation and frame until both the acquire and texture use retire. AB30
uses Rgb10a2Unorm. The Rune desktop uses its separate native surface path.

## Linux export allocation identity

`ExportedFrame::buffer_id()` identifies the pool allocation across frame
reuse. This lets the session cache imports without querying procfs or
depending on recycled fd numbers. Retire this patch when upstream exposes
a stable DMA-BUF allocation ID.

## Export pool locking

Reserve slots under the pool lock and perform GPU allocation and deletion
on the render thread after unlocking. Return a presented frame before
notifying waiters, with the swap and retry flags set in the same critical
section. Retire when the upstream pool uses equivalent synchronization.

## Change-only property observations

`Engine::observe_changes` requests MPV_FORMAT_NONE so list changes can
invalidate cached metadata without copying the list into events. Empty
property notifications produce `PlaybackEvent::PropertyInvalidated`, also
covering unavailable values. Remove once upstream exposes this observation mode.

## Linux AB30 import layouts

The consumer may configure supported non-linear AB30 modifiers before
the first 10-bit request. GBM selects from those layouts. Reject implicit
or multi-plane buffers and retry with explicit linear storage if allocation
or EGL setup fails. Consumers without a list retain linear AB30. Remove
when upstream supports importer-provided layouts for 10-bit exports.
