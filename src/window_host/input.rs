#[cfg(test)]
use crate::window_host::CommandMessage;
#[cfg(test)]
use crate::window_host::TabLifecycleMessage;
use crate::window_host::interaction::PtyWriteKind;
pub(super) mod editor;
mod modal;

use std::io;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use config41::CommandEditorConfig;
use config41::keybindings::Action;
use config41::keybindings::Keybindings;
use input_encoding41::kitty_encode_ime_commit;
use input_encoding41::latin_shortcut_letter;
use terminal41::HostInput;
use terminal41::PasteMode;
use terminal41::Terminal;
use terminal41::apply_host_input;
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

use self::editor::EditorInputOrigin;
use self::editor::handle_command_editor_input_with_config;
#[cfg(test)]
pub(crate) use self::modal::handle_command_palette_key;
#[cfg(test)]
use self::modal::handle_history_deletion_key;
use self::modal::handle_modal_input;
use super::ForwardedKeyEncoding;
use super::ImeOwner;
use super::InputEndpoint;
use super::InputOverlay;
use super::InputRuntime;
use super::KeyboardRuntime;
use super::LocalKeyOwner;
use super::ModalInput;
#[cfg(test)]
use super::PermissionRequest;
use super::ViewId;
use super::WindowHost;
use super::actions::dispatch_action;
use super::enqueue_persistent_command_history;
use super::keyboard::DesktopKeyEvent;
use super::keyboard::TerminalKeySnapshot;
use super::keyboard::forward_key_press;
use super::keyboard::forward_recorded_repeat;
use super::keyboard::handle_key_release;
use super::keyboard::kitty_event_modifiers;
use super::keyboard::native_option_text;
use super::paste::cancel_paste_for_interrupt;
use super::paste::note_input_after_paste;
use super::paste::queue_search_key_during_paste;
use super::paste::submit_guard::cancel_rejected_paste_submit;
use super::paste::submit_guard::is_paste_submit_key;
use super::plain_control_character_key;
#[cfg(test)]
pub(crate) use super::recording::handle_recording_popup_key;
use super::state::InputState;
use super::terminal_state::PASTE_TARGET_CHANGED;
use super::terminal_state::PasteTerminalState;
use crate::window_host::command_palette::CommandPaletteInvocation;
use crate::window_host::command_runtime::refresh_command_editor_view_for_tab;
use crate::window_host::events::sizing::request_window_grid_size;
#[cfg(test)]
use crate::window_host::history_actions::close_history_deletion;
#[cfg(test)]
use crate::window_host::history_actions::history_deletion_is_open;
use crate::window_host::interaction::show_toast;

pub(super) fn reset_viewport_and_invalidate(terminal: &mut Terminal) {
    terminal.set_viewport_offset(0);
}

pub(super) fn emit_popup_rerun_paste(
    target: &mut InputEndpoint,
    expected: PasteTerminalState,
    text: &str,
    mode: PasteMode,
) -> Result<(), &'static str> {
    let mut terminal = target.terminal.lock();
    if !target.paste_target_matches(expected, &terminal) {
        return Err(PASTE_TARGET_CHANGED);
    }
    let bracketed = match mode {
        PasteMode::Bracketed => true,
        PasteMode::Terminal => expected.bracketed(),
        PasteMode::Clipboard(_) => expected.bracketed() && !terminal.paste_events_enabled(),
    };
    let bytes = apply_host_input(&mut terminal, HostInput::PasteText { text, mode }).host_bytes;
    if bytes.is_empty() {
        return Ok(());
    }
    let len = bytes.len();
    // Queue an independent paste without taking over a deferred clipboard read.
    target
        .writer
        .write_edit_paste(bytes, 0..len, bracketed)
        .map_err(|_| "Could not paste: terminal input is full or closed")?;
    super::shell_editing::invalidate_shell_submission(&mut target.shell_editor.editing, &terminal);
    let prompt = terminal.shell_prompt_id();
    reset_viewport_and_invalidate(&mut terminal);
    drop(terminal);
    super::shell_editing::suspend_shell_editing_at(&mut target.shell_editor.editing, prompt);
    target.terminal_thread.notify();
    Ok(())
}

#[cfg(test)]
pub(crate) fn apply_terminal_effects(
    host: &mut WindowHost,
    tab_id: ViewId,
    effects: terminal41::TerminalEffects,
) {
    let writer = host.input.endpoints[&tab_id].writer.reply_writer();
    if let Some(message) = crate::session::PendingEffects::default().publish(&writer, effects) {
        host.handle_tab_message(tab_id, message);
    }
}

pub(super) fn apply_window_effects(
    host: &mut WindowHost,
    tab_id: ViewId,
    effects: crate::session::WindowEffects,
) {
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let crate::session::WindowEffects {
        reply_error,
        input_context_changed,
        resize_request,
        notification,
        kitty_notifications,
        pointer_changed,
        bell,
        command_finished,
    } = effects;
    if input_context_changed
        && let Some((request, key)) = super::shell_editing::confirm_shell_submission(target)
    {
        enqueue_persistent_command_history(host, request, key);
    }
    if let Some(error) = reply_error {
        host.show_pty_write_error(error, PtyWriteKind::Reply);
    }
    if let Some(message) = notification {
        crate::notifications::send(message);
    }
    for message in kitty_notifications.into_messages() {
        super::notifications::kitty_message(host, tab_id, message);
    }
    if pointer_changed && host.input.active_tab == Some(tab_id) {
        super::mouse::update_pointer(host);
    }
    if let Some((cols, rows)) = resize_request
        && host.input.active_tab == Some(tab_id)
    {
        request_window_grid_size(host, cols, rows);
    }
    if bell {
        let bell_visible = host.input.active_tab == Some(tab_id)
            || host
                .render
                .input_state
                .lock()
                .visible_panes
                .contains(&tab_id);
        if bell_visible {
            host.render.input_state.lock().pending_bell = Some(tab_id);
            host.render.thread_handle.notify();
        }
    }
    if let Some(exit) = command_finished {
        super::notifications::command_finished(host, tab_id, Some(exit.into()));
    }
    if !input_context_changed {
        return;
    }
    let has_cached_editor_view = {
        let state = host.render.input_state.lock();
        state.command_editor_views.contains_key(&tab_id)
    };
    if host.input.active_tab == Some(tab_id) || has_cached_editor_view {
        refresh_command_editor_view_for_tab(host, tab_id);
    }
}

const FOCUS_RETRY_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy)]
pub(crate) struct PendingFocusReport {
    focused: bool,
    retry_at: Instant,
}

pub(super) fn report_terminal_focus(
    target: &mut InputEndpoint,
    focused: bool,
    now: Instant,
) -> io::Result<()> {
    // Re-read the terminal modes on retry in case the application disabled
    // focus reports.
    let effects = apply_host_input(
        &mut target.terminal.lock(),
        HostInput::FocusChanged { focused },
    );
    target.pending_focus_report = None;
    match target.writer.write_focus_report(effects.host_bytes) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            // The latest transition replaces any earlier report that could not
            // be queued.
            target.pending_focus_report = Some(PendingFocusReport {
                focused,
                retry_at: now + FOCUS_RETRY_INTERVAL,
            });
            Ok(())
        }
        result => result,
    }
}

pub(super) fn retry_focus_reports(
    host: &mut WindowHost,
    now: Instant,
) -> Option<Instant> {
    let mut error = None;
    let mut deadline = None;
    for target in host.input.endpoints.values_mut() {
        if let Some(pending) = target.pending_focus_report
            && now >= pending.retry_at
            && let Err(failure) = report_terminal_focus(target, pending.focused, now)
        {
            error = Some(failure);
        }
        if let Some(pending) = target.pending_focus_report {
            deadline =
                Some(deadline.map_or(pending.retry_at, |next: Instant| next.min(pending.retry_at)));
        }
    }
    if let Some(error) = error {
        host.show_pty_write_error(error, PtyWriteKind::Reply);
    }
    deadline
}

enum QueryEdit<'a> {
    Backspace,
    Append(&'a str),
}

impl QueryEdit<'_> {
    fn apply(
        self,
        query: &mut String,
    ) {
        match self {
            Self::Append(text) => query.push_str(text),
            Self::Backspace => {
                if let Some((start, _)) = query.grapheme_indices(true).next_back() {
                    query.truncate(start);
                }
            }
        }
    }
}

fn text_query_edit(
    key: &Key,
    modifiers: ModifiersState,
    allow_modified_backspace: bool,
) -> Option<QueryEdit<'_>> {
    let modified =
        modifiers.intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER);
    match key {
        Key::Named(NamedKey::Backspace) if !modified || allow_modified_backspace => {
            Some(QueryEdit::Backspace)
        }
        Key::Named(NamedKey::Space) if !modified => Some(QueryEdit::Append(" ")),
        Key::Character(text) if !modified => Some(QueryEdit::Append(text)),
        _ => None,
    }
}

fn is_toggle_regex_key(
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    if modifiers.shift_key() || modifiers.super_key() {
        return false;
    }
    let single_modifier = modifiers.control_key() ^ modifiers.alt_key();
    single_modifier && matches!(key, Key::Character(actual) if actual.eq_ignore_ascii_case("r"))
}

fn search_query_key(
    key: &Key,
    modifiers: ModifiersState,
) -> Option<SearchAction<'_>> {
    if is_toggle_regex_key(key, modifiers) {
        return Some(SearchAction::ToggleRegex);
    }
    match text_query_edit(key, modifiers, false) {
        Some(QueryEdit::Append(text)) => return Some(SearchAction::Append(text)),
        Some(QueryEdit::Backspace) => return Some(SearchAction::Backspace),
        None => {}
    }
    if modifiers.intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER) {
        return None;
    }
    match key {
        Key::Named(NamedKey::Escape) => Some(SearchAction::Close),
        Key::Named(NamedKey::Enter) if modifiers.shift_key() => Some(SearchAction::Previous),
        Key::Named(NamedKey::Enter) => Some(SearchAction::Next),
        _ => None,
    }
}

pub(super) fn handle_search_key(
    terminal: &mut terminal41::Terminal,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    if !terminal.search().is_active() {
        return false;
    }
    if let Some(action) = search_query_key(key, modifiers) {
        terminal.update_search(action);
    }
    true
}

pub(crate) fn handle_key_event(
    host: &mut WindowHost,
    event: KeyEvent,
    queued_preedit: Option<bool>,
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
        queued_preedit,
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
    queued_preedit: Option<bool>,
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
        .effective_modifiers()
        .intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER)
    {
        modified_text
    } else {
        text.or(modified_text)
    }
    .map(smol_str::SmolStr::new);
    handle_key_press_with_preedit(
        host,
        key,
        location,
        physical,
        repeat,
        key_without_modifiers,
        text,
        queued_preedit,
        true,
    );
}

fn lookup_binding(
    bindings: &Keybindings,
    key: &Key,
    key_without_modifiers: &Key,
    latin_key: Option<&Key>,
    modifiers: ModifiersState,
) -> Option<Action> {
    bindings
        .lookup_match(key, modifiers)
        .or_else(|| {
            #[cfg(not(target_os = "macos"))]
            let _ = key_without_modifiers;
            #[cfg(target_os = "macos")]
            if modifiers.alt_key() {
                return bindings.lookup_match(key_without_modifiers, modifiers);
            }
            if modifiers.intersects(ModifiersState::CONTROL | ModifiersState::SUPER)
                && !modifiers.alt_key()
            {
                return bindings.lookup_match(latin_key?, modifiers);
            }
            None
        })
        .and_then(config41::keybindings::KeybindingAction::into_action)
}

fn normalized_local_key<'a>(
    key: &'a Key,
    latin_key: Option<&'a Key>,
    modifiers: ModifiersState,
) -> &'a Key {
    if modifiers.control_key() && !modifiers.alt_key() {
        latin_key.unwrap_or(key)
    } else {
        key
    }
}

pub(super) fn is_dedicated_new_tab_shortcut(
    host: &WindowHost,
    key: &Key,
    key_without_modifiers: &Key,
    physical: PhysicalKey,
    modifiers: ModifiersState,
) -> bool {
    let latin_key = latin_shortcut_letter(key.into(), physical.into())
        .map(|ch| Key::Character(ch.to_string().into()));
    let local_key = normalized_local_key(key, latin_key.as_ref(), modifiers);
    // These keys might edit Find when replayed. Keep the original input
    // instead of committing to a tab open before its destination is known.
    if search_query_key(local_key, modifiers).is_some() {
        return false;
    }
    lookup_binding(
        &host.render.input_state.lock().keybindings,
        key,
        key_without_modifiers,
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

#[cfg(test)]
pub(super) fn handle_key_press(
    host: &mut WindowHost,
    key: Key,
    location: KeyLocation,
    physical: PhysicalKey,
    repeat: bool,
    key_without_modifiers: Key,
    text_with_all_modifiers: Option<smol_str::SmolStr>,
) {
    handle_key_press_with_preedit(
        host,
        key,
        location,
        physical,
        repeat,
        key_without_modifiers,
        text_with_all_modifiers,
        None,
        false,
    );
}

fn handle_key_press_with_preedit(
    host: &mut WindowHost,
    key: Key,
    location: KeyLocation,
    physical: PhysicalKey,
    repeat: bool,
    key_without_modifiers: Key,
    text_with_all_modifiers: Option<smol_str::SmolStr>,
    queued_preedit: Option<bool>,
    validate_ime_owner: bool,
) {
    let fresh_non_modifier = !repeat && !is_standalone_modifier(&key);
    let rejected_paste_submit = if fresh_non_modifier {
        host.keyboard.rejected_paste_submit.take()
    } else {
        None
    };
    let modifiers = host.keyboard.effective_modifiers();
    let latin_key = latin_shortcut_letter((&key).into(), physical.into())
        .map(|ch| Key::Character(ch.to_string().into()));
    let routing = {
        let state = host.render.input_state.lock();
        KeyRoutingSnapshot {
            overlay: input_overlay_from_state(host, &state),
            editor_config: Arc::clone(&state.command_editor_config),
            binding: lookup_binding(
                &state.keybindings,
                &key,
                &key_without_modifiers,
                latin_key.as_ref(),
                modifiers,
            ),
        }
    };
    let (target, terminal) = resolve_target(
        host,
        routing.overlay,
        &routing.editor_config,
        Some((&key, modifiers)),
    );
    if validate_ime_owner
        && !(queued_preedit.is_some() && host.keyboard.ime_owner == Some(ImeOwner::PendingTab))
    {
        host.cancel_stale_ime_owner(target.ime_owner(&host.input));
    }
    if let InputTarget::Overlay(menu @ (InputOverlay::TabMenu | InputOverlay::GutterMenu)) = target
    {
        handle_menu_key_press(host, menu, &key, physical, repeat, fresh_non_modifier);
        return;
    }
    if matches!(target, InputTarget::Unassigned) && host.input.active_tab.is_none() {
        return;
    }
    let owner = target.local_key_owner();
    let kitty_modifiers = kitty_event_modifiers(&key, &host.keyboard);
    let native_text = native_option_text(
        &key,
        &key_without_modifiers,
        text_with_all_modifiers.as_deref(),
        kitty_modifiers,
    );
    let control_key = latin_key.as_ref().unwrap_or(&key);
    let interrupt_key =
        plain_control_character_key(control_key, modifiers, "c").then_some(control_key);
    let local_key = normalized_local_key(&key, latin_key.as_ref(), modifiers);
    let binding = routing.binding;
    let Some(reject_paste_submit) = prepare_key_paste_guard(
        host,
        owner,
        &key,
        physical,
        modifiers,
        binding,
        rejected_paste_submit,
        fresh_non_modifier,
    ) else {
        return;
    };
    // Find takes priority for query editing and navigation. Check the same
    // shortcut for press and repeat so a local press cannot become a shortcut.
    let shortcut = binding.filter(|&action| {
        !matches!(owner, Some(LocalKeyOwner::Modal(_)))
            && (!matches!(owner, Some(LocalKeyOwner::Find(_)))
                || action == Action::Paste
                || search_query_key(local_key, modifiers).is_none())
    });
    if repeat {
        let suppress_command_repeat =
            interrupt_key.is_some() || plain_control_character_key(local_key, modifiers, "m");
        let suppress_find_repeat = native_text.is_none()
            && matches!(
                search_query_key(local_key, modifiers),
                Some(SearchAction::ToggleRegex)
            );
        if !handle_key_repeat(
            host,
            owner,
            shortcut,
            physical,
            &key,
            suppress_command_repeat,
            suppress_find_repeat,
            text_with_all_modifiers.as_deref(),
        ) {
            return;
        }
    } else if let Some(owner) = owner {
        let non_repeating_find_toggle = matches!(owner, LocalKeyOwner::Find(_))
            && native_text.is_none()
            && matches!(
                search_query_key(local_key, modifiers),
                Some(SearchAction::ToggleRegex)
            );
        if non_repeating_find_toggle {
            host.keyboard.local_keys.remove(&physical);
        } else {
            host.keyboard.local_keys.insert(physical, owner);
        }
    } else {
        host.keyboard.local_keys.remove(&physical);
    }
    if let Some(action) = shortcut {
        if let Some(active_tab_id) = host.input.active_tab {
            dispatch_key_shortcut(host, active_tab_id, physical, action);
        }
        return;
    }

    let Some(active_tab_id) = route_input(
        host,
        target,
        &routing.editor_config,
        local_key,
        if native_text.is_some() {
            InputSource::NativeOption
        } else {
            InputSource::Keyboard
        },
        text_with_all_modifiers.as_ref(),
        queued_preedit,
        interrupt_key,
    ) else {
        return;
    };

    // Let local handlers process their repeats, but do not send an orphan
    // terminal repeat when no forwarded press owns the physical key.
    if repeat {
        return;
    }

    let Some(terminal) = terminal else { return };
    forward_key_press(
        host,
        active_tab_id,
        terminal,
        DesktopKeyEvent {
            key: &key,
            key_without_modifiers: &key_without_modifiers,
            text: text_with_all_modifiers.as_deref(),
            location,
            physical,
            modifiers: kitty_modifiers,
        },
        native_text,
        interrupt_key.is_some(),
        reject_paste_submit,
    );
}

fn handle_menu_key_press(
    host: &mut WindowHost,
    menu: InputOverlay,
    key: &Key,
    physical: PhysicalKey,
    repeat: bool,
    fresh_non_modifier: bool,
) {
    if fresh_non_modifier {
        note_input_after_paste(host);
    }
    host.keyboard.local_keys.remove(&physical);
    if !repeat && *key == Key::Named(NamedKey::Escape) {
        if menu == InputOverlay::TabMenu {
            crate::window_host::interaction::update_tab_context_menu(&host.render, None);
        } else {
            crate::window_host::mouse::close_gutter_popup(&host.render, &host.input);
        }
        host.notify_interaction_changed();
    }
}

fn prepare_key_paste_guard(
    host: &mut WindowHost,
    owner: Option<LocalKeyOwner>,
    key: &Key,
    physical: PhysicalKey,
    modifiers: ModifiersState,
    binding: Option<Action>,
    rejected_paste_submit: Option<super::paste::submit_guard::RejectedPasteSubmit>,
    fresh_non_modifier: bool,
) -> Option<bool> {
    let editor = matches!(owner, Some(LocalKeyOwner::Editor(_)));
    let command_tab = match owner {
        Some(LocalKeyOwner::Editor(tab) | LocalKeyOwner::Terminal(tab)) => Some(tab),
        _ => None,
    };
    let submit = is_paste_submit_key(key, physical, modifiers, editor);
    let reject_paste_submit = binding.is_none()
        && rejected_paste_submit.is_some_and(|guard| guard.blocks(command_tab, Instant::now()));
    if reject_paste_submit && submit {
        cancel_rejected_paste_submit(host, physical);
        return None;
    }
    if fresh_non_modifier && (submit || command_tab.is_none() || binding.is_some()) {
        note_input_after_paste(host);
    }
    Some(reject_paste_submit)
}

fn dispatch_key_shortcut(
    host: &mut WindowHost,
    active_tab_id: ViewId,
    physical: PhysicalKey,
    action: Action,
) {
    // A dispatched shortcut never gives the current field ownership of
    // its repeats, even if changing modifiers removes the binding.
    if let Some(shortcut_owner) = shortcut_repeat_owner(action, active_tab_id) {
        host.keyboard.local_keys.insert(physical, shortcut_owner);
    } else {
        host.keyboard.local_keys.remove(&physical);
    }
    dispatch_action(
        host,
        CommandPaletteInvocation {
            action,
            argument: None,
        },
        active_tab_id,
    );
}

fn shortcut_repeat_owner(
    action: Action,
    tab: ViewId,
) -> Option<LocalKeyOwner> {
    action.repeats_on_hold().then_some(LocalKeyOwner::Shortcut {
        action,
        tab: if matches!(
            action,
            Action::NextTab
                | Action::PrevTab
                | Action::FocusPaneLeft
                | Action::FocusPaneRight
                | Action::FocusPaneUp
                | Action::FocusPaneDown
                | Action::FocusNextPane
                | Action::FocusPrevPane
        ) {
            None
        } else {
            Some(tab)
        },
    })
}

fn handle_key_repeat(
    host: &mut WindowHost,
    owner: Option<LocalKeyOwner>,
    shortcut: Option<Action>,
    physical: PhysicalKey,
    key: &Key,
    suppress_command_repeat: bool,
    suppress_find_repeat: bool,
    text: Option<&str>,
) -> bool {
    if let Some(forwarded) = host.keyboard.forwarded_keys.get(&physical) {
        if owner == Some(LocalKeyOwner::Terminal(forwarded.tab_id)) {
            forward_recorded_repeat(host, physical, key, text);
        }
        return false;
    }
    let Some(owner) = owner else { return false };
    let repeat_owner = if let Some(action) = shortcut {
        host.input
            .active_tab
            .and_then(|tab| shortcut_repeat_owner(action, tab))
    } else {
        Some(owner)
    };
    if repeat_owner.is_none() || host.keyboard.local_keys.get(&physical).copied() != repeat_owner {
        return false;
    }
    match owner {
        LocalKeyOwner::Modal(
            ModalInput::Permission | ModalInput::Confirmation | ModalInput::Recording,
        ) => false,
        LocalKeyOwner::Modal(ModalInput::HistoryDeletion) => *key != Key::Named(NamedKey::Enter),
        LocalKeyOwner::Editor(_) | LocalKeyOwner::Terminal(_) => {
            !matches!(key, Key::Named(NamedKey::Enter | NamedKey::Escape))
                && !suppress_command_repeat
        }
        LocalKeyOwner::Find(_) => !suppress_find_repeat,
        _ => true,
    }
}

pub(super) fn sync_url_hover_modifiers(host: &mut WindowHost) {
    let mods = host.keyboard.effective_modifiers();
    let new_url_mods = super::state::UrlHoverModifiers {
        ctrl_no_alt: mods.control_key() && !mods.alt_key(),
        shift: mods.shift_key(),
    };
    let in_resize_border =
        new_url_mods.ctrl_no_alt && super::mouse::pointer_on_window_resize_border(host);
    let notify_url_hover = {
        let mut state = host.render.input_state.lock();
        let prev = state.url_hover_modifiers;
        let prev_border = state.pointer_in_resize_border;
        state.url_hover_modifiers = new_url_mods;
        if new_url_mods.ctrl_no_alt {
            state.pointer_in_resize_border = in_resize_border;
        }
        let next_border = state.pointer_in_resize_border;
        state.detect_urls()
            && state.tooltip_pointer().is_some()
            && ((!prev_border && prev.ctrl_no_alt) != (!next_border && new_url_mods.ctrl_no_alt)
                || (!next_border && new_url_mods.ctrl_no_alt && prev.shift != new_url_mods.shift))
    };
    if notify_url_hover {
        host.redraw_pointer();
    }
}

pub(crate) fn handle_modifiers_changed(
    host: &mut WindowHost,
    mods: ModifiersState,
) {
    let new_press_tab = match active_ime_owner(host) {
        ImeOwner::Tab {
            tab,
            owner: LocalKeyOwner::Terminal(_),
            ..
        } if host.input.new_tab_input.is_none() => Some(tab),
        _ => None,
    };
    let old = host.keyboard.modifiers;
    host.keyboard.modifiers = mods;
    sync_url_hover_modifiers(host);

    for (index, (key, flag)) in DEC_MODIFIERS.into_iter().enumerate() {
        if old.contains(flag) == mods.contains(flag) {
            continue;
        }
        let pressed = mods.contains(flag);
        if pressed {
            if let Some(tab_id) = new_press_tab
                && let Some(target) = host.input.endpoints.get_mut(&tab_id)
            {
                match send_dec_modifier_press(target, tab_id, key) {
                    Ok(press) => host.keyboard.dec_modifier_owners[index] = press,
                    Err(error) => host.show_pty_write_error(error, PtyWriteKind::Input),
                }
            }
        } else if let Some(press) = host.keyboard.dec_modifier_owners[index].take() {
            send_dec_modifier_release(host, press);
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
    tab_id: ViewId,
    key: terminal41::DecModifierKey,
) -> std::io::Result<Option<super::ModifierPress>> {
    let (bytes, release_bytes) = {
        let mirror = target.input_mirror();
        if mirror.keyboard_locked {
            return Ok(None);
        }
        (
            mirror.dec_modifier_key_report(key, true),
            mirror.dec_modifier_key_report(key, false),
        )
    };
    let (Some(bytes), Some(release_bytes)) = (bytes, release_bytes) else {
        return Ok(None);
    };
    let release = target.writer.reserve_write(release_bytes.len())?;
    let delivery = target.writer.write_tracked(&bytes)?;
    Ok(Some(super::ModifierPress {
        tab_id,
        delivery,
        release_bytes,
        release,
    }))
}

fn send_dec_modifier_release(
    host: &mut WindowHost,
    press: super::ModifierPress,
) {
    if let Some(target) = host.input.endpoints.get_mut(&press.tab_id)
        && let Err(error) = target.writer.write_reserved_followup(
            &press.delivery,
            press.release,
            &press.release_bytes,
        )
    {
        host.show_pty_write_error(error, PtyWriteKind::Input);
    }
}

pub(crate) fn release_tab_keys(
    host: &mut WindowHost,
    tab: ViewId,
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
    for index in 0..host.keyboard.dec_modifier_owners.len() {
        let owner = &mut host.keyboard.dec_modifier_owners[index];
        if owner.as_ref().is_some_and(|press| press.tab_id == tab)
            && let Some(press) = owner.take()
        {
            send_dec_modifier_release(host, press);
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
            Self::Keyboard => keyboard.effective_modifiers(),
            Self::NativeOption => keyboard.effective_modifiers() - ModifiersState::ALT,
            Self::Ime => ModifiersState::empty(),
        }
    }
}

#[cfg(test)]
pub(super) fn route_local_input(
    host: &mut WindowHost,
    key: &Key,
    source: InputSource,
    produced_text: Option<&smol_str::SmolStr>,
) -> Option<ViewId> {
    let (target, config, _) = capture_input_target(host);
    let interrupt_key =
        plain_control_character_key(key, source.modifiers(&host.keyboard), "c").then_some(key);
    route_input(
        host,
        target,
        &config,
        key,
        source,
        produced_text,
        None,
        interrupt_key,
    )
}

fn route_input(
    host: &mut WindowHost,
    target: InputTarget,
    editor_config: &CommandEditorConfig,
    key: &Key,
    source: InputSource,
    produced_text: Option<&smol_str::SmolStr>,
    queued_preedit: Option<bool>,
    interrupt_key: Option<&Key>,
) -> Option<ViewId> {
    let modifiers = source.modifiers(&host.keyboard);
    if source != InputSource::Ime
        && matches!(key, Key::Character(_))
        && !matches!(
            target,
            InputTarget::Overlay(InputOverlay::Modal(
                ModalInput::Permission | ModalInput::Confirmation
            ))
        )
        && queued_preedit.unwrap_or_else(|| {
            host.keyboard.ime_preedit_active
                && host.keyboard.ime_owner == Some(target.ime_owner(&host.input))
        })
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
    let (tab_id, owner, keyboard_locked, shell_handoff) = match target {
        InputTarget::Overlay(InputOverlay::Modal(modal)) => {
            let produced_key = produced_text.map(|text| Key::Character(text.as_str().into()));
            handle_modal_input(
                host,
                modal,
                key,
                produced_key.as_ref().unwrap_or(key),
                modifiers,
                source,
            );
            return None;
        }
        InputTarget::Tab {
            id,
            owner,
            keyboard_locked,
            shell_handoff,
            ..
        } => (id, owner, keyboard_locked, shell_handoff),
        InputTarget::Overlay(_) | InputTarget::Unassigned => return None,
    };

    if matches!(owner, LocalKeyOwner::Find(_)) {
        let produced_key = produced_text.map(|text| Key::Character(text.as_str().into()));
        route_find_input(
            host,
            tab_id,
            produced_key.as_ref().unwrap_or(key),
            modifiers,
        );
        return None;
    }
    if keyboard_locked {
        return None;
    }
    if interrupt_key.is_some()
        && let Some(endpoint) = host.input.endpoints.get_mut(&tab_id)
        && cancel_paste_for_interrupt(endpoint, (&mut host.keyboard, &mut host.mouse), tab_id)
    {
        super::permission_dispatch::discard_stale_raw_paste_permissions(host);
    }
    if matches!(owner, LocalKeyOwner::Terminal(_)) && !shell_handoff {
        return Some(tab_id);
    }
    let editor_origin = match source {
        InputSource::Keyboard | InputSource::NativeOption => EditorInputOrigin::Keyboard,
        InputSource::Ime => EditorInputOrigin::Ime,
    };
    // The interrupt may have canceled the paste that was keeping the editor
    // in control. The editor also confirms submissions before handling input.
    let (key, modifiers, produced_text) = match interrupt_key {
        Some(key) => (key, ModifiersState::CONTROL, None),
        None => (key, modifiers, produced_text),
    };
    match handle_command_editor_input_with_config(
        host,
        tab_id,
        editor_config,
        key,
        modifiers,
        produced_text,
        editor_origin,
        None,
    ) {
        Ok(handled) => (!handled).then_some(tab_id),
        Err(error) => {
            show_toast(host, error);
            None
        }
    }
}

fn route_find_input(
    host: &mut WindowHost,
    tab_id: ViewId,
    key: &Key,
    modifiers: ModifiersState,
) {
    if let Some(action) = search_query_key(key, modifiers) {
        let closes_search = matches!(action, SearchAction::Close);
        let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
            return;
        };
        if queue_search_key_during_paste(endpoint, key, modifiers, closes_search) {
            return;
        }
        endpoint.terminal.lock().update_search(action);
        if closes_search {
            host.keyboard
                .local_keys
                .retain(|_, owner| *owner != LocalKeyOwner::Find(tab_id));
        }
    }
    host.notify_interaction_changed();
}

#[derive(Clone, Copy)]
pub(super) enum InputTarget {
    Overlay(InputOverlay),
    Tab {
        id: ViewId,
        owner: LocalKeyOwner,
        editor_prompt: Option<u64>,
        keyboard_locked: bool,
        shell_handoff: bool,
    },
    Unassigned,
}

impl InputTarget {
    fn local_key_owner(self) -> Option<LocalKeyOwner> {
        match self {
            Self::Overlay(InputOverlay::Modal(modal)) => Some(LocalKeyOwner::Modal(modal)),
            Self::Tab { owner, .. } => Some(owner),
            _ => None,
        }
    }

    pub(super) fn ime_owner(
        self,
        input: &InputRuntime,
    ) -> ImeOwner {
        match (self, input.active_tab) {
            (Self::Overlay(InputOverlay::Modal(modal)), Some(tab)) => ImeOwner::Tab {
                tab,
                owner: LocalKeyOwner::Modal(modal),
                editor_prompt: None,
            },
            (
                Self::Tab {
                    id: tab,
                    owner,
                    editor_prompt,
                    ..
                },
                _,
            ) => ImeOwner::Tab {
                tab,
                owner,
                editor_prompt,
            },
            (Self::Unassigned, None) if input.new_tab_input.is_some() => ImeOwner::PendingTab,
            _ => ImeOwner::Canceled,
        }
    }
}

struct KeyRoutingSnapshot {
    overlay: Option<InputOverlay>,
    editor_config: Arc<CommandEditorConfig>,
    binding: Option<Action>,
}

fn input_overlay_from_state(
    host: &WindowHost,
    state: &InputState,
) -> Option<InputOverlay> {
    super::state::input_overlay_from_state(&host.modals, state)
}

pub(super) fn resolve_input_target(host: &WindowHost) -> InputTarget {
    capture_input_target(host).0
}

fn capture_input_target(
    host: &WindowHost
) -> (
    InputTarget,
    Arc<CommandEditorConfig>,
    Option<TerminalKeySnapshot>,
) {
    let (overlay, config) = {
        let state = host.render.input_state.lock();
        (
            input_overlay_from_state(host, &state),
            Arc::clone(&state.command_editor_config),
        )
    };
    let (target, terminal) = resolve_target(host, overlay, &config, None);
    (target, config, terminal)
}

fn resolve_target(
    host: &WindowHost,
    overlay: Option<InputOverlay>,
    config: &CommandEditorConfig,
    key: Option<(&Key, ModifiersState)>,
) -> (InputTarget, Option<TerminalKeySnapshot>) {
    if let Some(overlay) = overlay {
        return (InputTarget::Overlay(overlay), None);
    }
    let Some(id) = host.input.active_tab else {
        return (InputTarget::Unassigned, None);
    };
    let Some(target) = host.input.endpoints.get(&id) else {
        return (InputTarget::Unassigned, None);
    };
    let terminal = TerminalKeySnapshot::capture(target, config.enabled, key);
    let owner = if terminal.search_active {
        LocalKeyOwner::Find(id)
    } else if terminal.editor_owns_input {
        LocalKeyOwner::Editor(id)
    } else {
        LocalKeyOwner::Terminal(id)
    };
    (
        InputTarget::Tab {
            id,
            owner,
            editor_prompt: terminal.editor_prompt,
            keyboard_locked: terminal.keyboard_locked,
            shell_handoff: target.shell_editor.editing.needs_editor_input(),
        },
        Some(terminal),
    )
}

pub(crate) fn active_ime_owner(host: &WindowHost) -> ImeOwner {
    resolve_input_target(host).ime_owner(&host.input)
}

#[cfg(test)]
pub(crate) fn handle_ime_commit(
    host: &mut WindowHost,
    text: &str,
) {
    let target = resolve_input_target(host);
    handle_ime_commit_for_target(host, target, text);
}

pub(super) fn handle_ime_commit_for_target(
    host: &mut WindowHost,
    target: InputTarget,
    text: &str,
) {
    if text.is_empty() {
        return;
    }
    host.keyboard.rejected_paste_submit = None;
    let key = Key::Character(text.into());
    let config = super::command_runtime::command_editor_config(&host.render);
    let Some(tab_id) = route_input(
        host,
        target,
        &config,
        &key,
        InputSource::Ime,
        None,
        None,
        None,
    ) else {
        return;
    };
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let (reports_ime_text, c1_mode) = {
        let terminal = target.terminal.lock();
        let flags = terminal41::KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            | terminal41::KittyFlags::REPORT_ASSOCIATED_TEXT;
        (
            !terminal.pane().modes.vt52_mode
                && terminal.pane().kitty_keyboard.current().contains(flags),
            terminal.pane().modes.c1_mode,
        )
    };
    let encoded = reports_ime_text.then(|| kitty_encode_ime_commit(text, c1_mode));
    let bytes = encoded.as_deref().unwrap_or(text.as_bytes());
    let mut terminal = target.terminal.lock();
    if let Err(error) = target.writer.write(bytes) {
        drop(terminal);
        host.show_pty_write_error(error, PtyWriteKind::Input);
        return;
    }
    super::shell_editing::accept_forwarded_shell_input(
        &mut target.shell_editor.editing,
        &terminal,
        bytes,
    );
    terminal.echo_keyboard_input(bytes);
    reset_viewport_and_invalidate(&mut terminal);
    drop(terminal);
    target.terminal_thread.notify();
    host.notify_interaction_changed();
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    #[cfg(unix)]
    use clip41::ClipboardKind;
    use config41::StatusLineMode;
    #[cfg(target_os = "linux")]
    use pty_pipe41::test_support::read_output_until;
    use terminal41::test_support::TestTerm;
    use winit::event::WindowEvent;

    #[cfg(unix)]
    use super::super::TabMessage;
    use super::super::WindowMessage;
    use super::super::history_actions::finish_pending_history_filters;
    #[cfg(unix)]
    use super::super::paste::request_editor_paste;
    #[cfg(target_os = "linux")]
    use super::super::test_support::BASH_PTY_PROMPT;
    #[cfg(target_os = "linux")]
    use super::super::test_support::HookedBashPty;
    #[cfg(unix)]
    use super::super::test_support::capture_pty_input;
    #[cfg(unix)]
    use super::super::test_support::echo_editor_pty;
    use super::super::test_support::headless_host;
    #[cfg(target_os = "linux")]
    use super::super::test_support::hooked_bash_pty;
    #[cfg(unix)]
    use super::super::test_support::press_ctrl_c;
    #[cfg(unix)]
    use super::super::test_support::press_test_key;
    #[cfg(target_os = "linux")]
    use super::super::test_support::quote_shell_path;
    #[cfg(unix)]
    use super::super::test_support::read_pty_until;
    #[cfg(target_os = "linux")]
    use super::super::test_support::ready_bash_pty;
    #[cfg(unix)]
    use super::super::test_support::reserve_remaining_input;
    #[cfg(unix)]
    use super::super::test_support::test_pty;
    use super::*;
    use crate::app_events::AppEvent;
    use crate::history_runtime;
    use crate::renderer::RenderEvent;
    use crate::window_host::interaction::send;
    #[cfg(unix)]
    use crate::window_host::test_support::attach_echo_pty;
    #[cfg(unix)]
    use crate::window_host::test_support::ready_echo_pty;

    #[test]
    fn reset_viewport_and_invalidate_marks_visible_rows_dirty() {
        let mut terminal = Terminal::new(
            4,
            3,
            10,
            StatusLineMode::Off,
            config41::FeaturePermissions::default(),
            config41::TerminalLimits::default(),
            16,
            8,
            config41::ColorPalette::default(),
        );
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(&mut terminal, b"1\r\n2\r\n3\r\n4\r\n");
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.update();
        let first = output.read().clone();
        let first_generations: Vec<u64> = first.rows.iter().map(|row| row.generation).collect();

        terminal.scroll_viewport_up(1);
        reset_viewport_and_invalidate(&mut terminal);
        terminal41::publish_terminal_snapshot(&mut terminal, &mut publisher);
        output.update();
        let snap = output.read().clone();

        assert_eq!(terminal.viewport_offset(), 0);
        assert_eq!(snap.reset_generation, first.reset_generation);
        assert!(
            snap.rows
                .iter()
                .zip(first_generations)
                .all(|(row, generation)| row.generation > generation)
        );
    }

    #[cfg(unix)]
    #[test]
    fn popup_rerun_rejects_stale_bracketed_paste_framing() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2004h");
        let (mut endpoint, _pty, mut reader) = ready_echo_pty(ViewId(1), term.inner);
        let expected = endpoint.paste_target(&endpoint.terminal.lock());
        let text = "first\nsecond";
        let timeout = Duration::from_secs(5);

        terminal41::TerminalProcessor::new()
            .process_bytes(&mut endpoint.terminal.lock(), b"\x1b[?2004l");
        assert_eq!(
            emit_popup_rerun_paste(&mut endpoint, expected, text, PasteMode::Bracketed),
            Err(PASTE_TARGET_CHANGED)
        );
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
            b"|"
        );

        terminal41::TerminalProcessor::new()
            .process_bytes(&mut endpoint.terminal.lock(), b"\x1b[?2004h");
        assert_eq!(
            emit_popup_rerun_paste(&mut endpoint, expected, text, PasteMode::Bracketed),
            Ok(())
        );
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
            b"\x1b[200~first\nsecond\x1b[201~|"
        );
    }

    #[cfg(unix)]
    fn sync_physical_control(
        host: &mut WindowHost,
        state: ElementState,
    ) {
        sync_modifier_key_from_keyboard_event(
            &mut host.keyboard,
            PhysicalKey::Code(KeyCode::ControlLeft),
            &Key::Named(NamedKey::Control),
            state,
        );
    }

    #[cfg(unix)]
    fn press_physical_ctrl_c(host: &mut WindowHost) {
        assert!(host.keyboard.modifiers.is_empty());
        sync_physical_control(host, ElementState::Pressed);
        press_test_key(host, Key::Character("c".into()), KeyCode::KeyC, false);
        handle_key_release(host, PhysicalKey::Code(KeyCode::KeyC));
        sync_physical_control(host, ElementState::Released);
    }

    #[cfg(unix)]
    #[test]
    fn physical_ctrl_c_cancels_pending_clipboard_paste_in_legacy_and_kitty_modes() {
        use super::super::paste::LocalPasteDestination;
        use super::super::paste::request_local_paste;

        for (mode, expected) in [
            (b"".as_slice(), b"\x03|".as_slice()),
            (b"\x1b[>11u", b"\x1b[99;5:1u\x1b[99;5:3u|"),
        ] {
            let (mut host, _replies) = headless_host();
            let tab = ViewId(1);
            let mut term = TestTerm::new_80x24();
            term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
            term.pane().clipboard.set(ClipboardKind::Clipboard, "stale");
            term.process(mode);
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
            request_local_paste(
                &mut host,
                tab,
                ClipboardKind::Clipboard,
                LocalPasteDestination::Terminal,
            );
            assert!(host.input.endpoints[&tab].pending_local_paste.is_some());
            handle_ime_commit(&mut host, "discarded");

            press_physical_ctrl_c(&mut host);
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            assert!(endpoint.pending_local_paste.is_none());
            assert_eq!(
                capture_pty_input(&mut endpoint.writer, &mut reader, Duration::from_secs(5)),
                expected
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn physical_ctrl_c_interrupts_a_rerun_paste_and_closes_its_bracketed_frame() {
        let gate = tempfile::tempdir().unwrap();
        let resume = gate.path().join("resume");
        let script = format!(
            "stty raw -echo; printf ready; dd bs=1 count=1 2>/dev/null; printf paused; while [ ! \
             -f '{}' ]; do sleep 0.01; done; exec cat",
            resume.display(),
        );
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2004h");
        let (mut endpoint, _pty, mut reader) = test_pty(tab, term.inner, &script);
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");

        let text = "p".repeat(1024 * 1024);
        let expected = endpoint.paste_target(&endpoint.terminal.lock());
        emit_popup_rerun_paste(&mut endpoint, expected, &text, PasteMode::Bracketed).unwrap();
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        assert_eq!(
            read_pty_until(&mut reader, b"paused", timeout),
            b"\x1bpaused"
        );
        press_physical_ctrl_c(&mut host);
        std::fs::write(resume, b"").unwrap();

        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        let output = capture_pty_input(writer, &mut reader, timeout);
        let delivered = output
            .strip_prefix(b"[200~")
            .unwrap()
            .strip_suffix(b"\x1b[201~\x03|")
            .unwrap();
        assert!(delivered.len() < text.len());
        assert!(delivered.iter().all(|&byte| byte == b'p'));
    }

    #[cfg(unix)]
    #[test]
    fn a_rerun_does_not_consume_a_deferred_clipboard_paste() {
        let (mut endpoint, _pty, mut reader) =
            ready_echo_pty(ViewId(1), TestTerm::new_80x24().inner);
        let expected = endpoint.paste_target(&endpoint.terminal.lock());
        endpoint.writer.begin_deferred_write().unwrap();
        endpoint.writer.write(b"held").unwrap();

        assert!(
            emit_popup_rerun_paste(&mut endpoint, expected, "rerun", PasteMode::Terminal).is_err()
        );
        endpoint
            .writer
            .finish_deferred_paste_owned(b"clipboard".to_vec(), false)
            .unwrap();

        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, Duration::from_secs(5)),
            b"clipboardheld|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn vt52_ime_commits_send_plain_text_until_ansi_resumes() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>24u\x1b[?2l");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        handle_ime_commit(&mut host, "\u{754c}");
        terminal41::TerminalProcessor::new()
            .process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"\x1b<");
        handle_ime_commit(&mut host, "\u{754c}");
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            "\u{754c}\x1b[0;1;30028u|".as_bytes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn replayed_keys_follow_preedit_at_arrival_instead_of_preedit_at_launch() {
        use winit::event::Ime;

        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, TestTerm::new_80x24().inner);

        host.handle_window_event(WindowEvent::Ime(Ime::Preedit("next".into(), None)), false);
        let press = |host: &mut WindowHost, text: &str, code, queued_preedit| {
            handle_platform_key_press(
                host,
                Key::Character(text.into()),
                KeyLocation::Standard,
                PhysicalKey::Code(code),
                false,
                Key::Character(text.into()),
                Some(text),
                Some(text),
                queued_preedit,
            );
        };
        press(&mut host, "a", KeyCode::KeyA, Some(false));
        press(&mut host, "b", KeyCode::KeyB, None);
        assert!(host.keyboard.ime_preedit_active);
        host.handle_window_event(WindowEvent::Ime(Ime::Preedit(String::new(), None)), false);
        press(&mut host, "c", KeyCode::KeyC, Some(true));
        press(&mut host, "d", KeyCode::KeyD, None);

        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"ad|"
        );
    }

    #[test]
    fn physical_shift_state_tracks_left_and_right_keys_independently() {
        let mut keyboard = KeyboardRuntime::default();

        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::ShiftLeft),
            &Key::Named(NamedKey::Shift),
            ElementState::Pressed,
        );
        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::ShiftRight),
            &Key::Named(NamedKey::Shift),
            ElementState::Pressed,
        );
        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::ShiftLeft),
            &Key::Named(NamedKey::Shift),
            ElementState::Released,
        );

        assert!(keyboard.effective_modifiers().shift_key());

        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::ShiftRight),
            &Key::Named(NamedKey::Shift),
            ElementState::Released,
        );

        assert!(!keyboard.effective_modifiers().shift_key());
    }

    #[test]
    fn physical_right_alt_does_not_turn_altgraph_into_an_alt_modifier() {
        let mut keyboard = KeyboardRuntime::default();
        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::AltRight),
            &Key::Named(NamedKey::AltGraph),
            ElementState::Pressed,
        );
        assert!(!keyboard.effective_modifiers().alt_key());

        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::AltRight),
            &Key::Named(NamedKey::Alt),
            ElementState::Pressed,
        );
        assert!(keyboard.effective_modifiers().alt_key());
    }

    #[test]
    fn long_link_permission_routes_paging_and_requires_a_fresh_explicit_choice() {
        use renderer41::PermissionChoice;

        let (mut host, _) = super::super::test_support::headless_host();
        let tab = ViewId(1);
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
        crate::window_host::permission_dispatch::request_permission(
            &mut host,
            tab,
            PermissionRequest::OpenLink(url),
        );
        let view = |host: &WindowHost| {
            let state = host.render.input_state.lock();
            let geometry =
                super::super::geometry::consent_geometry(&state, host.metrics.window_size);
            (state.modals.permission.clone().unwrap(), geometry)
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
            crate::window_host::mouse::handle_cursor_moved(
                host,
                f64::from(x + w * 0.5),
                f64::from(y + h * 0.5),
                false,
            );
            crate::window_host::mouse::handle_mouse_input(
                host,
                pressed,
                winit::event::MouseButton::Left,
                false,
            );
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
        assert!(
            modal
                .layout(geometry)
                .lines()
                .concat()
                .ends_with("?tail=END")
        );
        allow(&mut host, false);
        mouse(&mut host, PermissionChoice::Allow, true);
        acknowledge(&host, Duration::from_secs(1));
        mouse(&mut host, PermissionChoice::Allow, false);
        allow(&mut host, true);
        handle_ime_commit(&mut host, "y");
        assert!(host.modals.permissions.active().is_some());
        mouse(&mut host, PermissionChoice::Allow, true);
        host.handle_window_event(WindowEvent::Focused(false), false);
        host.handle_window_event(WindowEvent::Focused(true), false);
        mouse(&mut host, PermissionChoice::Allow, false);
        assert!(host.modals.permissions.active().is_some());
        mouse(&mut host, PermissionChoice::Allow, true);
        host.handle_window_event(
            WindowEvent::CursorLeft {
                device_id: winit::event::DeviceId::dummy(),
            },
            false,
        );
        mouse(&mut host, PermissionChoice::Allow, false);
        assert!(host.modals.permissions.active().is_some());
        release(&mut host, KeyCode::KeyY);
        allow(&mut host, false);
        assert!(host.modals.permissions.active().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn pressing_control_while_holding_page_down_in_find_does_not_switch_tabs() {
        let (mut host, _) = headless_host();
        let (sender, actions) = mpsc::channel();
        host.render.event_tx = sender;
        let first_tab = crate::window_host::TabId(10);
        let second_tab = crate::window_host::TabId(20);
        let first = ViewId(1);
        let second = ViewId(2);
        let mut term = TestTerm::new_80x24();
        term.update_search(SearchAction::Open);
        let (first_endpoint, _first_pty, _first_reader) = test_pty(first, term.inner, "exec cat");
        let (second_endpoint, _second_pty, _second_reader) =
            test_pty(second, TestTerm::new_80x24().inner, "exec cat");
        host.input.endpoints.insert(first, first_endpoint);
        host.input.endpoints.insert(second, second_endpoint);
        host.input.active_tab = Some(first);
        {
            let mut state = host.render.input_state.lock();
            state.splits.add_single_tab(first_tab, first, None);
            state.splits.add_single_tab(second_tab, second, None);
            state.tab_order = state.splits.tab_ids();
            state.keybindings = config41::keybindings::Keybindings::defaults();
        }
        let press = |host: &mut WindowHost, repeat| {
            press_test_key(
                host,
                Key::Named(NamedKey::PageDown),
                KeyCode::PageDown,
                repeat,
            );
        };

        press(&mut host, false);
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
        press(&mut host, true);
        assert_eq!(host.input.active_tab, Some(first));
        assert!(actions.try_recv().is_err());

        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::PageDown));
        press(&mut host, false);
        assert_eq!(host.input.active_tab, Some(second));
        assert_eq!(
            actions.try_recv().ok().map(|event| matches!(
                event,
                RenderEvent::SetActiveTab(id, _) if id == second_tab
            )),
            Some(true)
        );
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_r_and_alt_r_toggle_regex_in_find_without_repeat_flicker() {
        let (mut host, _) = headless_host();
        let tab_id = crate::window_host::TabId(10);
        let view_id = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"a.b axb");
        let (endpoint, _pty, _reader) = test_pty(view_id, term.inner, "exec cat");
        host.input.endpoints.insert(view_id, endpoint);
        host.input.active_tab = Some(view_id);
        {
            let mut state = host.render.input_state.lock();
            state.splits.add_single_tab(tab_id, view_id, None);
            state.tab_order = state.splits.tab_ids();
            state.keybindings = config41::keybindings::Keybindings::defaults();
        }

        let finish_search = |host: &WindowHost| {
            let endpoint = host.input.endpoints.get(&view_id).unwrap();
            let mut terminal = endpoint.terminal.lock();
            while terminal.search().results() == terminal41::SearchResults::Pending {
                let _ = terminal41::snapshot_terminal(&mut terminal);
            }
        };

        // OpenRegexSearch action starts directly in regex mode.
        assert!(crate::window_host::actions::run_local_action(
            &mut host,
            Action::OpenRegexSearch,
            view_id,
        ));
        {
            let endpoint = host.input.endpoints.get(&view_id).unwrap();
            let terminal = endpoint.terminal.lock();
            assert!(terminal.search().is_active());
            assert_eq!(terminal.search().mode(), terminal41::SearchMode::Regex);
        }

        // OpenSearch resets to literal mode; typing "a.b" finds only literal
        // "a.b".
        assert!(crate::window_host::actions::run_local_action(
            &mut host,
            Action::OpenSearch,
            view_id,
        ));
        for (ch, code) in [
            ("a", KeyCode::KeyA),
            (".", KeyCode::Period),
            ("b", KeyCode::KeyB),
        ] {
            press_test_key(&mut host, Key::Character(ch.into()), code, false);
            handle_key_release(&mut host, PhysicalKey::Code(code));
        }
        finish_search(&host);
        {
            let endpoint = host.input.endpoints.get(&view_id).unwrap();
            let terminal = endpoint.terminal.lock();
            assert_eq!(terminal.search().mode(), terminal41::SearchMode::Literal);
            assert_eq!(terminal.search().matches().len(), 1);
        }

        // Ctrl+R toggles to regex mode (keeping query); repeat does not toggle
        // back, and releasing Ctrl while still holding R must not append "r".
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
        press_test_key(&mut host, Key::Character("r".into()), KeyCode::KeyR, false);
        press_test_key(&mut host, Key::Character("r".into()), KeyCode::KeyR, true);
        handle_modifiers_changed(&mut host, ModifiersState::empty());
        press_test_key(&mut host, Key::Character("r".into()), KeyCode::KeyR, true);
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyR));
        finish_search(&host);
        {
            let endpoint = host.input.endpoints.get(&view_id).unwrap();
            let terminal = endpoint.terminal.lock();
            assert_eq!(terminal.search().mode(), terminal41::SearchMode::Regex);
            assert_eq!(terminal.search().query(), "a.b");
            assert_eq!(terminal.search().matches().len(), 2);
        }

        // Alt+R toggles back to literal mode; repeat and modifier release stay
        // suppressed until KeyR is released.
        handle_modifiers_changed(&mut host, ModifiersState::ALT);
        press_test_key(&mut host, Key::Character("r".into()), KeyCode::KeyR, false);
        press_test_key(&mut host, Key::Character("r".into()), KeyCode::KeyR, true);
        handle_modifiers_changed(&mut host, ModifiersState::empty());
        press_test_key(&mut host, Key::Character("r".into()), KeyCode::KeyR, true);
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyR));
        finish_search(&host);
        {
            let endpoint = host.input.endpoints.get(&view_id).unwrap();
            let terminal = endpoint.terminal.lock();
            assert_eq!(terminal.search().mode(), terminal41::SearchMode::Literal);
            assert_eq!(terminal.search().query(), "a.b");
            assert_eq!(terminal.search().matches().len(), 1);
        }

        // Non-Latin layout Ctrl+R (Cyrillic letter Ka on physical KeyR) still
        // toggles regex.
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
        press_test_key(&mut host, Key::Character("к".into()), KeyCode::KeyR, false);
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyR));
        handle_modifiers_changed(&mut host, ModifiersState::empty());
        finish_search(&host);
        {
            let endpoint = host.input.endpoints.get(&view_id).unwrap();
            let terminal = endpoint.terminal.lock();
            assert_eq!(terminal.search().mode(), terminal41::SearchMode::Regex);
            assert_eq!(terminal.search().matches().len(), 2);
        }
    }

    #[test]
    fn non_latin_ctrl_r_bound_to_new_tab_is_not_classified_as_dedicated_shortcut() {
        let (host, _) = headless_host();
        host.render.input_state.lock().keybindings = Keybindings::from_config(vec![
            config41::keybindings::Keybinding {
                key: config41::keybindings::KeySpec::Char('r'),
                mods: ModifiersState::CONTROL.into(),
                action: Action::NewTab,
            },
            config41::keybindings::Keybinding {
                key: config41::keybindings::KeySpec::Char('t'),
                mods: ModifiersState::CONTROL.into(),
                action: Action::NewTab,
            },
        ]);

        let latin_r = Key::Character("r".into());
        let cyrillic_ka = Key::Character("\u{043a}".into());
        let cyrillic_ie = Key::Character("\u{0435}".into());
        assert!(!is_dedicated_new_tab_shortcut(
            &host,
            &latin_r,
            &latin_r,
            PhysicalKey::Code(KeyCode::KeyR),
            ModifiersState::CONTROL,
        ));
        assert!(!is_dedicated_new_tab_shortcut(
            &host,
            &cyrillic_ka,
            &cyrillic_ka,
            PhysicalKey::Code(KeyCode::KeyR),
            ModifiersState::CONTROL,
        ));
        assert!(is_dedicated_new_tab_shortcut(
            &host,
            &cyrillic_ie,
            &cyrillic_ie,
            PhysicalKey::Code(KeyCode::KeyT),
            ModifiersState::CONTROL,
        ));
    }

    #[test]
    fn explicit_unbind_blocks_keyboard_layout_fallback() {
        use config41::keybindings::KeybindingAction;
        use config41::keybindings::KeybindingConfig;
        use config41::keybindings::KeybindingRule;

        let ctrl_shift = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let cyrillic_tse = Key::Character("\u{0426}".into());
        let cyrillic_es = Key::Character("\u{0421}".into());
        let latin_w = Key::Character("w".into());
        let latin_c = Key::Character("c".into());

        let unbind_cyrillic = Keybindings::merged_with_defaults(vec![
            KeybindingRule::from_config_entry(KeybindingConfig {
                keys: "Ctrl+Shift+\u{0426}".into(),
                action: KeybindingAction::Unbind,
            })
            .unwrap(),
        ]);
        assert_eq!(
            lookup_binding(
                &unbind_cyrillic,
                &cyrillic_tse,
                &cyrillic_tse,
                Some(&latin_w),
                ctrl_shift,
            ),
            None
        );
        assert_eq!(
            lookup_binding(
                &unbind_cyrillic,
                &cyrillic_es,
                &cyrillic_es,
                Some(&latin_c),
                ctrl_shift,
            ),
            Some(Action::Copy)
        );

        let unbind_latin = Keybindings::merged_with_defaults(vec![
            KeybindingRule::from_config_entry(KeybindingConfig {
                keys: "Ctrl+Shift+W".into(),
                action: KeybindingAction::Unbind,
            })
            .unwrap(),
        ]);
        assert_eq!(
            lookup_binding(
                &unbind_latin,
                &cyrillic_tse,
                &cyrillic_tse,
                Some(&latin_w),
                ctrl_shift,
            ),
            None
        );

        #[cfg(target_os = "macos")]
        {
            let alt_shift = ModifiersState::ALT | ModifiersState::SHIFT;
            let option_shift_l = Key::Character("\u{00d2}".into());
            let latin_l = Key::Character("l".into());
            let unbind_option_char = Keybindings::merged_with_defaults(vec![
                KeybindingRule::from_config_entry(KeybindingConfig {
                    keys: "Alt+Shift+\u{00d2}".into(),
                    action: KeybindingAction::Unbind,
                })
                .unwrap(),
            ]);
            assert_eq!(
                lookup_binding(
                    &unbind_option_char,
                    &option_shift_l,
                    &latin_l,
                    None,
                    alt_shift,
                ),
                None
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn repeating_copy_after_releasing_shift_does_not_interrupt_the_editor() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let timeout = Duration::from_secs(5);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("copy-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=copy-test\x07");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        {
            let mut state = host.render.input_state.lock();
            std::sync::Arc::make_mut(&mut state.command_editor_config).enabled = true;
            state.keybindings = config41::keybindings::Keybindings::defaults();
        }

        handle_ime_commit(&mut host, "draft");
        assert_eq!(read_pty_until(&mut reader, b"draft", timeout), b"draft");
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL | ModifiersState::SHIFT);
        press_test_key(&mut host, Key::Character("C".into()), KeyCode::KeyC, false);
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
        press_test_key(&mut host, Key::Character("c".into()), KeyCode::KeyC, true);

        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert_eq!(
            endpoint
                .shell_editor
                .editor
                .view(&commands41::EditorSettings::default())
                .text,
            "draft"
        );
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
            b"|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn adding_control_while_c_repeats_does_not_interrupt_the_editor() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("repeat-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=repeat-test\x07");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;

        let press_c = |host: &mut WindowHost, repeat| {
            press_test_key(host, Key::Character("c".into()), KeyCode::KeyC, repeat);
        };
        handle_ime_commit(&mut host, "draft");
        press_c(&mut host, false);
        press_c(&mut host, true);
        sync_physical_control(&mut host, ElementState::Pressed);
        assert!(host.keyboard.modifiers.is_empty());
        press_c(&mut host, true);
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
        sync_physical_control(&mut host, ElementState::Released);
        press_c(&mut host, true);

        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert_eq!(
            endpoint
                .shell_editor
                .editor
                .view(&commands41::EditorSettings::default())
                .text,
            "draftcc"
        );
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, Duration::from_secs(5)),
            b"draftcc|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn blocked_focus_reports_retry_only_the_latest_transition() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1004h");
        let (mut endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        let reservations = reserve_remaining_input(&mut endpoint.writer);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        host.handle_window_event(WindowEvent::Focused(true), false);
        host.handle_window_event(WindowEvent::Focused(false), false);
        assert!(!host.input.window_focused);
        let retry_at = host.input.endpoints[&tab]
            .pending_focus_report
            .unwrap()
            .retry_at;
        let retry_again_at = retry_focus_reports(&mut host, retry_at).unwrap();
        assert!(retry_again_at > retry_at);
        assert!(host.modals.toast_deadline.is_none());

        drop(reservations);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .pending_focus_report
            .as_mut()
            .unwrap()
            .retry_at = Instant::now();
        let _ = host.tick();
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert!(endpoint.pending_focus_report.is_none());
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, Duration::from_secs(5)),
            b"\x1b[O|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn focus_retry_surfaces_a_closed_writer_and_clears_the_pending_report() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1004h");
        let (mut endpoint, _pty, _reader) = ready_echo_pty(tab, term.inner);
        let _reservations = reserve_remaining_input(&mut endpoint.writer);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        host.handle_window_event(WindowEvent::Focused(true), false);
        let endpoint = &host.input.endpoints[&tab];
        let retry_at = endpoint.pending_focus_report.unwrap().retry_at;
        endpoint.writer.shutdown();

        assert_eq!(retry_focus_reports(&mut host, retry_at), None);
        assert!(host.input.endpoints[&tab].pending_focus_report.is_none());
        assert!(host.input.window_focused);
        assert!(host.modals.toast_deadline.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn repeating_prompt_scroll_after_releasing_modifiers_does_not_recall_history() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("scroll-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=scroll-test\x07");
        let (mut endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        endpoint
            .shell_editor
            .editor
            .record_submission("older command", 20);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        {
            let mut state = host.render.input_state.lock();
            std::sync::Arc::make_mut(&mut state.command_editor_config).enabled = true;
            state.keybindings = config41::keybindings::Keybindings::defaults();
        }
        let up = |host: &mut WindowHost, repeat| {
            press_test_key(
                host,
                Key::Named(NamedKey::ArrowUp),
                KeyCode::ArrowUp,
                repeat,
            );
        };
        let draft = |host: &WindowHost| {
            host.render.input_state.lock().command_editor_views[&tab]
                .text
                .clone()
        };

        handle_ime_commit(&mut host, "draft");
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL | ModifiersState::SHIFT);
        up(&mut host, false);
        up(&mut host, true);
        handle_modifiers_changed(&mut host, ModifiersState::empty());
        up(&mut host, true);
        assert_eq!(draft(&host), "draft");

        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::ArrowUp));
        up(&mut host, false);
        assert_eq!(draft(&host), "older command");
    }

    #[cfg(unix)]
    #[test]
    fn shift_enter_before_modifiers_changed_inserts_a_newline_without_submitting() {
        let tab = ViewId(1);
        let (mut host, _events, _pty, mut reader) = echo_editor_pty(tab);
        handle_ime_commit(&mut host, "draft");
        sync_modifier_key_from_keyboard_event(
            &mut host.keyboard,
            PhysicalKey::Code(KeyCode::ShiftLeft),
            &Key::Named(NamedKey::Shift),
            ElementState::Pressed,
        );
        assert!(!host.keyboard.modifiers.shift_key());

        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
        );

        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert_eq!(
            endpoint
                .shell_editor
                .editor
                .view(&commands41::EditorSettings::default())
                .text,
            "draft\n"
        );
        let input = capture_pty_input(&mut endpoint.writer, &mut reader, Duration::from_secs(5));
        assert!(!input.contains(&b'\r'), "unexpected submit: {input:?}");
    }

    #[cfg(unix)]
    #[test]
    fn repeating_physical_ctrl_m_on_russian_layout_does_not_submit_an_editor_draft() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("repeat-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=repeat-test\x07");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;

        let key = Key::Character("\u{44c}".into());
        press_test_key(&mut host, key.clone(), KeyCode::KeyM, false);
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
        press_test_key(&mut host, key, KeyCode::KeyM, true);

        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert_eq!(
            endpoint
                .shell_editor
                .editor
                .view(&commands41::EditorSettings::default())
                .text,
            "\u{44c}"
        );
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, Duration::from_secs(5)),
            "\u{44c}|".as_bytes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn stalled_window_does_not_delay_replies_or_accumulate_effects() {
        use terminal41::TerminalEffects;

        let (endpoint, _pty, mut reader) = ready_echo_pty(ViewId(1), TestTerm::new_80x24().inner);
        let writer = endpoint.writer.reply_writer();
        let pending = crate::session::PendingEffects::default();
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[5n");
        assert!(pending.publish(&writer, term.effects).is_none());
        let Some(TabMessage::TerminalEffects(notification)) = pending.publish(
            &writer,
            TerminalEffects {
                input_context_changed: true,
                bell: true,
                ..Default::default()
            },
        ) else {
            panic!("missing window notification");
        };
        for i in 1..=1000 {
            let effects = TerminalEffects {
                resize_request: Some((i, 24)),
                command_finished: Some(i as i32),
                ..Default::default()
            };
            assert!(pending.publish(&writer, effects).is_none());
        }
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[6n\x07");
        assert!(pending.publish(&writer, term.effects).is_none());
        assert_eq!(
            read_pty_until(&mut reader, b"R", Duration::from_secs(5)),
            b"\x1b[0n\x1b[1;1R"
        );
        let batch = notification.take();
        assert!(batch.bell && batch.input_context_changed);
        assert_eq!(batch.resize_request, Some((1000, 24)));
        assert_eq!(batch.command_finished, Some(1000));
        assert!(batch.reply_error.is_none());
        drop(endpoint);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[5n");
        assert!(pending.publish(&writer, term.effects).is_some());
        assert_eq!(
            pending.take().reply_error.unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[cfg(unix)]
    #[test]
    fn streaming_scrollback_offset_shifts_do_not_publish_window_effects() {
        let (endpoint, _pty, _reader) = ready_echo_pty(ViewId(1), TestTerm::new_80x24().inner);
        let writer = endpoint.writer.reply_writer();
        let pending = crate::session::PendingEffects::default();
        let mut term = TestTerm::new_80x24();
        let mut processor = terminal41::TerminalProcessor::new();
        for i in 0..40 {
            let line = format!("line-{i}\r\n");
            processor.process_bytes(&mut term.inner, line.as_bytes());
        }
        assert_eq!(term.inner.scroll_viewport_up(5), 5);
        for i in 0..50 {
            let line = format!("stream-{i}\r\n");
            let effects = processor.process_bytes(&mut term.inner, line.as_bytes());
            assert!(!effects.input_context_changed);
            assert!(!effects.pane_input_mirror_changed);
            assert!(effects.view_input_mirror_changed);
            assert!(effects.input_mirror_changed());
            assert!(pending.publish(&writer, effects).is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn color_table_and_cursor_queries_leave_room_for_typing_and_ctrl_c() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, TestTerm::new_80x24().inner);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        // Simulate a full shared queue without allocating 128 MiB of replies.
        let interactive = writer
            .reserve_write(pty_pipe41::PtyWriter::INTERACTIVE_HEADROOM)
            .unwrap();
        let _occupied = reserve_remaining_input(writer);
        drop(interactive);
        let pending = crate::session::PendingEffects::default();
        let replies = writer.reply_writer();
        let mut messages = Vec::new();
        for query in [b"\x1b[2;2$u".as_slice(), b"\x1b[6n"] {
            let mut term = TestTerm::new_80x24();
            term.process(query);
            assert!(!term.effects.host_bytes.is_empty());
            messages.extend(pending.publish(&replies, term.effects));
        }
        assert_eq!(messages.len(), 1);
        host.handle_tab_message(tab, messages.pop().unwrap());
        assert_eq!(
            host.render.input_state.lock().toast.take().unwrap().text,
            "Terminal replies were dropped: the input queue is full"
        );
        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, false);
        press_ctrl_c(&mut host);
        assert_eq!(
            read_pty_until(&mut reader, b"\x03", Duration::from_secs(5)),
            b"a\x03"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejected_clipboard_reply_reports_failure_and_stops_the_reply_batch() {
        use super::super::test_support::PTY_MARKER;

        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        let mut config = config41::Config::default();
        config.feature_permissions.clipboard.read = config41::PermissionPolicy::Ask;
        term.apply_settings((&config).into());
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.pane()
            .clipboard
            .set(ClipboardKind::Clipboard, &"x".repeat(30));
        term.process(b"\x1b[5n\x1b]52;p;?\x07\x1b]52;c;?\x07");

        let (mut endpoint, _pty, mut reader) = ready_echo_pty(tab, TestTerm::new_80x24().inner);
        let foreground = endpoint.foreground.clone();
        let group = foreground.process_group().unwrap();
        for approval in std::mem::take(&mut term.effects.clipboard_requests) {
            approval
                .approve(Some((foreground.clone(), group)), |_| {})
                .unwrap();
        }
        term.process(b"\x1b[6n");
        assert_eq!(term.effects.clipboard_replies.len(), 3);

        // Leave room for the leading replies and cursor report, but not the
        // larger clipboard reply, even if the leading replies drain quickly.
        let headroom = endpoint
            .writer
            .reserve_write(pty_pipe41::PtyWriter::INTERACTIVE_HEADROOM + 24)
            .unwrap();
        let reservations = reserve_remaining_input(&mut endpoint.writer);
        drop(headroom);
        let (mut host, _) = headless_host();
        host.input.endpoints.insert(tab, endpoint);

        apply_terminal_effects(&mut host, tab, term.effects);
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "Terminal replies were dropped: the input queue is full"
        );

        drop(reservations);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        let output = capture_pty_input(writer, &mut reader, Duration::from_secs(5));
        assert_eq!(
            output,
            [b"\x1b[0n\x1b]52;p;\x1b\\".as_slice(), PTY_MARKER].concat()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejected_ime_commit_reports_a_full_queue_without_handing_off_shell_input() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("ime-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=ime-test\x07");
        let id = ViewId(1);
        let (mut endpoint, _pty, _reader) = test_pty(id, term.inner, "exec cat");
        crate::window_host::shell_editing::adopt_shell_input(&mut endpoint);
        assert!(crate::window_host::shell_editing::shell_editing_active(
            &endpoint
        ));
        let reservations = reserve_remaining_input(&mut endpoint.writer);
        let (mut host, _) = headless_host();
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = false;
        host.input.endpoints.insert(id, endpoint);
        host.input.active_tab = Some(id);

        handle_ime_commit(&mut host, "\u{754c}");
        assert!(crate::window_host::shell_editing::shell_editing_active(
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
    fn rejected_ime_commit_preserves_history_until_shell_confirmation() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("ime-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=ime-test\x07");
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        let terminal = endpoint.terminal.clone();
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;

        handle_ime_commit(&mut host, "echo submitted");
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
        );
        assert_eq!(
            read_pty_until(&mut reader, b"\r", Duration::from_secs(5)),
            b"echo submitted\r"
        );
        let reservations =
            reserve_remaining_input(&mut host.input.endpoints.get_mut(&tab).unwrap().writer);
        handle_ime_commit(&mut host, "\u{754c}");
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "Terminal input was dropped: the queue is full"
        );
        drop(reservations);

        let effects = terminal41::TerminalProcessor::new().process_bytes(
            &mut terminal.lock(),
            b"\x1b]133;C;term41=ime-test\x07\x1b]133;D;0\x07\r\n\
              \x1b]133;A\x07$ \x1b]133;B;term41=ime-test\x07",
        );
        apply_terminal_effects(&mut host, tab, effects);
        press_test_key(
            &mut host,
            Key::Named(NamedKey::ArrowUp),
            KeyCode::ArrowUp,
            false,
        );
        assert_eq!(
            host.input.endpoints[&tab]
                .shell_editor
                .editor
                .view(&commands41::EditorSettings::default())
                .text,
            "echo submitted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn history_open_survives_refresh_and_uses_composed_keyboard_text() {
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
        host.command.history_writer =
            crate::history_runtime::SharedHistoryWriter::with_test_database(
                path,
                crate::app_events::WindowEventSender::discarded_for_test(),
            );
        let load = |host: &mut WindowHost| {
            let AppEvent::Window(
                _,
                message @ WindowMessage::Command(CommandMessage::AllHistoryLoaded(..)),
            ) = events.recv_timeout(Duration::from_secs(5)).unwrap()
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
        finish_pending_history_filters(&mut host, &events);
        {
            let view = host.modals.history_deletion.state().unwrap();
            assert_eq!(view.query(), "caf\u{e9}");
            let [index] = view.displayed.as_slice() else {
                panic!("expected one accented match")
            };
            assert_eq!(view.entries[*index].command, "echo caf\u{e9}");
        }
        handle_ime_commit(&mut host, " pending");
        close_history_deletion(&mut host);
        finish_pending_history_filters(&mut host, &events);
        assert!(!history_deletion_is_open(&host.render));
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
    fn scrolling_history_after_resize_requires_a_fresh_frame() {
        let (mut host, _) = headless_host();
        let root = tempfile::tempdir().unwrap();
        let store = history41::open(&root.path().join("history.sqlite3")).unwrap();
        for index in 0..8 {
            history41::store_command(
                &store,
                history_runtime::store_request(
                    format!("echo {index} {}", "long argument ".repeat(12)),
                    root.path().to_owned(),
                    &config41::CommandEditorConfig::default(),
                ),
            )
            .unwrap();
        }
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 1;
        }
        let mut history =
            super::super::history_deletion_view(history41::all_commands(&store).unwrap());
        super::super::set_history_deletion_query(&mut history, "echo".into());
        host.modals.history_deletion.open(history);
        crate::window_host::history_actions::publish_history_deletion(&mut host);

        let resize = |host: &mut WindowHost, width| {
            host.handle_window_event(
                WindowEvent::Resized(winit::dpi::PhysicalSize::new(width, 144)),
                false,
            );
        };
        let acknowledge = |host: &WindowHost| {
            let state = host.render.input_state.lock();
            let geometry = super::super::consent_geometry(&state, host.metrics.window_size);
            let Some(renderer41::Dialog::HistoryDeletion(view)) = state.overlays().dialog else {
                panic!("expected the history deletion dialog");
            };
            view.acknowledge_if_reviewable(geometry, Instant::now());
        };
        let press = |host: &mut WindowHost, key| {
            assert!(handle_history_deletion_key(
                host,
                &Key::Named(key),
                ModifiersState::empty(),
            ));
        };

        resize(&mut host, 320);
        for scroll in [NamedKey::ArrowDown, NamedKey::ArrowRight] {
            acknowledge(&host);
            resize(&mut host, 336);
            resize(&mut host, 320);
            press(&mut host, scroll);
            press(&mut host, NamedKey::Enter);
            assert!(host.modals.confirmation.is_none());
        }

        acknowledge(&host);
        press(&mut host, NamedKey::Enter);
        assert!(matches!(
            host.modals.confirmation,
            Some(super::super::state::Confirmation::History(
                super::super::HistoryConfirmation::DeleteEntries(_)
            ))
        ));
    }

    #[test]
    fn history_deletion_requires_fresh_results_and_separate_consent() {
        use super::super::test_support::drain_history_writer;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let store = history41::open(&path).unwrap();
        // The filter also searches directory labels, so keep the fixture's
        // working directory independent of the database's temporary path.
        let cwd = std::path::Path::new("/work");
        let directory_key = history41::DirectoryKey::from_physical_path(cwd);
        let long_command = format!("cargo test {}\nTAIL", "a".repeat(160));
        for command in [long_command.as_str(), "cargo build"] {
            history41::store_command_in_directory(
                &store,
                history_runtime::store_request(
                    command.into(),
                    cwd.to_owned(),
                    &config41::CommandEditorConfig::default(),
                ),
                directory_key.clone(),
            )
            .unwrap();
        }
        let (mut host, events) = headless_host();
        host.command.history_writer =
            crate::history_runtime::SharedHistoryWriter::with_test_database(
                path,
                crate::app_events::WindowEventSender::discarded_for_test(),
            );
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 1;
        }
        host.modals
            .history_deletion
            .open(super::super::history_deletion_view(
                history41::all_commands(&store).unwrap(),
            ));
        crate::window_host::history_actions::publish_history_deletion(&mut host);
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
            let Some(renderer41::Dialog::HistoryDeletion(view)) =
                host.render.input_state.lock().overlays().dialog
            else {
                panic!("expected the history deletion dialog");
            };
            view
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
        finish_pending_history_filters(&mut host, &events);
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

        let AppEvent::Window(
            _,
            obsolete @ WindowMessage::Command(CommandMessage::HistoryDeletionFiltered(..)),
        ) = events.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected the first filter reply");
        };
        assert!(events.try_recv().is_err());
        host.handle_message(obsolete).unwrap();
        press(&mut host);
        assert!(host.modals.confirmation.is_none());
        finish_pending_history_filters(&mut host, &events);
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
                .modals
                .confirmation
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
        drain_history_writer(&host);
        loop {
            let event = events
                .try_recv()
                .expect("expected a history mutation result");
            match event {
                AppEvent::HistoryChanged => {}
                AppEvent::Window(
                    _,
                    WindowMessage::Command(CommandMessage::HistoryMutationFinished(result)),
                ) => {
                    result.expect("history mutation failed");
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
    fn an_external_deletion_while_unfocused_is_not_recalled_on_refocus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let external = history41::open(&path).unwrap();
        for command in ["cargo check", "cargo test"] {
            history41::store_command(
                &external,
                history_runtime::store_request(
                    command.into(),
                    dir.path().to_owned(),
                    &config41::CommandEditorConfig::default(),
                ),
            )
            .unwrap();
        }
        let deleted = history41::all_commands(&external)
            .unwrap()
            .into_iter()
            .find(|entry| entry.command == "cargo test")
            .unwrap();

        let (mut host, events) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("keyboard-test"));
        term.process(
            format!(
                "\x1b[?2004h\x1b]133;A\x07$ \
                 \x1b]133;P;term41=keyboard-test;file://{}\x07\
                 \x1b]133;B;term41=keyboard-test\x07",
                dir.path().display()
            )
            .as_bytes(),
        );
        let (_pty, _reader) = attach_echo_pty(&mut host, tab, term.inner);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        let (notify, changes) = std::sync::mpsc::channel();
        host.command.history_writer = history_runtime::SharedHistoryWriter::with_test_database(
            path,
            crate::app_events::WindowEventSender::Headless(notify),
        );

        let timeout = Duration::from_secs(5);
        let load_history = |host: &mut WindowHost, newest: &str| {
            let deadline = Instant::now() + timeout;
            loop {
                let event = events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("expected recent history");
                if let AppEvent::Window(_, message) = event {
                    let loaded = matches!(
                        &message,
                        WindowMessage::Command(CommandMessage::RecentHistoryLoaded { entries: Some(entries), .. })
                            if entries.last().is_some_and(|entry| entry.command == newest)
                    );
                    host.handle_message(message).unwrap();
                    if loaded {
                        break;
                    }
                }
            }
        };
        let press = |host: &mut WindowHost, key, code| {
            press_test_key(host, Key::Named(key), code, false);
            handle_key_release(host, PhysicalKey::Code(code));
        };
        let text = |host: &WindowHost| {
            host.render.input_state.lock().command_editor_views[&tab]
                .text
                .clone()
        };

        host.handle_window_event(WindowEvent::Focused(true), false);
        handle_ime_commit(&mut host, "draft");
        load_history(&mut host, "cargo test");
        press(&mut host, NamedKey::ArrowUp, KeyCode::ArrowUp);
        assert_eq!(text(&host), "cargo test");
        press(&mut host, NamedKey::ArrowDown, KeyCode::ArrowDown);
        assert_eq!(text(&host), "draft");

        host.command
            .history_writer
            .set_watching(host.history_ui_active());
        host.handle_window_event(WindowEvent::Focused(false), false);
        assert!(!host.is_focused());
        assert!(host.history_ui_active());
        host.command
            .history_writer
            .set_watching(host.history_ui_active());
        history41::delete_entries(&external, &[deleted.key]).unwrap();
        assert!(matches!(
            changes.recv_timeout(timeout).unwrap(),
            AppEvent::HistoryChanged
        ));
        host.invalidate_persistent_history();

        host.handle_window_event(WindowEvent::Focused(true), false);
        press(&mut host, NamedKey::ArrowUp, KeyCode::ArrowUp);
        assert_eq!(text(&host), "draft");
        load_history(&mut host, "cargo check");
        press(&mut host, NamedKey::ArrowUp, KeyCode::ArrowUp);
        assert_eq!(text(&host), "cargo check");
    }

    #[cfg(unix)]
    #[test]
    fn external_history_change_keeps_the_filter_and_pty_input_separate() {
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
        host.command.history_writer =
            crate::history_runtime::SharedHistoryWriter::with_test_database(
                path,
                proxy.event_sender(),
            );
        let id = ViewId(1);
        let timeout = std::time::Duration::from_secs(5);
        let (_pty, mut reader) = attach_echo_pty(&mut host, id, TestTerm::new_80x24().inner);

        handle_ime_commit(&mut host, "unsubmitted draft");
        assert_eq!(
            read_pty_until(&mut reader, b"unsubmitted draft", timeout),
            b"unsubmitted draft"
        );

        let load_history = |host: &mut WindowHost| {
            let AppEvent::Window(
                _,
                message @ WindowMessage::Command(CommandMessage::AllHistoryLoaded(..)),
            ) = events.recv_timeout(timeout).unwrap()
            else {
                panic!("expected history rows");
            };
            host.handle_message(message).unwrap();
        };
        super::super::history_actions::open_history_deletion(&mut host);
        load_history(&mut host);
        assert!(host.history_ui_active());
        host.command
            .history_writer
            .set_watching(host.history_ui_active());
        handle_ime_commit(&mut host, "cargo");
        finish_pending_history_filters(&mut host, &events);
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
        finish_pending_history_filters(&mut host, &events);
        {
            let view = host.modals.history_deletion.state().unwrap();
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
            let Some(renderer41::Dialog::HistoryDeletion(view)) = state.overlays().dialog else {
                panic!("expected the history deletion dialog");
            };
            (view, geometry)
        };
        reviewed.acknowledge_if_reviewable(geometry, Instant::now());
        press(&mut host, NamedKey::Enter, KeyCode::Enter);
        assert!(host.modals.confirmation.is_some());
        crate::window_host::modals::open_close_window_confirmation(&mut host, vec![id]);
        assert!(host.modals.pending_close_confirmation.is_some());
        store("cargo test --workspace");
        assert!(matches!(
            events.recv_timeout(timeout).unwrap(),
            AppEvent::HistoryChanged
        ));
        host.invalidate_persistent_history();
        assert!(host.modals.confirmation.is_none());
        load_history(&mut host);
        finish_pending_history_filters(&mut host, &events);
        assert_eq!(
            host.modals
                .history_deletion
                .state()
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
            Some(crate::window_host::state::Confirmation::CloseWindow(_))
        ));
        press(&mut host, NamedKey::Escape, KeyCode::Escape);
        handle_ime_commit(&mut host, "after");
        assert_eq!(read_pty_until(&mut reader, b"after", timeout), b"after");
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_navigation_hands_the_live_line_and_following_keys_to_the_shell() {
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
            let id = ViewId(1);
            let (mut host, _, _pty, mut reader) = echo_editor_pty(id);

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
            assert!(!crate::window_host::shell_editing::shell_editing_active(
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
        let timeout = Duration::from_secs(5);
        let tab = ViewId(1);
        for (shell, draft, deferred) in [
            (Some(hooks41::Shell::Bash), "one\ncafe\u{301}", false),
            (Some(hooks41::Shell::Bash), "one\ntwo\tthree", true),
            (Some(hooks41::Shell::Zsh), "one\ntwo", false),
            (None, "one\ntwo", false),
        ] {
            let (mut host, replies, _pty, mut reader) = echo_editor_pty(tab);
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            endpoint.shell_editor.shell = shell;
            endpoint
                .terminal
                .lock()
                .pane()
                .clipboard
                .set(ClipboardKind::Clipboard, draft);

            if deferred {
                assert!(request_editor_paste(
                    &mut host,
                    tab,
                    ClipboardKind::Clipboard
                ));
            } else {
                handle_ime_commit(&mut host, draft);
            }
            press_test_key(
                &mut host,
                Key::Named(NamedKey::ArrowUp),
                KeyCode::ArrowUp,
                false,
            );
            if deferred {
                press_test_key(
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
            assert!(crate::window_host::shell_editing::shell_editing_active(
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
            press_test_key(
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
        let timeout = Duration::from_secs(5);
        let tab = ViewId(1);
        for vim_mode in [false, true] {
            let (mut host, _) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("keyboard-test"));
            term.process(prompt);
            let (mut endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
            endpoint.shell_editor.shell = Some(shell);
            crate::window_host::shell_editing::adopt_shell_input(&mut endpoint);
            assert!(crate::window_host::shell_editing::shell_editing_active(
                &endpoint
            ));
            assert!(endpoint.shell_editor.editor.is_empty());
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            {
                let mut state = host.render.input_state.lock();
                std::sync::Arc::make_mut(&mut state.command_editor_config).enabled = true;
                std::sync::Arc::make_mut(&mut state.command_editor_config).vim_mode = vim_mode;
                std::sync::Arc::make_mut(&mut state.command_editor_config)
                    .deep_history_integration = false;
            }

            press_test_key(
                &mut host,
                Key::Named(NamedKey::ArrowUp),
                KeyCode::ArrowUp,
                false,
            );

            assert!(!crate::window_host::shell_editing::shell_editing_active(
                &host.input.endpoints[&tab]
            ));
            assert_eq!(read_pty_until(&mut reader, b"\x1b[A", timeout), b"\x1b[A");
        }
    }

    #[cfg(unix)]
    #[test]
    fn zsh_history_skips_multiline_and_tab_entries_with_bracketed_paste() {
        let timeout = Duration::from_secs(5);
        let tab = ViewId(1);
        let (mut host, _, _pty, mut reader) = echo_editor_pty(tab);
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        endpoint.shell_editor.shell = Some(hooks41::Shell::Zsh);
        for command in ["older", "tab\tentry", "new", "multi\nline"] {
            endpoint.shell_editor.editor.record_submission(command, 20);
        }
        let press = |host: &mut WindowHost, key, code| {
            press_test_key(host, Key::Named(key), code, false);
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
        let timeout = Duration::from_secs(5);
        let tab = ViewId(1);
        let home = tempfile::tempdir().unwrap();
        for application_cursor in [false, true] {
            let (mut host, _) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("keyboard-test"));
            term.process(b"\x1b[?2004h\x1b]133;A;term41=keyboard-test;bash=1;multiline-replay=1\x07$ \x1b]133;B;term41=keyboard-test\x07");
            if application_cursor {
                term.process(b"\x1b[?1h");
            }
            let (mut endpoint, _pty, mut reader) =
                ready_bash_pty(tab, term.inner, home.path(), "C");
            endpoint.shell_editor.shell = Some(hooks41::Shell::Bash);
            let ready = BASH_PTY_PROMPT.as_bytes();
            endpoint
                .writer
                .write(b"history -s 'echo native-history'\r")
                .unwrap();
            assert!(read_pty_until(&mut reader, ready, timeout).ends_with(ready));
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
                .enabled = true;
            let press = |host: &mut WindowHost, key, code| {
                press_test_key(host, Key::Named(key), code, false);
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

            // Readline also redraws the prompt while moving between lines.
            // Wait for the command output before accepting the next prompt.
            let expected = b"first-up-long\r\nsecond-down\r\n";
            let has_result =
                |output: &[u8]| output.windows(expected.len()).any(|part| part == expected);
            let output = read_output_until(&mut reader, timeout, |_, output| {
                output.ends_with(ready) && has_result(output)
            });
            assert!(output.ends_with(ready), "{output:?}");
            assert!(has_result(&output), "{output:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_multiline_history_replay_preserves_position_without_submitting() {
        let timeout = Duration::from_secs(5);
        let tab = ViewId(1);
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("executed");
        let HookedBashPty {
            hooks,
            mut endpoint,
            pty: _pty,
            mut reader,
        } = hooked_bash_pty(
            tab,
            root.path(),
            "PS1='test-prompt> '\nbind 'set enable-bracketed-paste on'\nbind -x '\"\\e[99~\": \
             printf \"\\\\nPOINT:%s:LINE:%q:END\\\\n\" \"$READLINE_POINT\" \"$READLINE_LINE\"; \
             READLINE_LINE=; READLINE_POINT=0'",
        );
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
        endpoint.shell_editor.shell = Some(hooks41::Shell::Bash);
        let multiline = format!(": 'cafe\u{301}'\n\t: > {}\n", quote_shell_path(&marker));
        let draft = ": abcd";
        let draft_cursor = 3;
        let single = ": older";
        endpoint.shell_editor.editor.record_submission(single, 20);
        endpoint
            .shell_editor
            .editor
            .record_submission(&multiline, 20);
        let (mut host, _) = headless_host();
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        let press = |host: &mut WindowHost, key, code| {
            press_test_key(host, Key::Named(key), code, false);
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
        let cwd = tempfile::tempdir().unwrap();
        let timeout = Duration::from_secs(5);
        let (mut host, events) = headless_host();
        let tab = ViewId(1);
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
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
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
        assert!(crate::window_host::shell_editing::shell_editing_active(
            &host.input.endpoints[&tab]
        ));
        let deadline = Instant::now() + timeout;
        loop {
            // Mirror the window loop so a timer can start a deferred scan.
            let wake = host.tick().unwrap_or(deadline).min(deadline);
            let now = Instant::now();
            assert!(now < deadline, "path scan did not report an empty result");
            match events.recv_timeout(wake.saturating_duration_since(now)) {
                Ok(AppEvent::Window(
                    _,
                    message @ WindowMessage::Command(CommandMessage::PathCompletionLoaded {
                        ..
                    }),
                )) => {
                    host.handle_message(message).unwrap();
                    if matches!(host.command.path_completions.source(tab), commands41::PathCompletionSource::Background(Some(result)) if result.is_empty())
                    {
                        break;
                    }
                }
                Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(error) => panic!("could not receive a path scan result: {error}"),
            }
        }
        press(&mut host, NamedKey::Tab, KeyCode::Tab);
        assert!(!crate::window_host::shell_editing::shell_editing_active(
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
        let timeout = Duration::from_secs(5);
        let tab = ViewId(1);
        for (draft, deferred) in [("cafe\u{301}", false), ("one\ntwo", true)] {
            let (mut host, replies, _pty, mut reader) = echo_editor_pty(tab);
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .pane()
                .clipboard
                .set(ClipboardKind::Clipboard, draft);
            let press = |host: &mut WindowHost, key: NamedKey, code| {
                press_test_key(host, Key::Named(key), code, false);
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
            assert!(endpoint.shell_editor.editor.is_empty());
            assert!(!crate::window_host::shell_editing::shell_editing_active(
                endpoint
            ));
            assert!(
                !host
                    .render
                    .input_state
                    .lock()
                    .command_editor_views
                    .contains_key(&tab)
            );
            crate::window_host::shell_editing::adopt_shell_input(endpoint);
            assert!(!crate::window_host::shell_editing::shell_editing_active(
                endpoint
            ));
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
            crate::window_host::shell_editing::adopt_shell_input(endpoint);
            assert!(crate::window_host::shell_editing::shell_editing_active(
                endpoint
            ));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn escape_clears_bash_drafts_without_running_them() {
        let home = tempfile::tempdir().unwrap();
        let history = home.path().join(".bash_history");
        let original_history = b"echo existing-user-command\n";
        std::fs::write(&history, original_history).unwrap();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("keyboard-test"));
        term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
        let (endpoint, pty, mut reader) = ready_bash_pty(tab, term.inner, home.path(), "C.UTF-8");
        let timeout = Duration::from_secs(5);
        let ready = BASH_PTY_PROMPT.as_bytes();
        let (mut host, _) = headless_host();
        host.input.active_tab = Some(tab);
        host.input.endpoints.insert(tab, endpoint);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;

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
            press_test_key(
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
        // An ordinary exit gives Bash a chance to save its history before
        // teardown.
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        endpoint.writer.write(b"exit 0\r").unwrap();
        let output = read_output_until(&mut reader, timeout, |_, _| false);
        assert_eq!(
            reader.output_end(),
            Some(pty_pipe41::PtyOutputEnd::Eof),
            "{output:?}"
        );
        drop((host, reader, pty));
        assert_eq!(std::fs::read(history).unwrap(), original_history);
    }

    #[cfg(unix)]
    #[test]
    fn vim_escape_keeps_normal_mode_when_the_shell_cursor_cannot_move_portably() {
        use commands41::CommandEditorCursorStyle;

        let tab = ViewId(1);
        let (mut host, _, _pty, mut reader) = echo_editor_pty(tab);
        let timeout = Duration::from_secs(5);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .vim_mode = true;
        let press = |host: &mut WindowHost, key: Key, code| {
            press_test_key(host, key, code, false);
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
    fn reloaded_completion_sources_invalidate_candidates_on_both_tabs() {
        use config41::Config;

        use crate::renderer::test_support::apply_config;
        use crate::renderer::test_support::connect_renderer;
        use crate::renderer::test_support::deliver_window_messages;
        use crate::renderer::test_support::tab_from_pty;
        use crate::window_host::command_runtime::toggle_command_editor;
        use crate::window_host::events::activate_input_tab;

        let (mut host, messages) = headless_host();
        let active = ViewId(1);
        let background = ViewId(2);
        let mut renderer = connect_renderer(&mut host, active);
        let mut tabs = Vec::new();
        let mut readers = Vec::new();
        for id in [active, background] {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("keyboard-test"));
            term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
            let (endpoint, pty, reader) = ready_echo_pty(id, term.inner);
            tabs.push(tab_from_pty(id, &endpoint, pty, Default::default()));
            host.input.endpoints.insert(id, endpoint);
            readers.push(reader);
        }
        renderer.accept_startup_tabs(tabs);
        let mut config = Config::default();
        config.command_editor.completions =
            ["review41-first".into(), "review41-second".into()].into();
        apply_config(&mut renderer, config.clone());
        deliver_window_messages(&mut host, &messages);
        toggle_command_editor(&mut host);

        let press = |host: &mut WindowHost, key: NamedKey, code| {
            press_test_key(host, Key::Named(key), code, false);
        };
        for id in [background, active] {
            activate_input_tab(&mut host, Some(id));
            handle_ime_commit(&mut host, "review41-");
            press(&mut host, NamedKey::ArrowDown, KeyCode::ArrowDown);
        }
        {
            let state = host.render.input_state.lock();
            for id in [active, background] {
                let view = &state.command_editor_views[&id];
                assert_eq!(view.completion.as_deref(), Some("second"), "tab {id:?}");
                assert_eq!(view.candidates.len(), 2, "tab {id:?}");
                assert_eq!(view.candidate_index, 1, "tab {id:?}");
            }
        }

        let assert_candidates_cleared = |host: &WindowHost| {
            let state = host.render.input_state.lock();
            assert!(state.command_editor_config.enabled);
            for id in [active, background] {
                let view = &state.command_editor_views[&id];
                assert_eq!(view.text, "review41-", "tab {id:?}");
                assert!(view.completion.is_none(), "tab {id:?}");
                assert!(view.candidates.is_empty(), "tab {id:?}");
                assert_eq!(view.candidate_index, 0, "tab {id:?}");
            }
        };
        config.command_editor.completions = Default::default();
        apply_config(&mut renderer, config);
        assert_candidates_cleared(&host);
        deliver_window_messages(&mut host, &messages);
        assert_candidates_cleared(&host);

        let timeout = Duration::from_secs(5);
        for (id, reader) in [active, background].into_iter().zip(&mut readers) {
            activate_input_tab(&mut host, Some(id));
            press(&mut host, NamedKey::ArrowRight, KeyCode::ArrowRight);
            let writer = &mut host.input.endpoints.get_mut(&id).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, reader, timeout),
                b"review41-|",
                "tab {id:?}",
            );
        }
    }

    #[cfg(target_os = "linux")]
    struct BashHistoryFixture {
        host: WindowHost,
        reader: pty_pipe41::PtyReader,
        processor: terminal41::TerminalProcessor,
        primary_prompt: String,
        _pty: pty_pipe41::Pty,
        _hooks: hooks41::InstalledHooks,
        root: tempfile::TempDir,
    }

    #[cfg(target_os = "linux")]
    impl BashHistoryFixture {
        const TAB: ViewId = ViewId(1);

        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let rc_setup = format!(
                "cd {}\nunset HISTIGNORE\nPS0= PS1='primary> ' PS2='secondary> '\nHISTFILE={} \
                 HISTSIZE=100 HISTFILESIZE=100 HISTCONTROL=ignorespace\nset -o history",
                quote_shell_path(root.path()),
                quote_shell_path(&root.path().join("bash.history")),
            );
            let HookedBashPty {
                hooks,
                endpoint,
                pty,
                reader,
            } = hooked_bash_pty(Self::TAB, root.path(), &rc_setup);
            let primary_prompt = format!(
                "primary> \x1b]133;B;term41={}\x07",
                hooks.prompt_token().unwrap()
            );
            let (mut host, _) = headless_host();
            host.command.history_writer =
                crate::history_runtime::SharedHistoryWriter::with_test_database(
                    root.path().join("history.sqlite3"),
                    crate::app_events::WindowEventSender::discarded_for_test(),
                );
            {
                let mut state = host.render.input_state.lock();
                std::sync::Arc::make_mut(&mut state.command_editor_config).enabled = true;
                std::sync::Arc::make_mut(&mut state.command_editor_config)
                    .deep_history_integration = false;
            }
            host.input.endpoints.insert(Self::TAB, endpoint);
            host.input.active_tab = Some(Self::TAB);

            let mut fixture = Self {
                host,
                reader,
                processor: terminal41::TerminalProcessor::new(),
                primary_prompt,
                _pty: pty,
                _hooks: hooks,
                root,
            };
            fixture.wait_for_primary_prompt();
            fixture
        }

        fn endpoint(&self) -> &InputEndpoint {
            &self.host.input.endpoints[&Self::TAB]
        }

        fn pump_until(
            &mut self,
            prompt: Option<&str>,
        ) {
            let expected = prompt.unwrap_or(&self.primary_prompt).as_bytes();
            let contains_prompt = |output: &[u8]| {
                output
                    .windows(expected.len())
                    .any(|window| window == expected)
            };
            let terminal = self.endpoint().terminal.clone();
            let output =
                read_output_until(&mut self.reader, Duration::from_secs(5), |chunk, output| {
                    let effects = self.processor.process_bytes(&mut terminal.lock(), chunk);
                    apply_terminal_effects(&mut self.host, Self::TAB, effects);
                    contains_prompt(output)
                });
            assert!(
                contains_prompt(&output),
                "waiting for {expected:?}: {output:?}"
            );
        }

        fn wait_for_primary_prompt(&mut self) {
            self.pump_until(None);
        }

        fn enter(
            &mut self,
            command: &str,
        ) {
            handle_ime_commit(&mut self.host, command);
            press_test_key(
                &mut self.host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
        }

        fn submit(
            &mut self,
            command: &str,
        ) {
            self.enter(command);
            self.wait_for_primary_prompt();
        }

        fn submit_directly_to_bash(
            &mut self,
            command: &str,
        ) {
            self.host
                .input
                .endpoints
                .get_mut(&Self::TAB)
                .unwrap()
                .writer
                .write(format!("{command}\r").as_bytes())
                .unwrap();
            self.wait_for_primary_prompt();
        }

        fn recall_previous(&mut self) {
            press_test_key(
                &mut self.host,
                Key::Named(NamedKey::ArrowUp),
                KeyCode::ArrowUp,
                false,
            );
        }

        #[track_caller]
        fn assert_history(
            self,
            newest_first: &[&str],
        ) {
            super::super::test_support::drain_history_writer(&self.host);
            let store = history41::open(&self.root.path().join("history.sqlite3")).unwrap();
            let entries = history41::all_commands(&store).unwrap();
            let actual: Vec<_> = entries
                .iter()
                .map(|entry| (entry.command.as_str(), entry.cwd.as_path()))
                .collect();
            let expected: Vec<_> = newest_first
                .iter()
                .map(|&command| (command, self.root.path()))
                .collect();
            assert_eq!(actual, expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_editor_history_excludes_continuations() {
        let mut bash = BashHistoryFixture::new();
        for (prefix, continuation) in [("echo '", Some("finished'")), ("echo value |", None)] {
            bash.enter(prefix);
            bash.pump_until(Some("secondary> "));
            assert!(!crate::window_host::shell_editing::shell_editing_active(
                bash.endpoint()
            ));
            if let Some(continuation) = continuation {
                bash.enter(continuation);
            } else {
                press_ctrl_c(&mut bash.host);
            }
            bash.wait_for_primary_prompt();
            bash.recall_previous();
            assert!(
                bash.endpoint().shell_editor.editor.is_empty(),
                "{prefix:?} was recalled"
            );
        }
        bash.assert_history(&[]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_editor_history_respects_shell_filters() {
        let mut bash = BashHistoryFixture::new();
        bash.submit(" echo private");
        bash.recall_previous();
        assert!(bash.endpoint().shell_editor.editor.is_empty());

        bash.submit_directly_to_bash("HISTIGNORE='echo private*'");
        for command in [
            "echo private sample",
            "echo ordinary sample",
            "unset HISTIGNORE",
        ] {
            bash.submit(command);
            bash.recall_previous();
            assert!(
                bash.endpoint().shell_editor.editor.is_empty(),
                "{command:?} was recalled"
            );
        }
        bash.assert_history(&[]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_editor_history_excludes_history_expansions() {
        let mut bash = BashHistoryFixture::new();
        bash.submit_directly_to_bash("echo expansion seed");
        for command in ["!!", "!echo", "^expansion^expansion^"] {
            bash.submit(command);
        }
        bash.submit_directly_to_bash("histchars='@~'");
        for command in ["@@", "~histchars~histchars~"] {
            bash.submit(command);
        }
        bash.submit_directly_to_bash("unset histchars");

        let literal = "printf '%s\\n' '!! $(printf literal) [*]'";
        bash.submit(literal);
        bash.assert_history(&[literal]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_editor_history_excludes_dev_null_and_its_symlink() {
        let mut bash = BashHistoryFixture::new();
        let restore = format!(
            "HISTFILE={}",
            quote_shell_path(&bash.root.path().join("bash.history"))
        );
        std::os::unix::fs::symlink("/dev/null", bash.root.path().join("null-alias")).unwrap();
        for (histfile, command) in [
            ("/dev/null", "echo discarded history"),
            ("null-alias", "echo discarded alias history"),
        ] {
            bash.submit_directly_to_bash(&format!("HISTFILE={histfile}"));
            bash.submit(command);
            bash.submit_directly_to_bash(&restore);
        }
        let accepted = "echo ordinary accepted";
        bash.submit(accepted);
        bash.assert_history(&[accepted]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_editor_history_uses_submission_directory_and_recalls_latest() {
        let mut bash = BashHistoryFixture::new();
        let ordinary = ["echo first accepted", "echo second accepted"];
        for command in ordinary {
            bash.submit(command);
        }

        std::fs::create_dir(bash.root.path().join("changed")).unwrap();
        let accepted = "cd changed";
        bash.submit(accepted);
        bash.recall_previous();
        assert_eq!(
            bash.endpoint()
                .shell_editor
                .editor
                .view(&commands41::EditorSettings::default())
                .text,
            accepted
        );
        bash.assert_history(&[accepted, ordinary[1], ordinary[0]]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires interactive Zsh with a UTF-8 locale"]
    fn shell_arguments_match_editor_history_or_follow_native_editing() {
        let root = tempfile::tempdir().unwrap();
        let history_path = root.path().join("history.sqlite3");
        let (mut host, _) = headless_host();
        host.command.history_writer =
            crate::history_runtime::SharedHistoryWriter::with_test_database(
                history_path.clone(),
                crate::app_events::WindowEventSender::discarded_for_test(),
            );
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        let id = ViewId(1);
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
            let mut argument = None;
            let output = read_output_until(reader, Duration::from_secs(5), |_, output| {
                if let Some(start) = output.iter().position(|byte| *byte == b'\x1e')
                    && let Some(len) = output[start + 1..].iter().position(|byte| *byte == b'\x1f')
                {
                    argument = Some(start + 1..start + 1 + len);
                }
                argument.is_some()
            });
            let range = argument.unwrap_or_else(|| {
                panic!(
                    "Zsh did not report an argument: {:?}",
                    String::from_utf8_lossy(&output)
                );
            });
            output[range].to_vec()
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
                crate::window_host::shell_editing::shell_editing_active(&host.input.endpoints[&id]),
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
        super::super::test_support::drain_history_writer(&host);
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

        for (mode, expected) in [
            (b"".as_slice(), "\u{a0}  \0\x1b |".as_bytes()),
            (b"\x1b[>1u", "\u{a0}  \x1b[32;5u\x1b[32;3u|".as_bytes()),
            (
                b"\x1b[>31u",
                b"\x1b[32;1:1;160u\x1b[32;1:3u\x1b[32;1:1;32u\x1b[32;1:3u\x1b[32;2:1;32u\x1b[32;2:3u\x1b[32;5:1u\x1b[32;5:3u\x1b[32;3:1;32u\x1b[32;3:3u|",
            ),
        ] {
            let (mut host, _) = headless_host();
            let tab = ViewId(1);
            let mut term = TestTerm::new_80x24();
            term.process(mode);
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
            let timeout = Duration::from_secs(5);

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
                    None,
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
        let (mut host, _) = headless_host();
        host.input.active_tab = Some(ViewId(1));
        crate::window_host::command_palette::open_command_palette(&mut host);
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
                None,
            );
            handle_key_release(&mut host, physical);
            assert_eq!(
                host.render
                    .input_state
                    .lock()
                    .modals
                    .command_palette()
                    .unwrap()
                    .query,
                text.unwrap_or("")
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn composed_space_keeps_raw_text_and_kitty_space_identity() {
        for (mode, expected) in [
            (b"".as_slice(), "´ |".as_bytes()),
            (b"\x1b[>3u", "´ |".as_bytes()),
            (
                b"\x1b[>31u",
                b"\x1b[32;1:1;180u\x1b[32;1:2;32u\x1b[32;1:3u|",
            ),
        ] {
            let (mut host, _) = headless_host();
            let tab = ViewId(1);
            let mut term = TestTerm::new_80x24();
            term.process(mode);
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
            let timeout = Duration::from_secs(5);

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

        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("keyboard-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
        let (mut host, _) = headless_host();
        let id = ViewId(1);
        let (endpoint, _pty, _reader) = test_pty(id, term.inner, "exec cat");
        host.input.endpoints.insert(id, endpoint);
        host.input.active_tab = Some(id);
        {
            let mut state = host.render.input_state.lock();
            std::sync::Arc::make_mut(&mut state.command_editor_config).enabled = true;
            std::sync::Arc::make_mut(&mut state.command_editor_config).vim_mode = false;
            state.keybindings = Keybindings::from_config(vec![Keybinding {
                key: KeySpec::Char('k'),
                mods: ModifiersState::CONTROL.into(),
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
                .shell_editor
                .editor
                .view(&commands41::EditorSettings::default())
                .text
        };
        let expected = "\u{00b4}x\u{754c}";
        type_text(&mut host);
        assert_eq!(draft(&mut host), expected);

        host.render.input_state.lock().gutter_popup = Some(renderer41::GutterPopup {
            view_id: id,
            text: Default::default(),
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
            press_test_key(&mut host, Key::Named(key), physical, false);
        }
        assert!(host.render.input_state.lock().gutter_popup.is_none());
        assert_eq!(draft(&mut host), expected);

        host.keyboard.modifiers = ModifiersState::CONTROL;
        press_test_key(&mut host, Key::Character("k".into()), KeyCode::KeyK, false);
        assert!(
            host.input.endpoints[&id]
                .terminal
                .lock()
                .search()
                .is_active()
        );
        assert_eq!(draft(&mut host), expected);
        host.keyboard.modifiers = ModifiersState::empty();
        type_text(&mut host);
        assert_eq!(
            host.input.endpoints[&id].terminal.lock().search().query(),
            expected
        );

        crate::window_host::command_palette::open_command_palette(&mut host);
        type_text(&mut host);
        assert_eq!(
            host.render
                .input_state
                .lock()
                .modals
                .command_palette()
                .unwrap()
                .query,
            expected
        );
    }

    #[test]
    fn modified_backspace_edits_modal_queries_but_not_find() {
        let (mut host, events) = headless_host();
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
        let mut palette = crate::window_host::command_palette::command_palette_view();
        crate::window_host::command_palette::set_command_palette_query(&mut palette, "copy".into());
        super::super::set_history_deletion_query(&mut history, "copy".into());
        let labels = palette.render_view().labels;
        let history_matches = history.displayed.clone();
        assert!(!labels.is_empty());
        assert_eq!(history_matches.as_slice(), [0]);

        let backspace = Key::Named(NamedKey::Backspace);
        for combined in ["copy\u{1f1e8}\u{1f1e6}", "copye\u{301}"] {
            let mut terminal = TestTerm::new_80x24();
            terminal.update_search(SearchAction::Open);
            terminal.update_search(SearchAction::Append(combined));
            assert!(handle_search_key(
                &mut terminal,
                &backspace,
                ModifiersState::CONTROL
            ));
            assert_eq!(terminal.search().query(), combined);

            crate::window_host::command_palette::set_command_palette_query(
                &mut palette,
                combined.into(),
            );
            super::super::set_history_deletion_query(&mut history, combined.into());
            host.modals.palette = Some(super::super::state::PaletteModal::Command(palette));
            host.modals.history_deletion.open(history);
            crate::window_host::command_palette::publish_command_palette(&mut host);
            crate::window_host::history_actions::publish_history_deletion(&mut host);
            handle_command_palette_key(&mut host, ViewId(1), &backspace, ModifiersState::CONTROL);
            handle_history_deletion_key(&mut host, &backspace, ModifiersState::CONTROL);
            finish_pending_history_filters(&mut host, &events);

            palette = host.modals.take_command_palette().unwrap();
            history = host.modals.history_deletion.take_state().unwrap();
            assert_eq!(palette.query, "copy");
            assert_eq!(palette.render_view().labels, labels);
            assert_eq!(history.query(), "copy");
            assert_eq!(history.displayed, history_matches);
        }
    }

    #[cfg(unix)]
    fn dec_modifier_test_terminal() -> terminal41::Terminal {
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
        term.inner
    }

    #[cfg(unix)]
    #[test]
    fn dec_modifier_press_reports_backpressure_without_an_orphan_release() {
        for headroom in [0, b"\x1b_:0040\x1b\\".len()] {
            let (mut host, _) = headless_host();
            let tab = ViewId(1);
            let (mut endpoint, _pty, mut reader) =
                ready_echo_pty(tab, dec_modifier_test_terminal());
            let release_room = endpoint.writer.reserve_write(headroom).unwrap();
            let reservations = reserve_remaining_input(&mut endpoint.writer);
            drop(release_room);
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);

            handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
            assert_eq!(
                host.render.input_state.lock().toast.as_ref().unwrap().text,
                "Terminal input was dropped: the queue is full"
            );
            assert!(host.keyboard.dec_modifier_owners[1].is_none());
            drop(reservations);

            handle_modifiers_changed(&mut host, ModifiersState::empty());
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
                b"|"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn dec_modifier_release_reports_a_closed_writer() {
        for cleanup in [false, true] {
            let (mut host, _) = headless_host();
            let tab = ViewId(1);
            let (endpoint, _pty, mut reader) = ready_echo_pty(tab, dec_modifier_test_terminal());
            let shutdown = endpoint.writer.input_shutdown_handle();
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
            let press = b"\x1b_:0041\x1b\\";
            assert_eq!(
                read_pty_until(&mut reader, press, Duration::from_secs(5)),
                press
            );
            shutdown.stop();

            if cleanup {
                release_tab_keys(&mut host, tab);
            } else {
                handle_modifiers_changed(&mut host, ModifiersState::empty());
            }
            assert_eq!(
                host.render.input_state.lock().toast.as_ref().unwrap().text,
                "Terminal input was dropped: the writer is closed"
            );
            assert!(host.keyboard.dec_modifier_owners[1].is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn dec_modifier_release_returns_to_the_tab_that_received_the_press() {
        let (mut host, _) = headless_host();
        let spawn = |id| ready_echo_pty(id, dec_modifier_test_terminal());
        let first = ViewId(1);
        let first_tab = crate::window_host::TabId(10);
        let second_tab = crate::window_host::TabId(20);
        let second = ViewId(2);
        let (first_endpoint, _first_pty, mut first_reader) = spawn(first);
        let (second_endpoint, _second_pty, mut second_reader) = spawn(second);
        let timeout = Duration::from_secs(5);
        host.input.endpoints.insert(first, first_endpoint);
        host.input.endpoints.insert(second, second_endpoint);
        host.input.active_tab = Some(first);
        {
            let mut state = host.render.input_state.lock();
            state.splits.add_single_tab(first_tab, first, None);
            state.splits.add_single_tab(second_tab, second, None);
            state.tab_order = state.splits.tab_ids();
        }
        handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
        let press_bytes = b"\x1b_:0041\x1b\\";
        assert_eq!(
            read_pty_until(&mut first_reader, press_bytes, timeout),
            press_bytes
        );
        let other_input = super::super::test_support::reserve_remaining_input(
            &mut host.input.endpoints.get_mut(&first).unwrap().writer,
        );
        super::super::events::select_input_tab(&mut host, second_tab);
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
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
        let prompt = term.shell_prompt_id();
        let (mut endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        let timeout = Duration::from_secs(5);
        endpoint.shell_editor.shell = Some(hooks41::Shell::Fish);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;

        press_ctrl_c(&mut host);
        let endpoint = &host.input.endpoints[&tab];
        assert_eq!(endpoint.terminal.lock().shell_prompt_id(), prompt);
        assert!(crate::window_host::shell_editing::shell_editing_active(
            endpoint
        ));
        assert_eq!(
            crate::window_host::paste::insert_command_editor_text(&mut host, tab, "draft".into()),
            Ok(super::super::paste::EditorPasteOutcome::Applied)
        );
        assert_eq!(read_pty_until(&mut reader, b"draft", timeout), b"draft");

        press_ctrl_c(&mut host);
        assert!(!crate::window_host::shell_editing::shell_editing_active(
            &host.input.endpoints[&tab]
        ));
        assert_eq!(read_pty_until(&mut reader, b"\x03", timeout), b"\x03");
    }

    #[cfg(unix)]
    #[test]
    fn canceling_close_other_tabs_waits_for_the_renderer_before_routing_input() {
        use crate::output_recording::PreparedRecording;
        use crate::renderer::RenderHost;

        let original = ViewId(2);
        let keeper = ViewId(3);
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
            for id in [ViewId(1), original, keeper] {
                let (mut endpoint, pty, reader) = ready_echo_pty(id, TestTerm::new_80x24().inner);
                let terminal_thread = Arc::new(terminal41::TerminalThread::new());
                endpoint.terminal_worker = Arc::downgrade(&terminal_thread);
                tabs.push(crate::tab_transfer::Tab {
                    id,
                    terminal: endpoint.terminal.clone(),
                    snapshot_output: endpoint.snapshot_output.clone(),
                    pty,
                    window_sync_epoch: None,
                    synced_grid: None,
                    startup_grid: None,
                    terminal_thread,
                    route: endpoint.route.clone(),
                });
                host.input.endpoints.insert(id, endpoint);
                readers.push((id, reader));
            }
            let recorder = host.input.endpoints[&ViewId(1)].recorder.clone();
            let prepared =
                PreparedRecording::with_test_writer("close-other-tabs.rec".into(), Vec::new())
                    .unwrap();
            // Leave the recording terminal worker unstarted so its drain is
            // pending.
            recorder.start(prepared, |_| {}).unwrap();
            renderer.accept_startup_tabs(tabs);
            host.input.active_tab = Some(original);

            if with_confirmation {
                send(
                    &host.render,
                    RenderEvent::Action(crate::window_host::RenderAction::CloseWindow),
                );
            }
            let keeper_tab = host
                .render
                .input_state
                .lock()
                .splits
                .tab_id_for_pane(keeper)
                .unwrap();
            super::super::events::request_close_other_tabs(&mut host, keeper_tab);
            renderer.drain_render_events();
            for event in events.try_iter() {
                if let AppEvent::Window(_, message) = event {
                    host.handle_message(message).unwrap();
                }
            }
            assert!(host.render.input_state.lock().modals.recording.is_some());
            assert_eq!(host.modals.confirmation.is_some(), with_confirmation);
            if with_confirmation {
                press(&mut host, Key::Named(NamedKey::Escape), KeyCode::Escape);
                assert!(host.modals.confirmation.is_none());
                assert!(host.render.input_state.lock().modals.recording.is_some());
                assert!(host.input.closing_tabs.contains(&original));
            }

            press(&mut host, Key::Named(NamedKey::Escape), KeyCode::Escape);
            assert!(host.render.input_state.lock().modals.recording.is_none());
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
                let writer = &mut host.input.endpoints.get_mut(&id).unwrap().writer;
                let expected: &[u8] = if id == original { b"y|" } else { b"|" };
                assert_eq!(capture_pty_input(writer, &mut reader, timeout), expected);
            }
            recorder.stop();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_tab_close_blocks_new_input_until_the_renderer_selects_a_successor() {
        let (mut host, _) = headless_host();
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        let tab_1 = crate::window_host::TabId(10);
        let tab_2 = crate::window_host::TabId(20);
        {
            let mut state = host.render.input_state.lock();
            state.keybindings = config41::keybindings::Keybindings::defaults();
            state.splits.add_single_tab(tab_1, ViewId(1), None);
            state.splits.add_single_tab(tab_2, ViewId(2), None);
            state.tab_order = state.splits.tab_ids();
        }
        let mut ptys = Vec::new();
        let timeout = Duration::from_secs(5);
        for id in [ViewId(1), ViewId(2)] {
            let (endpoint, pty, reader) = ready_echo_pty(id, TestTerm::new_80x24().inner);
            host.input.endpoints.insert(id, endpoint);
            ptys.push((pty, reader));
        }
        host.input.active_tab = Some(ViewId(1));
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
            Ok(RenderEvent::CloseTab(request)) if request.tab_id == tab_1
        ));
        assert!(host.input.active_tab.is_none());
        host.handle_message(WindowMessage::Tab(TabLifecycleMessage::SetActive {
            tab_id: Some(ViewId(1)),
            focus_request: None,
        }))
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
        host.handle_message(WindowMessage::Tab(TabLifecycleMessage::SetActive {
            tab_id: Some(ViewId(2)),
            focus_request: None,
        }))
        .unwrap();
        host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
        for _ in 0..3 {
            press(&mut host, true);
        }
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyW));
        assert!(actions.try_recv().is_err());
        assert!(host.keyboard.forwarded_keys.is_empty());
        host.keyboard.modifiers = ModifiersState::empty();
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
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
        let writer = &mut host.input.endpoints.get_mut(&ViewId(1)).unwrap().writer;
        assert_eq!(capture_pty_input(writer, &mut ptys[0].1, timeout), b"|");
        let writer = &mut host.input.endpoints.get_mut(&ViewId(2)).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut ptys[1].1, timeout),
            b"\rxxx|"
        );
    }

    #[test]
    fn open_search_consumes_committed_text() {
        let mut term = TestTerm::new_80x24();
        let key = Key::Character("\u{65e5}\u{672c}".into());
        let modifiers = ModifiersState::empty();
        assert!(!handle_search_key(&mut term, &key, modifiers));
        term.update_search(SearchAction::Open);
        assert!(handle_search_key(&mut term, &key, modifiers));
        assert_eq!(term.search().query(), "\u{65e5}\u{672c}");
    }

    #[test]
    fn control_y_cannot_confirm_window_close() {
        let (mut host, _) = super::super::test_support::headless_host();
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 2;
        }
        let tabs = vec![ViewId(1), ViewId(2)];
        crate::window_host::modals::open_close_window_confirmation(&mut host, tabs.clone());
        {
            let state = host.render.input_state.lock();
            let geometry =
                super::super::geometry::consent_geometry(&state, host.metrics.window_size);
            let view = state.modals.confirmation.as_ref().unwrap();
            view.acknowledge_if_readable(geometry, Instant::now());
            assert!(view.was_presented_at(geometry));
        }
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
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyY));
        assert!(host.modals.confirmation.is_some());
        assert!(actions.try_recv().is_err());

        host.keyboard.modifiers = ModifiersState::empty();
        let enter = Key::Named(NamedKey::Enter);
        handle_key_press(
            &mut host,
            enter.clone(),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::Enter),
            false,
            enter,
            None,
        );
        assert!(host.modals.confirmation.is_none());
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::CloseWindowConfirmed(closed)) if closed == tabs
        ));
    }

    #[cfg(unix)]
    #[test]
    fn toggling_recording_off_keeps_output_buffered_before_stop() {
        use std::sync::Arc;

        let (mut host, _) = super::super::test_support::headless_host();
        let tab = ViewId(1);
        let worker = Arc::new(terminal41::TerminalThread::new());
        let (mut endpoint, _pty, mut output) = super::super::test_support::test_pty_with_wakeup(
            tab,
            TestTerm::new_80x24().inner,
            "printf tail; read -r line",
            worker.wake.clone(),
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

        assert!(super::super::run_local_action(
            &mut host,
            Action::ToggleOutputRecording,
            tab
        ));
        worker
            .spawn(terminal41::TerminalTaskSpec {
                name: "recording-toggle-test".into(),
                terminal,
                pty_reader: output,
                snapshot_publisher: publisher,
                snapshot_ready: Box::new(|| {}),
                tee_read: Box::new(move |bytes| recorder.write_chunk(bytes)),
                deliver_effects: Box::new(|_| {}),
                output_drained: Box::new(|_| {}),
            })
            .unwrap();
        assert!(matches!(
            completed.recv_timeout(timeout).unwrap().end,
            crate::output_recording::RecordingEnd::Complete
        ));
        assert_eq!(std::fs::read(path).unwrap(), b"tail");
    }

    #[test]
    fn close_confirmation_requires_a_readable_presented_frame() {
        let (mut host, _) = super::super::test_support::headless_host();
        let (send, events) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 2;
        }
        let tabs = vec![ViewId(1), ViewId(2)];
        super::super::modals::open_close_window_confirmation(&mut host, tabs.clone());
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
                super::super::geometry::consent_geometry(&state, host.metrics.window_size);
            state
                .modals
                .confirmation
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
            .modals
            .confirmation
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
                super::super::geometry::consent_geometry(&state, host.metrics.window_size);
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
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, TestTerm::new_80x24().inner);
        let timeout = Duration::from_secs(5);

        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_count = 1;
        }
        let mut palette = crate::window_host::command_palette::command_palette_view();
        crate::window_host::command_palette::set_command_palette_query(
            &mut palette,
            "Toggle output recording".into(),
        );
        host.modals.palette = Some(super::super::state::PaletteModal::Command(palette));
        crate::window_host::command_palette::publish_command_palette(&mut host);

        let physical = PhysicalKey::Code(KeyCode::Enter);
        let press = |host: &mut WindowHost, repeat| {
            press_test_key(host, Key::Named(NamedKey::Enter), KeyCode::Enter, repeat);
        };
        let size = host.metrics.window_size;
        host.metrics.window_size.1 = 40;
        press(&mut host, false);
        assert!(host.render.input_state.lock().modals.recording.is_none());
        assert!(
            host.render
                .input_state
                .lock()
                .modals
                .command_palette()
                .is_some()
        );
        handle_key_release(&mut host, physical);
        host.metrics.window_size = size;
        press(&mut host, false);
        assert!(host.render.input_state.lock().modals.recording.is_some());
        let dir = tempfile::tempdir().unwrap();
        crate::window_host::recording::show_recording_start_popup(
            &mut host,
            tab,
            dir.path().join("test-recording"),
        );
        press(&mut host, true);
        assert!(host.render.input_state.lock().modals.recording.is_some());
        assert!(
            host.input.endpoints[&tab].recording_start == super::super::state::RecordingStart::Idle
        );
        handle_key_release(&mut host, physical);
        press(&mut host, false);
        assert!(host.render.input_state.lock().modals.recording.is_some());
        handle_key_release(&mut host, physical);
        for height in [40, size.1] {
            host.metrics.window_size.1 = height;
            {
                let state = host.render.input_state.lock();
                let geometry =
                    super::super::geometry::consent_geometry(&state, host.metrics.window_size);
                state
                    .modals
                    .recording
                    .as_ref()
                    .unwrap()
                    .view()
                    .acknowledge_if_readable(geometry, state.gutter_width as f32, Instant::now());
            }
            press(&mut host, false);
            if height == 40 {
                assert!(host.render.input_state.lock().modals.recording.is_some());
                handle_key_release(&mut host, physical);
            }
        }
        assert!(host.render.input_state.lock().modals.recording.is_none());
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
