//! The `El` tree builders. No logic lives here: builders read state
//! and attach handlers that call `state`/`sync` methods. Home shows
//! whenever we are not online (or reconnecting); the session screen
//! shows once online.

pub(crate) mod chat;
pub(crate) mod home;
pub(crate) mod party;
pub(crate) mod session;

use rune::{Cx, El};

use crate::state::State;

pub(crate) fn view(s: &State, cx: &mut Cx<State>) -> El {
    if s.in_session() {
        session::session_view(s, cx)
    } else {
        home::home_view(s, cx)
    }
}
