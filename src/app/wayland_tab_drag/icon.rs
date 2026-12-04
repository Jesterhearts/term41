use std::fs::File;
use std::io;
use std::io::Write;
use std::os::fd::AsFd;

use renderer_sw41::DragPreviewImage;
use renderer_sw41::DragPreviewImages;
use rustix::fs::MemfdFlags;
use rustix::fs::memfd_create;
use wayland_client::QueueHandle;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_buffer;
use wayland_client::protocol::wl_compositor;
use wayland_client::protocol::wl_shm;
use wayland_client::protocol::wl_shm_pool;
use wayland_client::protocol::wl_surface;

use super::DragState;

pub(super) struct IconFactory {
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
}

pub(super) struct DragIcon {
    pub(super) surface: wl_surface::WlSurface,
    tab: IconBuffer,
    window: IconBuffer,
    showing_window: Option<bool>,
}

struct IconBuffer {
    buffer: wl_buffer::WlBuffer,
    width: i32,
    height: i32,
}

impl IconFactory {
    pub(super) fn bind(
        globals: &GlobalList,
        qh: &QueueHandle<DragState>,
    ) -> Option<Self> {
        Some(Self {
            compositor: globals.bind(qh, 1..=1, ()).ok()?,
            shm: globals.bind(qh, 1..=1, ()).ok()?,
        })
    }

    pub(super) fn create(
        &self,
        images: DragPreviewImages,
        qh: &QueueHandle<DragState>,
    ) -> io::Result<DragIcon> {
        let mut file = File::from(memfd_create("term41-tab-drag", MemfdFlags::CLOEXEC)?);
        write_argb8888(&mut file, &images.tab)?;
        write_argb8888(&mut file, &images.window)?;
        let window_offset = images.tab.rgba.len() as i32;
        let size = window_offset + images.window.rgba.len() as i32;
        let pool = self.shm.create_pool(file.as_fd(), size, qh, ());
        let tab = IconBuffer::new(&pool, &images.tab, 0, qh);
        let window = IconBuffer::new(&pool, &images.window, window_offset, qh);
        pool.destroy();
        Ok(DragIcon {
            surface: self.compositor.create_surface(qh, ()),
            tab,
            window,
            showing_window: None,
        })
    }
}

impl IconBuffer {
    fn new(
        pool: &wl_shm_pool::WlShmPool,
        image: &DragPreviewImage,
        offset: i32,
        qh: &QueueHandle<DragState>,
    ) -> Self {
        let width = i32::from(image.width);
        let height = i32::from(image.height);
        let buffer = pool.create_buffer(
            offset,
            width,
            height,
            4 * width,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        Self {
            buffer,
            width,
            height,
        }
    }
}

impl DragIcon {
    pub(super) fn show_window(
        &mut self,
        showing_window: bool,
    ) {
        if self.showing_window == Some(showing_window) {
            return;
        }
        let image = if showing_window {
            &self.window
        } else {
            &self.tab
        };
        self.surface.attach(Some(&image.buffer), 0, 0);
        self.surface.damage(0, 0, image.width, image.height);
        self.surface.commit();
        self.showing_window = Some(showing_window);
    }
}

impl Drop for DragIcon {
    fn drop(&mut self) {
        self.surface.destroy();
        self.tab.buffer.destroy();
        self.window.buffer.destroy();
    }
}

fn write_argb8888(
    file: &mut File,
    image: &DragPreviewImage,
) -> io::Result<()> {
    // The preview contains only opaque pixels and fully transparent black,
    // which are already premultiplied for wl_shm ARGB8888.
    let bytes: Vec<u8> = image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[red, green, blue, alpha]| [blue, green, red, alpha])
        .collect();
    file.write_all(&bytes)
}

wayland_client::delegate_noop!(DragState: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(DragState: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(DragState: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(DragState: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(DragState: ignore wl_buffer::WlBuffer);
