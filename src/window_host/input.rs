use std::path::PathBuf;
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
use winit::event::ElementState;
use winit::event::KeyEvent;
use winit::keyboard::Key;
use winit::keyboard::KeyCode;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;
use winit::window::Window;

use super::ActionOwner;
use super::CommandPaletteArgument;
use super::CommandPaletteInvocation;
use super::ForwardedKey;
use super::ForwardedKeyEncoding;
use super::InputEndpoint;
use super::InputRuntime;
use super::KeyboardRuntime;
use super::LocalPasteDestination;
use super::LocalPasteTarget;
use super::PermissionDecision;
use super::PermissionRequest;
use super::RecordingPopupState;
use super::RenderRuntime;
use super::StartupState;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::WindowMessage;
use super::accept_command_palette_selection;
use super::action_owner;
use super::active_input_target;
use super::cancel_history_confirmation;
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
use super::confirm_history_clear;
use super::copy_active_selection_to_clipboard;
use super::dec_local_function_key_selector;
use super::dec_udk_selector;
use super::delete_displayed_history_entries;
use super::dismiss_recording_popup;
use super::enqueue_persistent_command_history;
use super::history_confirmation_is_open;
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
use super::request_permission;
use super::request_window_grid_size;
use super::scroll_host_history_deletion;
use super::send;
use super::set_command_editor_view;
use super::settle_permission_modal;
use super::show_recording_completed_popup;
use super::show_recording_error_popup;
use super::show_recording_start_popup;
use super::show_toast;
use super::stop_selection_drag;
use super::toggle_command_editor;
use super::update_command_palette_query;
use super::update_history_deletion_query;
use crate::output_recording::next_recording_path;
use crate::renderer::KittyInput;
use crate::renderer::KittyKeyEventType;
use crate::renderer::RenderEvent;
use crate::renderer::ctrl_byte;
use crate::renderer::kitty_encode_ime_commit;
use crate::renderer::kitty_encode_input;
use crate::renderer::latin_shortcut_letter;
use crate::renderer::legacy_encode_named;
use crate::renderer::legacy_encode_numpad_character;
use crate::reset_tab_viewport_and_invalidate;
use crate::reset_viewport_and_invalidate;
use crate::resolve_command_palette_working_directory;
use crate::unpark_thread_if_started;

pub(crate) fn handle_recording_popup_key(
    host: &mut WindowHost,
    key: &Key,
) -> bool {
    let Some(popup) = host.modals.recording_popup.as_ref() else {
        return false;
    };
    match popup {
        RecordingPopupState::PendingStart { path } => match key {
            Key::Named(NamedKey::Enter) => {
                let path = path.clone();
                let Some(target) = active_input_target(&mut host.input) else {
                    dismiss_recording_popup(
                        &mut host.modals,
                        &host.input,
                        &mut host.render,
                        &host.startup,
                        host.window.as_ref(),
                    );
                    return true;
                };
                match target.recorder.start(path.clone()) {
                    Ok(()) => {
                        dismiss_recording_popup(
                            &mut host.modals,
                            &host.input,
                            &mut host.render,
                            &host.startup,
                            host.window.as_ref(),
                        );
                    }
                    Err(e) => {
                        show_recording_error_popup(host, e);
                    }
                }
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
        RecordingPopupState::Completed { .. } => match key {
            Key::Named(NamedKey::Enter) | Key::Named(NamedKey::Escape) => {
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
    }
}

pub(crate) fn handle_permission_modal_key(
    host: &mut WindowHost,
    key: &Key,
) {
    let Some(decision) = permission_key_decision(key) else {
        return;
    };
    if decision == PermissionDecision::Allow && !super::permission_details_fit(host) {
        return;
    }
    settle_permission_modal(host, decision);
}

fn handle_history_confirmation_key(
    host: &mut WindowHost,
    key: &Key,
) {
    match key {
        Key::Named(NamedKey::Enter) => confirm_history_clear(host),
        Key::Named(NamedKey::Escape) => cancel_history_confirmation(host),
        Key::Character(text) if text.eq_ignore_ascii_case("y") => confirm_history_clear(host),
        Key::Character(text) if text.eq_ignore_ascii_case("n") => cancel_history_confirmation(host),
        _ => {}
    }
}

fn handle_history_deletion_key(
    host: &mut WindowHost,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    if !history_deletion_is_open(&host.render) {
        return false;
    }

    match key {
        Key::Named(NamedKey::Escape) => close_history_deletion(host),
        Key::Named(NamedKey::Enter) => delete_displayed_history_entries(host),
        Key::Named(NamedKey::ArrowUp) => scroll_host_history_deletion(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
            -1,
        ),
        Key::Named(NamedKey::ArrowDown) => scroll_host_history_deletion(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
            1,
        ),
        Key::Named(NamedKey::PageUp) => scroll_host_history_deletion(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
            -12,
        ),
        Key::Named(NamedKey::PageDown) => scroll_host_history_deletion(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
            12,
        ),
        Key::Named(NamedKey::Backspace) => update_history_deletion_query(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
            |query| {
                query.pop();
            },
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

fn handle_command_palette_key(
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
                |query| {
                    query.pop();
                },
            );
            None
        }
        Key::Named(NamedKey::Enter) => accept_command_palette_selection(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        ),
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
    if !effects.host_bytes.is_empty() && !matches!(input, HostInput::FocusChanged { .. }) {
        super::suspend_shell_editing(target);
    }
    unpark_thread_if_started(&target.terminal_thread);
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
        input_context_changed: _,
        resize_request,
        bell,
        clipboard_requests,
        kitty_file_requests,
    } = effects;
    write_host_bytes(target, host_bytes, false);
    if let Some((cols, rows)) = resize_request
        && host.input.active_tab == Some(tab_id)
    {
        request_window_grid_size(host, cols, rows);
    }
    if bell && host.input.active_tab == Some(tab_id) {
        host.render.input_state.lock().pending_bell = Some(tab_id);
        unpark_thread_if_started(&host.render.thread_handle);
    }
    debug_assert!(clipboard_requests.is_empty() && kitty_file_requests.is_empty());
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
    for request in pending
        .clipboard_requests
        .into_iter()
        .map(PermissionRequest::Clipboard)
        .chain(
            pending
                .kitty_file_requests
                .into_iter()
                .map(|request| PermissionRequest::KittyFile(Box::new(request))),
        )
    {
        request_permission(host, tab_id, request);
    }
}

pub(crate) fn resolve_permission_request(
    host: &mut WindowHost,
    tab_id: TabId,
    request: PermissionRequest,
    decision: PermissionDecision,
) {
    if !host
        .input
        .endpoints
        .get(&tab_id)
        .is_some_and(|target| !target.route.exited.load(Ordering::Acquire))
    {
        return;
    }
    match request {
        PermissionRequest::Clipboard(request) => {
            resolve_clipboard_request(&mut host.input, tab_id, request, decision)
        }
        PermissionRequest::KittyFile(request) => {
            resolve_kitty_file_request(host, tab_id, *request, decision)
        }
        PermissionRequest::OpenLink(url) if decision == PermissionDecision::Allow => {
            if let Err(error) = open::that_detached(&url) {
                warn!("failed to open hyperlink: {error}");
            }
        }
        PermissionRequest::OpenLink(_) => {}
    }
}

pub(crate) fn resolve_clipboard_request(
    input: &mut InputRuntime,
    tab_id: TabId,
    request: ClipboardRequest,
    decision: PermissionDecision,
) {
    if decision != PermissionDecision::Allow {
        return;
    }
    let Some(target) = input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let host_bytes = {
        let mut terminal = target.terminal.lock();
        terminal41::io::clipboard::queue_approved_clipboard_request(
            &mut terminal,
            request,
            target.terminal_thread.get().cloned(),
        )
    };
    unpark_thread_if_started(&target.terminal_thread);
    write_host_bytes(target, host_bytes, false);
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
    if decision == PermissionDecision::Allow {
        let approved = request.clone();
        let route = Arc::downgrade(&target.route);
        let proxy = host.render.event_proxy.clone();
        if queue_kitty_file_job(move || {
            if route
                .upgrade()
                .is_some_and(|route| !route.exited.load(Ordering::Acquire))
            {
                let file = approved.prepare();
                proxy.send_tab_event(tab_id, TabMessage::KittyFileReady(Box::new(file)));
            }
        }) {
            return;
        }
        warn!("Kitty image file worker is busy");
    }
    let effects = target.terminal.lock().deny_kitty_file_request(request);
    unpark_thread_if_started(&target.terminal_thread);
    write_host_bytes(target, effects.host_bytes, false);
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
    write_host_bytes(target, effects.host_bytes, false);
}

pub(crate) fn handle_focus_event(
    input: &mut InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
    focused: bool,
) {
    if let Some(target) = active_input_target(input) {
        emit_host_input(target, HostInput::FocusChanged { focused }, true);
    }
    notify_interaction_changed(input, render, startup, window);
}

fn handle_search_key(
    terminal: &mut terminal41::Terminal,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    if !search_active(&terminal.search) {
        return false;
    }
    let action = match key {
        Key::Named(NamedKey::Escape) => SearchAction::Close,
        Key::Named(NamedKey::Backspace) => SearchAction::Backspace,
        Key::Named(NamedKey::Enter) if modifiers.shift_key() => SearchAction::Previous,
        Key::Named(NamedKey::Enter) => SearchAction::Next,
        Key::Named(NamedKey::Space) => SearchAction::Append(" "),
        Key::Character(s) => SearchAction::Append(s),
        _ => return true,
    };
    terminal.update_search(action);
    true
}

fn handle_command_editor_input(
    host: &mut WindowHost,
    tab_id: TabId,
    key: &Key,
    source: InputSource,
) -> bool {
    let config = command_editor_config(&host.render);
    if !config.enabled {
        return false;
    }
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return false;
    };
    super::adopt_shell_input(target);
    if !super::shell_editing_active(target) {
        return false;
    }
    let modifiers = source.modifiers(&host.keyboard);
    let input = match (source, key) {
        (InputSource::Ime, Key::Character(text)) => Some(EditorInput::Insert(text.to_string())),
        _ => command_editor_input(key, modifiers, config.vim_mode),
    };
    let Some(input) = input else {
        return false;
    };
    let command_words = super::editor_command_words(host, &config);
    let (editor_context, terminal_has_selection) = {
        let Some(target) = host.input.endpoints.get(&tab_id) else {
            return false;
        };
        let terminal = target.terminal.lock();
        (
            command_editor_input_context(&terminal),
            terminal.has_selection(),
        )
    };
    let control_c = plain_control_character_key(key, modifiers, "c");
    if terminal_has_selection && control_c {
        return false;
    }
    let Some(context) = editor_context else {
        return false;
    };
    let history_cwd = context.current_dir.clone();
    let history_entries = command_editor_history_entries(host, &config, history_cwd.as_deref());
    let (handled, view, submitted_command) = {
        let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
            return false;
        };
        let settings = command_editor_settings(
            &config,
            target.hooked_shell,
            context.current_dir,
            command_words,
            history_entries,
        );
        let editor_was_empty = target.command_editor.is_empty();
        let outcome = apply_input(&mut target.command_editor, input.clone(), &settings);
        match outcome {
            EditOutcome::Submitted(command) => {
                if write_host_bytes(target, vec![b'\r'], true) {
                    super::suspend_shell_editing(target);
                    (true, None, Some(command))
                } else {
                    super::restore_shell_editor(target);
                    let view =
                        command_editor_view(&mut target.command_editor, &settings, config.vim_mode);
                    (true, view, None)
                }
            }
            EditOutcome::Updated => {
                let view =
                    command_editor_view(&mut target.command_editor, &settings, config.vim_mode);
                (true, view, None)
            }
            EditOutcome::Canceled => {
                if control_c {
                    if write_host_bytes(target, vec![3], true) {
                        super::suspend_shell_editing(target);
                        (true, None, None)
                    } else {
                        super::restore_shell_editor(target);
                        let view = command_editor_view(
                            &mut target.command_editor,
                            &settings,
                            config.vim_mode,
                        );
                        (true, view, None)
                    }
                } else {
                    let view =
                        command_editor_view(&mut target.command_editor, &settings, config.vim_mode);
                    (true, view, None)
                }
            }
            EditOutcome::Ignored => {
                if ignored_command_editor_input_falls_through(
                    &input,
                    key,
                    modifiers,
                    editor_was_empty,
                ) {
                    (false, None, None)
                } else {
                    let view =
                        command_editor_view(&mut target.command_editor, &settings, config.vim_mode);
                    (true, view, None)
                }
            }
        }
    };
    if handled {
        if let (Some(command), Some(cwd)) = (submitted_command, history_cwd) {
            enqueue_persistent_command_history(host, command, cwd, &config);
        }
        reset_tab_viewport_and_invalidate(&host.input.endpoints, tab_id);
        clear_terminal_selection_for_tab(host, tab_id);
        set_command_editor_view(host, tab_id, view);
    }
    handled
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
    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if endpoint.pending_local_paste.is_some() {
        show_toast(host, "A clipboard read is already pending");
        return;
    }
    let proxy = host.render.event_proxy.clone();
    let requested_at = Instant::now();
    let started = {
        let mut terminal = endpoint.terminal.lock();
        let target = local_paste_target(&terminal, destination);
        terminal.clipboard.read_text_async(kind, move |text| {
            proxy.send_tab_event(
                tab_id,
                TabMessage::LocalPasteReady {
                    requested_at,
                    target,
                    text,
                },
            );
        })
    };
    if started {
        if destination == LocalPasteDestination::Terminal
            && endpoint.writer.begin_deferred_write().is_err()
        {
            show_toast(host, "Could not paste: terminal input is unavailable");
            return;
        }
        endpoint.pending_local_paste = Some(requested_at);
    } else {
        show_toast(host, "Could not paste: clipboard is busy or unavailable");
    }
}

// Bound how long later terminal writes can wait for the clipboard.
const LOCAL_PASTE_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) fn expire_local_pastes(
    host: &mut WindowHost,
    now: Instant,
) -> Option<Instant> {
    let mut next_deadline = None;
    let mut active_timed_out = false;
    for (&tab_id, endpoint) in &mut host.input.endpoints {
        let Some(start) = endpoint.pending_local_paste else {
            continue;
        };
        let deadline = start + LOCAL_PASTE_TIMEOUT;
        if now >= deadline {
            endpoint.pending_local_paste = None;
            let _ = endpoint.writer.finish_deferred_write(&[]);
            active_timed_out |= host.input.active_tab == Some(tab_id);
        } else {
            next_deadline =
                Some(next_deadline.map_or(deadline, |next: Instant| next.min(deadline)));
        }
    }
    if active_timed_out {
        show_toast(host, "Clipboard paste request expired");
    }
    next_deadline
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
        prompt: view::shell_prompt_document_row(terminal),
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
    if endpoint.pending_local_paste != Some(requested_at) {
        return;
    }
    endpoint.pending_local_paste = None;
    if endpoint.route.exited.load(Ordering::Acquire) {
        let _ = endpoint.writer.finish_deferred_write(&[]);
        return;
    }
    if host.input.active_tab != Some(tab_id) {
        let _ = endpoint.writer.finish_deferred_write(&[]);
        show_toast(host, "Paste canceled because the tab is no longer active");
        return;
    }
    if requested_at.elapsed() >= LOCAL_PASTE_TIMEOUT {
        let _ = endpoint.writer.finish_deferred_write(&[]);
        show_toast(host, "Clipboard paste request expired");
        return;
    }
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        let _ = endpoint.writer.finish_deferred_write(&[]);
        return;
    };
    match target.destination {
        LocalPasteDestination::Editor => {
            if local_paste_target(&endpoint.terminal.lock(), target.destination) != target {
                show_toast(host, "Paste canceled because the terminal state changed");
            } else if !super::insert_command_editor_text(host, tab_id, text) {
                show_toast(host, "Paste canceled because the command editor closed");
            }
        }
        LocalPasteDestination::Terminal => {
            let bytes = {
                let mut terminal = endpoint.terminal.lock();
                if local_paste_target(&terminal, target.destination) != target {
                    drop(terminal);
                    let _ = endpoint.writer.finish_deferred_write(&[]);
                    show_toast(host, "Paste canceled because the terminal state changed");
                    return;
                }
                apply_host_input(
                    &mut terminal,
                    HostInput::PasteText {
                        text: &text,
                        mode: terminal41::PasteMode::Terminal,
                    },
                )
                .host_bytes
            };
            super::suspend_shell_editing(endpoint);
            if endpoint.writer.finish_deferred_write(&bytes).is_err() {
                show_toast(host, "Could not paste: terminal input is full or closed");
            } else if !bytes.is_empty() {
                reset_viewport_and_invalidate(&mut endpoint.terminal.lock());
                unpark_thread_if_started(&endpoint.terminal_thread);
            }
            notify_interaction_changed(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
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
    if matches!(action, Action::Copy) {
        stop_selection_drag(&mut host.mouse);
    }
    if action == Action::OpenCommandPalette {
        open_command_palette(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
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
        if !request_editor_paste(host, tab_id, kind) {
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
            let cwd = target
                .terminal
                .lock()
                .metadata
                .current_directory
                .clone()
                .or_else(|| host.input.launch_directory.clone());
            host.render
                .event_proxy
                .send_event(WindowMessage::OpenWindow(cwd));
            true
        }
        Action::ToggleOutputRecording => {
            if target.recorder.is_active() {
                if let Some(path) = target.recorder.stop() {
                    show_recording_completed_popup(host, path);
                }
            } else if let Some(path) = next_recording_path() {
                show_recording_start_popup(host, path);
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
            if invocation.action == Action::OpenWindow =>
        {
            let cwd = host_command_palette_working_directory(host, tab_id, &argument);
            host.render
                .event_proxy
                .send_event(WindowMessage::OpenWindow(cwd));
            true
        }
        Some(CommandPaletteArgument::WorkingDirectory(argument))
            if invocation.action == Action::NewTab =>
        {
            let cwd = host_command_palette_working_directory(host, tab_id, &argument);
            if let Some(dir) = cwd.as_ref()
                && !dir.is_dir()
            {
                show_toast(host, format!("No such directory: {}", dir.display()));
                return true;
            }
            send(&mut host.render, RenderEvent::SpawnNewTab { cwd });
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

fn host_command_palette_working_directory(
    host: &WindowHost,
    tab_id: TabId,
    argument: &str,
) -> Option<PathBuf> {
    let current_dir = host
        .input
        .endpoints
        .get(&tab_id)
        .and_then(|target| target.terminal.lock().metadata.current_directory.clone())
        .or_else(|| host.input.launch_directory.clone());
    resolve_command_palette_working_directory(current_dir, argument)
}

pub(crate) fn handle_key_event(
    host: &mut WindowHost,
    event: KeyEvent,
    key_without_modifiers: Key,
    text_with_all_modifiers: Option<smol_str::SmolStr>,
) {
    let KeyEvent {
        logical_key: key,
        location,
        physical_key: physical,
        repeat,
        ..
    } = event;
    if repeat
        && (host.modals.permission_modal.is_some() || host.modals.history_confirmation.is_some())
    {
        return;
    }
    if repeat && let Some(forwarded) = host.keyboard.forwarded_keys.get(&physical).cloned() {
        forward_recorded_repeat(
            host,
            physical,
            &key,
            text_with_all_modifiers.as_deref(),
            forwarded,
        );
        return;
    }
    let modifiers = host.keyboard.modifiers;
    let latin_key =
        latin_shortcut_letter(&key, physical).map(|ch| Key::Character(ch.to_string().into()));
    let local_key = if modifiers.control_key() && !modifiers.alt_key() {
        latin_key.as_ref().unwrap_or(&key)
    } else {
        &key
    };
    let Some(active_tab_id) = route_local_input(host, local_key, InputSource::Keyboard) else {
        return;
    };

    let bindings = keybindings(&host.render);
    let binding = bindings.lookup(&key, modifiers).or_else(|| {
        if modifiers.intersects(ModifiersState::CONTROL | ModifiersState::SUPER)
            && !modifiers.alt_key()
        {
            return bindings.lookup(latin_key.as_ref()?, modifiers);
        }
        None
    });
    if let Some(action) = binding {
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

    if let Some(selector) = dec_udk_selector(&key, host.keyboard.modifiers) {
        let bytes = { target.terminal.lock().user_defined_key(selector) };
        if let Some(bytes) = bytes {
            if target.writer.write(&bytes).is_err() {
                return;
            }
            super::handoff_shell_input(target, &bytes);
            reset_viewport_and_invalidate(&mut target.terminal.lock());
            record_forwarded_key(
                &mut host.keyboard,
                physical,
                active_tab_id,
                ForwardedKeyEncoding::Sequence(bytes),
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

    let (kitty_flags, c1_mode) = {
        let terminal = target.terminal.lock();
        (terminal.kitty_keyboard.current(), terminal.modes.c1_mode)
    };
    let kitty_modifiers = kitty_event_modifiers(&key, &host.keyboard);
    if let Some(bytes) = kitty_encode_input(
        KittyInput {
            key: &key,
            key_without_modifiers: &key_without_modifiers,
            text: text_with_all_modifiers.as_deref(),
            location,
            physical,
            modifiers: kitty_modifiers,
            lock_keys: native_lock_keys(),
            event_type: KittyKeyEventType::Press,
        },
        kitty_flags,
        c1_mode,
    ) {
        if target.writer.write(&bytes).is_err() {
            return;
        }
        super::handoff_shell_input(target, &bytes);
        reset_viewport_and_invalidate(&mut target.terminal.lock());
        record_forwarded_key(
            &mut host.keyboard,
            physical,
            active_tab_id,
            ForwardedKeyEncoding::Terminal {
                key: key.clone(),
                key_without_modifiers: key_without_modifiers.clone(),
                location,
                release_reported: kitty_flags.contains(terminal41::KittyFlags::REPORT_EVENT_TYPES),
            },
        );
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
        return;
    }

    if host.keyboard.modifiers.control_key()
        && match &key {
            Key::Character(c) => ctrl_byte(c).or_else(|| {
                let letter = latin_shortcut_letter(&key, physical)?;
                Some(letter as u8 - b'a' + 1)
            }),
            Key::Named(NamedKey::Space) => Some(0x00),
            _ => None,
        } == Some(0x03)
    {
        crate::perf_ctrl_c::record_ctrl_c_hit(active_tab_id);
    }

    let (app_cursor_keys, app_keypad, c1_mode) = {
        let terminal = target.terminal.lock();
        (
            view::app_cursor_keys(terminal.active()),
            view::app_keypad(terminal.active()),
            terminal.modes.c1_mode,
        )
    };

    let bytes = legacy_encode_key(
        &key,
        location,
        physical,
        host.keyboard.modifiers,
        app_cursor_keys,
        app_keypad,
        c1_mode,
    );

    if let Some(bytes) = bytes {
        if target.writer.write(&bytes).is_err() {
            return;
        }
        super::handoff_shell_input(target, &bytes);
        reset_viewport_and_invalidate(&mut target.terminal.lock());
        record_forwarded_key(
            &mut host.keyboard,
            physical,
            active_tab_id,
            ForwardedKeyEncoding::Terminal {
                key: key.clone(),
                key_without_modifiers: key_without_modifiers.clone(),
                location,
                release_reported: false,
            },
        );
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
    }
}

pub(crate) fn handle_key_release(
    host: &mut WindowHost,
    event: KeyEvent,
) {
    let Some(forwarded) = host.keyboard.forwarded_keys.remove(&event.physical_key) else {
        return;
    };
    let ForwardedKeyEncoding::Terminal {
        key: press_key,
        key_without_modifiers,
        location,
        release_reported,
    } = forwarded.encoding
    else {
        return;
    };
    if !release_reported {
        return;
    }
    let tab_id = forwarded.tab_id;
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let (flags, c1_mode) = {
        let terminal = target.terminal.lock();
        (terminal.kitty_keyboard.current(), terminal.modes.c1_mode)
    };
    if !flags.contains(terminal41::KittyFlags::REPORT_EVENT_TYPES) {
        return;
    }
    let key = forwarded_logical_key(&press_key, &event.logical_key);
    let modifiers = kitty_event_modifiers(key, &host.keyboard);
    let Some(bytes) = kitty_encode_input(
        KittyInput {
            key,
            key_without_modifiers: &key_without_modifiers,
            text: None,
            location,
            physical: event.physical_key,
            modifiers,
            lock_keys: native_lock_keys(),
            event_type: KittyKeyEventType::Release,
        },
        flags,
        c1_mode,
    ) else {
        return;
    };
    reset_viewport_and_invalidate(&mut target.terminal.lock());
    let _ = target.writer.write(&bytes);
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
    encoding: ForwardedKeyEncoding,
) {
    keyboard
        .forwarded_keys
        .insert(physical, ForwardedKey { tab_id, encoding });
}

fn forward_recorded_repeat(
    host: &mut WindowHost,
    physical: PhysicalKey,
    current_key: &Key,
    current_text: Option<&str>,
    forwarded: ForwardedKey,
) {
    let Some(target) = host.input.endpoints.get_mut(&forwarded.tab_id) else {
        return;
    };
    let bytes = match &forwarded.encoding {
        ForwardedKeyEncoding::Sequence(bytes) => Some(bytes.clone()),
        ForwardedKeyEncoding::Terminal {
            key: press_key,
            key_without_modifiers,
            location,
            ..
        } => {
            let (flags, app_cursor_keys, app_keypad, c1_mode) = {
                let terminal = target.terminal.lock();
                (
                    terminal.kitty_keyboard.current(),
                    view::app_cursor_keys(terminal.active()),
                    view::app_keypad(terminal.active()),
                    terminal.modes.c1_mode,
                )
            };
            let key = forwarded_logical_key(press_key, current_key);
            let modifiers = kitty_event_modifiers(key, &host.keyboard);
            kitty_encode_input(
                KittyInput {
                    key,
                    key_without_modifiers,
                    text: current_text,
                    location: *location,
                    physical,
                    modifiers,
                    lock_keys: native_lock_keys(),
                    event_type: KittyKeyEventType::Repeat,
                },
                flags,
                c1_mode,
            )
            .or_else(|| {
                legacy_encode_key(
                    key,
                    *location,
                    physical,
                    modifiers,
                    app_cursor_keys,
                    app_keypad,
                    c1_mode,
                )
            })
        }
    };
    let Some(bytes) = bytes else {
        return;
    };
    super::handoff_shell_input(target, &bytes);
    reset_viewport_and_invalidate(&mut target.terminal.lock());
    let _ = target.writer.write(&bytes);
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
    location: winit::keyboard::KeyLocation,
    physical: PhysicalKey,
    modifiers: ModifiersState,
    app_cursor_keys: bool,
    app_keypad: bool,
    c1_mode: terminal41::C1Mode,
) -> Option<Vec<u8>> {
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
            legacy_encode_numpad_character(c, location, physical, modifiers, app_keypad, c1_mode)
                .or_else(|| {
                    if modifiers.alt_key() {
                        let mut bytes = vec![0x1b];
                        bytes.extend_from_slice(c.as_bytes());
                        Some(bytes)
                    } else {
                        Some(c.as_bytes().to_vec())
                    }
                })
        }
        Key::Named(named) => legacy_encode_named(
            *named,
            location,
            modifiers,
            app_cursor_keys,
            app_keypad,
            c1_mode,
        ),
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
    input: &mut InputRuntime,
    keyboard: &mut KeyboardRuntime,
    mods: ModifiersState,
) {
    let old = keyboard.modifiers;
    keyboard.modifiers = mods;

    let Some(target) = active_input_target(input) else {
        return;
    };

    let changes = [
        (
            terminal41::DecModifierKey::LeftShift,
            old.shift_key(),
            mods.shift_key(),
        ),
        (
            terminal41::DecModifierKey::Ctrl,
            old.control_key(),
            mods.control_key(),
        ),
        (
            terminal41::DecModifierKey::LeftAltFunction,
            old.alt_key(),
            mods.alt_key(),
        ),
    ];

    let bytes = {
        let terminal = target.terminal.lock();
        let mut bytes = Vec::new();
        for (key, was_pressed, is_pressed) in changes {
            if was_pressed == is_pressed {
                continue;
            }
            if let Some(report) = terminal.dec_modifier_key_report(key, is_pressed) {
                bytes.extend(report);
            }
        }
        bytes
    };
    write_host_bytes(target, bytes, false);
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

#[cfg(windows)]
fn native_lock_keys() -> terminal41::KittyKeys {
    use terminal41::KittyKeys;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_CAPITAL;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_NUMLOCK;

    // The low bit is the toggle state associated with this message queue.
    // SAFETY: These are valid virtual-key codes and the API takes no pointers.
    unsafe {
        let mut locks = KittyKeys::empty();
        locks.set(
            KittyKeys::CAPS_LOCK,
            GetKeyState(i32::from(VK_CAPITAL)) & 1 != 0,
        );
        locks.set(
            KittyKeys::NUM_LOCK,
            GetKeyState(i32::from(VK_NUMLOCK)) & 1 != 0,
        );
        locks
    }
}

#[cfg(not(windows))]
fn native_lock_keys() -> terminal41::KittyKeys {
    terminal41::KittyKeys::empty()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputSource {
    Keyboard,
    Ime,
}

impl InputSource {
    fn modifiers(
        self,
        keyboard: &KeyboardRuntime,
    ) -> ModifiersState {
        match self {
            Self::Keyboard => keyboard.modifiers,
            Self::Ime => ModifiersState::empty(),
        }
    }
}

/// Returns the terminal target only when no local owner consumed the input.
fn route_local_input(
    host: &mut WindowHost,
    key: &Key,
    source: InputSource,
) -> Option<TabId> {
    if host.modals.permission_modal.is_some() {
        if source == InputSource::Keyboard {
            handle_permission_modal_key(host, key);
        }
        return None;
    }
    if history_confirmation_is_open(&host.render) {
        if source == InputSource::Keyboard {
            handle_history_confirmation_key(host, key);
        }
        return None;
    }
    if source == InputSource::Keyboard
        && host.keyboard.ime_preedit_active
        && matches!(key, Key::Character(_))
    {
        return None;
    }

    if super::handle_window_picker_key(host, key) {
        return None;
    }
    let tab_id = host.input.active_tab?;
    let modifiers = source.modifiers(&host.keyboard);
    if handle_command_palette_key(host, tab_id, key, modifiers)
        || handle_history_deletion_key(host, key, modifiers)
    {
        return None;
    }
    if host.modals.recording_popup.is_some() {
        if source == InputSource::Keyboard {
            handle_recording_popup_key(host, key);
        }
        return None;
    }

    let target = host.input.endpoints.get(&tab_id)?;
    if handle_search_key(&mut target.terminal.lock(), key, modifiers) {
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
        return None;
    }
    (!handle_command_editor_input(host, tab_id, key, source)).then_some(tab_id)
}

pub(crate) fn handle_ime_commit(
    host: &mut WindowHost,
    text: &str,
) {
    if text.is_empty() {
        return;
    }
    let key = Key::Character(text.into());
    let Some(tab_id) = route_local_input(host, &key, InputSource::Ime) else {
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
    super::handoff_shell_input(target, &bytes);
    write_host_bytes(target, bytes, true);
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

#[cfg(test)]
mod tests {
    use terminal41::test_support::TestTerm;

    use super::*;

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
}
