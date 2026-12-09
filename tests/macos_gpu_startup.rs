#[cfg(target_os = "macos")]
fn main() {
    use std::sync::Arc;
    use std::time::Instant;

    use config41::PowerPreference;
    use config41::VSync;
    use renderer_hw41::Renderer;
    use winit::application::ApplicationHandler;
    use winit::event::WindowEvent;
    use winit::event_loop::ActiveEventLoop;
    use winit::event_loop::EventLoop;
    use winit::window::Window;
    use winit::window::WindowId;

    struct Startup {
        initialized: bool,
    }

    impl ApplicationHandler for Startup {
        fn resumed(
            &mut self,
            event_loop: &ActiveEventLoop,
        ) {
            let window = Arc::new(
                event_loop
                    .create_window(Window::default_attributes())
                    .unwrap(),
            );
            let prepared = Renderer::prepare(
                event_loop.owned_display_handle(),
                PowerPreference::Auto,
                None,
                1.0,
            )
            .expect("prepare the GPU renderer on macOS");
            let _renderer =
                Renderer::from_prepared(prepared, window, 1.0, false, VSync::On, Instant::now())
                    .expect("attach the GPU renderer to the window");
            self.initialized = true;
            event_loop.exit();
        }

        fn window_event(
            &mut self,
            _: &ActiveEventLoop,
            _: WindowId,
            _: WindowEvent,
        ) {
        }
    }

    let mut startup = Startup { initialized: false };
    EventLoop::new().unwrap().run_app(&mut startup).unwrap();
    assert!(startup.initialized);
}

#[cfg(not(target_os = "macos"))]
fn main() {}
