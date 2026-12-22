//! Window memory: the window's normal size, position and maximized
//! state across runs.
//!
//! Port of Dart `platform/desktop/window_memory.dart` as pure logic
//! plus a small JSON store (`<data dir>/window_bounds.json`, matching
//! Dart's settings key `windowBounds` keys `w`/`h`/`x`/`y`/`max`; an
//! extra `scale` records the physical-to-logical factor used to hand
//! the bounds to Rune's `App::window_placement`). The saved bounds are
//! the normal (unmaximized) ones in logical points; fullscreen and
//! minimized states are never saved; a saved position is restored only
//! when its title-area grip still overlaps a connected display's
//! visible area, else the window centres; on Wayland only the size and
//! maximized state come back (the compositor owns placement). Saves are
//! debounced by [`SAVE_DEBOUNCE`] and also written on close.
//!
//! `WindowMemory` is the pure model (tests inject displays and paths);
//! `RuntimeWindowMemory` adds the pending debounce snapshot for the app
//! hooks in `main.rs`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::paths::{self, Env, Os};

/// The size to open at without a usable saved one (Flutter default).
pub const DEFAULT_SIZE: (f32, f32) = (1280.0, 720.0);
/// The smallest window (Dart `WindowOptions.minimumSize`).
pub const MIN_SIZE: (f32, f32) = (160.0, 90.0);
/// How long window events are coalesced before a save runs.
pub const SAVE_DEBOUNCE: Duration = Duration::from_millis(400);
/// The store file beside the identity/settings files.
pub const WINDOW_BOUNDS_FILE: &str = "window_bounds.json";
/// The store is tiny; never read an unbounded file.
const MAX_STORE_BYTES: u64 = 64 * 1024;

/// A rectangle in logical desktop points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Dart `Rect.overlaps`: any positive overlap.
    pub fn overlaps(&self, other: &Rect) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }

    /// The title-area grip Dart checks: the leftmost 100 px (or the
    /// rect's width when narrower) and the top 50 px.
    pub fn title_grip(&self) -> Rect {
        let width = if self.width.is_finite() {
            self.width.clamp(0.0, 100.0)
        } else {
            0.0
        };
        Rect::new(self.x, self.y, width, 50.0)
    }
}

/// One connected display's visible (work) area in logical points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayArea {
    pub visible: Rect,
}

impl DisplayArea {
    pub fn visible(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            visible: Rect::new(x, y, width, height),
        }
    }
}

/// The saved bounds (`settings.windowBounds` keys plus our `scale`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedBounds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(default)]
    pub max: bool,
    /// Physical pixels per logical point on the window's display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
}

fn finite(v: f64) -> bool {
    v.is_finite()
}

fn valid_scale(scale: Option<f64>) -> f64 {
    scale
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0)
}

/// What the window backend knows right now (logical points).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowSnapshot {
    pub full_screen: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub bounds: Rect,
    pub scale: Option<f64>,
}

/// What to restore at startup (Dart `WindowMemory` getters).
#[derive(Debug, Clone, PartialEq)]
pub struct RestorePlan {
    pub size: (f32, f32),
    pub position: Option<(f64, f64)>,
    pub center: bool,
    pub maximize: bool,
}

/// The size to open at: the last normal size (at least 160×90),
/// else [`DEFAULT_SIZE`].
pub fn size_from_saved(saved: Option<&SavedBounds>) -> (f32, f32) {
    let Some(saved) = saved else {
        return DEFAULT_SIZE;
    };
    match (saved.w, saved.h) {
        (Some(w), Some(h))
            if finite(w)
                && finite(h)
                && w <= f64::from(f32::MAX)
                && h <= f64::from(f32::MAX)
                && w >= MIN_SIZE.0 as f64
                && h >= MIN_SIZE.1 as f64 =>
        {
            (w as f32, h as f32)
        }
        _ => DEFAULT_SIZE,
    }
}

/// Whether a saved position exists to place the window at (Wayland
/// cannot place its own windows).
pub fn has_position_from_saved(saved: Option<&SavedBounds>, can_place: bool) -> bool {
    let Some(saved) = saved else {
        return false;
    };
    can_place
        && saved.x.is_some_and(finite)
        && saved.y.is_some_and(finite)
}

/// Whether the window's title-area grip overlaps a display's visible
/// area (Dart `_onSomeDisplay`: `area.overlaps(grip)`).
pub fn on_some_display(rect: &Rect, displays: &[DisplayArea]) -> bool {
    let grip = rect.title_grip();
    displays.iter().any(|d| d.visible.overlaps(&grip))
}

/// Clamp `size` to the display's work area without going below
/// [`MIN_SIZE`].
pub fn clamp_size_to_work_area(size: (f32, f32), work: Option<Rect>) -> (f32, f32) {
    let Some(work) = work else {
        return size;
    };
    if !(work.width.is_finite() && work.height.is_finite() && work.width > 0.0 && work.height > 0.0) {
        return size;
    }
    let max_w = work.width.max(MIN_SIZE.0 as f64) as f32;
    let max_h = work.height.max(MIN_SIZE.1 as f64) as f32;
    (size.0.min(max_w), size.1.min(max_h))
}

/// The restore decision for the saved bounds and connected displays.
pub fn restore_plan(
    saved: Option<&SavedBounds>,
    displays: &[DisplayArea],
    can_place: bool,
) -> RestorePlan {
    let Some(saved) = saved else {
        return RestorePlan {
            size: DEFAULT_SIZE,
            position: None,
            center: true,
            maximize: false,
        };
    };
    let mut size = size_from_saved(Some(saved));
    let has_position = has_position_from_saved(Some(saved), can_place);
    let mut position = None;
    if has_position {
        let x = saved.x.unwrap_or(0.0);
        let y = saved.y.unwrap_or(0.0);
        let rect = Rect::new(x, y, f64::from(size.0), f64::from(size.1));
        if on_some_display(&rect, displays) {
            let grip = rect.title_grip();
            if let Some(display) = displays.iter().find(|d| d.visible.overlaps(&grip)) {
                size = clamp_size_to_work_area(size, Some(display.visible));
            }
            position = Some((x, y));
        }
    }
    if position.is_none() {
        // The caller puts the current monitor first. Use its work area
        // even when the compositor owns positioning.
        size = clamp_size_to_work_area(size, displays.first().map(|display| display.visible));
    }
    RestorePlan {
        size,
        position,
        center: position.is_none(),
        maximize: saved.max,
    }
}

/// The bounds to store now, or `None` when nothing may be written
/// (fullscreen or minimized: the normal bounds are not what the user
/// sees). Mirrors Dart's `WindowMemory.save`: `max` always; size (and
/// position where placing is allowed) only while not maximized.
pub fn compute_saved_from(
    previous: Option<&SavedBounds>,
    snapshot: WindowSnapshot,
    can_place: bool,
) -> Option<SavedBounds> {
    if snapshot.full_screen || snapshot.minimized {
        return None;
    }
    let mut saved = previous.cloned().unwrap_or_default();
    saved.max = snapshot.maximized;
    if !snapshot.maximized {
        let bounds = snapshot.bounds;
        if finite(bounds.width) && finite(bounds.height) && bounds.width > 0.0 && bounds.height > 0.0 {
            saved.w = Some(bounds.width);
            saved.h = Some(bounds.height);
        }
        if can_place && finite(bounds.x) && finite(bounds.y) {
            saved.x = Some(bounds.x);
            saved.y = Some(bounds.y);
        }
        if let Some(scale) = snapshot.scale.filter(|s| s.is_finite() && *s > 0.0) {
            saved.scale = Some(scale);
        }
    }
    Some(saved)
}

/// `!(Linux && WAYLAND_DISPLAY is set non-empty)` from Dart.
pub fn can_place(linux: bool, wayland_display: Option<&str>) -> bool {
    !(linux && wayland_display.is_some_and(|v| !v.is_empty()))
}

/// [`can_place`] for this platform and environment.
pub fn can_place_current() -> bool {
    can_place(
        cfg!(target_os = "linux"),
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
    )
}

/// `<data dir>/window_bounds.json`.
pub fn bounds_path(os: Os, env: Env<'_>) -> PathBuf {
    paths::data_dir(os, env).join(WINDOW_BOUNDS_FILE)
}

pub fn bounds_path_current() -> PathBuf {
    bounds_path(paths::current(), paths::env())
}

/// Reads the bounds file capped, tolerating missing/garbage fields
/// (`w is num` semantics from Dart) and ignoring unknown keys.
pub fn load_file(path: &Path) -> Option<SavedBounds> {
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_STORE_BYTES).read_to_string(&mut text).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let object = value.as_object()?;
    let num = |key: &str| object.get(key).and_then(serde_json::Value::as_f64);
    Some(SavedBounds {
        w: num("w"),
        h: num("h"),
        x: num("x"),
        y: num("y"),
        max: object
            .get("max")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        scale: num("scale"),
    })
}

/// Writes `bounds` atomically (temp file beside the target + rename).
pub fn save_file(path: &Path, bounds: &SavedBounds) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "window bounds path has no parent",
        ));
    };
    std::fs::create_dir_all(parent)?;
    let body = serde_json::to_string(bounds)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let tmp = parent.join(format!(
        "{WINDOW_BOUNDS_FILE}.tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write as _;
        let mut file = options.open(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The pure window-memory model backed by one store file.
pub struct WindowMemory {
    path: PathBuf,
    can_place: bool,
    saved: Option<SavedBounds>,
}

impl WindowMemory {
    pub fn new(path: PathBuf, can_place: bool) -> Self {
        let saved = load_file(&path);
        Self {
            path,
            can_place,
            saved,
        }
    }

    /// In-memory instance with fixed bounds (tests; no file read).
    pub fn with_saved(path: PathBuf, can_place: bool, saved: Option<SavedBounds>) -> Self {
        Self {
            path,
            can_place,
            saved,
        }
    }

    pub fn can_place(&self) -> bool {
        self.can_place
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn saved(&self) -> Option<&SavedBounds> {
        self.saved.as_ref()
    }

    pub fn size(&self) -> (f32, f32) {
        size_from_saved(self.saved.as_ref())
    }

    pub fn has_position(&self) -> bool {
        has_position_from_saved(self.saved.as_ref(), self.can_place)
    }

    pub fn restore_plan(&self, displays: &[DisplayArea]) -> RestorePlan {
        restore_plan(self.saved.as_ref(), displays, self.can_place)
    }

    /// Update placement immediately and queue changed bounds for disk.
    /// Fullscreen and minimized snapshots leave normal placement alone.
    pub fn save_snapshot(&mut self, snapshot: WindowSnapshot) -> bool {
        let Some(saved) = compute_saved_from(self.saved.as_ref(), snapshot, self.can_place) else {
            return false;
        };
        if self.saved.as_ref() == Some(&saved) {
            return true;
        }
        if !crate::state::settings::persist_bounds(self.path.clone(), saved.clone()) {
            eprintln!("starsync: window memory: persistence worker unavailable");
            return false;
        }
        self.saved = Some(saved);
        true
    }

    /// What startup should open with. `StartPlacement` values are
    /// logical points (main converts to Rune's physical placement using
    /// `scale`).
    pub fn startup(&self) -> Startup {
        let Some(saved) = &self.saved else {
            return Startup::default();
        };
        let size = size_from_saved(Some(saved));
        let has_position = has_position_from_saved(Some(saved), self.can_place);
        let position = if has_position {
            Some((saved.x.unwrap_or(0.0), saved.y.unwrap_or(0.0)))
        } else {
            None
        };
        Startup {
            size,
            centered: !has_position,
            placement: Some(StartPlacement {
                position,
                size: (f64::from(size.0), f64::from(size.1)),
                scale: valid_scale(saved.scale),
                maximized: saved.max,
            }),
        }
    }
}

/// What to hand Rune's `App::window_placement` at startup (logical
/// points plus the scale to convert to physical pixels).
#[derive(Debug, Clone, PartialEq)]
pub struct StartPlacement {
    pub position: Option<(f64, f64)>,
    pub size: (f64, f64),
    pub scale: f64,
    pub maximized: bool,
}

/// The startup window choice.
#[derive(Debug, Clone, PartialEq)]
pub struct Startup {
    pub size: (f32, f32),
    pub placement: Option<StartPlacement>,
    pub centered: bool,
}

impl Default for Startup {
    fn default() -> Self {
        Self {
            size: DEFAULT_SIZE,
            placement: None,
            centered: true,
        }
    }
}

/// Result of a runtime poll.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowPoll {
    Idle,
    /// Save due after this many seconds; schedule a wake.
    Wait(f64),
    Saved,
}

struct PendingSave {
    snapshot: WindowSnapshot,
    due: f64,
}

/// Runtime wrapper for the app hooks: tracks the latest snapshot,
/// coalesces saves over [`SAVE_DEBOUNCE`] on the poll clock, and
/// remembers the last snapshot for the close-time save (Wayland has no
/// placement query, only `Resized` events).
pub struct RuntimeWindowMemory {
    memory: WindowMemory,
    pending: Option<PendingSave>,
    last_snapshot: Option<WindowSnapshot>,
}

impl RuntimeWindowMemory {
    pub fn new(path: PathBuf, can_place: bool) -> Self {
        Self {
            memory: WindowMemory::new(path, can_place),
            pending: None,
            last_snapshot: None,
        }
    }

    pub fn load_default() -> Self {
        Self::new(bounds_path_current(), can_place_current())
    }

    pub fn can_place(&self) -> bool {
        self.memory.can_place()
    }

    pub fn memory(&self) -> &WindowMemory {
        &self.memory
    }

    pub fn last_snapshot(&self) -> Option<WindowSnapshot> {
        self.last_snapshot
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// A window event (placement on X11/Windows, or a resize on
    /// Wayland): keep the newest snapshot and restart the debounce.
    pub fn note_snapshot(&mut self, snapshot: WindowSnapshot, now: f64) {
        self.last_snapshot = Some(snapshot);
        self.pending = Some(PendingSave {
            snapshot,
            due: now + SAVE_DEBOUNCE.as_secs_f64(),
        });
    }

    /// Wayland: no position/placement events; track the logical
    /// content size from `Resized` (physical pixels / scale) with the
    /// confirmed maximized and fullscreen state.
    pub fn note_wayland_resize(
        &mut self,
        width_px: u32,
        height_px: u32,
        scale: f64,
        maximized: bool,
        full_screen: bool,
        now: f64,
    ) {
        if self.memory.can_place() {
            return;
        }
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let width = f64::from(width_px) / scale;
        let height = f64::from(height_px) / scale;
        if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
            return;
        }
        self.note_snapshot(
            WindowSnapshot {
                full_screen,
                minimized: false,
                maximized,
                bounds: Rect::new(0.0, 0.0, width, height),
                scale: Some(scale),
            },
            now,
        );
    }

    /// Poll clock: write the pending snapshot once its debounce runs
    /// out (or report how long is left so the caller can wake).
    pub fn poll(&mut self, now: f64) -> WindowPoll {
        let Some(pending) = &self.pending else {
            return WindowPoll::Idle;
        };
        let left = pending.due - now;
        if left > 0.000_001 {
            return WindowPoll::Wait(left);
        }
        let pending = self.pending.take().expect("pending checked above");
        self.memory.save_snapshot(pending.snapshot);
        WindowPoll::Saved
    }

    /// Queue the final snapshot on close, bypassing any pending debounce.
    pub fn save_now(&mut self, snapshot: WindowSnapshot) {
        self.pending = None;
        self.last_snapshot = Some(snapshot);
        self.memory.save_snapshot(snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::settings::flush_persist_worker;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "starsync-window-memory-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bounds(w: f64, h: f64, x: f64, y: f64, max: bool) -> SavedBounds {
        SavedBounds {
            w: Some(w),
            h: Some(h),
            x: Some(x),
            y: Some(y),
            max,
            scale: Some(1.0),
        }
    }

    fn snapshot(full: bool, min: bool, max: bool, x: f64, y: f64, w: f64, h: f64) -> WindowSnapshot {
        WindowSnapshot {
            full_screen: full,
            minimized: min,
            maximized: max,
            bounds: Rect::new(x, y, w, h),
            scale: Some(1.0),
        }
    }

    #[test]
    fn size_falls_back_to_the_default_when_unusable() {
        assert_eq!(size_from_saved(None), DEFAULT_SIZE);
        assert_eq!(size_from_saved(Some(&bounds(1000.0, 600.0, 0.0, 0.0, false))), (1000.0, 600.0));
        assert_eq!(size_from_saved(Some(&bounds(159.0, 600.0, 0.0, 0.0, false))), DEFAULT_SIZE);
        assert_eq!(size_from_saved(Some(&bounds(1000.0, 89.0, 0.0, 0.0, false))), DEFAULT_SIZE);
        assert_eq!(size_from_saved(Some(&SavedBounds { w: Some(1000.0), ..Default::default() })), DEFAULT_SIZE);
        assert_eq!(
            size_from_saved(Some(&SavedBounds { w: Some(f64::NAN), h: Some(600.0), ..Default::default() })),
            DEFAULT_SIZE
        );
        assert_eq!(size_from_saved(Some(&bounds(MIN_SIZE.0 as f64, MIN_SIZE.1 as f64, 0.0, 0.0, false))), MIN_SIZE);
    }

    #[test]
    fn position_exists_only_where_placing_is_allowed() {
        let saved = bounds(1280.0, 720.0, 30.0, 40.0, false);
        assert!(has_position_from_saved(Some(&saved), true));
        assert!(!has_position_from_saved(Some(&saved), false), "Wayland cannot place");
        let mut no_xy = saved.clone();
        no_xy.x = None;
        assert!(!has_position_from_saved(Some(&no_xy), true));
        let mut nan = saved;
        nan.y = Some(f64::NAN);
        assert!(!has_position_from_saved(Some(&nan), true));
        assert!(!has_position_from_saved(None, true));
    }

    #[test]
    fn restore_plan_places_centres_maximizes_and_clamps() {
        let displays = vec![DisplayArea::visible(0.0, 0.0, 1920.0, 1080.0)];

        // No saved bounds: default size, centred.
        assert_eq!(
            restore_plan(None, &displays, true),
            RestorePlan { size: DEFAULT_SIZE, position: None, center: true, maximize: false }
        );

        // Saved position on the display.
        let p = restore_plan(Some(&bounds(800.0, 600.0, 100.0, 50.0, false)), &displays, true);
        assert_eq!(p.position, Some((100.0, 50.0)));
        assert!(!p.center);
        assert_eq!(p.size, (800.0, 600.0));

        // Maximized when it was.
        let p = restore_plan(Some(&bounds(800.0, 600.0, 100.0, 50.0, true)), &displays, true);
        assert_eq!(p.position, Some((100.0, 50.0)));
        assert!(p.maximize);

        // Off screen: centred.
        let p = restore_plan(Some(&bounds(800.0, 600.0, 5000.0, 50.0, false)), &displays, true);
        assert_eq!(p.position, None);
        assert!(p.center);
        assert_eq!(p.size, (800.0, 600.0));

        // Second display's visible area counts.
        let two = vec![
            DisplayArea::visible(0.0, 0.0, 1920.0, 1080.0),
            DisplayArea::visible(1920.0, 0.0, 1920.0, 1080.0),
        ];
        let p = restore_plan(Some(&bounds(800.0, 600.0, 2500.0, 50.0, false)), &two, true);
        assert_eq!(p.position, Some((2500.0, 50.0)));

        // Oversized saved size clamps to the work area it opens on.
        let p = restore_plan(Some(&bounds(3000.0, 2000.0, 100.0, 50.0, false)), &displays, true);
        assert_eq!(p.size, (1920.0, 1080.0));
        // A display smaller than the minimum keeps the minimum size.
        let tiny = vec![DisplayArea::visible(0.0, 0.0, 100.0, 50.0)];
        let p = restore_plan(Some(&bounds(3000.0, 2000.0, 0.0, 0.0, false)), &tiny, true);
        assert_eq!(p.size, MIN_SIZE);

        // Wayland: no position, size and maximized come back, centred flag ignored by the platform.
        let p = restore_plan(Some(&bounds(800.0, 600.0, 100.0, 50.0, true)), &displays, false);
        assert_eq!(p.position, None);
        assert!(p.center);
        assert_eq!(p.size, (800.0, 600.0));
        assert!(p.maximize);
    }

    #[test]
    fn oversize_restore_is_bounded_without_a_usable_position() {
        let displays = [
            DisplayArea::visible(0., 0., 960., 540.),
            DisplayArea::visible(960., 0., 1920., 1080.),
        ];
        let saved = bounds(3200., 1800., 5000., 0., true);
        for can_place in [false, true] {
            let plan = restore_plan(Some(&saved), &displays, can_place);
            assert_eq!(plan.size, (960., 540.));
            assert!(plan.position.is_none() && plan.maximize);
        }
        let second = bounds(3200., 1800., 1200., 10., false);
        assert_eq!(restore_plan(Some(&second), &displays, true).size, (1920., 1080.));
        for (w, h) in [(f64::MAX, 720.), (1280., f64::MAX)] {
            assert_eq!(size_from_saved(Some(&bounds(w, h, 0., 0., false))), DEFAULT_SIZE);
        }
    }

    #[test]
    fn restore_grip_follows_darts_overlaps_rule() {
        let displays = vec![DisplayArea::visible(0.0, 0.0, 1920.0, 1080.0)];
        // Title grip is the leftmost 100 px, top 50 px; any overlap counts
        // (Dart `area.overlaps(grip)`).
        let p = restore_plan(Some(&bounds(2000.0, 800.0, -50.0, 10.0, false)), &displays, true);
        assert_eq!(p.position, Some((-50.0, 10.0)), "half the grip overlaps");
        let p = restore_plan(Some(&bounds(2000.0, 800.0, -1900.0, 10.0, false)), &displays, true);
        assert_eq!(p.position, None, "leftmost 100 px grip is off the left edge");
        let p = restore_plan(Some(&bounds(2000.0, 800.0, -100.0, 10.0, false)), &displays, true);
        assert_eq!(p.position, None, "grip ends exactly at the left edge");
        let p = restore_plan(Some(&bounds(2000.0, 800.0, 500.0, 1080.0, false)), &displays, true);
        assert_eq!(p.position, None, "grip starts below the display");
        let p = restore_plan(Some(&bounds(2000.0, 800.0, 500.0, 1070.0, false)), &displays, true);
        assert_eq!(p.position, Some((500.0, 1070.0)), "10 px of the grip still overlaps");

        let r = Rect::new(0.0, 0.0, 100.0, 100.0);
        assert!(r.overlaps(&Rect::new(50.0, 50.0, 100.0, 100.0)));
        assert!(!r.overlaps(&Rect::new(100.0, 0.0, 100.0, 100.0)));
        let wide = Rect::new(-1900.0, 10.0, 2000.0, 800.0);
        assert_eq!(wide.title_grip(), Rect::new(-1900.0, 10.0, 100.0, 50.0));
        assert_eq!(Rect::new(0.0, 0.0, 60.0, 800.0).title_grip().width, 60.0);
    }

    #[test]
    fn compute_saved_matches_the_dart_rules() {
        let previous = bounds(800.0, 600.0, 10.0, 20.0, false);

        // Normal: size and place updated.
        let saved = compute_saved_from(
            Some(&previous),
            snapshot(false, false, false, 30.0, 40.0, 1000.0, 700.0),
            true,
        )
        .unwrap();
        assert_eq!(saved.w, Some(1000.0));
        assert_eq!(saved.h, Some(700.0));
        assert_eq!(saved.x, Some(30.0));
        assert_eq!(saved.y, Some(40.0));
        assert!(!saved.max);

        // Maximized: only the flag changes; normal bounds survive.
        let saved = compute_saved_from(
            Some(&previous),
            snapshot(false, false, true, 0.0, 0.0, 1920.0, 1080.0),
            true,
        )
        .unwrap();
        assert!(saved.max);
        assert_eq!(saved.w, Some(800.0));
        assert_eq!(saved.h, Some(600.0));
        assert_eq!(saved.x, Some(10.0));
        assert_eq!(saved.y, Some(20.0));

        // Wayland: no position written; a previously stored position is
        // preserved like Dart's map copy, a bare one stays bare.
        let mut bare = previous.clone();
        bare.x = None;
        bare.y = None;
        let saved = compute_saved_from(
            Some(&bare),
            snapshot(false, false, false, 30.0, 40.0, 1000.0, 700.0),
            false,
        )
        .unwrap();
        assert!(saved.x.is_none() && saved.y.is_none());
        assert_eq!(saved.w, Some(1000.0));
        let saved = compute_saved_from(
            Some(&previous),
            snapshot(false, false, false, 30.0, 40.0, 1000.0, 700.0),
            false,
        )
        .unwrap();
        assert_eq!(saved.x, Some(10.0));
        assert_eq!(saved.w, Some(1000.0));

        // Fullscreen and minimized: nothing stored.
        assert!(compute_saved_from(
            Some(&previous),
            snapshot(true, false, false, 0.0, 0.0, 100.0, 100.0),
            true
        )
        .is_none());
        assert!(compute_saved_from(
            Some(&previous),
            snapshot(false, true, false, 0.0, 0.0, 100.0, 100.0),
            true
        )
        .is_none());
    }

    #[test]
    fn can_place_depends_on_wayland_only_on_linux() {
        assert!(can_place(false, None));
        assert!(can_place(true, None));
        assert!(can_place(true, Some("")));
        assert!(!can_place(true, Some("wayland-0")));
        assert!(can_place(false, Some("wayland-0")), "Windows ignores WAYLAND_DISPLAY");
    }

    #[test]
    fn store_path_and_file_roundtrip() {
        let env_map = [("XDG_DATA_HOME", "/xdg/data"), ("HOME", "/home/me")]
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>();
        let get = |key: &str| env_map.get(key).map(|v| std::ffi::OsString::from(*v));
        assert_eq!(
            bounds_path(Os::Linux, &get),
            PathBuf::from("/xdg/data/starsync/window_bounds.json")
        );

        let dir = temp_dir("store");
        let path = dir.join("window_bounds.json");
        assert_eq!(load_file(&path), None, "missing file");
        let saved = bounds(1280.0, 720.0, 10.0, 20.0, true);
        save_file(&path, &saved).unwrap();
        assert_eq!(load_file(&path), Some(saved));
        // No temp files left behind.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());

        // Tolerates garbage and unknown keys / wrong field types.
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load_file(&path), None);
        std::fs::write(&path, r#"{"w": 900, "h": "bad", "x": 5, "max": true, "extra": 1}"#).unwrap();
        assert_eq!(
            load_file(&path),
            Some(SavedBounds {
                w: Some(900.0),
                h: None,
                x: Some(5.0),
                y: None,
                max: true,
                scale: None,
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_round_trips_and_startup_maps_dart_getters() {
        let dir = temp_dir("memory");
        let path = dir.join("window_bounds.json");
        let mut memory = WindowMemory::new(path.clone(), true);
        assert_eq!(memory.size(), DEFAULT_SIZE);
        assert!(!memory.has_position());
        assert_eq!(memory.startup(), Startup::default());

        assert!(memory.save_snapshot(WindowSnapshot {
            full_screen: false,
            minimized: false,
            maximized: false,
            bounds: Rect::new(11.0, 22.0, 900.0, 500.0),
            scale: Some(2.0),
        }));
        assert_eq!(memory.size(), (900.0, 500.0));
        assert!(memory.has_position());
        let startup = memory.startup();
        assert_eq!(startup.size, (900.0, 500.0));
        assert!(!startup.centered);
        assert_eq!(
            startup.placement,
            Some(StartPlacement {
                position: Some((11.0, 22.0)),
                size: (900.0, 500.0),
                scale: 2.0,
                maximized: false,
            })
        );
        flush_persist_worker();
        // Reloading from disk gives the same memory.
        let reloaded = WindowMemory::new(path.clone(), true);
        assert_eq!(reloaded.saved(), memory.saved());

        // Fullscreen saves nothing; the normal bounds stay.
        assert!(!memory.save_snapshot(snapshot(true, false, false, 0.0, 0.0, 1920.0, 1080.0)));
        assert_eq!(memory.size(), (900.0, 500.0));

        // Maximized keeps the normal bounds and restores maximized.
        assert!(memory.save_snapshot(snapshot(false, false, true, 0.0, 0.0, 1920.0, 1080.0)));
        let startup = memory.startup();
        assert_eq!(startup.size, (900.0, 500.0));
        assert!(startup.placement.unwrap().maximized);

        flush_persist_worker();
        // Wayland memory keeps size+max, drops position and centres.
        let wayland = WindowMemory::with_saved(path, false, Some(bounds(900.0, 500.0, 11.0, 22.0, true)));
        let startup = wayland.startup();
        assert!(startup.centered);
        let placement = startup.placement.unwrap();
        assert_eq!(placement.position, None);
        assert_eq!(placement.size, (900.0, 500.0));
        assert!(placement.maximized);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_debounces_and_batches_resizes() {
        let dir = temp_dir("runtime");
        let path = dir.join("window_bounds.json");
        let mut runtime = RuntimeWindowMemory::new(path.clone(), true);
        runtime.note_snapshot(snapshot(false, false, false, 1.0, 1.0, 300.0, 200.0), 1.0);
        runtime.note_snapshot(snapshot(false, false, false, 2.0, 2.0, 400.0, 250.0), 1.1);
        runtime.note_snapshot(snapshot(false, false, false, 3.0, 3.0, 500.0, 300.0), 1.2);
        match runtime.poll(1.3) {
            WindowPoll::Wait(left) => assert!((left - 0.3).abs() < 0.001, "{left}"),
            other => panic!("expected wait, got {other:?}"),
        }
        assert!(!path.exists(), "not written before the debounce");
        assert_eq!(runtime.poll(1.61), WindowPoll::Saved);
        flush_persist_worker();
        assert_eq!(load_file(&path).unwrap().w, Some(500.0));
        assert_eq!(load_file(&path).unwrap().x, Some(3.0));
        assert_eq!(runtime.poll(2.0), WindowPoll::Idle);

        // Maximized save keeps the normal bounds.
        runtime.note_snapshot(snapshot(false, false, true, 0.0, 0.0, 1920.0, 1080.0), 2.0);
        assert_eq!(runtime.poll(2.41), WindowPoll::Saved);
        flush_persist_worker();
        let saved = load_file(&path).unwrap();
        assert!(saved.max);
        assert_eq!(saved.w, Some(500.0));

        // Close supersedes an already queued resize and cancels the pending one.
        runtime.note_snapshot(snapshot(false, false, false, 2.0, 3.0, 600.0, 400.0), 2.5);
        assert_eq!(runtime.poll(2.91), WindowPoll::Saved);
        runtime.note_snapshot(snapshot(false, false, false, 4.0, 5.0, 640.0, 480.0), 3.0);
        runtime.save_now(snapshot(false, false, false, 4.0, 5.0, 640.0, 480.0));
        assert_eq!(runtime.poll(10.0), WindowPoll::Idle);
        flush_persist_worker();
        assert_eq!(load_file(&path).unwrap().w, Some(640.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_wayland_resize_tracks_logical_size_without_position() {
        let dir = temp_dir("wayland");
        let path = dir.join("window_bounds.json");
        // X11/Windows ignore resize events (placement drives memory).
        let mut desktop = RuntimeWindowMemory::new(dir.join("desktop.json"), true);
        desktop.note_wayland_resize(800, 600, 2.0, false, false, 1.0);
        assert!(!desktop.has_pending());

        let mut runtime = RuntimeWindowMemory::new(path.clone(), false);
        runtime.note_wayland_resize(2560, 1440, 2.0, false, false, 1.0);
        match runtime.poll(1.3) {
            WindowPoll::Wait(left) => assert!((left - 0.1).abs() < 0.001, "{left}"),
            other => panic!("expected wait, got {other:?}"),
        }
        assert_eq!(runtime.poll(1.41), WindowPoll::Saved);
        flush_persist_worker();
        let saved = load_file(&path).unwrap();
        assert_eq!((saved.w, saved.h), (Some(1280.0), Some(720.0)));
        assert!(saved.x.is_none() && saved.y.is_none());
        assert_eq!(saved.scale, Some(2.0));
        assert!(!saved.max);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
