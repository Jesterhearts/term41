#[allow(unsafe_code)]
mod ffi {
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::slice;

    use memmap2::MmapMut;
    use raw_window_handle::RawDisplayHandle;
    use raw_window_handle::RawWindowHandle;
    use wayland_client::Connection;
    use wayland_client::Proxy;
    use wayland_client::backend::Backend;
    use wayland_client::backend::ObjectId;
    use wayland_client::protocol::wl_surface;

    pub(super) fn connection_from_display(handle: RawDisplayHandle) -> Option<Connection> {
        let RawDisplayHandle::Wayland(wayland) = handle else {
            return None;
        };
        // SAFETY: The caller keeps the owning `Arc<Window>` (and its display
        // connection) alive until after the returned `Connection` drops.
        let backend = unsafe { Backend::from_foreign_display(wayland.display.as_ptr().cast()) };
        Some(Connection::from_backend(backend))
    }

    pub(super) fn surface_from_window(
        connection: &Connection,
        handle: RawWindowHandle,
    ) -> Option<wl_surface::WlSurface> {
        let RawWindowHandle::Wayland(wayland) = handle else {
            return None;
        };
        // SAFETY: The caller keeps the owning `Arc<Window>` alive until after
        // the returned `WlSurface` proxy drops.
        let id = unsafe {
            ObjectId::from_ptr(
                wl_surface::WlSurface::interface(),
                wayland.surface.as_ptr().cast(),
            )
        }
        .ok()?;
        wl_surface::WlSurface::from_id(connection, id).ok()
    }

    pub(super) fn map_memfile(file: &File) -> io::Result<MmapMut> {
        // SAFETY: `file` is a private `memfd_create` buffer whose size is
        // sealed against shrinking (where supported) and never truncated while
        // mapped.
        unsafe { MmapMut::map_mut(file.as_raw_fd()) }
    }

    pub(super) fn mapped_pixels_mut(
        map: &mut MmapMut,
        pixel_count: usize,
    ) -> &mut [u32] {
        let byte_len = pixel_count
            .checked_mul(std::mem::size_of::<u32>())
            .expect("pixel count fits in usize");
        assert!(byte_len <= map.len());
        let ptr = map.as_mut_ptr();
        assert_eq!(ptr.align_offset(std::mem::align_of::<u32>()), 0);
        // SAFETY: `ptr` is page-aligned (`mmap`), exclusively borrowed through
        // `&mut MmapMut`, and covers at least `pixel_count * 4` bytes.
        unsafe { slice::from_raw_parts_mut(ptr.cast::<u32>(), pixel_count) }
    }
}

use std::fs::File;
use std::io;
use std::num::NonZeroU32;
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use memmap2::MmapMut;
use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;
use rustix::fs::MemfdFlags;
use rustix::fs::SealFlags;
use rustix::fs::fcntl_add_seals;
use rustix::fs::memfd_create;
use wayland_client::Connection;
use wayland_client::Dispatch;
use wayland_client::EventQueue;
use wayland_client::Proxy;
use wayland_client::QueueHandle;
use wayland_client::globals::GlobalListContents;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_buffer;
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_shm;
use wayland_client::protocol::wl_shm_pool;
use wayland_client::protocol::wl_surface;
use winit::window::Window;

use super::PresentError;

struct ShmState;

pub(super) struct WaylandAlphaSurface {
    buffers: Option<(ShmBuffer, ShmBuffer)>,
    surface: wl_surface::WlSurface,
    shm: wl_shm::WlShm,
    qh: QueueHandle<ShmState>,
    queue: EventQueue<ShmState>,
    connection: Connection,
    // Keep the window (and its foreign Wayland display) alive until every
    // protocol proxy and the connection have dropped.
    _window: Arc<Window>,
}

struct ShmBuffer {
    buffer: Option<wl_buffer::WlBuffer>,
    pool: wl_shm_pool::WlShmPool,
    map: MmapMut,
    file: File,
    pool_size: i32,
    width: i32,
    height: i32,
    released: Arc<AtomicBool>,
    qh: QueueHandle<ShmState>,
}

impl WaylandAlphaSurface {
    pub(super) fn new(window: Arc<Window>) -> Option<Self> {
        let raw_display = window.display_handle().ok()?.as_raw();
        let raw_window = window.window_handle().ok()?.as_raw();
        let connection = ffi::connection_from_display(raw_display)?;
        let (globals, queue) = registry_queue_init::<ShmState>(&connection).ok()?;
        let qh = queue.handle();
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).ok()?;
        let surface = ffi::surface_from_window(&connection, raw_window)?;
        // Clear any opaque region so the compositor blends the ARGB8888 alpha.
        surface.set_opaque_region(None);
        Some(Self {
            buffers: None,
            surface,
            shm,
            qh,
            queue,
            connection,
            _window: window,
        })
    }

    pub(super) fn present_with<R>(
        &mut self,
        window: &Window,
        width: NonZeroU32,
        height: NonZeroU32,
        paint: impl FnOnce(&mut [u32]) -> R,
    ) -> Result<(R, Result<(), PresentError>), PresentError> {
        let width_i32 = i32::try_from(width.get())
            .map_err(|_| PresentError::Platform("Wayland surface width overflow".into()))?;
        let height_i32 = i32::try_from(height.get())
            .map_err(|_| PresentError::Platform("Wayland surface height overflow".into()))?;
        let byte_len = checked_buffer_bytes(width_i32, height_i32)?;

        let _ = self.queue.dispatch_pending(&mut ShmState);

        if let Some((_, back)) = &mut self.buffers {
            while !back.released() {
                self.queue.blocking_dispatch(&mut ShmState).map_err(|err| {
                    PresentError::Platform(format!("Wayland dispatch failed: {err}"))
                })?;
            }
            back.resize(width_i32, height_i32, byte_len)?;
        } else {
            let front = ShmBuffer::new(&self.shm, width_i32, height_i32, byte_len, &self.qh)?;
            let back = ShmBuffer::new(&self.shm, width_i32, height_i32, byte_len, &self.qh)?;
            self.buffers = Some((front, back));
        }

        let (front, back) = self.buffers.as_mut().expect("buffers initialized");
        let pixel_count = (width_i32 as usize) * (height_i32 as usize);
        let result = paint(ffi::mapped_pixels_mut(&mut back.map, pixel_count));

        std::mem::swap(front, back);
        window.pre_present_notify();
        front.attach(&self.surface);
        if self.surface.version() < 4 {
            self.surface.damage(0, 0, i32::MAX, i32::MAX);
        } else {
            self.surface.damage_buffer(0, 0, width_i32, height_i32);
        }
        self.surface.commit();
        let presented = self
            .connection
            .flush()
            .map_err(|err| PresentError::Platform(format!("Wayland flush failed: {err}")));
        Ok((result, presented))
    }
}

impl ShmBuffer {
    fn new(
        shm: &wl_shm::WlShm,
        width: i32,
        height: i32,
        byte_len: i32,
        qh: &QueueHandle<ShmState>,
    ) -> Result<Self, PresentError> {
        let pool_size = next_pool_size(byte_len);
        let file = create_memfile().map_err(|err| {
            PresentError::Platform(format!("cannot create Wayland shm fd: {err}"))
        })?;
        file.set_len(pool_size as u64)
            .map_err(|err| PresentError::Platform(format!("cannot size Wayland shm fd: {err}")))?;
        let map = ffi::map_memfile(&file)
            .map_err(|err| PresentError::Platform(format!("cannot map Wayland shm fd: {err}")))?;
        let pool = shm.create_pool(file.as_fd(), pool_size, qh, ());
        let released = Arc::new(AtomicBool::new(true));
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            width * 4,
            wl_shm::Format::Argb8888,
            qh,
            released.clone(),
        );
        Ok(Self {
            buffer: Some(buffer),
            pool,
            map,
            file,
            pool_size,
            width,
            height,
            released,
            qh: qh.clone(),
        })
    }

    fn resize(
        &mut self,
        width: i32,
        height: i32,
        byte_len: i32,
    ) -> Result<(), PresentError> {
        if self.width == width && self.height == height && self.buffer.is_some() {
            return Ok(());
        }
        if byte_len > self.pool_size {
            let new_size = next_pool_size(byte_len);
            self.file.set_len(new_size as u64).map_err(|err| {
                PresentError::Platform(format!("cannot grow Wayland shm fd: {err}"))
            })?;
            let map = ffi::map_memfile(&self.file).map_err(|err| {
                PresentError::Platform(format!("cannot remap Wayland shm fd: {err}"))
            })?;
            self.pool.resize(new_size);
            self.map = map;
            self.pool_size = new_size;
        }
        if let Some(old) = self.buffer.take() {
            old.destroy();
        }
        self.buffer = Some(self.pool.create_buffer(
            0,
            width,
            height,
            width * 4,
            wl_shm::Format::Argb8888,
            &self.qh,
            self.released.clone(),
        ));
        self.width = width;
        self.height = height;
        Ok(())
    }

    fn attach(
        &self,
        surface: &wl_surface::WlSurface,
    ) {
        if let Some(buffer) = &self.buffer {
            self.released.store(false, Ordering::SeqCst);
            surface.attach(Some(buffer), 0, 0);
        }
    }

    fn released(&self) -> bool {
        self.released.load(Ordering::SeqCst)
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer.take() {
            buffer.destroy();
        }
        self.pool.destroy();
    }
}

fn create_memfile() -> io::Result<File> {
    match memfd_create(
        c"term41-sw-alpha",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    ) {
        Ok(fd) => {
            let _ = fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::SEAL);
            Ok(File::from(fd))
        }
        Err(_) => {
            let fd = memfd_create(c"term41-sw-alpha", MemfdFlags::CLOEXEC)?;
            Ok(File::from(fd))
        }
    }
}

fn checked_buffer_bytes(
    width: i32,
    height: i32,
) -> Result<i32, PresentError> {
    width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&bytes| bytes > 0)
        .ok_or_else(|| PresentError::Platform("Wayland surface size overflow".into()))
}

fn next_pool_size(byte_len: i32) -> i32 {
    (byte_len as u32)
        .checked_next_power_of_two()
        .and_then(|size| i32::try_from(size).ok())
        .unwrap_or(byte_len)
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ShmState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for ShmState {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for ShmState {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for ShmState {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        released: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            released.store(true, Ordering::SeqCst);
        }
    }
}
