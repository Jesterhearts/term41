//! Platform worker child registry and bounded cleanup.

use std::process::Child;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;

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

fn wait_for_next_poll(deadline: Instant) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return false;
    }
    std::thread::sleep(Duration::from_millis(5).min(remaining));
    true
}

pub(super) fn stop_children(
    mut platform_children: Vec<Child>,
    deadline: Instant,
) {
    loop {
        platform_children.retain_mut(child_still_running);
        if platform_children.is_empty() {
            return;
        }
        if !wait_for_next_poll(deadline) {
            break;
        }
    }
    for child in &mut platform_children {
        kill_child(child);
    }
    reap_children(platform_children);
}

fn reap_children(mut children: Vec<Child>) {
    children.retain_mut(child_still_running);
    if !children.is_empty() {
        // A child can take longer to exit after a kill, for example if it is
        // waiting in the kernel. The application can exit while we reap it.
        let _ = std::thread::Builder::new()
            .name("clipboard-reaper".into())
            .spawn(move || {
                for mut child in children {
                    let _ = child.wait();
                }
            });
    }
}

fn child_still_running(child: &mut Child) -> bool {
    !matches!(child.try_wait(), Ok(Some(_)))
}

fn kill_child(child: &mut Child) {
    utils41::worker_process::kill_process_tree(child, cfg!(target_os = "linux"));
}

pub(super) fn kill_and_reap(mut child: Child) {
    kill_child(&mut child);
    reap_children(vec![child]);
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
