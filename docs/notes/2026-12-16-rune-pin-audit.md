# Rune pin audit (2026-12-16)

Audit of the Rune pin `f1e6c9abc2ff…` at the cargo git checkout
(`~/.cargo/git/checkouts/rune-c9b805e9ed8a3730/f1e6c9a/`), per
owner source-of-truth order (upstream at pin first, runebooru
second). Full report during the session:
`/tmp/opencode/rune-audit/REPORT.md`. Index:
`docs/api-index.md` in the pin checkout (~1,874 entries).

## Corrections to prior claims

- **PR #7948 is in the pin** (commit `75cc05ae8`): single-surface
  Wayland 4-corner CSD rounding (10pt) + 1pt floating border
  (`window/titlebar/linux.rs`, `window/surface/corners.rs`).
  runebooru's app-side 12pt `window_corners` clip may double-apply
  on GNOME-Wayland — owner windowed verification decides
  keep-vs-retire. Superseded PR #2360 is closed upstream.
- **`DynamicTexture` does not exist at the pin** (zero hits; GPUI
  legacy). Real paths: `Pixels::replace` (buffer-recycling,
  coalescing) and `NativeSurface`
  (`push_bytes`/`push_dmabuf`/shared/Android HWB), painted via
  `El::pixels_fit` / `El::native_surface` / `El::video`;
  `ImageCache::load/file/url` → `image.pixels()`.

## Verdicts by area

- **Titlebar/corners — PARTIAL (ready, CSD-vs-clip unverified
  visually):** `Titlebar::new/own_frame/controls`,
  `Cx::is_maximized/is_full_screen/tiled_edges`,
  `corners/clip_corners/clip_rounded`,
  `Runtime::set_maximized/set_full_screen/set_window_manager_state`.
- **Motion — READY:** `tok::motion` = rune-motion tokens (springs
  0.1–1.2s); exact 320ms ease-out expressible as
  `Curve::tween(0.32, Easing::EASE_OUT)` via
  `frame_motion`/`transition_motion`/`Tx::motion_curve`;
  `Tx::animated()` for poll-driven flips. Radii morph because
  `Corners` is an animatable RADIUS lane on the layout spring.
- **Custom paint — READY:** `canvas/canvas_with` + `Shape`/`Path`
  (timeline stripes/dots live here; `examples/shapes`), gradients
  ≤16 stops, borders/shadows/clips. `backdrop_blur(σ)` over window
  content; CPU-boot degrades to fill-only; over `NativeSurface`
  test-proven (`surfaces_tests.rs`); over `Pixels` UNVERIFIED.
- **Text input — READY:** `text_input` + `.secure()` /
  `ImePurpose::Password`; `Tx::text_focused()` gates shortcuts;
  `El::on_key_preview` outermost-first including before Tab
  navigation (the Tab-claiming mechanism).
- **Popups — PARTIAL:** `Tx::popup_menu` is a **no-op `None` on
  Linux** (macOS/Windows native only). Linux popovers = in-window
  `El::anchored(..)` + `El::modal` (+ optional `El::portal`), with
  `.transition(Transition::scale_anchor(..))` for scale-in;
  `anchored_backdrop` scrim, `modal_tx`/`key_layer` exist.
- **Window state — READY:** `Tx::set_full_screen/
  toggle_full_screen/minimize/set_window_frame`, `App::on_visibility`,
  `Tx::window_visible()`, `Cx::window_focused()`. No
  minimized/position query found; Wayland ignores
  `set_window_frame` origin.
- **File dialog — READY, async-only:** `Tx::open_file(s)/
  save_file/open_folder(s)/pick_file(s)/show_file_dialog(
  FileDialogRequest)` with filters/checkboxes/multi. No example
  app; doc examples + headless tests only.
- **Clipboard — READY:** `Tx::copy_then` (text + feedback),
  `copy_image(&Image)` / `copy_rich(ClipboardImage::from_rgba/png)`
  + `copy_rich_then` (screenshots).
- **Drag — READY:** `Drag{x,y,w,h,dx,dy,data,clicks}`,
  `velocity()` pt/s, `time()`, `cancelled()/escaped()`;
  `examples/video-player` scrubber (incl. `range_value/on_step`
  a11y) is the pattern for seek/volume sliders.
