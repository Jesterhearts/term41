use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use winit::event_loop::ActiveEventLoop;

use super::AppHost;
use super::PendingMove;
use super::WindowAddress;
use super::WindowStart;
use crate::session::SessionView;
use crate::unpark_thread_if_started;
use crate::window_host::Tab;
use crate::window_host::TabDestination;
use crate::window_host::TabId;
use crate::window_host::TabTransfer;
use crate::window_host::WindowHost;
use crate::window_host::WindowMessage;
use crate::window_host::activate_input_tab;
use crate::window_host::open_window_picker;

impl AppHost {
    pub(super) fn pick_tab_destination(
        &mut self,
        source: WindowAddress,
        id: TabId,
    ) {
        let mut windows: Vec<_> = self
            .windows
            .values()
            .filter_map(|host| {
                let address = host.render.event_proxy.address;
                let window = host.window.as_ref()?;
                (address != source && !host.input.endpoints.is_empty()).then(|| {
                    (
                        address,
                        format!("Window {}: {}", address.generation + 1, window.title()),
                    )
                })
            })
            .collect();
        windows.sort_by_key(|(address, _)| address.generation);
        if let Some(host) = self.windows.get_mut(&source.id) {
            open_window_picker(host, id, windows);
        }
    }

    fn live_window(
        &self,
        address: WindowAddress,
    ) -> Option<&WindowHost> {
        self.windows
            .get(&address.id)
            .filter(|host| host.render.event_proxy.address == address)
    }

    fn send_transfer(
        &self,
        address: WindowAddress,
        transfer: TabTransfer,
    ) -> bool {
        let Some(host) = self.live_window(address) else {
            return false;
        };
        if host.render.transfer_tx.send(transfer).is_err() {
            return false;
        }
        unpark_thread_if_started(&host.render.thread_handle);
        true
    }

    pub(super) fn begin_tab_move(
        &mut self,
        source: WindowAddress,
        id: TabId,
        destination: TabDestination,
    ) {
        if let TabDestination::Existing { window, .. } = destination
            && (window == source || self.live_window(window).is_none())
        {
            if let Some(host) = self.windows.get_mut(&source.id)
                && host.render.event_proxy.address == source
            {
                let _ = host.handle_message(WindowMessage::ShowToast(
                    "That window is no longer open".into(),
                ));
            }
            return;
        }
        if !self.pending_moves.contains_key(&id)
            && self
                .live_window(source)
                .is_some_and(|host| host.input.endpoints.contains_key(&id))
            && self.send_transfer(source, TabTransfer::Detach(id))
        {
            self.pending_moves.insert(
                id,
                PendingMove {
                    source,
                    destination,
                    attachment: None,
                },
            );
        }
    }

    pub(super) fn finish_tab_detach(
        &mut self,
        event_loop: &ActiveEventLoop,
        source: WindowAddress,
        id: TabId,
        tab: Option<Tab>,
    ) {
        let Some(mut pending) = self.pending_moves.remove(&id) else {
            return;
        };
        let Some(tab) = tab else {
            return;
        };
        let (target, before) = match pending.destination {
            TabDestination::Existing { window, before } => (window, before),
            TabDestination::NewWindow(position) => {
                let host = &self.windows[&source.id];
                let cwd = tab
                    .terminal
                    .lock()
                    .metadata
                    .current_directory
                    .clone()
                    .or_else(|| host.input.launch_directory.clone());
                let environment = host.input.launch_environment.clone();
                match self.open_window(
                    event_loop,
                    cwd,
                    WindowStart::Transfer { id, position },
                    environment,
                    Instant::now(),
                ) {
                    Ok(window) => (window, None),
                    Err(error) => {
                        warn!("failed to open window for moved tab: {error}");
                        (source, None)
                    }
                }
            }
        };
        let tab = Arc::new(Mutex::new(Some(tab)));
        if self.send_transfer(
            target,
            TabTransfer::Attach {
                tab: tab.clone(),
                before,
            },
        ) {
            pending.attachment = Some((target, tab));
            self.pending_moves.insert(id, pending);
        } else {
            self.restore_tab(id, pending, tab);
        }
    }

    fn restore_tab(
        &mut self,
        id: TabId,
        mut pending: PendingMove,
        tab: Arc<Mutex<Option<Tab>>>,
    ) {
        if self.send_transfer(
            pending.source,
            TabTransfer::Attach {
                tab: tab.clone(),
                before: None,
            },
        ) {
            pending.attachment = Some((pending.source, tab));
            self.pending_moves.insert(id, pending);
        }
    }

    pub(super) fn recover_transfers_to(
        &mut self,
        closed: WindowAddress,
    ) {
        let ids: Vec<_> = self
            .pending_moves
            .iter()
            .filter_map(|(&id, pending)| {
                let (target, _) = pending.attachment.as_ref()?;
                (*target == closed).then_some(id)
            })
            .collect();
        for id in ids {
            let mut pending = self.pending_moves.remove(&id).unwrap();
            let (_, slot) = pending.attachment.take().unwrap();
            // Taking from the slot also prevents a closing renderer from
            // picking the tab up after we have decided to restore it.
            let tab = slot.lock().take();
            if let Some(tab) = tab {
                self.restore_tab(id, pending, Arc::new(Mutex::new(Some(tab))));
            } else {
                self.remove_moved_endpoint(pending.source, id);
                self.send_transfer(pending.source, TabTransfer::FinishDetach);
            }
        }
    }

    fn remove_moved_endpoint(
        &mut self,
        source: WindowAddress,
        id: TabId,
    ) -> Option<crate::window_host::InputEndpoint> {
        let host = self
            .windows
            .get_mut(&source.id)
            .filter(|host| host.render.event_proxy.address == source)?;
        host.render
            .input_state
            .lock()
            .command_editor_views
            .remove(&id);
        let endpoint = host.input.endpoints.remove(&id);
        crate::window_host::discard_tab_permissions(host, id);
        endpoint
    }

    pub(super) fn finish_tab_attach(
        &mut self,
        target: WindowAddress,
        id: TabId,
    ) {
        let Some(pending) = self.pending_moves.remove(&id) else {
            return;
        };
        let source = pending.source;
        if source != target {
            if let Some(endpoint) = self.remove_moved_endpoint(source, id) {
                let host = self.windows.get_mut(&target.id).unwrap();
                *endpoint.route.view.lock() = SessionView {
                    renderer: host.render.thread_handle.clone(),
                    startup_redraw: None,
                };
                host.input.endpoints.insert(id, endpoint);
            } else {
                // Explicitly closing the source during a move closes its tab.
                self.send_transfer(target, TabTransfer::Close(id));
                return;
            }
        }
        self.send_transfer(source, TabTransfer::FinishDetach);
        let host = self.windows.get_mut(&target.id).unwrap();
        activate_input_tab(host, Some(id));
        unpark_thread_if_started(&host.render.thread_handle);
        if source != target
            && let Some(window) = &host.window
        {
            window.request_redraw();
            window.focus_window();
        }
    }
}
