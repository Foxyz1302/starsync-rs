//! The remaining Settings pages (Party, Notifications & sounds,
//! Library & accounts, Help & about), filled in by the following
//! chunks of the 8a slice. Helpers are shared with
//! `view/settings.rs`.

use rune::tok;
use rune::{El, col};

use crate::state::State;

pub(crate) fn party_page(_s: &State, _t: &tok::Theme, _dark: bool) -> El {
    col().key("settings-party-page").w_full()
}

pub(crate) fn notifications_page(_s: &State, _t: &tok::Theme, _dark: bool) -> El {
    col().key("settings-notifications-page").w_full()
}

pub(crate) fn library_page(_s: &State, _t: &tok::Theme, _dark: bool) -> El {
    col().key("settings-library-page").w_full()
}

pub(crate) fn help_page(_s: &State, _t: &tok::Theme, _dark: bool) -> El {
    col().key("settings-help-page").w_full()
}
