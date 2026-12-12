use objc2::DefinedClass;
use objc2::MainThreadMarker;
use objc2::define_class;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::sel;
use objc2_app_kit::NSApplication;
use objc2_app_kit::NSMenu;
use objc2_app_kit::NSMenuItem;
use objc2_foundation::NSObject;

use super::AppEvent;
use super::WindowEventSender;

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "Term41QuitTarget"]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = WindowEventSender]
    pub(super) struct QuitTarget;

    impl QuitTarget {
        #[unsafe(method(term41RequestQuit:))]
        fn request_quit(&self, _sender: Option<&AnyObject>) {
            self.ivars().send(AppEvent::QuitRequested);
        }
    }
);

impl QuitTarget {
    pub(super) fn install(events: WindowEventSender) -> Option<Retained<Self>> {
        let mtm = MainThreadMarker::new().expect("the macOS event loop runs on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        let menu = app.mainMenu()?;
        let quit = find_quit_item(&menu)?;
        let target: Retained<Self> =
            unsafe { msg_send![super(mtm.alloc::<Self>().set_ivars(events)), init] };
        unsafe {
            quit.setTarget(Some(&target));
            quit.setAction(Some(sel!(term41RequestQuit:)));
        }
        Some(target)
    }
}

fn find_quit_item(menu: &NSMenu) -> Option<Retained<NSMenuItem>> {
    (0..menu.numberOfItems())
        .filter_map(|index| menu.itemAtIndex(index))
        .find_map(|item| {
            if item.action() == Some(sel!(terminate:)) {
                Some(item)
            } else {
                item.submenu().as_deref().and_then(find_quit_item)
            }
        })
}
