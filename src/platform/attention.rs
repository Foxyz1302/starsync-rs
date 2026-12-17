//! Window attention (taskbar flash / urgency hint) and the Linux
//! desktop activation token this process started with.
//!
//! Port of Dart `platform/desktop/attention.dart` (`requestWindowAttention`,
//! `windowLaunchToken`) adapted to the Rune pin: `WindowHandle::request_attention`
//! maps to X11 `WM_HINTS.urgent` + `_NET_WM_STATE_DEMANDS_ATTENTION`,
//! Wayland `xdg_activation_v1` attention, and Windows `FlashWindowEx`
//! (`Attention::Critical` flashes until the window comes to the front,
//! matching the Flutter runners) without raising or unminimising the
//! window. Like the Flutter runner, a request does nothing while the
//! window is focused and a focus gain clears an active request. With no
//! handle yet (tests, headless) the request is a no-op.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use starsync_core::WindowActivity;

/// Linux env: Wayland's activation token (`XDG_ACTIVATION_TOKEN`).
pub const ACTIVATION_TOKEN_ENV: &str = "XDG_ACTIVATION_TOKEN";
/// Linux env: X11's startup id (`DESKTOP_STARTUP_ID`).
pub const DESKTOP_STARTUP_ID_ENV: &str = "DESKTOP_STARTUP_ID";

/// The desktop's activation token this process started with (Linux:
/// `XDG_ACTIVATION_TOKEN`, else `DESKTOP_STARTUP_ID`; `""` when none or
/// elsewhere). A second start hands it to the running app so the
/// compositor lets its window take focus.
pub fn window_launch_token_from(env: &HashMap<String, String>, linux: bool) -> String {
    if !linux {
        return String::new();
    }
    for name in [ACTIVATION_TOKEN_ENV, DESKTOP_STARTUP_ID_ENV] {
        if let Some(value) = env.get(name) {
            if !value.is_empty() {
                return value.clone();
            }
        }
    }
    String::new()
}

/// [`window_launch_token_from`] with this process's environment.
pub fn window_launch_token_current() -> String {
    let mut env = HashMap::new();
    for name in [ACTIVATION_TOKEN_ENV, DESKTOP_STARTUP_ID_ENV] {
        if let Ok(value) = std::env::var(name) {
            env.insert(name.to_owned(), value);
        }
    }
    window_launch_token_from(&env, cfg!(target_os = "linux"))
}

/// Whether a notice should point the desktop at the window: only when
/// the window is not focused (Dart runner: `!gtk_window_is_active`,
/// `GetForegroundWindow() != hwnd`).
pub fn should_request(activity: WindowActivity) -> bool {
    activity != WindowActivity::Focused
}

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Ask the desktop to point at the window (nudge). Returns whether a
/// request was sent.
pub fn request(activity: WindowActivity) -> bool {
    if !should_request(activity) {
        return false;
    }
    let Some(handle) = crate::platform::window::handle() else {
        return false;
    };
    handle.request_attention(Some(rune::Attention::Critical));
    ACTIVE.store(true, Ordering::SeqCst);
    true
}

/// The window came to the front: clear a pending attention request
/// (Dart runner's focus-in clears the urgency hint). Returns whether
/// anything was active.
pub fn clear() -> bool {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return false;
    }
    let Some(handle) = crate::platform::window::handle() else {
        return false;
    };
    handle.request_attention(None);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_token_reads_wayland_then_x11_then_empty() {
        let mut env = HashMap::new();
        assert_eq!(window_launch_token_from(&env, true), "");
        assert_eq!(window_launch_token_from(&env, false), "");

        env.insert(ACTIVATION_TOKEN_ENV.to_owned(), "wl/1".to_owned());
        env.insert(DESKTOP_STARTUP_ID_ENV.to_owned(), "x11/2".to_owned());
        assert_eq!(window_launch_token_from(&env, true), "wl/1");
        env.insert(ACTIVATION_TOKEN_ENV.to_owned(), String::new());
        assert_eq!(window_launch_token_from(&env, true), "x11/2");
        assert_eq!(window_launch_token_from(&env, false), "");
    }

    #[test]
    fn attention_only_requests_when_unfocused_or_minimised() {
        assert!(!should_request(WindowActivity::Focused));
        assert!(should_request(WindowActivity::Unfocused));
        assert!(should_request(WindowActivity::Minimised));
        assert!(should_request(WindowActivity::Hidden));
    }

    #[test]
    fn attention_request_without_a_window_handle_is_a_noop() {
        assert!(!request(WindowActivity::Focused));
        // Headless tests have no native window: never panics, no request sent.
        assert!(!request(WindowActivity::Unfocused));
        assert!(!clear());
    }
}
