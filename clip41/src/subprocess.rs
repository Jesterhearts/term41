//! Platform worker child registry and bounded cleanup.

use std::process::Child;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
#[cfg(all(test, target_os = "linux"))]
use std::time::Duration;
use std::time::Instant;

const REAPER_THREAD: &str = "clipboard-reaper";

pub(super) struct WorkerChildren<T> {
    children: Mutex<Option<Vec<Weak<T>>>>,
}

impl<T> WorkerChildren<T> {
    pub(super) const fn new() -> Self {
        Self {
            children: Mutex::new(Some(Vec::new())),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.children.lock().unwrap().is_none()
    }

    // Spawn can stall before producing a child. The caller must reap a child
    // if shutdown closed the registry while that spawn was in progress.
    pub(super) fn register(
        &self,
        child: &Arc<T>,
    ) -> bool {
        let mut registry = self.children.lock().unwrap();
        let Some(children) = registry.as_mut() else {
            return false;
        };
        children.retain(|child| child.strong_count() != 0);
        children.push(Arc::downgrade(child));
        true
    }

    pub(super) fn close(&self) -> Vec<Arc<T>> {
        let children = self.children.lock().unwrap().take().unwrap_or_default();
        children.iter().filter_map(Weak::upgrade).collect()
    }
}

pub(super) fn stop_children(
    platform_children: Vec<Child>,
    deadline: Instant,
) {
    utils41::worker_process::stop_children(
        platform_children,
        cfg!(target_os = "linux"),
        deadline,
        REAPER_THREAD,
    );
}

pub(super) fn kill_and_reap(child: Child) {
    utils41::worker_process::kill_and_reap_async(child, cfg!(target_os = "linux"), REAPER_THREAD);
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn assert_child_reaped(pid: u32) {
    let path = std::path::PathBuf::from(format!("/proc/{pid}"));
    let deadline = Instant::now() + Duration::from_secs(3);
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "clipboard child {pid} was not reaped"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
