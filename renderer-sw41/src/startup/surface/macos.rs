#![allow(unsafe_code)]

use std::ffi::c_void;
use std::mem::size_of;
use std::num::NonZeroU32;
use std::ptr;
use std::ptr::NonNull;
use std::ptr::slice_from_raw_parts_mut;
use std::sync::Arc;

use objc2::AllocAnyThread;
use objc2::DefinedClass;
use objc2::MainThreadMarker;
use objc2::Message;
use objc2::define_class;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::runtime::Bool;
use objc2_core_foundation::CFRetained;
use objc2_core_foundation::CGPoint;
use objc2_core_graphics::CGBitmapInfo;
use objc2_core_graphics::CGColorRenderingIntent;
use objc2_core_graphics::CGColorSpace;
use objc2_core_graphics::CGDataProvider;
use objc2_core_graphics::CGImage;
use objc2_core_graphics::CGImageAlphaInfo;
use objc2_core_graphics::CGImageByteOrderInfo;
use objc2_core_graphics::CGImageComponentInfo;
use objc2_core_graphics::CGImagePixelFormatInfo;
use objc2_foundation::NSDictionary;
use objc2_foundation::NSKeyValueChangeKey;
use objc2_foundation::NSKeyValueChangeNewKey;
use objc2_foundation::NSKeyValueObservingOptions;
use objc2_foundation::NSNumber;
use objc2_foundation::NSObject;
use objc2_foundation::NSObjectNSKeyValueObserverRegistration;
use objc2_foundation::NSString;
use objc2_foundation::NSValue;
use objc2_foundation::ns_string;
use objc2_quartz_core::CALayer;
use objc2_quartz_core::CATransaction;
use objc2_quartz_core::kCAGravityTopLeft;
use raw_window_handle::HasWindowHandle;
use raw_window_handle::RawWindowHandle;
use winit::window::Window;

use super::PresentError;

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "Term41AlphaSurfaceObserver"]
    #[ivars = Retained<CALayer>]
    struct LayerObserver;

    impl LayerObserver {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe_value(
            &self,
            key_path: Option<&NSString>,
            _object: Option<&AnyObject>,
            change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
            _context: *mut c_void,
        ) {
            self.sync_layer(key_path, change);
        }
    }
);

impl LayerObserver {
    fn new(layer: &CALayer) -> Retained<Self> {
        let this = Self::alloc().set_ivars(layer.retain());
        unsafe { msg_send![super(this), init] }
    }

    fn sync_layer(
        &self,
        key_path: Option<&NSString>,
        change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
    ) {
        let Some(change) = change else {
            return;
        };
        let Some(new) = change.objectForKey(unsafe { NSKeyValueChangeNewKey }) else {
            return;
        };
        let layer = self.ivars();
        if key_path == Some(ns_string!("contentsScale")) {
            if let Ok(number) = new.downcast::<NSNumber>() {
                layer.setContentsScale(number.as_cgfloat());
            }
        } else if key_path == Some(ns_string!("bounds"))
            && let Ok(value) = new.downcast::<NSValue>()
            && let Some(bounds) = value.get_rect()
        {
            layer.setFrame(bounds);
        }
    }
}

pub(super) struct MacosAlphaSurface {
    layer: Retained<CALayer>,
    root_layer: Retained<CALayer>,
    observer: Retained<LayerObserver>,
    color_space: CFRetained<CGColorSpace>,
    // Keep the window alive until the observer is removed and the sublayer is
    // detached in Drop.
    _window: Arc<Window>,
}

impl MacosAlphaSurface {
    pub(super) fn new(window: Arc<Window>) -> Option<Self> {
        let _mtm = MainThreadMarker::new()?;
        let RawWindowHandle::AppKit(appkit) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let root_layer = unsafe {
            let view: &NSObject = appkit.ns_view.cast().as_ref();
            let _: () = msg_send![view, setWantsLayer: Bool::YES];
            let layer: Option<Retained<CALayer>> = msg_send![view, layer];
            layer?
        };
        root_layer.setOpaque(false);

        let layer = CALayer::new();
        layer.setOpaque(false);
        layer.setAnchorPoint(CGPoint::new(0.0, 0.0));
        layer.setGeometryFlipped(true);
        layer.setContentsGravity(unsafe { kCAGravityTopLeft });
        root_layer.addSublayer(&layer);

        let observer = LayerObserver::new(&layer);
        unsafe {
            root_layer.addObserver_forKeyPath_options_context(
                &observer,
                ns_string!("contentsScale"),
                NSKeyValueObservingOptions::New | NSKeyValueObservingOptions::Initial,
                ptr::null_mut(),
            );
            root_layer.addObserver_forKeyPath_options_context(
                &observer,
                ns_string!("bounds"),
                NSKeyValueObservingOptions::New | NSKeyValueObservingOptions::Initial,
                ptr::null_mut(),
            );
        }

        let color_space = CGColorSpace::new_device_rgb()?;
        Some(Self {
            layer,
            root_layer,
            observer,
            color_space,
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
        let _mtm = MainThreadMarker::new().ok_or_else(|| {
            PresentError::Platform("macOS surface requires the main thread".into())
        })?;
        let width = width.get() as usize;
        let height = height.get() as usize;
        let len = width
            .checked_mul(height)
            .ok_or_else(|| PresentError::Platform("macOS surface size overflow".into()))?;
        let mut pixels = vec![0u32; len];
        let result = paint(&mut pixels);

        window.pre_present_notify();
        let presented = self.commit_pixels(width, height, pixels);
        Ok((result, presented))
    }

    fn commit_pixels(
        &self,
        width: usize,
        height: usize,
        pixels: Vec<u32>,
    ) -> Result<(), PresentError> {
        unsafe extern "C-unwind" fn release(
            _info: *mut c_void,
            data: NonNull<c_void>,
            size: usize,
        ) {
            let slice =
                slice_from_raw_parts_mut(data.cast::<u32>().as_ptr(), size / size_of::<u32>());
            // SAFETY: Matches the boxed slice passed to `Box::into_raw` below.
            drop(unsafe { Box::from_raw(slice) });
        }

        let byte_len = pixels
            .len()
            .checked_mul(size_of::<u32>())
            .ok_or_else(|| PresentError::Platform("macOS pixel buffer overflow".into()))?;
        let bytes_per_row = width
            .checked_mul(size_of::<u32>())
            .ok_or_else(|| PresentError::Platform("macOS stride overflow".into()))?;
        let raw = Box::into_raw(pixels.into_boxed_slice());
        let Some(provider) = (unsafe {
            CGDataProvider::with_data(
                ptr::null_mut(),
                raw.cast::<c_void>(),
                byte_len,
                Some(release),
            )
        }) else {
            // Reclaim the boxed slice if CoreGraphics failed to construct the
            // data provider.
            drop(unsafe { Box::from_raw(raw) });
            return Err(PresentError::Platform(
                "cannot create CGDataProvider for alpha surface".into(),
            ));
        };

        // Little-endian `0xAARRGGBB` stores premultiplied BGRA bytes in memory,
        // matching `Order32Little | PremultipliedFirst`.
        let bitmap_info = CGBitmapInfo(
            CGImageAlphaInfo::PremultipliedFirst.0
                | CGImageComponentInfo::Integer.0
                | CGImageByteOrderInfo::Order32Little.0
                | CGImagePixelFormatInfo::Packed.0,
        );
        let image = unsafe {
            CGImage::new(
                width,
                height,
                8,
                32,
                bytes_per_row,
                Some(&self.color_space),
                bitmap_info,
                Some(&provider),
                ptr::null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        }
        .ok_or_else(|| PresentError::Platform("cannot create CGImage for alpha surface".into()))?;

        CATransaction::begin();
        CATransaction::setDisableActions(true);
        unsafe { self.layer.setContents(Some(image.as_ref())) };
        CATransaction::commit();
        Ok(())
    }
}

impl Drop for MacosAlphaSurface {
    fn drop(&mut self) {
        unsafe {
            self.root_layer
                .removeObserver_forKeyPath(&self.observer, ns_string!("contentsScale"));
            self.root_layer
                .removeObserver_forKeyPath(&self.observer, ns_string!("bounds"));
        }
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.layer.removeFromSuperlayer();
        CATransaction::commit();
    }
}
