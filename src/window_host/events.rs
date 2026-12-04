use std::sync::Arc;

use config41::keybindings::Action;
use renderer_sw41::StartupPresenter;
use renderer41::startup_snapshot_path;
use winit::application::ApplicationHandler;
use winit::event::ElementState;
use winit::event::Ime;
use winit::event::MouseScrollDelta;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::ControlFlow;
use winit::keyboard::Key;
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::Window;
use winit::window::WindowId;

use super::AppEvent;
use super::InputRuntime;
use super::PhysicalModifierState;
use super::RecordingPopupState;
use super::TabId;
use super::WindowHost;
use super::apply_terminal_effects;
use super::dismiss_recording_popup;
use super::handle_cursor_moved;
use super::handle_focus_event;
use super::handle_ime_commit;
use super::handle_key_event;
use super::handle_key_release;
use super::handle_modifiers_changed;
use super::handle_mouse_input;
use super::handle_mouse_wheel;
use super::notify_interaction_changed;
use super::present_startup_frame;
use super::refresh_command_editor_view;
use super::request_due_startup_redraw;
use super::request_window_size_for_tab;
use super::resolve_clipboard_request;
use super::resolve_kitty_file_request;
use super::run_selection_autoscroll;
use super::send;
use super::show_toast;
use super::sync_modifier_key_from_keyboard_event;
use super::update_hovered_tab_bar_button;
use super::update_preedit;
use super::update_toast_view;
use crate::APP_START_TIME;
use crate::INITIAL_COLS;
use crate::INITIAL_ROWS;
use crate::renderer::PreeditState;
use crate::renderer::RenderEvent;
use crate::renderer::compute_gutter_width;
use crate::unpark_thread_if_started;

impl ApplicationHandler<AppEvent> for WindowHost {
    fn about_to_wait(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        request_due_startup_redraw(&mut self.startup, self.window.as_ref(), event_loop);
        run_selection_autoscroll(self, event_loop);
    }

    fn user_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        event: AppEvent,
    ) {
        match event {
            AppEvent::SetTitle(title) => {
                if let Some(w) = &self.window {
                    w.set_title(&title);
                }
            }
            AppEvent::RequestUserAttention => {
                if let Some(w) = &self.window {
                    w.request_user_attention(Some(winit::window::UserAttentionType::Informational));
                }
            }
            AppEvent::RequestStartupRedraw => {
                if self.startup.presenter.is_some()
                    && let Some(window) = &self.window
                {
                    window.request_redraw();
                }
            }
            #[cfg(feature = "hardware-accelerated")]
            AppEvent::ReleaseStartupSurface => {
                info!(
                    "Releasing startup surface: {} ms",
                    APP_START_TIME.get().unwrap().elapsed().as_millis()
                );
                self.startup.presenter = None;
                self.startup.next_redraw = None;
                if let Some(tx) = self.startup.release_tx.take() {
                    let _ = tx.send(std::mem::take(&mut self.startup.tabs));
                }
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            AppEvent::UseSoftwareRenderer => {
                if self.startup.presenter.is_none() {
                    error!("software: cannot create a drawing surface for this window");
                    event_loop.exit();
                    return;
                }
                if let Some(tx) = self.startup.release_tx.take() {
                    let _ = tx.send(std::mem::take(&mut self.startup.tabs));
                }
            }
            AppEvent::SoftwareScriptOutput(output) => {
                self.startup.script_output = Some(output);
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            AppEvent::SoftwareBackground {
                path,
                opacity,
                replace,
            } => {
                if let Some(presenter) = &mut self.startup.presenter {
                    presenter.set_background(path, opacity, replace);
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            AppEvent::SoftwareBell => {
                if let Some(presenter) = &mut self.startup.presenter {
                    presenter.notify_bell();
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            AppEvent::SoftwareLayout {
                fonts,
                gutter,
                new_tab_text,
            } => {
                if let Some(presenter) = &mut self.startup.presenter {
                    presenter.set_layout(*fonts, gutter);
                    self.metrics.new_tab_text = new_tab_text;
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            AppEvent::ApplyTerminalEffects { tab_id, effects } => {
                apply_terminal_effects(self, tab_id, effects);
            }
            AppEvent::OpenInputTab {
                tab_id,
                endpoint,
                start_terminal,
            } => {
                self.input.endpoints.insert(tab_id, *endpoint);
                activate_input_tab(self, Some(tab_id));
                start_terminal();
            }
            AppEvent::RemoveInputEndpoint(tab_id) => {
                self.input.endpoints.remove(&tab_id);
                self.render
                    .input_state
                    .lock()
                    .command_editor_views
                    .remove(&tab_id);
                self.startup.tabs.retain(|tab| tab.id != tab_id);
            }
            AppEvent::SetActiveInputTab(tab_id) => {
                activate_input_tab(self, tab_id);
            }
            AppEvent::ResolveClipboardRequest {
                tab_id,
                request,
                decision,
            } => {
                resolve_clipboard_request(&mut self.input, tab_id, request, decision);
            }
            AppEvent::ResolveKittyFileRequest {
                tab_id,
                request,
                decision,
            } => {
                resolve_kitty_file_request(&mut self.input, tab_id, *request, decision);
            }
            AppEvent::DismissRecordingPopup(token) => {
                let dismiss = matches!(
                    self.modals.recording_popup,
                    Some(RecordingPopupState::Completed { token: current }) if current == token
                );
                if dismiss {
                    dismiss_recording_popup(
                        &mut self.modals,
                        &self.input,
                        &mut self.render,
                        &self.startup,
                        self.window.as_ref(),
                    );
                }
            }
            AppEvent::ShowToast(message) => {
                show_toast(self, message);
            }
            AppEvent::DismissToast(token) => {
                if token + 1 == self.modals.next_toast_token {
                    update_toast_view(self, None);
                }
            }
        }
    }

    fn resumed(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        if self.window.is_some() {
            return;
        }

        let pixel_width =
            INITIAL_COLS * self.metrics.cell_width + compute_gutter_width(self.metrics.cell_width);
        let pixel_height = INITIAL_ROWS * self.metrics.cell_height
            + renderer41::layout::tab_bar_height(self.metrics.cell_height);
        let transparent = self.metrics.opacity < 1.0;
        // LogicalSize so the window occupies the same visual area regardless
        // of the monitor's DPI scale factor. Cell metrics are computed at 1x
        // here; the render thread rescales them once it knows the actual
        // scale factor.
        let attrs = Window::default_attributes()
            .with_decorations(false)
            .with_title("term41")
            .with_transparent(transparent)
            .with_inner_size(winit::dpi::LogicalSize::new(pixel_width, pixel_height));

        // On Wayland, also set the app ID and class to help with
        // compositor-specific configuration. The app ID is supposed to be
        // the executable name, but winit doesn't have a way to get that
        // directly, so we just hardcode it.
        #[cfg(target_os = "linux")]
        let attrs = attrs.with_name("com.jesterhearts.term41", "com.jesterhearts.term41");

        let window = Arc::new(event_loop.create_window(attrs).expect("create window"));
        let startup_window_size = window.inner_size();

        let scale_factor = self
            .metrics
            .startup_dpi_scale
            .map(|s| s as f64)
            .unwrap_or_else(|| window.scale_factor());
        let startup_background = startup_snapshot_path();
        self.startup.presenter = self.startup.font_system.take().and_then(|fonts| {
            StartupPresenter::new(
                window.clone(),
                fonts,
                scale_factor,
                self.metrics.startup_gutter,
                startup_background,
                *APP_START_TIME.get().unwrap(),
            )
        });
        if present_startup_frame(self, event_loop, &window) {
            window.request_redraw();
        }

        // Opt into IME events. `ImePurpose::Terminal` is a hint some
        // Wayland compositors and Android IMEs use to expose extra keys
        // (arrows, Tab, etc.) that wouldn't normally appear on a text-input
        // OSK; on platforms that don't understand it, it's a no-op.
        window.set_ime_allowed(true);
        window.set_ime_purpose(winit::window::ImePurpose::Terminal);

        if let Some(tx) = self.render.window_tx.take() {
            let _ = tx.send((window.clone(), event_loop.owned_display_handle()));
        }

        self.metrics.window_size = (startup_window_size.width, startup_window_size.height);
        self.window = Some(window);

        if self.startup.next_redraw.is_none() {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let ev = match event {
            WindowEvent::CloseRequested => {
                send(&mut self.render, RenderEvent::Action(Action::CloseWindow));
                return;
            }

            WindowEvent::Resized(size) => {
                sync_window_visibility(self);
                update_hovered_tab_bar_button(&self.render, None);
                self.metrics.window_size = (size.width, size.height);
                refresh_command_editor_view(self);
                RenderEvent::Resized {
                    width: size.width,
                    height: size.height,
                }
            }

            WindowEvent::RedrawRequested => {
                if let Some(window) = self.window.as_ref().cloned()
                    && present_startup_frame(self, event_loop, &window)
                {
                    return;
                }
                return;
            }

            WindowEvent::Focused(f) => {
                sync_window_visibility(self);
                if !f {
                    update_hovered_tab_bar_button(&self.render, None);
                    self.keyboard.physical_modifiers = PhysicalModifierState::default();
                    self.keyboard.forwarded_keys.clear();
                    self.render.input_state.lock().tab_drag = None;
                    self.mouse.mouse_buttons.left = false;
                    if let Some(window) = &self.window {
                        window.set_cursor(winit::window::CursorIcon::Default);
                    }
                }
                handle_focus_event(
                    &mut self.input,
                    &mut self.render,
                    &self.startup,
                    self.window.as_ref(),
                    f,
                );
                return;
            }

            WindowEvent::Occluded(occluded) => {
                self.window_occluded = occluded;
                sync_window_visibility(self);
                return;
            }

            WindowEvent::KeyboardInput { event, .. } => {
                let key_without_modifiers = event.key_without_modifiers();
                let text_with_all_modifiers =
                    event.text_with_all_modifiers().map(smol_str::SmolStr::new);
                sync_modifier_key_from_keyboard_event(
                    &mut self.keyboard,
                    event.physical_key,
                    event.state,
                );
                if event.state == ElementState::Released {
                    handle_key_release(self, event);
                    return;
                }
                match &event.logical_key {
                    Key::Character(_) | Key::Named(_) => handle_key_event(
                        self,
                        event,
                        key_without_modifiers,
                        text_with_all_modifiers,
                    ),
                    _ => return,
                }
                return;
            }

            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                update_hovered_tab_bar_button(&self.render, None);
                RenderEvent::ScaleFactorChanged { scale_factor }
            }

            WindowEvent::ModifiersChanged(mods) => {
                handle_modifiers_changed(&mut self.input, &mut self.keyboard, mods.state());
                return;
            }

            WindowEvent::CursorMoved { position, .. } => {
                handle_cursor_moved(self, position.x, position.y);
                return;
            }

            WindowEvent::CursorLeft { .. } => {
                update_hovered_tab_bar_button(&self.render, None);
                notify_interaction_changed(
                    &self.input,
                    &mut self.render,
                    &self.startup,
                    self.window.as_ref(),
                );
                return;
            }

            WindowEvent::MouseInput { state, button, .. } => {
                handle_mouse_input(self, state == ElementState::Pressed, button);
                return;
            }

            WindowEvent::MouseWheel { delta, .. } => {
                let (x, y, pixels) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x as f64, y as f64, false),
                    MouseScrollDelta::PixelDelta(pos) => (pos.x, pos.y, true),
                };
                handle_mouse_wheel(self, x, y, pixels);
                return;
            }

            WindowEvent::Ime(ime) => match ime {
                Ime::Enabled => return,
                Ime::Disabled => {
                    self.keyboard.ime_preedit_active = false;
                    update_preedit(self, None);
                    return;
                }
                Ime::Preedit(text, cursor) => {
                    self.keyboard.ime_preedit_active = !text.is_empty();
                    let preedit = (!text.is_empty()).then_some(PreeditState { text, cursor });
                    update_preedit(self, preedit);
                    return;
                }
                Ime::Commit(text) => {
                    handle_ime_commit(self, &text);
                    self.keyboard.ime_preedit_active = false;
                    update_preedit(self, None);
                    return;
                }
            },

            _ => return,
        };
        send(&mut self.render, ev);
    }
}

fn activate_input_tab(
    host: &mut WindowHost,
    tab_id: Option<TabId>,
) {
    let previous = host.input.active_tab;
    host.input.active_tab = tab_id;
    if let Some(previous) = previous.filter(|previous| Some(*previous) != tab_id) {
        sync_tab_visibility(&host.input, previous);
    }
    if let Some(tab_id) = tab_id {
        sync_tab_visibility(&host.input, tab_id);
        request_window_size_for_tab(host, tab_id);
    }
    refresh_command_editor_view(host);
}

fn sync_window_visibility(host: &mut WindowHost) {
    // Windows does not emit Occluded when minimized. Also, on X11 winit
    // updates is_visible after delivering Occluded, so rely on the event.
    let hidden = host.window_occluded
        || host
            .window
            .as_ref()
            .is_some_and(|window| window.is_minimized() == Some(true));
    if host.input.window_hidden != hidden {
        host.input.window_hidden = hidden;
        if let Some(tab_id) = host.input.active_tab {
            sync_tab_visibility(&host.input, tab_id);
        }
    }
}

fn sync_tab_visibility(
    input: &InputRuntime,
    tab_id: TabId,
) {
    let Some(endpoint) = input.endpoints.get(&tab_id) else {
        return;
    };
    let hidden = input.window_hidden || input.active_tab != Some(tab_id);
    if endpoint.terminal.lock().set_view_hidden(hidden) {
        unpark_thread_if_started(&endpoint.terminal_thread);
    }
}
