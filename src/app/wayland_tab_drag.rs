//! Wayland has no window positions in a shared coordinate space. Use the
//! compositor's drag-and-drop protocol to find the surface under the drop.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Instant;

use renderer_sw41::DragPreviewImages;
use wayland_client::Connection;
use wayland_client::Dispatch;
use wayland_client::EventQueue;
use wayland_client::Proxy;
use wayland_client::QueueHandle;
use wayland_client::WEnum;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_callback;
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

use super::WaylandState;
use super::WindowAddress;
use super::WindowTable;
use super::linux_window::wayland_surface_id;
use super::tab_preview::DropTarget;
use crate::window_host::TabId;
use crate::window_host::WindowHost;
use crate::window_host::tab_drop_in_bar;

mod fsm;
mod icon;

use fsm::DragEffects;
use fsm::DragEvent;
use fsm::DragFsm;
use icon::DragIcon;
use icon::IconFactory;

const TAB_MIME: &str = "application/x-term41-tab";
const BTN_LEFT: u32 = 0x110;

pub(super) struct WaylandTabDrag {
    queue: EventQueue<DragState>,
    state: DragState,
    connection: Connection,
    icons: Option<IconFactory>,
}

struct DragState {
    manager: wl_data_device_manager::WlDataDeviceManager,
    // Multi-seat workflows are intentionally unsupported; bind only the first
    // compatible seat.
    seat: Option<Seat>,
    active: Option<ActiveProxy>,
    fsm: DragFsm,
}

struct Seat {
    name: u32,
    seat: wl_seat::WlSeat,
    device: wl_data_device::WlDataDevice,
    pointer: Option<wl_pointer::WlPointer>,
    surface: Option<wl_surface::WlSurface>,
    press_serial: Option<u32>,
    offer: Option<DropOffer>,
}

struct ActiveProxy {
    data: wl_data_source::WlDataSource,
    icon: Option<DragIcon>,
}

struct DropOffer {
    offer: wl_data_offer::WlDataOffer,
    surface: usize,
    position: (f64, f64),
}

impl DropOffer {
    fn move_selected(&self) -> bool {
        self.offer
            .data::<OfferInfo>()
            .is_some_and(|data| data.move_selected.load(Ordering::Relaxed))
    }
}

#[derive(Default)]
struct OfferInfo {
    offers_tab: AtomicBool,
    move_selected: AtomicBool,
}

pub(super) struct CompletedDrag {
    pub(super) source: WindowAddress,
    pub(super) tab: TabId,
    pub(super) target: Option<(usize, (f64, f64))>,
}

impl WaylandTabDrag {
    pub(super) fn dispatch_deadline(
        &self,
        now: Instant,
    ) -> Option<Instant> {
        // Events on the extra Wayland queue don't necessarily wake winit.
        // A GPU present can also read them from the shared socket.
        self.state.fsm.dispatch_deadline(now)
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
            seat: None,
            active: None,
            fsm: DragFsm::default(),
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

    /// Returns whether removing the seat cancelled the active drag or pending
    /// drop.
    pub(super) fn remove_seat(
        &mut self,
        name: u32,
    ) -> bool {
        self.state.remove_seat(name)
    }

    pub(super) fn has_seat(&self) -> bool {
        self.state.seat.is_some()
    }

    pub(super) fn is_active(&self) -> bool {
        self.state.fsm.is_active()
    }

    fn dispatch(&mut self) -> Option<CompletedDrag> {
        if let Err(error) = self.queue.dispatch_pending(&mut self.state) {
            warn!("Wayland tab drag: {error}");
            let effects = self.state.fsm.cancel_all();
            self.state.apply_cleanup(effects);
        }
        let (completed, effects) = self.state.fsm.finish_dispatch(Instant::now());
        self.state.apply_cleanup(effects);
        let _ = self.connection.flush();
        completed
    }

    fn advance_pending_drop(&mut self) -> Option<CompletedDrag> {
        self.state.fsm.advance_pending_cancel()
    }

    fn release_pending_escape_on_mouse_press(
        &mut self,
        id: WindowId,
    ) {
        self.state.fsm.release_pending_escape_on_mouse_press(id);
    }

    fn handle_escape_press(
        &mut self,
        id: WindowId,
    ) -> Option<WaylandDragEscapeOutcome> {
        if !self.state.fsm.owns_escape(id) {
            return None;
        }
        let completed = self.dispatch();
        let consumed = if self.state.fsm.owns_input(id) {
            let effects = self.state.fsm.cancel_active();
            self.state.apply_cleanup(effects);
            let _ = self.connection.flush();
            true
        } else {
            self.state.fsm.consume_pending_cancel_escape(id)
        };
        let update = if let Some(drop) = completed {
            WaylandDragUpdate::Dropped(drop)
        } else if let Some((tab, surface)) = self.hovered_surface() {
            WaylandDragUpdate::Hover { tab, surface }
        } else {
            WaylandDragUpdate::ClearPreview
        };
        Some(WaylandDragEscapeOutcome { update, consumed })
    }

    pub(super) fn cancel_from(
        &mut self,
        address: WindowAddress,
    ) {
        let (cancelled, effects) = self.state.fsm.cancel_from(address);
        self.state.apply_cleanup(effects);
        if cancelled {
            let _ = self.connection.flush();
        }
    }

    pub(super) fn begin(
        &mut self,
        source: WindowAddress,
        tab: TabId,
        window: &Window,
        images: Option<DragPreviewImages>,
    ) -> bool {
        if self.state.fsm.has_active_or_pending_drop() {
            return false;
        }
        let Some((seat, surface, serial)) = self.drag_origin(window) else {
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
        self.state.active = Some(ActiveProxy { data, icon });
        self.state.fsm.begin(source, tab);
        let _ = self.connection.flush();
        true
    }

    fn drag_origin(
        &self,
        window: &Window,
    ) -> Option<(&Seat, &wl_surface::WlSurface, u32)> {
        let key = wayland_surface_id(window)?;
        let seat = self.state.seat.as_ref()?;
        let surface = seat.surface.as_ref()?;
        let serial = seat.press_serial?;
        (surface.id().as_ptr() as usize == key).then_some((seat, surface, serial))
    }

    fn hovered_surface(&self) -> Option<(TabId, Option<(usize, (f64, f64))>)> {
        let tab = self.state.fsm.active_tab()?;
        let target = self
            .state
            .seat
            .as_ref()
            .and_then(|seat| seat.offer.as_ref())
            .filter(|offer| offer.move_selected())
            .map(|offer| (offer.surface, offer.position));
        Some((tab, target))
    }

    pub(super) fn show_window_preview(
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

pub(super) enum WaylandDragUpdate {
    Inactive,
    Dropped(CompletedDrag),
    Hover {
        tab: TabId,
        surface: Option<(usize, (f64, f64))>,
    },
    ClearPreview,
}

pub(super) struct WaylandDragEscapeOutcome {
    pub(super) update: WaylandDragUpdate,
    pub(super) consumed: bool,
}

impl WaylandState {
    pub(super) fn tab_drag_update(&mut self) -> WaylandDragUpdate {
        let Some(drag) = &mut self.tab_drag else {
            return WaylandDragUpdate::Inactive;
        };
        if let Some(drop) = drag.dispatch() {
            WaylandDragUpdate::Dropped(drop)
        } else if let Some((tab, surface)) = drag.hovered_surface() {
            WaylandDragUpdate::Hover { tab, surface }
        } else {
            WaylandDragUpdate::ClearPreview
        }
    }

    pub(super) fn has_pending_tab_drop(&self) -> bool {
        self.tab_drag
            .as_ref()
            .is_some_and(|drag| drag.state.fsm.has_pending_drop())
    }

    pub(super) fn advance_pending_tab_drop(&mut self) -> Option<CompletedDrag> {
        self.tab_drag
            .as_mut()
            .and_then(WaylandTabDrag::advance_pending_drop)
    }

    pub(super) fn release_pending_escape_on_input(
        &mut self,
        id: WindowId,
        event: &WindowEvent,
    ) {
        if !matches!(
            event,
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            }
        ) {
            return;
        }
        if let Some(drag) = &mut self.tab_drag {
            drag.release_pending_escape_on_mouse_press(id);
        }
    }

    pub(super) fn drag_start(
        &self,
        host: &WindowHost,
    ) -> Option<(TabId, Arc<Window>)> {
        let dnd = self.tab_drag.as_ref()?;
        let drag = host.active_tab_drag()?;
        let window = host.window.as_ref()?;
        if tab_drop_in_bar(host, host.mouse_pos()) || dnd.state.fsm.has_active_or_pending_drop() {
            return None;
        }
        dnd.drag_origin(window)?;
        Some((drag.tab_id, window.clone()))
    }

    pub(super) fn handle_drag_escape(
        &mut self,
        id: WindowId,
        event: &WindowEvent,
    ) -> Option<WaylandDragEscapeOutcome> {
        let WindowEvent::KeyboardInput { event, .. } = event else {
            return None;
        };
        if event.state != ElementState::Pressed
            || event.repeat
            || event.logical_key != Key::Named(NamedKey::Escape)
        {
            return None;
        }
        self.tab_drag.as_mut()?.handle_escape_press(id)
    }

    pub(super) fn handle_wayland_drag_input(
        &mut self,
        id: WindowId,
        event: &WindowEvent,
    ) -> bool {
        let Some(dnd) = &self.tab_drag else {
            return false;
        };
        dnd.state.fsm.owns_input(id) && matches!(event, WindowEvent::MouseInput { .. })
    }
}

impl WindowTable {
    pub(super) fn wayland_drop_target(
        &self,
        target: Option<(usize, (f64, f64))>,
    ) -> Option<DropTarget> {
        target.and_then(|(surface, (x, y))| {
            self.windows.iter().find_map(|(&id, host)| {
                let window = host.window.as_ref()?;
                let scale = window.scale_factor();
                (wayland_surface_id(window) == Some(surface))
                    .then_some((id, (x * scale, y * scale)))
            })
        })
    }
}

impl DragState {
    fn add_seat(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
        qh: &QueueHandle<Self>,
    ) {
        if version < 3 || self.seat.is_some() {
            return;
        }
        let seat = registry.bind(name, version.min(5), qh, ());
        let device = self.manager.get_data_device(&seat, qh, ());
        self.seat = Some(Seat {
            name,
            seat,
            device,
            pointer: None,
            surface: None,
            press_serial: None,
            offer: None,
        });
    }

    fn remove_seat(
        &mut self,
        name: u32,
    ) -> bool {
        if self.seat.as_ref().is_none_or(|seat| seat.name != name) {
            return false;
        }
        let (cancelled, effects) = self.fsm.cancel_on_seat_loss();
        self.apply_cleanup(effects);
        if let Some(seat) = self.seat.take() {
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
        cancelled
    }

    fn apply_cleanup(
        &mut self,
        effects: DragEffects,
    ) {
        debug_assert!(effects.request_sync.is_none());
        if effects.destroy_active {
            self.destroy_active_proxies();
        }
    }

    fn apply(
        &mut self,
        effects: DragEffects,
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if effects.destroy_active {
            self.destroy_active_proxies();
        }
        if let Some(sync_id) = effects.request_sync {
            connection.display().sync(qh, sync_id);
        }
    }

    fn destroy_active_proxies(&mut self) {
        if let Some(active) = self.active.take() {
            active.data.destroy();
        }
        if let Some(offer) = self.seat.as_mut().and_then(|seat| seat.offer.take()) {
            offer.offer.destroy();
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for DragState {
    fn event(
        state: &mut Self,
        proxy: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(seat) = state.seat.as_mut().filter(|seat| seat.seat == *proxy) else {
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
                seat.pointer = Some(proxy.get_pointer(qh, ()));
            }
        } else if let Some(pointer) = seat.pointer.take() {
            pointer.release();
            seat.surface = None;
            seat.press_serial = None;
            let (_, effects) = state.fsm.cancel_on_seat_loss();
            state.apply_cleanup(effects);
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for DragState {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(seat) = state
            .seat
            .as_mut()
            .filter(|seat| seat.pointer.as_ref() == Some(pointer))
        else {
            return;
        };
        match event {
            wl_pointer::Event::Enter { surface, .. } => {
                seat.surface = Some(surface);
                let effects = state.fsm.handle_event(DragEvent::PointerEnter);
                state.apply(effects, connection, qh);
            }
            wl_pointer::Event::Leave { .. } => {
                seat.surface = None;
                seat.press_serial = None;
                let effects = state.fsm.handle_event(DragEvent::PointerLeave);
                state.apply(effects, connection, qh);
            }
            wl_pointer::Event::Button {
                serial,
                button: BTN_LEFT,
                state: WEnum::Value(button),
                ..
            } => {
                seat.press_serial = (button == wl_pointer::ButtonState::Pressed).then_some(serial);
                if button == wl_pointer::ButtonState::Released {
                    let effects = state.fsm.handle_event(DragEvent::LeftButtonReleased);
                    state.apply(effects, connection, qh);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for DragState {
    wayland_client::event_created_child!(DragState, wl_data_device::WlDataDevice, [
        0 => (wl_data_offer::WlDataOffer, OfferInfo::default())
    ]);

    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wl_data_device_manager::DndAction;
        let Some(seat) = state.seat.as_mut() else {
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
                if state.fsm.has_active()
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
                    let effects = state.fsm.handle_event(DragEvent::LocalOfferEnter);
                    state.apply(effects, connection, qh);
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
                    let accepted = state.fsm.has_active();
                    let moved = accepted && offer.move_selected();
                    if moved {
                        offer.offer.finish();
                    }
                    offer.offer.destroy();
                    if accepted {
                        let effects = state.fsm.handle_event(DragEvent::LocalDrop {
                            target: moved.then_some((offer.surface, offer.position)),
                        });
                        state.apply(effects, connection, qh);
                    }
                }
            }
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            _ => {}
        }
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
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if state
            .active
            .as_ref()
            .is_none_or(|active| active.data != *proxy)
        {
            return;
        }
        let fsm_event = match event {
            wl_data_source::Event::Target { mime_type: Some(_) } => DragEvent::SourceTargetAccepted,
            wl_data_source::Event::Action {
                dnd_action: WEnum::Value(action),
            } if !action.is_empty() => DragEvent::SourceActionSelected,
            wl_data_source::Event::DndDropPerformed => DragEvent::SourceDropPerformed {
                now: Instant::now(),
            },
            wl_data_source::Event::DndFinished => DragEvent::SourceFinished,
            wl_data_source::Event::Cancelled => DragEvent::SourceCancelled {
                hovering_local_offer: state.seat.as_ref().is_some_and(|seat| seat.offer.is_some()),
                now: Instant::now(),
            },
            _ => return,
        };
        let effects = state.fsm.handle_event(fsm_event);
        state.apply(effects, connection, qh);
    }
}

impl Dispatch<wl_callback::WlCallback, u64> for DragState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        sync_id: &u64,
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            let effects = state.fsm.handle_event(DragEvent::SyncDone {
                id: *sync_id,
                now: Instant::now(),
            });
            state.apply(effects, connection, qh);
        }
    }
}

wayland_client::delegate_noop!(DragState: ignore wl_data_device_manager::WlDataDeviceManager);

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use wayland_client::protocol::wl_compositor;

    use super::*;

    #[derive(Default)]
    struct TestRegistry(Vec<(u32, String, u32)>);

    impl Dispatch<wl_registry::WlRegistry, ()> for TestRegistry {
        fn event(
            state: &mut Self,
            _: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                state.0.push((name, interface, version));
            }
        }
    }

    fn push_wire_string(
        words: &mut Vec<u32>,
        value: &str,
    ) {
        words.push((value.len() + 1) as u32);
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        while !bytes.len().is_multiple_of(4) {
            bytes.push(0);
        }
        for chunk in bytes.as_chunks::<4>().0 {
            words.push(u32::from_ne_bytes(*chunk));
        }
    }

    fn write_wire_message(
        server: &mut UnixStream,
        object_id: u32,
        opcode: u16,
        words: &[u32],
    ) {
        let size = (8 + words.len() * 4) as u32;
        let mut bytes = Vec::with_capacity(size as usize);
        bytes.extend_from_slice(&object_id.to_ne_bytes());
        bytes.extend_from_slice(&((size << 16) | u32::from(opcode)).to_ne_bytes());
        for word in words {
            bytes.extend_from_slice(&word.to_ne_bytes());
        }
        server.write_all(&bytes).unwrap();
    }

    fn read_wire_message(server: &mut UnixStream) -> (u32, u16, Vec<u32>) {
        let mut header = [0_u8; 8];
        server.read_exact(&mut header).unwrap();
        let object_id = u32::from_ne_bytes(header[0..4].try_into().unwrap());
        let size_opcode = u32::from_ne_bytes(header[4..8].try_into().unwrap());
        let size = (size_opcode >> 16) as usize;
        let opcode = (size_opcode & 0xffff) as u16;
        let mut payload = vec![0_u8; size - 8];
        server.read_exact(&mut payload).unwrap();
        let words = payload
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_ne_bytes(*chunk))
            .collect();
        (object_id, opcode, words)
    }

    fn read_display_sync_id(server: &mut UnixStream) -> u32 {
        loop {
            let (object_id, opcode, words) = read_wire_message(server);
            if object_id == 1 && opcode == 0 {
                return words[0];
            }
        }
    }

    fn fixed_from_f64(value: f64) -> u32 {
        (value * 256.0).round() as i32 as u32
    }

    struct WireSmokeHarness {
        drag: WaylandTabDrag,
        server: UnixStream,
        surface: wl_surface::WlSurface,
        source: WindowAddress,
    }

    impl WireSmokeHarness {
        fn new() -> Self {
            let (client, mut server) = UnixStream::pair().unwrap();
            let _ = server.set_read_timeout(Some(Duration::from_secs(2)));
            let connection = Connection::from_socket(client).unwrap();
            let mut reg_queue = connection.new_event_queue::<TestRegistry>();
            let reg_qh = reg_queue.handle();
            let mut reg_state = TestRegistry::default();
            let registry = connection.display().get_registry(&reg_qh, ());
            connection.flush().unwrap();
            let registry_id = loop {
                let (object_id, opcode, words) = read_wire_message(&mut server);
                if object_id == 1 && opcode == 1 {
                    break words[0];
                }
            };
            for (name, interface, version) in [
                (10, "wl_data_device_manager", 3),
                (11, "wl_compositor", 1),
                (1, "wl_seat", 5),
            ] {
                let mut words = vec![name];
                push_wire_string(&mut words, interface);
                words.push(version);
                write_wire_message(&mut server, registry_id, 0, &words);
            }
            connection.prepare_read().unwrap().read().unwrap();
            reg_queue.dispatch_pending(&mut reg_state).unwrap();

            let queue = connection.new_event_queue::<DragState>();
            let qh = queue.handle();
            let manager: wl_data_device_manager::WlDataDeviceManager =
                registry.bind(10, 3, &qh, ());
            let compositor: wl_compositor::WlCompositor = registry.bind(11, 1, &qh, ());
            let surface = compositor.create_surface(&qh, ());
            let mut state = DragState {
                manager,
                seat: None,
                active: None,
                fsm: DragFsm::default(),
            };
            state.add_seat(&registry, 1, 5, &qh);
            let seat_proxy = state.seat.as_ref().unwrap().seat.clone();
            <DragState as Dispatch<wl_seat::WlSeat, ()>>::event(
                &mut state,
                &seat_proxy,
                wl_seat::Event::Capabilities {
                    capabilities: WEnum::Value(wl_seat::Capability::Pointer),
                },
                &(),
                &connection,
                &qh,
            );
            connection.flush().unwrap();
            Self {
                drag: WaylandTabDrag {
                    queue,
                    state,
                    connection,
                    icons: None,
                },
                server,
                surface,
                source: WindowAddress {
                    id: WindowId::dummy(),
                    generation: 0,
                },
            }
        }

        fn start_drag(&mut self) -> u32 {
            let qh = self.drag.queue.handle();
            let data = self.drag.state.manager.create_data_source(&qh, ());
            let id = data.id().protocol_id();
            self.drag.state.active = Some(ActiveProxy { data, icon: None });
            self.drag.state.fsm.begin(self.source, TabId(1));
            self.drag.connection.flush().unwrap();
            id
        }
    }

    #[test]
    fn wire_local_offer_negotiation_and_drop_completes_with_coordinates() {
        let mut h = WireSmokeHarness::new();
        let _source_id = h.start_drag();
        let device_id = h
            .drag
            .state
            .seat
            .as_ref()
            .unwrap()
            .device
            .id()
            .protocol_id();
        let surface_id = h.surface.id().protocol_id();
        let offer_id = 0xff00_0000;

        write_wire_message(&mut h.server, device_id, 0, &[offer_id]);
        let mut mime_words = Vec::new();
        push_wire_string(&mut mime_words, TAB_MIME);
        write_wire_message(&mut h.server, offer_id, 0, &mime_words);
        write_wire_message(
            &mut h.server,
            device_id,
            1,
            &[
                5,
                surface_id,
                fixed_from_f64(12.0),
                fixed_from_f64(24.0),
                offer_id,
            ],
        );
        write_wire_message(
            &mut h.server,
            offer_id,
            2,
            &[wl_data_device_manager::DndAction::Move.into()],
        );
        h.drag.connection.prepare_read().unwrap().read().unwrap();
        assert!(h.drag.dispatch().is_none());
        let expected_surface = h.surface.id().as_ptr() as usize;
        assert_eq!(
            h.drag.hovered_surface(),
            Some((TabId(1), Some((expected_surface, (12.0, 24.0)))))
        );

        // wl_data_device.drop (opcode 4)
        write_wire_message(&mut h.server, device_id, 4, &[]);
        h.drag.connection.prepare_read().unwrap().read().unwrap();
        let dropped = h.drag.dispatch().expect("local drop should complete");
        assert_eq!(dropped.tab, TabId(1));
        assert_eq!(dropped.target, Some((expected_surface, (12.0, 24.0))));
        assert!(h.drag.state.seat.as_ref().unwrap().offer.is_none());
    }

    #[test]
    fn wire_cancelled_drag_sync_roundtrip_detaches_or_consumes_escape() {
        for press_escape in [false, true] {
            let mut h = WireSmokeHarness::new();
            let source_id = h.start_drag();
            let pointer_id = h
                .drag
                .state
                .seat
                .as_ref()
                .unwrap()
                .pointer
                .as_ref()
                .unwrap()
                .id()
                .protocol_id();
            let surface_id = h.surface.id().protocol_id();

            // wl_pointer.leave(serial, surface) -> Grabbed, then
            // wl_data_source.cancelled (opcode 2)
            write_wire_message(&mut h.server, pointer_id, 1, &[2, surface_id]);
            write_wire_message(&mut h.server, source_id, 2, &[]);
            h.drag.connection.prepare_read().unwrap().read().unwrap();
            assert!(h.drag.dispatch().is_none());

            let sync_id = read_display_sync_id(&mut h.server);
            // wl_callback.done(0) + wl_display.delete_id(sync_id)
            write_wire_message(&mut h.server, sync_id, 0, &[0]);
            write_wire_message(&mut h.server, 1, 1, &[sync_id]);
            h.drag.connection.prepare_read().unwrap().read().unwrap();
            assert!(h.drag.dispatch().is_none());
            assert!(h.drag.advance_pending_drop().is_none());

            if press_escape {
                assert!(matches!(
                    h.drag.handle_escape_press(h.source.id),
                    Some(WaylandDragEscapeOutcome { consumed: true, .. })
                ));
                assert!(h.drag.advance_pending_drop().is_none());
            } else {
                let drop = h
                    .drag
                    .advance_pending_drop()
                    .expect("sync barrier should commit detach");
                assert_eq!(drop.tab, TabId(1));
                assert_eq!(drop.target, None);
            }
        }
    }
}
