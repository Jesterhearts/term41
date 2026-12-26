#[allow(unsafe_code)]
mod ffi {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::OnceLock;

    use raw_window_handle::RawWindowHandle;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::DWM_SYSTEMBACKDROP_TYPE;
    use windows_sys::Win32::Graphics::Dwm::DWMSBT_NONE;
    use windows_sys::Win32::Graphics::Dwm::DWMSBT_TRANSIENTWINDOW;
    use windows_sys::Win32::Graphics::Dwm::DWMWA_SYSTEMBACKDROP_TYPE;
    use windows_sys::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    use windows_sys::Win32::UI::Controls::MARGINS;
    use windows_sys::core::BOOL;

    const WCA_ACCENT_POLICY: u32 = 19;
    const ACCENT_DISABLED: u32 = 0;
    const ACCENT_ENABLE_BLURBEHIND: u32 = 3;
    const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;

    #[repr(C)]
    struct AccentPolicy {
        accent_state: u32,
        accent_flags: u32,
        gradient_color: u32,
        animation_id: u32,
    }

    #[repr(C)]
    struct WindowCompositionAttribData {
        attrib: u32,
        pv_data: *mut c_void,
        cb_data: usize,
    }

    type SetWindowCompositionAttributeFn =
        unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> BOOL;

    fn set_window_composition_attribute() -> Option<SetWindowCompositionAttributeFn> {
        static FN: OnceLock<Option<SetWindowCompositionAttributeFn>> = OnceLock::new();
        *FN.get_or_init(|| unsafe {
            let module = GetModuleHandleA(c"user32.dll".as_ptr().cast());
            if module.is_null() {
                return None;
            }
            let proc = GetProcAddress(module, c"SetWindowCompositionAttribute".as_ptr().cast())?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                SetWindowCompositionAttributeFn,
            >(proc))
        })
    }

    pub(super) fn hwnd_from_window(handle: RawWindowHandle) -> Option<HWND> {
        let RawWindowHandle::Win32(win32) = handle else {
            return None;
        };
        Some(win32.hwnd.get() as HWND)
    }

    pub(super) fn apply_blur(
        hwnd: HWND,
        enabled: bool,
    ) {
        // SAFETY: `hwnd` belongs to the live window kept alive by `WindowBlur`.
        unsafe {
            let margin = if enabled { -1 } else { 0 };
            let margins = MARGINS {
                cxLeftWidth: margin,
                cxRightWidth: margin,
                cyTopHeight: margin,
                cyBottomHeight: margin,
            };
            let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
            let backdrop: DWM_SYSTEMBACKDROP_TYPE = if enabled {
                DWMSBT_TRANSIENTWINDOW
            } else {
                DWMSBT_NONE
            };
            let hr = DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE as u32,
                std::ptr::from_ref(&backdrop).cast(),
                size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
            );
            if hr >= 0 {
                return;
            }
            // Fall back to SetWindowCompositionAttribute on Windows 10 and
            // Windows 11 builds before 22H2.
            let Some(set_wca) = set_window_composition_attribute() else {
                return;
            };
            let accent = AccentPolicy {
                accent_state: if enabled {
                    ACCENT_ENABLE_ACRYLICBLURBEHIND
                } else {
                    ACCENT_DISABLED
                },
                accent_flags: 0,
                gradient_color: if enabled { 0x0100_0000 } else { 0 },
                animation_id: 0,
            };
            let mut data = WindowCompositionAttribData {
                attrib: WCA_ACCENT_POLICY,
                pv_data: std::ptr::from_ref(&accent).cast_mut().cast(),
                cb_data: size_of::<AccentPolicy>(),
            };
            if set_wca(hwnd, &mut data) == 0 && enabled {
                let fallback = AccentPolicy {
                    accent_state: ACCENT_ENABLE_BLURBEHIND,
                    accent_flags: 0,
                    gradient_color: 0,
                    animation_id: 0,
                };
                data.pv_data = std::ptr::from_ref(&fallback).cast_mut().cast();
                let _ = set_wca(hwnd, &mut data);
            }
        }
    }
}

use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;
use raw_window_handle::RawDisplayHandle;
use windows_sys::Win32::Foundation::HWND;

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
            Ok(RawDisplayHandle::Windows(_)) => Self::Active,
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
        let hwnd = window
            .window_handle()
            .ok()
            .and_then(|handle| ffi::hwnd_from_window(handle.as_raw()));
        let mut handle = ActiveWindowHandle {
            hwnd,
            enabled: false,
        };
        let update = if mode.is_enabled() {
            handle.set_mode(mode)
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
    hwnd: Option<HWND>,
    enabled: bool,
}

impl WindowHandle {
    pub(crate) fn needs_retry(
        &self,
        _mode: BlurMode,
    ) -> bool {
        false
    }

    pub(crate) fn set_mode(
        &mut self,
        _window: &dyn HasWindowHandle,
        mode: BlurMode,
        _logical_size: LogicalSize,
    ) -> BlurUpdate {
        match self {
            Self::Active(handle) => handle.set_mode(mode),
            Self::Inactive => BlurUpdate::Unchanged,
        }
    }

    pub(crate) fn set_logical_size(
        &mut self,
        _window: &dyn HasWindowHandle,
        _mode: BlurMode,
        _logical_size: LogicalSize,
    ) -> BlurUpdate {
        BlurUpdate::Unchanged
    }
}

impl ActiveWindowHandle {
    fn set_mode(
        &mut self,
        mode: BlurMode,
    ) -> BlurUpdate {
        let enabled = mode.is_enabled();
        if self.enabled == enabled {
            return BlurUpdate::Unchanged;
        }
        self.enabled = enabled;
        if let Some(hwnd) = self.hwnd {
            ffi::apply_blur(hwnd, enabled);
            return BlurUpdate::Applied;
        }
        BlurUpdate::Unchanged
    }
}

impl Drop for ActiveWindowHandle {
    fn drop(&mut self) {
        if self.enabled
            && let Some(hwnd) = self.hwnd
        {
            ffi::apply_blur(hwnd, false);
        }
    }
}
