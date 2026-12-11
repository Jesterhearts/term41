use font41::FontSystem;
use renderer_sw41::DragPreviewImage;
use renderer_sw41::DragPreviewImages;
use renderer_sw41::drag_preview;
use winit::event_loop::ActiveEventLoop;
use winit::window::CustomCursor;
use winit::window::WindowId;

use super::AppHost;
use super::WindowAddress;
use crate::window_host::TabDropSlot;
use crate::window_host::TabId;
use crate::window_host::tab_drop_before;
use crate::window_host::tab_drop_in_bar;

pub(super) type DropTarget = (WindowId, (f64, f64));

pub(super) struct DesktopTabDrag {
    pub(super) source: WindowAddress,
    tab: TabId,
    tab_cursor: CustomCursor,
    window_cursor: CustomCursor,
    showing_window: Option<bool>,
    #[cfg(target_os = "linux")]
    pub(super) x11: Option<super::tab_drop::X11DropConnection>,
}

impl AppHost {
    pub(super) fn tab_drag_preview_images(
        &mut self,
        source: WindowAddress,
        tab: TabId,
        include_pointer: bool,
    ) -> Option<DragPreviewImages> {
        let host = self.windows.get(&source.id)?;
        let endpoint = host.input.endpoints.get(&tab)?;
        let fonts = self
            .drag_preview_fonts
            .get_or_insert_with(|| FontSystem::new(None, 12.0, 2));
        fonts.sync_loaded_fonts();
        let mut snapshots = endpoint.snapshot_output.lock();
        let incoming = snapshots.read();
        if incoming.synchronized_update_active {
            let presented = endpoint.route.presented.lock();
            let snapshot = match presented.as_ref() {
                Some(scene) => {
                    renderer41::frame_state::suspended_terminal_snapshot(&scene.snapshot, incoming)
                }
                None => renderer41::frame_state::initial_synchronized_snapshot(incoming),
            };
            return Some(drag_preview(fonts, &snapshot, include_pointer));
        }
        Some(drag_preview(fonts, incoming, include_pointer))
    }

    pub(super) fn update_desktop_tab_drag(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        overlapping_bar: Option<DropTarget>,
    ) {
        let Some(host) = self.windows.get(&id) else {
            return;
        };
        let Some(drag) = host.render.input_state.lock().tab_drag else {
            self.clear_desktop_tab_drag(id);
            return;
        };
        let source = host.render.event_proxy.address;
        if drag.in_bar {
            if let Some(current) = self
                .desktop_tab_drag
                .as_mut()
                .filter(|current| current.source == source)
            {
                current.showing_window = None;
                self.clear_tab_drop_slot();
            }
            return;
        }
        // Wayland has its own drag icon and surface-local motion events.
        let Some(screen) = super::tab_drop::screen_position(host, host.mouse.pos) else {
            return;
        };
        if self
            .desktop_tab_drag
            .as_ref()
            .is_none_or(|current| current.source != source || current.tab != drag.tab_id)
        {
            let Some(images) = self.tab_drag_preview_images(source, drag.tab_id, true) else {
                return;
            };
            let Some(tab_cursor) = create_cursor(event_loop, images.tab) else {
                return;
            };
            let Some(window_cursor) = create_cursor(event_loop, images.window) else {
                return;
            };
            self.desktop_tab_drag = Some(DesktopTabDrag {
                source,
                tab: drag.tab_id,
                tab_cursor,
                window_cursor,
                showing_window: None,
                #[cfg(target_os = "linux")]
                x11: super::tab_drop::X11DropConnection::new(&self.windows[&id]),
            });
        }
        let target = overlapping_bar.or_else(|| self.tab_bar_at(id, screen));
        self.update_tab_drop_slot(drag.tab_id, target);
        let showing_window = target.is_none();
        let current = self.desktop_tab_drag.as_mut().unwrap();
        if current.showing_window != Some(showing_window)
            && let Some(window) = &self.windows[&id].window
        {
            let cursor = if showing_window {
                &current.window_cursor
            } else {
                &current.tab_cursor
            };
            window.set_cursor(cursor.clone());
            current.showing_window = Some(showing_window);
        }
    }

    pub(super) fn clear_desktop_tab_drag(
        &mut self,
        id: WindowId,
    ) {
        if self
            .desktop_tab_drag
            .as_ref()
            .is_some_and(|drag| drag.source.id == id)
        {
            self.desktop_tab_drag = None;
            self.clear_tab_drop_slot();
        }
    }

    pub(super) fn update_tab_drop_slot(
        &mut self,
        tab: TabId,
        target: Option<DropTarget>,
    ) -> bool {
        let preview = target.and_then(|(id, position)| {
            let host = self.windows.get(&id)?;
            tab_drop_in_bar(host, position).then(|| {
                (
                    host.render.event_proxy.address,
                    TabDropSlot {
                        dragged: tab,
                        before: tab_drop_before(host, tab, position.0),
                    },
                )
            })
        });
        if preview.map(|(window, _)| window) != self.drop_slot_window {
            self.clear_tab_drop_slot();
        }
        if let Some((window, slot)) = preview {
            self.windows
                .get_mut(&window.id)
                .unwrap()
                .set_tab_drop_slot(Some(slot));
            self.drop_slot_window = Some(window);
        }
        preview.is_some()
    }

    pub(super) fn clear_tab_drop_slot(&mut self) {
        if let Some(address) = self.drop_slot_window.take()
            && let Some(host) = self.windows.get_mut(&address.id)
            && host.render.event_proxy.address == address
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
