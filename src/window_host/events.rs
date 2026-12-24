use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

#[cfg(feature = "hardware-accelerated")]
use config41::Config;
use config41::keybindings::Action;
#[cfg(feature = "hardware-accelerated")]
use font41::FontSystem;
#[cfg(feature = "hardware-accelerated")]
use renderer_sw41::StartupPresenter;
use renderer41::PreeditField;
use renderer41::PreeditState;
use renderer41::compute_gutter_width;
use winit::dpi::PhysicalSize;
use winit::error::OsError;
use winit::event::ElementState;
use winit::event::Ime;
use winit::event::MouseScrollDelta;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::Key;
use winit::keyboard::PhysicalKey;
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
#[cfg(target_os = "linux")]
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::Window;

use super::ImeOwner;
use super::InputRuntime;
use super::NewTabEvent;
use super::PhysicalModifierState;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::WindowMessage;
use super::apply_window_effects;
use super::discard_tab_permissions;
use super::handle_cursor_moved;
use super::handle_key_event;
use super::handle_key_release;
use super::handle_modifiers_changed;
use super::handle_mouse_input;
use super::handle_mouse_wheel;
use super::input::InputTarget;
use super::input::handle_ime_commit_for_target;
use super::input::report_terminal_focus;
use super::input::resolve_input_target;
use super::input::retry_focus_reports;
use super::input::show_pty_reply_error;
use super::permissions::finish_kitty_file_request;
use super::permissions::receive_permission_requests;
use super::present_startup_frame;
use super::refresh_command_editor_view;
use super::request_due_startup_redraw;
use super::request_window_size_for_tab;
use super::run_selection_autoscroll;
use super::send;
use super::show_toast;
use super::state::PendingPreedit;
use super::sync_modifier_key_from_keyboard_event;
use super::update_hovered_tab_bar_button;
use super::update_preedit;
use super::update_toast_view;
use crate::renderer::RenderEvent;
use crate::renderer::TabReorderDestination;

fn initial_window_dimensions(
    dimensions: config41::WindowDimensions,
    cell_width: u32,
    cell_height: u32,
    gutter: bool,
) -> (u32, u32) {
    let gutter_width = if gutter {
        compute_gutter_width(cell_width)
    } else {
        0
    };
    let (columns, rows) = dimensions.grid();
    let width = columns * cell_width + gutter_width;
    let height = rows * cell_height + renderer41::layout::tab_bar_height(cell_height);
    (width, height)
}

pub(crate) fn initial_window_size(
    dimensions: config41::WindowDimensions,
    cell_width: u32,
    cell_height: u32,
    gutter: bool,
    fixed_pixels: bool,
) -> winit::dpi::Size {
    let (width, height) = initial_window_dimensions(dimensions, cell_width, cell_height, gutter);
    if fixed_pixels {
        winit::dpi::Size::Physical(PhysicalSize::new(width, height))
    } else {
        winit::dpi::Size::Logical(winit::dpi::LogicalSize::new(width.into(), height.into()))
    }
}

fn whole_logical_extent(
    pixels: u32,
    scale: f64,
) -> u32 {
    // Wayland uses integer logical dimensions. Round up if the nearest
    // representable extent would lose a row or column.
    let logical = (f64::from(pixels) / scale).round();
    let to_pixels = |logical: f64| (logical * scale).round() as u32;
    if to_pixels(logical) < pixels {
        to_pixels(logical + 1.0)
    } else {
        to_pixels(logical)
    }
}

fn fit_whole_logical_size(
    size: PhysicalSize<u32>,
    scale: f64,
) -> PhysicalSize<u32> {
    PhysicalSize::new(
        whole_logical_extent(size.width, scale),
        whole_logical_extent(size.height, scale),
    )
}

fn finish_software_background_update(
    startup: &mut super::StartupState,
    window: Option<&winit::window::Window>,
    opacity: f32,
) {
    if opacity == 0.0 && startup.present_failures == 0 {
        startup.next_redraw = None;
    }
    if let Some(window) = window {
        window.request_redraw();
    }
}

impl WindowHost {
    pub(crate) fn uses_whole_logical_pixels(window: &Window) -> bool {
        #[cfg(target_os = "linux")]
        {
            use winit::raw_window_handle::HasWindowHandle;
            use winit::raw_window_handle::RawWindowHandle;

            window
                .window_handle()
                .is_ok_and(|handle| matches!(handle.as_raw(), RawWindowHandle::Wayland(_)))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = window;
            false
        }
    }

    pub(crate) fn fit_window_size(
        window: &Window,
        size: PhysicalSize<u32>,
        scale: f64,
    ) -> PhysicalSize<u32> {
        if Self::uses_whole_logical_pixels(window) {
            fit_whole_logical_size(size, scale)
        } else {
            size
        }
    }
}

#[cfg(test)]
#[test]
fn wayland_rounding_does_not_shrink_the_requested_grid_extent() {
    assert_eq!(whole_logical_extent(1040, 1.25), 1040);
    assert_eq!(whole_logical_extent(1042, 1.25), 1043);
    assert_eq!(whole_logical_extent(1045, 2.25), 1046);

    let cell_width = 11;
    let (width, height) = initial_window_dimensions(Default::default(), cell_width, 18, true);
    let scale = 2.25;
    assert_eq!(width, 892);
    let nearest = PhysicalSize::new(width, height)
        .to_logical::<u32>(scale)
        .to_physical::<u32>(scale);
    assert_eq!(nearest.width, 891);
    let columns = |width| (width - compute_gutter_width(cell_width)) / cell_width;
    assert_eq!(columns(nearest.width), 79);
    let fitted = fit_whole_logical_size(PhysicalSize::new(width, height), scale);
    assert_eq!(columns(fitted.width), 80);
}

#[cfg(test)]
#[test]
fn wayland_grid_resize_keeps_the_requested_size_after_backend_rounding() {
    let scale = 2.25;
    let requested = PhysicalSize::new(892, 433);
    assert_eq!(
        requested.to_logical::<u32>(scale).to_physical::<u32>(scale),
        PhysicalSize::new(891, 432)
    );
    let fitted = fit_whole_logical_size(requested, scale);
    assert_eq!(fitted, PhysicalSize::new(893, 434));
    assert_eq!(
        fitted.to_logical::<u32>(scale).to_physical::<u32>(scale),
        fitted
    );
}

fn window_attributes(
    size: winit::dpi::Size,
    maximized: bool,
    opacity: f32,
) -> winit::window::WindowAttributes {
    // Keep the windowed size so Wayland can restore it on a titlebar drag.
    Window::default_attributes()
        .with_decorations(false)
        .with_resizable(true)
        .with_title("term41")
        .with_transparent(opacity < 1.0)
        .with_inner_size(size)
        .with_maximized(maximized)
}

#[test]
fn maximized_startup_preserves_the_windowed_size_for_restore() {
    let size = winit::dpi::Size::Physical(PhysicalSize::new(800, 480));
    let windowed = window_attributes(size, false, 1.0);
    assert_eq!(windowed.inner_size, Some(size));
    assert!(!windowed.maximized);
    assert!(windowed.fullscreen.is_none());
    let maximized = window_attributes(size, true, 1.0);
    assert_eq!(maximized.inner_size, Some(size));
    assert!(maximized.maximized);
    assert!(maximized.fullscreen.is_none());
}

pub(crate) fn create_window(
    event_loop: &ActiveEventLoop,
    size: winit::dpi::Size,
    maximized: bool,
    opacity: f32,
    #[cfg(target_os = "linux")] activation: Option<winit::window::ActivationToken>,
) -> Result<Arc<Window>, OsError> {
    let attrs = window_attributes(size, maximized, opacity);
    #[cfg(target_os = "linux")]
    let attrs = attrs.with_name(super::DESKTOP_APP_ID, super::DESKTOP_APP_ID);
    #[cfg(target_os = "linux")]
    let attrs = if let Some(token) = activation {
        use winit::platform::startup_notify::WindowAttributesExtStartupNotify;
        attrs.with_activation_token(token)
    } else {
        attrs
    };

    let window = event_loop.create_window(attrs)?;
    window.set_ime_allowed(true);
    window.set_ime_purpose(winit::window::ImePurpose::Terminal);
    Ok(Arc::new(window))
}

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
            TabMessage::ClipboardWritten(outcome) => match outcome {
                clip41::WriteOutcome::System => {}
                clip41::WriteOutcome::LocalOnly => {
                    show_toast(self, super::selection::LOCAL_COPY_NOTICE)
                }
                clip41::WriteOutcome::Failed => show_toast(self, "Could not copy to the clipboard"),
            },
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

    pub(crate) fn reorder_dropped_tab(
        &mut self,
        id: TabId,
        before: Option<TabId>,
    ) {
        let destination = before.map_or(TabReorderDestination::End, TabReorderDestination::Before);
        send(
            &mut self.render,
            RenderEvent::ReorderTab {
                tab_id: id,
                destination,
            },
        );
    }

    pub(crate) fn tick(&mut self) -> Option<Instant> {
        request_due_startup_redraw(&mut self.startup, self.window.as_ref());
        run_selection_autoscroll(self);
        let now = Instant::now();
        let clipboard_deadline = super::expire_local_pastes(self, now);
        let focus_deadline = retry_focus_reports(self, now);
        let path_completion_deadline = super::command_runtime::tick_path_completion(self);
        let job_deadline = super::notifications::tick(self);
        if self
            .modals
            .toast_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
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
                    self.request_inner_size(PhysicalSize::new(width, height));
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
                    send(&mut self.render, RenderEvent::DiscardFailedTab(tab_id));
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
                    &mut self.render,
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

    fn begin_tab_focus(&mut self) -> u64 {
        let mut state = self.render.input_state.lock();
        state.tab_focus_generation += 1;
        self.input.pending_tab_focus = Some(state.tab_focus_generation);
        state.tab_focus_generation
    }

    fn finish_tab_focus(
        &mut self,
        focus_request: u64,
        tab_id: Option<TabId>,
    ) -> Option<super::NewTabInput> {
        if self.input.pending_tab_focus != Some(focus_request) {
            return None;
        }
        self.input.pending_tab_focus = None;
        let input = self.input.new_tab_input.take();
        activate_input_tab(self, tab_id);
        input
    }

    pub(crate) fn tab_transfer_focus_generation(&self) -> Option<u64> {
        self.input
            .pending_tab_focus
            .is_none()
            .then(|| self.render.input_state.lock().tab_focus_generation)
    }

    pub(crate) fn finish_attached_tab(
        &mut self,
        tab_id: TabId,
        activated_at: Option<u64>,
    ) {
        self.update_monitor_size(true);
        if activated_at.is_some() && activated_at == self.tab_transfer_focus_generation() {
            activate_input_tab(self, Some(tab_id));
            self.finish_input_transfer(tab_id);
        } else {
            sync_tab_visibility(&self.input, tab_id);
        }
    }

    pub(crate) fn finish_input_transfer(
        &mut self,
        tab_id: TabId,
    ) {
        if self
            .input
            .new_tab_input
            .as_ref()
            .and_then(|input| input.transferring_tab)
            != Some(tab_id)
        {
            return;
        }
        let input = self.input.new_tab_input.take();
        activate_input_tab(self, Some(tab_id));
        self.replay_pending_tab_input(tab_id, input);
    }

    fn handle_tab_launch_failure(
        &mut self,
        message: &str,
        error: crate::session::LaunchFailure,
        mut input: Option<super::NewTabInput>,
    ) {
        let mut message = format!("{message}: {}", error.user_message());
        if let Some(input) = &mut input {
            if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                self.keyboard.ime_owner = Some(ImeOwner::Canceled);
            }
            let before = input.events.len();
            input.events.retain(NewTabEvent::opens_tab);
            if input.overflowed || input.events.len() < before {
                message.push_str(". Queued actions canceled.");
            }
        }
        show_toast(self, message);
        if let Some(input) = input {
            self.replay_pending_tab_events(input.events, false);
        }
    }

    fn replay_pending_tab_input(
        &mut self,
        tab_id: TabId,
        input: Option<super::NewTabInput>,
    ) {
        let Some(input) = input else { return };
        if input.overflowed {
            // The discarded input could have changed the composition target.
            if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                self.cancel_stale_ime_owner(ImeOwner::Canceled);
            }
            show_toast(self, "Input canceled: too many keys while opening the tab");
        }
        // This menu opened after the input was queued. It owns live keys,
        // but must not consume keys or composition already meant for the tab.
        if input.has_queued_events() || input.preedit.is_some() {
            let dismissed = self.render.input_state.lock().tab_context_menu.take();
            if dismissed.is_some() {
                self.notify_interaction_changed();
            }
        }
        let replay_ime = self.input.active_tab == Some(tab_id);
        self.replay_pending_tab_events(input.events, replay_ime);
        // Queued actions can open Find or start another tab before the
        // composition reaches its destination.
        if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
            self.keyboard.ime_owner = Some(super::input::active_ime_owner(self));
            self.update_ime_preedit(input.preedit);
        }
    }

    fn replay_pending_tab_events(
        &mut self,
        events: Vec<NewTabEvent>,
        replay_ime: bool,
    ) {
        let modifiers = self.keyboard.modifiers;
        let lock_keys = self.keyboard.lock_keys;
        let physical_modifiers = self.keyboard.physical_modifiers;
        for event in events {
            match event {
                NewTabEvent::Input {
                    event,
                    modifiers,
                    lock_keys,
                    physical_modifiers,
                    ime_preedit_active,
                } => {
                    self.keyboard.modifiers = modifiers;
                    self.keyboard.lock_keys = lock_keys;
                    self.keyboard.physical_modifiers = physical_modifiers;
                    self.handle_window_event_with_preedit(event, false, Some(ime_preedit_active));
                }
                NewTabEvent::ImeCommit(text) if replay_ime => {
                    // Earlier actions may have changed the input destination.
                    // This commit is complete and must not clear a newer
                    // preedit.
                    let target = resolve_input_target(self);
                    if target.ime_owner(&self.input) != ImeOwner::Canceled {
                        self.deliver_ime_commit(target, None, text);
                    }
                }
                NewTabEvent::ImeCommit(_) => {}
                NewTabEvent::Open(launch) => queue_input_tab(self, launch),
                NewTabEvent::OpenFromActiveTab => open_input_tab(self),
                NewTabEvent::OpenFromShortcut => {
                    if super::input_overlay(self).is_none() {
                        open_or_queue_input_tab(self, NewTabEvent::OpenFromShortcut);
                    }
                }
            }
        }
        self.keyboard.modifiers = modifiers;
        self.keyboard.lock_keys = lock_keys;
        self.keyboard.physical_modifiers = physical_modifiers;
    }

    pub(crate) fn take_input_endpoint(
        &mut self,
        tab_id: TabId,
    ) -> Option<super::InputEndpoint> {
        super::input::release_tab_keys(self, tab_id);
        super::mouse::release_tab_mouse_buttons(self, tab_id);
        super::paste::cancel_raw_paste_on_detach(self, tab_id);
        // Denial can send a Kitty reply to the child before the endpoint moves.
        discard_tab_permissions(self, tab_id);
        let mut endpoint = self.input.endpoints.remove(&tab_id);
        self.input.closing_tabs.remove(&tab_id);
        if self.input.window_focused
            && self.input.active_tab == Some(tab_id)
            && let Some(endpoint) = endpoint.as_mut()
            && let Err(error) = report_terminal_focus(endpoint, false, Instant::now())
        {
            show_pty_reply_error(self, error);
        }
        let dismissed_overlay = {
            let mut state = self.render.input_state.lock();
            state.command_editor_views.remove(&tab_id);
            let menu = state.tab_context_menu.take_if(|menu| menu.tab_id == tab_id);
            let picker = state
                .window_picker
                .take_if(|picker| picker.tab_id() == tab_id);
            menu.is_some() || picker.is_some()
        };
        self.startup.tabs.retain(|tab| tab.id != tab_id);
        if dismissed_overlay {
            self.notify_interaction_changed();
        }
        endpoint
    }

    #[cfg(feature = "hardware-accelerated")]
    pub(crate) fn start_presenting(
        &mut self,
        window: &Arc<Window>,
        fonts: FontSystem,
        config: &Config,
    ) {
        let scale_factor = config
            .dpi_scale
            .map(f64::from)
            .unwrap_or_else(|| window.scale_factor());
        self.startup.presenter = StartupPresenter::new(
            window.clone(),
            fonts,
            scale_factor,
            config.gutter,
            self.startup.app_started,
        );
        self.startup.present_failures = 0;
        if present_startup_frame(self, window) {
            window.request_redraw();
        }
    }

    pub(crate) fn request_inner_size(
        &mut self,
        size: PhysicalSize<u32>,
    ) {
        // An explicit size request takes precedence even if the window system
        // applies it later.
        self.metrics.initial_size = None;
        let Some(window) = &self.window else { return };
        let size = Self::fit_window_size(window, size, window.scale_factor());
        // An immediate resize, such as on Wayland, may not emit Resized.
        if let Some(applied) = window.request_inner_size(size)
            && (self.metrics.window_size != applied.into() || applied != size)
        {
            self.handle_resize(applied);
        }
    }

    pub(crate) fn update_monitor_size(
        &mut self,
        new_endpoint: bool,
    ) {
        let pixels = self
            .window
            .as_ref()
            .and_then(|window| window.current_monitor())
            .map(|monitor| monitor.size().into());
        if !new_endpoint && (pixels.is_none() || self.metrics.monitor_pixels == pixels) {
            return;
        }
        self.metrics.monitor_pixels = pixels.or(self.metrics.monitor_pixels);
        for endpoint in self.input.endpoints.values() {
            endpoint.terminal.lock().protocol.monitor_pixels = self.metrics.monitor_pixels;
        }
    }

    pub(super) fn handle_resize(
        &mut self,
        size: PhysicalSize<u32>,
    ) {
        if self
            .metrics
            .initial_size
            .is_some_and(|initial| initial != size.into())
        {
            self.metrics.initial_size = None;
        }
        sync_window_visibility(self);
        update_hovered_tab_bar_button(&self.render, None);
        if self.metrics.window_size != size.into() {
            self.startup.present_failures = 0;
            if let Some(modal) = &mut self.modals.permission_modal {
                modal.pressed = None;
            }
            self.render
                .input_state
                .lock()
                .invalidate_consent_presentations();
        }
        self.metrics.window_size = size.into();
        refresh_command_editor_view(self);
        send(
            &mut self.render,
            RenderEvent::Resized {
                width: size.width,
                height: size.height,
            },
        );
    }

    fn should_buffer_tab_key(
        &self,
        physical_key: PhysicalKey,
        state: ElementState,
        repeat: bool,
        is_synthetic: bool,
    ) -> bool {
        let Some(pending) = &self.input.new_tab_input else {
            return false;
        };
        if is_synthetic {
            return false;
        }
        if state == ElementState::Pressed {
            if super::input_overlay(self).is_some() {
                return false;
            }
            if !repeat {
                return true;
            }
        }
        let local_owner = self.keyboard.local_keys.get(&physical_key);
        if matches!(local_owner, Some(super::LocalKeyOwner::Modal(_))) {
            return false;
        }
        if self.keyboard.forwarded_keys.contains_key(&physical_key) {
            return state == ElementState::Pressed;
        }
        if local_owner.is_some() {
            return true;
        }
        // Keep queued presses paired with their releases. A press handled
        // by an overlay cannot start repeating into the queue after dismissal.
        pending.events.iter().rev().find_map(|queued| match queued {
            NewTabEvent::Input {
                event: WindowEvent::KeyboardInput { event, .. },
                ..
            } if event.physical_key == physical_key => Some(event.state == ElementState::Pressed),
            _ => None,
        }) == Some(true)
    }

    pub(super) fn cancel_pending_tab_input(
        &mut self,
        notice: &str,
    ) {
        if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
            self.cancel_stale_ime_owner(ImeOwner::Canceled);
        }
        let Some(input) = &mut self.input.new_tab_input else {
            return;
        };
        let before = input.events.len();
        input.events.retain(NewTabEvent::opens_tab);
        if input.events.len() < before {
            show_toast(self, notice);
        }
    }

    fn cancel_stale_ime_owner(
        &mut self,
        recipient: ImeOwner,
    ) {
        if let Some(owner @ (ImeOwner::Tab { .. } | ImeOwner::PendingTab)) = self.keyboard.ime_owner
            && owner != recipient
        {
            // Keep the canceled owner until the IME commits or begins a fresh
            // composition, even if the old UI is reopened in the meantime.
            self.keyboard.ime_owner = Some(ImeOwner::Canceled);
            self.update_ime_preedit(None);
        }
    }

    fn update_ime_preedit(
        &mut self,
        mut preedit: Option<PendingPreedit>,
    ) {
        if let Some(input) = &mut self.input.new_tab_input {
            input.preedit = if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                preedit.take().filter(|_| !input.overflowed)
            } else {
                None
            };
        }
        let visible = preedit.and_then(|PendingPreedit { text, cursor }| {
            let field = preedit_field(self.keyboard.ime_owner?)?;
            Some(PreeditState {
                text,
                cursor,
                field,
            })
        });
        update_preedit(self, visible);
    }

    fn handle_ime_event(
        &mut self,
        event: Ime,
    ) {
        let target = resolve_input_target(self);
        let recipient = target.ime_owner(&self.input);
        self.cancel_stale_ime_owner(recipient);

        match event {
            Ime::Enabled => {}
            Ime::Disabled => {
                self.keyboard.ime_preedit_active = false;
                self.keyboard.ime_owner = None;
                self.update_ime_preedit(None);
            }
            Ime::Preedit(text, cursor) => {
                if !text.is_empty() && !self.keyboard.ime_preedit_active {
                    self.keyboard.ime_owner = Some(recipient);
                }
                self.keyboard.ime_preedit_active = !text.is_empty();
                let preedit = (self.keyboard.ime_preedit_active
                    && self.keyboard.ime_owner == Some(recipient))
                .then_some(PendingPreedit { text, cursor });
                self.update_ime_preedit(preedit);
            }
            Ime::Commit(text) => {
                let owner = self.keyboard.ime_owner.take();
                self.deliver_ime_commit(target, owner, text);
                self.keyboard.ime_preedit_active = false;
                self.update_ime_preedit(None);
            }
        }
    }

    fn deliver_ime_commit(
        &mut self,
        target: InputTarget,
        owner: Option<ImeOwner>,
        text: String,
    ) {
        let recipient = target.ime_owner(&self.input);
        if recipient == ImeOwner::PendingTab
            && matches!(owner, None | Some(ImeOwner::PendingTab))
            && let Some(input) = &mut self.input.new_tab_input
        {
            input.push(NewTabEvent::ImeCommit(text));
        } else if owner.is_none()
            || (matches!(recipient, ImeOwner::Tab { .. }) && owner == Some(recipient))
        {
            handle_ime_commit_for_target(self, target, &text);
        }
    }

    pub(crate) fn handle_window_event(
        &mut self,
        event: WindowEvent,
        over_another_bar: bool,
    ) {
        self.handle_window_event_with_preedit(event, over_another_bar, None);
    }

    fn handle_window_event_with_preedit(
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
                send(&mut self.render, RenderEvent::Action(Action::CloseWindow));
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
                            show_pty_reply_error(self, error);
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
        send(&mut self.render, ev);
    }

    fn cancel_overlay_mouse_press(&mut self) {
        if let Some(modal) = &mut self.modals.permission_modal {
            modal.pressed = None;
        }
        self.mouse.palette_pressed_row = None;
    }
}

#[cfg(test)]
#[test]
fn cursor_exit_clears_overlay_hover_without_closing_overlays() {
    use renderer41::GutterPopup;
    use renderer41::PermissionChoice;
    use renderer41::PermissionModal;
    use renderer41::TabContextMenu;
    use winit::event::DeviceId;

    let (mut host, _) = super::headless_host();
    let tab_id = TabId(1);
    {
        let mut state = host.render.input_state.lock();
        let mut permission = PermissionModal::new("Clipboard access".into());
        permission.hovered = Some(PermissionChoice::Deny);
        state.permission_modal = Some(permission);
        state.tab_context_menu = Some(TabContextMenu {
            tab_id,
            x: 0.0,
            hovered_item: Some(0),
        });
        state.gutter_popup = Some(GutterPopup {
            tab_id,
            text: Default::default(),
            anchor_x: 0.0,
            anchor_y: 50.0,
            duration_text: None,
            hovered_item: Some(0),
        });
    }

    host.handle_window_event(
        WindowEvent::CursorLeft {
            device_id: DeviceId::dummy(),
        },
        false,
    );

    let state = host.render.input_state.lock();
    assert_eq!(state.permission_modal.as_ref().unwrap().hovered, None);
    assert_eq!(state.tab_context_menu.as_ref().unwrap().hovered_item, None);
    assert_eq!(state.gutter_popup.as_ref().unwrap().hovered_item, None);
}

#[cfg(test)]
#[test]
fn an_explicit_resize_cancels_font_fitting_before_the_resize_event() {
    let (mut host, _) = super::headless_host();
    let initial = PhysicalSize::new(800, 600);
    host.metrics.initial_size = Some(initial.into());

    host.handle_window_event(WindowEvent::Resized(initial), false);
    assert_eq!(host.metrics.initial_size, Some(initial.into()));

    host.request_inner_size(PhysicalSize::new(1024, 768));
    assert_eq!(host.metrics.window_size, initial.into());
    assert_eq!(host.metrics.initial_size, None);
}

fn preedit_field(owner: ImeOwner) -> Option<PreeditField> {
    use super::LocalKeyOwner;
    use super::ModalInput;

    match owner {
        ImeOwner::Tab {
            owner: LocalKeyOwner::Find(_),
            ..
        } => Some(PreeditField::Find),
        ImeOwner::Tab {
            owner: LocalKeyOwner::Modal(ModalInput::CommandPalette),
            ..
        } => Some(PreeditField::CommandPalette),
        ImeOwner::Tab {
            owner: LocalKeyOwner::Modal(ModalInput::HistoryDeletion),
            ..
        } => Some(PreeditField::HistoryFilter),
        ImeOwner::Tab {
            owner: LocalKeyOwner::Terminal(_) | LocalKeyOwner::Editor(_),
            ..
        } => Some(PreeditField::Terminal),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn a_failed_tab_launch_reports_the_discarded_input() {
    let (mut host, _) = super::headless_host();
    open_input_tab(&mut host);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
    host.handle_message(WindowMessage::NewInputTabFailed {
        focus_request: host.input.pending_tab_focus.unwrap(),
        tab_id: None,
        error: crate::session::LaunchFailure::NotStarted("test launch error".into()),
    })
    .unwrap();
    assert!(host.input.pending_tab_focus.is_none());
    assert!(host.input.new_tab_input.is_none());
    assert_eq!(
        host.render.input_state.lock().toast.as_ref().unwrap().text,
        "Could not open tab: test launch error. Queued actions canceled.",
    );
}

#[cfg(test)]
#[test]
fn focus_loss_clears_window_and_physical_modifiers() {
    use winit::keyboard::ModifiersState;

    let (mut host, _) = super::headless_host();
    host.handle_window_event(WindowEvent::Focused(true), false);
    host.handle_window_event(
        WindowEvent::ModifiersChanged((ModifiersState::CONTROL | ModifiersState::ALT).into()),
        false,
    );
    host.keyboard.physical_modifiers.shift_left = true;

    host.handle_window_event(WindowEvent::Focused(false), false);
    host.handle_window_event(WindowEvent::Focused(true), false);

    assert!(host.keyboard.modifiers.is_empty());
    assert!(super::mouse::effective_mouse_modifiers(&host.keyboard).is_empty());
}

#[cfg(all(test, unix))]
mod ime_tests {
    use clip41::ClipboardKind;
    use terminal41::test_support::TestTerm;
    use terminal41::view;
    use winit::keyboard::KeyCode;
    use winit::keyboard::NamedKey;

    use super::*;
    use crate::window_host::LocalKeyOwner;
    use crate::window_host::close_command_palette;
    use crate::window_host::headless_host;
    use crate::window_host::history_deletion_view;
    use crate::window_host::input::handle_key_press;
    use crate::window_host::open_command_palette;
    use crate::window_host::test_support::attach_echo_pty;
    use crate::window_host::test_support::capture_pty_input;
    use crate::window_host::test_support::read_pty_until;
    use crate::window_host::test_support::ready_echo_pty;

    #[test]
    fn close_confirmation_cancels_queued_input_but_keeps_tab_launches() {
        use crate::window_host::consent_geometry;
        use crate::window_host::test_support::press_test_key;

        let (mut host, _) = headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        let tab = TabId(3);
        let tabs = vec![TabId(1), TabId(2), tab];
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 2;
        }
        open_input_tab(&mut host);
        assert!(host.should_buffer_tab_key(
            PhysicalKey::Code(KeyCode::Enter),
            ElementState::Pressed,
            false,
            false,
        ));
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("pending".into(), None)),
            false,
        );
        open_input_tab(&mut host);

        host.handle_window_event(WindowEvent::CloseRequested, false);
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::SpawnNewTab(_, _))
        ));
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::Action(Action::CloseWindow))
        ));
        host.handle_message(WindowMessage::ShowCloseWindowConfirmation(tabs.clone()))
            .unwrap();
        let input = host.input.new_tab_input.as_ref().unwrap();
        assert!(matches!(
            input.events.as_slice(),
            [NewTabEvent::OpenFromActiveTab]
        ));
        assert!(input.preedit.is_none());
        {
            let state = host.render.input_state.lock();
            let geometry = consent_geometry(&state, host.metrics.window_size);
            let modal = state.history_confirmation.as_ref().unwrap();
            modal.acknowledge_if_readable(geometry, Instant::now());
            assert!(modal.was_presented_at(geometry));
        }

        let focus_request = host.input.pending_tab_focus.unwrap();
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, TestTerm::new_80x24().inner);
        host.handle_message(WindowMessage::OpenInputTab {
            focus_request,
            tab_id: tab,
            endpoint: Box::new(endpoint),
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        })
        .unwrap();
        assert!(actions.try_iter().any(
            |event| matches!(event, RenderEvent::SpawnNewTab(_, next) if next != focus_request)
        ));
        assert!(
            host.render
                .input_state
                .lock()
                .history_confirmation
                .is_some()
        );
        assert_eq!(
            capture_pty_input(
                &mut host.input.endpoints.get_mut(&tab).unwrap().writer,
                &mut reader,
                Duration::from_secs(5),
            ),
            b"|"
        );
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
        );
        assert!(actions.try_iter().any(
            |event| matches!(event, RenderEvent::CloseWindowConfirmed(closed) if closed == tabs)
        ));
    }

    #[test]
    fn pending_tab_input_replays_when_an_existing_tabs_menu_is_open() {
        use winit::dpi::PhysicalPosition;
        use winit::event::DeviceId;
        use winit::event::MouseButton;

        let (mut host, _) = headless_host();
        let original = TabId(1);
        let launched = TabId(2);
        let spawn = |tab| ready_echo_pty(tab, TestTerm::new_80x24().inner);
        let (original_endpoint, _original_pty, mut original_reader) = spawn(original);
        let (launched_endpoint, _launched_pty, mut launched_reader) = spawn(launched);
        host.input.endpoints.insert(original, original_endpoint);
        host.input.active_tab = Some(original);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_order = vec![original];
            state.tab_count = 1;
            state.last_presented_tab = Some(original);
        }

        open_input_tab(&mut host);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        assert!(matches!(
            host.input.new_tab_input.as_ref().unwrap().events.as_slice(),
            [NewTabEvent::ImeCommit(text)] if text == "queued"
        ));
        let device_id = DeviceId::dummy();
        host.handle_window_event(
            WindowEvent::CursorMoved {
                device_id,
                position: PhysicalPosition::new(10.0, 8.0),
            },
            false,
        );
        for state in [ElementState::Pressed, ElementState::Released] {
            host.handle_window_event(
                WindowEvent::MouseInput {
                    device_id,
                    state,
                    button: MouseButton::Right,
                },
                false,
            );
        }
        assert_eq!(
            host.render
                .input_state
                .lock()
                .tab_context_menu
                .as_ref()
                .map(|menu| menu.tab_id),
            Some(original)
        );

        host.handle_message(WindowMessage::OpenInputTab {
            focus_request: host.input.pending_tab_focus.unwrap(),
            tab_id: launched,
            endpoint: Box::new(launched_endpoint),
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        })
        .unwrap();

        assert!(host.render.input_state.lock().tab_context_menu.is_none());
        for (tab, reader, expected) in [
            (original, &mut original_reader, b"|".as_slice()),
            (launched, &mut launched_reader, b"queued|".as_slice()),
        ] {
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, reader, Duration::from_secs(5)),
                expected
            );
        }
    }

    #[test]
    fn ime_composition_does_not_move_from_a_dismissed_palette_to_the_child() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, TestTerm::new_80x24().inner);
        let timeout = Duration::from_secs(5);

        open_command_palette(&mut host);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("old".into(), None)), false);
        close_command_palette(&host.input, &mut host.render, &host.startup, None);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("late".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh|".into())), false);
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"fresh|");
    }

    #[test]
    fn ime_composition_waits_for_editor_paste_and_does_not_cross_prompts() {
        use crate::app::AppEvent;
        use crate::window_host::paste::request_editor_paste;

        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07");
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "paste ");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        host.render.input_state.lock().command_editor_config.enabled = true;
        let timeout = Duration::from_secs(5);
        let preedit = |host: &mut WindowHost, text: &str| {
            host.handle_window_event(WindowEvent::Ime(Ime::Preedit(text.into(), None)), false);
        };
        let commit = |host: &mut WindowHost, text: &str| {
            host.handle_window_event(WindowEvent::Ime(Ime::Commit(text.into())), false);
        };
        let deliver_paste_reply = |host: &mut WindowHost| loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        };
        let mut capture_input = |host: &mut WindowHost| {
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            capture_pty_input(writer, &mut reader, timeout)
        };

        preedit(&mut host, "composing");
        assert!(request_editor_paste(
            &mut host,
            tab,
            ClipboardKind::Clipboard
        ));
        handle_key_press(
            &mut host,
            Key::Character("c".into()),
            winit::keyboard::KeyLocation::Standard,
            winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::KeyC),
            false,
            Key::Character("c".into()),
            Some("c".into()),
        );
        commit(&mut host, "composed");
        assert_eq!(capture_input(&mut host), b"|");
        deliver_paste_reply(&mut host);
        assert_eq!(capture_input(&mut host), b"paste composed|");

        assert!(request_editor_paste(
            &mut host,
            tab,
            ClipboardKind::Clipboard
        ));
        preedit(&mut host, "old prompt");
        terminal41::TerminalProcessor::new().process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\r\n\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07",
        );
        deliver_paste_reply(&mut host);
        commit(&mut host, "stale");
        preedit(&mut host, "new prompt");
        commit(&mut host, "fresh");
        assert_eq!(capture_input(&mut host), b"fresh|");
    }

    #[test]
    fn ime_commits_only_to_the_active_modal_query() {
        use renderer41::Dialog;
        use renderer41::PreeditField;
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.update_search(view::SearchAction::Open);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        host.render.input_state.lock().history_deletion = Some(history_deletion_view(Vec::new()));

        let preedit = || WindowEvent::Ime(Ime::Preedit("界".into(), Some((3, 3))));
        let commit = || WindowEvent::Ime(Ime::Commit("界".into()));
        open_command_palette(&mut host);
        host.handle_window_event(preedit(), false);
        {
            let state = host.render.input_state.lock();
            let overlays = state.overlays();
            assert_eq!(
                overlays.preedit.unwrap().field,
                PreeditField::CommandPalette
            );
            assert!(matches!(
                overlays.dialog,
                Some(Dialog::Palette(view)) if view.query.is_empty()
            ));
            assert!(state.history_deletion.is_some());
        }
        host.handle_window_event(commit(), false);
        assert_eq!(
            host.render
                .input_state
                .lock()
                .command_palette
                .as_ref()
                .unwrap()
                .query,
            "界"
        );
        close_command_palette(&host.input, &mut host.render, &host.startup, None);

        host.handle_window_event(preedit(), false);
        {
            let overlays = host.render.input_state.lock().overlays();
            assert_eq!(overlays.preedit.unwrap().field, PreeditField::HistoryFilter);
            assert!(matches!(
                overlays.dialog,
                Some(Dialog::HistoryDeletion(view)) if view.query().is_empty()
            ));
        }
        host.render.input_state.lock().history_confirmation = Some(
            renderer41::HistoryConfirmationModal::new("Review".into(), "Confirm".into()),
        );
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        host.handle_window_event(commit(), false);
        host.render.input_state.lock().history_confirmation = None;
        assert!(
            host.render
                .input_state
                .lock()
                .history_deletion
                .as_ref()
                .unwrap()
                .query()
                .is_empty()
        );
        host.handle_window_event(preedit(), false);
        host.handle_window_event(commit(), false);
        let overlays = host.render.input_state.lock().overlays();
        assert!(overlays.preedit.is_none());
        assert!(matches!(
            overlays.dialog,
            Some(Dialog::HistoryDeletion(view)) if view.query() == "界"
        ));
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .search()
                .query()
                .is_empty()
        );
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");
    }

    #[test]
    fn find_ime_preedit_is_not_committed_until_the_ime_sends_a_commit() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.update_search(view::SearchAction::Open);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("界".into(), Some((3, 3)))),
            false,
        );
        let preedit = host.render.input_state.lock().overlays().preedit.unwrap();
        assert_eq!(preedit.field, renderer41::PreeditField::Find);
        assert_eq!(preedit.text, "界");
        assert_eq!(preedit.cursor, Some((3, 3)));
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .search()
                .query()
                .is_empty()
        );

        host.handle_window_event(WindowEvent::Ime(Ime::Commit("界".into())), false);
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().search().query(),
            "界"
        );
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");
    }

    #[test]
    fn pending_new_tab_holds_ime_input_for_its_own_endpoint() {
        let (mut host, _) = headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        let original = TabId(1);
        let new = TabId(2);
        let spawn = |id| ready_echo_pty(id, TestTerm::new_80x24().inner);
        let timeout = Duration::from_secs(5);
        let (endpoint, _original_pty, mut original_reader) = spawn(original);
        host.input.endpoints.insert(original, endpoint);
        host.input.active_tab = Some(original);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("old".into(), None)), false);
        open_input_tab(&mut host);
        let RenderEvent::SpawnNewTab(_, focus_request) = actions.try_recv().unwrap() else {
            panic!("expected a tab launch");
        };
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("late".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("n".into(), None)), false);
        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("next".into(), Some((1, 3)))),
            false,
        );
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        let writer = &mut host.input.endpoints.get_mut(&original).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut original_reader, timeout),
            b"|"
        );

        let (endpoint, _new_pty, mut new_reader) = spawn(new);
        host.handle_message(WindowMessage::OpenInputTab {
            focus_request,
            tab_id: new,
            endpoint: Box::new(endpoint),
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        })
        .unwrap();
        assert_eq!(host.input.active_tab, Some(new));
        assert_eq!(
            read_pty_until(&mut new_reader, b"queued", timeout),
            b"queued"
        );
        assert!(host.keyboard.ime_preedit_active);
        let preedit = host.render.input_state.lock().overlays().preedit.unwrap();
        assert_eq!(preedit.field, PreeditField::Terminal);
        assert_eq!(preedit.text, "next");
        assert_eq!(preedit.cursor, Some((1, 3)));
        assert_eq!(
            host.keyboard.ime_owner,
            Some(ImeOwner::Tab {
                tab: new,
                owner: LocalKeyOwner::Terminal(new),
                editor_prompt: None,
            })
        );
        select_input_tab(&mut host, original);
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("next".into())), false);
        for (id, reader) in [(original, &mut original_reader), (new, &mut new_reader)] {
            let writer = &mut host.input.endpoints.get_mut(&id).unwrap().writer;
            assert_eq!(capture_pty_input(writer, reader, timeout), b"|");
        }
    }

    #[test]
    fn pending_tab_overflow_discards_preedit_and_its_late_commit() {
        let (mut host, _) = headless_host();
        let [first, second] = [TabId(1), TabId(2)];
        let (first_endpoint, _first_pty, mut first_reader) =
            ready_echo_pty(first, TestTerm::new_80x24().inner);
        let (second_endpoint, _second_pty, mut second_reader) =
            ready_echo_pty(second, TestTerm::new_80x24().inner);

        open_input_tab(&mut host);
        for _ in 0..128 {
            host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        }
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
        assert!(host.input.new_tab_input.as_ref().unwrap().preedit.is_some());

        open_input_tab(&mut host);
        let pending = host.input.new_tab_input.as_ref().unwrap();
        assert!(pending.overflowed);
        assert!(pending.preedit.is_none());
        assert!(matches!(
            pending.events.as_slice(),
            [NewTabEvent::OpenFromActiveTab]
        ));
        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("updated".into(), None)),
            false,
        );
        assert!(host.input.new_tab_input.as_ref().unwrap().preedit.is_none());

        for (tab_id, endpoint) in [(first, first_endpoint), (second, second_endpoint)] {
            host.handle_message(WindowMessage::OpenInputTab {
                focus_request: host.input.pending_tab_focus.unwrap(),
                tab_id,
                endpoint: Box::new(endpoint),
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Ready,
                ),
            })
            .unwrap();
        }
        assert_eq!(host.input.active_tab, Some(second));
        assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::Canceled));
        assert!(host.render.input_state.lock().preedit.is_none());
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit(String::new(), None)), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("updated".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("fresh".into(), None)), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);

        for (tab, reader, expected) in [
            (first, &mut first_reader, b"|".as_slice()),
            (second, &mut second_reader, b"fresh|".as_slice()),
        ] {
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, reader, Duration::from_secs(5)),
                expected
            );
        }
    }

    #[test]
    fn replayed_ime_commit_follows_queued_previous_tab_action() {
        use config41::keybindings::Keybindings;
        use winit::keyboard::ModifiersState;

        use super::super::test_support::press_test_key;

        let (mut host, _) = headless_host();
        let original = TabId(1);
        let launched = TabId(2);
        let spawn = |id| ready_echo_pty(id, TestTerm::new_80x24().inner);
        let (endpoint, _original_pty, mut original_reader) = spawn(original);
        host.input.endpoints.insert(original, endpoint);
        host.input.active_tab = Some(original);
        {
            let mut state = host.render.input_state.lock();
            state.tab_order = vec![original, launched];
            state.keybindings = Keybindings::defaults();
        }
        open_input_tab(&mut host);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("next".into(), None)), false);

        let (endpoint, _launched_pty, mut launched_reader) = spawn(launched);
        host.input.endpoints.insert(launched, endpoint);
        let focus_request = host.input.pending_tab_focus.unwrap();
        let input = host
            .finish_tab_focus(focus_request, Some(launched))
            .unwrap();
        let replay_ime = host.input.active_tab == Some(launched);
        host.keyboard.modifiers = ModifiersState::CONTROL;
        // Winit's KeyEvent cannot be constructed outside winit. Dispatch the
        // buffered key at the same keyboard entry point as replay.
        press_test_key(
            &mut host,
            Key::Named(NamedKey::PageUp),
            KeyCode::PageUp,
            false,
        );
        assert_eq!(host.input.active_tab, Some(original));
        host.replay_pending_tab_events(input.events, replay_ime);
        assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::PendingTab));
        assert!(host.keyboard.ime_preedit_active);

        let timeout = Duration::from_secs(5);
        let writer = &mut host.input.endpoints.get_mut(&original).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut original_reader, timeout),
            b"queued|"
        );
        let writer = &mut host.input.endpoints.get_mut(&launched).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut launched_reader, timeout),
            b"|"
        );
    }

    #[test]
    fn pending_composition_follows_queued_tab_actions_to_find() {
        let (mut host, _) = headless_host();
        let first = TabId(1);
        let second = TabId(2);
        let (first_endpoint, _first_pty, mut first_reader) =
            ready_echo_pty(first, TestTerm::new_80x24().inner);
        let (second_endpoint, _second_pty, mut second_reader) =
            ready_echo_pty(second, TestTerm::new_80x24().inner);
        let second_terminal = second_endpoint.terminal.clone();

        open_input_tab(&mut host);
        open_input_tab(&mut host);
        host.handle_window_event(
            WindowEvent::Ime(Ime::Preedit("界".into(), Some((3, 3)))),
            false,
        );
        host.handle_message(WindowMessage::OpenInputTab {
            focus_request: host.input.pending_tab_focus.unwrap(),
            tab_id: first,
            endpoint: Box::new(first_endpoint),
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        })
        .unwrap();
        assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::PendingTab));
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        host.handle_message(WindowMessage::OpenInputTab {
            focus_request: host.input.pending_tab_focus.unwrap(),
            tab_id: second,
            endpoint: Box::new(second_endpoint),
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::OpenSearch(second_terminal),
            ),
        })
        .unwrap();
        let preedit = host.render.input_state.lock().overlays().preedit.unwrap();
        assert_eq!(preedit.field, PreeditField::Find);
        assert_eq!(preedit.text, "界");
        assert_eq!(preedit.cursor, Some((3, 3)));
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("界".into())), false);
        assert!(host.render.input_state.lock().overlays().preedit.is_none());
        assert_eq!(
            host.input.endpoints[&second]
                .terminal
                .lock()
                .search()
                .query(),
            "界"
        );
        for (tab, reader) in [(first, &mut first_reader), (second, &mut second_reader)] {
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, reader, Duration::from_secs(5)),
                b"|"
            );
        }
    }

    #[test]
    fn a_failed_terminal_worker_retries_queued_opens_but_not_terminal_input() {
        let (mut host, _) = headless_host();
        let (sender, actions) = std::sync::mpsc::channel();
        host.render.event_tx = sender;
        let failed = TabId(1);
        let (endpoint, _pty, mut reader) = ready_echo_pty(failed, TestTerm::new_80x24().inner);

        open_input_tab(&mut host);
        let RenderEvent::SpawnNewTab(_, focus_request) = actions.try_recv().unwrap() else {
            panic!("expected the initial launch");
        };
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
        queue_input_tab(
            &mut host,
            crate::session::SessionLaunch {
                umask: Some(0o077),
                ..Default::default()
            },
        );

        host.handle_message(WindowMessage::OpenInputTab {
            focus_request,
            tab_id: failed,
            endpoint: Box::new(endpoint),
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Unavailable,
            ),
        })
        .unwrap();

        let RenderEvent::SpawnNewTab(launch, next) = actions.try_recv().unwrap() else {
            panic!("expected the queued tab launch");
        };
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::DiscardFailedTab(id)) if id == failed
        ));
        assert_eq!(launch.umask, Some(0o077));
        assert_ne!(focus_request, next);
        assert_eq!(host.input.pending_tab_focus, Some(next));
        assert!(host.input.new_tab_input.as_ref().unwrap().events.is_empty());
        assert_eq!(host.keyboard.ime_owner, Some(ImeOwner::Canceled));
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            concat!(
                "Could not start terminal: The requested process may have run. ",
                "Check its effects before retrying: worker unavailable. Queued actions canceled."
            )
        );
        let writer = &mut host.input.endpoints.get_mut(&failed).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"|"
        );
    }

    #[test]
    fn focus_loss_cancels_active_tab_composition_without_ime_disabled() {
        for delayed_commit in [false, true] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, TestTerm::new_80x24().inner);

            host.handle_window_event(WindowEvent::Focused(true), false);
            host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
            assert!(host.render.input_state.lock().preedit.is_some());

            host.handle_window_event(WindowEvent::Focused(false), false);
            assert!(host.render.input_state.lock().preedit.is_none());
            host.handle_window_event(WindowEvent::Focused(true), false);
            if delayed_commit {
                host.handle_window_event(
                    WindowEvent::Ime(Ime::Preedit(String::new(), None)),
                    false,
                );
                host.handle_window_event(WindowEvent::Ime(Ime::Commit("stale".into())), false);
            }
            host.handle_window_event(WindowEvent::Ime(Ime::Preedit("fresh".into(), None)), false);
            assert!(host.render.input_state.lock().preedit.is_some());
            host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);

            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
                b"fresh|"
            );
        }
    }

    #[test]
    fn focus_loss_cancels_composition_while_a_tab_is_opening() {
        let (mut host, _) = headless_host();
        let tab_id = TabId(1);
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab_id, TestTerm::new_80x24().inner);

        host.handle_window_event(WindowEvent::Focused(true), false);
        open_input_tab(&mut host);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
        host.handle_window_event(WindowEvent::Focused(false), false);
        host.handle_message(WindowMessage::OpenInputTab {
            focus_request: host.input.pending_tab_focus.unwrap(),
            tab_id,
            endpoint: Box::new(endpoint),
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        })
        .unwrap();
        host.handle_window_event(WindowEvent::Focused(true), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit(String::new(), None)), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("stale".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("fresh".into(), None)), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);

        let writer = &mut host.input.endpoints.get_mut(&tab_id).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"fresh|"
        );
    }

    #[test]
    fn selecting_an_existing_tab_cancels_ime_composition_from_a_pending_tab() {
        let (mut host, _) = headless_host();
        let original = TabId(1);
        let (_pty, mut reader) = attach_echo_pty(&mut host, original, TestTerm::new_80x24().inner);
        let timeout = Duration::from_secs(5);

        open_input_tab(&mut host);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
        select_input_tab(&mut host, original);
        assert!(
            host.render
                .input_state
                .lock()
                .toast
                .as_ref()
                .is_some_and(|toast| toast.text == "Queued actions canceled when switching tabs")
        );
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("stale".into())), false);
        host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);
        assert_eq!(read_pty_until(&mut reader, b"fresh", timeout), b"fresh");
    }
}

#[cfg(test)]
#[test]
fn a_queued_new_tab_shortcut_does_not_open_a_tab_over_the_palette() {
    let (mut host, _) = super::headless_host();
    let (sender, events) = std::sync::mpsc::channel();
    host.render.event_tx = sender;
    super::command_runtime::open_command_palette(&mut host);

    host.replay_pending_tab_events(vec![NewTabEvent::OpenFromShortcut], true);

    assert!(host.input.pending_tab_focus.is_none());
    assert!(events.try_recv().is_err());
    assert!(host.render.input_state.lock().command_palette.is_some());

    host.replay_pending_tab_events(vec![NewTabEvent::OpenFromActiveTab], true);
    assert!(matches!(
        events.try_recv(),
        Ok(RenderEvent::SpawnNewTab(..))
    ));
}

#[cfg(all(test, unix))]
#[test]
fn a_queued_key_bound_to_new_tab_can_edit_find_after_launch() {
    use config41::keybindings::KeySpec;
    use config41::keybindings::Keybinding;
    use config41::keybindings::Keybindings;
    use terminal41::test_support::TestTerm;
    use winit::keyboard::KeyCode;
    use winit::keyboard::ModifiersState;
    use winit::keyboard::NamedKey;

    use super::input::is_dedicated_new_tab_shortcut;
    use super::test_support::press_test_key;
    use super::test_support::test_pty;

    let (mut host, _) = super::headless_host();
    let (sender, events) = std::sync::mpsc::channel();
    host.render.event_tx = sender;
    let tab = TabId(1);
    let (endpoint, _pty, _reader) = test_pty(tab, TestTerm::new_80x24().inner, "exec cat");
    host.input.endpoints.insert(tab, endpoint);
    host.render.input_state.lock().keybindings = Keybindings::from_config(vec![
        Keybinding {
            key: KeySpec::Char('t'),
            mods: ModifiersState::empty(),
            action: Action::NewTab,
        },
        Keybinding {
            key: KeySpec::Char('t'),
            mods: ModifiersState::CONTROL,
            action: Action::NewTab,
        },
        Keybinding {
            key: KeySpec::Char('f'),
            mods: ModifiersState::CONTROL,
            action: Action::OpenSearch,
        },
    ]);
    open_input_tab(&mut host);
    let RenderEvent::SpawnNewTab(_, focus_request) = events.try_recv().unwrap() else {
        panic!("expected the initial tab launch");
    };
    let key = Key::Character("t".into());
    let physical = PhysicalKey::Code(KeyCode::KeyT);
    assert!(!is_dedicated_new_tab_shortcut(
        &host,
        &key,
        &key,
        physical,
        ModifiersState::empty()
    ));
    assert!(is_dedicated_new_tab_shortcut(
        &host,
        &key,
        &key,
        physical,
        ModifiersState::CONTROL
    ));

    assert!(host.finish_tab_focus(focus_request, Some(tab)).is_some());
    // Winit does not expose a KeyEvent constructor. Dispatch the queued
    // keyboard events at the same input entry point as replay.
    host.keyboard.modifiers = ModifiersState::CONTROL;
    press_test_key(&mut host, Key::Character("f".into()), KeyCode::KeyF, false);
    host.keyboard.modifiers = ModifiersState::empty();
    press_test_key(&mut host, key.clone(), KeyCode::KeyT, false);
    assert_eq!(
        host.input.endpoints[&tab].terminal.lock().search().query(),
        "t"
    );
    let requested_tab = || {
        events
            .try_iter()
            .any(|event| matches!(event, RenderEvent::SpawnNewTab(..)))
    };
    assert!(!requested_tab());

    press_test_key(
        &mut host,
        Key::Named(NamedKey::Escape),
        KeyCode::Escape,
        false,
    );
    press_test_key(&mut host, key, KeyCode::KeyT, false);
    assert!(requested_tab());
}

#[cfg(all(test, unix))]
#[test]
fn removing_a_tab_dismisses_only_its_menu_and_window_picker() {
    use terminal41::test_support::TestTerm;

    use super::test_support::test_pty;

    let (mut host, _) = super::headless_host();
    let tab_id = TabId(1);
    let other_id = TabId(2);
    let (tab, _tab_pty, _tab_reader) = test_pty(tab_id, TestTerm::new_80x24().inner, "exec cat");
    let (other, _other_pty, _other_reader) =
        test_pty(other_id, TestTerm::new_80x24().inner, "exec cat");
    host.input.endpoints.insert(tab_id, tab);
    host.input.endpoints.insert(other_id, other);
    super::window_picker::open_window_picker(&mut host, tab_id, Vec::new());
    host.render.input_state.lock().tab_context_menu = Some(renderer41::TabContextMenu {
        tab_id,
        x: 0.0,
        hovered_item: None,
    });

    host.handle_message(WindowMessage::RemoveInputEndpoint(other_id))
        .unwrap();
    {
        let state = host.render.input_state.lock();
        assert!(state.window_picker.is_some());
        assert!(state.tab_context_menu.is_some());
    }
    host.handle_message(WindowMessage::RemoveInputEndpoint(tab_id))
        .unwrap();
    let state = host.render.input_state.lock();
    assert!(state.window_picker.is_none());
    assert!(state.tab_context_menu.is_none());
}

#[cfg(test)]
#[test]
fn recording_close_keys_bypass_pending_tab_input() {
    use winit::keyboard::KeyCode;

    use crate::window_host::LocalKeyOwner;
    use crate::window_host::ModalInput;
    use crate::window_host::RecordingPopupState;
    use crate::window_host::RecordingPopupView;
    use crate::window_host::headless_host;

    let (mut host, _messages) = headless_host();
    queue_input_tab(&mut host, Default::default());
    assert!(host.input.pending_tab_focus.is_some());

    for code in [KeyCode::Enter, KeyCode::Escape] {
        let physical = PhysicalKey::Code(code);
        assert!(host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));

        host.modals.recording_popup = Some(RecordingPopupState::PendingClose {
            tabs: vec![TabId(1)],
        });
        super::recording::update_recording_popup_view(
            &mut host,
            Some(RecordingPopupView::new(vec!["Close recording?".into()])),
        );
        assert!(!host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));

        host.keyboard
            .local_keys
            .insert(physical, LocalKeyOwner::Modal(ModalInput::Recording));
        host.modals.recording_popup = None;
        super::recording::update_recording_popup_view(&mut host, None);
        assert!(!host.should_buffer_tab_key(physical, ElementState::Pressed, true, false));
        assert!(!host.should_buffer_tab_key(physical, ElementState::Released, false, false));
        handle_key_release(&mut host, physical);
        assert!(host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));
    }
}

#[cfg(test)]
#[test]
fn tab_context_menu_keys_bypass_pending_tab_input() {
    use winit::keyboard::KeyCode;

    let (mut host, _) = super::headless_host();
    open_input_tab(&mut host);
    let physical = PhysicalKey::Code(KeyCode::KeyA);
    assert!(host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));

    host.render.input_state.lock().tab_context_menu = Some(renderer41::TabContextMenu {
        tab_id: TabId(1),
        x: 0.0,
        hovered_item: None,
    });
    assert!(!host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));
    assert!(!host.should_buffer_tab_key(physical, ElementState::Released, false, false));
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("blocked".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);

    host.render.input_state.lock().tab_context_menu = None;
    assert!(!host.should_buffer_tab_key(physical, ElementState::Pressed, true, false));
    assert!(!host.should_buffer_tab_key(physical, ElementState::Released, false, false));
    assert!(host.should_buffer_tab_key(physical, ElementState::Pressed, false, false));
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("stale".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);
    let queued = &host.input.new_tab_input.as_ref().unwrap().events;
    assert!(matches!(queued.as_slice(), [NewTabEvent::ImeCommit(text)] if text == "fresh"));
}

#[cfg(test)]
#[test]
fn confirmation_ime_commits_do_not_enter_the_pending_tab_queue() {
    let (mut host, _) = super::headless_host();
    open_input_tab(&mut host);
    host.handle_window_event(WindowEvent::Ime(Ime::Preedit("before".into(), None)), false);
    host.render.input_state.lock().history_confirmation = Some(
        renderer41::HistoryConfirmationModal::new("Review".into(), "Confirm".into()),
    );
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("before".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("direct".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Preedit("during".into(), None)), false);
    host.render.input_state.lock().history_confirmation = None;
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("during".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);

    let queued = &host.input.new_tab_input.as_ref().unwrap().events;
    assert!(matches!(queued.as_slice(), [NewTabEvent::ImeCommit(text)] if text == "fresh"));
}

#[cfg(test)]
#[test]
fn a_timed_out_tab_launch_retries_queued_opens_but_not_terminal_input() {
    let (mut host, _) = super::headless_host();
    let (sender, events) = std::sync::mpsc::channel();
    host.render.event_tx = sender;
    queue_input_tab(
        &mut host,
        crate::session::SessionLaunch {
            umask: Some(0o027),
            ..Default::default()
        },
    );
    let RenderEvent::SpawnNewTab(_, stalled) = events.try_recv().unwrap() else {
        panic!("expected the initial launch");
    };
    let input = host.input.new_tab_input.as_mut().unwrap();
    input.push(NewTabEvent::OpenFromShortcut);
    for _ in 0..128 {
        input.push(NewTabEvent::ImeCommit("do not replay".into()));
    }
    queue_input_tab(
        &mut host,
        crate::session::SessionLaunch {
            umask: Some(0o077),
            ..Default::default()
        },
    );
    assert!(host.input.new_tab_input.as_ref().unwrap().overflowed);
    assert!(events.try_recv().is_err());

    let fail = |host: &mut WindowHost, focus_request| {
        host.handle_message(WindowMessage::NewInputTabFailed {
            focus_request,
            tab_id: None,
            error: crate::session::LaunchFailure::NotStarted("tab setup timed out".into()),
        })
        .unwrap();
    };
    fail(&mut host, stalled);
    let RenderEvent::SpawnNewTab(first, next) = events.try_recv().unwrap() else {
        panic!("expected a follow-up launch");
    };
    assert_eq!(first.umask, None);
    assert_ne!(stalled, next);
    assert!(matches!(
        events.try_recv(),
        Ok(RenderEvent::TabLaunchFailureHandled(id)) if id == stalled
    ));
    let buffered = &host.input.new_tab_input.as_ref().unwrap().events;
    assert!(
        matches!(buffered.as_slice(), [NewTabEvent::Open(launch)] if launch.umask == Some(0o077))
    );
    assert!(
        host.render
            .input_state
            .lock()
            .toast
            .as_ref()
            .unwrap()
            .text
            .contains("Queued actions canceled")
    );
    fail(&mut host, stalled);
    assert_eq!(host.input.pending_tab_focus, Some(next));
    assert!(matches!(
        events.try_recv(),
        Ok(RenderEvent::TabLaunchFailureHandled(id)) if id == stalled
    ));
    fail(&mut host, next);
    let RenderEvent::SpawnNewTab(second, last) = events.try_recv().unwrap() else {
        panic!("expected the second follow-up launch");
    };
    assert_eq!(second.umask, Some(0o077));
    assert!(matches!(
        events.try_recv(),
        Ok(RenderEvent::TabLaunchFailureHandled(id)) if id == next
    ));
    fail(&mut host, last);
    assert!(host.input.pending_tab_focus.is_none());
    assert!(host.input.new_tab_input.is_none());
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

pub(crate) fn activate_input_tab(
    host: &mut WindowHost,
    tab_id: Option<TabId>,
) {
    let previous = host.input.active_tab;
    set_input_tab(host, tab_id);
    // The renderer reaffirms the active tab at startup. Fitting its grid
    // again would drop any pixels left over after fitting whole cells.
    if let Some(tab_id) = host.input.active_tab
        && previous != Some(tab_id)
    {
        request_window_size_for_tab(host, tab_id);
    }
}

fn set_input_tab(
    host: &mut WindowHost,
    tab_id: Option<TabId>,
) {
    let previous = host.input.active_tab;
    let tab_id = tab_id.filter(|id| {
        host.input.endpoints.contains_key(id) && !host.input.closing_tabs.contains(id)
    });
    if previous != tab_id {
        super::paste::note_input_after_paste(host);
        host.modals.invalidate_history_lookup();
        super::close_gutter_popup(&host.render, &mut host.input);
        super::stop_selection_drag(&mut host.mouse);
        host.mouse.last_motion_position = None;
        host.mouse.wheel.reset();
        host.mouse.last_click_cell = None;
        host.mouse.last_click_time = None;
        if matches!(
            host.modals.recording_popup,
            Some(super::RecordingPopupState::PendingStart { .. })
        ) {
            super::dismiss_recording_popup(
                &mut host.modals,
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
        }
    }
    host.input.active_tab = tab_id;
    if previous != tab_id {
        super::mouse::update_pointer(host);
        if host.keyboard.ime_owner.is_some() {
            if matches!(host.keyboard.ime_owner, Some(ImeOwner::Tab { tab, .. }) if Some(tab) != tab_id)
            {
                host.keyboard.ime_owner = Some(ImeOwner::Canceled);
            }
            update_preedit(host, None);
        }
        if host.input.window_focused {
            report_tab_focus(host, previous, false);
            report_tab_focus(host, tab_id, true);
        }
        if let Some(previous) = previous {
            discard_tab_permissions(host, previous);
            sync_tab_visibility(&host.input, previous);
        }
    }
    if let Some(tab_id) = tab_id {
        sync_tab_visibility(&host.input, tab_id);
    }
    refresh_command_editor_view(host);
}

pub(crate) fn select_input_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    if !host.input.can_select_tab(tab_id) {
        return;
    }
    let focus_request = host.begin_tab_focus();
    let abandoned_input = host.input.new_tab_input.take();
    if abandoned_input
        .as_ref()
        .is_some_and(super::NewTabInput::has_queued_events)
    {
        show_toast(host, "Queued actions canceled when switching tabs");
    }
    if abandoned_input.is_some() && host.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
        host.keyboard.ime_owner = Some(ImeOwner::Canceled);
    }
    // Route keys now, but fit the window only after the renderer reconciles
    // the selected tab's grid with any intervening resize.
    set_input_tab(host, Some(tab_id));
    send(
        &mut host.render,
        RenderEvent::SetActiveTab(tab_id, focus_request),
    );
}

pub(crate) fn request_close_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    if !host.input.closing_tabs.insert(tab_id) {
        return;
    }
    if host.input.active_tab == Some(tab_id) {
        set_input_tab(host, None);
    }
    send(&mut host.render, RenderEvent::CloseTab(tab_id));
}

pub(crate) fn request_close_other_tabs(
    host: &mut WindowHost,
    keep: TabId,
) {
    if host.input.closing_tabs.contains(&keep) {
        return;
    }
    let closing: Vec<_> = host
        .render
        .input_state
        .lock()
        .tab_order
        .iter()
        .copied()
        .filter(|&id| id != keep && host.input.closing_tabs.insert(id))
        .collect();
    if host
        .input
        .active_tab
        .is_some_and(|id| closing.contains(&id))
    {
        set_input_tab(host, None);
    }
    send(
        &mut host.render,
        RenderEvent::CloseOtherTabs { keep, closing },
    );
}

pub(crate) fn open_input_tab(host: &mut WindowHost) {
    open_or_queue_input_tab(host, NewTabEvent::OpenFromActiveTab);
}

fn open_or_queue_input_tab(
    host: &mut WindowHost,
    deferred: NewTabEvent,
) {
    if let Some(input) = &mut host.input.new_tab_input {
        input.push(deferred);
        return;
    }
    let launch = host
        .input
        .active_tab
        .and_then(|id| host.input.endpoints.get(&id))
        .map(|endpoint| super::input::launch_from_endpoint(endpoint, None))
        .unwrap_or_else(|| crate::session::SessionLaunch {
            environment: host.input.launch_environment.clone(),
            umask: host.input.launch_umask,
            ..Default::default()
        });
    queue_input_tab(host, launch);
}

pub(crate) fn open_input_tab_from(
    host: &mut WindowHost,
    tab: TabId,
) {
    let Some(endpoint) = host.input.endpoints.get(&tab) else {
        return;
    };
    let launch = super::input::launch_from_endpoint(endpoint, None);
    queue_input_tab(host, launch);
}

pub(crate) fn queue_input_tab(
    host: &mut WindowHost,
    launch: crate::session::SessionLaunch,
) {
    if let Some(input) = &mut host.input.new_tab_input {
        input.push(NewTabEvent::Open(launch));
    } else {
        host.input.new_tab_input = Some(Default::default());
        let focus_request = host.begin_tab_focus();
        activate_input_tab(host, None);
        send(
            &mut host.render,
            RenderEvent::SpawnNewTab(launch, focus_request),
        );
    }
}

fn set_window_focus(
    host: &mut WindowHost,
    focused: bool,
) {
    if host.input.window_focused != focused {
        host.input.window_focused = focused;
        let active_tab = host.input.active_tab;
        report_tab_focus(host, active_tab, focused);
    }
}

fn report_tab_focus(
    host: &mut WindowHost,
    tab_id: Option<TabId>,
    focused: bool,
) {
    if let Some(endpoint) = tab_id.and_then(|id| host.input.endpoints.get_mut(&id))
        && let Err(error) = report_terminal_focus(endpoint, focused, Instant::now())
    {
        show_pty_reply_error(host, error);
    }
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
        endpoint.terminal_thread.notify();
    }
}
