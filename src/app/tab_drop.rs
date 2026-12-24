use winit::dpi::PhysicalPosition;
#[cfg(any(windows, target_os = "linux", test))]
use winit::dpi::PhysicalSize;
use winit::window::WindowId;

use super::AppHost;
use super::WindowAddress;
#[cfg(target_os = "linux")]
use super::linux_window::x11_window_id;
use super::tab_move::MoveDestination;
use super::tab_preview::DropTarget;
use crate::window_host::TabId;
use crate::window_host::WindowHost;
use crate::window_host::tab_drop_before;
use crate::window_host::tab_drop_in_bar;

#[cfg(target_os = "macos")]
type ScreenPosition = objc2_foundation::NSPoint;
#[cfg(not(target_os = "macos"))]
type ScreenPosition = PhysicalPosition<i32>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum WindowPosition {
    Physical(PhysicalPosition<i32>),
    #[cfg(target_os = "macos")]
    AppKit(ScreenPosition),
}

impl AppHost {
    pub(super) fn drop_tab(
        &mut self,
        source: WindowAddress,
        tab: TabId,
        position: (f64, f64),
    ) {
        let Some(host) = self.window_table.get(source) else {
            return;
        };
        let Some(screen) = screen_position(host, position) else {
            // Wayland can detach only through a compositor-confirmed drop.
            return;
        };
        let target = self.tab_bar_at(source.id, screen);
        #[cfg(target_os = "macos")]
        let position = WindowPosition::AppKit(screen);
        #[cfg(not(target_os = "macos"))]
        let position = WindowPosition::Physical(screen);
        self.complete_tab_drop(source, tab, target, Some(position));
    }

    pub(super) fn tab_bar_at(
        &mut self,
        source: WindowId,
        point: ScreenPosition,
    ) -> Option<DropTarget> {
        let bar_at =
            |id, host: &WindowHost| bar_position(host, point).map(|position| (id, position));
        // Avoid a server hit test while the pointer is away from all our bars.
        if !self
            .window_table
            .windows
            .values()
            .any(|host| bar_position(host, point).is_some())
        {
            return None;
        }
        #[cfg(target_os = "linux")]
        if let Some(top) = self.x11_window_at(source, point) {
            return top.and_then(|id| bar_at(id, &self.window_table.windows[&id]));
        }
        #[cfg(windows)]
        if let Some(top) = windows_window_at(&self.window_table.windows, point) {
            return top.and_then(|id| bar_at(id, &self.window_table.windows[&id]));
        }
        #[cfg(target_os = "macos")]
        {
            let _ = source;
            let top = macos_window_at(&self.window_table.windows, point)?;
            bar_at(top, &self.window_table.windows[&top])
        }

        // Some backends provide window positions without a native hit test.
        #[cfg(not(target_os = "macos"))]
        {
            let _ = source;
            self.window_table
                .windows
                .iter()
                .filter_map(|(&id, host)| {
                    let window = host.window.as_ref()?;
                    if window.is_minimized() == Some(true) || window.is_visible() == Some(false) {
                        return None;
                    }
                    let origin = window.inner_position().ok()?;
                    let size = window.inner_size();
                    let x = f64::from(point.x) - f64::from(origin.x);
                    let y = f64::from(point.y) - f64::from(origin.y);
                    ((0.0..f64::from(size.width)).contains(&x)
                        && (0.0..f64::from(size.height)).contains(&y))
                    .then_some((id, host))
                })
                .max_by_key(|(id, host)| {
                    (
                        self.window_table.last_focused == Some(*id),
                        host.render.event_proxy.address.generation,
                    )
                })
                .and_then(|(id, host)| bar_at(id, host))
        }
    }

    pub(super) fn overlapping_tab_bar(
        &mut self,
        source: WindowId,
        local: (f64, f64),
    ) -> Option<DropTarget> {
        let host = self.window_table.by_id(source)?;
        let drag = host.render.input_state.lock().tab_drag?;
        if !tab_drop_in_bar(host, local) {
            return None;
        }
        let point = screen_position(host, local)?;
        if !self
            .window_table
            .windows
            .iter()
            .any(|(&id, host)| id != source && bar_position(host, point).is_some())
        {
            return None;
        }
        self.ensure_desktop_tab_drag(host.render.event_proxy.address, drag.tab_id);
        self.tab_bar_at(source, point)
            .filter(|(id, _)| *id != source)
    }

    pub(super) fn complete_tab_drop(
        &mut self,
        source: WindowAddress,
        id: TabId,
        target: Option<DropTarget>,
        position: Option<WindowPosition>,
    ) {
        let destination = match target.and_then(|(id, position)| {
            let host = self.window_table.by_id_mut(id)?;
            tab_drop_in_bar(host, position).then_some((host, position.0))
        }) {
            Some((host, x)) => {
                let window = host.render.event_proxy.address;
                let before = tab_drop_before(host, id, x);
                if window == source {
                    host.reorder_dropped_tab(id, before);
                    return;
                }
                MoveDestination::Existing { window, before }
            }
            None => MoveDestination::NewWindow(position),
        };
        self.begin_tab_move(source, id, destination);
    }
}

pub(super) fn position_transfer_window(
    window: &winit::window::Window,
    position: Option<WindowPosition>,
) {
    match position {
        Some(WindowPosition::Physical(point)) => {
            #[cfg(windows)]
            position_windows_window(window, point);
            #[cfg(target_os = "linux")]
            position_x11_window(window, point);
            #[cfg(not(any(windows, target_os = "linux")))]
            window.set_outer_position(point);
        }
        #[cfg(target_os = "macos")]
        Some(WindowPosition::AppKit(point)) => position_macos_window(window, point),
        None => {}
    }
}

#[cfg(target_os = "macos")]
fn macos_view(window: &winit::window::Window) -> Option<&objc2_app_kit::NSView> {
    use winit::raw_window_handle::HasWindowHandle;
    use winit::raw_window_handle::RawWindowHandle;
    let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    // The live winit window owns this view. The result borrows that window
    // and is used only on the AppKit thread.
    Some(unsafe { handle.ns_view.cast::<objc2_app_kit::NSView>().as_ref() })
}

#[cfg(target_os = "macos")]
fn position_macos_window(
    window: &winit::window::Window,
    point: ScreenPosition,
) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSScreen;
    use objc2_foundation::NSMouseInRect;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(window) = macos_view(window).and_then(|view| view.window()) else {
        return;
    };
    let screens = NSScreen::screens(mtm);
    let point = screens
        .iter()
        .find(|screen| NSMouseInRect(point, screen.frame(), false))
        .map_or(point, |screen| {
            macos_window_top_left(point, screen.visibleFrame(), window.frame().size)
        });
    window.setFrameTopLeftPoint(point);
}

#[cfg(target_os = "macos")]
fn macos_window_top_left(
    point: ScreenPosition,
    visible: objc2_foundation::NSRect,
    size: objc2_foundation::NSSize,
) -> ScreenPosition {
    let left = visible.origin.x;
    let top = visible.origin.y + visible.size.height;
    ScreenPosition::new(
        point
            .x
            .clamp(left, left + (visible.size.width - size.width).max(0.0)),
        point
            .y
            .clamp(top - (visible.size.height - size.height).max(0.0), top),
    )
}

#[cfg(windows)]
fn position_windows_window(
    window: &winit::window::Window,
    point: PhysicalPosition<i32>,
) {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::GetMonitorInfoW;
    use windows_sys::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST;
    use windows_sys::Win32::Graphics::Gdi::MONITORINFO;
    use windows_sys::Win32::Graphics::Gdi::MonitorFromPoint;

    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // The monitor is selected using the drop point in virtual screen
    // coordinates.
    let monitor = unsafe {
        MonitorFromPoint(
            POINT {
                x: point.x,
                y: point.y,
            },
            MONITOR_DEFAULTTONEAREST,
        )
    };
    if monitor.is_null() || unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        window.set_outer_position(point);
        return;
    }
    let work = info.rcWork;
    let top_left = PhysicalPosition::new(work.left, work.top);
    let bottom_right = PhysicalPosition::new(work.right, work.bottom);
    let place = |size| {
        window.set_outer_position(clamp_window_top_left(point, top_left, bottom_right, size))
    };
    let scale = window.scale_factor();
    place(window.outer_size());
    // Crossing to a monitor with a different DPI can resize the outer frame.
    if window.scale_factor() != scale {
        place(window.outer_size());
    }
}

#[cfg(target_os = "linux")]
fn position_x11_window(
    window: &winit::window::Window,
    point: PhysicalPosition<i32>,
) {
    if x11_window_id(window).is_some() {
        let monitors = window
            .available_monitors()
            .map(|monitor| (monitor.position(), monitor.size()));
        window.set_outer_position(x11_window_top_left(point, window.outer_size(), monitors));
    }
}

#[cfg(target_os = "linux")]
fn x11_window_top_left(
    point: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    monitors: impl Iterator<Item = (PhysicalPosition<i32>, PhysicalSize<u32>)>,
) -> PhysicalPosition<i32> {
    monitors
        .filter(|(_, size)| size.width != 0 && size.height != 0)
        .map(|(origin, size)| {
            let end = PhysicalPosition::new(
                origin.x.saturating_add_unsigned(size.width),
                origin.y.saturating_add_unsigned(size.height),
            );
            let last_x = end.x.saturating_sub(1).max(origin.x);
            let last_y = end.y.saturating_sub(1).max(origin.y);
            let dx = point.x.abs_diff(point.x.clamp(origin.x, last_x));
            let dy = point.y.abs_diff(point.y.clamp(origin.y, last_y));
            (u64::from(dx) + u64::from(dy), origin, end)
        })
        .min_by_key(|(distance, _, _)| *distance)
        .map_or(point, |(_, origin, end)| {
            clamp_window_top_left(point, origin, end, size)
        })
}

#[cfg(any(windows, target_os = "linux", test))]
fn clamp_window_top_left(
    point: PhysicalPosition<i32>,
    top_left: PhysicalPosition<i32>,
    bottom_right: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
) -> PhysicalPosition<i32> {
    let max_x = bottom_right
        .x
        .saturating_sub_unsigned(size.width)
        .max(top_left.x);
    let max_y = bottom_right
        .y
        .saturating_sub_unsigned(size.height)
        .max(top_left.y);
    PhysicalPosition::new(
        point.x.clamp(top_left.x, max_x),
        point.y.clamp(top_left.y, max_y),
    )
}

#[cfg(test)]
#[test]
fn windows_tab_detachment_keeps_the_window_in_the_drop_monitors_work_area() {
    let top_left = PhysicalPosition::new(-1600, -40);
    let bottom_right = PhysicalPosition::new(0, 820);
    let place = |x, y, width, height| {
        clamp_window_top_left(
            PhysicalPosition::new(x, y),
            top_left,
            bottom_right,
            PhysicalSize::new(width, height),
        )
    };
    assert_eq!(place(-100, 810, 600, 400), PhysicalPosition::new(-600, 420));
    assert_eq!(place(-1200, 60, 600, 400), PhysicalPosition::new(-1200, 60));
    assert_eq!(place(-1300, 20, 1700, 1000), top_left);
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn x11_tab_detachment_uses_the_drop_monitor_before_clamping() {
    let monitors = [
        (PhysicalPosition::new(0, 0), PhysicalSize::new(1920, 1080)),
        (
            PhysicalPosition::new(-1600, -120),
            PhysicalSize::new(1600, 900),
        ),
    ];
    let place = |x, y, width, height| {
        x11_window_top_left(
            PhysicalPosition::new(x, y),
            PhysicalSize::new(width, height),
            monitors.into_iter(),
        )
    };
    assert_eq!(place(-10, 770, 800, 480), PhysicalPosition::new(-800, 300));
    assert_eq!(place(0, 770, 800, 480), PhysicalPosition::new(0, 600));
    assert_eq!(
        place(1900, 1070, 800, 480),
        PhysicalPosition::new(1120, 600)
    );
    assert_eq!(place(-400, 810, 800, 480), PhysicalPosition::new(-800, 300));
    assert_eq!(place(-300, 760, 1800, 960), monitors[1].0);
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use objc2_foundation::NSPoint;
    use objc2_foundation::NSRect;
    use objc2_foundation::NSSize;

    use super::macos_window_top_left;

    #[test]
    fn macos_window_placement_uses_global_points_in_the_drop_screen() {
        let window = NSSize::new(600.0, 400.0);
        let left = NSRect::new(NSPoint::new(-1600.0, 50.0), NSSize::new(1600.0, 900.0));
        let above = NSRect::new(NSPoint::new(320.0, 1080.0), NSSize::new(1280.0, 700.0));
        let point = NSPoint::new(-1280.5, 882.25);
        assert_eq!(macos_window_top_left(point, left, window), point);
        assert_eq!(
            macos_window_top_left(NSPoint::new(-100.0, 200.0), left, window),
            NSPoint::new(-600.0, 450.0),
        );
        assert_eq!(
            macos_window_top_left(NSPoint::new(500.0, 1790.0), above, window),
            NSPoint::new(500.0, 1780.0),
        );
        assert_eq!(
            macos_window_top_left(
                NSPoint::new(500.0, 1300.0),
                above,
                NSSize::new(1400.0, 900.0)
            ),
            NSPoint::new(320.0, 1780.0),
        );
    }
}

#[cfg(target_os = "macos")]
fn macos_window_at(
    windows: &std::collections::HashMap<WindowId, WindowHost>,
    point: ScreenPosition,
) -> Option<WindowId> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSWindow;
    let mtm = MainThreadMarker::new()?;
    // Zero asks AppKit to include windows from other apps in the hit test.
    let target = NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(point, 0, mtm);
    windows.iter().find_map(|(&id, host)| {
        let ns_window = macos_view(host.window.as_ref()?)?.window()?;
        (ns_window.windowNumber() == target).then_some(id)
    })
}

fn bar_position(
    host: &WindowHost,
    point: ScreenPosition,
) -> Option<(f64, f64)> {
    #[cfg(target_os = "macos")]
    let local = {
        let window = host.window.as_ref()?;
        let view = macos_view(window)?;
        let ns_window = view.window()?;
        let in_window = ns_window.convertPointFromScreen(point);
        let local = view.convertPoint_fromView(in_window, None);
        let bounds = view.bounds();
        let x = local.x - bounds.origin.x;
        let y = local.y - bounds.origin.y;
        let y = if view.isFlipped() {
            y
        } else {
            bounds.size.height - y
        };
        let scale = window.scale_factor();
        (x * scale, y * scale)
    };
    #[cfg(not(target_os = "macos"))]
    let local = {
        let origin = host.window.as_ref()?.inner_position().ok()?;
        (
            f64::from(point.x) - f64::from(origin.x),
            f64::from(point.y) - f64::from(origin.y),
        )
    };
    tab_drop_in_bar(host, local).then_some(local)
}

pub(super) fn screen_position(
    host: &WindowHost,
    position: (f64, f64),
) -> Option<ScreenPosition> {
    #[cfg(target_os = "macos")]
    {
        let window = host.window.as_ref()?;
        let view = macos_view(window)?;
        let ns_window = view.window()?;
        let bounds = view.bounds();
        let scale = window.scale_factor();
        let (x, y) = (position.0 / scale, position.1 / scale);
        let y = if view.isFlipped() {
            y
        } else {
            bounds.size.height - y
        };
        let local = ScreenPosition::new(bounds.origin.x + x, bounds.origin.y + y);
        Some(ns_window.convertPointToScreen(view.convertPoint_toView(local, None)))
    }
    #[cfg(not(target_os = "macos"))]
    physical_screen_position(host, position)
}

#[cfg(not(target_os = "macos"))]
fn physical_screen_position(
    host: &WindowHost,
    position: (f64, f64),
) -> Option<PhysicalPosition<i32>> {
    let origin = host.window.as_ref()?.inner_position().ok()?;
    Some(PhysicalPosition::new(
        origin.x.saturating_add(position.0.round() as i32),
        origin.y.saturating_add(position.1.round() as i32),
    ))
}

#[cfg(target_os = "linux")]
pub(super) struct X11DropConnection {
    connection: x11rb::rust_connection::RustConnection,
    source_root: std::cell::Cell<Option<(WindowAddress, u32)>>,
}

#[cfg(target_os = "linux")]
impl X11DropConnection {
    fn connect() -> Option<Self> {
        let (connection, _) = x11rb::connect(None).ok()?;
        Some(Self {
            connection,
            source_root: std::cell::Cell::new(None),
        })
    }

    fn root(
        &self,
        address: WindowAddress,
        source: u32,
    ) -> Option<u32> {
        use x11rb::protocol::xproto::ConnectionExt;
        if let Some((cached, root)) = self.source_root.get()
            && cached == address
        {
            return Some(root);
        }
        let root = self
            .connection
            .get_geometry(source)
            .ok()?
            .reply()
            .ok()?
            .root;
        self.source_root.set(Some((address, root)));
        Some(root)
    }

    fn window_at(
        &self,
        windows: &std::collections::HashMap<WindowId, WindowHost>,
        root: u32,
        x: i16,
        y: i16,
    ) -> Option<Option<WindowId>> {
        use x11rb::protocol::xproto::ConnectionExt;
        let mut child = root;
        while child != x11rb::NONE {
            if let Some((&id, _)) = windows
                .iter()
                .find(|(_, host)| host.window.as_deref().and_then(x11_window_id) == Some(child))
            {
                return Some(Some(id));
            }
            child = self
                .connection
                .translate_coordinates(root, child, x, y)
                .ok()?
                .reply()
                .ok()?
                .child;
        }
        Some(None)
    }
}

#[cfg(target_os = "linux")]
impl AppHost {
    fn x11_window_at(
        &mut self,
        source: WindowId,
        point: PhysicalPosition<i32>,
    ) -> Option<Option<WindowId>> {
        let host = self.window_table.by_id(source)?;
        let source = x11_window_id(host.window.as_deref()?)?;
        let address = host.render.event_proxy.address;
        let x = i16::try_from(point.x).ok()?;
        let y = i16::try_from(point.y).ok()?;
        if self.x11.drop_connection.is_none() {
            if self
                .x11
                .drop_retry_at
                .is_some_and(|at| std::time::Instant::now() < at)
            {
                return None;
            }
            self.x11.drop_connection = X11DropConnection::connect();
        }
        let hit = self.x11.drop_connection.as_ref().and_then(|connection| {
            let root = connection.root(address, source)?;
            connection.window_at(&self.window_table.windows, root, x, y)
        });
        if hit.is_none() {
            // Give the server time to recover without reconnecting for every
            // pointer movement.
            self.x11.drop_connection = None;
            self.x11.drop_retry_at =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(250));
        } else {
            self.x11.drop_retry_at = None;
        }
        hit
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn headless_drop_hit_tests_do_not_initialize_the_x11_connection() {
    let (host, _events) = crate::window_host::headless_host();
    let source = host.render.event_proxy.address;
    let mut app = AppHost::new(
        host.render.event_proxy.event_sender(),
        None,
        None,
        std::time::Instant::now(),
    );
    app.window_table.windows.insert(source.id, host);
    assert_eq!(
        app.x11_window_at(source.id, PhysicalPosition::new(0, 0)),
        None
    );
    assert!(app.x11.drop_connection.is_none());
    assert!(app.x11.drop_retry_at.is_none());
}

#[cfg(windows)]
fn windows_window_at(
    windows: &std::collections::HashMap<WindowId, WindowHost>,
    point: PhysicalPosition<i32>,
) -> Option<Option<WindowId>> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GA_ROOT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetAncestor;
    use windows_sys::Win32::UI::WindowsAndMessaging::WindowFromPoint;
    use winit::raw_window_handle::HasWindowHandle;
    use winit::raw_window_handle::RawWindowHandle;

    // These queries use an ordinary screen position and tolerate a null HWND.
    let target = unsafe {
        WindowFromPoint(POINT {
            x: point.x,
            y: point.y,
        })
    };
    let target = if target.is_null() {
        target
    } else {
        unsafe { GetAncestor(target, GA_ROOT) }
    };
    Some(windows.iter().find_map(|(&id, host)| {
        let RawWindowHandle::Win32(handle) = host.window.as_ref()?.window_handle().ok()?.as_raw()
        else {
            return None;
        };
        (handle.hwnd.get() == target as isize).then_some(id)
    }))
}
