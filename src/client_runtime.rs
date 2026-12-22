//! Desktop network tasks share one lazy runtime. The embedded server owns
//! its shutdown lifecycle separately. Keep probes and byte readers off the
//! event loop so uploads cannot block control frames or instance handoffs.

use std::sync::OnceLock;
use tokio::runtime::Runtime;

pub(crate) fn runtime() -> Option<&'static Runtime> {
    static RT: OnceLock<Option<Runtime>> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("starsync-client")
            .enable_all()
            .build()
            .ok()
    })
    .as_ref()
}
