#[allow(unsafe_code)]
mod ffi {
    use raw_window_handle::RawDisplayHandle;
    use raw_window_handle::RawWindowHandle;
    use wayland_client::Connection;
    use wayland_client::Proxy;
    use wayland_client::backend::Backend;
    use wayland_client::backend::ObjectId;
    use wayland_client::protocol::wl_surface;

    pub(super) fn display_key(handle: RawDisplayHandle) -> Option<usize> {
        let RawDisplayHandle::Wayland(wayland) = handle else {
            return None;
        };
        Some(wayland.display.as_ptr() as usize)
    }

    pub(super) fn surface_key(handle: RawWindowHandle) -> Option<usize> {
        let RawWindowHandle::Wayland(wayland) = handle else {
            return None;
        };
        Some(wayland.surface.as_ptr() as usize)
    }

    pub(super) fn connection_from_display(handle: RawDisplayHandle) -> Option<Connection> {
        let RawDisplayHandle::Wayland(wayland) = handle else {
            return None;
        };
        // SAFETY: The caller keeps the owning `HasDisplayHandle` alive for at
        // least as long as the returned `Connection`.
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
        // SAFETY: The caller keeps the owning `HasWindowHandle` alive for at
        // least as long as the returned `WlSurface` proxy is used.
        let id = unsafe {
            ObjectId::from_ptr(
                wl_surface::WlSurface::interface(),
                wayland.surface.as_ptr().cast(),
            )
        }
        .ok()?;
        wl_surface::WlSurface::from_id(connection, id).ok()
    }
}

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::LazyLock;
use std::sync::Mutex;

use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;
use wayland_client::Connection;
use wayland_client::Dispatch;
use wayland_client::EventQueue;
use wayland_client::QueueHandle;
use wayland_client::WEnum;
use wayland_client::globals::GlobalListContents;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_compositor;
use wayland_client::protocol::wl_region;
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_surface;
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_manager_v1;
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1;
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur;
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur_manager;

use crate::BlurMode;
use crate::BlurUpdate;
use crate::LogicalSize;

// Enforce at most one active blur attachment per `(wl_display, wl_surface)`
// across all `BlurHost` instances in this process.
static ATTACHED_SURFACES: LazyLock<Mutex<HashSet<(usize, usize)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub(super) struct WaylandHost {
    shared: Rc<WaylandShared>,
}

struct WaylandShared {
    display_key: usize,
    protocol: BlurProtocol,
    compositor: wl_compositor::WlCompositor,
    qh: QueueHandle<WaylandState>,
    queue: RefCell<EventQueue<WaylandState>>,
    state: RefCell<WaylandState>,
    connection: Connection,
    // Keep the foreign Wayland display alive until all protocol objects and the
    // connection have dropped.
    _display: Box<dyn HasDisplayHandle>,
}

impl Drop for WaylandShared {
    fn drop(&mut self) {
        if let BlurProtocol::ExtBackgroundEffect(manager) = &self.protocol {
            manager.destroy();
            let _ = self.connection.flush();
        }
    }
}

enum BlurProtocol {
    ExtBackgroundEffect(ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1),
    KdeBlur(org_kde_kwin_blur_manager::OrgKdeKwinBlurManager),
}

#[derive(Default)]
struct WaylandState {
    ext_supports_blur: bool,
}

impl WaylandHost {
    pub(super) fn new(display: Box<dyn HasDisplayHandle>) -> Option<Self> {
        let raw_display = display.display_handle().ok()?.as_raw();
        let display_key = ffi::display_key(raw_display)?;
        let connection = ffi::connection_from_display(raw_display)?;
        let (globals, mut queue) = registry_queue_init::<WaylandState>(&connection).ok()?;
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=6, ()).ok()?;

        let mut state = WaylandState::default();
        let ext_manager: Option<ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1> =
            globals.bind(&qh, 1..=1, ()).ok();
        if ext_manager.is_some() {
            // Collect the initial `capabilities` event from the compositor.
            let _ = queue.roundtrip(&mut state);
        }

        let protocol = match ext_manager {
            Some(manager) if state.ext_supports_blur => BlurProtocol::ExtBackgroundEffect(manager),
            Some(manager) => {
                manager.destroy();
                let kde: org_kde_kwin_blur_manager::OrgKdeKwinBlurManager =
                    globals.bind(&qh, 1..=1, ()).ok()?;
                BlurProtocol::KdeBlur(kde)
            }
            None => {
                let kde: org_kde_kwin_blur_manager::OrgKdeKwinBlurManager =
                    globals.bind(&qh, 1..=1, ()).ok()?;
                BlurProtocol::KdeBlur(kde)
            }
        };
        let _ = connection.flush();

        Some(Self {
            shared: Rc::new(WaylandShared {
                display_key,
                protocol,
                compositor,
                qh,
                queue: RefCell::new(queue),
                state: RefCell::new(state),
                connection,
                _display: display,
            }),
        })
    }

    pub(super) fn dispatch_pending(&self) {
        let Ok(mut queue) = self.shared.queue.try_borrow_mut() else {
            return;
        };
        let Ok(mut state) = self.shared.state.try_borrow_mut() else {
            return;
        };
        let _ = queue.dispatch_pending(&mut state);
    }

    pub(super) fn attach(
        &self,
        window: &dyn HasWindowHandle,
        mode: BlurMode,
        logical_size: LogicalSize,
    ) -> Option<(WaylandWindowBlur, BlurUpdate)> {
        let raw_window = window.window_handle().ok()?.as_raw();
        let surface_key = (self.shared.display_key, ffi::surface_key(raw_window)?);
        let surface = ffi::surface_from_window(&self.shared.connection, raw_window)?;
        // ext-background-effect raises a fatal protocol error if a second
        // effect object is created for the same wl_surface, even through a
        // separate BlurHost on the same display.
        if !ATTACHED_SURFACES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(surface_key)
        {
            return None;
        }
        let mut handle = WaylandWindowBlur {
            surface_key,
            shared: Rc::clone(&self.shared),
            surface,
            effect: None,
        };
        let update = if mode.is_enabled() && handle.apply(mode, logical_size) {
            BlurUpdate::NeedsSurfaceCommit
        } else {
            BlurUpdate::Unchanged
        };
        Some((handle, update))
    }
}

pub(super) struct WaylandWindowBlur {
    surface_key: (usize, usize),
    effect: Option<SurfaceEffect>,
    surface: wl_surface::WlSurface,
    shared: Rc<WaylandShared>,
}

enum SurfaceEffect {
    Ext(ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1),
    Kde(org_kde_kwin_blur::OrgKdeKwinBlur),
}

impl WaylandWindowBlur {
    pub(super) fn set_mode(
        &mut self,
        mode: BlurMode,
        logical_size: LogicalSize,
    ) -> BlurUpdate {
        if self.apply(mode, logical_size) {
            BlurUpdate::NeedsSurfaceCommit
        } else {
            BlurUpdate::Unchanged
        }
    }

    pub(super) fn set_logical_size(
        &mut self,
        mode: BlurMode,
        logical_size: LogicalSize,
    ) -> BlurUpdate {
        if !mode.is_enabled() {
            return BlurUpdate::Unchanged;
        }
        if let Some(SurfaceEffect::Ext(effect)) = &self.effect {
            self.set_ext_region(effect, logical_size);
            let _ = self.shared.connection.flush();
            return BlurUpdate::NeedsSurfaceCommit;
        }
        BlurUpdate::Unchanged
    }

    fn apply(
        &mut self,
        mode: BlurMode,
        logical_size: LogicalSize,
    ) -> bool {
        let updated = match (&self.shared.protocol, mode.is_enabled()) {
            (BlurProtocol::ExtBackgroundEffect(manager), true) => {
                let effect = match &self.effect {
                    Some(SurfaceEffect::Ext(existing)) => existing,
                    _ => {
                        let created =
                            manager.get_background_effect(&self.surface, &self.shared.qh, ());
                        self.effect = Some(SurfaceEffect::Ext(created));
                        match self.effect.as_ref() {
                            Some(SurfaceEffect::Ext(effect)) => effect,
                            _ => unreachable!(),
                        }
                    }
                };
                self.set_ext_region(effect, logical_size);
                true
            }
            (BlurProtocol::ExtBackgroundEffect(_), false) => {
                if let Some(SurfaceEffect::Ext(effect)) = &self.effect {
                    effect.set_blur_region(None);
                    true
                } else {
                    false
                }
            }
            (BlurProtocol::KdeBlur(manager), true) => {
                let blur = match &self.effect {
                    Some(SurfaceEffect::Kde(existing)) => existing,
                    _ => {
                        let created = manager.create(&self.surface, &self.shared.qh, ());
                        self.effect = Some(SurfaceEffect::Kde(created));
                        match self.effect.as_ref() {
                            Some(SurfaceEffect::Kde(blur)) => blur,
                            _ => unreachable!(),
                        }
                    }
                };
                // Passing `None` to org_kde_kwin_blur::set_region blurs the
                // entire surface.
                blur.set_region(None);
                blur.commit();
                true
            }
            (BlurProtocol::KdeBlur(manager), false) => {
                if let Some(SurfaceEffect::Kde(blur)) = self.effect.take() {
                    blur.release();
                    manager.unset(&self.surface);
                    true
                } else {
                    false
                }
            }
        };
        if updated {
            let _ = self.shared.connection.flush();
        }
        updated
    }

    fn set_ext_region(
        &self,
        effect: &ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
        logical_size: LogicalSize,
    ) {
        let (width, height) = logical_size.region_dimensions();
        let region = self.shared.compositor.create_region(&self.shared.qh, ());
        region.add(0, 0, width, height);
        effect.set_blur_region(Some(&region));
        region.destroy();
    }
}

impl Drop for WaylandWindowBlur {
    fn drop(&mut self) {
        if let Some(effect) = self.effect.take() {
            match effect {
                SurfaceEffect::Ext(effect) => effect.destroy(),
                SurfaceEffect::Kde(blur) => {
                    blur.release();
                    if let BlurProtocol::KdeBlur(manager) = &self.shared.protocol {
                        manager.unset(&self.surface);
                    }
                }
            }
            // Do not call `wl_surface.commit()` here: committing outside the
            // renderer can apply unrelated pending surface state.
            let _ = self.shared.connection.flush();
        }
        ATTACHED_SURFACES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.surface_key);
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandState {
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

impl Dispatch<ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1,
        event: ext_background_effect_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_background_effect_manager_v1::Event::Capabilities {
            flags: WEnum::Value(capabilities),
        } = event
        {
            state.ext_supports_blur =
                capabilities.contains(ext_background_effect_manager_v1::Capability::Blur);
        }
    }
}

wayland_client::delegate_noop!(WaylandState: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(WaylandState: ignore wl_region::WlRegion);
wayland_client::delegate_noop!(WaylandState: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(WaylandState: ignore ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1);
wayland_client::delegate_noop!(WaylandState: ignore org_kde_kwin_blur_manager::OrgKdeKwinBlurManager);
wayland_client::delegate_noop!(WaylandState: ignore org_kde_kwin_blur::OrgKdeKwinBlur);
