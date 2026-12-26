use std::sync::Arc;

use parking_lot::Mutex;
use pty_pipe41::Pty;
use renderer41::TabId;
use terminal41::TermSnapshotOutput;
use terminal41::Terminal;
use terminal41::TerminalThread;
pub(crate) use view41::ViewGridStamp as StartupTabGrid;
use view41::ViewId;

use crate::app_events::WindowAddress;
use crate::session::SessionRoute;

#[derive(Clone, Copy)]
pub(crate) enum TabDestination {
    NewWindow(Option<winit::dpi::PhysicalPosition<i32>>),
    Existing {
        window: WindowAddress,
        before: Option<TabId>,
    },
}

pub(crate) enum TabTransfer {
    Detach(TabId),
    Attach {
        tab_id: TabId,
        tab: Arc<TabAttachment>,
        before: Option<TabId>,
        focus_generation: Option<u64>,
        recover_on_stop: bool,
    },
    FinishDetach,
    Close(TabId),
}

/// Serializes the app's commit with the renderer returning a tab on shutdown.
pub(crate) struct TabAttachment(Mutex<AttachmentState>);

enum AttachmentState {
    Available(Box<Tab>),
    Attached,
    Finished,
}

impl TabAttachment {
    pub(crate) fn new(tab: Tab) -> Self {
        Self(Mutex::new(AttachmentState::Available(Box::new(tab))))
    }

    pub(crate) fn attach(&self) -> Option<Tab> {
        self.take_available(AttachmentState::Attached)
    }

    pub(crate) fn recover(&self) -> Option<Tab> {
        self.take_available(AttachmentState::Finished)
    }

    fn take_available(
        &self,
        next: AttachmentState,
    ) -> Option<Tab> {
        let mut state = self.0.lock();
        if !matches!(*state, AttachmentState::Available(_)) {
            return None;
        }
        let AttachmentState::Available(tab) = std::mem::replace(&mut *state, next) else {
            unreachable!();
        };
        Some(*tab)
    }

    pub(crate) fn commit(&self) -> bool {
        let mut state = self.0.lock();
        if !matches!(*state, AttachmentState::Attached) {
            return false;
        }
        *state = AttachmentState::Finished;
        true
    }

    pub(crate) fn return_from_renderer(
        &self,
        tab: Tab,
    ) {
        let mut state = self.0.lock();
        if matches!(*state, AttachmentState::Attached) {
            *state = AttachmentState::Available(Box::new(tab));
        }
    }
}

pub(crate) struct DetachedTab {
    pub(crate) tab: Tab,
    pub(crate) restore: TabRestore,
}

#[derive(Clone, Copy)]
pub(crate) struct TabRestore {
    pub(crate) before: Option<TabId>,
    pub(crate) was_active: bool,
}

pub(crate) struct Tab {
    pub(crate) id: ViewId,
    pub(crate) terminal: Arc<Mutex<Terminal>>,
    pub(crate) snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
    /// Signal the terminal task to stop before dropping the PTY.
    pub(crate) terminal_thread: Arc<TerminalThread>,
    pub(crate) pty: Pty,
    /// The window grid this tab matches, if it has been fitted in this window.
    pub(crate) window_sync_epoch: Option<u64>,
    /// Last pane grid dimensions `(cols, rows)` fitted to this tab.
    pub(crate) synced_grid: Option<(u32, u32)>,
    pub(crate) startup_grid: Option<StartupTabGrid>,
    pub(crate) route: Arc<SessionRoute>,
}

impl Tab {
    pub(crate) fn new(
        id: ViewId,
        terminal: Arc<Mutex<Terminal>>,
        snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
        terminal_thread: Arc<TerminalThread>,
        pty: Pty,
        window_sync_epoch: Option<u64>,
        route: Arc<SessionRoute>,
    ) -> Self {
        Self {
            id,
            terminal,
            snapshot_output,
            terminal_thread,
            pty,
            window_sync_epoch,
            synced_grid: None,
            startup_grid: None,
            route,
        }
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        crate::perf_ctrl_c::forget_tab(self.id);
    }
}
