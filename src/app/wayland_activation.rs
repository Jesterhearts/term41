//! Wayland window focus transfer via `xdg_activation_v1`.
//!
//! Winit's `Window::focus_window` is a no-op on Wayland. Compositors such as
//! Mutter require an `xdg_activation_v1` token created with the currently
//! focused surface and a recent input serial to transfer focus to another
//! window in the same application.
//!
//! Multi-seat workflows are intentionally unsupported (see `ARCHITECTURE.md`):
//! this module tracks one active seat at a time and rebinds only if that seat
//! is removed.

use std::collections::HashMap;
use std::time::Duration;
use std::time::Instant;

use linux_handles41::wayland as wayland_handles;
use wayland_client::Connection;
use wayland_client::Dispatch;
use wayland_client::EventQueue;
use wayland_client::Proxy;
use wayland_client::QueueHandle;
use wayland_client::WEnum;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_keyboard;
use wayland_client::protocol::wl_pointer;
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat;
use wayland_client::protocol::wl_surface;
use wayland_client::protocol::wl_touch;
use wayland_protocols::xdg::activation::v1::client::xdg_activation_token_v1;
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1;
use winit::raw_window_handle::HasWindowHandle;
use winit::window::Window;

use super::WaylandState;
use super::WindowAddress;
use super::WindowTable;
use super::linux_window::wayland_surface_id;

const ACTIVATION_DISPATCH_INTERVAL: Duration = Duration::from_millis(16);
const ACTIVATION_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActivationSource {
    surface_id: usize,
    serial: u32,
    seq: u64,
}

struct Seat {
    name: u32,
    seat: wl_seat::WlSeat,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    touch: Option<wl_touch::WlTouch>,
    keyboard_surface: Option<usize>,
    pointer_surface: Option<usize>,
    touch_surfaces: HashMap<i32, usize>,
}

impl Seat {
    fn new(
        name: u32,
        seat: wl_seat::WlSeat,
    ) -> Self {
        Self {
            name,
            seat,
            keyboard: None,
            pointer: None,
            touch: None,
            keyboard_surface: None,
            pointer_surface: None,
            touch_surfaces: HashMap::new(),
        }
    }

    fn release_keyboard(&mut self) {
        if let Some(keyboard) = self.keyboard.take()
            && self.seat.version() >= 3
        {
            keyboard.release();
        }
        self.keyboard_surface = None;
    }

    fn release_pointer(&mut self) {
        if let Some(pointer) = self.pointer.take()
            && self.seat.version() >= 3
        {
            pointer.release();
        }
        self.pointer_surface = None;
    }

    fn release_touch(&mut self) {
        if let Some(touch) = self.touch.take()
            && self.seat.version() >= 3
        {
            touch.release();
        }
        self.touch_surfaces.clear();
    }

    fn release(mut self) {
        self.release_keyboard();
        self.release_pointer();
        self.release_touch();
        if self.seat.version() >= 5 {
            self.seat.release();
        }
    }
}

struct PendingActivation {
    request_id: u64,
    target: WindowAddress,
    token: xdg_activation_token_v1::XdgActivationTokenV1,
    deadline: Instant,
}

impl Drop for PendingActivation {
    fn drop(&mut self) {
        self.token.destroy();
    }
}

#[derive(Default)]
struct ActivationState {
    // Multi-seat workflows are intentionally unsupported; bind only the first
    // available seat.
    seat: Option<Seat>,
    latest_input: Option<ActivationSource>,
    latest_focus: Option<ActivationSource>,
    next_seq: u64,
    ready_token: Option<(u64, String)>,
}

impl ActivationState {
    fn add_seat(
        &mut self,
        registry: &wl_registry::WlRegistry,
        qh: &QueueHandle<Self>,
        name: u32,
        version: u32,
    ) {
        if self.seat.is_some() {
            return;
        }
        let seat = registry.bind(name, version.min(5), qh, ());
        self.seat = Some(Seat::new(name, seat));
    }

    fn remove_seat(
        &mut self,
        name: u32,
    ) {
        if self.seat.as_ref().is_none_or(|seat| seat.name != name) {
            return;
        }
        self.release_seat();
    }

    fn release_seat(&mut self) {
        if let Some(seat) = self.seat.take() {
            seat.release();
        }
        self.latest_input = None;
        self.latest_focus = None;
    }

    fn record_input(
        &mut self,
        surface_id: usize,
        serial: u32,
    ) {
        self.next_seq += 1;
        self.latest_input = Some(ActivationSource {
            surface_id,
            serial,
            seq: self.next_seq,
        });
    }

    fn record_focus(
        &mut self,
        surface_id: usize,
        serial: u32,
    ) {
        self.next_seq += 1;
        self.latest_focus = Some(ActivationSource {
            surface_id,
            serial,
            seq: self.next_seq,
        });
    }

    fn is_keyboard_focused(
        &self,
        surface_id: usize,
    ) -> bool {
        self.seat
            .as_ref()
            .is_some_and(|seat| seat.keyboard_surface == Some(surface_id))
    }
}

/// Order candidate activation sources from strongest to weakest for
/// `xdg_activation_token_v1`.
fn activation_source_candidates(
    latest_input: Option<ActivationSource>,
    latest_focus: Option<ActivationSource>,
    keyboard_surface: Option<usize>,
    pointer_surface: Option<usize>,
) -> [Option<ActivationSource>; 2] {
    let input_is_newer =
        latest_input.is_some_and(|input| latest_focus.is_none_or(|focus| focus.seq <= input.seq));
    let input_is_active = input_is_newer
        && latest_input.is_some_and(|input| {
            keyboard_surface == Some(input.surface_id) || pointer_surface == Some(input.surface_id)
        });
    let focus_is_active =
        latest_focus.is_some_and(|focus| keyboard_surface == Some(focus.surface_id));

    if input_is_active {
        [latest_input, latest_focus]
    } else if focus_is_active || !input_is_newer {
        [latest_focus, latest_input]
    } else {
        [latest_input, latest_focus]
    }
}

pub(super) struct WaylandActivation {
    queue: EventQueue<ActivationState>,
    state: ActivationState,
    connection: Connection,
    xdg_activation: xdg_activation_v1::XdgActivationV1,
    pending: Option<PendingActivation>,
    next_request_id: u64,
}

impl WaylandActivation {
    pub(super) fn new(
        connection: &Connection,
        globals: &GlobalList,
    ) -> Option<Self> {
        let queue = connection.new_event_queue();
        let qh = queue.handle();
        let xdg_activation = globals.bind(&qh, 1..=1, ()).ok()?;
        Some(Self {
            queue,
            state: ActivationState::default(),
            connection: connection.clone(),
            xdg_activation,
            pending: None,
            next_request_id: 0,
        })
    }

    pub(super) fn add_seat(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
    ) {
        self.state
            .add_seat(registry, &self.queue.handle(), name, version);
    }

    pub(super) fn remove_seat(
        &mut self,
        name: u32,
    ) {
        self.state.remove_seat(name);
    }

    pub(super) fn has_seat(&self) -> bool {
        self.state.seat.is_some()
    }

    pub(super) fn dispatch_deadline(
        &self,
        now: Instant,
    ) -> Option<Instant> {
        let pending = self.pending.as_ref()?;
        Some(pending.deadline.min(now + ACTIVATION_DISPATCH_INTERVAL))
    }

    pub(super) fn cancel(&mut self) {
        if self.pending.take().is_some() {
            self.state.ready_token = None;
            let _ = self.connection.flush();
        }
    }

    pub(super) fn cancel_for(
        &mut self,
        target: WindowAddress,
    ) {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.target == target)
        {
            self.cancel();
        }
    }

    fn dispatch_events(&mut self) {
        if let Err(error) = self.queue.dispatch_pending(&mut self.state) {
            warn!("Wayland activation: {error}");
        }
        let _ = self.queue.flush();
    }

    pub(super) fn dispatch_pending(
        &mut self,
        now: Instant,
        resolve_target: impl FnOnce(WindowAddress) -> Option<wl_surface::WlSurface>,
    ) {
        self.dispatch_events();
        let ready = self.state.ready_token.take();
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline)
        {
            self.pending = None;
            let _ = self.connection.flush();
            return;
        }
        if let Some((request_id, token)) = ready
            && self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.request_id == request_id)
        {
            let target = self.pending.take().unwrap().target;
            if let Some(surface) = resolve_target(target) {
                self.xdg_activation.activate(token, &surface);
            }
            let _ = self.connection.flush();
        }
    }

    pub(super) fn request_activation(
        &mut self,
        target: WindowAddress,
        target_surface_id: usize,
        now: Instant,
        mut resolve_source: impl FnMut(usize) -> Option<wl_surface::WlSurface>,
    ) {
        self.dispatch_events();
        self.state.ready_token = None;
        if self.state.is_keyboard_focused(target_surface_id) {
            self.cancel();
            return;
        }

        // Drop any previous pending token before issuing a replacement so only
        // the latest focus target can be activated.
        self.pending = None;
        self.next_request_id += 1;
        let request_id = self.next_request_id;
        let token = self
            .xdg_activation
            .get_activation_token(&self.queue.handle(), request_id);
        token.set_app_id(crate::window_host::DESKTOP_APP_ID.into());

        if let Some(seat) = &self.state.seat {
            let candidates = activation_source_candidates(
                self.state.latest_input,
                self.state.latest_focus,
                seat.keyboard_surface,
                seat.pointer_surface,
            );
            for source in candidates.into_iter().flatten() {
                if let Some(surface) = resolve_source(source.surface_id) {
                    token.set_surface(&surface);
                    token.set_serial(source.serial, &seat.seat);
                    break;
                }
            }
        }

        token.commit();
        self.pending = Some(PendingActivation {
            request_id,
            target,
            token,
            deadline: now + ACTIVATION_TIMEOUT,
        });
        let _ = self.connection.flush();
    }
}

impl Drop for WaylandActivation {
    fn drop(&mut self) {
        self.pending = None;
        self.state.release_seat();
        self.xdg_activation.destroy();
        let _ = self.connection.flush();
    }
}

impl WaylandState {
    pub(super) fn activate_window(
        &mut self,
        target: WindowAddress,
        windows: &WindowTable,
        now: Instant,
    ) -> bool {
        let Some(activation) = &mut self.activation else {
            return false;
        };
        let Some(target_surface_id) = windows
            .get(target)
            .and_then(|host| host.window.as_deref())
            .and_then(wayland_surface_id)
        else {
            return false;
        };
        let connection = activation.connection.clone();
        activation.request_activation(target, target_surface_id, now, |surface_id| {
            find_live_surface(&connection, windows, surface_id)
        });
        true
    }

    pub(super) fn dispatch_activation(
        &mut self,
        windows: &WindowTable,
        now: Instant,
    ) {
        let Some(activation) = &mut self.activation else {
            return;
        };
        let connection = activation.connection.clone();
        activation.dispatch_pending(now, |target| {
            let window = windows.get(target)?.window.as_deref()?;
            wayland_surface_for_window(&connection, window)
        });
    }

    pub(super) fn activation_dispatch_deadline(
        &self,
        now: Instant,
    ) -> Option<Instant> {
        self.activation
            .as_ref()
            .and_then(|activation| activation.dispatch_deadline(now))
    }

    pub(super) fn cancel_activation(&mut self) {
        if let Some(activation) = &mut self.activation {
            activation.cancel();
        }
    }

    pub(super) fn cancel_activation_for(
        &mut self,
        target: WindowAddress,
    ) {
        if let Some(activation) = &mut self.activation {
            activation.cancel_for(target);
        }
    }
}

fn find_live_surface(
    connection: &Connection,
    windows: &WindowTable,
    surface_id: usize,
) -> Option<wl_surface::WlSurface> {
    let window = windows
        .windows
        .values()
        .filter_map(|host| host.window.as_deref())
        .find(|window| wayland_surface_id(window) == Some(surface_id))?;
    wayland_surface_for_window(connection, window)
}

fn wayland_surface_for_window(
    connection: &Connection,
    window: &Window,
) -> Option<wl_surface::WlSurface> {
    let handle = window.window_handle().ok()?.as_raw();
    // SAFETY: `window` is borrowed from `WindowTable` for the duration of the
    // synchronous Wayland request, and `connection` wraps winit's display kept
    // alive by `WaylandRegistry`.
    unsafe { wayland_handles::surface_from_window(connection, handle) }
}

impl Dispatch<wl_seat::WlSeat, ()> for ActivationState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(current) = state.seat.as_mut().filter(|current| current.seat == *seat) else {
            return;
        };
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        else {
            return;
        };

        if caps.contains(wl_seat::Capability::Keyboard) {
            if current.keyboard.is_none() {
                current.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        } else {
            current.release_keyboard();
        }

        if caps.contains(wl_seat::Capability::Pointer) {
            if current.pointer.is_none() {
                current.pointer = Some(seat.get_pointer(qh, ()));
            }
        } else {
            current.release_pointer();
        }

        if caps.contains(wl_seat::Capability::Touch) {
            if current.touch.is_none() {
                current.touch = Some(seat.get_touch(qh, ()));
            }
        } else {
            current.release_touch();
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for ActivationState {
    fn event(
        state: &mut Self,
        keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(seat) = state
            .seat
            .as_mut()
            .filter(|seat| seat.keyboard.as_ref() == Some(keyboard))
        else {
            return;
        };
        match event {
            wl_keyboard::Event::Enter {
                serial, surface, ..
            } => {
                let surface_id = surface.id().as_ptr() as usize;
                seat.keyboard_surface = Some(surface_id);
                state.record_focus(surface_id, serial);
            }
            wl_keyboard::Event::Leave { .. } => {
                seat.keyboard_surface = None;
            }
            wl_keyboard::Event::Key { serial, .. } => {
                if let Some(surface_id) = seat.keyboard_surface {
                    state.record_input(surface_id, serial);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for ActivationState {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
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
                seat.pointer_surface = Some(surface.id().as_ptr() as usize);
            }
            wl_pointer::Event::Leave { .. } => {
                seat.pointer_surface = None;
            }
            wl_pointer::Event::Button { serial, .. } => {
                if let Some(surface_id) = seat.pointer_surface {
                    state.record_input(surface_id, serial);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for ActivationState {
    fn event(
        state: &mut Self,
        touch: &wl_touch::WlTouch,
        event: wl_touch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(seat) = state
            .seat
            .as_mut()
            .filter(|seat| seat.touch.as_ref() == Some(touch))
        else {
            return;
        };
        match event {
            wl_touch::Event::Down {
                serial,
                surface,
                id,
                ..
            } => {
                let surface_id = surface.id().as_ptr() as usize;
                seat.touch_surfaces.insert(id, surface_id);
                state.record_input(surface_id, serial);
            }
            wl_touch::Event::Up { serial, id, .. } => {
                if let Some(surface_id) = seat.touch_surfaces.remove(&id) {
                    state.record_input(surface_id, serial);
                }
            }
            wl_touch::Event::Cancel => {
                seat.touch_surfaces.clear();
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, u64> for ActivationState {
    fn event(
        state: &mut Self,
        _: &xdg_activation_token_v1::XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        request_id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event
            && state
                .ready_token
                .as_ref()
                .is_none_or(|(id, _)| *request_id >= *id)
        {
            state.ready_token = Some((*request_id, token));
        }
    }
}

wayland_client::delegate_noop!(ActivationState: ignore xdg_activation_v1::XdgActivationV1);

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    use wayland_client::protocol::wl_compositor;
    use winit::window::WindowId;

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

    fn decode_wire_string(words: &[u32]) -> String {
        let len = words[0] as usize;
        let mut bytes = Vec::with_capacity(words.len().saturating_sub(1) * 4);
        for &word in &words[1..] {
            bytes.extend_from_slice(&word.to_ne_bytes());
        }
        bytes.truncate(len.saturating_sub(1));
        String::from_utf8(bytes).unwrap()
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

    fn drain_wire_messages(server: &mut UnixStream) -> Vec<(u32, u16, Vec<u32>)> {
        server.set_nonblocking(true).unwrap();
        let mut messages = Vec::new();
        let mut header = [0_u8; 8];
        loop {
            match server.read_exact(&mut header) {
                Ok(()) => {
                    let object_id = u32::from_ne_bytes(header[0..4].try_into().unwrap());
                    let size_opcode = u32::from_ne_bytes(header[4..8].try_into().unwrap());
                    let size = (size_opcode >> 16) as usize;
                    let opcode = (size_opcode & 0xffff) as u16;
                    let mut payload = vec![0_u8; size - 8];
                    server.set_nonblocking(false).unwrap();
                    server.read_exact(&mut payload).unwrap();
                    server.set_nonblocking(true).unwrap();
                    let words = payload
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|chunk| u32::from_ne_bytes(*chunk))
                        .collect();
                    messages.push((object_id, opcode, words));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("unexpected wire read error: {error}"),
            }
        }
        server.set_nonblocking(false).unwrap();
        messages
    }

    struct WireHarness {
        activation: WaylandActivation,
        server: UnixStream,
        source_surface: wl_surface::WlSurface,
        target_surface: wl_surface::WlSurface,
        _surface_queue: EventQueue<SurfaceState>,
    }

    struct SurfaceState;

    wayland_client::delegate_noop!(SurfaceState: ignore wl_compositor::WlCompositor);
    wayland_client::delegate_noop!(SurfaceState: ignore wl_surface::WlSurface);

    impl WireHarness {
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
                (10, "xdg_activation_v1", 1),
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

            let surface_queue = connection.new_event_queue::<SurfaceState>();
            let surface_qh = surface_queue.handle();
            let compositor: wl_compositor::WlCompositor = registry.bind(11, 1, &surface_qh, ());
            let source_surface = compositor.create_surface(&surface_qh, ());
            let target_surface = compositor.create_surface(&surface_qh, ());

            let queue = connection.new_event_queue::<ActivationState>();
            let qh = queue.handle();
            let xdg_activation: xdg_activation_v1::XdgActivationV1 = registry.bind(10, 1, &qh, ());
            let mut state = ActivationState::default();
            state.add_seat(&registry, &qh, 1, 5);
            let seat_proxy = state.seat.as_ref().unwrap().seat.clone();
            <ActivationState as Dispatch<wl_seat::WlSeat, ()>>::event(
                &mut state,
                &seat_proxy,
                wl_seat::Event::Capabilities {
                    capabilities: WEnum::Value(
                        wl_seat::Capability::Keyboard | wl_seat::Capability::Pointer,
                    ),
                },
                &(),
                &connection,
                &qh,
            );
            connection.flush().unwrap();
            let _ = drain_wire_messages(&mut server);

            Self {
                activation: WaylandActivation {
                    queue,
                    state,
                    connection,
                    xdg_activation,
                    pending: None,
                    next_request_id: 0,
                },
                server,
                source_surface,
                target_surface,
                _surface_queue: surface_queue,
            }
        }

        fn keyboard_id(&self) -> u32 {
            self.activation
                .state
                .seat
                .as_ref()
                .unwrap()
                .keyboard
                .as_ref()
                .unwrap()
                .id()
                .protocol_id()
        }

        fn pointer_id(&self) -> u32 {
            self.activation
                .state
                .seat
                .as_ref()
                .unwrap()
                .pointer
                .as_ref()
                .unwrap()
                .id()
                .protocol_id()
        }

        fn seat_id(&self) -> u32 {
            self.activation
                .state
                .seat
                .as_ref()
                .unwrap()
                .seat
                .id()
                .protocol_id()
        }

        fn activation_id(&self) -> u32 {
            self.activation.xdg_activation.id().protocol_id()
        }

        fn send_keyboard_enter(
            &mut self,
            serial: u32,
            surface: &wl_surface::WlSurface,
        ) {
            let keyboard_id = self.keyboard_id();
            // wl_keyboard.enter (opcode 1): serial, surface, keys array (empty)
            write_wire_message(
                &mut self.server,
                keyboard_id,
                1,
                &[serial, surface.id().protocol_id(), 0],
            );
        }

        fn send_keyboard_key(
            &mut self,
            serial: u32,
            key: u32,
        ) {
            let keyboard_id = self.keyboard_id();
            // wl_keyboard.key (opcode 3): serial, time, key, state (Pressed =
            // 1)
            write_wire_message(&mut self.server, keyboard_id, 3, &[serial, 0, key, 1]);
        }

        fn send_pointer_enter(
            &mut self,
            serial: u32,
            surface: &wl_surface::WlSurface,
        ) {
            let pointer_id = self.pointer_id();
            // wl_pointer.enter (opcode 0): serial, surface, surface_x,
            // surface_y
            write_wire_message(
                &mut self.server,
                pointer_id,
                0,
                &[serial, surface.id().protocol_id(), 0, 0],
            );
        }

        fn send_pointer_button(
            &mut self,
            serial: u32,
            button: u32,
        ) {
            let pointer_id = self.pointer_id();
            // wl_pointer.button (opcode 3): serial, time, button, state
            // (Pressed = 1)
            write_wire_message(&mut self.server, pointer_id, 3, &[serial, 0, button, 1]);
        }

        fn read_client_events(&mut self) {
            self.activation
                .connection
                .prepare_read()
                .unwrap()
                .read()
                .unwrap();
        }
    }

    #[test]
    fn source_selection_prefers_active_input_over_focus_and_stale_pointer_input() {
        let focus_a = ActivationSource {
            surface_id: 100,
            serial: 9,
            seq: 1,
        };
        let input_a = ActivationSource {
            surface_id: 100,
            serial: 10,
            seq: 2,
        };
        let focus_b = ActivationSource {
            surface_id: 200,
            serial: 11,
            seq: 3,
        };

        // Surface 100 has keyboard focus and newer input: use its input serial
        // first.
        let candidates =
            activation_source_candidates(Some(input_a), Some(focus_a), Some(100), None);
        assert_eq!(candidates, [Some(input_a), Some(focus_a)]);

        // Keyboard moved to surface 200 while pointer still hovers surface 100:
        // prefer surface 200's newer focus serial over surface 100's older
        // input.
        let candidates =
            activation_source_candidates(Some(input_a), Some(focus_b), Some(200), Some(100));
        assert_eq!(candidates, [Some(focus_b), Some(input_a)]);

        // Keyboard left surface 100 and later returned with a fresher focus
        // serial: prefer the new focus serial over the older input serial.
        let focus_a_returned = ActivationSource {
            surface_id: 100,
            serial: 12,
            seq: 4,
        };
        let candidates =
            activation_source_candidates(Some(input_a), Some(focus_a_returned), Some(100), None);
        assert_eq!(candidates, [Some(focus_a_returned), Some(input_a)]);
    }

    #[test]
    fn wire_activation_transfers_focus_with_source_surface_and_key_serial() {
        let mut h = WireHarness::new();
        let source = h.source_surface.clone();
        let target = h.target_surface.clone();
        let source_key = source.id().as_ptr() as usize;
        let target_key = target.id().as_ptr() as usize;
        let target_address = WindowAddress {
            id: WindowId::dummy(),
            generation: 2,
        };

        h.send_keyboard_enter(41, &source);
        h.send_keyboard_key(42, 28);
        h.read_client_events();

        let now = Instant::now();
        h.activation
            .request_activation(target_address, target_key, now, |id| {
                (id == source_key).then(|| source.clone())
            });
        assert!(h.activation.dispatch_deadline(now).is_some());

        let messages = drain_wire_messages(&mut h.server);
        let activation_id = h.activation_id();
        let token_id = messages
            .iter()
            .find_map(|(id, opcode, words)| {
                (*id == activation_id && *opcode == 1).then(|| words[0])
            })
            .expect("client should send get_activation_token");

        // xdg_activation_token_v1 requests:
        // 0 = set_serial(serial, seat), 1 = set_app_id(app_id),
        // 2 = set_surface(surface), 3 = commit
        assert!(messages.iter().any(|(id, opcode, words)| {
            *id == token_id && *opcode == 0 && words.as_slice() == [42, h.seat_id()]
        }));
        assert!(messages.iter().any(|(id, opcode, words)| {
            *id == token_id
                && *opcode == 1
                && decode_wire_string(words) == crate::window_host::DESKTOP_APP_ID
        }));
        assert!(messages.iter().any(|(id, opcode, words)| {
            *id == token_id && *opcode == 2 && words.as_slice() == [source.id().protocol_id()]
        }));
        assert!(
            messages
                .iter()
                .any(|(id, opcode, _)| *id == token_id && *opcode == 3)
        );

        // Compositor replies with xdg_activation_token_v1.done(token) (opcode
        // 0).
        let mut done_words = Vec::new();
        push_wire_string(&mut done_words, "test-activation-token");
        write_wire_message(&mut h.server, token_id, 0, &done_words);
        h.read_client_events();

        h.activation
            .dispatch_pending(now + Duration::from_millis(1), |address| {
                (address == target_address).then(|| target.clone())
            });
        assert!(h.activation.dispatch_deadline(now).is_none());

        let messages = drain_wire_messages(&mut h.server);
        // xdg_activation_token_v1.destroy (opcode 4)
        assert!(
            messages
                .iter()
                .any(|(id, opcode, _)| *id == token_id && *opcode == 4)
        );
        // xdg_activation_v1.activate (opcode 2): token, target surface
        let activate = messages
            .iter()
            .find(|(id, opcode, _)| *id == activation_id && *opcode == 2)
            .expect("client should send xdg_activation_v1.activate");
        let token_str = decode_wire_string(&activate.2[..activate.2.len() - 1]);
        assert_eq!(token_str, "test-activation-token");
        assert_eq!(*activate.2.last().unwrap(), target.id().protocol_id());
    }

    #[test]
    fn wire_activation_skips_target_that_already_has_keyboard_focus() {
        let mut h = WireHarness::new();
        let target = h.target_surface.clone();
        let target_key = target.id().as_ptr() as usize;
        let target_address = WindowAddress {
            id: WindowId::dummy(),
            generation: 1,
        };

        h.send_keyboard_enter(7, &target);
        h.read_client_events();

        let now = Instant::now();
        h.activation
            .request_activation(target_address, target_key, now, |_| Some(target.clone()));
        assert!(h.activation.dispatch_deadline(now).is_none());
        assert!(drain_wire_messages(&mut h.server).is_empty());
    }

    #[test]
    fn wire_activation_timeout_destroys_pending_token_even_with_late_done() {
        let mut h = WireHarness::new();
        let source = h.source_surface.clone();
        let target = h.target_surface.clone();
        let target_key = target.id().as_ptr() as usize;
        let target_address = WindowAddress {
            id: WindowId::dummy(),
            generation: 2,
        };

        let now = Instant::now();
        h.activation
            .request_activation(target_address, target_key, now, |_| Some(source.clone()));
        let messages = drain_wire_messages(&mut h.server);
        let activation_id = h.activation_id();
        let token_id = messages
            .iter()
            .find_map(|(id, opcode, words)| {
                (*id == activation_id && *opcode == 1).then(|| words[0])
            })
            .expect("client should request a token");

        // Even if the compositor's `done` event is queued when dispatch
        // resumes after the deadline, reject the expired activation.
        let mut done_words = Vec::new();
        push_wire_string(&mut done_words, "late-token");
        write_wire_message(&mut h.server, token_id, 0, &done_words);
        h.read_client_events();

        h.activation
            .dispatch_pending(now + ACTIVATION_TIMEOUT, |_| Some(target.clone()));
        assert!(
            h.activation
                .dispatch_deadline(now + ACTIVATION_TIMEOUT)
                .is_none()
        );

        let messages = drain_wire_messages(&mut h.server);
        assert!(
            messages
                .iter()
                .any(|(id, opcode, _)| *id == token_id && *opcode == 4)
        );
        assert!(
            !messages
                .iter()
                .any(|(id, opcode, _)| *id == activation_id && *opcode == 2)
        );
    }

    #[test]
    fn wire_activation_uses_pointer_button_serial() {
        let mut h = WireHarness::new();
        let source = h.source_surface.clone();
        let target = h.target_surface.clone();
        let source_key = source.id().as_ptr() as usize;
        let target_key = target.id().as_ptr() as usize;
        let target_address = WindowAddress {
            id: WindowId::dummy(),
            generation: 2,
        };

        h.send_pointer_enter(50, &source);
        h.send_pointer_button(51, 0x110);
        h.read_client_events();

        let now = Instant::now();
        h.activation
            .request_activation(target_address, target_key, now, |id| {
                (id == source_key).then(|| source.clone())
            });

        let messages = drain_wire_messages(&mut h.server);
        let activation_id = h.activation_id();
        let token_id = messages
            .iter()
            .find_map(|(id, opcode, words)| {
                (*id == activation_id && *opcode == 1).then(|| words[0])
            })
            .expect("client should request a token");
        assert!(messages.iter().any(|(id, opcode, words)| {
            *id == token_id && *opcode == 0 && words.as_slice() == [51, h.seat_id()]
        }));
        assert!(messages.iter().any(|(id, opcode, words)| {
            *id == token_id && *opcode == 2 && words.as_slice() == [source.id().protocol_id()]
        }));
    }

    #[test]
    fn wire_activation_superseding_request_replaces_old_token() {
        let mut h = WireHarness::new();
        let source = h.source_surface.clone();
        let target = h.target_surface.clone();
        let source_key = source.id().as_ptr() as usize;
        let target_key = target.id().as_ptr() as usize;
        let first_address = WindowAddress {
            id: WindowId::dummy(),
            generation: 2,
        };
        let second_address = WindowAddress {
            id: WindowId::dummy(),
            generation: 3,
        };

        let now = Instant::now();
        h.activation
            .request_activation(first_address, target_key, now, |id| {
                (id == source_key).then(|| source.clone())
            });
        let first_messages = drain_wire_messages(&mut h.server);
        let activation_id = h.activation_id();
        let first_token = first_messages
            .iter()
            .find_map(|(id, opcode, words)| {
                (*id == activation_id && *opcode == 1).then(|| words[0])
            })
            .unwrap();

        h.activation
            .request_activation(second_address, target_key, now, |id| {
                (id == source_key).then(|| source.clone())
            });
        let second_messages = drain_wire_messages(&mut h.server);
        // Old token is destroyed before creating the new token.
        assert!(
            second_messages
                .iter()
                .any(|(id, opcode, _)| *id == first_token && *opcode == 4)
        );
        let second_token = second_messages
            .iter()
            .find_map(|(id, opcode, words)| {
                (*id == activation_id && *opcode == 1).then(|| words[0])
            })
            .unwrap();

        let mut done_words = Vec::new();
        push_wire_string(&mut done_words, "second-token");
        write_wire_message(&mut h.server, second_token, 0, &done_words);
        h.read_client_events();

        h.activation
            .dispatch_pending(now + Duration::from_millis(1), |address| {
                (address == second_address).then(|| target.clone())
            });
        let messages = drain_wire_messages(&mut h.server);
        let activate = messages
            .iter()
            .find(|(id, opcode, _)| *id == activation_id && *opcode == 2)
            .expect("client should activate the second target");
        let token_str = decode_wire_string(&activate.2[..activate.2.len() - 1]);
        assert_eq!(token_str, "second-token");
    }

    #[test]
    fn wire_activation_ignores_closed_target_and_removed_seat() {
        let mut h = WireHarness::new();
        let source = h.source_surface.clone();
        let target = h.target_surface.clone();
        let source_key = source.id().as_ptr() as usize;
        let target_key = target.id().as_ptr() as usize;
        let target_address = WindowAddress {
            id: WindowId::dummy(),
            generation: 2,
        };

        h.send_keyboard_enter(60, &source);
        h.send_keyboard_key(61, 28);
        h.read_client_events();
        h.activation.dispatch_events();
        h.activation.remove_seat(1);
        assert!(!h.activation.has_seat());
        let _ = drain_wire_messages(&mut h.server);

        // After seat removal, requesting activation still commits a bare token
        // without referencing the removed seat.
        let now = Instant::now();
        h.activation
            .request_activation(target_address, target_key, now, |id| {
                (id == source_key).then(|| source.clone())
            });
        let messages = drain_wire_messages(&mut h.server);
        let activation_id = h.activation_id();
        let token_id = messages
            .iter()
            .find_map(|(id, opcode, words)| {
                (*id == activation_id && *opcode == 1).then(|| words[0])
            })
            .expect("client should still request a bare token");
        assert!(
            !messages
                .iter()
                .any(|(id, opcode, _)| *id == token_id && (*opcode == 0 || *opcode == 2))
        );

        // If the target window closed before `done`, destroy the token without
        // sending `activate`.
        let mut done_words = Vec::new();
        push_wire_string(&mut done_words, "closed-target-token");
        write_wire_message(&mut h.server, token_id, 0, &done_words);
        h.read_client_events();
        h.activation
            .dispatch_pending(now + Duration::from_millis(1), |_| None);

        let messages = drain_wire_messages(&mut h.server);
        assert!(
            messages
                .iter()
                .any(|(id, opcode, _)| *id == token_id && *opcode == 4)
        );
        assert!(
            !messages
                .iter()
                .any(|(id, opcode, _)| *id == activation_id && *opcode == 2)
        );
    }
}
