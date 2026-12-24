use std::time::Duration;
use std::time::Instant;

use tracing::warn;
pub(super) use windows::Quit;
pub(super) use windows::QuitStep;

mod windows {
    use std::collections::VecDeque;

    use crate::app::WindowTable;
    use crate::app_events::WindowAddress;

    #[derive(Default)]
    pub(in crate::app) enum Quit {
        #[default]
        Idle,
        Reviewing {
            current: Option<WindowAddress>,
            approved: VecDeque<WindowAddress>,
        },
        Closing {
            current: Option<WindowAddress>,
            remaining: VecDeque<WindowAddress>,
        },
        Finishing,
    }

    pub(in crate::app) enum QuitStep {
        Review(WindowAddress),
        BeginClosing,
        Commit(WindowAddress),
    }

    impl Quit {
        pub(in crate::app) fn request(&mut self) {
            if matches!(self, Self::Idle) {
                *self = Self::Reviewing {
                    current: None,
                    approved: VecDeque::new(),
                };
            }
        }

        pub(in crate::app) fn next_step(
            &mut self,
            windows: &WindowTable,
            moving_tabs: bool,
        ) -> Option<QuitStep> {
            let live = |address| windows.get(address).is_some();
            match self {
                Self::Reviewing { current, approved } => {
                    if current.is_some_and(live) || moving_tabs {
                        return None;
                    }
                    let next = windows
                        .windows
                        .values()
                        .map(crate::window_host::WindowHost::address)
                        .filter(|address| !approved.contains(address))
                        .max_by_key(|&address| windows.priority_key(address));
                    if let Some(address) = next {
                        *current = Some(address);
                        return Some(QuitStep::Review(address));
                    }
                    *self = Self::Closing {
                        current: None,
                        remaining: std::mem::take(approved),
                    };
                    Some(QuitStep::BeginClosing)
                }
                Self::Closing { current, remaining } => {
                    if current.is_some_and(&live) {
                        return None;
                    }
                    if let Some(address) =
                        std::iter::from_fn(|| remaining.pop_front()).find(|address| live(*address))
                    {
                        *current = Some(address);
                        Some(QuitStep::Commit(address))
                    } else {
                        *self = Self::Finishing;
                        None
                    }
                }
                Self::Idle | Self::Finishing => None,
            }
        }

        pub(in crate::app) fn approve(
            &mut self,
            address: WindowAddress,
        ) {
            if let Self::Reviewing { current, approved } = self
                && *current == Some(address)
            {
                *current = None;
                approved.push_back(address);
            }
        }

        pub(in crate::app) fn cancel(
            &mut self,
            address: WindowAddress,
        ) -> Option<VecDeque<WindowAddress>> {
            let Self::Reviewing { current, approved } = self else {
                return None;
            };
            if *current != Some(address) {
                return None;
            }
            let mut canceled = std::mem::take(approved);
            canceled.push_back(address);
            *self = Self::Idle;
            Some(canceled)
        }

        pub(in crate::app) fn committed(&self) -> bool {
            matches!(self, Self::Closing { .. } | Self::Finishing)
        }
    }
}

#[derive(Default)]
pub(super) struct ShutdownWork {
    pub(super) recordings: bool,
    pub(super) downloads: bool,
    pub(super) children: bool,
}

#[derive(Default)]
pub(super) struct ShutdownCleanup {
    recording_deadline: Option<Instant>,
    download_deadline: Option<Instant>,
    child_deadline: Option<Instant>,
}

impl ShutdownCleanup {
    pub(super) fn pending(
        &mut self,
        finishing_windows: bool,
        work: ShutdownWork,
        now: Instant,
    ) -> bool {
        if !finishing_windows {
            *self = Self::default();
            return false;
        }

        // A previously closed tab cannot present the finalization dialog.
        let recording_pending = wait_with_grace(&mut self.recording_deadline, work.recordings, now);
        let download_pending = wait_with_grace(&mut self.download_deadline, work.downloads, now);
        let child_pending = wait_with_grace(&mut self.child_deadline, work.children, now);
        recording_pending || download_pending || child_pending
    }

    pub(super) fn warn_if_unfinished(&self) {
        if self.recording_deadline.is_some() {
            warn!("Closing with unfinished recordings; their files may be partial");
        }
        if self.download_deadline.is_some() {
            warn!("Closing with an unfinished file save");
        }
        if self.child_deadline.is_some() {
            warn!("Closing before all child processes could be reaped");
        }
    }
}

fn wait_with_grace(
    deadline: &mut Option<Instant>,
    pending: bool,
    now: Instant,
) -> bool {
    if !pending {
        *deadline = None;
        return false;
    }
    now < *deadline.get_or_insert(now + Duration::from_secs(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfinished_cleanup_cannot_extend_its_shutdown_deadline() {
        let mut deadline = None;
        let now = Instant::now();
        assert!(wait_with_grace(&mut deadline, true, now));
        assert!(wait_with_grace(
            &mut deadline,
            true,
            now + Duration::from_secs(1)
        ));
        assert!(!wait_with_grace(
            &mut deadline,
            true,
            now + Duration::from_secs(2)
        ));
        assert_eq!(deadline, Some(now + Duration::from_secs(2)));
        assert!(!wait_with_grace(
            &mut deadline,
            false,
            now + Duration::from_secs(3)
        ));
        assert!(deadline.is_none());
    }

    #[test]
    fn new_window_work_resets_all_shutdown_deadlines() {
        let now = Instant::now();
        let mut cleanup = ShutdownCleanup {
            recording_deadline: Some(now),
            download_deadline: Some(now),
            child_deadline: Some(now),
        };
        assert!(!cleanup.pending(false, ShutdownWork::default(), now));
        assert!(cleanup.recording_deadline.is_none());
        assert!(cleanup.download_deadline.is_none());
        assert!(cleanup.child_deadline.is_none());
        assert!(cleanup.pending(
            true,
            ShutdownWork {
                children: true,
                ..Default::default()
            },
            now
        ));
        assert_eq!(cleanup.child_deadline, Some(now + Duration::from_secs(2)));
    }
}
