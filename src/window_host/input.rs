use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Instant;

use commands41::EditOutcome;
use commands41::EditorInput;
use commands41::apply_input;
use config41::keybindings::Action;
use terminal41::ClipboardRequest;
use terminal41::HostInput;
use terminal41::KittyFileRequest;
use terminal41::TerminalEffects;
use terminal41::apply_host_input;
use terminal41::selection::search_active;
use terminal41::view::SearchAction;
use unicode_segmentation::UnicodeSegmentation;
use winit::event::ElementState;
use winit::event::KeyEvent;
use winit::keyboard::Key;
use winit::keyboard::KeyCode;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

use super::CommandPaletteInvocation;
use super::DeferredEditorAction;
use super::ForwardedKeyEncoding;
use super::InputEndpoint;
use super::InputRuntime;
use super::KeyboardRuntime;
use super::PermissionDecision;
use super::PermissionRequest;
use super::RecordingPopupState;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::accept_command_palette_selection;
use super::actions::dispatch_action;
pub(crate) use super::actions::launch_from_endpoint;
#[cfg(test)]
pub(crate) use super::actions::run_local_action;
use super::cancel_confirmation;
use super::clear_terminal_selection_for_tab;
use super::close_command_palette;
use super::close_history_deletion;
use super::command_editor_config;
use super::command_editor_history_entries;
use super::command_editor_input;
use super::command_editor_input_context;
use super::command_editor_settings;
use super::command_editor_view;
use super::command_palette_is_open;
use super::complete_host_command_palette_selection;
use super::confirm_dialog;
use super::delete_displayed_history_entries;
use super::dismiss_recording_popup;
use super::enqueue_persistent_command_history;
use super::history_actions::HistoryDeletionScroll;
use super::history_deletion_is_open;
use super::ignored_command_editor_input_falls_through;
use super::keybindings;
use super::keyboard::discard_unforwarded_input;
use super::keyboard::forward_key_press;
use super::keyboard::forward_recorded_repeat;
use super::keyboard::handle_key_release;
use super::keyboard::kitty_event_modifiers;
use super::keyboard::native_option_text;
use super::keyboard::show_pty_input_error;
use super::move_host_command_palette_selection;
use super::notify_interaction_changed;
use super::paste::cancel_paste_for_interrupt;
use super::paste::is_paste_submit_key;
use super::paste::note_input_after_paste;
use super::paste::pending_editor_actions;
use super::paste::queue_search_key_during_paste;
use super::paste::resolve_raw_paste;
use super::permission_key_decision;
use super::plain_control_character_key;
use super::refresh_command_editor_view_for_tab;
use super::request_window_grid_size;
use super::scroll_host_history_deletion;
use super::set_command_editor_view;
use super::settle_permission_modal;
use super::show_toast;
use super::update_command_palette_query;
use super::update_history_deletion_query;
use crate::renderer::KittyInput;
use crate::renderer::KittyKeyEventType;
use crate::renderer::kitty_encode_ime_commit;
use crate::renderer::latin_shortcut_letter;
use crate::reset_tab_viewport_and_invalidate;
use crate::reset_viewport_and_invalidate;
use crate::unpark_thread_if_started;

pub(crate) fn handle_recording_popup_key(
    host: &mut WindowHost,
    key: &Key,
) -> bool {
    let Some(popup) = host.modals.recording_popup.as_ref() else {
        return false;
    };
    if *key == Key::Named(NamedKey::Enter) {
        let state = host.render.input_state.lock();
        let geometry = super::interaction::consent_geometry(&state, host.metrics.window_size);
        if !state
            .recording_popup
            .as_ref()
            .is_some_and(|view| view.was_presented_at(geometry, state.gutter_width as f32))
        {
            return true;
        }
    }
    match popup {
        RecordingPopupState::PendingStart { tab_id, path } => match key {
            Key::Named(NamedKey::Enter) => {
                super::prepare_recording_start(host, *tab_id, path.clone());
                true
            }
            Key::Named(NamedKey::Escape) => {
                dismiss_recording_popup(
                    &mut host.modals,
                    &host.input,
                    &mut host.render,
                    &host.startup,
                    host.window.as_ref(),
                );
                true
            }
            _ => false,
        },
        RecordingPopupState::PendingClose { .. } => match key {
            Key::Named(NamedKey::Enter) => {
                super::recording::confirm_recording_close(host);
                true
            }
            Key::Named(NamedKey::Escape) => {
                super::recording::cancel_recording_close(host);
                true
            }
            _ => false,
        },
        RecordingPopupState::FinishingWindow { .. } => match key {
            Key::Named(NamedKey::Enter) => {
                super::recording::abandon_recordings_and_close(host);
                true
            }
            Key::Named(NamedKey::Escape) => true,
            _ => false,
        },
    }
}

pub(crate) fn handle_permission_modal_key(
    host: &mut WindowHost,
    key: &Key,
) {
    if host.modals.permission_modal.is_none() || !super::permissions::permission_input_focused(host)
    {
        return;
    }
    let modifiers = host.keyboard.modifiers | host.keyboard.physical_modifiers.modifiers();
    if modifiers.is_empty() {
        match key {
            Key::Named(NamedKey::ArrowRight | NamedKey::PageDown) => {
                super::permissions::navigate_permission_modal(host, true);
                return;
            }
            Key::Named(NamedKey::ArrowLeft | NamedKey::PageUp) => {
                super::permissions::navigate_permission_modal(host, false);
                return;
            }
            _ => {}
        }
    }
    let decision = if plain_control_character_key(key, modifiers, "c")
        && host
            .modals
            .permission_modal
            .as_ref()
            .is_some_and(|modal| matches!(modal.request, PermissionRequest::RawPaste { .. }))
    {
        PermissionDecision::Deny
    } else if let Some(decision) = permission_key_decision(key, modifiers) {
        decision
    } else {
        return;
    };
    if decision == PermissionDecision::Allow && !super::permissions::permission_approval_ready(host)
    {
        return;
    }
    settle_permission_modal(host, decision);
}

fn handle_history_confirmation_key(
    host: &mut WindowHost,
    key: &Key,
) {
    match key {
        Key::Named(NamedKey::Enter) => confirm_dialog(host),
        Key::Named(NamedKey::Escape) => cancel_confirmation(host),
        _ => {}
    }
}

fn handle_history_deletion_key(
    host: &mut WindowHost,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    if host.modals.history_deletion_opening {
        if *key == Key::Named(NamedKey::Escape) {
            close_history_deletion(host);
        }
        return true;
    }
    if !history_deletion_is_open(&host.render) {
        return false;
    }

    match key {
        Key::Named(NamedKey::Escape) => close_history_deletion(host),
        Key::Named(NamedKey::Enter) => delete_displayed_history_entries(host),
        Key::Named(NamedKey::ArrowUp) => {
            scroll_host_history_deletion(host, HistoryDeletionScroll::Lines(-1))
        }
        Key::Named(NamedKey::ArrowDown) => {
            scroll_host_history_deletion(host, HistoryDeletionScroll::Lines(1))
        }
        Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight) => {
            let forward = *key == Key::Named(NamedKey::ArrowRight);
            let pan = if modifiers.shift_key() {
                renderer41::HistoryDeletionPan::Page { forward }
            } else {
                renderer41::HistoryDeletionPan::Columns(if forward { 1 } else { -1 })
            };
            scroll_host_history_deletion(host, HistoryDeletionScroll::Text(pan));
        }
        Key::Named(NamedKey::Home | NamedKey::End) => scroll_host_history_deletion(
            host,
            HistoryDeletionScroll::Text(renderer41::HistoryDeletionPan::Edge {
                forward: *key == Key::Named(NamedKey::End),
            }),
        ),
        Key::Named(NamedKey::PageUp) => {
            scroll_host_history_deletion(host, HistoryDeletionScroll::Page { forward: false })
        }
        Key::Named(NamedKey::PageDown) => {
            scroll_host_history_deletion(host, HistoryDeletionScroll::Page { forward: true })
        }
        Key::Named(NamedKey::Backspace) => update_history_deletion_query(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
            remove_last_grapheme,
        ),
        Key::Named(NamedKey::Space)
            if !modifiers.control_key() && !modifiers.alt_key() && !modifiers.super_key() =>
        {
            update_history_deletion_query(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
                |query| {
                    query.push(' ');
                },
            );
        }
        Key::Character(text)
            if !modifiers.control_key() && !modifiers.alt_key() && !modifiers.super_key() =>
        {
            update_history_deletion_query(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
                |query| {
                    query.push_str(text);
                },
            );
        }
        _ => {}
    }
    true
}

pub(crate) fn handle_command_palette_key(
    host: &mut WindowHost,
    tab_id: TabId,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    if !command_palette_is_open(&host.render) {
        return false;
    }

    let action = match key {
        Key::Named(NamedKey::Escape) => {
            close_command_palette(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
            None
        }
        Key::Named(NamedKey::ArrowUp) => {
            move_host_command_palette_selection(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
                -1,
            );
            None
        }
        Key::Named(NamedKey::ArrowDown) => {
            move_host_command_palette_selection(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
                1,
            );
            None
        }
        Key::Named(NamedKey::Tab) => {
            complete_host_command_palette_selection(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
            None
        }
        Key::Named(NamedKey::Backspace) => {
            update_command_palette_query(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
                remove_last_grapheme,
            );
            None
        }
        Key::Named(NamedKey::Enter) if visible_command_palette_selection(host) => {
            accept_command_palette_selection(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            )
        }
        Key::Named(NamedKey::Space)
            if !modifiers.control_key() && !modifiers.alt_key() && !modifiers.super_key() =>
        {
            update_command_palette_query(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
                |query| {
                    query.push(' ');
                },
            );
            None
        }
        Key::Character(text)
            if !modifiers.control_key() && !modifiers.alt_key() && !modifiers.super_key() =>
        {
            update_command_palette_query(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
                |query| {
                    query.push_str(text);
                },
            );
            None
        }
        _ => None,
    };

    if let Some(invocation) = action {
        dispatch_action(host, invocation, tab_id);
    }
    true
}

fn visible_command_palette_selection(host: &WindowHost) -> bool {
    let state = host.render.input_state.lock();
    let (width, height) = host.metrics.window_size;
    state.command_palette.as_ref().is_some_and(|palette| {
        renderer41::overlay::command_palette_can_accept(
            &palette.render_view(),
            (state.cell_width as f32, state.cell_height as f32),
            (width as f32, height as f32),
            renderer41::layout::tab_bar_height(state.cell_height) as f32,
        )
    })
}

pub(crate) fn write_host_bytes(
    target: &mut InputEndpoint,
    host_bytes: Vec<u8>,
    reset_viewport: bool,
) -> bool {
    if host_bytes.is_empty() {
        return true;
    }
    if target.writer.write(&host_bytes).is_err() {
        return false;
    }
    if reset_viewport {
        let mut terminal = target.terminal.lock();
        reset_viewport_and_invalidate(&mut terminal);
        unpark_thread_if_started(&target.terminal_thread);
    }
    true
}

pub(crate) fn emit_host_input(
    target: &mut InputEndpoint,
    input: HostInput<'_>,
    reset_viewport: bool,
) -> bool {
    let effects = {
        let mut terminal = target.terminal.lock();
        apply_host_input(&mut terminal, input)
    };
    unpark_thread_if_started(&target.terminal_thread);
    if matches!(input, HostInput::FocusChanged { .. }) {
        return target.writer.write_reply(&effects.host_bytes).is_ok();
    }
    if !effects.host_bytes.is_empty() {
        super::shell_editing::invalidate_shell_submission(target);
        super::suspend_shell_editing(target);
    }
    write_host_bytes(target, effects.host_bytes, reset_viewport)
}

pub(crate) fn apply_terminal_effects(
    host: &mut WindowHost,
    tab_id: TabId,
    effects: TerminalEffects,
) {
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let TerminalEffects {
        host_bytes,
        clipboard_replies,
        input_context_changed: _,
        resize_request,
        text_area_changed: _,
        bell,
        clipboard_requests,
        kitty_file_requests,
        iterm_downloads,
        dropped_iterm_downloads,
    } = effects;
    let _ = target.writer.write_reply(&host_bytes);
    for reply in clipboard_replies {
        let _ = reply.enqueue(&mut target.writer);
    }
    if let Some((request, key)) = super::shell_editing::confirm_shell_submission(target) {
        enqueue_persistent_command_history(host, request, key);
    }
    if let Some((cols, rows)) = resize_request
        && host.input.active_tab == Some(tab_id)
    {
        request_window_grid_size(host, cols, rows);
    }
    if bell && host.input.active_tab == Some(tab_id) {
        host.render.input_state.lock().pending_bell = Some(tab_id);
        unpark_thread_if_started(&host.render.thread_handle);
    }
    debug_assert!(
        clipboard_requests.is_empty()
            && kitty_file_requests.is_empty()
            && iterm_downloads.is_empty()
            && dropped_iterm_downloads == 0
    );
    let has_cached_editor_view = {
        let state = host.render.input_state.lock();
        state.command_editor_views.contains_key(&tab_id)
    };
    if host.input.active_tab == Some(tab_id) || has_cached_editor_view {
        refresh_command_editor_view_for_tab(host, tab_id);
    }
}

pub(crate) fn receive_permission_requests(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    let pending = std::mem::take(&mut *target.route.pending_permissions.lock());
    let mut dropped = pending.files.dropped_iterm_downloads;
    for request in pending
        .clipboard
        .into_iter()
        .map(|(request, group)| PermissionRequest::Clipboard(request, group))
        .chain(
            pending
                .files
                .kitty_file_requests
                .into_iter()
                .map(|request| PermissionRequest::KittyFile(Box::new(request))),
        )
        .chain(
            pending
                .files
                .iterm_downloads
                .into_iter()
                .map(PermissionRequest::ItermDownload),
        )
    {
        if super::permissions::queue_permission_request(host, tab_id, request) {
            dropped = dropped.saturating_add(1);
        }
    }
    super::permissions::notify_dropped_downloads(host, dropped);
}

pub(crate) fn resolve_permission_request(
    host: &mut WindowHost,
    tab_id: TabId,
    request: PermissionRequest,
    decision: PermissionDecision,
) {
    let requires_live_child = matches!(
        &request,
        PermissionRequest::Clipboard(..) | PermissionRequest::KittyFile(_)
    );
    if !host
        .input
        .endpoints
        .get(&tab_id)
        .is_some_and(|target| !requires_live_child || !target.route.exited.load(Ordering::Acquire))
    {
        return;
    }
    match request {
        PermissionRequest::Clipboard(request, process_group) => {
            resolve_clipboard_request(host, tab_id, request, process_group, decision)
        }
        PermissionRequest::KittyFile(request) => {
            resolve_kitty_file_request(host, tab_id, *request, decision)
        }
        PermissionRequest::ItermDownload(download) if decision == PermissionDecision::Allow => {
            super::downloads::start_save(host, tab_id, download);
        }
        PermissionRequest::ItermDownload(_) => {}
        PermissionRequest::SaveDownloadCopy { path, bytes }
            if decision == PermissionDecision::Allow =>
        {
            super::downloads::save_copy(host, tab_id, path, bytes);
        }
        PermissionRequest::SaveDownloadCopy { .. } => {}
        PermissionRequest::OpenLink(url) if decision == PermissionDecision::Allow => {
            drop(open::that_in_background(&url));
        }
        PermissionRequest::OpenLink(_) => {}
        PermissionRequest::RawPaste {
            requested_at,
            target,
            text,
        } => resolve_raw_paste(host, tab_id, requested_at, target, &text, decision),
    }
}

fn resolve_clipboard_request(
    host: &mut WindowHost,
    tab_id: TabId,
    request: ClipboardRequest,
    process_group: Option<u32>,
    decision: PermissionDecision,
) {
    if decision != PermissionDecision::Allow {
        return;
    }
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if matches!(request, ClipboardRequest::Read { .. })
        && (process_group.is_none() || target.foreground.process_group() != process_group)
    {
        show_toast(host, super::UNVERIFIED_CLIPBOARD_READ);
        return;
    }
    let replies = {
        let mut terminal = target.terminal.lock();
        let proxy = host.render.event_proxy.clone();
        terminal41::io::clipboard::queue_approved_clipboard_request(
            &mut terminal,
            request,
            target.terminal_thread.get().cloned(),
            process_group.map(|group| (target.foreground.clone(), group)),
            move |outcome| proxy.send_tab_event(tab_id, TabMessage::ClipboardWritten(outcome)),
        )
    };
    let replies = match replies {
        Ok(replies) => replies,
        Err(message) => {
            show_toast(host, message);
            return;
        }
    };
    unpark_thread_if_started(&target.terminal_thread);
    for reply in replies {
        let _ = reply.enqueue(&mut target.writer);
    }
}

fn resolve_kitty_file_request(
    host: &mut WindowHost,
    tab_id: TabId,
    request: KittyFileRequest,
    decision: PermissionDecision,
) {
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if decision == PermissionDecision::Allow && request.allowed_by(&target.terminal.lock()) {
        let approved = request.clone();
        let route = Arc::downgrade(&target.route);
        let terminal = Arc::downgrade(&target.terminal);
        let proxy = host.render.event_proxy.clone();
        if queue_kitty_file_job(move || {
            if route
                .upgrade()
                .is_some_and(|route| !route.exited.load(Ordering::Acquire))
            {
                let config = config41::config();
                let permitted = terminal.upgrade().is_some_and(|terminal| {
                    approved.allowed_by(&terminal.lock())
                        && config.feature_permissions.kitty_graphics_files
                            != config41::PermissionPolicy::Deny
                });
                let file = if permitted {
                    approved.prepare_with_limits(config.limits)
                } else {
                    approved.reject()
                };
                proxy.send_tab_event(tab_id, TabMessage::KittyFileReady(Box::new(file)));
            }
        }) {
            return;
        }
        warn!("Kitty image file worker is busy");
    }
    let effects = target.terminal.lock().deny_kitty_file_request(request);
    unpark_thread_if_started(&target.terminal_thread);
    let _ = target.writer.write_reply(&effects.host_bytes);
}

fn queue_kitty_file_job(job: impl FnOnce() + Send + 'static) -> bool {
    type Job = Box<dyn FnOnce() + Send>;
    static SEND: OnceLock<Option<mpsc::SyncSender<Job>>> = OnceLock::new();
    SEND.get_or_init(|| {
        let (sender, receiver) = mpsc::sync_channel::<Job>(1);
        std::thread::Builder::new()
            .name("kitty-file-reader".to_owned())
            .spawn(move || {
                while let Ok(job) = receiver.recv() {
                    job();
                }
            })
            .ok()?;
        Some(sender)
    })
    .as_ref()
    .is_some_and(|sender| sender.try_send(Box::new(job)).is_ok())
}

pub(crate) fn apply_approved_kitty_file(
    host: &mut WindowHost,
    tab_id: TabId,
    file: terminal41::PreparedKittyFile,
) {
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if target.route.exited.load(Ordering::Acquire) {
        return;
    }
    let effects = target.terminal.lock().apply_prepared_kitty_file(file);
    unpark_thread_if_started(&target.terminal_thread);
    let _ = target.writer.write_reply(&effects.host_bytes);
}

pub(crate) fn report_terminal_focus(
    target: &mut InputEndpoint,
    focused: bool,
) {
    emit_host_input(target, HostInput::FocusChanged { focused }, false);
}

fn search_query_key(
    key: &Key,
    modifiers: ModifiersState,
) -> Option<SearchAction<'_>> {
    if modifiers.intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER) {
        return None;
    }
    Some(match key {
        Key::Named(NamedKey::Escape) => SearchAction::Close,
        Key::Named(NamedKey::Backspace) => SearchAction::Backspace,
        Key::Named(NamedKey::Enter) if modifiers.shift_key() => SearchAction::Previous,
        Key::Named(NamedKey::Enter) => SearchAction::Next,
        Key::Named(NamedKey::Space) => SearchAction::Append(" "),
        Key::Character(s) => SearchAction::Append(s),
        _ => return None,
    })
}

pub(super) fn handle_search_key(
    terminal: &mut terminal41::Terminal,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    if !search_active(&terminal.search) {
        return false;
    }
    if let Some(action) = search_query_key(key, modifiers) {
        terminal.update_search(action);
    }
    true
}

pub(super) fn handle_command_editor_input(
    host: &mut WindowHost,
    tab_id: TabId,
    key: &Key,
    modifiers: ModifiersState,
    ime: bool,
    produced_text: Option<&smol_str::SmolStr>,
    can_forward_key: bool,
) -> Result<bool, &'static str> {
    if let Some((request, key)) = host
        .input
        .endpoints
        .get_mut(&tab_id)
        .and_then(super::shell_editing::confirm_shell_submission)
    {
        enqueue_persistent_command_history(host, request, key);
    }
    let config = command_editor_config(&host.render);
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return Ok(false);
    };
    let control_c = plain_control_character_key(key, modifiers, "c");
    if control_c
        && (target.terminal.lock().has_selection()
            || target
                .route
                .captured_selection
                .lock()
                .as_ref()
                .is_some_and(|selection| selection.text().is_some()))
    {
        return Ok(false);
    }
    // Even a key the editor does not recognize could submit to the shell.
    if !is_standalone_modifier(key)
        && let Some(actions) = pending_editor_actions(target)
    {
        actions.push(DeferredEditorAction::Key {
            key: key.clone(),
            produced_text: produced_text.cloned(),
            modifiers,
            ime,
        });
        return Ok(true);
    }
    if !config.enabled {
        return Ok(false);
    }
    let input = match (ime, key, produced_text) {
        (true, Key::Character(text), _) => Some(EditorInput::Insert(text.to_string())),
        (_, _, Some(text)) if !config.vim_mode => Some(EditorInput::Insert(text.to_string())),
        (_, _, Some(text)) if target.command_editor.is_vim_insert_mode() => {
            Some(EditorInput::Vim(commands41::VimKey::Text(text.to_string())))
        }
        _ => command_editor_input(key, modifiers, config.vim_mode),
    };
    let Some(input) = input else { return Ok(false) };
    super::adopt_shell_input(target);
    if !super::shell_editing_active(target) {
        return Ok(false);
    }
    let history_arrow = matches!(
        input,
        EditorInput::HistoryPrevious
            | EditorInput::HistoryNext
            | EditorInput::Vim(commands41::VimKey::ArrowUp | commands41::VimKey::ArrowDown)
    );
    let multiline_arrow = history_arrow && super::shell_editing::has_multiline_draft(target);
    let command_words = super::editor_command_words(host, tab_id, &config);
    let (context, prompt) = {
        let terminal = host.input.endpoints[&tab_id].terminal.lock();
        let Some(context) = command_editor_input_context(&terminal) else {
            return if multiline_arrow {
                Err("The shell prompt is not ready for Up/Down movement")
            } else {
                Ok(false)
            };
        };
        (context, terminal.shell_prompt_id())
    };
    let history_cwd = context.current_dir.clone();
    let history_entries =
        command_editor_history_entries(host, tab_id, &config, history_cwd.as_deref());
    if matches!(key, Key::Named(NamedKey::Tab)) {
        host.command
            .path_completions
            .retry_exhausted_request(tab_id);
    }
    let mut write_error = None;
    let (handled, view) = {
        let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
            return Ok(false);
        };
        let settings = command_editor_settings(
            &config,
            target.hooked_shell,
            context,
            super::session_completion_home(target),
            command_words,
            history_entries,
            host.command.path_completions.source(tab_id),
        );
        let editor_was_empty = target.command_editor.is_empty();
        let outcome = if matches!(
            input,
            EditorInput::Enter | EditorInput::Vim(commands41::VimKey::Enter)
        ) {
            EditOutcome::Submitted(target.command_editor.take_submission())
        } else {
            apply_input(&mut target.command_editor, input.clone(), &settings)
        };
        match outcome {
            EditOutcome::Submitted(command) => {
                if super::shell_editing::submit_shell_input(target, prompt, command, &config) {
                    (true, None)
                } else {
                    write_error = Some("Could not submit: terminal input is full or closed");
                    super::restore_shell_editor(target);
                    let view =
                        command_editor_view(&mut target.command_editor, &settings, config.vim_mode);
                    (true, view)
                }
            }
            EditOutcome::NoCompletion => (false, None),
            EditOutcome::Updated | EditOutcome::CompletionPending => {
                let view =
                    command_editor_view(&mut target.command_editor, &settings, config.vim_mode);
                (true, view)
            }
            EditOutcome::Canceled => {
                if control_c {
                    super::shell_editing::invalidate_shell_submission(target);
                    let result = target.writer.write_interrupt(b"\x03", 0);
                    discard_unforwarded_input((&mut host.keyboard, &mut host.mouse), tab_id);
                    if result.is_ok() {
                        super::shell_editing::interrupt_shell_editor_at(target, prompt);
                        unpark_thread_if_started(&target.terminal_thread);
                        (true, None)
                    } else {
                        write_error = Some("Could not cancel: terminal input is full or closed");
                        super::restore_shell_editor(target);
                        let view = command_editor_view(
                            &mut target.command_editor,
                            &settings,
                            config.vim_mode,
                        );
                        (true, view)
                    }
                } else {
                    let view =
                        command_editor_view(&mut target.command_editor, &settings, config.vim_mode);
                    (true, view)
                }
            }
            EditOutcome::Ignored => {
                if control_c
                    && editor_was_empty
                    && super::shell_editing::owns_empty_fish_prompt(target, prompt)
                    && !target.writer.has_pending_paste()
                {
                    return Ok(true);
                }
                if ignored_command_editor_input_falls_through(
                    &input,
                    key,
                    modifiers,
                    editor_was_empty,
                ) || (can_forward_key
                    && editor_was_empty
                    && (target.hooked_shell == Some(hooks41::Shell::PowerShell)
                        || target.terminal.lock().shell_prompt_history_file()
                            == Some(&terminal41::ShellHistoryFile::Disabled))
                    && modifiers.is_empty()
                    && matches!(key, Key::Named(NamedKey::ArrowUp))
                    && history_arrow)
                {
                    (false, None)
                } else {
                    let view =
                        command_editor_view(&mut target.command_editor, &settings, config.vim_mode);
                    (true, view)
                }
            }
        }
    };
    if handled {
        reset_tab_viewport_and_invalidate(&host.input.endpoints, tab_id);
        clear_terminal_selection_for_tab(host, tab_id);
        let allow_handoff =
            !multiline_arrow && can_forward_key && shell_handoff_key(key, modifiers);
        let policy = match input {
            EditorInput::Vim(commands41::VimKey::Escape) => {
                super::shell_editing::ShellEditPolicy::KeepVimMode
            }
            EditorInput::Cancel if !control_c => super::shell_editing::ShellEditPolicy::ClearDraft,
            _ if history_arrow => {
                super::shell_editing::ShellEditPolicy::HistoryArrow { allow_handoff }
            }
            _ if allow_handoff => super::shell_editing::ShellEditPolicy::Handoff,
            _ => super::shell_editing::ShellEditPolicy::Local,
        };
        let has_edit = view.is_some();
        if !set_command_editor_view(host, tab_id, view, policy)? && has_edit && allow_handoff {
            return Ok(false);
        }
    }
    write_error.map_or(Ok(handled), Err)
}

fn shell_handoff_key(
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    // Recognize keys a shell can interpret in its own insertion keymap.
    // In particular, a term41 Vim command like `x` must not become shell text.
    matches!(
        command_editor_input(key, modifiers, false),
        Some(
            EditorInput::Backspace
                | EditorInput::Delete
                | EditorInput::MoveLeft
                | EditorInput::MoveRight
                | EditorInput::MoveHome
                | EditorInput::MoveEnd
                | EditorInput::MoveLineStart
                | EditorInput::MoveLineEnd
                | EditorInput::MoveWordLeft
                | EditorInput::MoveWordRight
                | EditorInput::DeleteWordLeft
                | EditorInput::DeleteWordRight
                | EditorInput::KillToStart
                | EditorInput::KillToEnd
                | EditorInput::Yank
                | EditorInput::HistoryPrevious
                | EditorInput::HistoryNext
                | EditorInput::Complete
        )
    )
}

pub(crate) fn handle_key_event(
    host: &mut WindowHost,
    event: KeyEvent,
) {
    let key_without_modifiers = event.key_without_modifiers();
    handle_platform_key_press(
        host,
        event.logical_key.clone(),
        event.location,
        event.physical_key,
        event.repeat,
        key_without_modifiers,
        event.text.as_deref(),
        event.text_with_all_modifiers(),
    );
}

fn handle_platform_key_press(
    host: &mut WindowHost,
    key: Key,
    location: KeyLocation,
    physical: PhysicalKey,
    repeat: bool,
    key_without_modifiers: Key,
    text: Option<&str>,
    modified_text: Option<&str>,
) {
    if !matches!(
        key,
        Key::Character(_) | Key::Named(_) | Key::Unidentified(_)
    ) {
        return;
    }
    if cfg!(target_os = "linux")
        && key == Key::Named(NamedKey::Space)
        && text.is_none()
        && modified_text.is_none()
    {
        return;
    }
    let text = if host
        .keyboard
        .modifiers
        .intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER)
    {
        modified_text
    } else {
        text.or(modified_text)
    }
    .map(smol_str::SmolStr::new);
    handle_key_press(
        host,
        key,
        location,
        physical,
        repeat,
        key_without_modifiers,
        text,
    );
}

fn lookup_binding(
    host: &WindowHost,
    key: &Key,
    key_without_modifiers: &Key,
    latin_key: Option<&Key>,
    modifiers: ModifiersState,
) -> Option<Action> {
    let bindings = keybindings(&host.render);
    bindings.lookup(key, modifiers).or_else(|| {
        #[cfg(not(target_os = "macos"))]
        let _ = key_without_modifiers;
        #[cfg(target_os = "macos")]
        if modifiers.alt_key() {
            return bindings.lookup(key_without_modifiers, modifiers);
        }
        if modifiers.intersects(ModifiersState::CONTROL | ModifiersState::SUPER)
            && !modifiers.alt_key()
        {
            return bindings.lookup(latin_key?, modifiers);
        }
        None
    })
}

pub(super) fn is_new_tab_shortcut(
    host: &WindowHost,
    event: &KeyEvent,
    modifiers: ModifiersState,
) -> bool {
    if event.state != ElementState::Pressed || event.repeat {
        return false;
    }
    let latin_key = latin_shortcut_letter(&event.logical_key, event.physical_key)
        .map(|ch| Key::Character(ch.to_string().into()));
    lookup_binding(
        host,
        &event.logical_key,
        &event.key_without_modifiers(),
        latin_key.as_ref(),
        modifiers,
    ) == Some(Action::NewTab)
}

fn is_standalone_modifier(key: &Key) -> bool {
    matches!(
        key,
        Key::Named(
            NamedKey::Alt
                | NamedKey::AltGraph
                | NamedKey::Control
                | NamedKey::Hyper
                | NamedKey::Meta
                | NamedKey::Shift
                | NamedKey::Super
        )
    )
}

pub(super) fn handle_key_press(
    host: &mut WindowHost,
    key: Key,
    location: KeyLocation,
    physical: PhysicalKey,
    repeat: bool,
    key_without_modifiers: Key,
    text_with_all_modifiers: Option<smol_str::SmolStr>,
) {
    let fresh_non_modifier = !repeat && !is_standalone_modifier(&key);
    let rejected_paste_submit = if fresh_non_modifier {
        host.keyboard.rejected_paste_submit.take()
    } else {
        None
    };
    let modal = super::modal_input_owner(host);
    if modal.is_none() {
        let (tab_menu, gutter_menu) = {
            let state = host.render.input_state.lock();
            (
                state.tab_context_menu.is_some(),
                state.gutter_popup.is_some(),
            )
        };
        if tab_menu || gutter_menu {
            if fresh_non_modifier {
                note_input_after_paste(host);
            }
            host.keyboard.local_keys.remove(&physical);
            if !repeat && key == Key::Named(NamedKey::Escape) {
                if tab_menu {
                    super::update_tab_context_menu(&host.render, None);
                } else {
                    super::close_gutter_popup(&host.render, &mut host.input);
                }
                notify_interaction_changed(
                    &host.input,
                    &mut host.render,
                    &host.startup,
                    host.window.as_ref(),
                );
            }
            return;
        }
    }
    let find_tab = host.input.active_tab.filter(|id| {
        modal.is_none()
            && host
                .input
                .endpoints
                .get(id)
                .is_some_and(|endpoint| search_active(&endpoint.terminal.lock().search))
    });
    let owner = modal
        .map(super::LocalKeyOwner::Modal)
        .or_else(|| find_tab.map(super::LocalKeyOwner::Find))
        .or_else(|| {
            let tab = host.input.active_tab?;
            let editor_enabled = host.render.input_state.lock().command_editor_config.enabled;
            let endpoint = host.input.endpoints.get_mut(&tab)?;
            if editor_enabled {
                super::adopt_shell_input(endpoint);
                if pending_editor_actions(endpoint).is_some()
                    || (super::shell_editing_active(endpoint)
                        && command_editor_input_context(&endpoint.terminal.lock()).is_some())
                {
                    return Some(super::LocalKeyOwner::Editor(tab));
                }
            }
            Some(super::LocalKeyOwner::Terminal(tab))
        });
    let modifiers = host.keyboard.modifiers;
    let kitty_modifiers = kitty_event_modifiers(&key, &host.keyboard);
    let native_text = native_option_text(
        &key,
        &key_without_modifiers,
        text_with_all_modifiers.as_deref(),
        kitty_modifiers,
    );
    let text_modifiers = if native_text.is_some() {
        modifiers - ModifiersState::ALT
    } else {
        modifiers
    };
    let latin_key =
        latin_shortcut_letter(&key, physical).map(|ch| Key::Character(ch.to_string().into()));
    let binding = lookup_binding(
        host,
        &key,
        &key_without_modifiers,
        latin_key.as_ref(),
        modifiers,
    );
    let editor = matches!(owner, Some(super::LocalKeyOwner::Editor(_)));
    let command_tab = match owner {
        Some(super::LocalKeyOwner::Editor(tab) | super::LocalKeyOwner::Terminal(tab)) => Some(tab),
        _ => None,
    };
    let submit = is_paste_submit_key(&key, physical, modifiers, editor);
    if fresh_non_modifier && (submit || command_tab.is_none() || binding.is_some()) {
        note_input_after_paste(host);
    }
    if binding.is_none()
        && submit
        && let Some((tab_id, deadline)) = rejected_paste_submit
        && command_tab == Some(tab_id)
        && Instant::now() < deadline
    {
        host.keyboard.local_keys.remove(&physical);
        show_toast(
            host,
            "Clipboard paste failed; submission canceled. Press Enter again to submit.",
        );
        return;
    }
    if repeat {
        if let Some(forwarded) = host.keyboard.forwarded_keys.get(&physical) {
            if owner == Some(super::LocalKeyOwner::Terminal(forwarded.tab_id)) {
                forward_recorded_repeat(host, physical, &key, text_with_all_modifiers.as_deref());
            }
            return;
        }
        let press_owner = host.keyboard.local_keys.get(&physical).copied();
        let owns_navigation = modal.is_none()
            && binding.is_some_and(|action| {
                press_owner == Some(super::LocalKeyOwner::TabNavigation(action))
            });
        if owner.is_none()
            || (modal == Some(super::ModalInput::HistoryDeletion)
                && key == Key::Named(NamedKey::Enter))
            || (press_owner != owner && !owns_navigation)
            || (matches!(
                owner,
                Some(super::LocalKeyOwner::Editor(_) | super::LocalKeyOwner::Terminal(_))
            ) && (matches!(key, Key::Named(NamedKey::Enter | NamedKey::Escape))
                || plain_control_character_key(&key, modifiers, "m")))
            || matches!(
                modal,
                Some(
                    super::ModalInput::Permission
                        | super::ModalInput::Confirmation
                        | super::ModalInput::Recording
                )
            )
        {
            return;
        }
    } else if let Some(owner) = owner {
        host.keyboard.local_keys.insert(physical, owner);
    } else {
        host.keyboard.local_keys.remove(&physical);
    }
    let local_key = if modifiers.control_key() && !modifiers.alt_key() {
        latin_key.as_ref().unwrap_or(&key)
    } else {
        &key
    };
    // Find owns query editing and navigation keys. Other configured
    // shortcuts belong to the app, and unbound keys never reach the PTY.
    let active_tab_id = if binding.is_some()
        && modal.is_none()
        && (find_tab.is_none()
            || binding == Some(Action::Paste)
            || search_query_key(local_key, modifiers).is_none())
    {
        host.input.active_tab
    } else {
        route_local_input(
            host,
            local_key,
            if text_modifiers == modifiers {
                InputSource::Keyboard
            } else {
                InputSource::NativeOption
            },
            text_with_all_modifiers.as_ref(),
        )
    };
    let Some(active_tab_id) = active_tab_id else {
        return;
    };
    if let Some(action) = binding {
        if repeat && !action.repeats_on_hold() {
            return;
        }
        if matches!(action, Action::NextTab | Action::PrevTab) {
            host.keyboard
                .local_keys
                .insert(physical, super::LocalKeyOwner::TabNavigation(action));
        }
        dispatch_action(
            host,
            CommandPaletteInvocation {
                action,
                argument: None,
            },
            active_tab_id,
        );
        return;
    }

    // Let local handlers process their repeats, but do not send an orphan
    // terminal repeat when no forwarded press owns the physical key.
    if repeat {
        return;
    }

    forward_key_press(
        host,
        active_tab_id,
        KittyInput {
            key: &key,
            key_without_modifiers: &key_without_modifiers,
            text: text_with_all_modifiers.as_deref(),
            location,
            physical,
            modifiers: kitty_modifiers,
            lock_keys: host.keyboard.lock_keys,
            event_type: KittyKeyEventType::Press,
        },
        native_text,
        text_modifiers,
        plain_control_character_key(local_key, modifiers, "c"),
    );
}

pub(crate) fn handle_modifiers_changed(
    host: &mut WindowHost,
    mods: ModifiersState,
) {
    let new_press_tab = match active_ime_owner(host) {
        super::ImeOwner::Tab(tab, super::LocalKeyOwner::Terminal(_))
            if host.input.new_tab_input.is_none() =>
        {
            Some(tab)
        }
        _ => None,
    };
    let (input, keyboard) = (&mut host.input, &mut host.keyboard);
    let old = keyboard.modifiers;
    keyboard.modifiers = mods;

    for ((key, flag), owner) in DEC_MODIFIERS
        .into_iter()
        .zip(&mut keyboard.dec_modifier_owners)
    {
        if old.contains(flag) == mods.contains(flag) {
            continue;
        }
        let pressed = mods.contains(flag);
        if pressed {
            if let Some(tab_id) = new_press_tab
                && let Some(target) = input.endpoints.get_mut(&tab_id)
            {
                *owner = send_dec_modifier_press(target, tab_id, key);
            }
        } else if let Some(press) = owner.take() {
            send_dec_modifier_release(input, press);
        }
    }
}

const DEC_MODIFIERS: [(terminal41::DecModifierKey, ModifiersState); 3] = [
    (terminal41::DecModifierKey::LeftShift, ModifiersState::SHIFT),
    (terminal41::DecModifierKey::Ctrl, ModifiersState::CONTROL),
    (
        terminal41::DecModifierKey::LeftAltFunction,
        ModifiersState::ALT,
    ),
];

fn send_dec_modifier_press(
    target: &mut InputEndpoint,
    tab_id: TabId,
    key: terminal41::DecModifierKey,
) -> Option<super::ModifierPress> {
    let (bytes, release_bytes) = {
        let terminal = target.terminal.lock();
        (
            terminal.dec_modifier_key_report(key, true)?,
            terminal.dec_modifier_key_report(key, false)?,
        )
    };
    let release = target.writer.reserve_write(release_bytes.len()).ok()?;
    let delivery = target.writer.write_tracked(&bytes).ok()?;
    Some(super::ModifierPress {
        tab_id,
        delivery,
        release_bytes,
        release,
    })
}

fn send_dec_modifier_release(
    input: &mut InputRuntime,
    press: super::ModifierPress,
) {
    if let Some(target) = input.endpoints.get_mut(&press.tab_id) {
        let _ = target.writer.write_reserved_followup(
            &press.delivery,
            press.release,
            &press.release_bytes,
        );
    }
}

pub(crate) fn release_tab_keys(
    host: &mut WindowHost,
    tab: TabId,
) {
    let keys: Vec<_> = host
        .keyboard
        .forwarded_keys
        .iter()
        .filter_map(|(&physical, forwarded)| {
            (forwarded.tab_id == tab
                && matches!(forwarded.encoding, ForwardedKeyEncoding::Terminal { .. }))
            .then_some(physical)
        })
        .collect();
    for physical in keys {
        handle_key_release(host, physical);
    }
    host.keyboard
        .forwarded_keys
        .retain(|_, forwarded| forwarded.tab_id != tab);
    for owner in &mut host.keyboard.dec_modifier_owners {
        if owner.as_ref().is_some_and(|press| press.tab_id == tab) {
            send_dec_modifier_release(&mut host.input, owner.take().unwrap());
        }
    }
}

pub(crate) fn sync_modifier_key_from_keyboard_event(
    keyboard: &mut KeyboardRuntime,
    physical: PhysicalKey,
    logical: &Key,
    state: ElementState,
) {
    let pressed = state == ElementState::Pressed;
    match physical {
        PhysicalKey::Code(KeyCode::ShiftLeft) => keyboard.physical_modifiers.shift_left = pressed,
        PhysicalKey::Code(KeyCode::ShiftRight) => keyboard.physical_modifiers.shift_right = pressed,
        PhysicalKey::Code(KeyCode::ControlLeft) => {
            keyboard.physical_modifiers.control_left = pressed;
        }
        PhysicalKey::Code(KeyCode::ControlRight) => {
            keyboard.physical_modifiers.control_right = pressed;
        }
        PhysicalKey::Code(KeyCode::AltLeft) => keyboard.physical_modifiers.alt_left = pressed,
        PhysicalKey::Code(KeyCode::AltRight) => {
            // Winit filters synthetic Alt and Ctrl when the Windows layout
            // treats right Alt as AltGraph. Keep that distinction here too.
            keyboard.physical_modifiers.alt_right =
                pressed && *logical != Key::Named(NamedKey::AltGraph);
        }
        PhysicalKey::Code(KeyCode::SuperLeft) => keyboard.physical_modifiers.super_left = pressed,
        PhysicalKey::Code(KeyCode::SuperRight) => {
            keyboard.physical_modifiers.super_right = pressed;
        }
        _ => {}
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InputSource {
    Keyboard,
    NativeOption,
    Ime,
}

impl InputSource {
    fn modifiers(
        self,
        keyboard: &KeyboardRuntime,
    ) -> ModifiersState {
        match self {
            Self::Keyboard => keyboard.modifiers,
            Self::NativeOption => keyboard.modifiers - ModifiersState::ALT,
            Self::Ime => ModifiersState::empty(),
        }
    }
}

pub(super) fn route_local_input(
    host: &mut WindowHost,
    key: &Key,
    source: InputSource,
    produced_text: Option<&smol_str::SmolStr>,
) -> Option<TabId> {
    use super::ModalInput;
    let modifiers = source.modifiers(&host.keyboard);
    let owner = super::modal_input_owner(host);
    if source != InputSource::Ime
        && host.keyboard.ime_preedit_active
        && host.keyboard.ime_owner == Some(active_ime_owner(host))
        && matches!(key, Key::Character(_))
        && !matches!(
            owner,
            Some(ModalInput::Permission | ModalInput::Confirmation)
        )
    {
        return None;
    }
    let produced_text = produced_text.filter(|text| {
        matches!(key, Key::Character(_) | Key::Named(NamedKey::Space))
            && !modifiers
                .intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER)
            && !text.is_empty()
            && !text.chars().any(char::is_control)
    });
    let produced_key = produced_text.map(|text| Key::Character(text.as_str().into()));
    let field_key = produced_key.as_ref().unwrap_or(key);
    if let Some(owner) = owner {
        match owner {
            ModalInput::Permission if source != InputSource::Ime => {
                handle_permission_modal_key(host, key);
            }
            ModalInput::Confirmation if source != InputSource::Ime => {
                handle_history_confirmation_key(host, key);
            }
            ModalInput::WindowPicker => {
                super::handle_window_picker_key(host, key);
            }
            ModalInput::CommandPalette => {
                if let Some(tab_id) = host.input.active_tab {
                    handle_command_palette_key(host, tab_id, field_key, modifiers);
                }
            }
            ModalInput::HistoryDeletion => {
                handle_history_deletion_key(host, field_key, modifiers);
            }
            ModalInput::Recording if source != InputSource::Ime => {
                handle_recording_popup_key(host, key);
            }
            _ => {}
        }
        return None;
    }
    {
        let state = host.render.input_state.lock();
        if state.tab_context_menu.is_some() || state.gutter_popup.is_some() {
            return None;
        }
    }
    let tab_id = host.input.active_tab?;

    let target = host.input.endpoints.get_mut(&tab_id)?;
    let search_action = search_query_key(field_key, modifiers);
    let closes_search = matches!(search_action, Some(SearchAction::Close));
    let find_open = search_active(&target.terminal.lock().search);
    if find_open
        && search_action.is_some()
        && queue_search_key_during_paste(target, field_key, modifiers, closes_search)
    {
        return None;
    }
    let search_handled = handle_search_key(&mut target.terminal.lock(), field_key, modifiers);
    if search_handled {
        if closes_search {
            host.keyboard
                .local_keys
                .retain(|_, owner| *owner != super::LocalKeyOwner::Find(tab_id));
        }
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
        return None;
    }
    if plain_control_character_key(key, modifiers, "c")
        && cancel_paste_for_interrupt(target, (&mut host.keyboard, &mut host.mouse), tab_id)
    {
        super::permissions::discard_stale_raw_paste_permissions(host);
    }
    match handle_command_editor_input(
        host,
        tab_id,
        key,
        modifiers,
        source == InputSource::Ime,
        produced_text,
        source != InputSource::Ime,
    ) {
        Ok(handled) => (!handled).then_some(tab_id),
        Err(error) => {
            show_toast(host, error);
            None
        }
    }
}

pub(crate) fn active_ime_owner(host: &WindowHost) -> super::ImeOwner {
    use super::ImeOwner;
    use super::LocalKeyOwner;
    let Some(tab) = host.input.active_tab else {
        return if host.input.new_tab_input.is_some() {
            ImeOwner::PendingTab
        } else {
            ImeOwner::Canceled
        };
    };
    let owner = if let Some(modal) = super::modal_input_owner(host) {
        LocalKeyOwner::Modal(modal)
    } else if let Some(endpoint) = host.input.endpoints.get(&tab) {
        let editor_enabled = host.render.input_state.lock().command_editor_config.enabled;
        let terminal = endpoint.terminal.lock();
        if search_active(&terminal.search) {
            LocalKeyOwner::Find(tab)
        } else if editor_enabled
            && super::shell_editing_active(endpoint)
            && command_editor_input_context(&terminal).is_some()
        {
            LocalKeyOwner::Editor(tab)
        } else {
            LocalKeyOwner::Terminal(tab)
        }
    } else {
        return ImeOwner::Canceled;
    };
    ImeOwner::Tab(tab, owner)
}

fn remove_last_grapheme(query: &mut String) {
    if let Some((start, _)) = query.grapheme_indices(true).next_back() {
        query.truncate(start);
    }
}

pub(crate) fn handle_ime_commit(
    host: &mut WindowHost,
    text: &str,
) {
    if text.is_empty() {
        return;
    }
    host.keyboard.rejected_paste_submit = None;
    let key = Key::Character(text.into());
    let Some(tab_id) = route_local_input(host, &key, InputSource::Ime, None) else {
        return;
    };
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let (flags, c1_mode) = {
        let terminal = target.terminal.lock();
        (terminal.kitty_keyboard.current(), terminal.modes.c1_mode)
    };
    let reports_ime_text = flags.contains(
        terminal41::KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            | terminal41::KittyFlags::REPORT_ASSOCIATED_TEXT,
    );
    let bytes = if reports_ime_text {
        kitty_encode_ime_commit(text, c1_mode)
    } else {
        text.as_bytes().to_vec()
    };
    super::shell_editing::invalidate_shell_submission_for_input(target, &bytes);
    if let Err(error) = target.writer.write(&bytes) {
        show_pty_input_error(host, error);
        return;
    }
    super::handoff_shell_input(target, &bytes);
    reset_viewport_and_invalidate(&mut target.terminal.lock());
    unpark_thread_if_started(&target.terminal_thread);
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[cfg(unix)]
    use clip41::ClipboardKind;
    use terminal41::test_support::TestTerm;

    use super::super::WindowMessage;
    #[cfg(unix)]
    use super::super::paste::request_editor_paste;
    use super::super::send;
    #[cfg(unix)]
    use super::super::tests::paste_test_key;
    #[cfg(unix)]
    use super::super::tests::press_ctrl_c;
    use super::*;
    use crate::renderer::RenderEvent;

    #[test]
    fn long_link_permission_routes_paging_and_requires_a_fresh_explicit_choice() {
        use renderer41::PermissionChoice;
        use winit::event::WindowEvent;

        let (mut host, _) = super::super::tests::headless_host();
        let tab = TabId(1);
        host.input.active_tab = Some(tab);
        host.handle_window_event(WindowEvent::Focused(true), false);
        host.metrics.window_size = (640, 360);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 1;
        }
        let url = format!("https://example.test/{}?tail=END", "a".repeat(4030));
        super::super::request_permission(&mut host, tab, PermissionRequest::OpenLink(url));
        let view = |host: &WindowHost| {
            let state = host.render.input_state.lock();
            let geometry =
                super::super::interaction::consent_geometry(&state, host.metrics.window_size);
            (state.permission_modal.clone().unwrap(), geometry)
        };
        let page = |host: &WindowHost| {
            let (modal, geometry) = view(host);
            modal.layout(geometry).page.unwrap()
        };
        let key = |host: &mut WindowHost, key: Key, code, repeat| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(code),
                repeat,
                key,
                None,
            );
        };
        let release =
            |host: &mut WindowHost, code| handle_key_release(host, PhysicalKey::Code(code));
        let next = |host: &mut WindowHost, repeat| {
            key(
                host,
                Key::Named(NamedKey::PageDown),
                KeyCode::PageDown,
                repeat,
            )
        };
        let allow = |host: &mut WindowHost, repeat| {
            key(host, Key::Character("y".into()), KeyCode::KeyY, repeat)
        };
        let acknowledge = |host: &WindowHost, age| {
            let (modal, geometry) = view(host);
            modal.acknowledge_if_readable(geometry, Instant::now() - age);
        };
        let mouse = |host: &mut WindowHost, choice, pressed| {
            let (modal, geometry) = view(host);
            let button = modal
                .layout(geometry)
                .buttons
                .into_iter()
                .find(|b| b.choice == choice)
                .unwrap();
            let (x, y, w, h) = button.rect;
            super::super::handle_cursor_moved(
                host,
                f64::from(x + w * 0.5),
                f64::from(y + h * 0.5),
                false,
            );
            super::super::handle_mouse_input(host, pressed, winit::event::MouseButton::Left, false);
        };
        let (_, total) = page(&host);
        assert!(total >= 3);
        allow(&mut host, false);
        release(&mut host, KeyCode::KeyY);
        assert_eq!(page(&host).0, 0);
        next(&mut host, false);
        assert_eq!(page(&host).0, 0);
        acknowledge(&host, Duration::ZERO);
        next(&mut host, true);
        assert_eq!(page(&host).0, 0);
        release(&mut host, KeyCode::PageDown);
        next(&mut host, false);
        release(&mut host, KeyCode::PageDown);
        assert_eq!(page(&host).0, 1);
        for expected in 2..total {
            acknowledge(&host, Duration::ZERO);
            mouse(&mut host, PermissionChoice::Next, false);
            assert_eq!(page(&host).0, expected - 1);
            mouse(&mut host, PermissionChoice::Next, true);
            mouse(&mut host, PermissionChoice::Next, false);
            assert_eq!(page(&host).0, expected);
        }
        let (modal, geometry) = view(&host);
        assert!(modal.layout(geometry).lines.concat().ends_with("?tail=END"));
        allow(&mut host, false);
        mouse(&mut host, PermissionChoice::Allow, true);
        acknowledge(&host, Duration::from_secs(1));
        mouse(&mut host, PermissionChoice::Allow, false);
        allow(&mut host, true);
        handle_ime_commit(&mut host, "y");
        assert!(host.modals.permission_modal.is_some());
        mouse(&mut host, PermissionChoice::Allow, true);
        host.handle_window_event(WindowEvent::Focused(false), false);
        host.handle_window_event(WindowEvent::Focused(true), false);
        mouse(&mut host, PermissionChoice::Allow, false);
        assert!(host.modals.permission_modal.is_some());
        release(&mut host, KeyCode::KeyY);
        allow(&mut host, false);
        assert!(host.modals.permission_modal.is_none());
    }

    #[cfg(unix)]
    fn exhaust_write_capacity(
        writer: &mut pty_pipe41::PtyWriter
    ) -> Vec<pty_pipe41::WriteReservation> {
        (0..usize::BITS)
            .rev()
            .filter_map(|bit| writer.reserve_write(1 << bit).ok())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn rejected_ime_commit_reports_a_full_queue_without_handing_off_shell_input() {
        use super::super::tests::headless_host;
        use super::super::tests::test_pty;

        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("ime-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=ime-test\x07");
        let id = TabId(1);
        let (mut endpoint, _pty, _reader) = test_pty(id, term.inner, "exec cat");
        super::super::adopt_shell_input(&mut endpoint);
        assert!(super::super::shell_editing_active(&endpoint));
        let reservations = exhaust_write_capacity(&mut endpoint.writer);
        let (mut host, _) = headless_host();
        host.render.input_state.lock().command_editor_config.enabled = false;
        host.input.endpoints.insert(id, endpoint);
        host.input.active_tab = Some(id);

        handle_ime_commit(&mut host, "\u{754c}");
        assert!(super::super::shell_editing_active(
            &host.input.endpoints[&id]
        ));
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "Terminal input was dropped: the queue is full"
        );
        drop(reservations);
    }

    #[cfg(unix)]
    #[test]
    fn history_open_survives_refresh_and_uses_composed_keyboard_text() {
        use super::super::tests::headless_host;
        use crate::app::AppEvent;
        use crate::history_runtime;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let history = history41::open(&path).unwrap();
        for command in ["echo cafe", "echo caf\u{e9}"] {
            history41::store_command(
                &history,
                history_runtime::store_request(
                    command.to_owned(),
                    dir.path().to_owned(),
                    &config41::CommandEditorConfig::default(),
                ),
            )
            .unwrap();
        }
        let (mut host, events) = headless_host();
        *host.command.history_writer.borrow_mut() =
            history_runtime::spawn_history_writer(path, || {});
        let load = |host: &mut WindowHost| {
            let AppEvent::Window(_, message @ WindowMessage::AllHistoryLoaded(..)) =
                events.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!("expected a history lookup response");
            };
            host.handle_message(message).unwrap();
        };
        super::super::history_actions::open_history_deletion(&mut host);
        super::super::history_actions::refresh_history_deletion(&mut host);
        load(&mut host);
        assert!(!history_deletion_is_open(&host.render));
        load(&mut host);
        for (key, composed) in [("c", "caf"), ("e", "\u{e9}")] {
            assert_eq!(
                route_local_input(
                    &mut host,
                    &Key::Character(key.into()),
                    InputSource::Keyboard,
                    Some(&composed.into()),
                ),
                None
            );
        }
        {
            let state = host.render.input_state.lock();
            let view = state.history_deletion.as_ref().unwrap();
            assert_eq!(view.query(), "caf\u{e9}");
            let [index] = view.displayed.as_slice() else {
                panic!("expected one accented match")
            };
            assert_eq!(view.entries[*index].command, "echo caf\u{e9}");
        }
        close_history_deletion(&mut host);
        super::super::history_actions::open_history_deletion(&mut host);
        assert!(handle_history_deletion_key(
            &mut host,
            &Key::Named(NamedKey::Escape),
            ModifiersState::empty()
        ));
        load(&mut host);
        assert!(!history_deletion_is_open(&host.render));
    }

    #[test]
    fn history_deletion_requires_fresh_results_and_separate_consent() {
        use super::super::tests::headless_host;
        use crate::app::AppEvent;
        use crate::history_runtime;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let store = history41::open(&path).unwrap();
        let long_command = format!("cargo test {}\nTAIL", "a".repeat(160));
        for command in [long_command.as_str(), "cargo build"] {
            history41::store_command(
                &store,
                history_runtime::store_request(
                    command.into(),
                    dir.path().to_owned(),
                    &config41::CommandEditorConfig::default(),
                ),
            )
            .unwrap();
        }
        let (mut host, events) = headless_host();
        *host.command.history_writer.borrow_mut() =
            history_runtime::spawn_history_writer(path, || {});
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 1;
            state.history_deletion = Some(super::super::history_deletion_view(
                history41::all_commands(&store).unwrap(),
            ));
        }
        let enter = |host: &mut WindowHost, repeat| {
            let key = Key::Named(NamedKey::Enter);
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::Enter),
                repeat,
                key,
                None,
            );
        };
        let release =
            |host: &mut WindowHost| handle_key_release(host, PhysicalKey::Code(KeyCode::Enter));
        let press = |host: &mut WindowHost| {
            enter(host, false);
            release(host);
        };
        let snapshot = |host: &WindowHost| {
            host.render
                .input_state
                .lock()
                .overlays()
                .history_deletion
                .unwrap()
        };
        let geometry = |host: &WindowHost| {
            super::super::consent_geometry(
                &host.render.input_state.lock(),
                host.metrics.window_size,
            )
        };
        let acknowledge = |host: &WindowHost| {
            snapshot(host).acknowledge_if_reviewable(geometry(host), Instant::now())
        };
        let resize = |host: &mut WindowHost, height| {
            host.handle_resize(winit::dpi::PhysicalSize::new(640, height))
        };

        handle_ime_commit(&mut host, "build");
        resize(&mut host, 72);
        acknowledge(&host);
        press(&mut host);
        press(&mut host);
        assert!(host.modals.confirmation.is_none());
        assert_eq!(history41::all_commands(&store).unwrap().len(), 2);

        resize(&mut host, 104);
        enter(&mut host, false);
        assert!(host.modals.confirmation.is_none());
        acknowledge(&host);
        enter(&mut host, true);
        assert!(host.modals.confirmation.is_none());
        release(&mut host);
        let old_results = snapshot(&host);
        resize(&mut host, 72);
        resize(&mut host, 104);
        old_results.acknowledge_if_reviewable(geometry(&host), Instant::now());
        press(&mut host);
        assert!(host.modals.confirmation.is_none());

        acknowledge(&host);
        let old_filter = snapshot(&host);
        for _ in 0..5 {
            handle_history_deletion_key(
                &mut host,
                &Key::Named(NamedKey::Backspace),
                ModifiersState::empty(),
            );
        }
        handle_ime_commit(&mut host, "test");
        old_filter.acknowledge_if_reviewable(geometry(&host), Instant::now());
        press(&mut host);
        assert!(host.modals.confirmation.is_none());

        assert!(handle_history_deletion_key(
            &mut host,
            &Key::Named(NamedKey::End),
            ModifiersState::empty(),
        ));
        let mut panned = snapshot(&host);
        assert!(!panned.pan_text(geometry(&host), renderer41::HistoryDeletionPan::Columns(1)));
        assert!(panned.pan_text(geometry(&host), renderer41::HistoryDeletionPan::Columns(-1)));
        press(&mut host);
        assert!(host.modals.confirmation.is_none());
        acknowledge(&host);
        enter(&mut host, false);
        assert!(host.modals.confirmation.is_some());
        release(&mut host);
        press(&mut host);
        assert!(host.modals.confirmation.is_some());
        enter(&mut host, false);
        assert!(host.modals.confirmation.is_some());
        {
            let state = host.render.input_state.lock();
            state
                .history_confirmation
                .as_ref()
                .unwrap()
                .acknowledge_if_readable(
                    super::super::consent_geometry(&state, host.metrics.window_size),
                    Instant::now(),
                );
        }
        enter(&mut host, true);
        assert!(host.modals.confirmation.is_some());
        assert_eq!(history41::all_commands(&store).unwrap().len(), 2);
        release(&mut host);
        press(&mut host);
        assert!(host.modals.confirmation.is_none());
        loop {
            match events.recv_timeout(Duration::from_secs(5)).unwrap() {
                AppEvent::HistoryChanged => {}
                AppEvent::Window(_, WindowMessage::HistoryMutationFinished(result)) => {
                    assert!(result.is_ok());
                    break;
                }
                _ => panic!("unexpected event"),
            }
        }
        let entries = history41::all_commands(&store).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "cargo build");
    }

    #[cfg(unix)]
    #[test]
    fn external_history_change_keeps_the_filter_and_pty_input_separate() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;
        use crate::history_runtime;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let external = history41::open(&path).unwrap();
        let store = |command: &str| {
            history41::store_command(
                &external,
                history_runtime::store_request(
                    command.into(),
                    std::path::PathBuf::from("/workspace/project"),
                    &config41::CommandEditorConfig::default(),
                ),
            )
            .unwrap();
        };
        store("cargo build");
        let (mut host, events) = headless_host();
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 1;
        }
        let proxy = host.render.event_proxy.clone();
        *host.command.history_writer.borrow_mut() =
            history_runtime::spawn_history_writer(path, move || proxy.history_changed());
        let id = TabId(1);
        let timeout = std::time::Duration::from_secs(5);
        let (endpoint, _pty, mut reader) = test_pty(
            id,
            TestTerm::new_80x24().inner,
            "stty raw -echo; printf ready; exec cat",
        );
        host.input.endpoints.insert(id, endpoint);
        host.input.active_tab = Some(id);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        handle_ime_commit(&mut host, "unsubmitted draft");
        assert_eq!(
            read_pty_until(&mut reader, b"unsubmitted draft", timeout),
            b"unsubmitted draft"
        );

        let load_history = |host: &mut WindowHost| {
            let AppEvent::Window(_, message @ WindowMessage::AllHistoryLoaded(..)) =
                events.recv_timeout(timeout).unwrap()
            else {
                panic!("expected history rows");
            };
            host.handle_message(message).unwrap();
        };
        super::super::history_actions::open_history_deletion(&mut host);
        load_history(&mut host);
        handle_ime_commit(&mut host, "cargo");
        store("cargo test");
        assert!(matches!(
            events.recv_timeout(timeout).unwrap(),
            AppEvent::HistoryChanged
        ));
        host.invalidate_persistent_history();
        handle_ime_commit(&mut host, " test");
        let press = |host: &mut WindowHost, key: NamedKey, code: KeyCode| {
            let key = Key::Named(key);
            let physical = PhysicalKey::Code(code);
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                false,
                key.clone(),
                None,
            );
            handle_key_release(host, physical);
        };
        press(&mut host, NamedKey::Enter, KeyCode::Enter);
        assert!(host.modals.confirmation.is_none());
        // Opening another modal invalidates initial lookups, but must not
        // cancel reconciliation of a dialog that already has focus.
        host.modals.invalidate_history_lookup();
        load_history(&mut host);
        {
            let state = host.render.input_state.lock();
            let view = state.history_deletion.as_ref().unwrap();
            assert!(view.load == super::super::history_deletion::HistoryDeletionLoad::Ready);
            assert_eq!(view.query(), "cargo test");
            assert_eq!(view.displayed.len(), 1);
            assert_eq!(view.entries[view.displayed[0]].command, "cargo test");
        }
        press(&mut host, NamedKey::Enter, KeyCode::Enter);
        assert!(host.modals.confirmation.is_none());
        let (reviewed, geometry) = {
            let state = host.render.input_state.lock();
            let geometry = super::super::consent_geometry(&state, host.metrics.window_size);
            (state.overlays().history_deletion.unwrap(), geometry)
        };
        reviewed.acknowledge_if_reviewable(geometry, Instant::now());
        press(&mut host, NamedKey::Enter, KeyCode::Enter);
        assert!(host.modals.confirmation.is_some());
        super::super::open_close_window_confirmation(&mut host, vec![id]);
        assert!(host.modals.pending_close_confirmation.is_some());
        store("cargo test --workspace");
        assert!(matches!(
            events.recv_timeout(timeout).unwrap(),
            AppEvent::HistoryChanged
        ));
        host.invalidate_persistent_history();
        assert!(host.modals.confirmation.is_none());
        load_history(&mut host);
        assert_eq!(
            host.render
                .input_state
                .lock()
                .history_deletion
                .as_ref()
                .unwrap()
                .displayed
                .len(),
            2,
        );
        reviewed.acknowledge_if_reviewable(geometry, Instant::now());
        press(&mut host, NamedKey::Enter, KeyCode::Enter);
        assert!(host.modals.confirmation.is_none());
        handle_ime_commit(&mut host, " something that matches nothing");
        press(&mut host, NamedKey::Enter, KeyCode::Enter);
        assert!(host.modals.confirmation.is_none());
        assert!(history_deletion_is_open(&host.render));
        press(&mut host, NamedKey::Escape, KeyCode::Escape);
        assert!(matches!(
            host.modals.confirmation,
            Some(super::super::Confirmation::CloseWindow(_))
        ));
        press(&mut host, NamedKey::Escape, KeyCode::Escape);
        handle_ime_commit(&mut host, "after");
        assert_eq!(read_pty_until(&mut reader, b"after", timeout), b"after");
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_navigation_hands_the_live_line_and_following_keys_to_the_shell() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let timeout = std::time::Duration::from_secs(5);
        for (key, code, modifiers, native_bytes) in [
            (
                Key::Named(NamedKey::ArrowLeft),
                KeyCode::ArrowLeft,
                ModifiersState::empty(),
                b"\x1b[D".as_slice(),
            ),
            (
                Key::Character("b".into()),
                KeyCode::KeyB,
                ModifiersState::ALT,
                b"\x1bb".as_slice(),
            ),
        ] {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("keyboard-test"));
            term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
            let (mut host, _) = headless_host();
            let id = TabId(1);
            let (endpoint, _pty, mut reader) =
                test_pty(id, term.inner, "stty raw -echo; printf ready; exec cat");
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(id, endpoint);
            host.input.active_tab = Some(id);
            host.render.input_state.lock().command_editor_config.enabled = true;

            let press = |host: &mut WindowHost, key: Key, code, text| {
                handle_key_press(
                    host,
                    key.clone(),
                    KeyLocation::Standard,
                    PhysicalKey::Code(code),
                    false,
                    key,
                    text,
                );
            };
            let line = "a\u{301}Z";
            press(
                &mut host,
                Key::Character(line.into()),
                KeyCode::KeyA,
                Some(line.into()),
            );
            assert!(
                host.render
                    .input_state
                    .lock()
                    .command_editor_views
                    .contains_key(&id)
            );

            host.keyboard.modifiers = modifiers;
            press(&mut host, key, code, None);
            assert!(!super::super::shell_editing_active(
                &host.input.endpoints[&id]
            ));
            assert!(
                !host
                    .render
                    .input_state
                    .lock()
                    .command_editor_views
                    .contains_key(&id)
            );

            host.keyboard.modifiers = ModifiersState::empty();
            press(
                &mut host,
                Key::Named(NamedKey::Backspace),
                KeyCode::Backspace,
                None,
            );
            let inserted = format!("\x1b[200~{line}\x1b[201~");
            let expected = [inserted.as_bytes(), native_bytes, b"\x7f"].concat();
            assert_eq!(read_pty_until(&mut reader, b"\x7f", timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_multiline_up_keeps_the_draft_and_does_not_write_native_keys() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let timeout = Duration::from_secs(5);
        let tab = TabId(1);
        for (shell, draft, deferred) in [
            (Some(hooks41::Shell::Bash), "one\ncafe\u{301}", false),
            (Some(hooks41::Shell::Bash), "one\ntwo\tthree", true),
            (Some(hooks41::Shell::Zsh), "one\ntwo", false),
            (None, "one\ntwo", false),
        ] {
            let (mut host, replies) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("keyboard-test"));
            term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
            term.clipboard = clip41::Clipboard::in_memory();
            term.clipboard.set(ClipboardKind::Clipboard, draft);
            let (mut endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            endpoint.hooked_shell = shell;
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            host.render.input_state.lock().command_editor_config.enabled = true;

            if deferred {
                assert!(request_editor_paste(
                    &mut host,
                    tab,
                    ClipboardKind::Clipboard
                ));
            } else {
                handle_ime_commit(&mut host, draft);
            }
            paste_test_key(
                &mut host,
                Key::Named(NamedKey::ArrowUp),
                KeyCode::ArrowUp,
                false,
            );
            if deferred {
                paste_test_key(
                    &mut host,
                    Key::Named(NamedKey::Enter),
                    KeyCode::Enter,
                    false,
                );
                handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
                loop {
                    if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                        replies.recv_timeout(timeout).unwrap()
                    {
                        host.handle_tab_message(id, reply);
                        break;
                    }
                }
            }
            assert!(super::super::shell_editing_active(
                &host.input.endpoints[&tab]
            ));
            {
                let state = host.render.input_state.lock();
                let view = &state.command_editor_views[&tab];
                assert_eq!(view.text, draft);
                assert_eq!(view.cursor, draft.len());
                assert_eq!(
                    state.toast.as_ref().unwrap().text,
                    if deferred {
                        "Up/Down movement is limited for this multiline draft; input unchanged; \
                         queued input canceled"
                    } else {
                        "Up/Down movement is limited for this multiline draft; input unchanged"
                    }
                );
            }
            handle_ime_commit(&mut host, " appended");
            paste_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            let expected = format!("\x1b[200~{draft}\x1b[201~\x1b[200~ appended\x1b[201~\r");
            assert_eq!(
                read_pty_until(&mut reader, b"\r", timeout),
                expected.as_bytes()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn empty_powershell_history_up_is_forwarded_to_the_pty() {
        assert_empty_history_up_is_forwarded_to_the_pty(
            hooks41::Shell::PowerShell,
            b"\x1b]133;A\x07PS> \x1b]133;B;term41=keyboard-test\x07",
        );
    }

    #[cfg(unix)]
    #[test]
    fn empty_zsh_disabled_history_up_is_forwarded_to_the_pty() {
        assert_empty_history_up_is_forwarded_to_the_pty(
            hooks41::Shell::Zsh,
            b"\x1b]133;H;term41=keyboard-test;disabled\x07\
              \x1b]133;A;term41=keyboard-test;zsh=1\x07% \x1b]133;B;term41=keyboard-test\x07",
        );
    }

    #[cfg(unix)]
    fn assert_empty_history_up_is_forwarded_to_the_pty(
        shell: hooks41::Shell,
        prompt: &[u8],
    ) {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let timeout = Duration::from_secs(5);
        let tab = TabId(1);
        for vim_mode in [false, true] {
            let (mut host, _) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("keyboard-test"));
            term.process(prompt);
            let (mut endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            endpoint.hooked_shell = Some(shell);
            super::super::adopt_shell_input(&mut endpoint);
            assert!(super::super::shell_editing_active(&endpoint));
            assert!(endpoint.command_editor.is_empty());
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            {
                let mut state = host.render.input_state.lock();
                state.command_editor_config.enabled = true;
                state.command_editor_config.vim_mode = vim_mode;
                state.command_editor_config.deep_history_integration = false;
            }

            paste_test_key(
                &mut host,
                Key::Named(NamedKey::ArrowUp),
                KeyCode::ArrowUp,
                false,
            );

            assert!(!super::super::shell_editing_active(
                &host.input.endpoints[&tab]
            ));
            assert_eq!(read_pty_until(&mut reader, b"\x1b[A", timeout), b"\x1b[A");
        }
    }

    #[cfg(unix)]
    #[test]
    fn zsh_history_skips_multiline_and_tab_entries_with_bracketed_paste() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let timeout = Duration::from_secs(5);
        let tab = TabId(1);
        let (mut host, _) = headless_host();
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("keyboard-test"));
        term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
        let (mut endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        endpoint.hooked_shell = Some(hooks41::Shell::Zsh);
        for command in ["older", "tab\tentry", "new", "multi\nline"] {
            endpoint.command_editor.record_submission(command, 20);
        }
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        host.render.input_state.lock().command_editor_config.enabled = true;
        let press = |host: &mut WindowHost, key, code| {
            paste_test_key(host, Key::Named(key), code, false);
            handle_key_release(host, PhysicalKey::Code(code));
        };
        handle_ime_commit(&mut host, "draft");
        press(&mut host, NamedKey::ArrowLeft, KeyCode::ArrowLeft);

        for (key, code, text, cursor) in [
            (NamedKey::ArrowUp, KeyCode::ArrowUp, "new", 3),
            (NamedKey::ArrowUp, KeyCode::ArrowUp, "older", 5),
            (NamedKey::ArrowDown, KeyCode::ArrowDown, "new", 3),
            (NamedKey::ArrowDown, KeyCode::ArrowDown, "draft", 4),
        ] {
            press(&mut host, key, code);
            let state = host.render.input_state.lock();
            let view = &state.command_editor_views[&tab];
            assert_eq!((view.text.as_str(), view.cursor), (text, cursor));
            assert!(state.toast.is_none());
        }
        let expected = b"\x1b[200~draft\x1b[201~\x1b[D\x1b[C\x7f\x7f\x7f\x7f\x7f\x1b[200~new\x1b[201~\
                         \x7f\x7f\x7f\x1b[200~older\x1b[201~\x7f\x7f\x7f\x7f\x7f\x1b[200~new\x1b[201~\
                         \x7f\x7f\x7f\x1b[200~draft\x1b[201~\x1b[D";
        assert_eq!(read_pty_until(&mut reader, expected, timeout), expected);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_multiline_up_down_replay_preserves_the_live_buffer_and_exact_cursor() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let timeout = Duration::from_secs(5);
        let tab = TabId(1);
        for application_cursor in [false, true] {
            let (mut host, _) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("keyboard-test"));
            term.process(b"\x1b[?2004h\x1b]133;A;term41=keyboard-test;bash=1;multiline-replay=1\x07$ \x1b]133;B;term41=keyboard-test\x07");
            if application_cursor {
                term.process(b"\x1b[?1h");
            }
            let (mut endpoint, _pty, mut reader) = test_pty(
                tab,
                term.inner,
                "export TERM=xterm-256color LC_ALL=C INPUTRC=/dev/null PS1='test-prompt> '; unset \
                 BASH_ENV ENV HISTFILE PROMPT_COMMAND POSIXLY_CORRECT SHELLOPTS BASHOPTS; exec \
                 bash --noprofile --norc -i",
            );
            endpoint.hooked_shell = Some(hooks41::Shell::Bash);
            let ready = b"test-prompt> ";
            assert!(read_pty_until(&mut reader, ready, timeout).ends_with(ready));
            endpoint
                .writer
                .write(b"bind 'set enable-bracketed-paste on'; history -s 'echo native-history'\r")
                .unwrap();
            assert!(read_pty_until(&mut reader, ready, timeout).ends_with(ready));
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            host.render.input_state.lock().command_editor_config.enabled = true;
            let press = |host: &mut WindowHost, key, code| {
                paste_test_key(host, Key::Named(key), code, false);
                handle_key_release(host, PhysicalKey::Code(code));
            };
            let cursor = |host: &WindowHost| {
                host.render.input_state.lock().command_editor_views[&tab].cursor
            };

            handle_ime_commit(&mut host, "echo first-long\necho second");
            press(&mut host, NamedKey::ArrowUp, KeyCode::ArrowUp);
            assert_eq!(cursor(&host), "echo first-".len());
            handle_ime_commit(&mut host, "up-");
            press(&mut host, NamedKey::ArrowDown, KeyCode::ArrowDown);
            assert_eq!(cursor(&host), "echo first-up-long\necho second".len());
            handle_ime_commit(&mut host, "-down");
            assert_eq!(
                host.render.input_state.lock().command_editor_views[&tab].text,
                "echo first-up-long\necho second-down"
            );
            press(&mut host, NamedKey::Enter, KeyCode::Enter);

            let output = read_pty_until(&mut reader, ready, timeout);
            assert!(output.ends_with(ready), "{output:?}");
            assert!(
                output
                    .windows(b"first-up-long\r\nsecond-down\r\n".len())
                    .any(|part| { part == b"first-up-long\r\nsecond-down\r\n" }),
                "{output:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_multiline_history_replay_preserves_position_without_submitting() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::reserve_remaining_input;
        use super::super::tests::test_pty;

        let timeout = Duration::from_secs(5);
        let tab = TabId(1);
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("executed");
        let hooks = hooks41::install_shell_hooks_with_environment(
            hooks41::ShellDetection::Supported {
                shell: hooks41::Shell::Bash,
                path: "bash".into(),
            },
            Default::default(),
        )
        .unwrap()
        .unwrap();
        let hook_path = hooks
            .command()
            .env
            .iter()
            .find(|(key, _)| key == "__TERM41_BASH_INIT")
            .unwrap();
        let hook_path = std::path::Path::new(&hook_path.1).with_file_name("term41.bash");
        let rc = root.path().join("bashrc");
        std::fs::write(
            &rc,
            format!(
                "unset PROMPT_COMMAND HISTFILE ATUIN_SESSION ATUIN_HISTORY_ID\nPS1='test-prompt> \
                 '\nbind 'set enable-bracketed-paste on'\nbind -x '\"\\e[99~\": printf \
                 \"\\\\nPOINT:%s:LINE:%q:END\\\\n\" \"$READLINE_POINT\" \"$READLINE_LINE\"; \
                 READLINE_LINE=; READLINE_POINT=0'\n. '{}'\n",
                hook_path.display(),
            ),
        )
        .unwrap();
        let script = format!(
            "export TERM=xterm-256color LC_ALL=C.UTF-8 INPUTRC=/dev/null; unset BASH_ENV ENV \
             POSIXLY_CORRECT SHELLOPTS BASHOPTS __TERM41_SHELL_INTEGRATION_INSTALLED; exec bash \
             --noprofile --rcfile '{}' -i",
            rc.display(),
        );
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(hooks.prompt_token());
        let (mut endpoint, _pty, mut reader) = test_pty(tab, term.inner, &script);
        let ready = format!(
            "test-prompt> \x1b]133;B;term41={}\x07",
            hooks.prompt_token().unwrap()
        );
        let output = read_pty_until(&mut reader, ready.as_bytes(), timeout);
        assert!(output.ends_with(ready.as_bytes()), "{output:?}");
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(&mut endpoint.terminal.lock(), &output);
        if !endpoint.terminal.lock().bash_multiline_replay() {
            assert!(
                std::process::Command::new("bash")
                    .args([
                        "--noprofile",
                        "--norc",
                        "-c",
                        "(( BASH_VERSINFO[0] < 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] < \
                         2) ))"
                    ])
                    .status()
                    .unwrap()
                    .success(),
                "{output:?}",
            );
            return;
        }
        endpoint.hooked_shell = Some(hooks41::Shell::Bash);
        let multiline = format!(": 'cafe\u{301}'\n\t: > '{}'\n", marker.display());
        let draft = ": abcd";
        let draft_cursor = 3;
        let single = ": older";
        endpoint.command_editor.record_submission(single, 20);
        endpoint.command_editor.record_submission(&multiline, 20);
        let (mut host, _) = headless_host();
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        host.render.input_state.lock().command_editor_config.enabled = true;
        let press = |host: &mut WindowHost, key, code| {
            paste_test_key(host, Key::Named(key), code, false);
            handle_key_release(host, PhysicalKey::Code(code));
        };
        let up = |host: &mut WindowHost| press(host, NamedKey::ArrowUp, KeyCode::ArrowUp);
        let down = |host: &mut WindowHost| press(host, NamedKey::ArrowDown, KeyCode::ArrowDown);
        let view =
            |host: &WindowHost| host.render.input_state.lock().command_editor_views[&tab].clone();
        handle_ime_commit(&mut host, draft);
        for _ in draft_cursor..draft.len() {
            press(&mut host, NamedKey::ArrowLeft, KeyCode::ArrowLeft);
        }
        up(&mut host);
        assert_eq!(view(&host).text, multiline);
        let deadline = Instant::now() + timeout;
        while host.input.endpoints[&tab].writer.has_pending_paste() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let reservation =
            reserve_remaining_input(&mut host.input.endpoints.get_mut(&tab).unwrap().writer);
        up(&mut host);
        assert_eq!(view(&host).text, multiline);
        drop(reservation);
        up(&mut host);
        assert_eq!(view(&host).text, single);
        down(&mut host);
        assert_eq!(view(&host).text, multiline);
        down(&mut host);
        assert_eq!(
            (view(&host).text.as_str(), view(&host).cursor),
            (draft, draft_cursor)
        );
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"\x1b[99~")
            .unwrap();
        let output = read_pty_until(&mut reader, ready.as_bytes(), timeout);
        assert!(output.ends_with(ready.as_bytes()), "{output:?}");
        assert!(
            output
                .windows(b"POINT:3:LINE::\\ abcd:END".len())
                .any(|bytes| bytes == b"POINT:3:LINE::\\ abcd:END"),
            "{output:?}"
        );
        assert!(
            !output
                .windows(b"\x1b]133;C;".len())
                .any(|bytes| bytes == b"\x1b]133;C;"),
            "{output:?}"
        );
        assert!(!marker.exists());

        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        endpoint
            .writer
            .write(b"bind '\"\\C-kx\": accept-line'\r")
            .unwrap();
        let output = read_pty_until(&mut reader, ready.as_bytes(), timeout);
        assert!(output.ends_with(ready.as_bytes()), "{output:?}");
        processor.process_bytes(&mut endpoint.terminal.lock(), &output);
        assert!(!endpoint.terminal.lock().bash_multiline_replay());
        up(&mut host);
        assert_eq!(view(&host).text, single);
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn tab_hands_the_unchanged_draft_and_cursor_to_the_shell_after_a_path_miss() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let cwd = tempfile::tempdir().unwrap();
        let timeout = Duration::from_secs(5);
        let (mut host, events) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("keyboard-test"));
        term.process(
            format!(
                "\x1b[?2004h\x1b]133;A\x07$ \
                 \x1b]133;P;term41=keyboard-test;file://{}\x07\
                 \x1b]133;B;term41=keyboard-test\x07",
                cwd.path().display()
            )
            .as_bytes(),
        );
        assert!(term.shell_prompt_directory().is_some());
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        host.render.input_state.lock().command_editor_config.enabled = true;
        let press = |host: &mut WindowHost, named, code| {
            handle_key_press(
                host,
                Key::Named(named),
                KeyLocation::Standard,
                PhysicalKey::Code(code),
                false,
                Key::Named(named),
                (named == NamedKey::Tab).then(|| "\t".into()),
            );
        };
        let draft = "cat ./no-match later";
        handle_ime_commit(&mut host, draft);
        for _ in 0.." later".len() {
            press(&mut host, NamedKey::ArrowLeft, KeyCode::ArrowLeft);
        }
        press(&mut host, NamedKey::Tab, KeyCode::Tab);
        assert!(super::super::shell_editing_active(
            &host.input.endpoints[&tab]
        ));
        let deadline = Instant::now() + timeout;
        loop {
            let event = events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if let AppEvent::Window(_, message @ WindowMessage::PathCompletionLoaded { .. }) = event
            {
                host.handle_message(message).unwrap();
                if matches!(host.command.path_completions.source(tab), commands41::PathCompletionSource::Background(Some(result)) if result.is_empty())
                {
                    break;
                }
            }
        }
        press(&mut host, NamedKey::Tab, KeyCode::Tab);
        assert!(!super::super::shell_editing_active(
            &host.input.endpoints[&tab]
        ));
        assert!(
            !host
                .render
                .input_state
                .lock()
                .command_editor_views
                .contains_key(&tab)
        );
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        let expected = format!(
            "\x1b[200~{draft}\x1b[201~{}\t|",
            "\x1b[D".repeat(" later".len())
        );
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            expected.as_bytes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn escape_cancels_nonportable_default_drafts_without_replaying_them() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::reserve_remaining_input;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let timeout = Duration::from_secs(5);
        let tab = TabId(1);
        for (draft, deferred) in [("cafe\u{301}", false), ("one\ntwo", true)] {
            let (mut host, replies) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("keyboard-test"));
            term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
            term.clipboard = clip41::Clipboard::in_memory();
            term.clipboard.set(ClipboardKind::Clipboard, draft);
            let (endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            host.render.input_state.lock().command_editor_config.enabled = true;
            let press = |host: &mut WindowHost, key: NamedKey, code| {
                paste_test_key(host, Key::Named(key), code, false);
                handle_key_release(host, PhysicalKey::Code(code));
            };

            let paste = format!("\x1b[200~{draft}\x1b[201~");
            if deferred {
                assert!(request_editor_paste(
                    &mut host,
                    tab,
                    ClipboardKind::Clipboard
                ));
                press(&mut host, NamedKey::Escape, KeyCode::Escape);
                press(&mut host, NamedKey::Enter, KeyCode::Enter);
                loop {
                    if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                        replies.recv_timeout(timeout).unwrap()
                    {
                        host.handle_tab_message(id, reply);
                        break;
                    }
                }
                assert_eq!(
                    host.render.input_state.lock().toast.as_ref().unwrap().text,
                    "Queued editor actions canceled after leaving the editor"
                );
            } else {
                handle_ime_commit(&mut host, draft);
                assert_eq!(
                    read_pty_until(&mut reader, b"\x1b[201~", timeout),
                    paste.as_bytes()
                );
                let reserved = reserve_remaining_input(
                    &mut host.input.endpoints.get_mut(&tab).unwrap().writer,
                );
                press(&mut host, NamedKey::Escape, KeyCode::Escape);
                assert_eq!(
                    host.render.input_state.lock().command_editor_views[&tab].text,
                    draft
                );
                drop(reserved);
                press(&mut host, NamedKey::Escape, KeyCode::Escape);
            }
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            assert!(endpoint.command_editor.is_empty());
            assert!(!super::super::shell_editing_active(endpoint));
            assert!(
                !host
                    .render
                    .input_state
                    .lock()
                    .command_editor_views
                    .contains_key(&tab)
            );
            super::super::adopt_shell_input(endpoint);
            assert!(!super::super::shell_editing_active(endpoint));
            endpoint.writer.write(b"|").unwrap();
            let expected = if deferred {
                format!("{paste}\x03|")
            } else {
                "\x03|".into()
            };
            assert_eq!(
                read_pty_until(&mut reader, b"|", timeout),
                expected.as_bytes()
            );

            terminal41::TerminalProcessor::new().process_bytes(
                &mut endpoint.terminal.lock(),
                b"\r\n\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07",
            );
            super::super::adopt_shell_input(endpoint);
            assert!(super::super::shell_editing_active(endpoint));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn escape_clears_bash_drafts_without_running_them() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("keyboard-test"));
        term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
        let (mut endpoint, _pty, mut reader) = test_pty(
            tab,
            term.inner,
            "export TERM=xterm-256color LC_ALL=C.UTF-8 INPUTRC=/dev/null PS1='test-prompt> '; \
             unset BASH_ENV ENV HISTFILE POSIXLY_CORRECT SHELLOPTS BASHOPTS; exec bash \
             --noprofile --norc -i",
        );
        let timeout = Duration::from_secs(5);
        let ready = b"test-prompt> ";
        assert!(read_pty_until(&mut reader, ready, timeout).ends_with(ready));
        endpoint
            .writer
            .write(b"bind 'set enable-bracketed-paste on'\r")
            .unwrap();
        assert!(read_pty_until(&mut reader, ready, timeout).ends_with(ready));
        let (mut host, _) = headless_host();
        host.input.active_tab = Some(tab);
        host.input.endpoints.insert(tab, endpoint);
        host.render.input_state.lock().command_editor_config.enabled = true;

        for draft in [
            "printf 'unexpected-%s\\n' café",
            "printf 'unexpected-%s\\n' one\nprintf 'unexpected-%s\\n' two",
        ] {
            handle_ime_commit(&mut host, draft);
            assert_eq!(
                host.render.input_state.lock().command_editor_views[&tab].text,
                draft
            );
            let echoed = read_pty_until(&mut reader, b"\x1b[27m", timeout);
            assert!(echoed.ends_with(b"\x1b[27m"), "{echoed:?}");
            paste_test_key(
                &mut host,
                Key::Named(NamedKey::Escape),
                KeyCode::Escape,
                false,
            );
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Escape));
            let canceled = read_pty_until(&mut reader, ready, timeout);
            assert!(canceled.ends_with(ready), "{canceled:?}");
            assert!(
                !host
                    .render
                    .input_state
                    .lock()
                    .command_editor_views
                    .contains_key(&tab)
            );

            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            endpoint.writer.write(b"printf '\\n%s\\n' clean\r").unwrap();
            let after = read_pty_until(&mut reader, ready, timeout);
            assert!(after.ends_with(ready), "{after:?}");
            for marker in ["unexpected-café", "unexpected-one", "unexpected-two"] {
                assert!(
                    !canceled
                        .windows(marker.len())
                        .any(|part| part == marker.as_bytes())
                );
                assert!(
                    !after
                        .windows(marker.len())
                        .any(|part| part == marker.as_bytes())
                );
            }
            assert!(
                after
                    .windows(b"\nclean\r\n".len())
                    .any(|line| line == b"\nclean\r\n"),
                "{after:?}"
            );
            terminal41::TerminalProcessor::new().process_bytes(
                &mut endpoint.terminal.lock(),
                b"\r\n\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07",
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn vim_escape_keeps_normal_mode_when_the_shell_cursor_cannot_move_portably() {
        use commands41::CommandEditorCursorStyle;

        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("keyboard-test"));
        term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        {
            let mut state = host.render.input_state.lock();
            state.command_editor_config.enabled = true;
            state.command_editor_config.vim_mode = true;
        }
        let press = |host: &mut WindowHost, key: Key, code| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(code),
                false,
                key,
                None,
            );
        };
        press(&mut host, Key::Character("i".into()), KeyCode::KeyI);
        handle_ime_commit(&mut host, "caf\u{e9}");
        press(&mut host, Key::Named(NamedKey::Escape), KeyCode::Escape);
        press(&mut host, Key::Named(NamedKey::Tab), KeyCode::Tab);
        press(&mut host, Key::Character("x".into()), KeyCode::KeyX);
        {
            let state = host.render.input_state.lock();
            let view = &state.command_editor_views[&tab];
            assert_eq!(view.cursor_style, CommandEditorCursorStyle::Block);
            assert_eq!(view.text, "caf\u{e9}");
        }
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1b[200~caf\xc3\xa9\x1b[201~|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reloaded_completion_sources_invalidate_the_highlighted_candidate() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("keyboard-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        {
            let mut state = host.render.input_state.lock();
            state.command_editor_config.enabled = true;
            state.command_editor_config.completions =
                vec!["review41-first".into(), "review41-second".into()];
        }
        let press = |host: &mut WindowHost, key: NamedKey, code| {
            handle_key_press(
                host,
                Key::Named(key),
                KeyLocation::Standard,
                PhysicalKey::Code(code),
                false,
                Key::Named(key),
                None,
            );
        };
        handle_ime_commit(&mut host, "review41-");
        press(&mut host, NamedKey::ArrowDown, KeyCode::ArrowDown);
        assert_eq!(
            host.render.input_state.lock().command_editor_views[&tab]
                .completion
                .as_deref(),
            Some("second"),
        );
        host.render
            .input_state
            .lock()
            .command_editor_config
            .completions
            .clear();
        host.handle_message(WindowMessage::CommandEditorConfigChanged)
            .unwrap();
        press(&mut host, NamedKey::ArrowRight, KeyCode::ArrowRight);
        {
            let state = host.render.input_state.lock();
            let view = &state.command_editor_views[&tab];
            assert_eq!(view.text, "review41-");
            assert!(view.completion.is_none() && view.candidates.is_empty());
        }
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"review41-|");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_editor_history_excludes_continuations_and_filtered_submissions() {
        use super::super::tests::headless_host;
        use super::super::tests::test_pty;

        let root = tempfile::tempdir().unwrap();
        let history_path = root.path().join("history.sqlite3");
        let hooks = hooks41::install_shell_hooks_with_environment(
            hooks41::ShellDetection::Supported {
                shell: hooks41::Shell::Bash,
                path: "bash".into(),
            },
            Default::default(),
        )
        .unwrap()
        .unwrap();
        let bootstrap = hooks
            .command()
            .env
            .iter()
            .find(|(key, _)| key == "__TERM41_BASH_INIT")
            .unwrap();
        let hook_path = std::path::Path::new(&bootstrap.1).with_file_name("term41.bash");
        let quote =
            |path: &std::path::Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"));
        let rc_path = root.path().join("bashrc");
        std::fs::write(
            &rc_path,
            format!(
                "cd {}\nunset PROMPT_COMMAND __TERM41_SHELL_INTEGRATION_INSTALLED ATUIN_SESSION \
                 ATUIN_HISTORY_ID HISTIGNORE\nPS0= PS1='primary> ' PS2='secondary> '\nHISTFILE={} \
                 HISTSIZE=100 HISTFILESIZE=100 HISTCONTROL=ignorespace\nset -o history\n. {}\n",
                quote(root.path()),
                quote(&root.path().join("bash.history")),
                quote(&hook_path)
            ),
        )
        .unwrap();
        let script = format!(
            "export TERM=xterm-256color INPUTRC=/dev/null; unset BASH_ENV ENV POSIXLY_CORRECT \
             SHELLOPTS BASHOPTS; exec bash --noprofile --rcfile {} -i",
            quote(&rc_path)
        );
        let id = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(hooks.prompt_token());
        let (endpoint, _pty, mut reader) = test_pty(id, term.inner, &script);
        let terminal = endpoint.terminal.clone();
        let (mut host, _) = headless_host();
        *host.command.history_writer.borrow_mut() = Some(
            crate::history_runtime::spawn_history_writer(history_path.clone(), || {}).unwrap(),
        );
        {
            let mut state = host.render.input_state.lock();
            state.command_editor_config.enabled = true;
            state.command_editor_config.deep_history_integration = false;
        }
        host.input.endpoints.insert(id, endpoint);
        host.input.active_tab = Some(id);
        let mut processor = terminal41::TerminalProcessor::new();
        let mut pump = |host: &mut WindowHost, expected: &[u8]| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut output = Vec::new();
            let mut bytes = [0; 512];
            loop {
                reader.clear_pending();
                let len = reader.read(&mut bytes);
                if len != 0 {
                    let effects = processor.process_bytes(&mut terminal.lock(), &bytes[..len]);
                    apply_terminal_effects(host, id, effects);
                    output.extend_from_slice(&bytes[..len]);
                }
                if output
                    .windows(expected.len())
                    .any(|window| window == expected)
                {
                    return;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero() && !reader.output_ended(),
                    "waiting for {expected:?}: {output:?}"
                );
                if len == 0 {
                    std::thread::park_timeout(remaining);
                }
            }
        };
        let press = |host: &mut WindowHost, key: Key, code| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(code),
                false,
                key,
                None,
            );
        };
        let enter =
            |host: &mut WindowHost| press(host, Key::Named(NamedKey::Enter), KeyCode::Enter);
        let ready = format!(
            "primary> \x1b]133;B;term41={}\x07",
            hooks.prompt_token().unwrap()
        );
        pump(&mut host, ready.as_bytes());
        for (prefix, continuation) in [("echo '", Some("finished'")), ("echo value |", None)] {
            handle_ime_commit(&mut host, prefix);
            enter(&mut host);
            pump(&mut host, b"secondary> ");
            assert!(!super::super::shell_editing_active(
                &host.input.endpoints[&id]
            ));
            if let Some(continuation) = continuation {
                handle_ime_commit(&mut host, continuation);
                enter(&mut host);
            } else {
                host.keyboard.modifiers = ModifiersState::CONTROL;
                press(&mut host, Key::Character("c".into()), KeyCode::KeyC);
                host.keyboard.modifiers = ModifiersState::empty();
            }
            pump(&mut host, ready.as_bytes());
            press(&mut host, Key::Named(NamedKey::ArrowUp), KeyCode::ArrowUp);
            assert!(host.input.endpoints[&id].command_editor.is_empty());
        }
        handle_ime_commit(&mut host, " echo private");
        enter(&mut host);
        pump(&mut host, ready.as_bytes());
        press(&mut host, Key::Named(NamedKey::ArrowUp), KeyCode::ArrowUp);
        assert!(host.input.endpoints[&id].command_editor.is_empty());

        host.input
            .endpoints
            .get_mut(&id)
            .unwrap()
            .writer
            .write(b"HISTIGNORE='echo private*'\r")
            .unwrap();
        pump(&mut host, ready.as_bytes());
        for command in [
            "echo private sample",
            "echo ordinary sample",
            "unset HISTIGNORE",
        ] {
            handle_ime_commit(&mut host, command);
            enter(&mut host);
            pump(&mut host, ready.as_bytes());
            press(&mut host, Key::Named(NamedKey::ArrowUp), KeyCode::ArrowUp);
            assert!(
                host.input.endpoints[&id].command_editor.is_empty(),
                "{command:?} was recalled"
            );
        }

        for command in [
            "!!",
            "!echo",
            "^HISTIGNORE^HISTIGNORE^",
            "histchars='@~'",
            "@@",
            "~histchars~histchars~",
            "unset histchars",
        ] {
            if command.starts_with("histchars=") || command == "unset histchars" {
                host.input
                    .endpoints
                    .get_mut(&id)
                    .unwrap()
                    .writer
                    .write(format!("{command}\r").as_bytes())
                    .unwrap();
            } else {
                handle_ime_commit(&mut host, command);
                enter(&mut host);
            }
            pump(&mut host, ready.as_bytes());
        }
        host.input
            .endpoints
            .get_mut(&id)
            .unwrap()
            .writer
            .write(b"HISTFILE=/dev/null\r")
            .unwrap();
        pump(&mut host, ready.as_bytes());
        handle_ime_commit(&mut host, "echo discarded history");
        enter(&mut host);
        pump(&mut host, ready.as_bytes());
        let restore = format!("HISTFILE={}\r", quote(&root.path().join("bash.history")));
        host.input
            .endpoints
            .get_mut(&id)
            .unwrap()
            .writer
            .write(restore.as_bytes())
            .unwrap();
        pump(&mut host, ready.as_bytes());

        std::os::unix::fs::symlink("/dev/null", root.path().join("null-alias")).unwrap();
        host.input
            .endpoints
            .get_mut(&id)
            .unwrap()
            .writer
            .write(b"HISTFILE=null-alias\r")
            .unwrap();
        pump(&mut host, ready.as_bytes());
        handle_ime_commit(&mut host, "echo discarded alias history");
        enter(&mut host);
        pump(&mut host, ready.as_bytes());
        host.input
            .endpoints
            .get_mut(&id)
            .unwrap()
            .writer
            .write(restore.as_bytes())
            .unwrap();
        pump(&mut host, ready.as_bytes());
        let ordinary = [
            "echo ordinary accepted",
            "printf '%s\\n' '!! $(printf literal) [*]'",
        ];
        for command in ordinary {
            handle_ime_commit(&mut host, command);
            enter(&mut host);
            pump(&mut host, ready.as_bytes());
        }

        std::fs::create_dir(root.path().join("changed")).unwrap();
        let accepted = "cd changed";
        handle_ime_commit(&mut host, accepted);
        enter(&mut host);
        pump(&mut host, ready.as_bytes());
        press(&mut host, Key::Named(NamedKey::ArrowUp), KeyCode::ArrowUp);
        assert_eq!(
            host.input.endpoints[&id]
                .command_editor
                .view(&commands41::EditorSettings::default())
                .text,
            accepted
        );
        super::super::tests::drain_history_writer(&host);
        drop(host);
        let store = history41::open(&history_path).unwrap();
        let entries = history41::all_commands(&store).unwrap();
        assert!(entries.iter().all(|entry| entry.cwd == root.path()));
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.command.as_str())
                .collect::<Vec<_>>(),
            [accepted, ordinary[1], ordinary[0]]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires interactive Zsh with a UTF-8 locale"]
    fn shell_arguments_match_editor_history_or_follow_native_editing() {
        use super::super::tests::headless_host;
        use super::super::tests::test_pty;

        let root = tempfile::tempdir().unwrap();
        let history_path = root.path().join("history.sqlite3");
        let (mut host, _) = headless_host();
        *host.command.history_writer.borrow_mut() = Some(
            crate::history_runtime::spawn_history_writer(history_path.clone(), || {}).unwrap(),
        );
        host.render.input_state.lock().command_editor_config.enabled = true;
        let id = TabId(1);
        host.input.active_tab = Some(id);
        let press = |host: &mut WindowHost, key: Key, code, text| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(code),
                false,
                key,
                text,
            );
        };
        let read_argument = |reader: &mut pty_pipe41::PtyReader| {
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            let mut output = Vec::new();
            let mut chunk = [0; 512];
            loop {
                reader.clear_pending();
                let len = reader.read(&mut chunk);
                output.extend_from_slice(&chunk[..len]);
                if let Some(start) = output.iter().position(|byte| *byte == b'\x1e')
                    && let Some(len) = output[start + 1..].iter().position(|byte| *byte == b'\x1f')
                {
                    return output[start + 1..][..len].to_vec();
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero() && !reader.output_ended(),
                    "Zsh did not report an argument: {:?}",
                    String::from_utf8_lossy(&output)
                );
                if len == 0 {
                    std::thread::park_timeout(remaining);
                }
            }
        };
        for (sample, handoff) in [
            ("a", false),
            ("a\u{301}", true),
            ("\u{1f469}\u{200d}\u{1f4bb}", true),
        ] {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("keyboard-test"));
            term.process(
                format!(
                    "\x1b[?2004h\x1b]133;A\x07$ \
                     \x1b]133;P;term41=keyboard-test;file://{}\x07\
                     \x1b]133;B;term41=keyboard-test\x07",
                    root.path().display()
                )
                .as_bytes(),
            );
            assert!(term.shell_prompt_directory().is_some());
            let (mut endpoint, _pty, mut reader) = test_pty(
                id,
                term.inner,
                "stty -echo; export TERM=xterm-256color LC_ALL=C.UTF-8; exec zsh -f -i",
            );
            endpoint.writer.write(
                b"bindkey -e; auditarg() { printf '\\036%s\\037' \"$1\"; }; printf '\\036READY\\037'\r",
            ).unwrap();
            assert_eq!(read_argument(&mut reader), b"READY");

            let line = format!("auditarg {sample}Z");
            let expected = if handoff {
                // Use the same ZLE keymap to establish what native editing
                // does.
                let mut bytes = line.as_bytes().to_vec();
                bytes.extend_from_slice(b"\x1b[D\x7f\r");
                endpoint.writer.write(&bytes).unwrap();
                read_argument(&mut reader)
            } else {
                b"Z".to_vec()
            };
            host.input.endpoints.insert(id, endpoint);
            press(
                &mut host,
                Key::Character(line.clone().into()),
                KeyCode::KeyA,
                Some(line.into()),
            );
            for (named, code) in [
                (NamedKey::ArrowLeft, KeyCode::ArrowLeft),
                (NamedKey::Backspace, KeyCode::Backspace),
            ] {
                press(&mut host, Key::Named(named), code, None);
            }
            assert_eq!(
                super::super::shell_editing_active(&host.input.endpoints[&id]),
                !handoff
            );
            press(&mut host, Key::Named(NamedKey::Enter), KeyCode::Enter, None);
            assert_eq!(read_argument(&mut reader), expected, "input: {sample:?}");
            if !handoff {
                let effects = terminal41::TerminalProcessor::new().process_bytes(
                    &mut host.input.endpoints[&id].terminal.lock(),
                    b"\x1b]133;C;term41=keyboard-test\x07",
                );
                apply_terminal_effects(&mut host, id, effects);
            }
            host.input.endpoints.remove(&id);
        }
        super::super::tests::drain_history_writer(&host);
        drop(host);
        let store = history41::open(&history_path).unwrap();
        let entries =
            history41::recent_commands(&store, history41::HistoryQuery::cwd(root.path(), 10))
                .unwrap();
        let commands: Vec<_> = entries.iter().map(|entry| entry.command.as_str()).collect();
        assert_eq!(commands, ["auditarg Z"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn intermediate_compose_space_is_not_forwarded_as_a_key_or_text() {
        use ModifiersState as M;

        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        for (mode, expected) in [
            (b"".as_slice(), "\u{a0}  \0\x1b |".as_bytes()),
            (b"\x1b[>1u", "\u{a0}  \x1b[32;5u\x1b[32;3u|".as_bytes()),
            (
                b"\x1b[>31u",
                b"\x1b[32;1:1;160u\x1b[32;1:3u\x1b[32;1:1;32u\x1b[32;1:3u\x1b[32;2:1;32u\x1b[32;2:3u\x1b[32;5:1u\x1b[32;5:3u\x1b[32;3:1;32u\x1b[32;3:3u|",
            ),
        ] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.process(mode);
            let (endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let key = Key::Named(NamedKey::Space);
            let physical = PhysicalKey::Code(KeyCode::Space);
            let press = |host: &mut WindowHost, repeat, text: Option<&str>, modified: Option<&str>| {
                handle_platform_key_press(
                    host,
                    key.clone(),
                    KeyLocation::Standard,
                    physical,
                    repeat,
                    key.clone(),
                    text,
                    modified,
                );
            };
            press(&mut host, false, None, None);
            press(&mut host, true, Some(" "), Some(" "));
            handle_key_release(&mut host, physical);
            for (modifiers, text, modified) in [
                (M::empty(), "\u{a0}", "\u{a0}"),
                (M::empty(), " ", " "),
                (M::SHIFT, " ", " "),
                (M::CONTROL, " ", "\0"),
                (M::ALT, " ", " "),
            ] {
                handle_modifiers_changed(&mut host, modifiers);
                press(&mut host, false, Some(text), Some(modified));
                handle_key_release(&mut host, physical);
            }
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            assert_eq!(read_pty_until(&mut reader, b"|", timeout), expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn intermediate_compose_space_does_not_enter_local_text_fields() {
        use super::super::tests::headless_host;

        let (mut host, _) = headless_host();
        host.input.active_tab = Some(TabId(1));
        host.render.input_state.lock().command_palette = Some(super::super::command_palette_view());
        let key = Key::Named(NamedKey::Space);
        let physical = PhysicalKey::Code(KeyCode::Space);
        for text in [None, Some("\u{a0}")] {
            handle_platform_key_press(
                &mut host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                false,
                key.clone(),
                text,
                text,
            );
            handle_key_release(&mut host, physical);
            assert_eq!(
                host.render
                    .input_state
                    .lock()
                    .command_palette
                    .as_ref()
                    .unwrap()
                    .query,
                text.unwrap_or("")
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn composed_space_keeps_raw_text_and_kitty_space_identity() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        for (mode, expected) in [
            (b"".as_slice(), "´ |".as_bytes()),
            (b"\x1b[>3u", "´ |".as_bytes()),
            (
                b"\x1b[>31u",
                b"\x1b[32;1:1;180u\x1b[32;1:2;32u\x1b[32;1:3u|",
            ),
        ] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.process(mode);
            let (endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let key = Key::Named(NamedKey::Space);
            let physical = PhysicalKey::Code(KeyCode::Space);
            for (repeat, text) in [(false, "´"), (true, " ")] {
                handle_key_press(
                    &mut host,
                    key.clone(),
                    KeyLocation::Standard,
                    physical,
                    repeat,
                    key.clone(),
                    Some(text.into()),
                );
            }
            handle_key_release(&mut host, physical);
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            assert_eq!(read_pty_until(&mut reader, b"|", timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_input_keeps_produced_text_and_gives_shortcuts_and_popups_their_keys() {
        use config41::keybindings::KeySpec;
        use config41::keybindings::Keybinding;
        use config41::keybindings::Keybindings;

        use super::super::tests::headless_host;
        use super::super::tests::test_pty;

        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("keyboard-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
        let (mut host, _) = headless_host();
        let id = TabId(1);
        let (endpoint, _pty, _reader) = test_pty(id, term.inner, "exec cat");
        host.input.endpoints.insert(id, endpoint);
        host.input.active_tab = Some(id);
        {
            let mut state = host.render.input_state.lock();
            state.command_editor_config.enabled = true;
            state.command_editor_config.vim_mode = false;
            state.keybindings = Keybindings::from_config(vec![Keybinding {
                key: KeySpec::Char('k'),
                mods: ModifiersState::CONTROL,
                action: Action::OpenSearch,
            }]);
        }
        let type_text = |host: &mut WindowHost| {
            handle_key_press(
                host,
                Key::Character("x".into()),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::KeyX),
                false,
                Key::Character("x".into()),
                Some("\u{00b4}x".into()),
            );
            handle_ime_commit(host, "\u{754c}");
        };
        let draft = |host: &mut WindowHost| {
            host.input
                .endpoints
                .get_mut(&id)
                .unwrap()
                .command_editor
                .view(&commands41::EditorSettings::default())
                .text
        };
        let expected = "\u{00b4}x\u{754c}";
        type_text(&mut host);
        assert_eq!(draft(&mut host), expected);

        host.render.input_state.lock().gutter_popup = Some(crate::renderer::GutterPopup {
            tab_id: id,
            prompt: terminal41::prompt::PromptRef {
                rendered_row: 0,
                active_abs_row: Some(0),
            },
            anchor_x: 0.0,
            anchor_y: 0.0,
            duration_text: None,
            hovered_item: None,
        });
        for key in [NamedKey::Escape, NamedKey::ArrowLeft] {
            let physical = if key == NamedKey::Escape {
                KeyCode::Escape
            } else {
                KeyCode::ArrowLeft
            };
            handle_key_press(
                &mut host,
                Key::Named(key),
                KeyLocation::Standard,
                PhysicalKey::Code(physical),
                false,
                Key::Named(key),
                None,
            );
        }
        assert!(host.render.input_state.lock().gutter_popup.is_none());
        assert_eq!(draft(&mut host), expected);

        host.keyboard.modifiers = ModifiersState::CONTROL;
        handle_key_press(
            &mut host,
            Key::Character("k".into()),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::KeyK),
            false,
            Key::Character("k".into()),
            None,
        );
        assert!(search_active(
            &host.input.endpoints[&id].terminal.lock().search
        ));
        assert_eq!(draft(&mut host), expected);
        host.keyboard.modifiers = ModifiersState::empty();
        type_text(&mut host);
        assert_eq!(
            host.input.endpoints[&id].terminal.lock().search.query,
            expected
        );

        host.render.input_state.lock().command_palette = Some(super::super::command_palette_view());
        type_text(&mut host);
        assert_eq!(
            host.render
                .input_state
                .lock()
                .command_palette
                .as_ref()
                .unwrap()
                .query,
            expected
        );
    }

    #[test]
    fn backspace_removes_a_whole_grapheme_from_both_dialog_searches() {
        use super::super::tests::headless_host;

        let (mut host, _) = headless_host();
        let root = tempfile::tempdir().unwrap();
        let store = history41::open(&root.path().join("history.sqlite3")).unwrap();
        history41::store_command(
            &store,
            history41::StoreCommandRequest {
                command: "copy files".to_owned(),
                cwd: root.path().to_owned(),
                submitted_at: std::time::SystemTime::now(),
                retention: Default::default(),
                ignore_leading_space: true,
            },
        )
        .unwrap();
        let mut history =
            super::super::history_deletion_view(history41::all_commands(&store).unwrap());
        let mut palette = super::super::command_palette_view();
        super::super::set_command_palette_query(&mut palette, "copy".into());
        super::super::set_history_deletion_query(&mut history, "copy".into());
        let labels = palette.render_view().labels;
        let history_matches = history.displayed.clone();
        assert!(!labels.is_empty());
        assert_eq!(history_matches, [0]);

        let backspace = Key::Named(NamedKey::Backspace);
        for combined in ["copy\u{1f1e8}\u{1f1e6}", "copye\u{301}"] {
            super::super::set_command_palette_query(&mut palette, combined.into());
            super::super::set_history_deletion_query(&mut history, combined.into());
            {
                let mut state = host.render.input_state.lock();
                state.command_palette = Some(palette);
                state.history_deletion = Some(history);
            }
            handle_command_palette_key(&mut host, TabId(1), &backspace, ModifiersState::empty());
            handle_history_deletion_key(&mut host, &backspace, ModifiersState::empty());

            let mut state = host.render.input_state.lock();
            palette = state.command_palette.take().unwrap();
            history = state.history_deletion.take().unwrap();
            assert_eq!(palette.query, "copy");
            assert_eq!(palette.render_view().labels, labels);
            assert_eq!(history.query(), "copy");
            assert_eq!(history.displayed, history_matches);
        }
    }

    #[cfg(unix)]
    #[test]
    fn dec_modifier_release_returns_to_the_tab_that_received_the_press() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let spawn = |id| {
            let mut term = TestTerm::new_80x24();
            let config = config41::Config {
                feature_permissions: config41::FeaturePermissions {
                    udks: config41::ProgramAllowlist::AllowAll,
                    ..Default::default()
                },
                ..Default::default()
            };
            term.apply_settings((&config).into());
            term.process(b"\x1b[4;2+r");
            test_pty(id, term.inner, "stty raw -echo; printf ready; exec cat")
        };
        let first = TabId(1);
        let second = TabId(2);
        let (first_endpoint, _first_pty, mut first_reader) = spawn(first);
        let (second_endpoint, _second_pty, mut second_reader) = spawn(second);
        let timeout = Duration::from_secs(5);
        for reader in [&mut first_reader, &mut second_reader] {
            assert_eq!(read_pty_until(reader, b"ready", timeout), b"ready");
        }
        host.input.endpoints.insert(first, first_endpoint);
        host.input.endpoints.insert(second, second_endpoint);
        host.input.active_tab = Some(first);
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
        let press_bytes = b"\x1b_:0041\x1b\\";
        assert_eq!(
            read_pty_until(&mut first_reader, press_bytes, timeout),
            press_bytes
        );
        let other_input = super::super::tests::reserve_remaining_input(
            &mut host.input.endpoints.get_mut(&first).unwrap().writer,
        );
        super::super::events::select_input_tab(&mut host, second);
        drop(other_input);
        host.input.endpoints[&second]
            .terminal
            .lock()
            .update_search(SearchAction::Open);
        handle_modifiers_changed(&mut host, ModifiersState::empty());
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
        handle_modifiers_changed(&mut host, ModifiersState::empty());
        for id in [first, second] {
            host.input
                .endpoints
                .get_mut(&id)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
        }
        assert_eq!(
            read_pty_until(&mut first_reader, b"|", timeout),
            b"\x1b_:0040\x1b\\|"
        );
        assert_eq!(read_pty_until(&mut second_reader, b"|", timeout), b"|");
    }

    #[cfg(unix)]
    #[test]
    fn empty_fish_prompt_keeps_editor_ownership_after_ctrl_c() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let prompt = term.shell_prompt_id();
        let (mut endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        endpoint.hooked_shell = Some(hooks41::Shell::Fish);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        host.render.input_state.lock().command_editor_config.enabled = true;

        press_ctrl_c(&mut host);
        let endpoint = &host.input.endpoints[&tab];
        assert_eq!(endpoint.terminal.lock().shell_prompt_id(), prompt);
        assert!(super::super::shell_editing_active(endpoint));
        assert!(super::super::insert_command_editor_text(&mut host, tab, "draft".into()).unwrap());
        assert_eq!(read_pty_until(&mut reader, b"draft", timeout), b"draft");

        press_ctrl_c(&mut host);
        assert!(!super::super::shell_editing_active(
            &host.input.endpoints[&tab]
        ));
        assert_eq!(read_pty_until(&mut reader, b"\x03", timeout), b"\x03");
    }

    #[cfg(unix)]
    #[test]
    fn canceling_close_other_tabs_waits_for_the_renderer_before_routing_input() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;
        use crate::output_recording::PreparedRecording;
        use crate::renderer::RenderHost;

        let original = TabId(2);
        let keeper = TabId(3);
        let timeout = Duration::from_secs(5);
        let press = |host: &mut WindowHost, key: Key, code| {
            let text = match &key {
                Key::Character(text) => Some(text.as_str().into()),
                _ => None,
            };
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(code),
                false,
                key,
                text,
            );
        };

        for with_confirmation in [false, true] {
            let (mut host, events) = headless_host();
            let (render_tx, actions) = mpsc::channel();
            host.render.event_tx = render_tx;
            let (_transfer, transfers) = mpsc::channel();
            let mut renderer = RenderHost::new(
                actions,
                transfers,
                Default::default(),
                host.render.event_proxy.clone(),
                font41::FontSystem::new(None, 16.0, 1),
                Default::default(),
                host.render.input_state.clone(),
                Default::default(),
                original,
                None,
            );
            let mut readers = Vec::new();
            let mut tabs = Vec::new();
            for id in [TabId(1), original, keeper] {
                let (mut endpoint, pty, mut reader) = test_pty(
                    id,
                    TestTerm::new_80x24().inner,
                    "stty raw -echo; printf ready; exec cat",
                );
                assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
                let terminal_thread = Arc::new(terminal41::TerminalThread::new());
                endpoint.terminal_worker = Arc::downgrade(&terminal_thread);
                tabs.push(super::super::Tab {
                    id,
                    terminal: endpoint.terminal.clone(),
                    #[cfg(feature = "hardware-accelerated")]
                    snapshot_output: endpoint.snapshot_output.clone(),
                    pty,
                    window_sync_epoch: 0,
                    terminal_thread,
                    route: endpoint.route.clone(),
                });
                host.input.endpoints.insert(id, endpoint);
                readers.push((id, reader));
            }
            let recorder = host.input.endpoints[&TabId(1)].recorder.clone();
            let prepared =
                PreparedRecording::with_test_writer("close-other-tabs.rec".into(), Vec::new())
                    .unwrap();
            // Leave the recording terminal worker unstarted so its drain is
            // pending.
            recorder.start(prepared, |_| {}).unwrap();
            renderer.accept_startup_tabs(tabs);
            host.input.active_tab = Some(original);

            if with_confirmation {
                send(&mut host.render, RenderEvent::Action(Action::CloseWindow));
            }
            super::super::events::request_close_other_tabs(&mut host, keeper);
            renderer.drain_render_events();
            for event in events.try_iter() {
                if let AppEvent::Window(_, message) = event {
                    host.handle_message(message).unwrap();
                }
            }
            assert!(host.modals.recording_popup.is_some());
            assert_eq!(host.modals.confirmation.is_some(), with_confirmation);
            if with_confirmation {
                press(&mut host, Key::Named(NamedKey::Escape), KeyCode::Escape);
                assert!(host.modals.confirmation.is_none());
                assert!(host.modals.recording_popup.is_some());
                assert!(host.input.closing_tabs.contains(&original));
            }

            press(&mut host, Key::Named(NamedKey::Escape), KeyCode::Escape);
            assert!(host.modals.recording_popup.is_none());
            press(&mut host, Key::Character("x".into()), KeyCode::KeyX);
            renderer.drain_render_events();
            for event in events.try_iter() {
                if let AppEvent::Window(_, message) = event {
                    host.handle_message(message).unwrap();
                }
            }
            assert_eq!(host.input.active_tab, Some(original));
            press(&mut host, Key::Character("y".into()), KeyCode::KeyY);
            for (id, mut reader) in readers {
                host.input
                    .endpoints
                    .get_mut(&id)
                    .unwrap()
                    .writer
                    .write(b"|")
                    .unwrap();
                let expected: &[u8] = if id == original { b"y|" } else { b"|" };
                assert_eq!(read_pty_until(&mut reader, b"|", timeout), expected);
            }
            recorder.stop();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_tab_close_blocks_new_input_until_the_renderer_selects_a_successor() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        host.render.input_state.lock().keybindings = config41::keybindings::Keybindings::defaults();
        host.render.input_state.lock().tab_order = vec![TabId(1), TabId(2)];
        let mut ptys = Vec::new();
        let timeout = Duration::from_secs(5);
        for id in [TabId(1), TabId(2)] {
            let (endpoint, pty, mut reader) = test_pty(
                id,
                TestTerm::new_80x24().inner,
                "stty raw -echo; printf ready; exec cat",
            );
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(id, endpoint);
            ptys.push((pty, reader));
        }
        host.input.active_tab = Some(TabId(1));
        host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let press = |host: &mut WindowHost, repeat| {
            handle_key_press(
                host,
                Key::Character("W".into()),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::KeyW),
                repeat,
                Key::Character("w".into()),
                None,
            );
        };
        press(&mut host, false);
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::CloseTab(TabId(1)))
        ));
        assert!(host.input.active_tab.is_none());
        host.handle_message(WindowMessage::SetActiveInputTab {
            tab_id: Some(TabId(1)),
            focus_request: None,
        })
        .unwrap();
        press(&mut host, false);
        assert!(actions.try_recv().is_err());
        host.keyboard.modifiers = ModifiersState::empty();
        handle_ime_commit(&mut host, "hidden");
        handle_key_press(
            &mut host,
            Key::Character("x".into()),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::KeyX),
            false,
            Key::Character("x".into()),
            Some("x".into()),
        );
        host.handle_message(WindowMessage::SetActiveInputTab {
            tab_id: Some(TabId(2)),
            focus_request: None,
        })
        .unwrap();
        host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
        for _ in 0..3 {
            press(&mut host, true);
        }
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyW));
        assert!(actions.try_recv().is_err());
        assert!(host.keyboard.forwarded_keys.is_empty());
        host.keyboard.modifiers = ModifiersState::empty();
        handle_key_press(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::Enter),
            false,
            Key::Named(NamedKey::Enter),
            None,
        );
        for repeat in [false, true, true] {
            handle_key_press(
                &mut host,
                Key::Character("x".into()),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::KeyX),
                repeat,
                Key::Character("x".into()),
                Some("x".into()),
            );
        }
        host.input
            .endpoints
            .get_mut(&TabId(1))
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(&mut ptys[0].1, b"|", timeout), b"|");
        host.input
            .endpoints
            .get_mut(&TabId(2))
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(&mut ptys[1].1, b"|", timeout), b"\rxxx|");
    }

    #[test]
    fn open_search_consumes_committed_text() {
        let mut term = TestTerm::new_80x24();
        let key = Key::Character("\u{65e5}\u{672c}".into());
        let modifiers = ModifiersState::empty();
        assert!(!handle_search_key(&mut term, &key, modifiers));
        term.update_search(SearchAction::Open);
        assert!(handle_search_key(&mut term, &key, modifiers));
        assert_eq!(term.search.query, "\u{65e5}\u{672c}");
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn control_y_cannot_confirm_window_close() {
        let (mut host, _) = super::super::tests::headless_host();
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        super::super::open_close_window_confirmation(&mut host, vec![TabId(1), TabId(2)]);
        host.keyboard.modifiers = ModifiersState::CONTROL;
        let key = Key::Character("y".into());
        handle_key_press(
            &mut host,
            key.clone(),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::KeyY),
            false,
            key,
            None,
        );
        assert!(host.modals.confirmation.is_some());
        assert!(actions.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn toggling_recording_off_keeps_output_buffered_before_stop() {
        use std::sync::Arc;

        let (mut host, _) = super::super::tests::headless_host();
        let tab = TabId(1);
        let worker = Arc::new(terminal41::TerminalThread::new());
        let (mut endpoint, _pty, mut output) = super::super::tests::test_pty_with_wakeup(
            tab,
            TestTerm::new_80x24().inner,
            "printf tail; read -r line",
            worker.thread_handle.clone(),
        );
        let timeout = Duration::from_secs(5);
        let deadline = std::time::Instant::now() + timeout;
        while output.buffered_output_len() < 4 {
            assert!(
                std::time::Instant::now() < deadline,
                "PTY did not buffer the tail"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        endpoint.terminal_worker = Arc::downgrade(&worker);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recordings/stop.rec");
        let prepared = crate::output_recording::RecorderControl::prepare(path.clone()).unwrap();
        let (finished, completed) = mpsc::channel();
        let recorder = endpoint.recorder.clone();
        recorder
            .start(prepared, move |result| finished.send(result).unwrap())
            .unwrap();
        let terminal = endpoint.terminal.clone();
        let (publisher, _) = terminal41::terminal_snapshot_buffer(&mut terminal.lock());
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        assert!(run_local_action(
            &mut host,
            Action::ToggleOutputRecording,
            tab
        ));
        worker.spawn(
            "recording-toggle-test".into(),
            terminal,
            output,
            publisher,
            Box::new(|| {}),
            Box::new(move |bytes| recorder.write_chunk(bytes)),
            Box::new(|_| {}),
        );
        assert!(matches!(
            completed.recv_timeout(timeout).unwrap().end,
            crate::output_recording::RecordingEnd::Complete
        ));
        assert_eq!(std::fs::read(path).unwrap(), b"tail");
    }

    #[test]
    fn close_confirmation_requires_a_readable_presented_frame() {
        let (mut host, _) = super::super::tests::headless_host();
        let (send, events) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 2;
        }
        let tabs = vec![TabId(1), TabId(2)];
        super::super::interaction::open_close_window_confirmation(&mut host, tabs.clone());
        let enter = |host: &mut WindowHost| {
            let key = Key::Named(NamedKey::Enter);
            let physical = PhysicalKey::Code(KeyCode::Enter);
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                false,
                key.clone(),
                None,
            );
            handle_key_release(host, physical);
        };
        let acknowledge = |host: &WindowHost| {
            let state = host.render.input_state.lock();
            let geometry =
                super::super::interaction::consent_geometry(&state, host.metrics.window_size);
            state
                .history_confirmation
                .as_ref()
                .unwrap()
                .acknowledge_if_readable(geometry, Instant::now());
        };
        host.metrics.window_size = (640, 480);
        enter(&mut host);
        assert!(
            events
                .try_iter()
                .all(|event| !matches!(event, RenderEvent::CloseWindowConfirmed(_)))
        );
        acknowledge(&host);
        let stale = host
            .render
            .input_state
            .lock()
            .history_confirmation
            .clone()
            .unwrap();
        host.handle_resize(winit::dpi::PhysicalSize::new(640, 40));
        enter(&mut host);
        acknowledge(&host);
        enter(&mut host);
        assert!(
            events
                .try_iter()
                .all(|event| !matches!(event, RenderEvent::CloseWindowConfirmed(_)))
        );
        host.handle_resize(winit::dpi::PhysicalSize::new(640, 480));
        {
            let state = host.render.input_state.lock();
            let geometry =
                super::super::interaction::consent_geometry(&state, host.metrics.window_size);
            stale.acknowledge_if_readable(geometry, Instant::now());
        }
        enter(&mut host);
        assert!(
            events
                .try_iter()
                .all(|event| !matches!(event, RenderEvent::CloseWindowConfirmed(_)))
        );
        acknowledge(&host);
        enter(&mut host);
        assert!(events.try_iter().any(
            |event| matches!(event, RenderEvent::CloseWindowConfirmed(closed) if closed == tabs)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn recording_confirmation_requires_a_fresh_enter_press() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let (endpoint, _pty, mut reader) = test_pty(
            tab,
            TestTerm::new_80x24().inner,
            "stty raw -echo; printf ready; exec cat",
        );
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let mut palette = super::super::command_palette_view();
        super::super::set_command_palette_query(&mut palette, "Toggle output recording".into());
        host.render.input_state.lock().command_palette = Some(palette);

        let key = Key::Named(NamedKey::Enter);
        let physical = PhysicalKey::Code(KeyCode::Enter);
        let press = |host: &mut WindowHost, repeat| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                repeat,
                key.clone(),
                None,
            );
        };
        let size = host.metrics.window_size;
        host.metrics.window_size.1 = 40;
        press(&mut host, false);
        assert!(host.modals.recording_popup.is_none());
        assert!(host.render.input_state.lock().command_palette.is_some());
        handle_key_release(&mut host, physical);
        host.metrics.window_size = size;
        press(&mut host, false);
        assert!(host.modals.recording_popup.is_some());
        let dir = tempfile::tempdir().unwrap();
        host.modals.recording_popup = Some(RecordingPopupState::PendingStart {
            tab_id: tab,
            path: dir.path().join("test-recording"),
        });
        press(&mut host, true);
        assert!(host.modals.recording_popup.is_some());
        assert!(
            host.input.endpoints[&tab].recording_start == super::super::state::RecordingStart::Idle
        );
        handle_key_release(&mut host, physical);
        press(&mut host, false);
        assert!(host.modals.recording_popup.is_some());
        handle_key_release(&mut host, physical);
        for height in [40, size.1] {
            host.metrics.window_size.1 = height;
            {
                let state = host.render.input_state.lock();
                let geometry =
                    super::super::interaction::consent_geometry(&state, host.metrics.window_size);
                state
                    .recording_popup
                    .as_ref()
                    .unwrap()
                    .acknowledge_if_readable(geometry, state.gutter_width as f32, Instant::now());
            }
            press(&mut host, false);
            if height == 40 {
                assert!(host.modals.recording_popup.is_some());
                handle_key_release(&mut host, physical);
            }
        }
        assert!(host.modals.recording_popup.is_none());
        assert!(
            host.input.endpoints[&tab].recording_start
                == super::super::state::RecordingStart::Preparing
        );
        press(&mut host, true);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");
    }
}
