#[allow(unsafe_code)]
mod ffi {
    use std::ffi::c_int;
    use std::sync::OnceLock;

    use objc2::MainThreadMarker;
    use objc2_app_kit::NSView;
    use raw_window_handle::RawWindowHandle;

    type CgsConnectionId = u32;
    type CgsMainConnectionIdFn = unsafe extern "C" fn() -> CgsConnectionId;
    type CgsSetWindowBackgroundBlurRadiusFn =
        unsafe extern "C" fn(CgsConnectionId, c_int, c_int) -> c_int;

    struct CgsBlurApi {
        main_connection_id: CgsMainConnectionIdFn,
        set_blur_radius: CgsSetWindowBackgroundBlurRadiusFn,
    }

    fn blur_api() -> Option<&'static CgsBlurApi> {
        static API: OnceLock<Option<CgsBlurApi>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let main_sym = libc::dlsym(libc::RTLD_DEFAULT, c"CGSMainConnectionID".as_ptr());
            let blur_sym = libc::dlsym(
                libc::RTLD_DEFAULT,
                c"CGSSetWindowBackgroundBlurRadius".as_ptr(),
            );
            if main_sym.is_null() || blur_sym.is_null() {
                log::warn!("blur41: macOS CoreGraphics blur symbols are unavailable");
                return None;
            }
            Some(CgsBlurApi {
                main_connection_id: std::mem::transmute::<*mut libc::c_void, CgsMainConnectionIdFn>(
                    main_sym,
                ),
                set_blur_radius: std::mem::transmute::<
                    *mut libc::c_void,
                    CgsSetWindowBackgroundBlurRadiusFn,
                >(blur_sym),
            })
        })
        .as_ref()
    }

    pub(super) fn window_number(handle: RawWindowHandle) -> Option<c_int> {
        let _mtm = MainThreadMarker::new()?;
        let RawWindowHandle::AppKit(appkit) = handle else {
            return None;
        };
        // SAFETY: We verified execution on the main thread above, and
        // `RawWindowHandle::AppKit` holds a valid `NSView` pointer while the
        // owning window handle is alive.
        let view: &NSView = unsafe { appkit.ns_view.cast().as_ref() };
        let window = view.window()?;
        let number = window.windowNumber();
        c_int::try_from(number).ok().filter(|&id| id > 0)
    }

    pub(super) fn set_blur_radius(
        window_number: c_int,
        radius: u32,
    ) {
        let Some(api) = blur_api() else {
            return;
        };
        let radius = c_int::try_from(radius).unwrap_or(c_int::MAX);
        // SAFETY: `api` holds validated function pointers resolved from the
        // loaded CoreGraphics framework, and `window_number` is a live window.
        unsafe {
            let connection = (api.main_connection_id)();
            let status = (api.set_blur_radius)(connection, window_number, radius);
            if status != 0 {
                log::debug!("blur41: CGSSetWindowBackgroundBlurRadius returned {status}");
            }
        }
    }
}

use std::ffi::c_int;

use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;
use raw_window_handle::RawDisplayHandle;

use crate::BlurMode;
use crate::BlurUpdate;
use crate::LogicalSize;

pub(crate) enum Host {
    Active,
    Inactive,
}

impl Host {
    pub(crate) fn new(display: Box<dyn HasDisplayHandle>) -> Self {
        match display.display_handle().map(|handle| handle.as_raw()) {
            Ok(RawDisplayHandle::AppKit(_)) => Self::Active,
            _ => Self::Inactive,
        }
    }

    pub(crate) fn inactive() -> Self {
        Self::Inactive
    }

    pub(crate) fn dispatch_pending(&self) {}

    pub(crate) fn attach(
        &self,
        window: &dyn HasWindowHandle,
        mode: BlurMode,
        _logical_size: LogicalSize,
    ) -> (WindowHandle, BlurUpdate) {
        if matches!(self, Self::Inactive) {
            return (WindowHandle::Inactive, BlurUpdate::Unchanged);
        }
        let mut handle = ActiveWindowHandle {
            window_number: None,
            enabled: false,
        };
        let update = if mode.is_enabled() {
            handle.set_mode(window, mode)
        } else {
            BlurUpdate::Unchanged
        };
        (WindowHandle::Active(handle), update)
    }
}

pub(crate) enum WindowHandle {
    Active(ActiveWindowHandle),
    Inactive,
}

pub(crate) struct ActiveWindowHandle {
    window_number: Option<c_int>,
    enabled: bool,
}

impl WindowHandle {
    pub(crate) fn needs_retry(
        &self,
        mode: BlurMode,
    ) -> bool {
        matches!(self, Self::Active(handle) if mode.is_enabled() && !handle.enabled)
    }

    pub(crate) fn set_mode(
        &mut self,
        window: &dyn HasWindowHandle,
        mode: BlurMode,
        _logical_size: LogicalSize,
    ) -> BlurUpdate {
        match self {
            Self::Active(handle) => handle.set_mode(window, mode),
            Self::Inactive => BlurUpdate::Unchanged,
        }
    }

    pub(crate) fn set_logical_size(
        &mut self,
        window: &dyn HasWindowHandle,
        mode: BlurMode,
        _logical_size: LogicalSize,
    ) -> BlurUpdate {
        match self {
            Self::Active(handle) => handle.set_logical_size(window, mode),
            Self::Inactive => BlurUpdate::Unchanged,
        }
    }
}

impl ActiveWindowHandle {
    fn set_mode(
        &mut self,
        window: &dyn HasWindowHandle,
        mode: BlurMode,
    ) -> BlurUpdate {
        let Some(window_number) = self.resolve_window_number(window) else {
            return BlurUpdate::Unchanged;
        };
        self.enabled = mode.is_enabled();
        ffi::set_blur_radius(window_number, mode.radius().unwrap_or(0));
        BlurUpdate::Applied
    }

    fn set_logical_size(
        &mut self,
        window: &dyn HasWindowHandle,
        mode: BlurMode,
    ) -> BlurUpdate {
        // An NSWindow created deferred may only receive a window number once
        // ordered on screen. Retry applying pending blur on the first resize.
        if mode.is_enabled() && !self.enabled {
            return self.set_mode(window, mode);
        }
        BlurUpdate::Unchanged
    }

    fn resolve_window_number(
        &mut self,
        window: &dyn HasWindowHandle,
    ) -> Option<c_int> {
        if let Some(number) = self.window_number {
            return Some(number);
        }
        let number = window
            .window_handle()
            .ok()
            .and_then(|handle| ffi::window_number(handle.as_raw()))?;
        self.window_number = Some(number);
        Some(number)
    }
}

impl Drop for ActiveWindowHandle {
    fn drop(&mut self) {
        if self.enabled
            && let Some(window_number) = self.window_number
        {
            ffi::set_blur_radius(window_number, 0);
        }
    }
}
