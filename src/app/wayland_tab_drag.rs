//! Wayland has no window positions in a shared coordinate space. Use the
//! compositor's drag-and-drop protocol to find the surface under the drop.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use renderer_sw41::DragPreviewImages;
use wayland_client::Connection;
use wayland_client::Dispatch;
use wayland_client::EventQueue;
use wayland_client::Proxy;
use wayland_client::QueueHandle;
use wayland_client::WEnum;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_data_device;
use wayland_client::protocol::wl_data_device_manager;
use wayland_client::protocol::wl_data_offer;
use wayland_client::protocol::wl_data_source;
use wayland_client::protocol::wl_pointer;
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat;
use wayland_client::protocol::wl_surface;
use winit::event::ElementState;
use winit::event::WindowEvent;
use winit::keyboard::Key;
use winit::keyboard::NamedKey;
use winit::window::Window;
use winit::window::WindowId;

use super::AppHost;
use super::WindowAddress;
use super::linux_window::wayland_surface_id;
use super::tab_preview::DropTarget;
use crate::window_host::TabId;
use crate::window_host::finish_tab_drag;
use crate::window_host::tab_drop_in_bar;

mod icon;
use icon::DragIcon;
use icon::IconFactory;

const TAB_MIME: &str = "application/x-term41-tab";
const BTN_LEFT: u32 = 0x110;
const DRAG_DISPATCH_INTERVAL: Duration = Duration::from_millis(16);
const DROP_TRANSFER_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct WaylandTabDrag {
    queue: EventQueue<DragState>,
    state: DragState,
    connection: Connection,
    icons: Option<IconFactory>,
}

struct DragState {
    manager: wl_data_device_manager::WlDataDeviceManager,
    seats: HashMap<u32, Seat>,
    active: Option<ActiveDrag>,
    completed: Option<CompletedDrag>,
}

struct Seat {
    seat: wl_seat::WlSeat,
    device: wl_data_device::WlDataDevice,
    pointer: Option<wl_pointer::WlPointer>,
    surface: Option<wl_surface::WlSurface>,
    press_serial: Option<u32>,
    offer: Option<DropOffer>,
}

struct DropOffer {
    offer: wl_data_offer::WlDataOffer,
    surface: usize,
    position: (f64, f64),
}

#[derive(Default)]
struct OfferInfo {
    offers_tab: AtomicBool,
    move_selected: AtomicBool,
}

struct ActiveDrag {
    source: WindowAddress,
    tab: TabId,
    seat: u32,
    data: wl_data_source::WlDataSource,
    icon: Option<DragIcon>,
    transfer_deadline: Option<Instant>,
}

struct CompletedDrag {
    source: WindowAddress,
    tab: TabId,
    target: Option<(usize, (f64, f64))>,
}

impl WaylandTabDrag {
    pub(super) fn dispatch_deadline(
        &self,
        now: Instant,
    ) -> Option<Instant> {
        // Events on the extra Wayland queue don't necessarily wake winit.
        // A GPU present can also read them from the shared socket.
        self.state.dispatch_deadline(now)
    }

    pub(super) fn new(
        connection: &Connection,
        globals: &GlobalList,
    ) -> Option<Self> {
        let queue = connection.new_event_queue();
        let qh = queue.handle();
        let manager = globals.bind(&qh, 3..=3, ()).ok()?;
        let icons = IconFactory::bind(globals, &qh);
        let state = DragState {
            manager,
            seats: HashMap::new(),
            active: None,
            completed: None,
        };
        Some(Self {
            queue,
            state,
            connection: connection.clone(),
            icons,
        })
    }

    pub(super) fn add_seat(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
    ) {
        self.state
            .add_seat(registry, name, version, &self.queue.handle());
    }

    /// Returns whether removing the seat cancelled the active drag.
    pub(super) fn remove_seat(
        &mut self,
        name: u32,
    ) -> bool {
        self.state.remove_seat(name)
    }

    pub(super) fn is_active(&self) -> bool {
        self.state.active.is_some()
    }

    fn dispatch(&mut self) -> Option<CompletedDrag> {
        if let Err(error) = self.queue.dispatch_pending(&mut self.state) {
            warn!("Wayland tab drag: {error}");
            self.state.cancel();
        }
        if self
            .state
            .active
            .as_ref()
            .is_some_and(|drag| drag.transfer_deadline.is_some())
        {
            self.state.expire_transfer(Instant::now());
        }
        let _ = self.connection.flush();
        self.state.completed.take()
    }

    pub(super) fn cancel_from(
        &mut self,
        address: WindowAddress,
    ) {
        if self
            .state
            .owner()
            .is_some_and(|(source, _)| source == address)
        {
            self.state.cancel();
            let _ = self.connection.flush();
        }
    }

    fn begin(
        &mut self,
        source: WindowAddress,
        tab: TabId,
        window: &Window,
        images: Option<DragPreviewImages>,
    ) -> bool {
        if self.state.owner().is_some() {
            return false;
        }
        let Some((name, seat, surface, serial)) = self.drag_origin(window) else {
            return false;
        };
        let qh = self.queue.handle();
        let mut icon = images.and_then(|images| self.icons.as_ref()?.create(images, &qh).ok());
        let data = self.state.manager.create_data_source(&qh, ());
        data.offer(TAB_MIME.into());
        data.set_actions(wl_data_device_manager::DndAction::Move);
        seat.device.start_drag(
            Some(&data),
            surface,
            icon.as_ref().map(|icon| &icon.surface),
            serial,
        );
        // Commit after start_drag assigns the icon its drag-and-drop role.
        // Weston uses the first commit in that role to map the icon.
        if let Some(icon) = &mut icon {
            icon.show_window(true);
        }
        self.state.active = Some(ActiveDrag {
            source,
            tab,
            seat: name,
            data,
            icon,
            transfer_deadline: None,
        });
        let _ = self.connection.flush();
        true
    }

    fn drag_origin(
        &self,
        window: &Window,
    ) -> Option<(u32, &Seat, &wl_surface::WlSurface, u32)> {
        let key = wayland_surface_id(window)?;
        self.state.seats.iter().find_map(|(&name, seat)| {
            let surface = seat.surface.as_ref()?;
            let serial = seat.press_serial?;
            (surface.id().as_ptr() as usize == key).then_some((name, seat, surface, serial))
        })
    }

    fn hovered_surface(&self) -> Option<(TabId, Option<(usize, (f64, f64))>)> {
        let drag = self.state.active.as_ref()?;
        let target = self
            .state
            .seats
            .get(&drag.seat)
            .and_then(|seat| seat.offer.as_ref())
            .filter(|offer| offer.move_selected())
            .map(|offer| (offer.surface, offer.position));
        Some((drag.tab, target))
    }

    fn show_window_preview(
        &mut self,
        showing_window: bool,
    ) {
        if let Some(icon) = self
            .state
            .active
            .as_mut()
            .and_then(|drag| drag.icon.as_mut())
        {
            icon.show_window(showing_window);
            let _ = self.connection.flush();
        }
    }
}

impl AppHost {
    pub(super) fn dispatch_wayland_tab_drag(&mut self) {
        let Some(dnd) = &mut self.wayland.tab_drag else {
            return;
        };
        if let Some(drop) = dnd.dispatch() {
            self.clear_tab_drop_slot();
            let target = self.wayland_drop_target(drop.target);
            self.complete_tab_drop(drop.source, drop.tab, target, None);
        } else if let Some((tab, surface)) = dnd.hovered_surface() {
            let target = self.wayland_drop_target(surface);
            let joining = self.update_tab_drop_slot(tab, target);
            self.wayland
                .tab_drag
                .as_mut()
                .unwrap()
                .show_window_preview(!joining);
        } else {
            self.clear_tab_drop_slot();
        }
    }

    fn wayland_drop_target(
        &self,
        target: Option<(usize, (f64, f64))>,
    ) -> Option<DropTarget> {
        target.and_then(|(surface, (x, y))| {
            self.window_table.windows.iter().find_map(|(&id, host)| {
                let window = host.window.as_ref()?;
                let scale = window.scale_factor();
                (wayland_surface_id(window) == Some(surface))
                    .then_some((id, (x * scale, y * scale)))
            })
        })
    }

    pub(super) fn maybe_start_wayland_tab_drag(
        &mut self,
        id: WindowId,
    ) {
        let Some(dnd) = &self.wayland.tab_drag else {
            return;
        };
        let Some(host) = self.window_table.by_id_mut(id) else {
            return;
        };
        let drag = host.render.input_state.lock().tab_drag;
        if let (Some(drag), Some(window)) = (drag, host.window.clone())
            && !tab_drop_in_bar(host, host.mouse.pos)
            && dnd.state.owner().is_none()
            && dnd.drag_origin(&window).is_some()
        {
            let source = host.render.event_proxy.address;
            let images = self.tab_drag_preview_images(source, drag.tab_id, false);
            if self
                .wayland
                .tab_drag
                .as_mut()
                .unwrap()
                .begin(source, drag.tab_id, &window, images)
            {
                finish_tab_drag(self.window_table.by_id_mut(id).unwrap());
            }
        }
    }

    pub(super) fn handle_wayland_drag_input(
        &mut self,
        id: WindowId,
        event: &WindowEvent,
    ) -> bool {
        let Some(dnd) = &mut self.wayland.tab_drag else {
            return false;
        };
        if !dnd.state.owns_input(id) {
            return false;
        }
        match event {
            WindowEvent::MouseInput { .. } => true,
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && event.logical_key == Key::Named(NamedKey::Escape) =>
            {
                dnd.state.cancel();
                let _ = dnd.connection.flush();
                true
            }
            _ => false,
        }
    }
}

impl DragState {
    fn owner(&self) -> Option<(WindowAddress, u32)> {
        self.active.as_ref().map(|drag| (drag.source, drag.seat))
    }

    fn owns_input(
        &self,
        id: WindowId,
    ) -> bool {
        self.active
            .as_ref()
            .is_some_and(|drag| drag.source.id == id && drag.transfer_deadline.is_none())
    }

    fn dispatch_deadline(
        &self,
        now: Instant,
    ) -> Option<Instant> {
        let drag = self.active.as_ref()?;
        let next_poll = now + DRAG_DISPATCH_INTERVAL;
        Some(
            drag.transfer_deadline
                .map_or(next_poll, |at| at.min(next_poll)),
        )
    }

    fn expire_transfer(
        &mut self,
        now: Instant,
    ) {
        if self
            .active
            .as_ref()
            .and_then(|drag| drag.transfer_deadline)
            .is_some_and(|deadline| now >= deadline)
        {
            // With no completion, leave the tab in its source window.
            self.cancel();
        }
    }

    fn compositor_cancelled(&mut self) {
        // A pointer release can follow Escape. Only a compositor-confirmed
        // drop can turn cancellation into a drop outside our tab bars.
        if self
            .active
            .as_ref()
            .is_some_and(|drag| drag.transfer_deadline.is_some())
        {
            self.complete(None);
        } else {
            self.cancel();
        }
    }

    fn add_seat(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
        qh: &QueueHandle<Self>,
    ) {
        if version < 3 || self.seats.contains_key(&name) {
            return;
        }
        let seat = registry.bind(name, version.min(5), qh, name);
        let device = self.manager.get_data_device(&seat, qh, name);
        self.seats.insert(
            name,
            Seat {
                seat,
                device,
                pointer: None,
                surface: None,
                press_serial: None,
                offer: None,
            },
        );
    }

    fn remove_seat(
        &mut self,
        name: u32,
    ) -> bool {
        let cancelled_drag = self.cancel_from_seat(name);
        if let Some(seat) = self.seats.remove(&name) {
            if let Some(pointer) = seat.pointer {
                pointer.release();
            }
            if let Some(offer) = seat.offer {
                offer.offer.destroy();
            }
            seat.device.release();
            if seat.seat.version() >= 5 {
                seat.seat.release();
            }
        }
        cancelled_drag
    }

    fn cancel_from_seat(
        &mut self,
        name: u32,
    ) -> bool {
        let cancelled_drag = self.owner().is_some_and(|(_, seat)| seat == name);
        if cancelled_drag {
            self.cancel();
        }
        cancelled_drag
    }

    fn complete(
        &mut self,
        target: Option<(usize, (f64, f64))>,
    ) {
        if let Some(drag) = self.active.take() {
            drag.data.destroy();
            self.completed = Some(CompletedDrag {
                source: drag.source,
                tab: drag.tab,
                target,
            });
        }
    }

    fn cancel(&mut self) {
        if let Some(drag) = self.active.take() {
            drag.data.destroy();
            if let Some(offer) = self
                .seats
                .get_mut(&drag.seat)
                .and_then(|seat| seat.offer.take())
            {
                offer.offer.destroy();
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, u32> for DragState {
    fn event(
        state: &mut Self,
        proxy: &wl_seat::WlSeat,
        event: wl_seat::Event,
        name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(seat) = state.seats.get_mut(name) else {
            return;
        };
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        else {
            return;
        };
        if caps.contains(wl_seat::Capability::Pointer) {
            if seat.pointer.is_none() {
                seat.pointer = Some(proxy.get_pointer(qh, *name));
            }
        } else if let Some(pointer) = seat.pointer.take() {
            pointer.release();
            seat.surface = None;
            seat.press_serial = None;
            state.cancel_from_seat(*name);
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, u32> for DragState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(seat) = state.seats.get_mut(name) else {
            return;
        };
        match event {
            wl_pointer::Event::Enter { surface, .. } => seat.surface = Some(surface),
            wl_pointer::Event::Leave { .. } => {
                seat.surface = None;
                seat.press_serial = None;
            }
            wl_pointer::Event::Button {
                serial,
                button: BTN_LEFT,
                state: WEnum::Value(button),
                ..
            } => {
                seat.press_serial = (button == wl_pointer::ButtonState::Pressed).then_some(serial);
                // If start_drag was ignored, the original pointer grab still
                // delivers its release and there may be no data-source event.
                if button == wl_pointer::ButtonState::Released
                    && state
                        .active
                        .as_ref()
                        .is_some_and(|drag| drag.seat == *name && drag.transfer_deadline.is_none())
                {
                    state.cancel();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, u32> for DragState {
    wayland_client::event_created_child!(DragState, wl_data_device::WlDataDevice, [
        0 => (wl_data_offer::WlDataOffer, OfferInfo::default())
    ]);

    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_data_device_manager::DndAction;
        let Some(seat) = state.seats.get_mut(name) else {
            return;
        };
        match event {
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id: Some(offer),
            } => {
                if let Some(old) = seat.offer.take() {
                    old.offer.destroy();
                }
                if state.active.as_ref().is_some_and(|drag| drag.seat == *name)
                    && offer
                        .data::<OfferInfo>()
                        .is_some_and(|data| data.offers_tab.load(Ordering::Relaxed))
                {
                    offer.accept(serial, Some(TAB_MIME.into()));
                    offer.set_actions(DndAction::Move, DndAction::Move);
                    seat.offer = Some(DropOffer {
                        offer,
                        surface: surface.id().as_ptr() as usize,
                        position: (x, y),
                    });
                } else {
                    offer.destroy();
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if let Some(offer) = seat.offer.as_mut() {
                    offer.position = (x, y);
                }
            }
            wl_data_device::Event::Leave => {
                if let Some(offer) = seat.offer.take() {
                    offer.offer.destroy();
                }
            }
            wl_data_device::Event::Drop => {
                if let Some(offer) = seat.offer.take() {
                    let accepted = state.active.as_ref().is_some_and(|drag| drag.seat == *name);
                    let moved = accepted && offer.move_selected();
                    if moved {
                        offer.offer.finish();
                    }
                    offer.offer.destroy();
                    if accepted {
                        state.complete(moved.then_some((offer.surface, offer.position)));
                    }
                }
            }
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            _ => {}
        }
    }
}

impl DropOffer {
    fn move_selected(&self) -> bool {
        self.offer
            .data::<OfferInfo>()
            .is_some_and(|data| data.move_selected.load(Ordering::Relaxed))
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferInfo> for DragState {
    fn event(
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        info: &OfferInfo,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } if mime_type == TAB_MIME => {
                info.offers_tab.store(true, Ordering::Relaxed);
            }
            wl_data_offer::Event::Action { dnd_action } => {
                let moving = dnd_action == WEnum::Value(wl_data_device_manager::DndAction::Move);
                info.move_selected.store(moving, Ordering::Relaxed);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for DragState {
    fn event(
        state: &mut Self,
        proxy: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.active.as_ref().is_none_or(|drag| drag.data != *proxy) {
            return;
        }
        match event {
            wl_data_source::Event::DndDropPerformed => {
                let drag = state.active.as_mut().unwrap();
                drag.transfer_deadline
                    .get_or_insert_with(|| Instant::now() + DROP_TRANSFER_TIMEOUT);
            }
            wl_data_source::Event::DndFinished => state.complete(None),
            wl_data_source::Event::Cancelled => state.compositor_cancelled(),
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(DragState: ignore wl_data_device_manager::WlDataDeviceManager);

#[cfg(test)]
#[test]
fn wayland_drag_releases_input_on_confirmation_and_stops_polling_after_completion() {
    use std::os::unix::net::UnixStream;

    let (client, _server) = UnixStream::pair().unwrap();
    let connection = Connection::from_socket(client).unwrap();
    let queue = connection.new_event_queue::<DragState>();
    let qh = queue.handle();
    let backend = connection.backend().downgrade();
    let data = wl_data_source::WlDataSource::inert(backend.clone());
    let pointer = wl_pointer::WlPointer::inert(backend.clone());
    let seat_name = 1;
    let source = WindowAddress {
        id: WindowId::dummy(),
        generation: 0,
    };

    let release = |state: &mut DragState| {
        <DragState as Dispatch<wl_pointer::WlPointer, u32>>::event(
            state,
            &pointer,
            wl_pointer::Event::Button {
                serial: 1,
                time: 0,
                button: BTN_LEFT,
                state: WEnum::Value(wl_pointer::ButtonState::Released),
            },
            &seat_name,
            &connection,
            &qh,
        );
    };
    let data_event = |state: &mut DragState, event| {
        <DragState as Dispatch<wl_data_source::WlDataSource, ()>>::event(
            state,
            &data,
            event,
            &(),
            &connection,
            &qh,
        );
    };
    let pointer_lost = |state: &mut DragState, name| {
        let seat = state.seats[&name].seat.clone();
        <DragState as Dispatch<wl_seat::WlSeat, u32>>::event(
            state,
            &seat,
            wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(wl_seat::Capability::Keyboard),
            },
            &name,
            &connection,
            &qh,
        );
    };
    let mut state = DragState {
        manager: wl_data_device_manager::WlDataDeviceManager::inert(backend.clone()),
        seats: [seat_name, seat_name + 1]
            .into_iter()
            .map(|name| {
                (
                    name,
                    Seat {
                        seat: wl_seat::WlSeat::inert(backend.clone()),
                        device: wl_data_device::WlDataDevice::inert(backend.clone()),
                        pointer: Some(pointer.clone()),
                        surface: None,
                        press_serial: Some(1),
                        offer: None,
                    },
                )
            })
            .collect(),
        active: None,
        completed: None,
    };

    for cancel_before_release in [false, true] {
        state.active = Some(ActiveDrag {
            source,
            tab: TabId(1),
            seat: seat_name,
            data: data.clone(),
            icon: None,
            transfer_deadline: None,
        });
        assert!(state.owns_input(source.id));
        if cancel_before_release {
            data_event(&mut state, wl_data_source::Event::Cancelled);
        }
        release(&mut state);
        assert!(state.active.is_none());
        assert!(state.completed.is_none());
        if !cancel_before_release {
            data_event(&mut state, wl_data_source::Event::Cancelled);
            assert!(state.completed.is_none());
        }
    }

    for completion in [
        Some(wl_data_source::Event::Cancelled),
        Some(wl_data_source::Event::DndFinished),
        None,
    ] {
        state.active = Some(ActiveDrag {
            source,
            tab: TabId(1),
            seat: seat_name,
            data: data.clone(),
            icon: None,
            transfer_deadline: None,
        });
        assert!(state.owns_input(source.id));
        data_event(&mut state, wl_data_source::Event::DndDropPerformed);
        assert!(!state.owns_input(source.id));
        release(&mut state);
        let deadline = state.active.as_ref().unwrap().transfer_deadline.unwrap();
        let just_before = deadline - DRAG_DISPATCH_INTERVAL / 2;
        assert_eq!(state.dispatch_deadline(just_before), Some(deadline));
        state.expire_transfer(just_before);
        assert!(state.active.is_some());

        if let Some(event) = completion {
            data_event(&mut state, event);
            assert!(
                state
                    .completed
                    .take()
                    .is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none())
            );
        } else {
            state.seats.get_mut(&seat_name).unwrap().offer = Some(DropOffer {
                offer: wl_data_offer::WlDataOffer::inert(backend.clone()),
                surface: 0,
                position: (0.0, 0.0),
            });
            state.expire_transfer(deadline);
            data_event(&mut state, wl_data_source::Event::DndFinished);
            assert!(state.completed.is_none());
            assert!(state.seats[&seat_name].offer.is_none());
        }
        assert!(!state.owns_input(source.id));
        assert_eq!(state.dispatch_deadline(deadline), None);
    }

    state.active = Some(ActiveDrag {
        source,
        tab: TabId(1),
        seat: seat_name,
        data: data.clone(),
        icon: None,
        transfer_deadline: None,
    });
    let seat = state.seats.get_mut(&seat_name).unwrap();
    seat.press_serial = Some(1);
    seat.offer = Some(DropOffer {
        offer: wl_data_offer::WlDataOffer::inert(backend.clone()),
        surface: 0,
        position: (0.0, 0.0),
    });
    pointer_lost(&mut state, seat_name + 1);
    assert!(state.owns_input(source.id));
    pointer_lost(&mut state, seat_name);
    assert!(!state.owns_input(source.id));
    assert_eq!(state.dispatch_deadline(Instant::now()), None);
    assert!(state.seats[&seat_name].press_serial.is_none());
    assert!(state.seats[&seat_name].offer.is_none());
    data_event(&mut state, wl_data_source::Event::DndFinished);
    assert!(state.completed.is_none());

    state.active = Some(ActiveDrag {
        source,
        tab: TabId(1),
        seat: seat_name,
        data,
        icon: None,
        transfer_deadline: None,
    });
    assert!(!state.remove_seat(seat_name + 1));
    assert!(state.owns_input(source.id));
    assert!(state.remove_seat(seat_name));
    assert!(!state.owns_input(source.id));
    assert_eq!(state.dispatch_deadline(Instant::now()), None);
    assert!(state.completed.is_none());
}
