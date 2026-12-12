#[cfg(target_os = "macos")]
#[path = "../src/app/macos_quit.rs"]
mod macos_quit;

#[cfg(target_os = "macos")]
fn main() {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::sel;
    use objc2_app_kit::NSApplication;
    use objc2_foundation::NSArray;
    use objc2_foundation::NSDefaultRunLoopMode;
    use objc2_foundation::NSObjectNSDelayedPerforming;
    use winit::application::ApplicationHandler;
    use winit::event_loop::ActiveEventLoop;
    use winit::event_loop::EventLoop;
    use winit::event_loop::EventLoopProxy;
    use winit::window::Window;

    enum Event {
        Quit,
        RendererStopped,
    }

    struct Handler {
        window: Option<Arc<Window>>,
        proxy: EventLoopProxy<Event>,
        requests: usize,
        ready_to_terminate: bool,
        done: PathBuf,
    }

    impl ApplicationHandler<Event> for Handler {
        fn resumed(
            &mut self,
            event_loop: &ActiveEventLoop,
        ) {
            self.window = Some(Arc::new(
                event_loop
                    .create_window(Window::default_attributes())
                    .unwrap(),
            ));
            let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
            schedule_quit(&app);
        }

        fn user_event(
            &mut self,
            _: &ActiveEventLoop,
            event: Event,
        ) {
            match event {
                Event::Quit => {
                    self.requests += 1;
                    if self.requests == 1 {
                        assert!(macos_quit::NativeQuit::reply(false));
                        assert!(macos_quit::NativeQuit::reply(true));
                        let app =
                            NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
                        schedule_quit(&app);
                    } else {
                        assert_eq!(self.requests, 2);
                        let window = self.window.take().unwrap();
                        let proxy = self.proxy.clone();
                        std::thread::spawn(move || {
                            window.request_redraw();
                            drop(window);
                            assert!(proxy.send_event(Event::RendererStopped).is_ok());
                        });
                    }
                }
                Event::RendererStopped => {
                    self.ready_to_terminate = true;
                    assert!(macos_quit::NativeQuit::reply(true));
                }
            }
        }

        fn window_event(
            &mut self,
            _: &ActiveEventLoop,
            _: winit::window::WindowId,
            _: winit::event::WindowEvent,
        ) {
        }

        fn exiting(
            &mut self,
            _: &ActiveEventLoop,
        ) {
            assert_eq!(self.requests, 2);
            assert!(self.ready_to_terminate);
            std::fs::write(&self.done, "approved").unwrap();
        }
    }

    fn schedule_quit(app: &NSApplication) {
        unsafe {
            let modes = NSArray::from_slice(&[NSDefaultRunLoopMode]);
            (***app).performSelector_withObject_afterDelay_inModes(
                sel!(terminate:),
                None,
                0.0,
                &modes,
            );
        }
    }

    if let Some(done) = std::env::var_os("TERM41_NATIVE_QUIT_TEST_DONE") {
        let event_loop = EventLoop::with_user_event().build().unwrap();
        let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
        let original = app.delegate().unwrap();
        let original_object: &AnyObject = (*original).as_ref();
        let original_class = original_object.class();
        drop(macos_quit::NativeQuit::install(|| false).unwrap());
        assert!(std::ptr::eq(original_object.class(), original_class));
        assert!(!macos_quit::NativeQuit::reply(true));
        let proxy = event_loop.create_proxy();
        let quit_proxy = proxy.clone();
        let _quit =
            macos_quit::NativeQuit::install(move || quit_proxy.send_event(Event::Quit).is_ok())
                .unwrap();
        let installed = app.delegate().unwrap();
        assert_eq!(Retained::as_ptr(&original), Retained::as_ptr(&installed));
        let mut handler = Handler {
            window: None,
            proxy,
            requests: 0,
            ready_to_terminate: false,
            done: done.into(),
        };
        event_loop.run_app(&mut handler).unwrap();
        panic!("AppKit did not terminate the app");
    }

    let dir = tempfile::tempdir().unwrap();
    let done = dir.path().join("done");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .env("TERM41_NATIVE_QUIT_TEST_DONE", &done)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "native quit subprocess: {status}");
            assert_eq!(std::fs::read_to_string(&done).unwrap(), "approved");
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("native quit did not complete");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}
