//! Process-wide workers shared by windows and tabs.
use std::io;
use std::sync::OnceLock;

use tokio::runtime::Builder;
use tokio::runtime::Runtime;

/// Run a finite blocking operation without occupying a reactor worker.
/// The caller delivers its result through the window or session channel.
pub fn spawn_blocking(job: impl FnOnce() + Send + 'static) -> io::Result<()> {
    io_runtime()?.spawn_blocking(job);
    Ok(())
}

// Windows can close and reopen while PTY drains and launch requests are
// outstanding. The reactor must outlive every individual window.
pub fn io_runtime() -> io::Result<&'static Runtime> {
    static IO: OnceLock<io::Result<Runtime>> = OnceLock::new();
    IO.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("term-io")
            .enable_io()
            .enable_time()
            .build()
    })
    .as_ref()
    .map_err(|err| io::Error::new(err.kind(), err.to_string()))
}
