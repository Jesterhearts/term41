#![allow(unsafe_code)]

use std::mem::size_of;
use std::num::NonZeroI32;
use std::num::NonZeroU32;
use std::ptr;
use std::ptr::NonNull;
use std::slice;
use std::sync::Arc;

use raw_window_handle::HasWindowHandle;
use raw_window_handle::RawWindowHandle;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi;
use winit::window::Window;

use super::PresentError;

struct DibBuffer {
    dc: Gdi::HDC,
    bitmap: Gdi::HBITMAP,
    previous_object: Gdi::HGDIOBJ,
    pixels: NonNull<u32>,
    width: NonZeroI32,
    height: NonZeroI32,
}

impl DibBuffer {
    fn new(
        window_dc: Gdi::HDC,
        width: NonZeroI32,
        height: NonZeroI32,
    ) -> Result<Self, PresentError> {
        let dc = unsafe { Gdi::CreateCompatibleDC(window_dc) };
        if dc.is_null() {
            return Err(PresentError::Platform(
                "CreateCompatibleDC failed for alpha surface".into(),
            ));
        }

        // Standard 32-bit top-down BI_RGB DIB preserves premultiplied BGRA
        // (little-endian `0xAARRGGBB`) alpha bytes when copied into a DWM
        // redirection surface with `BitBlt(SRCCOPY)`.
        let info = Gdi::BITMAPINFO {
            bmiHeader: Gdi::BITMAPINFOHEADER {
                biSize: size_of::<Gdi::BITMAPINFOHEADER>() as u32,
                biWidth: width.get(),
                biHeight: -height.get(),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: Gdi::BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [Gdi::RGBQUAD {
                rgbBlue: 0,
                rgbGreen: 0,
                rgbRed: 0,
                rgbReserved: 0,
            }],
        };

        let mut raw_pixels: *mut core::ffi::c_void = ptr::null_mut();
        let bitmap = unsafe {
            Gdi::CreateDIBSection(
                dc,
                &info,
                Gdi::DIB_RGB_COLORS,
                &mut raw_pixels,
                ptr::null_mut(),
                0,
            )
        };
        let Some(pixels) = NonNull::new(raw_pixels.cast::<u32>()) else {
            unsafe {
                if !bitmap.is_null() {
                    Gdi::DeleteObject(bitmap.cast());
                }
                Gdi::DeleteDC(dc);
            }
            return Err(PresentError::Platform(
                "CreateDIBSection failed for alpha surface".into(),
            ));
        };
        if bitmap.is_null() {
            unsafe { Gdi::DeleteDC(dc) };
            return Err(PresentError::Platform(
                "CreateDIBSection returned a null bitmap".into(),
            ));
        }

        let previous_object = unsafe { Gdi::SelectObject(dc, bitmap.cast()) };
        Ok(Self {
            dc,
            bitmap,
            previous_object,
            pixels,
            width,
            height,
        })
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        let len = (self.width.get() as usize) * (self.height.get() as usize);
        // SAFETY: `CreateDIBSection` allocated `width * height * 4` bytes of
        // 32-bit aligned pixels owned exclusively by `self`.
        unsafe { slice::from_raw_parts_mut(self.pixels.as_ptr(), len) }
    }
}

impl Drop for DibBuffer {
    fn drop(&mut self) {
        unsafe {
            if !self.previous_object.is_null() {
                Gdi::SelectObject(self.dc, self.previous_object);
            }
            Gdi::DeleteObject(self.bitmap.cast());
            Gdi::DeleteDC(self.dc);
        }
    }
}

pub(super) struct WindowsAlphaSurface {
    buffer: Option<DibBuffer>,
    dc: Gdi::HDC,
    hwnd: HWND,
    // Keep the HWND alive until the DIB and window DC have been released.
    _window: Arc<Window>,
}

impl WindowsAlphaSurface {
    pub(super) fn new(window: Arc<Window>) -> Option<Self> {
        let RawWindowHandle::Win32(win32) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let hwnd = win32.hwnd.get() as HWND;
        let dc = unsafe { Gdi::GetDC(hwnd) };
        if dc.is_null() {
            return None;
        }
        Some(Self {
            buffer: None,
            dc,
            hwnd,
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
        let width = NonZeroI32::try_from(width)
            .map_err(|_| PresentError::Platform("Windows surface width overflow".into()))?;
        let height = NonZeroI32::try_from(height)
            .map_err(|_| PresentError::Platform("Windows surface height overflow".into()))?;
        if (width.get() as usize)
            .checked_mul(height.get() as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .is_none()
        {
            return Err(PresentError::Platform(
                "Windows surface size overflow".into(),
            ));
        }

        let needs_alloc = self
            .buffer
            .as_ref()
            .is_none_or(|buffer| buffer.width != width || buffer.height != height);
        if needs_alloc {
            self.buffer = Some(DibBuffer::new(self.dc, width, height)?);
        }

        let buffer = self.buffer.as_mut().expect("DIB buffer allocated");
        let result = paint(buffer.pixels_mut());
        window.pre_present_notify();
        let blitted = unsafe {
            let ok = Gdi::BitBlt(
                self.dc,
                0,
                0,
                width.get(),
                height.get(),
                buffer.dc,
                0,
                0,
                Gdi::SRCCOPY,
            );
            Gdi::ValidateRect(self.hwnd, ptr::null());
            ok != 0
        };
        let presented = if blitted {
            Ok(())
        } else {
            Err(PresentError::Platform(
                "BitBlt failed for alpha surface".into(),
            ))
        };
        Ok((result, presented))
    }
}

impl Drop for WindowsAlphaSurface {
    fn drop(&mut self) {
        self.buffer = None;
        unsafe {
            Gdi::ReleaseDC(self.hwnd, self.dc);
        }
    }
}
