use linux_handles41::wayland as wayland_handles;
use wayland_client::Connection;
use wayland_client::Dispatch;
use wayland_client::EventQueue;
use wayland_client::QueueHandle;
use wayland_client::globals::GlobalList;
use wayland_client::globals::GlobalListContents;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_registry;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::OwnedDisplayHandle;
use winit::raw_window_handle::HasDisplayHandle;

use super::lock_keys::WaylandLockKeys;
use super::wayland_activation::WaylandActivation;
use super::wayland_tab_drag::WaylandTabDrag;

#[derive(Default)]
pub(super) struct WaylandState {
    pub(super) tab_drag: Option<WaylandTabDrag>,
    pub(super) lock_keys: Option<WaylandLockKeys>,
    pub(super) activation: Option<WaylandActivation>,
    // The registry owns the display handle, so it must drop after all queues.
    registry: Option<WaylandRegistry>,
}

pub(super) struct WaylandRegistry {
    connection: Connection,
    globals: GlobalList,
    queue: EventQueue<SeatChanges>,
    pending: SeatChanges,
    _display: OwnedDisplayHandle,
}

struct SeatChanges(Vec<SeatChange>);

enum SeatChange {
    Added { name: u32, version: u32 },
    Removed { name: u32 },
}

impl WaylandRegistry {
    fn new(event_loop: &ActiveEventLoop) -> Option<Self> {
        let display = event_loop.owned_display_handle();
        let raw_display = display.display_handle().ok()?.as_raw();
        // SAFETY: `WaylandRegistry` stores `_display` last so it keeps winit's
        // display alive past `connection` and its queues.
        let connection = unsafe { wayland_handles::connection_from_display(raw_display) }?;
        let (globals, queue) = registry_queue_init(&connection).ok()?;
        let pending = SeatChanges(globals.contents().with_list(|list| {
            list.iter()
                .filter(|global| global.interface == "wl_seat")
                .map(|global| SeatChange::Added {
                    name: global.name,
                    version: global.version,
                })
                .collect()
        }));
        Some(Self {
            connection,
            globals,
            queue,
            pending,
            _display: display,
        })
    }
}

impl WaylandState {
    pub(super) fn connect_wayland_features(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        let Some(registry) = WaylandRegistry::new(event_loop) else {
            return;
        };
        self.tab_drag = WaylandTabDrag::new(&registry.connection, &registry.globals);
        self.lock_keys = Some(WaylandLockKeys::new(&registry.connection));
        self.activation = WaylandActivation::new(&registry.connection, &registry.globals);
        self.registry = Some(registry);
        self.dispatch_wayland_registry();
    }

    pub(super) fn dispatch_wayland_registry(&mut self) -> bool {
        let Some(registry) = &mut self.registry else {
            return false;
        };
        // Process hotplug after the input queues have drained the current
        // batch. Removing a seat earlier can discard already buffered keys or
        // drops.
        if let Err(error) = registry.queue.dispatch_pending(&mut registry.pending) {
            warn!("Wayland registry: {error}");
            return false;
        }
        let changes = std::mem::take(&mut registry.pending.0);
        if changes.is_empty() {
            return false;
        }
        let globals = &registry.globals;
        let mut drag_cancelled = false;
        for change in changes {
            match change {
                SeatChange::Added { name, version } => {
                    // A seat can disappear before its queued event is handled.
                    let present = globals.contents().with_list(|list| {
                        list.iter().any(|global| {
                            global.name == name
                                && global.interface == "wl_seat"
                                && global.version == version
                        })
                    });
                    if present {
                        if let Some(drag) = &mut self.tab_drag {
                            drag.add_seat(globals.registry(), name, version);
                        }
                        if let Some(keyboard) = &mut self.lock_keys {
                            keyboard.add_seat(globals.registry(), name, version);
                        }
                        if let Some(activation) = &mut self.activation {
                            activation.add_seat(globals.registry(), name, version);
                        }
                    }
                }
                SeatChange::Removed { name } => {
                    if let Some(drag) = &mut self.tab_drag {
                        drag_cancelled |= drag.remove_seat(name);
                        if !drag.has_seat()
                            && let Some((next_name, next_version)) =
                                globals.contents().with_list(|list| {
                                    list.iter().find_map(|global| {
                                        (global.interface == "wl_seat" && global.version >= 3)
                                            .then_some((global.name, global.version))
                                    })
                                })
                        {
                            drag.add_seat(globals.registry(), next_name, next_version);
                        }
                    }
                    if let Some(keyboard) = &mut self.lock_keys {
                        keyboard.remove_seat(name);
                    }
                    if let Some(activation) = &mut self.activation {
                        activation.remove_seat(name);
                        if !activation.has_seat()
                            && let Some((next_name, next_version)) =
                                globals.contents().with_list(|list| {
                                    list.iter().find_map(|global| {
                                        (global.interface == "wl_seat")
                                            .then_some((global.name, global.version))
                                    })
                                })
                        {
                            activation.add_seat(globals.registry(), next_name, next_version);
                        }
                    }
                }
            }
        }
        let _ = registry.connection.flush();
        // The drag queue already ran this batch, and cancellation stops
        // polling.
        drag_cancelled
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for SeatChanges {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_seat" => state.0.push(SeatChange::Added { name, version }),
            wl_registry::Event::GlobalRemove { name } => {
                state.0.push(SeatChange::Removed { name });
            }
            _ => {}
        }
    }
}
