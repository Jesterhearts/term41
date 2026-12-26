use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;

use crate::BlurMode;
use crate::BlurUpdate;
use crate::LogicalSize;

pub(crate) struct Host;

impl Host {
    pub(crate) fn new(_display: Box<dyn HasDisplayHandle>) -> Self {
        Self
    }

    pub(crate) fn inactive() -> Self {
        Self
    }

    pub(crate) fn dispatch_pending(&self) {}

    pub(crate) fn attach(
        &self,
        _window: &dyn HasWindowHandle,
        _mode: BlurMode,
        _logical_size: LogicalSize,
    ) -> (WindowHandle, BlurUpdate) {
        (WindowHandle, BlurUpdate::Unchanged)
    }
}

pub(crate) struct WindowHandle;

impl WindowHandle {
    pub(crate) fn needs_retry(
        &self,
        _mode: BlurMode,
    ) -> bool {
        false
    }

    pub(crate) fn set_mode(
        &mut self,
        _window: &dyn HasWindowHandle,
        _mode: BlurMode,
        _logical_size: LogicalSize,
    ) -> BlurUpdate {
        BlurUpdate::Unchanged
    }

    pub(crate) fn set_logical_size(
        &mut self,
        _window: &dyn HasWindowHandle,
        _mode: BlurMode,
        _logical_size: LogicalSize,
    ) -> BlurUpdate {
        BlurUpdate::Unchanged
    }
}
