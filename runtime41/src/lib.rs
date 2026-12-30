//! Process-wide workers shared by windows and tabs.
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;

use tokio::runtime::Builder;
use tokio::runtime::Runtime;

mod blocking;
mod render_wake;
mod slots;

pub use blocking::set_worker_retire_hook;
pub use blocking::spawn_blocking;
pub use blocking::spawn_blocking_join;
pub use blocking::spawn_blocking_owned;
pub use render_wake::Redraw;
pub use render_wake::RenderWake;
pub use slots::BoundedSlots;
pub use slots::SlotPermit;

/// Return the path to launch another worker from the running application.
pub fn worker_executable() -> io::Result<PathBuf> {
    if cfg!(target_os = "linux") {
        // Keep the link itself so workers still run this image after an upgrade
        // replaces the executable at its original path.
        let executable = PathBuf::from("/proc/self/exe");
        std::fs::read_link(&executable)?;
        Ok(executable)
    } else {
        std::env::current_exe()
    }
}

// Windows can close and reopen while PTY drains and launch requests are
// outstanding. The reactor must outlive every individual window.
pub fn io_runtime() -> io::Result<&'static Runtime> {
    static IO: OnceLock<Runtime> = OnceLock::new();
    static INIT: Mutex<()> = Mutex::new(());
    if let Some(runtime) = IO.get() {
        return Ok(runtime);
    }
    let _init = INIT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(runtime) = IO.get() {
        return Ok(runtime);
    }
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("term-io")
        .on_thread_stop(blocking::invoke_retire_hook)
        .enable_io()
        .enable_time()
        .build()?;
    Ok(IO.get_or_init(|| runtime))
}
