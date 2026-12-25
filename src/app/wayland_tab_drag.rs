//! Wayland has no window positions in a shared coordinate space. Use the
//! compositor's drag-and-drop protocol to find the surface under the drop.

use std::collections::HashMap;
use std::sync::Arc;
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
    pending_cancel: Option<PendingCancel>,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragPhase {
    // start_drag was sent; waiting for the compositor to confirm the grab.
    Starting,
    // The compositor owns the drag grab.
    Grabbed,
    // Pointer focus returned to a term41 surface before Cancelled arrived.
    PointerReentered,
    // The compositor confirmed a drop via DndDropPerformed.
    AwaitingTransfer { deadline: Instant },
}

impl DragPhase {
    fn mark_grabbed(&mut self) {
        if *self == Self::Starting {
            *self = Self::Grabbed;
        }
    }

    fn mark_pointer_reentered(&mut self) {
        if *self == Self::Grabbed {
            *self = Self::PointerReentered;
        }
    }

    fn confirm_drop(
        &mut self,
        deadline: Instant,
    ) {
        if !matches!(self, Self::AwaitingTransfer { .. }) {
            *self = Self::AwaitingTransfer { deadline };
        }
    }

    fn owns_input(self) -> bool {
        !matches!(self, Self::AwaitingTransfer { .. })
    }
}

enum SyncTurn {
    // Wait for a wl_display.sync barrier so compositor events written alongside
    // Cancelled (pointer re-entry, seat loss, Escape) have been read into the
    // client queues even if winit first drains an older queued callback.
    AwaitingSync {
        callback: wl_callback::WlCallback,
        deadline: Instant,
    },
    // After wl_callback.done arrives, wait one winit event-loop turn so winit
    // dispatches any Escape already queued on its own queue.
    DrainWinitTurn,
    Ready,
}

enum PendingCancelAction {
    // Commit as a new window once the sync barrier and winit drain finish.
    Detach(CompletedDrag),
    // Already aborted (over our window or pointer re-entered before sync);
    // only consume a matching Escape until the sync barrier and winit drain
    // finish.
    ConsumeEscapeOnly { window: WindowId },
    // Sync finished and a fresh mouse press released Escape ownership; commit
    // in about_to_wait after Wayland registry hotplug runs.
    DetachWithoutEscape(CompletedDrag),
}

struct PendingCancel {
    seat: u32,
    action: PendingCancelAction,
    turn: SyncTurn,
}

impl PendingCancel {
    fn window(&self) -> WindowId {
        match &self.action {
            PendingCancelAction::Detach(drop) | PendingCancelAction::DetachWithoutEscape(drop) => {
                drop.source.id
            }
            PendingCancelAction::ConsumeEscapeOnly { window } => *window,
        }
    }

    fn owns_escape_for(
        &self,
        id: WindowId,
    ) -> bool {
        match &self.action {
            PendingCancelAction::Detach(drop) => drop.source.id == id,
            PendingCancelAction::ConsumeEscapeOnly { window } => *window == id,
            PendingCancelAction::DetachWithoutEscape(_) => false,
        }
    }

    fn is_pending_drop(&self) -> bool {
        matches!(
            self.action,
            PendingCancelAction::Detach(_) | PendingCancelAction::DetachWithoutEscape(_)
        )
    }

    fn matches_source(
        &self,
        address: WindowAddress,
    ) -> bool {
        match &self.action {
            PendingCancelAction::Detach(drop) | PendingCancelAction::DetachWithoutEscape(drop) => {
                drop.source == address
            }
            PendingCancelAction::ConsumeEscapeOnly { window } => *window == address.id,
        }
    }
}

struct ActiveDrag {
    source: WindowAddress,
    tab: TabId,
    seat: u32,
    data: wl_data_source::WlDataSource,
    icon: Option<DragIcon>,
    phase: DragPhase,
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
            pending_cancel: None,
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

    pub(super) fn is_active(&self) -> bool {
        self.state.active.is_some() || self.state.pending_cancel.is_some()
    }

    fn dispatch(&mut self) -> Option<CompletedDrag> {
        if let Err(error) = self.queue.dispatch_pending(&mut self.state) {
            warn!("Wayland tab drag: {error}");
            self.state.cancel_all();
        }
        let completed = self.state.finish_dispatch(Instant::now());
        let _ = self.connection.flush();
        completed
    }

    fn advance_pending_drop(&mut self) -> Option<CompletedDrag> {
        self.state.advance_pending_cancel()
    }

    fn release_pending_escape_on_mouse_press(
        &mut self,
        id: WindowId,
    ) {
        self.state.release_pending_escape_on_mouse_press(id);
    }

    fn handle_escape_press(
        &mut self,
        id: WindowId,
    ) -> Option<WaylandDragEscapeOutcome> {
        if !self.state.owns_escape(id) {
            return None;
        }
        let completed = self.dispatch();
        let consumed = if self.state.owns_input(id) {
            self.state.cancel_active();
            let _ = self.connection.flush();
            true
        } else {
            self.state.consume_pending_cancel_escape(id)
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
        let mut cancelled = false;
        if self
            .state
            .active
            .as_ref()
            .is_some_and(|drag| drag.source == address)
        {
            self.state.cancel_active();
            cancelled = true;
        }
        if self
            .state
            .pending_cancel
            .as_ref()
            .is_some_and(|pending| pending.matches_source(address))
        {
            self.state.pending_cancel = None;
            cancelled = true;
        }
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
        if self.state.has_active_or_pending_drop() {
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
        self.state.pending_cancel = None;
        self.state.active = Some(ActiveDrag {
            source,
            tab,
            seat: name,
            data,
            icon,
            phase: DragPhase::Starting,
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
        self.tab_drag.as_ref().is_some_and(|drag| {
            drag.state
                .pending_cancel
                .as_ref()
                .is_some_and(PendingCancel::is_pending_drop)
        })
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
        if tab_drop_in_bar(host, host.mouse_pos()) || dnd.state.has_active_or_pending_drop() {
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
        dnd.state.owns_input(id) && matches!(event, WindowEvent::MouseInput { .. })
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
    fn has_active_or_pending_drop(&self) -> bool {
        self.active.is_some()
            || self
                .pending_cancel
                .as_ref()
                .is_some_and(PendingCancel::is_pending_drop)
    }

    fn owns_input(
        &self,
        id: WindowId,
    ) -> bool {
        self.active
            .as_ref()
            .is_some_and(|drag| drag.source.id == id && drag.phase.owns_input())
    }

    fn owns_escape(
        &self,
        id: WindowId,
    ) -> bool {
        self.owns_input(id)
            || self
                .pending_cancel
                .as_ref()
                .is_some_and(|pending| pending.owns_escape_for(id))
    }

    fn consume_pending_cancel_escape(
        &mut self,
        id: WindowId,
    ) -> bool {
        if self
            .pending_cancel
            .as_ref()
            .is_some_and(|pending| pending.owns_escape_for(id))
        {
            self.pending_cancel = None;
            true
        } else {
            false
        }
    }

    fn release_pending_escape_on_mouse_press(
        &mut self,
        id: WindowId,
    ) {
        let Some(pending) = self.pending_cancel.take() else {
            return;
        };
        if pending.window() != id {
            self.pending_cancel = Some(pending);
            return;
        }
        match (pending.action, pending.turn) {
            (PendingCancelAction::ConsumeEscapeOnly { .. }, _) => {}
            (PendingCancelAction::Detach(drop), SyncTurn::DrainWinitTurn | SyncTurn::Ready) => {
                // Keep the drop queued until about_to_wait runs registry
                // hotplug, while immediately releasing Escape ownership for
                // the new interaction.
                self.pending_cancel = Some(PendingCancel {
                    seat: pending.seat,
                    action: PendingCancelAction::DetachWithoutEscape(drop),
                    turn: SyncTurn::Ready,
                });
            }
            (action, turn) => {
                self.pending_cancel = Some(PendingCancel {
                    seat: pending.seat,
                    action,
                    turn,
                });
            }
        }
    }

    fn abort_awaiting_sync_for_seat(
        &mut self,
        seat: u32,
    ) {
        let Some(pending) = self.pending_cancel.as_mut() else {
            return;
        };
        if pending.seat != seat || !matches!(pending.turn, SyncTurn::AwaitingSync { .. }) {
            return;
        }
        let window = pending.window();
        pending.action = PendingCancelAction::ConsumeEscapeOnly { window };
    }

    fn finish_dispatch(
        &mut self,
        now: Instant,
    ) -> Option<CompletedDrag> {
        self.expire_transfer(now);
        self.expire_pending_sync(now);
        self.completed.take()
    }

    fn dispatch_deadline(
        &self,
        now: Instant,
    ) -> Option<Instant> {
        let active = self.active.as_ref().map(|drag| {
            let next_poll = now + DRAG_DISPATCH_INTERVAL;
            match drag.phase {
                DragPhase::AwaitingTransfer { deadline } => next_poll.min(deadline),
                DragPhase::Starting | DragPhase::Grabbed | DragPhase::PointerReentered => next_poll,
            }
        });
        let pending = self
            .pending_cancel
            .as_ref()
            .map(|pending| match pending.turn {
                SyncTurn::AwaitingSync { deadline, .. } => {
                    (now + DRAG_DISPATCH_INTERVAL).min(deadline)
                }
                SyncTurn::DrainWinitTurn | SyncTurn::Ready => now,
            });
        active.into_iter().chain(pending).min()
    }

    fn expire_transfer(
        &mut self,
        now: Instant,
    ) {
        if matches!(
            self.active.as_ref().map(|drag| drag.phase),
            Some(DragPhase::AwaitingTransfer { deadline }) if now >= deadline
        ) {
            // With no completion, leave the tab in its source window.
            self.cancel_active();
        }
    }

    fn expire_pending_sync(
        &mut self,
        now: Instant,
    ) {
        if self.pending_cancel.as_ref().is_some_and(|pending| {
            matches!(
                pending.turn,
                SyncTurn::AwaitingSync { deadline, .. } if now >= deadline
            )
        }) {
            self.pending_cancel = None;
        }
    }

    fn advance_pending_cancel(&mut self) -> Option<CompletedDrag> {
        let mut pending = self.pending_cancel.take()?;
        match pending.turn {
            SyncTurn::AwaitingSync { .. } => {
                self.pending_cancel = Some(pending);
                None
            }
            SyncTurn::DrainWinitTurn => {
                pending.turn = SyncTurn::Ready;
                self.pending_cancel = Some(pending);
                None
            }
            SyncTurn::Ready => match pending.action {
                PendingCancelAction::Detach(drop)
                | PendingCancelAction::DetachWithoutEscape(drop) => Some(drop),
                PendingCancelAction::ConsumeEscapeOnly { .. } => None,
            },
        }
    }

    fn start_pending_cancel(
        &mut self,
        seat: u32,
        action: PendingCancelAction,
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let callback = connection.display().sync(qh, ());
        self.pending_cancel = Some(PendingCancel {
            seat,
            action,
            turn: SyncTurn::AwaitingSync {
                callback,
                deadline: Instant::now() + DROP_TRANSFER_TIMEOUT,
            },
        });
    }

    fn compositor_cancelled(
        &mut self,
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(drag) = self.active.as_ref() else {
            return;
        };
        let phase = drag.phase;
        let seat = drag.seat;
        let window = drag.source.id;
        match phase {
            DragPhase::AwaitingTransfer { .. } => self.complete(None),
            DragPhase::Starting | DragPhase::PointerReentered => {
                self.cancel_active();
                self.start_pending_cancel(
                    seat,
                    PendingCancelAction::ConsumeEscapeOnly { window },
                    connection,
                    qh,
                );
            }
            DragPhase::Grabbed => {
                let hovering_local_surface = self
                    .seats
                    .get(&seat)
                    .is_some_and(|seat| seat.offer.is_some());
                if hovering_local_surface {
                    self.cancel_active();
                    self.start_pending_cancel(
                        seat,
                        PendingCancelAction::ConsumeEscapeOnly { window },
                        connection,
                        qh,
                    );
                    return;
                }
                // Compositors end drops outside accepting surfaces with
                // Cancelled, often without DndDropPerformed. Wait for a
                // wl_display.sync barrier and one winit input turn so Escape,
                // pointer re-entry on our window, or seat removal written
                // alongside cancellation can still abort it.
                if let Some(drag) = self.finish_active() {
                    self.start_pending_cancel(
                        drag.seat,
                        PendingCancelAction::Detach(CompletedDrag {
                            source: drag.source,
                            tab: drag.tab,
                            target: None,
                        }),
                        connection,
                        qh,
                    );
                }
            }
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
        let mut cancelled_drag = false;
        if self.active.as_ref().is_some_and(|drag| drag.seat == name) {
            self.cancel_active();
            cancelled_drag = true;
        }
        if self
            .pending_cancel
            .as_ref()
            .is_some_and(|pending| pending.seat == name)
        {
            let was_drop = self
                .pending_cancel
                .take()
                .is_some_and(|pending| pending.is_pending_drop());
            cancelled_drag |= was_drop;
        }
        cancelled_drag
    }

    fn finish_active(&mut self) -> Option<ActiveDrag> {
        let drag = self.active.take()?;
        drag.data.destroy();
        if let Some(offer) = self
            .seats
            .get_mut(&drag.seat)
            .and_then(|seat| seat.offer.take())
        {
            offer.offer.destroy();
        }
        Some(drag)
    }

    fn complete(
        &mut self,
        target: Option<(usize, (f64, f64))>,
    ) {
        if let Some(drag) = self.finish_active() {
            self.completed = Some(CompletedDrag {
                source: drag.source,
                tab: drag.tab,
                target,
            });
        }
    }

    fn cancel_active(&mut self) {
        let _ = self.finish_active();
    }

    fn cancel_all(&mut self) {
        self.pending_cancel = None;
        self.cancel_active();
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
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(seat) = state
            .seats
            .get_mut(name)
            .filter(|seat| seat.pointer.as_ref() == Some(pointer))
        else {
            return;
        };
        match event {
            wl_pointer::Event::Enter { surface, .. } => {
                seat.surface = Some(surface);
                if let Some(drag) = state.active.as_mut().filter(|drag| drag.seat == *name) {
                    drag.phase.mark_pointer_reentered();
                }
                state.abort_awaiting_sync_for_seat(*name);
            }
            wl_pointer::Event::Leave { .. } => {
                seat.surface = None;
                seat.press_serial = None;
                if let Some(drag) = state.active.as_mut().filter(|drag| drag.seat == *name) {
                    drag.phase.mark_grabbed();
                }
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
                if button == wl_pointer::ButtonState::Released {
                    state.abort_awaiting_sync_for_seat(*name);
                    if state
                        .active
                        .as_ref()
                        .is_some_and(|drag| drag.seat == *name && drag.phase.owns_input())
                    {
                        state.cancel_active();
                    }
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
                if let Some(drag) = state.active.as_mut().filter(|drag| drag.seat == *name)
                    && offer
                        .data::<OfferInfo>()
                        .is_some_and(|data| data.offers_tab.load(Ordering::Relaxed))
                {
                    drag.phase.mark_grabbed();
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
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if state.active.as_ref().is_none_or(|drag| drag.data != *proxy) {
            return;
        }
        match event {
            wl_data_source::Event::Target { mime_type: Some(_) } => {
                state.active.as_mut().unwrap().phase.mark_grabbed();
            }
            wl_data_source::Event::Action {
                dnd_action: WEnum::Value(action),
            } if !action.is_empty() => {
                state.active.as_mut().unwrap().phase.mark_grabbed();
            }
            wl_data_source::Event::DndDropPerformed => {
                state
                    .active
                    .as_mut()
                    .unwrap()
                    .phase
                    .confirm_drop(Instant::now() + DROP_TRANSFER_TIMEOUT);
            }
            wl_data_source::Event::DndFinished => state.complete(None),
            wl_data_source::Event::Cancelled => state.compositor_cancelled(connection, qh),
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for DragState {
    fn event(
        state: &mut Self,
        proxy: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !matches!(event, wl_callback::Event::Done { .. }) {
            return;
        }
        let Some(pending) = state.pending_cancel.as_mut() else {
            return;
        };
        let SyncTurn::AwaitingSync { callback, deadline } = &pending.turn else {
            return;
        };
        if *callback != *proxy {
            return;
        }
        if Instant::now() >= *deadline {
            state.pending_cancel = None;
        } else {
            pending.turn = SyncTurn::DrainWinitTurn;
        }
    }
}

wayland_client::delegate_noop!(DragState: ignore wl_data_device_manager::WlDataDeviceManager);

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    use wayland_client::protocol::wl_compositor;

    use super::*;

    #[derive(Default)]
    struct TestRegistry {
        globals: Vec<(u32, String, u32)>,
    }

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
                state.globals.push((name, interface, version));
            }
        }
    }

    #[derive(Clone, Copy)]
    enum WinitQueueKind {
        Frame,
        Escape,
    }

    #[derive(Default)]
    struct WinitQueueEvents {
        frames: usize,
        escapes: usize,
    }

    impl Dispatch<wl_callback::WlCallback, WinitQueueKind> for WinitQueueEvents {
        fn event(
            state: &mut Self,
            _: &wl_callback::WlCallback,
            event: wl_callback::Event,
            kind: &WinitQueueKind,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(event, wl_callback::Event::Done { .. }) {
                match kind {
                    WinitQueueKind::Frame => state.frames += 1,
                    WinitQueueKind::Escape => state.escapes += 1,
                }
            }
        }
    }

    fn push_wire_string(
        words: &mut Vec<u32>,
        value: &str,
    ) {
        let len = value.len() + 1;
        words.push(len as u32);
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

    fn read_wire_message(
        server: &mut UnixStream,
        expected: &str,
    ) -> (u32, u16, Vec<u32>) {
        let mut header = [0_u8; 8];
        server
            .read_exact(&mut header)
            .unwrap_or_else(|error| panic!("failed reading {expected} from mock server: {error}"));
        let object_id = u32::from_ne_bytes(header[0..4].try_into().unwrap());
        let size_opcode = u32::from_ne_bytes(header[4..8].try_into().unwrap());
        let size = (size_opcode >> 16) as usize;
        let opcode = (size_opcode & 0xffff) as u16;
        assert!(size >= 8 && size.is_multiple_of(4));
        let mut payload = vec![0_u8; size - 8];
        server.read_exact(&mut payload).unwrap_or_else(|error| {
            panic!("failed reading payload for {expected} from mock server: {error}")
        });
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
            let (object_id, opcode, words) = read_wire_message(server, "wl_display.sync");
            if object_id == 1 && opcode == 0 {
                return words[0];
            }
        }
    }

    fn write_registry_global(
        server: &mut UnixStream,
        registry_id: u32,
        name: u32,
        interface: &str,
        version: u32,
    ) {
        let mut words = vec![name];
        push_wire_string(&mut words, interface);
        words.push(version);
        write_wire_message(server, registry_id, 0, &words);
    }

    fn write_callback_done(
        server: &mut UnixStream,
        callback_id: u32,
    ) {
        // wl_callback.done(callback_data = 0)
        write_wire_message(server, callback_id, 0, &[0]);
        // wl_display.delete_id(callback_id)
        write_wire_message(server, 1, 1, &[callback_id]);
    }

    fn fixed_from_f64(value: f64) -> u32 {
        (value * 256.0).round() as i32 as u32
    }

    struct TestDragHarness {
        drag: WaylandTabDrag,
        server: UnixStream,
        data: wl_data_source::WlDataSource,
        surface: wl_surface::WlSurface,
        seat_name: u32,
        source: WindowAddress,
        next_server_id: u32,
    }

    impl TestDragHarness {
        fn new() -> Self {
            let (client, mut server) = UnixStream::pair().unwrap();
            let _ = server.set_read_timeout(Some(Duration::from_secs(2)));
            let connection = Connection::from_socket(client).unwrap();
            let mut registry_queue = connection.new_event_queue::<TestRegistry>();
            let registry_qh = registry_queue.handle();
            let mut registry_state = TestRegistry::default();
            let registry = connection.display().get_registry(&registry_qh, ());
            connection.flush().unwrap();
            let registry_id = loop {
                let (object_id, opcode, words) =
                    read_wire_message(&mut server, "wl_display.get_registry");
                if object_id == 1 && opcode == 1 {
                    break words[0];
                }
            };

            let seat_name = 1;
            write_registry_global(&mut server, registry_id, 10, "wl_data_device_manager", 3);
            write_registry_global(&mut server, registry_id, 11, "wl_compositor", 1);
            write_registry_global(&mut server, registry_id, seat_name, "wl_seat", 5);
            write_registry_global(&mut server, registry_id, seat_name + 1, "wl_seat", 5);
            connection.prepare_read().unwrap().read().unwrap();
            registry_queue
                .dispatch_pending(&mut registry_state)
                .unwrap();

            let queue = connection.new_event_queue::<DragState>();
            let qh = queue.handle();
            let manager: wl_data_device_manager::WlDataDeviceManager =
                registry.bind(10, 3, &qh, ());
            let compositor: wl_compositor::WlCompositor = registry.bind(11, 1, &qh, ());
            let surface = compositor.create_surface(&qh, ());
            let data = manager.create_data_source(&qh, ());
            let source = WindowAddress {
                id: WindowId::dummy(),
                generation: 0,
            };
            let mut state = DragState {
                manager,
                seats: HashMap::new(),
                active: None,
                completed: None,
                pending_cancel: None,
            };
            for &(name, ref interface, version) in &registry_state.globals {
                if interface == "wl_seat" {
                    state.add_seat(&registry, name, version, &qh);
                    let seat_proxy = state.seats[&name].seat.clone();
                    <DragState as Dispatch<wl_seat::WlSeat, u32>>::event(
                        &mut state,
                        &seat_proxy,
                        wl_seat::Event::Capabilities {
                            capabilities: WEnum::Value(wl_seat::Capability::Pointer),
                        },
                        &name,
                        &connection,
                        &qh,
                    );
                    let seat = state.seats.get_mut(&name).unwrap();
                    seat.surface = Some(surface.clone());
                    seat.press_serial = Some(1);
                }
            }
            connection.flush().unwrap();
            let drag = WaylandTabDrag {
                queue,
                state,
                connection,
                icons: None,
            };
            Self {
                drag,
                server,
                data,
                surface,
                seat_name,
                source,
                next_server_id: 0xff00_0000,
            }
        }

        fn surface_key(&self) -> usize {
            self.surface.id().as_ptr() as usize
        }

        fn start_active_drag(
            &mut self,
            phase: DragPhase,
        ) -> wl_data_source::WlDataSource {
            let qh = self.drag.queue.handle();
            let data = self.drag.state.manager.create_data_source(&qh, ());
            self.data = data.clone();
            self.drag.state.pending_cancel = None;
            self.drag.state.active = Some(ActiveDrag {
                source: self.source,
                tab: TabId(1),
                seat: self.seat_name,
                data: data.clone(),
                icon: None,
                phase,
            });
            data
        }

        fn queue_data_source_event(
            &mut self,
            opcode: u16,
            words: &[u32],
        ) {
            let source_id = self.data.id().protocol_id();
            self.drag.connection.flush().unwrap();
            write_wire_message(&mut self.server, source_id, opcode, words);
            self.drag.connection.prepare_read().unwrap().read().unwrap();
        }

        fn queue_pointer_enter(
            &mut self,
            seat: u32,
        ) {
            let pointer_id = self.drag.state.seats[&seat]
                .pointer
                .as_ref()
                .unwrap()
                .id()
                .protocol_id();
            let surface_id = self.surface.id().protocol_id();
            self.drag.connection.flush().unwrap();
            // wl_pointer.enter(serial, surface, surface_x, surface_y)
            write_wire_message(
                &mut self.server,
                pointer_id,
                0,
                &[4, surface_id, fixed_from_f64(10.0), fixed_from_f64(20.0)],
            );
            self.drag.connection.prepare_read().unwrap().read().unwrap();
        }

        fn enter_local_offer(
            &mut self,
            seat: u32,
            action: Option<wl_data_device_manager::DndAction>,
        ) -> u32 {
            let device_id = self.drag.state.seats[&seat].device.id().protocol_id();
            let surface_id = self.surface.id().protocol_id();
            let offer_id = self.next_server_id;
            self.next_server_id += 1;

            // wl_data_device.data_offer(offer_id)
            write_wire_message(&mut self.server, device_id, 0, &[offer_id]);
            // wl_data_offer.offer(TAB_MIME)
            let mut mime_words = Vec::new();
            push_wire_string(&mut mime_words, TAB_MIME);
            write_wire_message(&mut self.server, offer_id, 0, &mime_words);
            // wl_data_device.enter(serial, surface, x = 12.0, y = 24.0, offer)
            write_wire_message(
                &mut self.server,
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
            if let Some(action) = action {
                // wl_data_offer.action(dnd_action)
                write_wire_message(&mut self.server, offer_id, 2, &[action.into()]);
            }
            self.drag.connection.prepare_read().unwrap().read().unwrap();
            self.drag
                .queue
                .dispatch_pending(&mut self.drag.state)
                .unwrap();
            self.drag.connection.flush().unwrap();
            offer_id
        }

        fn dispatch_batch(
            &mut self,
            events: impl FnOnce(&mut Self),
        ) -> Option<CompletedDrag> {
            events(self);
            let completed = self.drag.state.finish_dispatch(Instant::now());
            let _ = self.drag.connection.flush();
            completed
        }

        fn complete_sync_barrier(&mut self) {
            let Some(target_id) =
                self.drag
                    .state
                    .pending_cancel
                    .as_ref()
                    .and_then(|pending| match &pending.turn {
                        SyncTurn::AwaitingSync { callback, .. } => {
                            Some(callback.id().protocol_id())
                        }
                        _ => None,
                    })
            else {
                return;
            };
            self.drag.connection.flush().unwrap();
            loop {
                let sync_id = read_display_sync_id(&mut self.server);
                write_callback_done(&mut self.server, sync_id);
                if sync_id == target_id {
                    break;
                }
            }
            self.drag.connection.prepare_read().unwrap().read().unwrap();
            self.drag
                .queue
                .dispatch_pending(&mut self.drag.state)
                .unwrap();
        }

        fn dispatch_and_settle(
            &mut self,
            events: impl FnOnce(&mut Self),
        ) -> Option<CompletedDrag> {
            if let Some(drop) = self.dispatch_batch(events) {
                return Some(drop);
            }
            self.complete_sync_barrier();
            if let Some(drop) = self.drag.advance_pending_drop() {
                return Some(drop);
            }
            self.drag.advance_pending_drop()
        }

        fn pointer_enter(
            &mut self,
            seat: u32,
        ) {
            let qh = self.drag.queue.handle();
            let pointer = self.drag.state.seats[&seat]
                .pointer
                .as_ref()
                .unwrap()
                .clone();
            <DragState as Dispatch<wl_pointer::WlPointer, u32>>::event(
                &mut self.drag.state,
                &pointer,
                wl_pointer::Event::Enter {
                    serial: 3,
                    surface: self.surface.clone(),
                    surface_x: 10.0,
                    surface_y: 20.0,
                },
                &seat,
                &self.drag.connection,
                &qh,
            );
        }

        fn pointer_leave(
            &mut self,
            seat: u32,
        ) {
            let qh = self.drag.queue.handle();
            let pointer = self.drag.state.seats[&seat]
                .pointer
                .as_ref()
                .unwrap()
                .clone();
            <DragState as Dispatch<wl_pointer::WlPointer, u32>>::event(
                &mut self.drag.state,
                &pointer,
                wl_pointer::Event::Leave {
                    serial: 2,
                    surface: self.surface.clone(),
                },
                &seat,
                &self.drag.connection,
                &qh,
            );
        }

        fn release(&mut self) {
            let qh = self.drag.queue.handle();
            let pointer = self.drag.state.seats[&self.seat_name]
                .pointer
                .as_ref()
                .unwrap()
                .clone();
            <DragState as Dispatch<wl_pointer::WlPointer, u32>>::event(
                &mut self.drag.state,
                &pointer,
                wl_pointer::Event::Button {
                    serial: 1,
                    time: 0,
                    button: BTN_LEFT,
                    state: WEnum::Value(wl_pointer::ButtonState::Released),
                },
                &self.seat_name,
                &self.drag.connection,
                &qh,
            );
        }

        fn data_device_event(
            &mut self,
            seat: u32,
            event: wl_data_device::Event,
        ) {
            let qh = self.drag.queue.handle();
            let device = self.drag.state.seats[&seat].device.clone();
            <DragState as Dispatch<wl_data_device::WlDataDevice, u32>>::event(
                &mut self.drag.state,
                &device,
                event,
                &seat,
                &self.drag.connection,
                &qh,
            );
        }

        fn data_event(
            &mut self,
            event: wl_data_source::Event,
        ) {
            let data = self.data.clone();
            self.data_event_for(&data, event);
        }

        fn data_event_for(
            &mut self,
            data: &wl_data_source::WlDataSource,
            event: wl_data_source::Event,
        ) {
            let qh = self.drag.queue.handle();
            <DragState as Dispatch<wl_data_source::WlDataSource, ()>>::event(
                &mut self.drag.state,
                data,
                event,
                &(),
                &self.drag.connection,
                &qh,
            );
        }

        fn pointer_lost(
            &mut self,
            name: u32,
        ) {
            let qh = self.drag.queue.handle();
            let seat = self.drag.state.seats[&name].seat.clone();
            <DragState as Dispatch<wl_seat::WlSeat, u32>>::event(
                &mut self.drag.state,
                &seat,
                wl_seat::Event::Capabilities {
                    capabilities: WEnum::Value(wl_seat::Capability::Keyboard),
                },
                &name,
                &self.drag.connection,
                &qh,
            );
        }
    }

    #[test]
    fn wayland_drag_releases_input_on_confirmation_and_stops_polling_after_completion() {
        let mut harness = TestDragHarness::new();
        let seat_name = harness.seat_name;
        let source = harness.source;

        for cancel_before_release in [false, true] {
            let stale_data = harness.start_active_drag(DragPhase::Starting);
            assert!(harness.drag.state.owns_input(source.id));
            let completed = harness.dispatch_batch(|h| {
                if cancel_before_release {
                    h.data_event(wl_data_source::Event::Cancelled);
                }
                h.release();
                if !cancel_before_release {
                    h.data_event_for(&stale_data, wl_data_source::Event::Cancelled);
                }
            });
            assert!(harness.drag.state.active.is_none());
            assert!(completed.is_none());
        }

        for completion in [
            Some(wl_data_source::Event::Cancelled),
            Some(wl_data_source::Event::DndFinished),
            None,
        ] {
            let data = harness.start_active_drag(DragPhase::Starting);
            assert!(harness.drag.state.owns_input(source.id));
            harness.data_event(wl_data_source::Event::DndDropPerformed);
            assert!(!harness.drag.state.owns_input(source.id));
            harness.release();
            let deadline = match harness.drag.state.active.as_ref().unwrap().phase {
                DragPhase::AwaitingTransfer { deadline } => deadline,
                _ => panic!("expected AwaitingTransfer"),
            };
            let just_before = deadline - DRAG_DISPATCH_INTERVAL / 2;
            assert_eq!(harness.drag.dispatch_deadline(just_before), Some(deadline));
            harness.drag.state.expire_transfer(just_before);
            assert!(harness.drag.state.active.is_some());

            harness.enter_local_offer(seat_name, Some(wl_data_device_manager::DndAction::Move));
            if let Some(event) = completion {
                let completed = harness.dispatch_batch(|h| {
                    h.data_event(event);
                });
                assert!(
                    completed.is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none())
                );
                assert!(harness.drag.state.seats[&seat_name].offer.is_none());
            } else {
                harness.drag.state.expire_transfer(deadline);
                harness.data_event_for(&data, wl_data_source::Event::DndFinished);
                assert!(harness.drag.state.completed.is_none());
                assert!(harness.drag.state.seats[&seat_name].offer.is_none());
            }
            assert!(!harness.drag.state.owns_input(source.id));
            assert_eq!(harness.drag.dispatch_deadline(deadline), None);
        }

        let stale_data = harness.start_active_drag(DragPhase::Starting);
        harness.enter_local_offer(seat_name, None);
        harness
            .drag
            .state
            .seats
            .get_mut(&seat_name)
            .unwrap()
            .press_serial = Some(1);
        harness.pointer_lost(seat_name + 1);
        assert!(harness.drag.state.owns_input(source.id));
        harness.pointer_lost(seat_name);
        assert!(!harness.drag.state.owns_input(source.id));
        assert_eq!(harness.drag.dispatch_deadline(Instant::now()), None);
        assert!(harness.drag.state.seats[&seat_name].press_serial.is_none());
        assert!(harness.drag.state.seats[&seat_name].offer.is_none());
        harness.data_event_for(&stale_data, wl_data_source::Event::DndFinished);
        assert!(harness.drag.state.completed.is_none());

        harness.start_active_drag(DragPhase::Starting);
        assert!(!harness.drag.remove_seat(seat_name + 1));
        assert!(harness.drag.state.owns_input(source.id));
        assert!(harness.drag.remove_seat(seat_name));
        assert!(!harness.drag.state.owns_input(source.id));
        assert_eq!(harness.drag.dispatch_deadline(Instant::now()), None);
        assert!(harness.drag.state.completed.is_none());
    }

    #[test]
    fn wayland_drop_outside_windows_completes_as_new_window_without_drop_performed() {
        let mut harness = TestDragHarness::new();
        let seat_name = harness.seat_name;

        // Leaving another seat does not mark this drag's grab as started.
        harness.start_active_drag(DragPhase::Starting);
        let completed = harness.dispatch_and_settle(|h| {
            h.pointer_leave(seat_name + 1);
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_none());

        // Starting the drag grab via pointer leave and dropping outside any
        // accepting surface ends with Cancelled alone on most compositors.
        harness.start_active_drag(DragPhase::Starting);
        let completed = harness.dispatch_and_settle(|h| {
            h.pointer_leave(seat_name);
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_some_and(|drop| {
            drop.source == harness.source && drop.tab == TabId(1) && drop.target.is_none()
        }));
        assert!(harness.drag.state.active.is_none());
        assert_eq!(harness.drag.dispatch_deadline(Instant::now()), None);

        // Leaving a local term41 surface and then dropping outside any window
        // completes as a new window.
        harness.start_active_drag(DragPhase::Starting);
        harness.enter_local_offer(seat_name, Some(wl_data_device_manager::DndAction::Move));
        let completed = harness.dispatch_and_settle(|h| {
            h.data_device_event(seat_name, wl_data_device::Event::Leave);
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none()));

        // Negotiating a target or move action before leaving to an unaccepting
        // surface also completes as a new window when Cancelled arrives.
        for start_event in [
            wl_data_source::Event::Target {
                mime_type: Some(TAB_MIME.into()),
            },
            wl_data_source::Event::Action {
                dnd_action: WEnum::Value(wl_data_device_manager::DndAction::Move),
            },
        ] {
            harness.start_active_drag(DragPhase::Starting);
            let completed = harness.dispatch_and_settle(|h| {
                h.data_event(start_event);
                h.data_event(wl_data_source::Event::Cancelled);
            });
            assert!(completed.is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none()));
        }

        // Empty target or action notifications on an unstarted drag do not turn
        // an immediate compositor rejection into a new window.
        for ignored_event in [
            wl_data_source::Event::Target { mime_type: None },
            wl_data_source::Event::Action {
                dnd_action: WEnum::Value(wl_data_device_manager::DndAction::None),
            },
        ] {
            harness.start_active_drag(DragPhase::Starting);
            let completed = harness.dispatch_and_settle(|h| {
                h.data_event(ignored_event);
                h.data_event(wl_data_source::Event::Cancelled);
            });
            assert!(completed.is_none());
        }
    }

    #[test]
    fn compositor_cancellation_over_our_window_does_not_detach() {
        let mut harness = TestDragHarness::new();
        let seat_name = harness.seat_name;
        let expected_surface = harness.surface_key();

        // Cancelled arriving while hovering a local offer aborts whether Move
        // was negotiated or action negotiation resolved to None.
        for action in [
            None,
            Some(wl_data_device_manager::DndAction::None),
            Some(wl_data_device_manager::DndAction::Move),
        ] {
            harness.start_active_drag(DragPhase::Starting);
            harness.enter_local_offer(seat_name, action);
            assert!(harness.drag.state.seats[&seat_name].offer.is_some());
            let completed = harness.dispatch_and_settle(|h| {
                h.data_event(wl_data_source::Event::Cancelled);
            });
            assert!(completed.is_none());
            assert!(harness.drag.state.seats[&seat_name].offer.is_none());
        }

        // Leave + Cancelled followed immediately by pointer Enter on our window
        // (such as compositor-handled Escape over our window) also aborts.
        harness.start_active_drag(DragPhase::Starting);
        harness.enter_local_offer(seat_name, Some(wl_data_device_manager::DndAction::Move));
        let completed = harness.dispatch_and_settle(|h| {
            h.data_device_event(seat_name, wl_data_device::Event::Leave);
            h.data_event(wl_data_source::Event::Cancelled);
            h.pointer_enter(seat_name);
        });
        assert!(completed.is_none());
        assert!(harness.drag.state.active.is_none());

        // A real drop over our window still completes even if pointer Enter
        // follows in the same batch.
        harness.start_active_drag(DragPhase::Starting);
        harness.enter_local_offer(seat_name, Some(wl_data_device_manager::DndAction::Move));
        let completed = harness.dispatch_and_settle(|h| {
            h.data_device_event(seat_name, wl_data_device::Event::Drop);
            h.pointer_enter(seat_name);
        });
        assert!(completed.is_some_and(|drop| {
            drop.tab == TabId(1) && drop.target == Some((expected_surface, (12.0, 24.0)))
        }));
    }

    #[test]
    fn escape_aborts_unconfirmed_cancel_and_preserves_confirmed_drops() {
        let mut harness = TestDragHarness::new();
        let seat_name = harness.seat_name;
        let expected_surface = harness.surface_key();

        // Same-batch unconfirmed Cancelled is aborted and consumes Escape
        // regardless of whether pointer re-entry preceded cancellation.
        for phase in [
            DragPhase::Starting,
            DragPhase::Grabbed,
            DragPhase::PointerReentered,
        ] {
            harness.start_active_drag(phase);
            // wl_data_source.cancelled (opcode 2)
            harness.queue_data_source_event(2, &[]);
            assert!(matches!(
                harness.drag.handle_escape_press(harness.source.id),
                Some(WaylandDragEscapeOutcome { consumed: true, .. })
            ));
            assert!(harness.drag.state.active.is_none());
            assert!(harness.drag.state.pending_cancel.is_none());
        }

        // Cancelled followed by wl_pointer.enter in the same batch still
        // consumes Escape.
        harness.start_active_drag(DragPhase::Grabbed);
        harness.queue_data_source_event(2, &[]);
        harness.queue_pointer_enter(seat_name);
        assert!(matches!(
            harness.drag.handle_escape_press(harness.source.id),
            Some(WaylandDragEscapeOutcome { consumed: true, .. })
        ));
        assert!(harness.drag.state.active.is_none());
        assert!(harness.drag.state.pending_cancel.is_none());

        // A queued DndDropPerformed + Cancelled completes and lets Escape pass
        // through.
        harness.start_active_drag(DragPhase::Grabbed);
        harness.queue_data_source_event(3, &[]);
        harness.queue_data_source_event(2, &[]);
        assert!(matches!(
            harness.drag.handle_escape_press(harness.source.id),
            Some(WaylandDragEscapeOutcome {
                update: WaylandDragUpdate::Dropped(drop),
                consumed: false,
            }) if drop.tab == TabId(1) && drop.target.is_none()
        ));

        // A queued DndDropPerformed alone releases input ownership so Escape
        // passes through and the drag stays alive until transfer finishes.
        harness.start_active_drag(DragPhase::Grabbed);
        harness.queue_data_source_event(3, &[]);
        assert!(matches!(
            harness.drag.handle_escape_press(harness.source.id),
            Some(WaylandDragEscapeOutcome {
                update: WaylandDragUpdate::Hover {
                    tab: TabId(1),
                    surface: None,
                },
                consumed: false,
            })
        ));
        assert!(!harness.drag.state.owns_input(harness.source.id));
        assert!(harness.drag.state.active.is_some());

        // A queued wl_data_device.drop completes directly.
        harness.start_active_drag(DragPhase::Starting);
        harness.enter_local_offer(seat_name, Some(wl_data_device_manager::DndAction::Move));
        let completed = harness.dispatch_batch(|h| {
            h.data_device_event(seat_name, wl_data_device::Event::Drop);
        });
        assert!(
            completed.is_some_and(|drop| { drop.target == Some((expected_surface, (12.0, 24.0))) })
        );
    }

    #[test]
    fn split_read_with_frame_callback_waits_for_sync_barrier_before_committing() {
        for (pointer_reentered, escape_arrives_in_second_write) in
            [(false, true), (false, false), (true, true), (true, false)]
        {
            let mut harness = TestDragHarness::new();
            let seat_name = harness.seat_name;
            let mut winit_queue = harness
                .drag
                .connection
                .new_event_queue::<WinitQueueEvents>();
            let winit_qh = winit_queue.handle();
            let mut winit_events = WinitQueueEvents::default();
            let other_window = WindowId::from(99_u64);
            let now = Instant::now();
            assert_ne!(other_window, harness.source.id);

            let _frame_cb = harness
                .drag
                .connection
                .display()
                .sync(&winit_qh, WinitQueueKind::Frame);
            let _escape_cb = escape_arrives_in_second_write.then(|| {
                harness
                    .drag
                    .connection
                    .display()
                    .sync(&winit_qh, WinitQueueKind::Escape)
            });
            harness.drag.connection.flush().unwrap();
            let frame_id = read_display_sync_id(&mut harness.server);
            let escape_id =
                escape_arrives_in_second_write.then(|| read_display_sync_id(&mut harness.server));

            // Write 1: shared reader queues winit's frame callback alongside
            // drag cancellation (and optional pointer re-entry).
            write_callback_done(&mut harness.server, frame_id);
            harness
                .drag
                .connection
                .prepare_read()
                .unwrap()
                .read()
                .unwrap();

            harness.start_active_drag(DragPhase::Grabbed);
            let completed = harness.dispatch_batch(|h| {
                h.data_event(wl_data_source::Event::Cancelled);
                if pointer_reentered {
                    h.pointer_enter(seat_name);
                }
            });
            assert!(completed.is_none());
            assert!(!harness.drag.state.owns_input(harness.source.id));
            assert!(harness.drag.state.owns_escape(harness.source.id));
            assert!(!harness.drag.state.owns_escape(other_window));

            // Write 2: compositor writes Escape + sync done, still unread.
            let sync_id = read_display_sync_id(&mut harness.server);
            if let Some(escape_id) = escape_id {
                write_callback_done(&mut harness.server, escape_id);
            }
            write_callback_done(&mut harness.server, sync_id);

            // Turn 1 about_to_wait: still awaiting sync barrier.
            assert!(harness.drag.advance_pending_drop().is_none());
            assert!(harness.drag.dispatch_deadline(now).is_some());

            // Turn 2: winit dispatches only the already-queued frame callback.
            winit_queue.dispatch_pending(&mut winit_events).unwrap();
            assert_eq!(winit_events.frames, 1);
            assert_eq!(winit_events.escapes, 0);
            assert!(harness.drag.dispatch().is_none());
            assert!(harness.drag.advance_pending_drop().is_none());

            // Turn 3: shared reader reads write 2 (Escape -> winit_queue, sync
            // done -> drag queue).
            harness
                .drag
                .connection
                .prepare_read()
                .unwrap()
                .read()
                .unwrap();
            assert!(harness.drag.dispatch().is_none());
            assert!(harness.drag.advance_pending_drop().is_none());
            assert_eq!(harness.drag.dispatch_deadline(now), Some(now));

            // Turn 4: winit drains its in-memory queue before about_to_wait.
            winit_queue.dispatch_pending(&mut winit_events).unwrap();
            if escape_arrives_in_second_write {
                assert_eq!(winit_events.escapes, 1);
                assert!(harness.drag.handle_escape_press(other_window).is_none());
                assert!(matches!(
                    harness.drag.handle_escape_press(harness.source.id),
                    Some(WaylandDragEscapeOutcome { consumed: true, .. })
                ));
                assert!(harness.drag.advance_pending_drop().is_none());
            } else {
                assert_eq!(winit_events.escapes, 0);
                let completed = harness.drag.advance_pending_drop();
                if pointer_reentered {
                    assert!(completed.is_none());
                } else {
                    assert!(
                        completed.is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none())
                    );
                }
            }
            assert_eq!(harness.drag.dispatch_deadline(now), None);
        }
    }

    #[test]
    fn sync_timeout_and_stale_callback_do_not_detach() {
        let mut harness = TestDragHarness::new();
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_batch(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_none());
        let stale_sync_id = read_display_sync_id(&mut harness.server);
        let deadline = match &harness.drag.state.pending_cancel.as_ref().unwrap().turn {
            SyncTurn::AwaitingSync { deadline, .. } => *deadline,
            _ => panic!("expected AwaitingSync"),
        };
        harness.drag.state.expire_pending_sync(deadline);
        assert!(harness.drag.state.pending_cancel.is_none());
        assert_eq!(harness.drag.dispatch_deadline(deadline), None);

        // Stale sync callback from the earlier drag cannot advance a new drag's
        // sync barrier.
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_batch(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_none());
        let current_sync_id = read_display_sync_id(&mut harness.server);
        assert_ne!(stale_sync_id, current_sync_id);
        write_callback_done(&mut harness.server, stale_sync_id);
        harness
            .drag
            .connection
            .prepare_read()
            .unwrap()
            .read()
            .unwrap();
        assert!(harness.drag.dispatch().is_none());
        assert!(harness.drag.advance_pending_drop().is_none());
        assert!(matches!(
            harness.drag.state.pending_cancel.as_ref().unwrap().turn,
            SyncTurn::AwaitingSync { .. }
        ));

        // A late callback arriving past the deadline expires the drop without
        // detaching.
        if let SyncTurn::AwaitingSync {
            ref mut deadline, ..
        } = harness.drag.state.pending_cancel.as_mut().unwrap().turn
        {
            *deadline = Instant::now() - Duration::from_secs(1);
        }
        write_callback_done(&mut harness.server, current_sync_id);
        harness
            .drag
            .connection
            .prepare_read()
            .unwrap()
            .read()
            .unwrap();
        assert!(harness.drag.dispatch().is_none());
        assert!(harness.drag.state.pending_cancel.is_none());
        assert!(harness.drag.advance_pending_drop().is_none());
    }

    #[test]
    fn pointer_reentry_and_seat_loss_abort_pending_drop_before_sync() {
        let mut harness = TestDragHarness::new();
        let seat_name = harness.seat_name;

        // Pointer re-entry before sync aborts the pending drop while keeping
        // Escape ownership until sync completes.
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_batch(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_none());
        harness.pointer_enter(seat_name);
        assert!(!harness.drag.state.has_active_or_pending_drop());
        assert!(harness.drag.state.owns_escape(harness.source.id));
        harness.complete_sync_barrier();
        assert!(harness.drag.advance_pending_drop().is_none());
        assert!(harness.drag.advance_pending_drop().is_none());
        assert!(harness.drag.state.pending_cancel.is_none());

        // Pointer re-entry after sync completes preserves the drop.
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_batch(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_none());
        harness.complete_sync_barrier();
        harness.pointer_enter(seat_name);
        harness.release();
        assert!(harness.drag.advance_pending_drop().is_none());
        harness.pointer_enter(seat_name);
        harness.release();
        let completed = harness.drag.advance_pending_drop();
        assert!(completed.is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none()));

        // Pointer re-entry on another seat does not suppress this seat's drop.
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_and_settle(|h| {
            h.pointer_enter(seat_name + 1);
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none()));

        // Losing pointer capability or removing the seat discards the pending
        // drop, while another seat does not.
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_and_settle(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
            h.pointer_lost(seat_name + 1);
        });
        assert!(completed.is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none()));

        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_and_settle(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
            h.pointer_lost(seat_name);
        });
        assert!(completed.is_none());

        // Closing the source window aborts the pending drop.
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_batch(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_none());
        harness.drag.cancel_from(harness.source);
        assert!(harness.drag.state.pending_cancel.is_none());

        // Removing the owning seat aborts the pending drop.
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_batch(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_none());
        assert!(!harness.drag.remove_seat(seat_name + 1));
        assert!(harness.drag.remove_seat(seat_name));
        assert!(harness.drag.state.pending_cancel.is_none());
    }

    #[test]
    fn earlier_event_draining_cancellation_still_consumes_escape_until_sync_or_click() {
        let mut harness = TestDragHarness::new();
        let seat_name = harness.seat_name;

        // CursorEntered (or RedrawRequested) drains Cancelled + pointer Enter
        // before winit delivers Escape in the same turn.
        harness.start_active_drag(DragPhase::Grabbed);
        harness.queue_data_source_event(2, &[]);
        harness.queue_pointer_enter(seat_name);
        assert!(harness.drag.dispatch().is_none());
        assert!(harness.drag.state.active.is_none());
        assert!(!harness.drag.state.has_active_or_pending_drop());
        assert!(matches!(
            harness.drag.handle_escape_press(harness.source.id),
            Some(WaylandDragEscapeOutcome { consumed: true, .. })
        ));
        assert_eq!(harness.drag.dispatch_deadline(Instant::now()), None);

        // Cancelled + pointer Enter + left-button Release in the same batch
        // aborts the detach while still consuming Escape.
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_batch(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
            h.pointer_enter(seat_name);
            h.release();
        });
        assert!(completed.is_none());
        assert!(!harness.drag.state.has_active_or_pending_drop());
        assert!(matches!(
            harness.drag.handle_escape_press(harness.source.id),
            Some(WaylandDragEscapeOutcome { consumed: true, .. })
        ));
        assert_eq!(harness.drag.dispatch_deadline(Instant::now()), None);

        // A new mouse press ends Escape ownership so a later Escape reaches the
        // new interaction instead.
        harness.start_active_drag(DragPhase::Grabbed);
        harness.queue_data_source_event(2, &[]);
        harness.queue_pointer_enter(seat_name);
        assert!(harness.drag.dispatch().is_none());
        harness
            .drag
            .release_pending_escape_on_mouse_press(harness.source.id);
        assert!(
            harness
                .drag
                .handle_escape_press(harness.source.id)
                .is_none()
        );
    }

    #[test]
    fn post_sync_mouse_press_releases_escape_and_waits_for_registry_before_committing() {
        let mut harness = TestDragHarness::new();
        let seat_name = harness.seat_name;

        // Before sync completes, a mouse press does not release Escape
        // ownership or commit the drop.
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_batch(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_none());
        harness
            .drag
            .release_pending_escape_on_mouse_press(harness.source.id);
        assert!(harness.drag.state.owns_escape(harness.source.id));

        // After sync completes, a mouse press immediately releases Escape
        // ownership for the new interaction (e.g. closing a tab menu) while
        // deferring the drop commit until about_to_wait.
        harness.complete_sync_barrier();
        harness
            .drag
            .release_pending_escape_on_mouse_press(harness.source.id);
        assert!(
            harness
                .drag
                .handle_escape_press(harness.source.id)
                .is_none()
        );
        let completed = harness.drag.advance_pending_drop();
        assert!(completed.is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none()));
        assert!(harness.drag.advance_pending_drop().is_none());

        // If the owning seat is removed by registry dispatch in about_to_wait
        // after the mouse press, the deferred drop is cancelled instead of
        // detaching.
        harness.start_active_drag(DragPhase::Grabbed);
        let completed = harness.dispatch_batch(|h| {
            h.data_event(wl_data_source::Event::Cancelled);
        });
        assert!(completed.is_none());
        harness.complete_sync_barrier();
        harness
            .drag
            .release_pending_escape_on_mouse_press(harness.source.id);
        assert!(harness.drag.remove_seat(seat_name));
        assert!(harness.drag.advance_pending_drop().is_none());
    }
}
