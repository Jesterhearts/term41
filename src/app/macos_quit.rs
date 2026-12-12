use std::cell::Cell;
use std::cell::RefCell;
use std::io;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::ptr;

use objc2::DefinedClass;
use objc2::MainThreadMarker;
use objc2::define_class;
use objc2::ffi::object_setClass;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::rc::Weak;
use objc2::runtime::AnyClass;
use objc2::runtime::AnyObject;
use objc2::runtime::ClassBuilder;
use objc2::runtime::ProtocolObject;
use objc2::runtime::Sel;
use objc2::sel;
use objc2_app_kit::NSApplication;
use objc2_app_kit::NSApplicationDelegate;
use objc2_app_kit::NSApplicationTerminateReply;
use objc2_app_kit::NSModalPanelRunLoopMode;
use objc2_foundation::NSArray;
use objc2_foundation::NSDefaultRunLoopMode;
use objc2_foundation::NSObject;
use objc2_foundation::NSObjectNSDelayedPerforming;

thread_local! {
    static ACTIVE: RefCell<Option<Weak<ReplyTarget>>> = const { RefCell::new(None) };
    static SUBCLASS: Cell<Option<&'static AnyClass>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reply {
    Idle,
    Pending,
    Queued(bool),
}

struct QuitState {
    request: Box<dyn Fn() -> bool>,
    reply: Cell<Reply>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "Term41NativeQuitReplyTarget"]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = QuitState]
    struct ReplyTarget;

    impl ReplyTarget {
        #[unsafe(method(term41DeliverTerminationReply:))]
        fn deliver(&self, _: Option<&AnyObject>) {
            if let Reply::Queued(approve) = self.ivars().reply.replace(Reply::Idle) {
                NSApplication::sharedApplication(MainThreadMarker::from(self))
                    .replyToApplicationShouldTerminate(approve);
            }
        }
    }
);

pub(super) struct NativeQuit {
    app: Retained<NSApplication>,
    delegate: Retained<ProtocolObject<dyn NSApplicationDelegate>>,
    original: &'static AnyClass,
    subclass: &'static AnyClass,
    target: Retained<ReplyTarget>,
}

impl NativeQuit {
    pub(super) fn install(request: impl Fn() -> bool + 'static) -> io::Result<Self> {
        let mtm = MainThreadMarker::new().expect("the macOS event loop runs on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        let delegate = app
            .delegate()
            .ok_or_else(|| io::Error::other("winit did not set a macOS application delegate"))?;
        let object: &AnyObject = (*delegate).as_ref();
        let original = object.class();
        let selector = sel!(applicationShouldTerminate:);
        if original.name() != c"WinitApplicationDelegate"
            || original.instance_method(selector).is_some()
        {
            return Err(io::Error::other(
                "unexpected winit application delegate on macOS",
            ));
        }
        let subclass = if let Some(class) = SUBCLASS.get() {
            class
        } else {
            let mut class = ClassBuilder::new(c"Term41WinitApplicationDelegate", original)
                .ok_or_else(|| {
                    io::Error::other("could not subclass the winit application delegate")
                })?;
            unsafe {
                class.add_method(selector, should_terminate as extern "C" fn(_, _, _) -> _);
            }
            let class = class.register();
            SUBCLASS.set(Some(class));
            class
        };
        if !subclass
            .superclass()
            .is_some_and(|class| ptr::eq(class, original))
            || subclass.instance_size() != original.instance_size()
        {
            return Err(io::Error::other(
                "incompatible winit application delegate subclass",
            ));
        }
        let state = QuitState {
            request: Box::new(request),
            reply: Cell::new(Reply::Idle),
        };
        let target: Retained<ReplyTarget> =
            unsafe { msg_send![super(mtm.alloc::<ReplyTarget>().set_ivars(state)), init] };
        ACTIVE.set(Some(Weak::new(&target)));
        app.setDelegate(None);
        unsafe { AnyObject::set_class(object, subclass) };
        app.setDelegate(Some(&delegate));
        Ok(Self {
            app,
            delegate,
            original,
            subclass,
            target,
        })
    }

    pub(super) fn reply(approve: bool) -> bool {
        let Some(target) = active_target() else {
            return false;
        };
        let state = target.ivars();
        match state.reply.get() {
            Reply::Idle => return false,
            Reply::Queued(_) => return true,
            Reply::Pending => state.reply.set(Reply::Queued(approve)),
        }
        unsafe {
            let modes = NSArray::from_slice(&[NSDefaultRunLoopMode, NSModalPanelRunLoopMode]);
            (**target).performSelector_withObject_afterDelay_inModes(
                sel!(term41DeliverTerminationReply:),
                None,
                0.0,
                &modes,
            );
        }
        true
    }
}

impl Drop for NativeQuit {
    fn drop(&mut self) {
        ACTIVE.set(None);
        unsafe { NSObject::cancelPreviousPerformRequestsWithTarget(&self.target) };
        if self.target.ivars().reply.replace(Reply::Idle) != Reply::Idle {
            self.app.replyToApplicationShouldTerminate(false);
        }
        let object: &AnyObject = (*self.delegate).as_ref();
        if ptr::eq(object.class(), self.subclass) {
            let installed = self.app.delegate().is_some_and(|delegate| {
                ptr::eq(
                    Retained::as_ptr(&delegate),
                    Retained::as_ptr(&self.delegate),
                )
            });
            if installed {
                self.app.setDelegate(None);
            }
            unsafe { object_setClass(ptr::from_ref(object).cast_mut(), self.original) };
            if installed {
                self.app.setDelegate(Some(&self.delegate));
            }
        }
    }
}

fn active_target() -> Option<Retained<ReplyTarget>> {
    ACTIVE.with(|active| active.borrow().as_ref().and_then(Weak::load))
}

extern "C" fn should_terminate(
    _: &AnyObject,
    _: Sel,
    sender: &NSApplication,
) -> NSApplicationTerminateReply {
    let Some(target) = active_target() else {
        return NSApplicationTerminateReply::TerminateCancel;
    };
    let state = target.ivars();
    if state.reply.get() != Reply::Idle {
        return NSApplicationTerminateReply::TerminateLater;
    }
    if sender.modalWindow().is_some()
        || !catch_unwind(AssertUnwindSafe(&state.request)).unwrap_or(false)
    {
        return NSApplicationTerminateReply::TerminateCancel;
    }
    state.reply.set(Reply::Pending);
    NSApplicationTerminateReply::TerminateLater
}
