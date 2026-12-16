//! The Settings tab interim page (Dart `shell/settings_tab.dart`).
//! The full six-page settings is queue item 8; this slice lands the
//! Jellyfin accounts + Connection sections (see the slice report).

use rune::tok::{self, type_};
use rune::{El, col, text};

use crate::state::State;

pub(crate) fn settings_view(_s: &State, dark: bool) -> El {
    let t = crate::view::theme(dark);
    col()
        .key("settings-screen")
        .w_full()
        .h_full()
        .fill(t.bg)
        .padding(20.0)
        .gap(12.0)
        .child(
            text("Settings")
                .key("settings-title")
                .font(type_::TITLE)
                .color(t.text),
        )
        .child(
            text("Jellyfin accounts and connection settings land on this page.")
                .font(type_::BODY)
                .color(t.text_secondary),
        )
}
