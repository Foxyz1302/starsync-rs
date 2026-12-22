//! The main window's Rune `WindowHandle`, parked for code that runs
//! outside a `Tx` handler (attention requests, single-instance
//! activation, the close-time window save), plus the startup restore
//! check against connected displays.
//!
//! `App::on_ready` stashes the handle once the native window exists
//! and applies the Dart `WindowMemory` placement rules to whatever
//! Rune opened with: a saved position that no longer lands on a
//! connected display is centred, one Rune dropped but Dart's grip rule
//! accepts is placed, and a saved size larger than the work area is
//! clamped. Wayland keeps Rune's size/maximized restore (the
//! compositor owns placement).

use std::sync::Mutex;

use rune::{Tx, WindowHandle};

use super::window_memory::{self, DisplayArea, RuntimeWindowMemory, SavedBounds, Startup};

static HANDLE: Mutex<Option<WindowHandle>> = Mutex::new(None);

struct StartupRestore {
    display: Option<(SavedBounds, bool)>,
    runtime: Option<RuntimeWindowMemory>,
}

static STARTUP: Mutex<StartupRestore> = Mutex::new(StartupRestore { display: None, runtime: None });

/// Setup and the display-ready hook can run in either order. Give both
/// the same initial bounds, including when the file was absent.
pub fn remember_startup(runtime: Option<RuntimeWindowMemory>) -> Startup {
    let memory = runtime.as_ref().map(RuntimeWindowMemory::memory);
    let startup = memory.map(|m| m.startup()).unwrap_or_default();
    let display = memory.and_then(|m| Some((m.saved()?.clone(), m.can_place())));
    *STARTUP.lock().unwrap_or_else(|e| e.into_inner()) = StartupRestore { display, runtime };
    startup
}

pub fn take_startup_memory() -> Option<RuntimeWindowMemory> {
    STARTUP.lock().unwrap_or_else(|e| e.into_inner()).runtime.take()
}

/// Park the main window handle (called from `App::on_ready`).
pub fn stash(handle: &WindowHandle) {
    let mut slot = HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(handle.clone());
}

/// `App::on_ready`: park the handle and apply the display-validated
/// restore plan (Dart `WindowMemory.restore`).
pub fn ready(handle: &WindowHandle) {
    stash(handle);
    apply_startup_restore(handle);
}

fn apply_startup_restore(handle: &WindowHandle) {
    let restore = STARTUP.lock().unwrap_or_else(|e| e.into_inner()).display.take();
    let Some((saved, can_place)) = restore else { return };
    // Wayland still exposes the current monitor even though only the
    // compositor can position the window. Prefer it for size fallback.
    let mut displays = Vec::new();
    for display in handle.display().into_iter().chain(rune::displays()) {
        let scale = if display.scale.is_finite() && display.scale > 0.0 {
            display.scale
        } else {
            1.0
        };
        let ((work_x, work_y), (work_w, work_h)) = display.work_area();
        if work_w == 0 || work_h == 0 {
            continue;
        }
        displays.push(DisplayArea::visible(
            f64::from(work_x) / scale,
            f64::from(work_y) / scale,
            f64::from(work_w) / scale,
            f64::from(work_h) / scale,
        ));
    }
    if displays.is_empty() {
        return;
    }
    let plan = window_memory::restore_plan(Some(&saved), &displays, can_place);
    let saved_size = window_memory::size_from_saved(Some(&saved));
    if plan.size != saved_size {
        handle.resize_instant(plan.size);
    }
    if !can_place {
        return;
    }
    let current = handle.placement();
    let had_position = window_memory::has_position_from_saved(Some(&saved), can_place);
    if let Some((x, y)) = plan.position {
        let needs_move = match current {
            Some(current) => {
                let (cx, cy) = current.logical_position();
                (cx - x).abs() > 1.0 || (cy - y).abs() > 1.0
            }
            None => true,
        };
        if needs_move {
            handle.set_logical_position((x, y));
        }
    } else if plan.center && had_position {
        // The saved position no longer lands on a connected display:
        // Dart centres it.
        handle.center();
    }
}

/// The main window handle once the native window exists.
pub fn handle() -> Option<WindowHandle> {
    HANDLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Bring the main window up with another start's activation token
/// (`""` when none) or focus it through `Tx` when no handle exists yet
/// (tests, headless).
pub fn present_window(token: &str, tx: &mut Tx) {
    match handle() {
        Some(handle) => handle.activate(token.to_owned()),
        None => tx.focus_window("main"),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_bounds_are_shared_across_setup_and_display_ready() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("window_bounds.json");
        for ready_first in [false, true] {
            std::fs::write(&path, r#"{"w":900,"h":500,"x":10,"y":20}"#).unwrap();
            let plan = remember_startup(Some(RuntimeWindowMemory::new(path.clone(), true)));
            assert_eq!(plan.size, (900.0, 500.0));
            std::fs::remove_file(&path).unwrap();
            let take_display = || STARTUP.lock().unwrap().display.take();
            let display = ready_first.then(take_display).flatten();
            let runtime = take_startup_memory().unwrap();
            let (saved, can_place) = display.or_else(take_display).unwrap();
            assert_eq!(runtime.memory().saved(), Some(&saved));
            assert!(can_place);
            assert!(take_startup_memory().is_none());
        }
        assert_eq!(remember_startup(None), Startup::default());
        assert!(take_startup_memory().is_none());
    }
}
