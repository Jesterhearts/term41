mod ime;
mod sizing;
mod tab_lifecycle;
#[cfg(test)]
mod tests;

use std::time::Duration;
use std::time::Instant;

pub(crate) use sizing::create_window;
use sizing::finish_software_background_update;
use sizing::initial_window_dimensions;
pub(crate) use sizing::initial_window_size;
pub(crate) use tab_lifecycle::activate_input_tab;
pub(crate) use tab_lifecycle::open_input_tab;
pub(crate) use tab_lifecycle::open_input_tab_from;
pub(crate) use tab_lifecycle::queue_input_tab;
pub(crate) use tab_lifecycle::request_close_other_tabs;
pub(crate) use tab_lifecycle::request_close_tab;
pub(crate) use tab_lifecycle::select_input_tab;
use tab_lifecycle::set_window_focus;
use tab_lifecycle::sync_tab_visibility;
use tab_lifecycle::sync_window_visibility;
use winit::event::ElementState;
use winit::event::MouseScrollDelta;
use winit::event::WindowEvent;
use winit::keyboard::Key;
#[cfg(test)]
use winit::keyboard::PhysicalKey;
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

use super::ImeOwner;
use super::NewTabEvent;
use super::PhysicalModifierState;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::WindowMessage;
use super::apply_window_effects;
use super::handle_cursor_moved;
use super::handle_key_event;
use super::handle_key_release;
use super::handle_modifiers_changed;
use super::handle_mouse_input;
use super::handle_mouse_wheel;
use super::input::retry_focus_reports;
use super::permissions::finish_kitty_file_request;
use super::permissions::receive_permission_requests;
use super::present_startup_frame;
use super::refresh_command_editor_view;
use super::request_due_startup_redraw;
use super::request_window_size_for_tab;
use super::run_selection_autoscroll;
use super::send;
use super::show_toast;
use super::sync_modifier_key_from_keyboard_event;
use super::update_hovered_tab_bar_button;
use super::update_toast_view;
use crate::renderer::RenderEvent;
use crate::window_host::interaction::PtyWriteKind;
use crate::window_host::interaction::show_pty_write_error;

impl WindowHost {
    pub(crate) fn handle_tab_message(
        &mut self,
        id: TabId,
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
            TabMessage::RecordingReady(result) => super::finish_recording_start(self, id, result),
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
                if let Some(endpoint) = self.input.endpoints.get_mut(&id) {
                    endpoint.shell_history.loading = false;
                    super::history_actions::update_shell_history_provider(endpoint);
                    if provider != endpoint.shell_history.provider {
                        if self.input.active_tab == Some(id) {
                            refresh_command_editor_view(self);
                        }
                        return;
                    }
                    let config = super::command_editor_config(&self.render);
                    if !config.deep_history_integration || config.max_history != limit {
                        endpoint.shell_history.next_load = None;
                        if !config.deep_history_integration {
                            endpoint.shell_history.loaded = None;
                        }
                        return;
                    }
                    endpoint.shell_history.next_load = Some((
                        limit,
                        Instant::now()
                            + if entries.is_some() {
                                Duration::from_secs(30)
                            } else {
                                Duration::from_secs(5)
                            },
                    ));
                    endpoint.shell_history.loaded = entries.map(|entries| (limit, entries));
                    if self.input.active_tab == Some(id) {
                        refresh_command_editor_view(self);
                    }
                }
            }
            TabMessage::LocalPasteReady {
                requested_at,
                paste,
            } => {
                super::finish_local_paste(self, id, requested_at, paste);
            }
        }
    }

    pub(crate) fn tick(&mut self) -> Option<Instant> {
        let now = Instant::now();
        request_due_startup_redraw(&mut self.startup, self.window.as_ref(), now);
        run_selection_autoscroll(self, now);
        let clipboard_deadline = super::expire_local_pastes(self, now);
        let focus_deadline = retry_focus_reports(self, now);
        let path_completion_deadline = super::command_runtime::tick_path_completion(self, now);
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
            #[cfg(feature = "hardware-accelerated")]
            WindowMessage::RequestHardwareRedraw(ready) => {
                // Arm on the event loop so a redraw already in dispatch
                // cannot release a later frame.
                self.render.frame_ready = Some(ready);
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowMessage::RequestStartupRedraw => {
                if self.startup.presenter.is_some()
                    && let Some(window) = &self.window
                {
                    window.request_redraw();
                }
            }
            #[cfg(all(feature = "hardware-accelerated", target_os = "macos"))]
            WindowMessage::PrepareStartupSurface { factory, reply } => {
                let surface = self
                    .window
                    .as_ref()
                    .and_then(|window| factory.create(window.clone()));
                let _ = reply.send(surface);
            }
            #[cfg(feature = "hardware-accelerated")]
            WindowMessage::TakeStartupTabs => {
                if let Some(tx) = self.startup.release_tx.take() {
                    let _ = tx.send(std::mem::take(&mut self.startup.tabs));
                }
            }
            #[cfg(feature = "hardware-accelerated")]
            WindowMessage::ReleaseStartupSurface { reply } => {
                info!(
                    "Releasing startup surface: {} ms",
                    self.startup.start_time.elapsed().as_millis()
                );
                self.startup.presenter = None;
                self.startup.next_redraw = None;
                for endpoint in self.input.endpoints.values() {
                    endpoint.route.set_startup_redraw(None);
                }
                let _ = reply.send(());
            }
            WindowMessage::UseSoftwareRenderer => {
                self.startup.software_only = true;
                if self.startup.presenter.is_none()
                    || (!self.startup.launch_presented
                        && self.startup.present_failures >= super::MAX_PRESENT_FAILURES)
                {
                    return Err("software: cannot create a drawing surface");
                }
                if let Some(tx) = self.startup.release_tx.take() {
                    let _ = tx.send(std::mem::take(&mut self.startup.tabs));
                }
            }
            #[cfg(feature = "hardware-accelerated")]
            WindowMessage::RestoreSoftwareRenderer(fonts) => {
                // Device loss can interrupt a wait for the next GPU frame.
                self.render.frame_ready = None;
                self.startup.software_only = true;
                if let Some(window) = self.window.clone() {
                    self.start_presenting(&window, *fonts, &config41::config());
                }
                if self.startup.presenter.is_none() {
                    return Err("software: cannot restore a drawing surface");
                }
            }
            WindowMessage::SoftwareScriptOutput(output) => {
                self.startup.script_output = Some(output);
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowMessage::SoftwareBackground {
                background,
                opacity,
                replace,
            } => {
                if let Some(presenter) = &mut self.startup.presenter {
                    presenter
                        .painter_mut()
                        .set_background(background, opacity, replace);
                }
                finish_software_background_update(
                    &mut self.startup,
                    self.window.as_deref(),
                    opacity,
                );
            }
            WindowMessage::PreparedSoftwareBackground {
                path,
                opacity,
                playback,
                first,
            } => {
                if let Some(presenter) = &mut self.startup.presenter {
                    presenter
                        .painter_mut()
                        .set_prepared_background(path, opacity, playback, first);
                }
                finish_software_background_update(
                    &mut self.startup,
                    self.window.as_deref(),
                    opacity,
                );
            }
            WindowMessage::SoftwareBell => {
                if let Some(presenter) = &mut self.startup.presenter {
                    presenter.painter_mut().bell(Instant::now());
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowMessage::SoftwareLayout {
                fonts,
                gutter,
                new_tab_text,
            } => {
                if let Some(presenter) = &mut self.startup.presenter {
                    presenter.painter_mut().set_layout(*fonts, gutter);
                    self.metrics.new_tab_text = new_tab_text;
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            WindowMessage::InitialFontMetrics {
                cell_width,
                cell_height,
                gutter,
            } => {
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
                    self.request_inner_size((width, height).into());
                }
            }
            WindowMessage::OpenInputTab {
                focus_request,
                tab_id,
                endpoint,
                start_terminal,
            } => {
                self.input.endpoints.insert(tab_id, *endpoint);
                self.update_monitor_size(true);
                let input = self.finish_tab_focus(focus_request, Some(tab_id));
                sync_tab_visibility(&self.input, tab_id);
                if let Err(error) = start_terminal.start() {
                    self.handle_tab_launch_failure(
                        "Could not start terminal",
                        crate::session::LaunchFailure::PossiblyStarted(error.to_string()),
                        input,
                    );
                    // The renderer must see replacement requests before the
                    // failed tab is removed, which can leave the window empty.
                    send(&self.render, RenderEvent::DiscardFailedTab(tab_id));
                    return Ok(());
                }
                self.replay_pending_tab_input(tab_id, input);
            }
            WindowMessage::RemoveInputEndpoint(tab_id) => {
                self.take_input_endpoint(tab_id);
            }
            WindowMessage::CancelTabClosures(tabs) => {
                for id in tabs {
                    self.input.closing_tabs.remove(&id);
                }
            }
            WindowMessage::RecentHistoryLoaded { key, entries } => {
                let recent = self.command.recent_history.entry(key).or_default();
                if std::mem::take(&mut recent.load) == super::RecentHistoryLoad::Invalidated {
                    recent.next_load = None;
                } else {
                    recent.next_load =
                        Some(Instant::now() + super::history_actions::RECENT_HISTORY_REFRESH);
                    if let Some(entries) = entries {
                        recent.entries = entries;
                    }
                }
                refresh_command_editor_view(self);
            }
            WindowMessage::AllHistoryLoaded(generation, entries) => {
                super::show_history_deletion(self, generation, entries);
            }
            WindowMessage::HistoryDeletionFiltered(generation, view) => {
                super::history_actions::finish_history_deletion_filter(self, generation, view);
            }
            WindowMessage::HistoryMutationFinished(result) => {
                let message = result.unwrap_or_else(|message| message);
                show_toast(self, message);
            }
            WindowMessage::CommandCatalogLoaded(catalog) => {
                self.command.catalogs.finish(catalog);
                refresh_command_editor_view(self);
            }
            WindowMessage::CommandEditorConfigChanged => {
                for endpoint in self.input.endpoints.values_mut() {
                    endpoint.command_editor.invalidate_completions();
                }
                // An input event may have published a view using the old config
                // after the renderer cleared the candidates.
                self.render
                    .input_state
                    .lock()
                    .invalidate_command_editor_completion_views();
                refresh_command_editor_view(self);
            }
            WindowMessage::PathCompletionLoaded {
                tab_id,
                generation,
                result,
            } => {
                super::finish_path_completion(self, tab_id, generation, result);
            }
            WindowMessage::SetActiveInputTab {
                tab_id,
                focus_request,
            } => {
                if let Some(focus_request) = focus_request {
                    let should_fit = self.input.pending_tab_focus == Some(focus_request)
                        && self.input.active_tab == tab_id;
                    self.finish_tab_focus(focus_request, tab_id);
                    if should_fit && let Some(id) = tab_id {
                        request_window_size_for_tab(self, id);
                    }
                } else if self.input.pending_tab_focus.is_none() {
                    activate_input_tab(self, tab_id);
                }
            }
            WindowMessage::NewInputTabFailed {
                focus_request,
                tab_id,
                error,
            } => {
                let input = self.finish_tab_focus(focus_request, tab_id);
                self.handle_tab_launch_failure("Could not open tab", error, input);
                send(
                    &self.render,
                    RenderEvent::TabLaunchFailureHandled(focus_request),
                );
            }
            WindowMessage::ShowToast(message) => {
                show_toast(self, message);
            }
            WindowMessage::DownloadFinished(approval, result) => {
                super::downloads::finish_save(self, &approval, result);
            }
            WindowMessage::ReviewQuitRecordings(tabs) => {
                super::recording::review_quit_recordings(self, tabs);
            }
            WindowMessage::FinalizeQuitRecordings(tabs) => {
                super::recording::finalize_quit_recordings(self, tabs);
            }
            WindowMessage::ShowCloseWindowConfirmation(tabs) => {
                super::open_close_window_confirmation(self, tabs);
            }
            WindowMessage::FinalizeRecordingsBeforeClose { tabs } => {
                super::recording::finalize_recordings_before_close(self, tabs);
            }
            WindowMessage::FinalizeTabRecordings(close) => {
                super::recording::finalize_tab_recordings(self, close);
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
            sync_modifier_key_from_keyboard_event(
                &mut self.keyboard,
                event.physical_key,
                &event.logical_key,
                event.state,
            );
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
            && matches!(
                event,
                WindowEvent::KeyboardInput { .. } | WindowEvent::MouseInput { .. }
            )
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
                sync_window_visibility(self);
                if !f {
                    super::paste::note_input_after_paste(self);
                    self.cancel_overlay_mouse_press();
                    self.cancel_stale_ime_owner(ImeOwner::Canceled);
                    // A new preedit can start after refocus even if the backend
                    // never sent an empty preedit or Ime::Disabled.
                    self.keyboard.ime_preedit_active = false;
                    self.cancel_pending_tab_input(
                        "Queued input canceled when the window lost focus",
                    );
                    super::stop_selection_drag(&mut self.mouse);
                    self.mouse.last_motion_position = None;
                    update_hovered_tab_bar_button(&self.render, None);
                    self.render.input_state.lock().image_hover_pointer = None;
                    self.keyboard.modifiers = Default::default();
                    self.keyboard.physical_modifiers = PhysicalModifierState::default();
                    let tabs: Vec<_> = self.input.endpoints.keys().copied().collect();
                    for tab in tabs {
                        super::input::release_tab_keys(self, tab);
                        super::release_tab_mouse_buttons(self, tab);
                    }
                    self.keyboard.local_keys.clear();
                    if !x11_tab_drag_has_pointer_grab(self) {
                        self.render.input_state.lock().tab_drag = None;
                        self.mouse.mouse_buttons = Default::default();
                        if let Some(window) = &self.window {
                            window.set_cursor(winit::window::CursorIcon::Default);
                        }
                    }
                }
                set_window_focus(self, f);
                if f {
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
                    super::finish_tab_drag(self);
                    return;
                }
                handle_key_event(self, event, queued_preedit);
                return;
            }

            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.update_monitor_size(false);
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
                self.mouse.position_known = false;
                self.mouse.last_motion_position = None;
                if let Some(tab) = self.input.active_tab
                    && let Some(target) = self.input.endpoints.get_mut(&tab)
                {
                    let effects = terminal41::apply_host_input(
                        &mut target.terminal.lock(),
                        terminal41::HostInput::PointerLeft,
                    );
                    if !effects.is_empty() {
                        target.terminal_thread.notify();
                        if let Err(error) = target.writer.write_owned_reply(effects.host_bytes) {
                            show_pty_write_error(self, error, PtyWriteKind::Reply);
                        }
                    }
                }
                self.mouse.wheel.reset();
                self.cancel_overlay_mouse_press();
                update_hovered_tab_bar_button(&self.render, None);
                {
                    let mut state = self.render.input_state.lock();
                    state.image_hover_pointer = None;
                    if let Some(modal) = state.permission_modal.as_mut() {
                        modal.hovered = None;
                    }
                    if let Some(menu) = state.tab_context_menu.as_mut() {
                        menu.hovered_item = None;
                    }
                    if let Some(popup) = state.gutter_popup.as_mut() {
                        popup.hovered_item = None;
                    }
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

    fn cancel_overlay_mouse_press(&mut self) {
        if let Some(modal) = &mut self.modals.permission_modal {
            modal.pressed = None;
        }
        self.mouse.palette_pressed_row = None;
    }
}

fn x11_tab_drag_has_pointer_grab(host: &WindowHost) -> bool {
    #[cfg(target_os = "linux")]
    {
        use winit::raw_window_handle::HasWindowHandle;
        use winit::raw_window_handle::RawWindowHandle;

        // X11 keyboard focus can follow the pointer to another window while
        // the press's implicit pointer grab still delivers our drag and
        // release.
        host.render.input_state.lock().tab_drag.is_some()
            && host
                .window
                .as_ref()
                .and_then(|window| window.window_handle().ok())
                .is_some_and(|handle| {
                    matches!(
                        handle.as_raw(),
                        RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
                    )
                })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = host;
        false
    }
}
