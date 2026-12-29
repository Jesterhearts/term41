mod ime;
pub(super) mod sizing;
mod tab_lifecycle;
#[cfg(test)]
mod tests;

use std::time::Instant;

pub(crate) use sizing::create_window;
use sizing::initial_window_dimensions;
pub(crate) use sizing::initial_window_size;
#[cfg(test)]
pub(crate) use sizing::request_window_grid_size;
#[cfg(test)]
pub(crate) use tab_lifecycle::activate_input_tab;
pub(crate) use tab_lifecycle::open_input_tab;
pub(crate) use tab_lifecycle::open_input_tab_after;
pub(crate) use tab_lifecycle::queue_input_tab;
pub(crate) use tab_lifecycle::request_close_other_tabs;
pub(crate) use tab_lifecycle::request_close_pane;
pub(crate) use tab_lifecycle::request_close_tab;
pub(crate) use tab_lifecycle::request_split_pane;
pub(crate) use tab_lifecycle::select_input_pane;
pub(crate) use tab_lifecycle::select_input_tab;
use tab_lifecycle::set_window_focus;
use tab_lifecycle::sync_window_visibility;
use winit::event::ElementState;
use winit::event::MouseScrollDelta;
use winit::event::WindowEvent;
use winit::keyboard::Key;
#[cfg(test)]
use winit::keyboard::PhysicalKey;
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
#[cfg(target_os = "linux")]
use winit::window::Window;

use super::CommandMessage;
use super::ImeOwner;
use super::NewTabEvent;
use super::PhysicalModifierState;
use super::TabMessage;
use super::ViewId;
use super::WindowHost;
use super::WindowMessage;
use super::command_runtime::command_editor_config;
use super::command_runtime::refresh_command_editor_view;
use super::handle_key_release;
use super::input::retry_focus_reports;
use super::kitty_files::finish_kitty_file_request;
use super::permission_dispatch::receive_permission_requests;
use super::present_startup_frame;
use super::request_due_startup_redraw;
use crate::renderer::RenderEvent;
use crate::window_host::input::apply_window_effects;
use crate::window_host::input::handle_key_event;
use crate::window_host::input::handle_modifiers_changed;
use crate::window_host::input::sync_modifier_key_from_keyboard_event;
use crate::window_host::interaction::InteractionResetScope;
use crate::window_host::interaction::PtyWriteKind;
use crate::window_host::interaction::send;
use crate::window_host::interaction::show_toast;
use crate::window_host::interaction::update_hovered_tab_bar_button;
use crate::window_host::interaction::update_toast_view;
use crate::window_host::mouse::handle_cursor_moved;
use crate::window_host::mouse::handle_mouse_input;
use crate::window_host::mouse::handle_mouse_wheel;
use crate::window_host::selection::run_selection_autoscroll;

pub(super) fn expire_local_pastes(
    host: &mut WindowHost,
    now: Instant,
) -> Option<Instant> {
    let (deadline, expired_review) = super::paste::expire_pastes(host, now);
    if expired_review {
        super::permission_dispatch::discard_stale_raw_paste_permissions(host);
    }
    deadline
}

impl WindowHost {
    fn handle_command_message(
        &mut self,
        message: CommandMessage,
    ) {
        match message {
            CommandMessage::RecentHistoryLoaded { key, entries } => {
                self.command
                    .recent_history
                    .finish(key, entries, Instant::now());
                refresh_command_editor_view(self);
            }
            CommandMessage::AllHistoryLoaded(generation, entries) => {
                super::history_actions::show_history_deletion(self, generation, entries);
            }
            CommandMessage::HistoryDeletionFiltered(generation, view) => {
                super::history_actions::finish_history_deletion_filter(self, generation, view);
            }
            CommandMessage::HistoryMutationFinished(result) => {
                let message = result.unwrap_or_else(|message| message);
                show_toast(self, message);
            }
            CommandMessage::CatalogLoaded(catalog) => {
                self.command.catalogs.finish(catalog);
                refresh_command_editor_view(self);
            }
            CommandMessage::EditorConfigChanged => {
                for endpoint in self.input.endpoints.values_mut() {
                    endpoint.shell_editor.editor.invalidate_completions();
                }
                // An input event may have published a view using the old config
                // after the renderer cleared the candidates.
                self.render
                    .input_state
                    .lock()
                    .invalidate_command_editor_completion_views();
                refresh_command_editor_view(self);
            }
            CommandMessage::PathCompletionLoaded {
                tab_id,
                generation,
                result,
            } => {
                super::path_completion::finish_path_completion(self, tab_id, generation, result);
            }
        }
    }

    pub(crate) fn invalidate_persistent_history(&mut self) {
        super::history_actions::refresh_history_deletion(self);
        self.command.recent_history.invalidate();
        self.command.merged_history = Default::default();
        for endpoint in self.input.endpoints.values_mut() {
            endpoint
                .shell_editor
                .editor
                .invalidate_history_completions();
        }
        refresh_command_editor_view(self);
    }

    pub(crate) fn handle_tab_message(
        &mut self,
        id: ViewId,
        message: TabMessage,
    ) {
        match message {
            TabMessage::NotificationReply { group, bytes } => {
                let Some(endpoint) = self.input.endpoints.get(&id) else {
                    return;
                };
                if !endpoint
                    .terminal
                    .lock()
                    .pane()
                    .protocol
                    .feature_permissions
                    .notifications
                {
                    return;
                }
                if let Err(error) = endpoint
                    .writer
                    .reply_writer()
                    .write(bytes, Some((endpoint.foreground.clone(), group)))
                {
                    log::debug!("Could not deliver notification report: {error}");
                }
            }
            TabMessage::LaunchCommandFinished(code) => {
                super::notifications::command_finished(self, id, code.map(i64::from));
            }
            TabMessage::TerminalEffects(effects) => apply_window_effects(self, id, effects.take()),
            TabMessage::PtyWriteFailed(error) => {
                show_toast(
                    self,
                    format!(
                        "Tab {}: terminal input failed; queued input may have been lost: {error}",
                        id.0
                    ),
                );
            }
            TabMessage::ClipboardWritten(outcome) => {
                super::selection::report_clipboard_write_outcome(
                    self,
                    outcome,
                    "Could not copy to the clipboard",
                );
            }
            TabMessage::PermissionRequestsReady => receive_permission_requests(self, id),
            TabMessage::KittyFileReady(file) => finish_kitty_file_request(self, id, *file),
            TabMessage::RecordingReady(result) => {
                crate::window_host::recording::finish_recording_start(self, id, result)
            }
            TabMessage::RecordingFinished(result) => {
                super::recording::finish_recording(self, result)
            }
            TabMessage::SelectionCopied { outcome, clear } => {
                super::selection::finish_copy_selection(self, id, outcome, clear);
            }
            TabMessage::ShellHistoryLoaded {
                limit,
                provider,
                entries,
            } => {
                let config = command_editor_config(&self.render);
                if let Some(endpoint) = self.input.endpoints.get_mut(&id)
                    && super::editor_history::finish_shell_history_load(
                        endpoint, &config, limit, provider, entries,
                    )
                    && self.input.active_tab == Some(id)
                {
                    refresh_command_editor_view(self);
                }
            }
            TabMessage::LocalPasteReady {
                id: paste_id,
                paste,
            } => {
                if let Some(request) = super::paste::finish_local_paste(self, id, paste_id, paste) {
                    super::permission_dispatch::request_permission(self, id, request);
                }
            }
        }
    }

    pub(crate) fn tick(&mut self) -> Option<Instant> {
        let now = Instant::now();
        request_due_startup_redraw(&mut self.startup, self.window.as_ref(), now);
        run_selection_autoscroll(self, now);
        let clipboard_deadline = expire_local_pastes(self, now);
        let focus_deadline = retry_focus_reports(self, now);
        let path_completion_deadline = super::path_completion::tick_path_completion(self, now);
        let job_deadline = super::notifications::tick(self, now);
        if self
            .modals
            .toast_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.modals.toast_deadline = None;
            update_toast_view(self, None);
        }
        self.startup
            .next_redraw
            .into_iter()
            .chain(self.mouse.selection_autoscroll_next)
            .chain(self.modals.toast_deadline)
            .chain(clipboard_deadline)
            .chain(focus_deadline)
            .chain(path_completion_deadline)
            .chain(job_deadline)
            .min()
    }

    pub(crate) fn request_surface_commit(&self) {
        if self.startup.presenter.is_some() {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        } else {
            self.render.thread_handle.notify();
        }
    }

    pub(crate) fn update_backdrop_blur(
        &mut self,
        blur: config41::BackgroundBlur,
    ) {
        if self.backdrop.set_blur(blur).needs_surface_commit() {
            self.request_surface_commit();
        }
    }

    pub(in crate::window_host) fn sync_backdrop_size(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        if self
            .backdrop
            .sync_window_size(window)
            .needs_surface_commit()
        {
            self.request_surface_commit();
        }
    }

    pub(crate) fn handle_message(
        &mut self,
        event: WindowMessage,
    ) -> Result<(), &'static str> {
        match event {
            WindowMessage::SetTitle(title) => {
                if let Some(w) = &self.window {
                    w.set_title(&title);
                }
            }
            WindowMessage::RequestUserAttention => {
                if let Some(w) = &self.window {
                    w.request_user_attention(Some(winit::window::UserAttentionType::Informational));
                }
            }
            WindowMessage::Software(message) => self.handle_software_message(message)?,
            #[cfg(feature = "hardware-accelerated")]
            WindowMessage::Surface(message) => self.handle_surface_message(message),
            WindowMessage::Tab(message) => self.handle_tab_lifecycle_message(message),
            WindowMessage::Command(message) => self.handle_command_message(message),
            WindowMessage::Close(message) => self.handle_close_message(message),
            WindowMessage::InitialFontMetrics {
                cell_width,
                cell_height,
                gutter,
            } => {
                let mut requested_resize = false;
                if let Some(initial) = self.metrics.initial_size.take()
                    && let Some(window) = &self.window
                    && <(u32, u32)>::from(window.inner_size()) == initial
                    && !window.is_maximized()
                    && window.fullscreen().is_none()
                {
                    let (width, height) = initial_window_dimensions(
                        self.metrics.initial_grid,
                        cell_width,
                        cell_height,
                        gutter,
                    );
                    let target = Self::fit_window_size(
                        window,
                        (width, height).into(),
                        window.scale_factor(),
                    );
                    if target != window.inner_size() {
                        requested_resize = self.request_inner_size(target);
                    }
                }
                if !requested_resize {
                    super::interaction::send(&self.render, RenderEvent::InitialFontResizeDeclined);
                }
            }
            WindowMessage::ShowToast(message) => {
                show_toast(self, message);
            }
            WindowMessage::DownloadFinished(approval, result) => {
                match super::downloads::finish_save(self, &approval, result) {
                    Some(super::downloads::SaveFollowup::ConfirmCopy(tab, request)) => {
                        super::permission_dispatch::request_permission(self, tab, request);
                        super::modals::advance_pending_modals(self);
                    }
                    Some(super::downloads::SaveFollowup::AdvanceModals) => {
                        super::modals::advance_pending_modals(self);
                    }
                    None => {}
                }
            }
        }
        Ok(())
    }

    pub(crate) fn handle_window_event(
        &mut self,
        event: WindowEvent,
        over_another_bar: bool,
    ) {
        self.handle_window_event_with_preedit(event, over_another_bar, None);
    }

    pub(super) fn handle_window_event_with_preedit(
        &mut self,
        event: WindowEvent,
        over_another_bar: bool,
        queued_preedit: Option<bool>,
    ) {
        if let WindowEvent::KeyboardInput { event, .. } = &event {
            let prev_effective = self.keyboard.effective_modifiers();
            sync_modifier_key_from_keyboard_event(
                &mut self.keyboard,
                event.physical_key,
                &event.logical_key,
                event.state,
            );
            if self.keyboard.effective_modifiers() != prev_effective {
                super::input::sync_url_hover_modifiers(self);
            }
        }
        if let WindowEvent::Ime(ime) = event {
            self.handle_ime_event(ime);
            return;
        }
        let composition_awaits_replay =
            queued_preedit.is_some() && self.keyboard.ime_owner == Some(ImeOwner::PendingTab);
        if !composition_awaits_replay
            && matches!(
                self.keyboard.ime_owner,
                Some(ImeOwner::Tab { .. } | ImeOwner::PendingTab)
            )
            && matches!(event, WindowEvent::MouseInput { .. })
        {
            self.cancel_stale_ime_owner(super::input::active_ime_owner(self));
        }
        if let WindowEvent::KeyboardInput {
            event: key,
            is_synthetic,
            ..
        } = &event
            && self.should_buffer_tab_key(key.physical_key, key.state, key.repeat, *is_synthetic)
        {
            let modifiers = self.keyboard.modifiers;
            let event = if key.state == ElementState::Pressed
                && !key.repeat
                && super::input::is_dedicated_new_tab_shortcut(
                    self,
                    &key.logical_key,
                    &key.key_without_modifiers(),
                    key.physical_key,
                    modifiers,
                ) {
                NewTabEvent::OpenFromShortcut
            } else {
                let ime_preedit_active = queued_preedit.unwrap_or_else(|| {
                    self.keyboard.ime_preedit_active
                        && self.keyboard.ime_owner == Some(ImeOwner::PendingTab)
                });
                NewTabEvent::Input {
                    event,
                    modifiers,
                    lock_keys: self.keyboard.lock_keys,
                    physical_modifiers: self.keyboard.physical_modifiers,
                    ime_preedit_active,
                }
            };
            if let Some(input) = &mut self.input.new_tab_input {
                input.push(event);
            }
            return;
        }
        let ev = match event {
            WindowEvent::CloseRequested => {
                send(
                    &self.render,
                    RenderEvent::Action(crate::window_host::RenderAction::CloseWindow),
                );
                return;
            }

            WindowEvent::Moved(_) => {
                // X11 can deliver Moved before updating current_monitor.
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                return;
            }
            WindowEvent::Resized(size) => {
                self.update_monitor_size(false);
                self.handle_resize(size);
                return;
            }

            WindowEvent::RedrawRequested => {
                self.update_monitor_size(false);
                #[cfg(feature = "hardware-accelerated")]
                if let Some(ready) = self.render.frame_ready.take() {
                    // Permission to draw is not a change to the scene. Keep
                    // wallpaper-only frames eligible for replay.
                    ready.store(true, std::sync::atomic::Ordering::Release);
                    if let Some(thread) = self.render.thread_handle.thread_handle().get() {
                        thread.unpark();
                    }
                    return;
                }
                if let Some(window) = self.window.clone() {
                    present_startup_frame(self, &window);
                }
                if self.startup.presenter.is_none() {
                    self.render.thread_handle.notify();
                }
                return;
            }

            WindowEvent::Focused(f) => {
                if self.input.window_focused != f {
                    self.invalidate_ime_cursor_area();
                }
                sync_window_visibility(self);
                if !f {
                    super::paste::note_input_after_paste(self);
                    let keep_tab_drag = x11_tab_drag_has_pointer_grab(self);
                    self.reset_transient_interaction(InteractionResetScope::FocusLost {
                        keep_tab_drag,
                    });
                    self.cancel_pending_tab_input(
                        "Queued input canceled when the window lost focus",
                    );
                    self.keyboard.modifiers = Default::default();
                    self.keyboard.physical_modifiers = PhysicalModifierState::default();
                    let tabs: Vec<_> = self.input.endpoints.keys().copied().collect();
                    for tab in tabs {
                        super::input::release_tab_keys(self, tab);
                        crate::window_host::mouse::release_tab_mouse_buttons(self, tab);
                    }
                    self.keyboard.local_keys.clear();
                    if !keep_tab_drag {
                        self.mouse.mouse_buttons = Default::default();
                        self.set_cursor_icon(winit::window::CursorIcon::Default);
                    }
                }
                set_window_focus(self, f);
                if f {
                    self.sync_backdrop_size();
                    super::mouse::update_pointer(self);
                }
                self.notify_interaction_changed();
                return;
            }

            WindowEvent::Occluded(occluded) => {
                self.window_occluded = occluded;
                sync_window_visibility(self);
                if !occluded {
                    self.render.thread_handle.notify();
                }
                return;
            }

            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                if event.state == ElementState::Released {
                    handle_key_release(self, event.physical_key);
                    return;
                }
                if is_synthetic {
                    return;
                }
                if event.logical_key == Key::Named(winit::keyboard::NamedKey::Escape)
                    && self.render.input_state.lock().tab_drag.is_some()
                {
                    crate::window_host::mouse::finish_tab_drag(self);
                    return;
                }
                handle_key_event(self, event, queued_preedit);
                return;
            }

            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.update_monitor_size(false);
                if let Some(size) = self.window.as_ref().map(|window| window.inner_size())
                    && self
                        .backdrop
                        .set_physical_size(size, scale_factor)
                        .needs_surface_commit()
                {
                    self.request_surface_commit();
                }
                update_hovered_tab_bar_button(&self.render, None);
                RenderEvent::ScaleFactorChanged { scale_factor }
            }

            WindowEvent::ModifiersChanged(mods) => {
                handle_modifiers_changed(self, mods.state());
                return;
            }

            WindowEvent::CursorMoved { position, .. } => {
                handle_cursor_moved(self, position.x, position.y, over_another_bar);
                return;
            }

            WindowEvent::CursorLeft { .. } => {
                self.reset_transient_interaction(InteractionResetScope::CursorLeft);
                let hovered = self.mouse.hovered_pane.take();
                if let Some(tab) = hovered {
                    notify_pointer_left(self, tab);
                }
                if let Some(tab) = self.input.active_tab
                    && Some(tab) != hovered
                {
                    notify_pointer_left(self, tab);
                }
                self.notify_interaction_changed();
                return;
            }

            WindowEvent::MouseInput { state, button, .. } => {
                if state == ElementState::Pressed {
                    super::paste::note_input_after_paste(self);
                }
                handle_mouse_input(
                    self,
                    state == ElementState::Pressed,
                    button,
                    over_another_bar,
                );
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

            _ => return,
        };
        send(&self.render, ev);
    }
}

pub(super) fn notify_pointer_left(
    host: &mut WindowHost,
    tab: ViewId,
) {
    let Some(target) = host.input.endpoints.get_mut(&tab) else {
        return;
    };
    let effects = terminal41::apply_host_input(
        &mut target.terminal.lock(),
        terminal41::HostInput::PointerLeft,
    );
    if !effects.is_empty() {
        target.terminal_thread.notify();
        if let Err(error) = target.writer.write_owned_reply(effects.host_bytes) {
            host.show_pty_write_error(error, PtyWriteKind::Reply);
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowDisplayBackend {
    X11,
    Wayland,
    Other,
}

#[cfg(target_os = "linux")]
pub(super) fn window_display_backend(window: &Window) -> WindowDisplayBackend {
    use winit::raw_window_handle::HasWindowHandle;
    use winit::raw_window_handle::RawWindowHandle;

    match window.window_handle().ok().map(|handle| handle.as_raw()) {
        Some(RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)) => WindowDisplayBackend::X11,
        Some(RawWindowHandle::Wayland(_)) => WindowDisplayBackend::Wayland,
        _ => WindowDisplayBackend::Other,
    }
}

fn x11_tab_drag_has_pointer_grab(host: &WindowHost) -> bool {
    #[cfg(target_os = "linux")]
    {
        // X11 focus can follow the pointer while the press's implicit grab
        // still delivers drag and release to this window.
        host.window
            .as_deref()
            .is_some_and(|window| window_display_backend(window) == WindowDisplayBackend::X11)
            && host.render.input_state.lock().tab_drag.is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = host;
        false
    }
}
