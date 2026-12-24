#[cfg(target_os = "linux")]
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

use font41::FontSystem;
use renderer_sw41::DragPreviewImage;
use renderer_sw41::DragPreviewImages;
use renderer_sw41::drag_preview;
#[cfg(target_os = "linux")]
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::window::CustomCursor;
use winit::window::WindowId;

#[cfg(target_os = "linux")]
use super::CapturedWindowEvent;
use super::WindowAddress;
use super::WindowTable;
#[cfg(target_os = "linux")]
use super::X11State;
use super::tab_drop::resolve_drop_slot;
use crate::window_host::TabId;

#[derive(Default)]
pub(super) struct TabDragState {
    drag_preview_fonts: Option<FontSystem>,
    pub(super) desktop_tab_drag: Option<DesktopTabDrag>,
    pub(super) drop_slot_window: Option<WindowAddress>,
    #[cfg(target_os = "linux")]
    x11_tab_motion: X11TabMotion,
}

pub(super) type DropTarget = (WindowId, (f64, f64));

#[cfg(target_os = "linux")]
const X11_TAB_MOTION_INTERVAL: Duration = Duration::from_millis(16);

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct X11TabMotion {
    pending: Option<PendingX11TabMotion>,
}

#[cfg(target_os = "linux")]
struct PendingX11TabMotion {
    source: WindowAddress,
    tab: TabId,
    event: CapturedWindowEvent,
    deadline: Instant,
}

#[cfg(target_os = "linux")]
impl X11TabMotion {
    fn record(
        &mut self,
        source: WindowAddress,
        tab: TabId,
        event: CapturedWindowEvent,
        now: Instant,
    ) {
        if let Some(pending) = &mut self.pending
            && pending.source == source
            && pending.tab == tab
        {
            pending.event = event;
        } else {
            self.pending = Some(PendingX11TabMotion {
                source,
                tab,
                event,
                deadline: now + X11_TAB_MOTION_INTERVAL,
            });
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|pending| pending.deadline)
    }

    fn take_due(
        &mut self,
        now: Instant,
    ) -> Option<PendingX11TabMotion> {
        self.pending.take_if(|pending| now >= pending.deadline)
    }

    fn take_for_window(
        &mut self,
        id: WindowId,
    ) -> Option<PendingX11TabMotion> {
        self.pending.take_if(|pending| pending.source.id == id)
    }
}

#[cfg(target_os = "linux")]
impl TabDragState {
    pub(super) fn coalesce_x11_tab_motion(
        &mut self,
        windows: &WindowTable,
        id: WindowId,
        event: CapturedWindowEvent,
    ) -> Option<CapturedWindowEvent> {
        if matches!(event.event, WindowEvent::CursorMoved { .. })
            && let Some(host) = windows.by_id(id)
            && let Some(drag) = host.active_tab_drag()
            && host
                .window
                .as_deref()
                .and_then(super::linux_window::x11_window_id)
                .is_some()
        {
            // Overlap detection and the desktop preview can query the X server.
            self.x11_tab_motion
                .record(host.address(), drag.tab_id, event, Instant::now());
            return None;
        }
        Some(event)
    }

    pub(super) fn take_x11_tab_motion_before_event(
        &mut self,
        windows: &WindowTable,
        id: WindowId,
        event: &WindowEvent,
    ) -> Option<(WindowId, CapturedWindowEvent)> {
        if matches!(event, WindowEvent::RedrawRequested | WindowEvent::Destroyed) {
            return None;
        }
        // Release needs the latest coordinates before its own hit test.
        live_tab_motion(windows, self.x11_tab_motion.take_for_window(id)?)
    }

    pub(super) fn x11_tab_motion_deadline(&self) -> Option<Instant> {
        self.x11_tab_motion.deadline()
    }

    pub(super) fn take_due_x11_tab_motion(
        &mut self,
        windows: &WindowTable,
        now: Instant,
    ) -> Option<(WindowId, CapturedWindowEvent)> {
        live_tab_motion(windows, self.x11_tab_motion.take_due(now)?)
    }
}

#[cfg(target_os = "linux")]
fn live_tab_motion(
    windows: &WindowTable,
    pending: PendingX11TabMotion,
) -> Option<(WindowId, CapturedWindowEvent)> {
    let drag = windows.get(pending.source)?.active_tab_drag()?;
    (drag.tab_id == pending.tab).then_some((pending.source.id, pending.event))
}

pub(super) struct DesktopTabDrag {
    pub(super) source: WindowAddress,
    tab: TabId,
    cursors: Option<DesktopTabDragCursors>,
}

struct DesktopTabDragCursors {
    tab_cursor: CustomCursor,
    window_cursor: CustomCursor,
    showing_window: Option<bool>,
}

impl TabDragState {
    pub(super) fn ensure_desktop_tab_drag(
        &mut self,
        source: WindowAddress,
        tab: TabId,
    ) {
        if self
            .desktop_tab_drag
            .as_ref()
            .is_none_or(|drag| drag.source != source || drag.tab != tab)
        {
            self.desktop_tab_drag = Some(DesktopTabDrag {
                source,
                tab,
                cursors: None,
            });
        }
    }

    pub(super) fn tab_drag_preview_images(
        &mut self,
        windows: &WindowTable,
        source: WindowAddress,
        tab: TabId,
        include_pointer: bool,
    ) -> Option<DragPreviewImages> {
        let host = windows.get(source)?;
        let endpoint = host.tab_endpoint(tab)?;
        let fonts = self
            .drag_preview_fonts
            .get_or_insert_with(|| FontSystem::new(None, 12.0, 2));
        fonts.sync_loaded_fonts();
        let incoming = endpoint.snapshot_output.lock().read().clone();
        let snapshot = crate::session::snapshot_for_tab_preview(&incoming, &endpoint.route);
        Some(drag_preview(fonts, &snapshot, include_pointer))
    }

    pub(super) fn update_desktop_tab_drag(
        &mut self,
        event_loop: &ActiveEventLoop,
        windows: &mut WindowTable,
        #[cfg(target_os = "linux")] x11: &mut X11State,
        id: WindowId,
        overlapping_bar: Option<DropTarget>,
    ) {
        let Some(host) = windows.by_id(id) else {
            return;
        };
        let Some(drag) = host.active_tab_drag() else {
            self.clear_desktop_tab_drag(windows, id);
            return;
        };
        let source = host.address();
        if drag.in_bar {
            if let Some(cursors) = self
                .desktop_tab_drag
                .as_mut()
                .filter(|current| current.source == source)
                .and_then(|current| current.cursors.as_mut())
            {
                cursors.showing_window = None;
                self.clear_tab_drop_slot(windows);
            }
            return;
        }
        // Wayland has its own drag icon and surface-local motion events.
        let Some(screen) = super::tab_drop::screen_position(host, host.mouse_pos()) else {
            return;
        };
        self.ensure_desktop_tab_drag(source, drag.tab_id);
        if self.desktop_tab_drag.as_ref().unwrap().cursors.is_none() {
            let Some(images) = self.tab_drag_preview_images(windows, source, drag.tab_id, true)
            else {
                return;
            };
            let Some(tab_cursor) = create_cursor(event_loop, images.tab) else {
                return;
            };
            let Some(window_cursor) = create_cursor(event_loop, images.window) else {
                return;
            };
            self.desktop_tab_drag.as_mut().unwrap().cursors = Some(DesktopTabDragCursors {
                tab_cursor,
                window_cursor,
                showing_window: None,
            });
        }
        let target = overlapping_bar.or_else(|| {
            windows.tab_bar_at(
                #[cfg(target_os = "linux")]
                x11,
                id,
                screen,
            )
        });
        self.update_tab_drop_slot(windows, drag.tab_id, target);
        let showing_window = target.is_none();
        let cursors = self
            .desktop_tab_drag
            .as_mut()
            .unwrap()
            .cursors
            .as_mut()
            .unwrap();
        if cursors.showing_window != Some(showing_window)
            && let Some(host) = windows.by_id_mut(id)
        {
            let cursor = if showing_window {
                &cursors.window_cursor
            } else {
                &cursors.tab_cursor
            };
            host.set_tab_drag_cursor(cursor.clone());
            cursors.showing_window = Some(showing_window);
        }
    }

    pub(super) fn clear_desktop_tab_drag(
        &mut self,
        windows: &WindowTable,
        id: WindowId,
    ) {
        #[cfg(target_os = "linux")]
        self.x11_tab_motion.take_for_window(id);
        if self
            .desktop_tab_drag
            .as_ref()
            .is_some_and(|drag| drag.source.id == id)
        {
            self.desktop_tab_drag = None;
            self.clear_tab_drop_slot(windows);
        }
    }

    pub(super) fn update_tab_drop_slot(
        &mut self,
        windows: &WindowTable,
        tab: TabId,
        target: Option<DropTarget>,
    ) -> bool {
        let preview = resolve_drop_slot(windows, tab, target);
        if preview.map(|(window, _)| window) != self.drop_slot_window {
            self.clear_tab_drop_slot(windows);
        }
        if let Some((window, slot)) = preview {
            windows.get(window).unwrap().set_tab_drop_slot(Some(slot));
            self.drop_slot_window = Some(window);
        }
        preview.is_some()
    }

    pub(super) fn clear_tab_drop_slot(
        &mut self,
        windows: &WindowTable,
    ) {
        if let Some(address) = self.drop_slot_window.take()
            && let Some(host) = windows.get(address)
        {
            host.set_tab_drop_slot(None);
        }
    }
}

fn create_cursor(
    event_loop: &ActiveEventLoop,
    image: DragPreviewImage,
) -> Option<CustomCursor> {
    let source = CustomCursor::from_rgba(image.rgba, image.width, image.height, 0, 0).ok()?;
    Some(event_loop.create_custom_cursor(source))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use winit::dpi::PhysicalPosition;
    use winit::event::DeviceId;

    use super::*;

    fn motion(x: f64) -> CapturedWindowEvent {
        CapturedWindowEvent::capture(
            WindowEvent::CursorMoved {
                device_id: DeviceId::dummy(),
                position: PhysicalPosition::new(x, 32.0),
            },
            |_| None,
        )
    }

    #[test]
    fn x11_tab_motion_keeps_latest_position_without_delaying_the_deadline() {
        let source = WindowAddress {
            id: WindowId::dummy(),
            generation: 1,
        };
        let now = Instant::now();
        let mut queue = X11TabMotion::default();
        for offset in 0_u32..10 {
            queue.record(
                source,
                TabId(1),
                motion(f64::from(offset)),
                now + Duration::from_millis(u64::from(offset)),
            );
        }
        let deadline = now + X11_TAB_MOTION_INTERVAL;
        assert_eq!(queue.deadline(), Some(deadline));
        assert!(
            queue
                .take_due(deadline - Duration::from_millis(1))
                .is_none()
        );
        let pending = queue.take_due(deadline).unwrap();
        assert!(matches!(
            pending.event.event,
            WindowEvent::CursorMoved { position, .. } if position == PhysicalPosition::new(9.0, 32.0)
        ));
        assert_eq!(queue.deadline(), None);
    }

    #[test]
    fn x11_tab_release_can_consume_pending_motion_before_its_deadline() {
        let source = WindowAddress {
            id: WindowId::dummy(),
            generation: 1,
        };
        let now = Instant::now();
        let mut queue = X11TabMotion::default();
        queue.record(source, TabId(1), motion(4.0), now);
        queue.record(source, TabId(1), motion(10.0), now);
        let pending = queue.take_for_window(source.id).unwrap();
        assert!(pending.source == source);
        assert_eq!(pending.tab, TabId(1));
        assert!(matches!(
            pending.event.event,
            WindowEvent::CursorMoved { position, .. } if position == PhysicalPosition::new(10.0, 32.0)
        ));
        assert!(queue.take_due(now + X11_TAB_MOTION_INTERVAL).is_none());
    }
}
