use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use clip41::ClipboardKind;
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
use terminal41::view;
use terminal41::view::ScrollTarget;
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

use super::ActionOwner;
use super::CommandPaletteArgument;
use super::CommandPaletteInvocation;
use super::DeferredEditorAction;
use super::ForwardedKey;
use super::ForwardedKeyEncoding;
use super::InputEndpoint;
use super::InputRuntime;
use super::KeyboardRuntime;
use super::LocalPasteDestination;
use super::LocalPasteTarget;
use super::PendingLocalPaste;
use super::PermissionDecision;
use super::PermissionRequest;
use super::RecordingPopupState;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::WindowMessage;
use super::accept_command_palette_selection;
use super::action_owner;
use super::cancel_confirmation;
use super::clear_terminal_selection_for_tab;
use super::close_command_palette;
use super::close_history_deletion;
use super::command_editor_config;
use super::command_editor_history_entries;
use super::command_editor_input;
use super::command_editor_input_context;
use super::command_editor_is_open_for_tab;
use super::command_editor_settings;
use super::command_editor_view;
use super::command_palette_is_open;
use super::complete_host_command_palette_selection;
use super::confirm_dialog;
use super::copy_active_selection_to_clipboard;
use super::dec_local_function_key_selector;
use super::dec_udk_selector;
use super::delete_displayed_history_entries;
use super::dismiss_recording_popup;
use super::enqueue_persistent_command_history;
use super::history_actions::HistoryDeletionScroll;
use super::history_deletion_is_open;
use super::ignored_command_editor_input_falls_through;
use super::keybindings;
use super::move_host_command_palette_selection;
use super::notify_interaction_changed;
use super::open_clear_all_history_confirmation;
use super::open_clear_directory_history_confirmation;
use super::open_command_palette;
use super::open_history_deletion;
use super::permission_key_decision;
use super::plain_control_character_key;
use super::refresh_command_editor_view_for_tab;
use super::report_unhandled_action;
use super::request_window_grid_size;
use super::scroll_host_history_deletion;
use super::send;
use super::set_command_editor_view;
use super::settle_permission_modal;
use super::show_recording_start_popup;
use super::show_toast;
use super::stop_selection_drag;
use super::toggle_command_editor;
use super::update_command_palette_query;
use super::update_history_deletion_query;
use crate::output_recording::next_recording_path;
use crate::renderer::KittyInput;
use crate::renderer::KittyKeyEventType;
use crate::renderer::KittyKeyIdentity;
use crate::renderer::RenderEvent;
use crate::renderer::ctrl_byte;
use crate::renderer::kitty_encode_ime_commit;
use crate::renderer::kitty_encode_input;
use crate::renderer::kitty_encode_press;
use crate::renderer::latin_shortcut_letter;
use crate::renderer::legacy_encode_keypad;
use crate::renderer::legacy_encode_named;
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
        let action = invocation.action;
        if run_local_command_palette_invocation(host, invocation, tab_id) {
            notify_interaction_changed(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
        } else {
            send(&mut host.render, RenderEvent::Action(action));
        }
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

fn handle_search_key(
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

fn handle_command_editor_input(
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

pub(crate) fn pending_editor_actions(
    endpoint: &mut InputEndpoint
) -> Option<&mut Vec<DeferredEditorAction>> {
    let pending = endpoint.pending_local_paste.as_mut()?;
    (pending.destination == LocalPasteDestination::Editor).then_some(&mut pending.editor_actions)
}

pub(crate) fn request_editor_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    kind: ClipboardKind,
) -> bool {
    if !command_editor_config(&host.render).enabled {
        return false;
    }
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return false;
    };
    super::adopt_shell_input(target);
    if !super::shell_editing_active(target)
        || command_editor_input_context(&target.terminal.lock()).is_none()
    {
        return false;
    }
    request_local_paste(host, tab_id, kind, LocalPasteDestination::Editor);
    true
}

pub(crate) fn request_local_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    kind: ClipboardKind,
    destination: LocalPasteDestination,
) {
    host.keyboard.rejected_paste_submit = None;
    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if endpoint.pending_local_paste.is_some() {
        reject_local_paste(
            host,
            tab_id,
            destination,
            "A clipboard read is already pending",
        );
        return;
    }
    let mut terminal = endpoint.terminal.lock();
    let destination = if destination == LocalPasteDestination::Editor
        && endpoint.hooked_shell == Some(hooks41::Shell::Fish)
        && terminal.modes.bracketed_paste
    {
        LocalPasteDestination::Terminal
    } else {
        destination
    };
    if destination == LocalPasteDestination::Terminal
        && endpoint.writer.begin_deferred_write().is_err()
    {
        drop(terminal);
        reject_local_paste(
            host,
            tab_id,
            destination,
            "Could not paste: terminal input is unavailable",
        );
        return;
    }
    let proxy = host.render.event_proxy.clone();
    let requested_at = Instant::now();
    let target = local_paste_target(&terminal, destination);
    let foreground = if destination == LocalPasteDestination::Terminal && !target.bracketed {
        endpoint.foreground.process_group()
    } else {
        None
    };
    let started = terminal.clipboard.read_text_async(kind, move |text| {
        proxy.send_tab_event(
            tab_id,
            TabMessage::LocalPasteReady {
                requested_at,
                target,
                text,
            },
        );
    });
    drop(terminal);
    if started {
        endpoint.pending_local_paste = Some(PendingLocalPaste {
            requested_at,
            destination,
            skip_submit_guard: false,
            raw_review: None,
            foreground,
            editor_actions: Vec::new(),
            search_keys: Vec::new(),
        });
    } else {
        if destination == LocalPasteDestination::Terminal {
            endpoint.writer.cancel_deferred_write();
        }
        reject_local_paste(
            host,
            tab_id,
            destination,
            "Could not paste: clipboard is busy or unavailable",
        );
    }
}

const REJECTED_PASTE_SUBMIT_WINDOW: Duration = Duration::from_millis(250);

fn arm_rejected_paste_submit(
    keyboard: &mut KeyboardRuntime,
    tab_id: TabId,
    destination: LocalPasteDestination,
) {
    if destination != LocalPasteDestination::Search {
        keyboard.rejected_paste_submit =
            Some((tab_id, Instant::now() + REJECTED_PASTE_SUBMIT_WINDOW));
    }
}

fn reject_local_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    destination: LocalPasteDestination,
    reason: &str,
) {
    if host.input.active_tab == Some(tab_id) {
        arm_rejected_paste_submit(&mut host.keyboard, tab_id, destination);
    }
    show_paste_cancellation(host, reason, false);
}

pub(crate) fn note_input_after_paste(host: &mut WindowHost) {
    host.keyboard.rejected_paste_submit = None;
    if let Some(tab_id) = host.input.active_tab
        && let Some(endpoint) = host.input.endpoints.get_mut(&tab_id)
        && let Some(pending) = endpoint.pending_local_paste.as_mut()
    {
        pending.skip_submit_guard = true;
    }
}

fn is_paste_submit_key(
    key: &Key,
    physical: PhysicalKey,
    modifiers: ModifiersState,
    editor: bool,
) -> bool {
    if modifiers.intersects(ModifiersState::ALT | ModifiersState::SUPER) {
        return false;
    }
    if matches!(key, Key::Named(NamedKey::Enter))
        || physical == PhysicalKey::Code(KeyCode::NumpadEnter)
    {
        return !(editor && modifiers.shift_key() && !modifiers.control_key());
    }
    modifiers.control_key()
        && match key {
            Key::Character(text) => {
                matches!(text.as_str(), "\r" | "\n")
                    || matches!(ctrl_byte(text), Some(b'\r' | b'\n'))
                    || matches!(latin_shortcut_letter(key, physical), Some('m' | 'j'))
            }
            _ => false,
        }
}

// Bound how long later terminal writes can wait for the clipboard.
const LOCAL_PASTE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_RAW_PASTE_REVIEW_BYTES: usize = 16 * 1024;

pub(crate) fn expire_local_pastes(
    host: &mut WindowHost,
    now: Instant,
) -> Option<Instant> {
    let mut next_deadline = None;
    let mut active_timed_out = false;
    let mut canceled_input = false;
    let mut expired_consent = false;
    for (&tab_id, endpoint) in &mut host.input.endpoints {
        let Some(pending) = &endpoint.pending_local_paste else {
            continue;
        };
        let deadline = pending.raw_review.as_ref().map_or(
            pending.requested_at + LOCAL_PASTE_TIMEOUT,
            super::permissions::RawPasteReview::deadline,
        );
        if now >= deadline
            || (pending.raw_review.is_some() && endpoint.route.exited.load(Ordering::Acquire))
        {
            expired_consent |= pending.raw_review.is_some();
            let pending = endpoint.pending_local_paste.take().unwrap();
            let canceled = cancel_pending_paste(
                endpoint,
                &pending,
                (&mut host.keyboard, &mut host.mouse),
                tab_id,
            );
            canceled_input |= canceled;
            if host.input.active_tab == Some(tab_id) {
                active_timed_out = true;
                if !pending.skip_submit_guard {
                    arm_rejected_paste_submit(&mut host.keyboard, tab_id, pending.destination);
                }
            }
        } else {
            next_deadline =
                Some(next_deadline.map_or(deadline, |next: Instant| next.min(deadline)));
        }
    }
    if expired_consent {
        super::permissions::discard_stale_raw_paste_permissions(host);
    }
    if active_timed_out || canceled_input {
        show_paste_cancellation(host, "Clipboard paste request expired", canceled_input);
    }
    next_deadline
}

fn cancel_pending_paste(
    endpoint: &mut InputEndpoint,
    pending: &PendingLocalPaste,
    devices: (&mut KeyboardRuntime, &mut super::MouseRuntime),
    tab_id: TabId,
) -> bool {
    // The queued input may submit a command that depended on the pasted text.
    match pending.destination {
        LocalPasteDestination::Terminal => {
            let canceled = endpoint.writer.cancel_deferred_write();
            discard_unforwarded_input(devices, tab_id);
            canceled
        }
        LocalPasteDestination::Editor => !pending.editor_actions.is_empty(),
        LocalPasteDestination::Search => {
            apply_search_paste(endpoint, None, pending);
            false
        }
    }
}

pub(super) fn cancel_raw_paste_on_detach(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    if let Some(endpoint) = host.input.endpoints.get_mut(&tab_id)
        && let Some(pending) = endpoint
            .pending_local_paste
            .take_if(|paste| paste.raw_review.is_some())
    {
        cancel_pending_paste(
            endpoint,
            &pending,
            (&mut host.keyboard, &mut host.mouse),
            tab_id,
        );
    }
}

fn cancel_paste_for_interrupt(
    endpoint: &mut InputEndpoint,
    devices: (&mut KeyboardRuntime, &mut super::MouseRuntime),
    tab_id: TabId,
) {
    if let Some(pending) = endpoint
        .pending_local_paste
        .take_if(|paste| paste.destination != LocalPasteDestination::Search)
    {
        cancel_pending_paste(endpoint, &pending, devices, tab_id);
    }
}

fn discard_unforwarded_input(
    (keyboard, mouse): (&mut KeyboardRuntime, &mut super::MouseRuntime),
    tab_id: TabId,
) {
    keyboard
        .forwarded_keys
        .retain(|_, key| key.tab_id != tab_id || !key.delivery.discarded());
    for owner in &mut keyboard.dec_modifier_owners {
        if owner
            .as_ref()
            .is_some_and(|press| press.tab_id == tab_id && press.delivery.discarded())
        {
            *owner = None;
        }
    }
    mouse
        .reported_presses
        .retain(|_, press| press.tab != tab_id || !press.delivery.discarded());
}

fn show_paste_cancellation(
    host: &mut WindowHost,
    reason: &str,
    canceled_input: bool,
) {
    if canceled_input {
        show_toast(host, format!("{reason}; queued input canceled"));
    } else {
        show_toast(host, reason);
    }
}

fn local_paste_target(
    terminal: &terminal41::Terminal,
    destination: LocalPasteDestination,
) -> LocalPasteTarget {
    LocalPasteTarget {
        destination,
        alternate: terminal.on_alt_screen(),
        bracketed: terminal.modes.bracketed_paste,
        phase: terminal.metadata.shell_integration_phase,
        prompt: terminal.shell_prompt_id(),
    }
}

pub(crate) fn finish_local_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    requested_at: Instant,
    target: LocalPasteTarget,
    text: Option<String>,
) {
    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if endpoint.pending_local_paste.as_ref().is_none_or(|pending| {
        pending.requested_at != requested_at
            || pending.destination != target.destination
            || pending.raw_review.is_some()
    }) {
        return;
    }
    let mut pending = endpoint.pending_local_paste.take().unwrap();
    let exited = target.destination != LocalPasteDestination::Search
        && endpoint.route.exited.load(Ordering::Acquire);
    let active = host.input.active_tab == Some(tab_id);
    let result = if exited {
        Err("Paste canceled because the child process exited")
    } else if !active {
        Err("Paste canceled because the tab is no longer active")
    } else if requested_at.elapsed() >= LOCAL_PASTE_TIMEOUT {
        Err("Clipboard paste request expired")
    } else if let Some(text) = text.filter(|text| !text.is_empty()) {
        match target.destination {
            LocalPasteDestination::Search => {
                apply_search_paste(endpoint, Some(&text), &pending);
                Ok(())
            }
            LocalPasteDestination::Editor => {
                if local_paste_target(&endpoint.terminal.lock(), target.destination) != target {
                    Err("Paste canceled because the terminal state changed")
                } else {
                    match super::insert_command_editor_text(host, tab_id, text) {
                        Ok(true) => {
                            replay_editor_actions(host, tab_id, target, pending.editor_actions);
                            return;
                        }
                        Ok(false) => Err("Paste canceled because the command editor closed"),
                        Err(reason) => Err(reason),
                    }
                }
            }
            LocalPasteDestination::Terminal if !target.bracketed && text.contains(['\r', '\n']) => {
                if text.len() > MAX_RAW_PASTE_REVIEW_BYTES {
                    Err("Multiline paste is too large to review without bracketed paste")
                } else if !raw_paste_target_matches(endpoint, target, pending.foreground) {
                    Err("Paste canceled because the terminal state changed")
                } else {
                    pending.raw_review =
                        Some(super::permissions::RawPasteReview::new(requested_at));
                    endpoint.pending_local_paste = Some(pending);
                    super::request_permission(
                        host,
                        tab_id,
                        PermissionRequest::RawPaste {
                            requested_at,
                            target,
                            text,
                        },
                    );
                    return;
                }
            }
            LocalPasteDestination::Terminal => finish_terminal_paste(endpoint, target, &text, None),
        }
    } else {
        Err("Clipboard paste returned no text")
    };
    if let Err(reason) = result {
        let endpoint = host.input.endpoints.get_mut(&tab_id).unwrap();
        let canceled = cancel_pending_paste(
            endpoint,
            &pending,
            (&mut host.keyboard, &mut host.mouse),
            tab_id,
        );
        if active && !exited && !pending.skip_submit_guard {
            arm_rejected_paste_submit(&mut host.keyboard, tab_id, pending.destination);
        }
        if !exited || canceled {
            show_paste_cancellation(host, reason, canceled);
        }
    }
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

pub(super) fn raw_paste_pending(
    input: &InputRuntime,
    tab_id: TabId,
    requested_at: Instant,
) -> bool {
    input.endpoints.get(&tab_id).is_some_and(|endpoint| {
        endpoint
            .pending_local_paste
            .as_ref()
            .is_some_and(|pending| {
                pending.raw_review.is_some() && pending.requested_at == requested_at
            })
    })
}

pub(super) fn raw_paste_target_matches(
    endpoint: &InputEndpoint,
    target: LocalPasteTarget,
    foreground: Option<u32>,
) -> bool {
    let terminal = endpoint.terminal.lock();
    local_paste_target(&terminal, LocalPasteDestination::Terminal) == target
        && !endpoint.route.exited.load(Ordering::Acquire)
        && endpoint.foreground.process_group() == foreground
}

fn resolve_raw_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    requested_at: Instant,
    target: LocalPasteTarget,
    text: &str,
    decision: PermissionDecision,
) {
    if !raw_paste_pending(&host.input, tab_id, requested_at) {
        return;
    }
    let active = host.input.active_tab == Some(tab_id);
    let endpoint = host.input.endpoints.get_mut(&tab_id).unwrap();
    let pending = endpoint.pending_local_paste.take().unwrap();
    let devices = (&mut host.keyboard, &mut host.mouse);
    let result = if decision == PermissionDecision::Deny {
        Err("Multiline paste canceled")
    } else if Instant::now() >= pending.raw_review.as_ref().unwrap().deadline() {
        Err("Clipboard paste request expired")
    } else if !active
        || host.input.closing_tabs.contains(&tab_id)
        || host.input.pending_tab_focus.is_some()
    {
        Err("Paste canceled because the terminal state changed")
    } else {
        finish_terminal_paste(endpoint, target, text, Some(pending.foreground))
    };
    if let Err(reason) = result {
        let canceled = cancel_pending_paste(endpoint, &pending, devices, tab_id);
        if active {
            arm_rejected_paste_submit(&mut host.keyboard, tab_id, pending.destination);
            show_paste_cancellation(host, reason, canceled);
        }
    }
}

fn finish_terminal_paste(
    endpoint: &mut InputEndpoint,
    target: LocalPasteTarget,
    text: &str,
    consent_foreground: Option<Option<u32>>,
) -> Result<(), &'static str> {
    super::shell_editing::invalidate_shell_submission(endpoint);
    let mut terminal = endpoint.terminal.lock();
    if local_paste_target(&terminal, target.destination) != target
        || consent_foreground.is_some_and(|group| {
            endpoint.route.exited.load(Ordering::Acquire)
                || endpoint.foreground.process_group() != group
        })
    {
        return Err("Paste canceled because the terminal state changed");
    }
    let bytes = apply_host_input(
        &mut terminal,
        HostInput::PasteText {
            text,
            mode: terminal41::PasteMode::Terminal,
        },
    )
    .host_bytes;
    if bytes.is_empty() {
        return Err("Clipboard paste contained no usable text");
    }
    endpoint
        .writer
        .finish_deferred_paste(&bytes, target.bracketed)
        .map_err(|_| "Could not paste: terminal input is full or closed; queued input canceled")?;
    reset_viewport_and_invalidate(&mut terminal);
    drop(terminal);
    super::shell_editing::suspend_shell_editing_at(endpoint, target.prompt);
    unpark_thread_if_started(&endpoint.terminal_thread);
    Ok(())
}

fn apply_search_paste(
    endpoint: &InputEndpoint,
    text: Option<&str>,
    pending: &PendingLocalPaste,
) {
    let mut terminal = endpoint.terminal.lock();
    if !search_active(&terminal.search) {
        return;
    }
    if let Some(text) = text {
        terminal.update_search(SearchAction::Append(text));
    }
    for (key, modifiers) in &pending.search_keys {
        handle_search_key(&mut terminal, key, *modifiers);
    }
}

fn replay_editor_actions(
    host: &mut WindowHost,
    tab_id: TabId,
    target: LocalPasteTarget,
    actions: Vec<DeferredEditorAction>,
) {
    let mut actions = actions.into_iter();
    while let Some(action) = actions.next() {
        if local_paste_target(
            &host.input.endpoints[&tab_id].terminal.lock(),
            target.destination,
        ) != target
        {
            show_toast(
                host,
                "Queued editor actions canceled because the terminal state changed",
            );
            break;
        }
        let result = match action {
            DeferredEditorAction::Key {
                key,
                modifiers,
                ime,
                produced_text,
            } => handle_command_editor_input(
                host,
                tab_id,
                &key,
                modifiers,
                ime,
                produced_text.as_ref(),
                false,
            ),
            DeferredEditorAction::Paste(text) => {
                super::insert_command_editor_text(host, tab_id, text)
            }
        };
        match result {
            Ok(true) if super::shell_editing_active(&host.input.endpoints[&tab_id]) => {}
            Ok(false) => {
                show_toast(
                    host,
                    "Queued input canceled: a key requires native shell editing",
                );
                break;
            }
            Ok(true) => {
                if actions.len() != 0 {
                    show_toast(
                        host,
                        "Queued editor actions canceled after leaving the editor",
                    );
                }
                break;
            }
            Err(error) => {
                show_paste_cancellation(host, error, actions.len() != 0);
                break;
            }
        }
    }
}

pub(crate) fn run_local_action(
    host: &mut WindowHost,
    action: Action,
    tab_id: TabId,
) -> bool {
    // Render-owned actions are forwarded by the caller. Checking ownership
    // here rather than listing them in the match below means adding an action
    // cannot silently land in a do-nothing arm on both threads.
    if action_owner(action) == ActionOwner::Render {
        return false;
    }
    if action == Action::NewTab {
        open_tab_in_current_directory(host);
        return true;
    }
    if matches!(action, Action::NextTab | Action::PrevTab) {
        let destination = {
            let state = host.render.input_state.lock();
            let tabs = &state.tab_order;
            tabs.iter().position(|id| *id == tab_id).map(|idx| {
                let offset = if action == Action::NextTab {
                    1
                } else {
                    tabs.len() - 1
                };
                tabs[(idx + offset) % tabs.len()]
            })
        };
        if let Some(id) = destination.filter(|id| *id != tab_id) {
            super::events::select_input_tab(host, id);
        }
        return true;
    }
    if matches!(action, Action::Copy) {
        stop_selection_drag(&mut host.mouse);
    }
    if action == Action::OpenCommandPalette {
        open_command_palette(host);
        return true;
    }
    if action == Action::ToggleCommandEditor {
        toggle_command_editor(host);
        return true;
    }
    if matches!(action, Action::MoveTabToNewWindow | Action::MoveTabToWindow) {
        let message = match action {
            Action::MoveTabToNewWindow => {
                WindowMessage::MoveTab(tab_id, super::TabDestination::NewWindow(None))
            }
            _ => WindowMessage::PickTabDestination(tab_id),
        };
        host.render.event_proxy.send_event(message);
        return true;
    }
    if action == Action::ClearAllHistory {
        open_clear_all_history_confirmation(host);
        return true;
    }
    if action == Action::ClearDirectoryHistory {
        open_clear_directory_history_confirmation(host, tab_id);
        return true;
    }
    if action == Action::CloseActiveTab {
        super::events::request_close_tab(host, tab_id);
        return true;
    }
    if action == Action::ClearHistoryEntries {
        open_history_deletion(host);
        return true;
    }
    if action == Action::Copy {
        let editor_open = command_editor_is_open_for_tab(&host.render, tab_id);
        copy_active_selection_to_clipboard(
            host,
            tab_id,
            ClipboardKind::Clipboard,
            false,
            editor_open,
        );
        return true;
    }
    if action == Action::Paste {
        let kind = ClipboardKind::Clipboard;
        let find_open = host
            .input
            .endpoints
            .get(&tab_id)
            .is_some_and(|endpoint| search_active(&endpoint.terminal.lock().search));
        if find_open {
            request_local_paste(host, tab_id, kind, LocalPasteDestination::Search);
        } else if !request_editor_paste(host, tab_id, kind) {
            request_local_paste(host, tab_id, kind, LocalPasteDestination::Terminal);
        }
        return true;
    }
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return true;
    };
    match action {
        Action::ScrollPageUp => {
            let mut terminal = target.terminal.lock();
            let rows = terminal.viewport().rows;
            terminal.scroll_viewport_up(rows);
            true
        }
        Action::ScrollPageDown => {
            let mut terminal = target.terminal.lock();
            let rows = terminal.viewport().rows;
            terminal.scroll_viewport_down(rows);
            true
        }
        Action::Copy => true,
        Action::OpenSearch => {
            host.keyboard
                .local_keys
                .retain(|_, owner| *owner != super::LocalKeyOwner::Find(tab_id));
            if target
                .pending_local_paste
                .as_ref()
                .is_some_and(|pending| pending.destination == LocalPasteDestination::Search)
            {
                target.pending_local_paste = None;
            }
            let mut terminal = target.terminal.lock();
            terminal.update_search(SearchAction::Open);
            true
        }
        Action::ScrollPrevPrompt => {
            let mut terminal = target.terminal.lock();
            terminal.scroll_to(ScrollTarget::PreviousPrompt);
            true
        }
        Action::ScrollNextPrompt => {
            let mut terminal = target.terminal.lock();
            terminal.scroll_to(ScrollTarget::NextPrompt);
            true
        }
        Action::JumpToPreviousFailed => {
            let mut terminal = target.terminal.lock();
            terminal.scroll_to(ScrollTarget::PreviousFailedCommand);
            true
        }
        Action::JumpToPreviousCommand => {
            let mut terminal = target.terminal.lock();
            terminal.scroll_to(ScrollTarget::PreviousCommand);
            true
        }
        Action::JumpToPreviousSuccessful => {
            let mut terminal = target.terminal.lock();
            terminal.scroll_to(ScrollTarget::PreviousSuccessfulCommand);
            true
        }
        Action::OpenWindow => {
            let launch = launch_from_endpoint(target, None);
            host.render
                .event_proxy
                .send_event(WindowMessage::OpenWindow(launch));
            true
        }
        Action::ToggleOutputRecording => {
            if target.recording_start == super::state::RecordingStart::Canceled {
                show_toast(host, "Waiting for canceled recording setup to finish");
            } else if target.recording_start == super::state::RecordingStart::Preparing {
                show_toast(host, "Preparing output recording");
            } else if let Some(recording) = target.recorder.begin_finish() {
                recording.drain(target.terminal_worker.upgrade().as_deref());
                show_toast(host, "Finishing output recording");
            } else if target.route.exited.load(Ordering::Acquire)
                || target.route.output_drained.load(Ordering::Acquire)
            {
                show_toast(host, "Terminal output has closed");
            } else if let Some(path) = next_recording_path() {
                show_recording_start_popup(host, tab_id, path);
            } else {
                show_toast(host, "No cache directory is available for the recording");
            }
            true
        }
        Action::CycleEmojiCompatibility => {
            let mode = target.terminal.lock().cycle_emoji_compatibility_mode();
            info!("emoji compatibility mode: {}", mode.label());
            show_toast(host, format!("Emoji compatibility: {}", mode.label()));
            true
        }
        // Window-owned but without a handler yet. Reported rather than
        // forwarded: the render thread does not own it either, so passing it
        // on would only produce a second report there.
        unhandled => {
            report_unhandled_action(unhandled, ActionOwner::Window);
            true
        }
    }
}

pub(crate) fn run_local_command_palette_invocation(
    host: &mut WindowHost,
    invocation: CommandPaletteInvocation,
    tab_id: TabId,
) -> bool {
    match invocation.argument {
        Some(CommandPaletteArgument::WorkingDirectory(argument))
            if matches!(invocation.action, Action::NewTab | Action::OpenWindow) =>
        {
            let Some(endpoint) = host.input.endpoints.get(&tab_id) else {
                show_toast(host, "The tab for this command is no longer available");
                return true;
            };
            let launch = launch_from_endpoint(endpoint, Some(argument));
            if invocation.action == Action::OpenWindow {
                host.render
                    .event_proxy
                    .send_event(WindowMessage::OpenWindow(launch));
            } else {
                super::events::queue_input_tab(host, launch);
            }
            true
        }
        None => run_local_action(host, invocation.action, tab_id),
        Some(_) => {
            warn!(
                "command-palette: unsupported argument for {:?}",
                invocation.action
            );
            true
        }
    }
}

pub(crate) fn open_tab_in_current_directory(host: &mut WindowHost) {
    super::events::open_input_tab(host);
}

pub(crate) fn launch_from_endpoint(
    target: &super::InputEndpoint,
    argument: Option<String>,
) -> crate::session::SessionLaunch {
    crate::session::SessionLaunch {
        environment: target.shell_history.environment.clone(),
        umask: target.launch_umask,
        directory_source: Some(crate::session::LaunchDirectorySource {
            foreground: target.foreground.clone(),
            reported: target
                .terminal
                .lock()
                .local_reported_directory()
                .map(std::path::Path::to_owned),
            initial: target.shell_history.directory.clone(),
            home: super::session_completion_home(target),
            argument,
        }),
    }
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

fn handle_key_press(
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
        if run_local_action(host, action, active_tab_id) {
            notify_interaction_changed(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
        } else {
            send(&mut host.render, RenderEvent::Action(action));
        }
        return;
    }

    // Let local handlers process their repeats, but do not send an orphan
    // terminal repeat when no forwarded press owns the physical key.
    if repeat {
        return;
    }

    let Some(target) = host.input.endpoints.get_mut(&active_tab_id) else {
        return;
    };
    let interrupt = plain_control_character_key(local_key, modifiers, "c");

    if let Some(selector) = dec_udk_selector(&key, host.keyboard.modifiers) {
        let bytes = { target.terminal.lock().user_defined_key(selector) };
        if let Some(bytes) = bytes {
            super::shell_editing::invalidate_shell_submission_for_input(target, &bytes);
            let delivery = match target.writer.write_tracked(&bytes) {
                Ok(delivery) => delivery,
                Err(error) => {
                    show_pty_input_error(host, error);
                    return;
                }
            };
            super::handoff_shell_input(target, &bytes);
            reset_viewport_and_invalidate(&mut target.terminal.lock());
            record_forwarded_key(
                &mut host.keyboard,
                physical,
                active_tab_id,
                delivery,
                ForwardedKeyEncoding::Sequence(bytes),
                None,
            );
            notify_interaction_changed(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
            return;
        }
    }

    if let Some(selector) = dec_local_function_key_selector(&key, host.keyboard.modifiers) {
        let control = { target.terminal.lock().local_function_key_control(selector) };
        match control {
            Some(terminal41::LocalFunctionKeyControl::Local)
            | Some(terminal41::LocalFunctionKeyControl::Disabled) => {
                notify_interaction_changed(
                    &host.input,
                    &mut host.render,
                    &host.startup,
                    host.window.as_ref(),
                );
                return;
            }
            Some(terminal41::LocalFunctionKeyControl::SendSequence) | None => {}
        }
    }

    let (kitty_flags, app_cursor_keys, app_keypad, c1_mode, newline_mode, vt52_mode) = {
        let terminal = target.terminal.lock();
        (
            terminal.kitty_keyboard.current(),
            view::app_cursor_keys(terminal.active()),
            view::app_keypad(terminal.active()),
            terminal.modes.c1_mode,
            terminal.modes.newline_mode,
            terminal.modes.vt52_mode,
        )
    };
    let native_key = native_text.map(|text| Key::Character(text.into()));
    let mut kitty_input = KittyInput {
        key: &key,
        key_without_modifiers: &key_without_modifiers,
        text: text_with_all_modifiers.as_deref(),
        location,
        physical,
        modifiers: kitty_modifiers,
        lock_keys: host.keyboard.lock_keys,
        event_type: KittyKeyEventType::Press,
    };
    if let Some(native_key) = &native_key {
        kitty_input = kitty_input.with_native_option(native_key);
    }
    if !vt52_mode
        && let Some((bytes, release_identity)) =
            kitty_encode_press(kitty_input, kitty_flags, c1_mode)
    {
        // Releases never include associated text: CSI, up to three Unicode
        // key codes, modifiers and the event type fit within this bound.
        let release_bytes = if release_identity.is_some() { 64 } else { 0 };
        let result = if interrupt {
            super::shell_editing::invalidate_shell_submission_for_input(target, &bytes);
            let result = target.writer.write_interrupt(&bytes, release_bytes);
            if result.is_ok() {
                super::shell_editing::discard_interrupted_editor_paste(target);
            }
            discard_unforwarded_input((&mut host.keyboard, &mut host.mouse), active_tab_id);
            result.map(|reservation| (pty_pipe41::InputDelivery::default(), reservation))
        } else {
            let reservation = if release_bytes != 0 {
                target.writer.reserve_write(release_bytes).map(Some)
            } else {
                Ok(None)
            };
            reservation.and_then(|reservation| {
                super::shell_editing::invalidate_shell_submission_for_input(target, &bytes);
                let delivery = target.writer.write_tracked(&bytes)?;
                Ok((delivery, reservation))
            })
        };
        let (delivery, release) = match result {
            Ok((delivery, reservation)) => (delivery, release_identity.zip(reservation)),
            Err(error) => {
                show_pty_input_error(host, error);
                return;
            }
        };
        super::handoff_shell_input(target, &bytes);
        reset_viewport_and_invalidate(&mut target.terminal.lock());
        record_forwarded_key(
            &mut host.keyboard,
            physical,
            active_tab_id,
            delivery,
            ForwardedKeyEncoding::Terminal {
                key: key.clone(),
                key_without_modifiers: key_without_modifiers.clone(),
                location,
                native_option: native_key.is_some(),
            },
            release,
        );
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
        return;
    }

    let ctrl_c_started = (cfg!(feature = "testonly-perf-ctrl-c")
        && !target.route.output_drained.load(Ordering::Acquire)
        && host.keyboard.modifiers.control_key()
        && match &key {
            Key::Character(c) => ctrl_byte(c).or_else(|| {
                let letter = latin_shortcut_letter(&key, physical)?;
                Some(letter as u8 - b'a' + 1)
            }),
            Key::Named(NamedKey::Space) => Some(0x00),
            _ => None,
        } == Some(0x03))
    .then(Instant::now);

    let bytes = legacy_encode_key(
        native_key.as_ref().unwrap_or(&key),
        text_with_all_modifiers.as_deref(),
        location,
        physical,
        text_modifiers,
        app_cursor_keys,
        app_keypad,
        host.keyboard
            .lock_keys
            .contains(terminal41::KittyKeys::NUM_LOCK),
        c1_mode,
        newline_mode,
        vt52_mode,
    );

    if let Some(bytes) = bytes {
        super::shell_editing::invalidate_shell_submission_for_input(target, &bytes);
        let result = crate::perf_ctrl_c::record_ctrl_c_write(active_tab_id, ctrl_c_started, || {
            if interrupt {
                let result = target.writer.write_interrupt(&bytes, 0);
                if result.is_ok() {
                    super::shell_editing::discard_interrupted_editor_paste(target);
                }
                discard_unforwarded_input((&mut host.keyboard, &mut host.mouse), active_tab_id);
                result.map(|_| pty_pipe41::InputDelivery::default())
            } else {
                target.writer.write_tracked(&bytes)
            }
        });
        let delivery = match result {
            Ok(delivery) => delivery,
            Err(error) => {
                show_pty_input_error(host, error);
                return;
            }
        };
        super::handoff_shell_input(target, &bytes);
        reset_viewport_and_invalidate(&mut target.terminal.lock());
        record_forwarded_key(
            &mut host.keyboard,
            physical,
            active_tab_id,
            delivery,
            ForwardedKeyEncoding::Terminal {
                key: key.clone(),
                key_without_modifiers: key_without_modifiers.clone(),
                location,
                native_option: native_key.is_some(),
            },
            None,
        );
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
    }
}

fn show_pty_input_error(
    host: &mut WindowHost,
    error: std::io::Error,
) {
    let message = if error.kind() == std::io::ErrorKind::WouldBlock {
        "Terminal input was dropped: the queue is full"
    } else {
        "Terminal input was dropped: the writer is closed"
    };
    show_toast(host, message);
}

pub(crate) fn handle_key_release(
    host: &mut WindowHost,
    physical: PhysicalKey,
) {
    host.keyboard.local_keys.remove(&physical);
    let Some(forwarded) = host.keyboard.forwarded_keys.remove(&physical) else {
        return;
    };
    if forwarded.delivery.discarded() {
        return;
    }
    let Some((identity, reservation)) = forwarded.release else {
        return;
    };
    let ForwardedKeyEncoding::Terminal {
        key, native_option, ..
    } = forwarded.encoding
    else {
        return;
    };
    let tab_id = forwarded.tab_id;
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let c1_mode = {
        let terminal = target.terminal.lock();
        if terminal.modes.vt52_mode
            || !terminal
                .kitty_keyboard
                .current()
                .contains(terminal41::KittyFlags::REPORT_EVENT_TYPES)
        {
            return;
        }
        terminal.modes.c1_mode
    };
    let mut modifiers = kitty_event_modifiers(&key, &host.keyboard);
    if native_option {
        modifiers.remove(ModifiersState::ALT);
    }
    let bytes = identity.release(modifiers, host.keyboard.lock_keys, c1_mode);
    if let Err(error) =
        target
            .writer
            .write_reserved_followup(&forwarded.delivery, reservation, &bytes)
    {
        show_pty_input_error(host, error);
        return;
    }
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

fn record_forwarded_key(
    keyboard: &mut KeyboardRuntime,
    physical: PhysicalKey,
    tab_id: TabId,
    delivery: pty_pipe41::InputDelivery,
    encoding: ForwardedKeyEncoding,
    release: Option<(KittyKeyIdentity, pty_pipe41::WriteReservation)>,
) {
    keyboard.forwarded_keys.insert(
        physical,
        ForwardedKey {
            tab_id,
            delivery,
            encoding,
            release,
        },
    );
}

fn forward_recorded_repeat(
    host: &mut WindowHost,
    physical: PhysicalKey,
    current_key: &Key,
    current_text: Option<&str>,
) {
    let forwarded = &host.keyboard.forwarded_keys[&physical];
    if forwarded.delivery.discarded() {
        return;
    }
    let Some(target) = host.input.endpoints.get_mut(&forwarded.tab_id) else {
        return;
    };
    if !target.terminal.lock().modes.decarm {
        return;
    }
    let bytes = match &forwarded.encoding {
        ForwardedKeyEncoding::Sequence(bytes) => Some(bytes.clone()),
        ForwardedKeyEncoding::Terminal {
            key: press_key,
            key_without_modifiers,
            location,
            native_option,
        } => {
            let (flags, app_cursor_keys, app_keypad, c1_mode, newline_mode, vt52_mode) = {
                let terminal = target.terminal.lock();
                (
                    terminal.kitty_keyboard.current(),
                    view::app_cursor_keys(terminal.active()),
                    view::app_keypad(terminal.active()),
                    terminal.modes.c1_mode,
                    terminal.modes.newline_mode,
                    terminal.modes.vt52_mode,
                )
            };
            let key = forwarded_logical_key(press_key, current_key);
            let modifiers = kitty_event_modifiers(key, &host.keyboard);
            let native_text =
                native_option_text(key, key_without_modifiers, current_text, modifiers);
            let native_key = native_text.map(|text| Key::Character(text.into()));
            let mut kitty_input = KittyInput {
                key,
                key_without_modifiers,
                text: current_text,
                location: *location,
                physical,
                modifiers,
                lock_keys: host.keyboard.lock_keys,
                event_type: KittyKeyEventType::Repeat,
            };
            if let Some(native_key) = &native_key {
                kitty_input = kitty_input.with_native_option(native_key);
            }
            let encoded = if vt52_mode {
                None
            } else if flags.contains(terminal41::KittyFlags::REPORT_EVENT_TYPES)
                && let Some((identity, _)) = &forwarded.release
            {
                let modifiers = if *native_option {
                    modifiers - ModifiersState::ALT
                } else {
                    kitty_input.modifiers
                };
                Some(identity.repeat(
                    modifiers,
                    kitty_input.lock_keys,
                    kitty_input.text,
                    flags,
                    c1_mode,
                ))
            } else {
                kitty_encode_input(kitty_input, flags, c1_mode)
            };
            encoded.or_else(|| {
                legacy_encode_key(
                    native_key.as_ref().unwrap_or(key),
                    current_text,
                    *location,
                    physical,
                    if native_key.is_some() {
                        modifiers - ModifiersState::ALT
                    } else {
                        modifiers
                    },
                    app_cursor_keys,
                    app_keypad,
                    host.keyboard
                        .lock_keys
                        .contains(terminal41::KittyKeys::NUM_LOCK),
                    c1_mode,
                    newline_mode,
                    vt52_mode,
                )
            })
        }
    };
    let Some(bytes) = bytes else {
        return;
    };
    super::shell_editing::invalidate_shell_submission_for_input(target, &bytes);
    let written =
        target
            .writer
            .write_followup(&forwarded.delivery, &bytes, forwarded.release.is_some());
    if let Err(error) = written {
        show_pty_input_error(host, error);
        return;
    }
    super::handoff_shell_input(target, &bytes);
    reset_viewport_and_invalidate(&mut target.terminal.lock());
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

fn forwarded_logical_key<'a>(
    press_key: &'a Key,
    current_key: &'a Key,
) -> &'a Key {
    if matches!(press_key, Key::Character(_)) && matches!(current_key, Key::Character(_)) {
        current_key
    } else {
        press_key
    }
}

fn legacy_encode_key(
    key: &Key,
    text: Option<&str>,
    location: winit::keyboard::KeyLocation,
    physical: PhysicalKey,
    modifiers: ModifiersState,
    app_cursor_keys: bool,
    app_keypad: bool,
    num_lock: bool,
    c1_mode: terminal41::C1Mode,
    newline_mode: bool,
    vt52_mode: bool,
) -> Option<Vec<u8>> {
    if let Some(bytes) = legacy_encode_keypad(
        key, location, physical, modifiers, app_keypad, num_lock, c1_mode, vt52_mode,
    ) {
        return Some(bytes);
    }

    if modifiers.control_key() {
        let byte = match key {
            Key::Character(c) => ctrl_byte(c).or_else(|| {
                let letter = latin_shortcut_letter(key, physical)?;
                Some(letter as u8 - b'a' + 1)
            }),
            Key::Named(NamedKey::Space) => Some(0x00),
            _ => None,
        };
        if let Some(byte) = byte {
            return Some(if modifiers.alt_key() {
                vec![0x1b, byte]
            } else {
                vec![byte]
            });
        }
    }

    match key {
        Key::Character(c) => {
            if modifiers.alt_key() {
                let mut bytes = vec![0x1b];
                bytes.extend_from_slice(c.as_bytes());
                Some(bytes)
            } else {
                let text = if modifiers.intersects(ModifiersState::CONTROL | ModifiersState::SUPER)
                    || location == KeyLocation::Numpad
                {
                    c.as_str()
                } else {
                    text.unwrap_or(c)
                };
                Some(text.as_bytes().to_vec())
            }
        }
        Key::Named(named) => {
            if cfg!(target_os = "linux")
                && *named == NamedKey::Space
                && !modifiers.intersects(
                    ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER,
                )
                && let Some(composed) = text.filter(|text| {
                    !text.is_empty() && *text != " " && !text.chars().any(char::is_control)
                })
            {
                return Some(composed.as_bytes().to_vec());
            }
            let mut bytes =
                legacy_encode_named(*named, modifiers, app_cursor_keys, c1_mode, vt52_mode)?;
            if newline_mode
                && *named == NamedKey::Enter
                && location != KeyLocation::Numpad
                && physical != PhysicalKey::Code(KeyCode::NumpadEnter)
            {
                bytes.push(b'\n');
            }
            Some(bytes)
        }
        Key::Unidentified(_)
            if modifiers
                .intersection(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER)
                .is_empty()
                && location != KeyLocation::Numpad =>
        {
            text.filter(|text| !text.is_empty())
                .map(|text| text.as_bytes().to_vec())
        }
        _ => None,
    }
}

fn kitty_event_modifiers(
    key: &Key,
    keyboard: &KeyboardRuntime,
) -> ModifiersState {
    let physical = keyboard.physical_modifiers.modifiers();
    let mut modifiers = keyboard.modifiers | physical;
    let Key::Named(named) = key else {
        return modifiers;
    };
    let family = match named {
        NamedKey::Shift => Some(ModifiersState::SHIFT),
        NamedKey::Control => Some(ModifiersState::CONTROL),
        NamedKey::Alt => Some(ModifiersState::ALT),
        NamedKey::Super => Some(ModifiersState::SUPER),
        _ => None,
    };
    if let Some(family) = family {
        modifiers.set(family, physical.contains(family));
    }
    modifiers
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
enum InputSource {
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

fn native_option_text<'a>(
    key: &'a Key,
    key_without_modifiers: &Key,
    text: Option<&'a str>,
    modifiers: ModifiersState,
) -> Option<&'a str> {
    if !cfg!(target_os = "macos")
        || !modifiers.alt_key()
        || modifiers.intersects(ModifiersState::CONTROL | ModifiersState::SUPER)
        || !matches!(key, Key::Character(_) | Key::Named(NamedKey::Space))
    {
        return None;
    }
    let base = key_without_modifiers.to_text()?;
    let text = text.or_else(|| key.to_text())?;
    (!text.is_empty()
        && !text.chars().any(char::is_control)
        && text.to_lowercase() != base.to_lowercase())
    .then_some(text)
}

/// Returns the terminal target only when no local owner consumed the input.
fn route_local_input(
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
    if search_active(&target.terminal.lock().search)
        && search_action.is_some()
        && let Some(pending) = target.pending_local_paste.as_mut()
        && pending.destination == LocalPasteDestination::Search
    {
        if closes_search {
            let pending = target.pending_local_paste.take().unwrap();
            apply_search_paste(target, None, &pending);
        } else {
            pending.search_keys.push((field_key.clone(), modifiers));
            return None;
        }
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
    if plain_control_character_key(key, modifiers, "c") {
        let awaiting_consent = target
            .pending_local_paste
            .as_ref()
            .is_some_and(|paste| paste.raw_review.is_some());
        cancel_paste_for_interrupt(target, (&mut host.keyboard, &mut host.mouse), tab_id);
        if awaiting_consent {
            super::permissions::discard_stale_raw_paste_permissions(host);
        }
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
    use std::path::PathBuf;

    use terminal41::test_support::TestTerm;

    use super::*;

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

    #[test]
    fn legacy_input_preserves_both_characters_of_uncombined_key_text() {
        let encode = |modifiers| {
            legacy_encode_key(
                &Key::Character("x".into()),
                Some("\u{00b4}x"),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::KeyX),
                modifiers,
                false,
                false,
                false,
                terminal41::C1Mode::SevenBit,
                false,
                false,
            )
            .unwrap()
        };
        assert_eq!(encode(ModifiersState::empty()), "\u{00b4}x".as_bytes());
        assert_eq!(encode(ModifiersState::ALT), b"\x1bx");
        assert_eq!(encode(ModifiersState::CONTROL), b"\x18");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn legacy_space_distinguishes_compose_text_from_literal_and_modified_space() {
        use ModifiersState as M;

        let encode = |text, modifiers| {
            legacy_encode_key(
                &Key::Named(NamedKey::Space),
                text,
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::Space),
                modifiers,
                false,
                false,
                false,
                terminal41::C1Mode::SevenBit,
                false,
                false,
            )
            .unwrap()
        };
        assert_eq!(encode(Some("^"), M::empty()), b"^");
        assert_eq!(encode(Some("´"), M::empty()), "´".as_bytes());
        assert_eq!(encode(Some("e\u{301}"), M::SHIFT), "e\u{301}".as_bytes());
        for text in [None, Some(""), Some(" "), Some("\0"), Some("\x1b[")] {
            assert_eq!(encode(text, M::empty()), b" ");
        }
        assert_eq!(encode(Some(" "), M::SHIFT), b" ");
        assert_eq!(encode(Some("´"), M::SUPER), b" ");
        assert_eq!(encode(Some("´"), M::ALT), b"\x1b ");
        assert_eq!(encode(Some("\0"), M::CONTROL), b"\0");
        assert_eq!(encode(Some("´"), M::CONTROL | M::ALT), b"\x1b\0");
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

    #[cfg(target_os = "macos")]
    #[test]
    fn native_option_distinguishes_produced_text_from_shortcuts() {
        use ModifiersState as M;

        let base = Key::Character("a".into());
        let space = Key::Named(NamedKey::Space);
        let key = Key::Character("Å".into());
        assert_eq!(
            native_option_text(&key, &base, Some("Å"), M::ALT | M::SHIFT),
            Some("Å")
        );
        assert_eq!(
            native_option_text(&space, &space, Some("\u{a0}"), M::ALT),
            Some("\u{a0}")
        );
        assert_eq!(native_option_text(&base, &base, Some("a"), M::ALT), None);
        assert_eq!(
            native_option_text(&base, &base, Some("\u{1}"), M::ALT),
            None
        );
        for modifier in [M::CONTROL, M::SUPER] {
            assert_eq!(
                native_option_text(&key, &base, Some("Å"), M::ALT | modifier),
                None
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_option_text_reaches_the_pty_and_keeps_kitty_key_identity() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        for (query, expected) in [
            (b"\x1b[>3u".as_slice(), "ååa|".as_bytes()),
            (
                b"\x1b[>31u",
                b"\x1b[229::97;1:1;229u\x1b[229::97;1:2;229u\x1b[229::97;1:2;97u\x1b[229::97;1:3u|",
            ),
        ] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.process(query);
            let (endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let physical = PhysicalKey::Code(KeyCode::KeyA);
            for (modifiers, repeat, text) in [
                (ModifiersState::ALT, false, "å"),
                (ModifiersState::ALT, true, "å"),
                (ModifiersState::empty(), true, "a"),
            ] {
                handle_modifiers_changed(&mut host, modifiers);
                handle_key_press(
                    &mut host,
                    Key::Character(text.into()),
                    KeyLocation::Standard,
                    physical,
                    repeat,
                    Key::Character("a".into()),
                    Some(text.into()),
                );
            }
            handle_modifiers_changed(&mut host, ModifiersState::ALT);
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
    fn kitty_repeats_a_modified_key_with_current_modifiers() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        for (query, disable_events, expected) in [
            (
                b"\x1b[>3u".as_slice(),
                false,
                b"\x1b[97;5:1u\x1b[97;2:2u\x1b[97;1:2u\x1b[97;1:3u|".as_slice(),
            ),
            (b"\x1b[>3u", true, b"\x1b[97;5:1uAa|"),
            (b"\x1b[>1u", false, b"\x1b[97;5uAa|"),
            (b"", false, b"\x01Aa|"),
            (
                b"\x1b[>31u",
                false,
                b"\x1b[97;5:1u\x1b[97;2:2;65u\x1b[97;1:2;97u\x1b[97;1:3u|",
            ),
        ] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.process(query);
            let (endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);

            let physical = PhysicalKey::Code(KeyCode::KeyA);
            for (mods, repeat, key, text) in [
                (ModifiersState::CONTROL, false, "a", "\x01"),
                (ModifiersState::SHIFT, true, "A", "A"),
                (ModifiersState::empty(), true, "a", "a"),
            ] {
                handle_modifiers_changed(&mut host, mods);
                handle_key_press(
                    &mut host,
                    Key::Character(key.into()),
                    KeyLocation::Standard,
                    physical,
                    repeat,
                    Key::Character("a".into()),
                    Some(text.into()),
                );
                if !repeat && disable_events {
                    terminal41::TerminalProcessor::new()
                        .process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b[<u");
                }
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
    fn kitty_repeats_and_releases_a_modified_reset_key_with_current_modifiers() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>3u");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let key = Key::Named(NamedKey::Backspace);
        let physical = PhysicalKey::Code(KeyCode::Backspace);
        for mods in [ModifiersState::CONTROL, ModifiersState::empty()] {
            handle_modifiers_changed(&mut host, mods);
            handle_key_press(
                &mut host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                false,
                key.clone(),
                None,
            );
            handle_modifiers_changed(&mut host, ModifiersState::empty());
            handle_key_press(
                &mut host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                true,
                key.clone(),
                None,
            );
            handle_key_release(&mut host, physical);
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
            b"\x1b[127;5:1u\x1b[127;1:2u\x1b[127;1:3u\x7f\x7f|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn owed_kitty_release_preserves_local_scrollback() {
        use config41::keybindings::Keybindings;

        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        host.render.input_state.lock().keybindings = Keybindings::defaults();
        let tab = TabId(1);
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        for _ in 0..50 {
            term.process(b"line\r\n");
        }
        term.process(b"\x1b[>11u");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let press = |host: &mut WindowHost, key: Key, physical| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                physical,
                false,
                key,
                None,
            );
        };
        let held = PhysicalKey::Code(KeyCode::KeyA);
        press(&mut host, Key::Character("a".into()), held);
        handle_modifiers_changed(&mut host, ModifiersState::SHIFT);
        let page_up = PhysicalKey::Code(KeyCode::PageUp);
        press(&mut host, Key::Named(NamedKey::PageUp), page_up);
        handle_key_release(&mut host, page_up);
        handle_modifiers_changed(&mut host, ModifiersState::empty());
        let viewport_offset = |host: &WindowHost| {
            view::viewport_offset(host.input.endpoints[&tab].terminal.lock().active())
        };
        assert_eq!(viewport_offset(&host), 24);

        handle_key_release(&mut host, held);
        assert_eq!(viewport_offset(&host), 24);
        assert!(!host.keyboard.forwarded_keys.contains_key(&held));
        assert!(!host.keyboard.local_keys.contains_key(&held));
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1b[97;1:1u\x1b[97;1:3u|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn application_keypad_uses_physical_keys_for_presses_and_repeats() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b=");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let press = |host: &mut WindowHost, key: Key, code, location| {
            let physical = PhysicalKey::Code(code);
            for repeat in [false, true] {
                handle_key_press(
                    host,
                    key.clone(),
                    location,
                    physical,
                    repeat,
                    key.clone(),
                    key.to_text().map(Into::into),
                );
            }
            handle_key_release(host, physical);
        };
        let up = Key::Named(NamedKey::ArrowUp);
        let keypad_up = |host: &mut WindowHost| {
            press(host, up.clone(), KeyCode::Numpad8, KeyLocation::Standard);
        };
        keypad_up(&mut host);
        press(
            &mut host,
            up.clone(),
            KeyCode::ArrowUp,
            KeyLocation::Standard,
        );
        press(
            &mut host,
            Key::Named(NamedKey::Delete),
            KeyCode::NumpadDecimal,
            KeyLocation::Standard,
        );
        let keypad_begin = |host: &mut WindowHost| {
            press(
                host,
                Key::Unidentified(winit::keyboard::NativeKey::Unidentified),
                KeyCode::Numpad5,
                KeyLocation::Numpad,
            );
        };
        keypad_begin(&mut host);
        host.keyboard.lock_keys = terminal41::KittyKeys::NUM_LOCK;
        press(
            &mut host,
            Key::Character("8".into()),
            KeyCode::Numpad8,
            KeyLocation::Numpad,
        );
        host.keyboard.lock_keys = terminal41::KittyKeys::empty();
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b>");
        keypad_up(&mut host);
        processor.process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\x1b=\x1b[>3u",
        );
        keypad_up(&mut host);
        keypad_begin(&mut host);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1bOx\x1bOx\x1b[A\x1b[A\x1bOn\x1bOn\x1bOu\x1bOu88\x1b[A\x1b[A\x1b[57419;1:1u\x1b[57419;1:2u\x1b[57419;1:3u\
              \x1b[57427;1:1u\x1b[57427;1:2u\x1b[57427;1:3u|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn vt52_key_presses_and_repeats_use_legacy_sequences() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1h\x1b[>11u\x1b[?2l\x1b=");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let press = |host: &mut WindowHost, key, code, location| {
            let key = Key::Named(key);
            let physical = PhysicalKey::Code(code);
            for repeat in [false, true] {
                handle_key_press(
                    host,
                    key.clone(),
                    location,
                    physical,
                    repeat,
                    key.clone(),
                    None,
                );
            }
            handle_key_release(host, physical);
        };
        press(
            &mut host,
            NamedKey::ArrowUp,
            KeyCode::ArrowUp,
            KeyLocation::Standard,
        );
        press(
            &mut host,
            NamedKey::ArrowUp,
            KeyCode::Numpad8,
            KeyLocation::Standard,
        );
        press(
            &mut host,
            NamedKey::Enter,
            KeyCode::NumpadEnter,
            KeyLocation::Numpad,
        );
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b>");
        press(
            &mut host,
            NamedKey::Home,
            KeyCode::Numpad7,
            KeyLocation::Numpad,
        );
        processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b<");
        press(
            &mut host,
            NamedKey::ArrowUp,
            KeyCode::ArrowUp,
            KeyLocation::Standard,
        );
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1bA\x1bA\x1b?x\x1b?x\x1b?M\x1b?M77\x1b[1;1:1A\x1b[1;1:2A\x1b[1;1:3A|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detaching_a_tab_releases_its_held_kitty_key() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>11u");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let key = Key::Character("a".into());
        let physical = PhysicalKey::Code(KeyCode::KeyA);
        handle_key_press(
            &mut host,
            key.clone(),
            KeyLocation::Standard,
            physical,
            false,
            key.clone(),
            None,
        );
        let mut detached = host.take_input_endpoint(tab).unwrap();
        handle_key_release(&mut host, physical);
        detached.writer.write(b"|").unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1b[97;1:1u\x1b[97;1:3u|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn context_menus_swallow_new_keys_but_preserve_owed_releases() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>11u");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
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
        let held = Key::Character("a".into());
        for tab_menu in [true, false] {
            press(&mut host, held.clone(), KeyCode::KeyA);
            {
                let mut state = host.render.input_state.lock();
                if tab_menu {
                    state.tab_context_menu = Some(renderer41::TabContextMenu {
                        tab_id: tab,
                        x: 0.0,
                        hovered_item: None,
                    });
                } else {
                    state.gutter_popup = Some(crate::renderer::GutterPopup {
                        tab_id: tab,
                        prompt: terminal41::prompt::PromptRef {
                            rendered_row: 0,
                            active_abs_row: Some(0),
                        },
                        anchor_x: 0.0,
                        anchor_y: 0.0,
                        duration_text: None,
                        hovered_item: None,
                    });
                }
            }
            let enter = Key::Named(NamedKey::Enter);
            press(&mut host, enter.clone(), KeyCode::Enter);
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyA));
            press(&mut host, Key::Named(NamedKey::Escape), KeyCode::Escape);
            let state = host.render.input_state.lock();
            assert!(state.tab_context_menu.is_none() && state.gutter_popup.is_none());
            drop(state);
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            assert_eq!(
                read_pty_until(&mut reader, b"|", timeout),
                b"\x1b[97;1:1u\x1b[97;1:3u|"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_delayed_paste_cannot_put_a_kitty_repeat_after_its_release() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        for committed in [false, true] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b[>11u");
            let (endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let key = Key::Character("a".into());
            let physical = PhysicalKey::Code(KeyCode::KeyA);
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
            press(&mut host, false);
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .begin_deferred_write()
                .unwrap();
            press(&mut host, true);
            let press_and_repeat = b"\x1b[97;1:1u\x1b[97;1:2u";
            assert_eq!(
                read_pty_until(&mut reader, press_and_repeat, timeout),
                press_and_repeat,
            );
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            let reservations = exhaust_write_capacity(writer);
            assert_eq!(
                writer.write(b"x").unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            let rejected_key = Key::Character("b".into());
            let rejected_physical = PhysicalKey::Code(KeyCode::KeyB);
            handle_key_press(
                &mut host,
                rejected_key.clone(),
                KeyLocation::Standard,
                rejected_physical,
                false,
                rejected_key.clone(),
                None,
            );
            assert!(
                !host
                    .keyboard
                    .forwarded_keys
                    .contains_key(&rejected_physical)
            );
            assert_eq!(
                host.render.input_state.lock().toast.as_ref().unwrap().text,
                "Terminal input was dropped: the queue is full"
            );
            handle_key_release(&mut host, rejected_physical);
            handle_key_release(&mut host, physical);
            assert_eq!(
                read_pty_until(&mut reader, b"\x1b[97;1:3u", timeout),
                b"\x1b[97;1:3u",
            );
            drop(reservations);
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            if committed {
                writer.finish_deferred_paste(b"paste", false).unwrap();
            } else {
                assert!(!writer.cancel_deferred_write());
            }
            writer.write(b"|").unwrap();
            let expected = if committed {
                b"paste|".as_slice()
            } else {
                b"|".as_slice()
            };
            assert_eq!(read_pty_until(&mut reader, b"|", timeout), expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn relative_window_and_tab_launches_use_the_same_local_base() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        let (mut endpoint, _pty, mut reader) = test_pty(
            tab,
            TestTerm::new_80x24().inner,
            "cd / && printf ready && exec cat",
        );
        endpoint.shell_history.directory = Some(PathBuf::from("/var"));
        endpoint.launch_umask = Some(0o077);
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        for action in [Action::OpenWindow, Action::NewTab] {
            assert!(run_local_command_palette_invocation(
                &mut host,
                CommandPaletteInvocation {
                    action,
                    argument: Some(CommandPaletteArgument::WorkingDirectory("tmp".into())),
                },
                tab,
            ));
        }
        let AppEvent::Window(_, WindowMessage::OpenWindow(window_dir)) =
            replies.recv_timeout(timeout).unwrap()
        else {
            panic!("expected a window launch")
        };
        let RenderEvent::SpawnNewTab(tab_launch, _) = actions.recv_timeout(timeout).unwrap() else {
            panic!("expected a tab launch")
        };
        let window_dir = window_dir.prepare().unwrap();
        let tab_launch = tab_launch.prepare().unwrap();
        assert_eq!(window_dir.cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(window_dir.cwd, tab_launch.cwd);
        assert_eq!(window_dir.umask, Some(0o077));
        assert_eq!(tab_launch.umask, window_dir.umask);

        let home = std::env::temp_dir().join(format!("term41-palette-home-{}", std::process::id()));
        let work = home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        host.input.new_tab_input = None;
        host.input.active_tab = Some(tab);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .shell_history
            .environment = Some(vec![("HOME".into(), home.clone().into_os_string())].into());
        for action in [Action::OpenWindow, Action::NewTab] {
            assert!(run_local_command_palette_invocation(
                &mut host,
                CommandPaletteInvocation {
                    action,
                    argument: Some(CommandPaletteArgument::WorkingDirectory("~/work".into())),
                },
                tab,
            ));
        }
        let AppEvent::Window(_, WindowMessage::OpenWindow(window_dir)) =
            replies.recv_timeout(timeout).unwrap()
        else {
            panic!("expected a window launch in the session home");
        };
        let RenderEvent::SpawnNewTab(tab_launch, _) = actions.recv_timeout(timeout).unwrap() else {
            panic!("expected a tab launch in the session home");
        };
        let window_dir = window_dir.prepare().unwrap();
        let tab_launch = tab_launch.prepare().unwrap();
        assert_eq!(window_dir.cwd, Some(work));
        assert_eq!(tab_launch.cwd, window_dir.cwd);
        assert_eq!(tab_launch.environment, window_dir.environment);
        assert_eq!(window_dir.environment.unwrap()[0].1, home.as_os_str());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn raw_paste_commits_before_enter_or_cancels_the_enter() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        for (clipboard, expire, expected) in [
            ("", false, b"|".as_slice()),
            ("arg", true, b"|"),
            ("arg", false, b"arg\r|"),
        ] {
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .clipboard
                .set(ClipboardKind::Clipboard, clipboard);
            request_local_paste(
                &mut host,
                tab,
                ClipboardKind::Clipboard,
                LocalPasteDestination::Terminal,
            );
            handle_key_press(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::Enter),
                false,
                Key::Named(NamedKey::Enter),
                None,
            );
            if expire {
                expire_local_pastes(&mut host, Instant::now() + LOCAL_PASTE_TIMEOUT);
            }
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            }
            let enter = Key::Named(NamedKey::Enter);
            let physical = PhysicalKey::Code(KeyCode::Enter);
            if expected == b"|" {
                handle_key_press(
                    &mut host,
                    enter.clone(),
                    KeyLocation::Standard,
                    physical,
                    true,
                    enter.clone(),
                    None,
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
        handle_key_press(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::Enter),
            false,
            Key::Named(NamedKey::Enter),
            None,
        );
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"\r");
    }

    #[cfg(unix)]
    #[test]
    fn raw_multiline_paste_requires_review_and_defaults_to_deny() {
        let (mut host, replies) = super::super::tests::headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (endpoint, _pty, mut reader) = super::super::tests::test_pty(
            tab,
            term.inner,
            "stty raw -echo; printf ready; exec cat",
        );
        let timeout = Duration::from_secs(5);
        let read =
            |reader: &mut _, suffix| super::super::tests::read_pty_until(reader, suffix, timeout);
        assert_eq!(read(&mut reader, b"ready"), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        host.input.window_focused = true;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_order = vec![tab];
        }

        for (text, decision, expected) in [
            ("one\rtwo", Some(NamedKey::Enter), b"|".as_slice()),
            ("one\ntwo", Some(NamedKey::Escape), b"|"),
            ("one\r\ntwo\n", None, b"one\r\ntwo\nx|"),
        ] {
            let start = begin_raw_paste_test(&mut host, tab, text);
            paste_test_key(&mut host, Key::Character("x".into()), KeyCode::KeyX, false);
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyX));
            dispatch_raw_paste_reply(&mut host, &replies, timeout);
            assert!(raw_paste_pending(&host.input, tab, start));
            let modal = host
                .render
                .input_state
                .lock()
                .permission_modal
                .clone()
                .unwrap();
            assert!(modal.feature().starts_with("Tab 1: Paste with line breaks"));
            assert!(modal.feature().contains("may submit commands immediately"));
            assert!(
                modal
                    .feature()
                    .contains(&text.escape_debug().to_string().replace("\\n", "\\n\n"))
            );
            paste_test_key(&mut host, Key::Character("y".into()), KeyCode::KeyY, false);
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyY));
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write_reply(b"|")
                .unwrap();
            assert_eq!(read(&mut reader, b"|"), b"|");

            if let Some(decision) = decision {
                let code = if decision == NamedKey::Enter {
                    KeyCode::Enter
                } else {
                    KeyCode::Escape
                };
                paste_test_key(&mut host, Key::Named(decision), code, false);
                handle_key_release(&mut host, PhysicalKey::Code(code));
            } else {
                let state = host.render.input_state.lock();
                let geometry =
                    super::super::interaction::consent_geometry(&state, host.metrics.window_size);
                modal.acknowledge_if_readable(geometry, Instant::now() - timeout);
                drop(state);
                paste_test_key(&mut host, Key::Character("y".into()), KeyCode::KeyY, false);
                handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyY));
            }
            assert!(host.modals.permission_modal.is_none());
            assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            assert_eq!(read(&mut reader, b"|"), expected);
        }

        terminal41::TerminalProcessor::new().process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\x1b[?2004h",
        );
        begin_raw_paste_test(&mut host, tab, "one\ntwo");
        dispatch_raw_paste_reply(&mut host, &replies, timeout);
        assert!(host.modals.permission_modal.is_none());
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read(&mut reader, b"|"), b"\x1b[200~one\ntwo\x1b[201~|");
    }

    #[cfg(unix)]
    #[test]
    fn raw_paste_review_grants_more_time_only_for_new_pages() {
        use super::super::permissions::RAW_PASTE_REVIEW_IDLE;
        use super::super::permissions::RawPasteReview;
        use super::super::permissions::navigate_permission_modal_at;

        let (mut host, replies) = super::super::tests::headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (endpoint, _pty, mut reader) = super::super::tests::test_pty(
            tab,
            term.inner,
            "stty raw -echo; printf ready; exec cat",
        );
        let timeout = Duration::from_secs(5);
        let read =
            |reader: &mut _, suffix| super::super::tests::read_pty_until(reader, suffix, timeout);
        assert_eq!(read(&mut reader, b"ready"), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        host.input.window_focused = true;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let text = format!("{}end|", "line\n".repeat(55));
        begin_raw_paste_test(&mut host, tab, &text);
        dispatch_raw_paste_reply(&mut host, &replies, timeout);

        let now = Instant::now();
        let requested_at = now - RAW_PASTE_REVIEW_IDLE - Duration::from_secs(5);
        let initial_deadline = requested_at + RAW_PASTE_REVIEW_IDLE;
        let pending = host
            .input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .pending_local_paste
            .as_mut()
            .unwrap();
        pending.requested_at = requested_at;
        pending.raw_review = Some(RawPasteReview::new(requested_at));
        let PermissionRequest::RawPaste {
            requested_at: modal_request,
            ..
        } = &mut host.modals.permission_modal.as_mut().unwrap().request
        else {
            panic!("expected a raw paste review");
        };
        *modal_request = requested_at;

        let present = |host: &WindowHost, at| {
            let state = host.render.input_state.lock();
            let geometry =
                super::super::interaction::consent_geometry(&state, host.metrics.window_size);
            let view = state.permission_modal.as_ref().unwrap();
            view.acknowledge_if_readable(geometry, at);
            view.layout(geometry).page.unwrap()
        };
        let first_progress = initial_deadline - Duration::from_secs(1);
        navigate_permission_modal_at(&mut host, true, first_progress);
        assert_eq!(
            expire_local_pastes(&mut host, first_progress),
            Some(initial_deadline)
        );
        assert_eq!(present(&host, first_progress).0, 0);
        navigate_permission_modal_at(&mut host, true, first_progress);
        let renewed_deadline = first_progress + RAW_PASTE_REVIEW_IDLE;
        assert_eq!(expire_local_pastes(&mut host, now), Some(renewed_deadline));
        let (page, pages) = present(&host, now);
        assert!(pages > 2);
        assert_eq!(page, 1);
        paste_test_key(
            &mut host,
            Key::Named(NamedKey::PageDown),
            KeyCode::PageDown,
            true,
        );
        paste_test_key(&mut host, Key::Character("y".into()), KeyCode::KeyY, false);
        assert!(host.modals.permission_modal.is_some());
        assert_eq!(present(&host, now).0, 1);

        let mut processor = terminal41::TerminalProcessor::new();
        let terminal = host.input.endpoints[&tab].terminal.clone();
        let _ = processor.process_bytes(&mut terminal.lock(), b"\x1b[?2004h");
        navigate_permission_modal_at(&mut host, true, now);
        assert_eq!(present(&host, now).0, 2);
        assert_eq!(expire_local_pastes(&mut host, now), Some(renewed_deadline));
        let _ = processor.process_bytes(&mut terminal.lock(), b"\x1b[?2004l");
        navigate_permission_modal_at(&mut host, false, now);

        navigate_permission_modal_at(&mut host, false, now);
        assert_eq!(present(&host, now).0, 0);
        navigate_permission_modal_at(&mut host, true, now);
        assert_eq!(expire_local_pastes(&mut host, now), Some(renewed_deadline));

        host.handle_resize(winit::dpi::PhysicalSize::new(400, 240));
        assert_eq!(present(&host, now).0, 0);
        navigate_permission_modal_at(&mut host, true, now);
        assert_eq!(expire_local_pastes(&mut host, now), Some(renewed_deadline));

        let (_, pages) = present(&host, now);
        for expected_page in 1..pages {
            assert_eq!(
                present(&host, now - Duration::from_secs(1)).0,
                expected_page
            );
            if expected_page + 1 < pages {
                navigate_permission_modal_at(&mut host, true, now);
            }
        }
        assert_eq!(
            expire_local_pastes(&mut host, now),
            Some(now + RAW_PASTE_REVIEW_IDLE)
        );
        paste_test_key(&mut host, Key::Character("y".into()), KeyCode::KeyY, false);
        assert!(host.modals.permission_modal.is_none());
        assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
        assert_eq!(read(&mut reader, b"|"), text.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn raw_multiline_paste_does_not_survive_target_change_or_expiry() {
        let (mut host, replies) = super::super::tests::headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07");
        let (endpoint, _pty, mut reader) = super::super::tests::test_pty(
            tab,
            term.inner,
            "stty raw -echo; printf ready; exec cat",
        );
        let timeout = Duration::from_secs(5);
        let read =
            |reader: &mut _, suffix| super::super::tests::read_pty_until(reader, suffix, timeout);
        assert_eq!(read(&mut reader, b"ready"), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let mut processor = terminal41::TerminalProcessor::new();
        let process = |processor: &mut terminal41::TerminalProcessor,
                       host: &WindowHost,
                       bytes: &[u8]| {
            let _ = processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), bytes);
        };
        for scenario in 0..5 {
            let requested_at = begin_raw_paste_test(&mut host, tab, "one\ntwo");
            paste_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
            dispatch_raw_paste_reply(&mut host, &replies, timeout);
            assert!(raw_paste_pending(&host.input, tab, requested_at));
            match scenario {
                0 => {
                    let original = host.input.endpoints[&tab].terminal.lock().shell_prompt_id();
                    process(&mut processor, &host,
                        b"\x1b]133;C;term41=paste-test\x07\x1b]133;D;0;term41=paste-test\x07\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07",
                    );
                    assert_ne!(
                        host.input.endpoints[&tab].terminal.lock().shell_prompt_id(),
                        original
                    );
                    settle_permission_modal(&mut host, PermissionDecision::Allow);
                }
                1 => {
                    process(&mut processor, &host, b"\x1b[?2004h");
                    settle_permission_modal(&mut host, PermissionDecision::Allow);
                    process(&mut processor, &host, b"\x1b[?2004l");
                }
                2 => {
                    super::super::events::activate_input_tab(&mut host, None);
                    super::super::events::activate_input_tab(&mut host, Some(tab));
                }
                3 => {
                    let endpoint = host.take_input_endpoint(tab).unwrap();
                    assert!(endpoint.pending_local_paste.is_none());
                    host.input.endpoints.insert(tab, endpoint);
                }
                _ => {
                    let deadline = requested_at + super::super::permissions::RAW_PASTE_REVIEW_IDLE;
                    assert_eq!(
                        expire_local_pastes(&mut host, requested_at + LOCAL_PASTE_TIMEOUT),
                        Some(deadline)
                    );
                    assert_eq!(expire_local_pastes(&mut host, deadline), None);
                }
            }
            assert!(host.modals.permission_modal.is_none());
            assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            assert_eq!(read(&mut reader, b"|"), b"|");
        }
    }

    #[cfg(unix)]
    fn begin_raw_paste_test(
        host: &mut WindowHost,
        tab: TabId,
        text: &str,
    ) -> Instant {
        host.input.endpoints[&tab]
            .terminal
            .lock()
            .clipboard
            .set(ClipboardKind::Clipboard, text);
        request_local_paste(
            host,
            tab,
            ClipboardKind::Clipboard,
            LocalPasteDestination::Terminal,
        );
        host.input.endpoints[&tab]
            .pending_local_paste
            .as_ref()
            .unwrap()
            .requested_at
    }

    #[cfg(unix)]
    fn dispatch_raw_paste_reply(
        host: &mut WindowHost,
        replies: &std::sync::mpsc::Receiver<crate::app::AppEvent>,
        timeout: Duration,
    ) {
        use crate::app::AppEvent;

        loop {
            if let AppEvent::Tab(tab, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(tab, reply);
                break;
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_rejected_second_paste_cannot_submit_the_first_paste() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>10u");
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "first");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        for deliver_first_before_enter in [false, true] {
            for _ in 0..2 {
                request_local_paste(
                    &mut host,
                    tab,
                    ClipboardKind::Clipboard,
                    LocalPasteDestination::Terminal,
                );
            }
            let reply = loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    break (id, reply);
                }
            };
            let mut reply = Some(reply);
            if deliver_first_before_enter {
                let (id, message) = reply.take().unwrap();
                host.handle_tab_message(id, message);
            }
            paste_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            paste_test_key(&mut host, Key::Named(NamedKey::Enter), KeyCode::Enter, true);
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
            if let Some((id, message)) = reply {
                host.handle_tab_message(id, message);
            }
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"first|");
            paste_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
            assert_eq!(
                read_pty_until(&mut reader, b"\x1b[13;1:3u", timeout),
                b"\x1b[13;1:1u\x1b[13;1:3u"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_paste_reply_blocks_only_an_immediate_uninterrupted_submit() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let reject = |host: &mut WindowHost| {
            request_local_paste(
                host,
                tab,
                ClipboardKind::Clipboard,
                LocalPasteDestination::Terminal,
            );
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            }
        };
        let enter = |host: &mut WindowHost| {
            paste_test_key(host, Key::Named(NamedKey::Enter), KeyCode::Enter, false);
            handle_key_release(host, PhysicalKey::Code(KeyCode::Enter));
        };
        reject(&mut host);
        paste_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::NumpadEnter,
            false,
        );
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::NumpadEnter));
        assert!(
            host.render
                .input_state
                .lock()
                .toast
                .as_ref()
                .unwrap()
                .text
                .contains("submission canceled")
        );
        enter(&mut host);
        paste_test_key(
            &mut host,
            Key::Character("|".into()),
            KeyCode::Backslash,
            false,
        );
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"\r|");

        reject(&mut host);
        paste_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, false);
        enter(&mut host);
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"a\r");

        request_local_paste(
            &mut host,
            tab,
            ClipboardKind::Clipboard,
            LocalPasteDestination::Terminal,
        );
        paste_test_key(&mut host, Key::Character("x".into()), KeyCode::KeyX, false);
        loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        }
        enter(&mut host);
        paste_test_key(
            &mut host,
            Key::Character("|".into()),
            KeyCode::Backslash,
            false,
        );
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");

        reject(&mut host);
        host.keyboard.rejected_paste_submit = Some((tab, Instant::now()));
        enter(&mut host);
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"\r");

        reject(&mut host);
        host.handle_window_event(winit::event::WindowEvent::Focused(false), false);
        host.handle_window_event(winit::event::WindowEvent::Focused(true), false);
        enter(&mut host);
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"\r");

        reject(&mut host);
        super::super::events::activate_input_tab(&mut host, None);
        super::super::events::activate_input_tab(&mut host, Some(tab));
        enter(&mut host);
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"\r");
    }

    #[cfg(unix)]
    fn paste_test_key(
        host: &mut WindowHost,
        key: Key,
        code: KeyCode,
        repeat: bool,
    ) {
        let location = if code == KeyCode::NumpadEnter {
            KeyLocation::Numpad
        } else {
            KeyLocation::Standard
        };
        handle_key_press(
            host,
            key.clone(),
            location,
            PhysicalKey::Code(code),
            repeat,
            key,
            None,
        );
    }

    #[cfg(unix)]
    fn press_ctrl_c(host: &mut WindowHost) {
        let key = Key::Character("c".into());
        let physical = PhysicalKey::Code(KeyCode::KeyC);
        host.keyboard.modifiers = ModifiersState::CONTROL;
        handle_key_press(
            host,
            key.clone(),
            KeyLocation::Standard,
            physical,
            false,
            key,
            Some("\x03".into()),
        );
        handle_key_release(host, physical);
        host.keyboard.modifiers = ModifiersState::empty();
    }

    #[cfg(unix)]
    #[test]
    fn hooked_fish_clipboard_paste_uses_native_brackets_when_enabled() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let timeout = Duration::from_secs(5);
        let tab = TabId(1);
        for (shell, bracketed, native, expected) in [
            (
                hooks41::Shell::Fish,
                true,
                true,
                b"\x1b[200~one\n\ttwo\x1b[201~|".as_slice(),
            ),
            (hooks41::Shell::Fish, false, false, b"|".as_slice()),
            (
                hooks41::Shell::Bash,
                true,
                false,
                b"\x1b[200~one\n\ttwo\x1b[201~|".as_slice(),
            ),
        ] {
            let (mut host, replies) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("test-token"));
            term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
            if bracketed {
                term.process(b"\x1b[?2004h");
            }
            term.clipboard = clip41::Clipboard::in_memory();
            term.clipboard.set(ClipboardKind::Clipboard, "one\n\ttwo");
            let (mut endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            endpoint.hooked_shell = Some(shell);
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            host.render.input_state.lock().command_editor_config.enabled = true;

            assert!(request_editor_paste(
                &mut host,
                tab,
                ClipboardKind::Clipboard
            ));
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            let destination = endpoint.pending_local_paste.as_ref().unwrap().destination;
            assert_eq!(destination == LocalPasteDestination::Terminal, native);
            if native {
                endpoint.writer.write(b"|").unwrap();
            }
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            }
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            assert!(endpoint.pending_local_paste.is_none());
            assert_eq!(super::super::shell_editing_active(endpoint), !native);
            if !native {
                endpoint.writer.write(b"|").unwrap();
            }
            assert_eq!(read_pty_until(&mut reader, b"|", timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn hooked_fish_shift_enter_inserts_a_newline_only_with_bracketed_paste() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let timeout = Duration::from_secs(5);
        let tab = TabId(1);
        for (bracketed, draft, expected) in [
            (true, "'\n'", b"'\x1b[200~\n\x1b[201~'\r".as_slice()),
            (false, "''", b"''\r".as_slice()),
        ] {
            let (mut host, _) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("test-token"));
            term.process(
                b"\x1b]133;A;term41=test-token;fish=1\x07$ \x1b]133;B;term41=test-token\x07",
            );
            if bracketed {
                term.process(b"\x1b[?2004h");
            }
            let (mut endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            endpoint.hooked_shell = Some(hooks41::Shell::Fish);
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            host.render.input_state.lock().command_editor_config.enabled = true;

            let quote = |host: &mut WindowHost| {
                paste_test_key(host, Key::Character("'".into()), KeyCode::Quote, false);
                handle_key_release(host, PhysicalKey::Code(KeyCode::Quote));
            };
            let enter = |host: &mut WindowHost| {
                paste_test_key(host, Key::Named(NamedKey::Enter), KeyCode::Enter, false);
                handle_key_release(host, PhysicalKey::Code(KeyCode::Enter));
            };
            quote(&mut host);
            host.keyboard.modifiers = ModifiersState::SHIFT;
            enter(&mut host);
            host.keyboard.modifiers = ModifiersState::empty();
            quote(&mut host);
            let endpoint = &host.input.endpoints[&tab];
            assert!(super::super::shell_editing_active(endpoint));
            assert_eq!(
                endpoint.command_editor.view(&Default::default()).text,
                draft
            );
            enter(&mut host);
            assert_eq!(read_pty_until(&mut reader, b"\r", timeout), expected);
        }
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
    fn ctrl_c_cancels_raw_paste_and_preserves_terminal_key_encoding() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        for (kitty, clipboard, interrupt) in [
            (false, "", b"\x03".as_slice()),
            (true, "stale", b"\x1b[99;5:1u\x1b[99;5:3u"),
        ] {
            let (mut host, replies) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.clipboard = clip41::Clipboard::in_memory();
            if kitty {
                term.process(b"\x1b[>11u");
            }
            let (endpoint, _pty, mut reader) =
                test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);

            let paste = |host: &mut WindowHost, text| {
                host.input.endpoints[&tab]
                    .terminal
                    .lock()
                    .clipboard
                    .set(ClipboardKind::Clipboard, text);
                request_local_paste(
                    host,
                    tab,
                    ClipboardKind::Clipboard,
                    LocalPasteDestination::Terminal,
                );
            };
            let deliver_reply = |host: &mut WindowHost| loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            };
            paste(&mut host, clipboard);
            handle_ime_commit(&mut host, "discarded");
            let enter = Key::Named(NamedKey::Enter);
            let enter_physical = PhysicalKey::Code(KeyCode::Enter);
            handle_key_press(
                &mut host,
                enter.clone(),
                KeyLocation::Standard,
                enter_physical,
                false,
                enter,
                None,
            );
            press_ctrl_c(&mut host);
            assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
            handle_key_release(&mut host, enter_physical);
            assert_eq!(read_pty_until(&mut reader, interrupt, timeout), interrupt);

            paste(&mut host, "fresh");
            deliver_reply(&mut host);
            assert!(host.input.endpoints[&tab].pending_local_paste.is_some());
            deliver_reply(&mut host);
            assert_eq!(read_pty_until(&mut reader, b"fresh", timeout), b"fresh");
        }
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_cuts_off_an_accepted_clipboard_paste() {
        use winit::event::MouseButton;

        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let gate = tempfile::tempdir().unwrap();
        for (bracketed, kitty, first, interrupt) in [
            (false, false, b"ppaused".as_slice(), b"\x03".as_slice()),
            (true, false, b"\x1bpaused", b"\x03"),
            (
                true,
                true,
                b"\x1b[97;1:1u\x1bpaused",
                b"\x1b[99;5:1u\x1b[99;5:3u",
            ),
        ] {
            let read = gate.path().join("read");
            let count = first.len() - b"paused".len();
            let script = format!(
                "stty raw -echo; printf ready; dd bs=1 count={count} 2>/dev/null; printf paused; \
                 while [ ! -f '{}' ]; do sleep 0.01; done; exec cat",
                read.display(),
            );
            let (mut host, replies) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.clipboard = clip41::Clipboard::in_memory();
            if bracketed {
                term.process(b"\x1b[?2004h");
            }
            if kitty {
                let config = config41::Config {
                    feature_permissions: config41::FeaturePermissions {
                        udks: config41::ProgramAllowlist::AllowAll,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                term.apply_settings((&config).into());
                term.process(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[>11u\x1b[4;2+r");
            }
            let text = "p".repeat(1024 * 1024);
            term.clipboard.set(ClipboardKind::Clipboard, &text);
            let (endpoint, _pty, mut reader) = test_pty(tab, term.inner, &script);
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let key = |host: &mut WindowHost, text: &str, code, repeat| {
                paste_test_key(host, Key::Character(text.into()), code, repeat);
            };
            if kitty {
                {
                    let mut state = host.render.input_state.lock();
                    state.cell_width = 8;
                    state.cell_height = 16;
                    state.tab_count = 1;
                }
                host.metrics.window_size = (640, 408);
                host.mouse.pos = (12.0, 40.0);
                key(&mut host, "a", KeyCode::KeyA, false);
            }
            request_local_paste(
                &mut host,
                tab,
                ClipboardKind::Clipboard,
                LocalPasteDestination::Terminal,
            );
            if kitty {
                key(&mut host, "b", KeyCode::KeyB, false);
                super::super::mouse::handle_mouse_input(&mut host, true, MouseButton::Left, false);
                assert!(host.mouse.reported_presses.contains_key(&MouseButton::Left));
                handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
                assert!(host.keyboard.dec_modifier_owners[1].is_some());
            }
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            }
            assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
            assert_eq!(read_pty_until(&mut reader, b"paused", timeout), first);
            if kitty {
                key(&mut host, "b", KeyCode::KeyB, true);
            }
            press_ctrl_c(&mut host);
            let mut suffix = interrupt.to_vec();
            if kitty {
                host.keyboard.modifiers = ModifiersState::CONTROL;
                handle_modifiers_changed(&mut host, ModifiersState::empty());
                handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyB));
                super::super::mouse::handle_mouse_input(&mut host, false, MouseButton::Left, false);
                handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyA));
                suffix.extend_from_slice(b"\x1b[97;1:3u");
            }
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            suffix.push(b'|');
            std::fs::write(&read, b"").unwrap();
            let output = read_pty_until(&mut reader, b"|", timeout);
            let prefix = output.strip_suffix(suffix.as_slice()).unwrap();
            let body = if bracketed {
                prefix
                    .strip_prefix(b"[200~")
                    .unwrap()
                    .strip_suffix(b"\x1b[201~")
                    .unwrap()
            } else {
                prefix
            };
            assert!(body.len() < text.len());
            assert!(body.iter().all(|&byte| byte == b'p'));
            std::fs::remove_file(&read).unwrap();
        }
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

    #[cfg(unix)]
    #[test]
    fn held_tab_navigation_follows_the_window_across_tab_changes() {
        use super::super::tests::headless_host;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let (sender, actions) = mpsc::channel();
        host.render.event_tx = sender;
        let tabs = [TabId(1), TabId(2), TabId(3)];
        {
            let mut state = host.render.input_state.lock();
            state.keybindings = config41::keybindings::Keybindings::defaults();
            state.tab_order = tabs.to_vec();
        }
        let mut ptys = Vec::new();
        for id in tabs {
            let (input, pty, reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
            host.input.endpoints.insert(id, input);
            ptys.push((pty, reader));
        }
        host.input.active_tab = Some(tabs[0]);
        host.keyboard.modifiers = ModifiersState::CONTROL;
        let press = |host: &mut WindowHost, repeat| {
            handle_key_press(
                host,
                Key::Named(NamedKey::PageDown),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::PageDown),
                repeat,
                Key::Named(NamedKey::PageDown),
                None,
            );
        };
        for (repeat, expected) in [(false, tabs[1]), (true, tabs[2]), (true, tabs[0])] {
            press(&mut host, repeat);
            assert!(
                matches!(actions.try_recv(), Ok(RenderEvent::SetActiveTab(id, _)) if id == expected)
            );
            host.input.active_tab = Some(expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn editor_paste_reaches_the_pty_before_later_text_and_enter() {
        check_editor_paste_ordering(false);
    }

    #[cfg(unix)]
    #[test]
    fn disabling_the_editor_cancels_a_pending_paste_and_dependent_enter() {
        check_editor_paste_ordering(true);
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_cancels_editor_paste_and_the_live_command() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07\x1b[>11u");
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "stale");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.render.input_state.lock().command_editor_config.enabled = true;
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let type_key = |host: &mut WindowHost, key: Key| {
            assert_eq!(
                route_local_input(host, &key, InputSource::Keyboard, None),
                None
            );
        };
        type_key(&mut host, Key::Character("command".into()));
        assert_eq!(read_pty_until(&mut reader, b"command", timeout), b"command");
        assert!(request_editor_paste(
            &mut host,
            tab,
            ClipboardKind::Clipboard
        ));
        type_key(&mut host, Key::Character(" extra".into()));
        type_key(&mut host, Key::Named(NamedKey::Enter));

        press_ctrl_c(&mut host);
        let endpoint = &host.input.endpoints[&tab];
        assert!(endpoint.pending_local_paste.is_none());
        assert!(endpoint.command_editor.is_empty());
        assert!(!super::super::shell_editing_active(endpoint));
        assert_eq!(read_pty_until(&mut reader, b"\x03", timeout), b"\x03");

        loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        }
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_cuts_off_an_accepted_editor_paste() {
        check_interrupt_editor_paste(false);
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_drops_editor_paste_replay_but_preserves_independent_writes() {
        check_interrupt_editor_paste(true);
    }

    #[cfg(unix)]
    fn check_interrupt_editor_paste(replay: bool) {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let gate = tempfile::tempdir().unwrap();
        let read = gate.path().join("read");
        let script = format!(
            "stty raw -echo; printf ready; dd bs=1 count=1 2>/dev/null; printf paused; while [ ! \
             -f '{}' ]; do sleep 0.01; done; exec cat",
            read.display(),
        );
        for bracketed in [false, true] {
            let (mut host, replies) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("paste-test"));
            term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07\x1b[>11u");
            if bracketed {
                term.process(b"\x1b[?2004h");
            }
            term.clipboard = clip41::Clipboard::in_memory();
            let text = "p".repeat(1024 * 1024);
            term.clipboard.set(ClipboardKind::Clipboard, &text);
            let (endpoint, _pty, mut reader) = test_pty(tab, term.inner, &script);
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.render.input_state.lock().command_editor_config.enabled = true;
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            assert!(request_editor_paste(
                &mut host,
                tab,
                ClipboardKind::Clipboard
            ));
            if replay {
                handle_ime_commit(&mut host, "dependent edit");
                paste_test_key(
                    &mut host,
                    Key::Named(NamedKey::Enter),
                    KeyCode::Enter,
                    false,
                );
            }
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            }
            let endpoint = &host.input.endpoints[&tab];
            assert!(endpoint.pending_local_paste.is_none());
            assert_eq!(endpoint.command_editor.is_empty(), replay);
            assert_eq!(super::super::shell_editing_active(endpoint), !replay);
            let first = if bracketed { b"\x1bpaused" } else { b"ppaused" };
            assert_eq!(read_pty_until(&mut reader, b"paused", timeout), first);
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            writer.write_reply(b"reply").unwrap();
            writer.write(b"independent|").unwrap();
            press_ctrl_c(&mut host);
            let endpoint = &host.input.endpoints[&tab];
            assert!(endpoint.command_editor.is_empty());
            assert!(!super::super::shell_editing_active(endpoint));
            std::fs::write(&read, b"").unwrap();
            let suffix = if replay {
                b"\x1b[99;5:1ureplyindependent|\x1b[99;5:3u".as_slice()
            } else {
                b"\x03replyindependent|"
            };
            let output = read_pty_until(&mut reader, suffix, timeout);
            let prefix = output.strip_suffix(suffix).unwrap_or_else(|| {
                panic!(
                    "unexpected paste tail: {:?}",
                    &output[output.len().saturating_sub(80)..]
                );
            });
            let body = if bracketed {
                prefix
                    .strip_prefix(b"[200~")
                    .unwrap()
                    .strip_suffix(b"\x1b[201~")
                    .unwrap()
            } else {
                prefix
            };
            assert!(body.len() < text.len() - 1);
            assert!(body.iter().all(|&byte| byte == b'p'));
            std::fs::remove_file(&read).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn editor_paste_rejected_by_a_full_queue_restores_the_draft() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::reserve_remaining_input;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07\x1b[?2004h");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.render.input_state.lock().command_editor_config.enabled = true;
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let insert = super::super::insert_command_editor_text;
        assert!(insert(&mut host, tab, "draft".into()).unwrap());
        let draft = b"\x1b[200~draft\x1b[201~";
        assert_eq!(read_pty_until(&mut reader, b"\x1b[201~", timeout), draft);
        let reserved =
            reserve_remaining_input(&mut host.input.endpoints.get_mut(&tab).unwrap().writer);
        assert_eq!(
            insert(&mut host, tab, "rejected".into()),
            Err("terminal input queue is full or closed")
        );
        assert_eq!(
            host.render.input_state.lock().command_editor_views[&tab].text,
            "draft"
        );
        drop(reserved);
        assert!(insert(&mut host, tab, " next".into()).unwrap());
        assert_eq!(
            read_pty_until(&mut reader, b"\x1b[201~", timeout),
            b"\x1b[200~ next\x1b[201~"
        );
    }

    #[cfg(unix)]
    fn check_editor_paste_ordering(disable_editor: bool) {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07");
        term.clipboard = clip41::Clipboard::in_memory();
        let tab_id = TabId(1);
        let (endpoint, _pty, mut reader) = test_pty(
            tab_id,
            term.inner,
            "stty -echo; printf 'ready\\n'; while IFS= read -r line; do printf '<%s>\\n' \
             \"$line\"; done",
        );
        let timeout = Duration::from_secs(5);
        assert_eq!(
            read_pty_until(&mut reader, b"ready\r\n", timeout),
            b"ready\r\n"
        );
        let (mut host, replies) = headless_host();
        host.render.input_state.lock().command_editor_config.enabled = true;
        host.input.endpoints.insert(tab_id, endpoint);
        host.input.active_tab = Some(tab_id);
        let type_key = |host: &mut WindowHost, key: Key| {
            assert_eq!(
                route_local_input(host, &key, InputSource::Keyboard, None),
                None
            );
        };
        let ctrl_m = |host: &mut WindowHost| {
            let key = Key::Character("m".into());
            host.keyboard.modifiers = ModifiersState::CONTROL;
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::KeyM),
                false,
                key,
                Some("\r".into()),
            );
            handle_key_release(host, PhysicalKey::Code(KeyCode::KeyM));
            host.keyboard.modifiers = ModifiersState::empty();
        };
        let deliver_clipboard_reply = |host: &mut WindowHost| loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        };

        type_key(&mut host, Key::Character("echo ".into()));
        for (clipboard, enter_before_reply) in [("", true), ("", false), ("\x1b", false)] {
            host.input.endpoints[&tab_id]
                .terminal
                .lock()
                .clipboard
                .set(ClipboardKind::Clipboard, clipboard);
            assert!(request_editor_paste(
                &mut host,
                tab_id,
                ClipboardKind::Clipboard
            ));
            if enter_before_reply {
                ctrl_m(&mut host);
            }
            deliver_clipboard_reply(&mut host);
            if !enter_before_reply {
                ctrl_m(&mut host);
            }
            assert!(read_pty_until(&mut reader, b"", Duration::from_millis(30)).is_empty());
        }
        let endpoint = &host.input.endpoints[&tab_id];
        assert!(super::super::shell_editing_active(endpoint));
        endpoint
            .terminal
            .lock()
            .clipboard
            .set(ClipboardKind::Clipboard, "one");

        let expect_toast = |host: &WindowHost, expected: &str| {
            assert_eq!(
                host.render.input_state.lock().toast.as_ref().unwrap().text,
                expected
            );
        };
        if disable_editor {
            assert!(request_editor_paste(
                &mut host,
                tab_id,
                ClipboardKind::Clipboard
            ));
            super::super::command_runtime::toggle_command_editor(&mut host);
            type_key(&mut host, Key::Named(NamedKey::Enter));
            deliver_clipboard_reply(&mut host);
            expect_toast(
                &host,
                "Paste canceled because the command editor closed; queued input canceled",
            );
            assert!(read_pty_until(&mut reader, b"", Duration::from_millis(30)).is_empty());
            return;
        }
        assert!(request_editor_paste(
            &mut host,
            tab_id,
            ClipboardKind::Clipboard
        ));
        type_key(&mut host, Key::Character(" discarded".into()));
        type_key(&mut host, Key::Named(NamedKey::Enter));
        assert_eq!(
            expire_local_pastes(&mut host, Instant::now() + LOCAL_PASTE_TIMEOUT),
            None
        );
        deliver_clipboard_reply(&mut host);
        expect_toast(
            &host,
            "Clipboard paste request expired; queued input canceled",
        );

        assert!(request_editor_paste(
            &mut host,
            tab_id,
            ClipboardKind::Clipboard
        ));
        type_key(&mut host, Key::Named(NamedKey::Enter));
        let mut processor = terminal41::TerminalProcessor::new();
        let process =
            |processor: &mut terminal41::TerminalProcessor, host: &WindowHost, bytes: &[u8]| {
                processor.process_bytes(&mut host.input.endpoints[&tab_id].terminal.lock(), bytes);
            };
        process(&mut processor, &host, b"\x1b[?2004h");
        deliver_clipboard_reply(&mut host);
        expect_toast(
            &host,
            "Paste canceled because the terminal state changed; queued input canceled",
        );
        process(&mut processor, &host, b"\x1b[?2004l");

        assert!(request_editor_paste(
            &mut host,
            tab_id,
            ClipboardKind::Clipboard
        ));

        // Hold the clipboard reply while the host processes later input.
        let press = |host: &mut WindowHost, key, code, location, unmodified, text| {
            handle_key_press(
                host,
                key,
                location,
                PhysicalKey::Code(code),
                false,
                unmodified,
                text,
            );
        };
        type_key(&mut host, Key::Named(NamedKey::Space));
        for (modifier, code, mods) in [
            (
                NamedKey::Control,
                KeyCode::ControlLeft,
                ModifiersState::CONTROL,
            ),
            (NamedKey::Shift, KeyCode::ShiftLeft, ModifiersState::SHIFT),
        ] {
            let key = Key::Named(modifier);
            handle_modifiers_changed(&mut host, mods);
            press(&mut host, key.clone(), code, KeyLocation::Left, key, None);
            if modifier == NamedKey::Shift {
                press(
                    &mut host,
                    Key::Character("T".into()),
                    KeyCode::KeyT,
                    KeyLocation::Standard,
                    Key::Character("t".into()),
                    Some("T".into()),
                );
                handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyT));
            }
            handle_key_release(&mut host, PhysicalKey::Code(code));
            handle_modifiers_changed(&mut host, ModifiersState::empty());
        }
        type_key(&mut host, Key::Character("wo".into()));
        let enter = Key::Named(NamedKey::Enter);
        press(
            &mut host,
            enter.clone(),
            KeyCode::Enter,
            KeyLocation::Standard,
            enter,
            Some("\r".into()),
        );
        type_key(&mut host, Key::Character("after enter".into()));
        assert!(super::super::shell_editing_active(
            &host.input.endpoints[&tab_id]
        ));
        assert!(read_pty_until(&mut reader, b"", Duration::from_millis(30)).is_empty());

        deliver_clipboard_reply(&mut host);
        expect_toast(
            &host,
            "Queued editor actions canceled after leaving the editor",
        );
        assert_eq!(
            read_pty_until(&mut reader, b"\r\n", timeout),
            b"<echo one Two>\r\n"
        );
        assert!(read_pty_until(&mut reader, b"", Duration::from_millis(30)).is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn a_forwarded_key_stops_repeating_when_find_takes_input() {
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
        let key = Key::Character("a".into());
        let press = |host: &mut WindowHost, repeat| {
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::KeyA),
                repeat,
                key.clone(),
                None,
            );
        };
        press(&mut host, false);
        assert_eq!(read_pty_until(&mut reader, b"a", timeout), b"a");
        assert!(run_local_action(&mut host, Action::OpenSearch, tab));
        press(&mut host, true);
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert!(endpoint.terminal.lock().search.query.is_empty());
        endpoint.writer.write(b"|").unwrap();
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");
    }

    #[test]
    #[cfg(unix)]
    fn legacy_return_and_repeat_follow_ansi_newline_mode() {
        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[20h");
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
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
        press(&mut host, false);
        assert_eq!(read_pty_until(&mut reader, b"\r\n", timeout), b"\r\n");
        press(&mut host, true);
        assert_eq!(read_pty_until(&mut reader, b"\r\n", timeout), b"\r\n");
        terminal41::TerminalProcessor::new()
            .process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b[20l");
        press(&mut host, true);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"\r|");
    }

    #[test]
    #[cfg(unix)]
    fn find_paste_never_reaches_the_child() {
        use winit::event::MouseButton;

        use super::super::tests::headless_host;
        use super::super::tests::read_pty_until;
        use super::super::tests::test_pty;
        use crate::app::AppEvent;

        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24().inner;
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "needle");
        term.update_search(SearchAction::Open);
        let (endpoint, _pty, mut reader) =
            test_pty(tab, term, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        {
            let mut state = host.render.input_state.lock();
            state.keybindings = config41::keybindings::Keybindings::defaults();
            state.cell_width = 10;
            state.cell_height = 20;
            state.tab_count = 1;
        }
        host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
        handle_key_press(
            &mut host,
            Key::Character("V".into()),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::KeyV),
            false,
            Key::Character("v".into()),
            None,
        );
        let handle_reply = |host: &mut WindowHost| loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        };
        handle_reply(&mut host);
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().search.query,
            "needle"
        );
        host.keyboard.modifiers = ModifiersState::empty();
        let height = renderer41::layout::tab_bar_height(20) + 24 * 20 + 19;
        host.metrics.window_size = (800, height);
        host.mouse.pos = (80.0, f64::from(height - 2));
        super::super::mouse::handle_mouse_input(&mut host, true, MouseButton::Right, false);
        handle_reply(&mut host);
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().search.query,
            "needleneedle"
        );
        let mut palette = super::super::command_palette_view();
        super::super::set_command_palette_query(&mut palette, "Paste".into());
        host.render.input_state.lock().command_palette = Some(palette);
        handle_key_press(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::Enter),
            false,
            Key::Named(NamedKey::Enter),
            None,
        );
        assert_eq!(
            route_local_input(
                &mut host,
                &Key::Character("X".into()),
                InputSource::Keyboard,
                None,
            ),
            None
        );
        handle_reply(&mut host);
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().search.query,
            "needleneedleneedleX"
        );

        super::super::mouse::handle_mouse_input(&mut host, true, MouseButton::Right, false);
        assert_eq!(
            route_local_input(
                &mut host,
                &Key::Named(NamedKey::Escape),
                InputSource::Keyboard,
                None,
            ),
            None
        );
        host.input.endpoints[&tab]
            .terminal
            .lock()
            .update_search(SearchAction::Open);
        handle_reply(&mut host);
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .search
                .query
                .is_empty()
        );

        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");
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

    #[cfg(unix)]
    #[test]
    fn find_dispatches_application_shortcuts_without_editing_the_query() {
        use config41::keybindings::Keybinding;
        use config41::keybindings::KeybindingConfig;
        use config41::keybindings::Keybindings;

        let (mut host, _) = super::super::tests::headless_host();
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.update_search(SearchAction::Open);
        let (endpoint, _pty, _reader) = super::super::tests::test_pty(tab, term.inner, "exec cat");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let other = TabId(2);
        let (endpoint, _other_pty, _other_reader) =
            super::super::tests::test_pty(other, TestTerm::new_80x24().inner, "exec cat");
        host.input.endpoints.insert(other, endpoint);
        {
            let mut state = host.render.input_state.lock();
            state.tab_order = vec![tab, other];
            state.keybindings = Keybindings::defaults();
        }

        for (key, physical, modifiers) in [
            (
                Key::Character("x".into()),
                KeyCode::KeyX,
                ModifiersState::ALT,
            ),
            (
                Key::Named(NamedKey::PageDown),
                KeyCode::PageDown,
                ModifiersState::CONTROL,
            ),
        ] {
            host.keyboard.modifiers = modifiers;
            handle_key_press(
                &mut host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(physical),
                false,
                key,
                None,
            );
        }
        assert!(matches!(actions.try_recv(), Ok(RenderEvent::SetActiveTab(id, _)) if id == other));
        assert_eq!(host.input.active_tab, Some(other));
        host.input.endpoints[&other]
            .terminal
            .lock()
            .update_search(SearchAction::Open);
        host.render.input_state.lock().keybindings = Keybindings::from_config(vec![
            Keybinding::from_config_entry(KeybindingConfig {
                keys: "t".into(),
                action: Action::CloseActiveTab,
            })
            .unwrap(),
        ]);
        host.keyboard.modifiers = ModifiersState::empty();
        let key = Key::Character("t".into());
        handle_key_press(
            &mut host,
            key.clone(),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::KeyT),
            false,
            key,
            None,
        );
        assert!(actions.try_recv().is_err());
        host.render.input_state.lock().keybindings = Keybindings::defaults();
        host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let key = Key::Character("T".into());
        handle_key_press(
            &mut host,
            key.clone(),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::KeyT),
            false,
            key,
            None,
        );
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::SpawnNewTab(..))
        ));
        assert!(actions.try_recv().is_err());
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .search
                .query
                .is_empty()
        );
        assert_eq!(
            host.input.endpoints[&other].terminal.lock().search.query,
            "t"
        );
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
