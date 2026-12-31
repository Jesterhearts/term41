use std::collections::HashMap;
#[cfg(feature = "hardware-accelerated")]
use std::collections::HashSet;
use std::collections::VecDeque;
use std::time::Instant;

use view41::ViewId;
use winit::window::WindowId;

use crate::app_events::WindowAddress;
use crate::window_host::WindowHost;

#[derive(Default)]
pub(super) struct WindowTable {
    pub(super) windows: HashMap<WindowId, WindowHost>,
    #[cfg(feature = "hardware-accelerated")]
    pub(super) running_gpu_presenters: HashSet<WindowAddress>,
    next_window_generation: u64,
    pub(super) last_focused: Option<WindowId>,
    pub(super) focus_serial: u64,
}

impl WindowTable {
    pub(super) fn get(
        &self,
        address: WindowAddress,
    ) -> Option<&WindowHost> {
        self.by_id(address.id)
            .filter(|host| host.address() == address)
    }

    pub(super) fn get_mut(
        &mut self,
        address: WindowAddress,
    ) -> Option<&mut WindowHost> {
        self.by_id_mut(address.id)
            .filter(|host| host.address() == address)
    }

    pub(super) fn by_id(
        &self,
        id: WindowId,
    ) -> Option<&WindowHost> {
        self.windows.get(&id)
    }

    pub(super) fn by_id_mut(
        &mut self,
        id: WindowId,
    ) -> Option<&mut WindowHost> {
        self.windows.get_mut(&id)
    }

    pub(super) fn priority_key(
        &self,
        address: WindowAddress,
    ) -> (bool, u64) {
        (self.last_focused == Some(address.id), address.generation)
    }

    pub(super) fn tab_owner_mut(
        &mut self,
        id: ViewId,
    ) -> Option<&mut WindowHost> {
        self.windows.values_mut().find(|host| host.has_view(id))
    }

    pub(super) fn allocate_address(
        &mut self,
        id: WindowId,
    ) -> WindowAddress {
        let address = WindowAddress {
            id,
            generation: self.next_window_generation,
        };
        self.next_window_generation += 1;
        address
    }
}

impl WindowTable {
    pub(super) fn show_pending_toast(
        &mut self,
        recording_warnings: &mut VecDeque<String>,
        native_only: bool,
    ) -> Option<Instant> {
        let address = self
            .windows
            .values()
            .filter(|host| (!native_only || host.window.is_some()) && host.is_toast_free())
            .map(WindowHost::address)
            .max_by_key(|&address| self.priority_key(address))?;
        let message = recording_warnings
            .pop_front()
            .or_else(crate::logging::take_log_toast)?;
        let host = self.get_mut(address)?;
        host.show_toast(message);
        host.toast_deadline()
    }
}
